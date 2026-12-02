//! Workspace Files API: browse/download/zip/upload files in a workspace worktree.
//!
//! Local-only: the `guard_relay_requests` guard blocks relay-tunnel requests and
//! marks requests that arrive through the WebRTC host relay.
//! All filesystem access goes through [`super::file_policy`] so path-safety, the
//! `.git`/`node_modules` denylist, secret file names (see `is_refused` in
//! `crates/utils/src/path.rs`), and size caps live in one place.
//!
//! The viewer reads (list, preview, download, zip) open every name inside the
//! worktree root, including dot files, gitignored paths, `.git`, `node_modules`
//! and secret file names; the zip skips `.git` and `node_modules` folders for
//! size. Viewer reads through the WebRTC host relay refuse the names that
//! `file_policy::is_refused_remote` matches (secret names, the denied folders
//! and more credential files): they give 403, and the list and zip skip them
//! and dot files. Upload, inputs, input images and share links keep refusing
//! secret names and the denied folders.

use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
    time::{Duration, Instant},
};

use axum::{
    Extension, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Multipart, Path as RoutePath, Query, Request, State},
    http::{HeaderMap, header},
    middleware::{Next, from_fn, from_fn_with_state},
    response::{IntoResponse, Json as ResponseJson, Response},
    routing::{get, post, put},
};
use chrono::{DateTime, Utc};
use db::models::workspace::Workspace;
use deployment::Deployment;
use futures_util::StreamExt;
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use services::services::{container::ContainerService, file::FileError};
use tokio::{
    io::AsyncWriteExt,
    sync::{OwnedRwLockReadGuard, RwLock},
};
use tokio_util::io::ReaderStream;
use tower_http::services::ServeFile;
use ts_rs::TS;
use utils::response::ApiResponse;
use uuid::Uuid;
use walkdir::WalkDir;

use super::file_policy::{
    self, MAX_LIST_ENTRIES, MAX_UPLOAD_FILE_BYTES, MAX_UPLOAD_FILES, MAX_UPLOAD_REQUEST_BYTES,
    MAX_ZIP_ENTRIES, MAX_ZIP_UNCOMPRESSED_BYTES, UPLOADS_DIR,
};
use crate::{DeploymentImpl, error::ApiError, middleware::load_workspace_middleware};

/// Wall-clock budget for generating a zip archive.
const ZIP_WALL_TIME: Duration = Duration::from_secs(120);

type WorkspaceFilesystemLock = Arc<RwLock<()>>;

/// Serializes upload-directory migration against Files requests within one
/// server process. Keys are canonical worktree roots so aliases of the same
/// workspace share a lock. The deployment model runs one local server per data
/// directory; cross-process concurrency is not fully serialized and is
/// mitigated by atomic rename, rename-failure re-probing, and default-upload
/// publish retry.
///
/// TODO: Add an OS-level lockfile if the deployment model ever permits multiple
/// local servers for one data directory.
static WORKSPACE_FILESYSTEM_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Weak<RwLock<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn workspace_filesystem_lock(canonical_base: &Path) -> WorkspaceFilesystemLock {
    let mut locks = WORKSPACE_FILESYSTEM_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks.retain(|_, filesystem_lock| filesystem_lock.strong_count() > 0);
    if let Some(filesystem_lock) = locks.get(canonical_base).and_then(Weak::upgrade) {
        return filesystem_lock;
    }

    let filesystem_lock = Arc::new(RwLock::new(()));
    locks.insert(
        canonical_base.to_path_buf(),
        Arc::downgrade(&filesystem_lock),
    );
    filesystem_lock
}

/// Stream a file while retaining the workspace read guard until the response
/// body is fully consumed or dropped.
fn guarded_file_body(file: tokio::fs::File, guard: OwnedRwLockReadGuard<()>) -> Body {
    let stream = futures_util::stream::unfold(
        (ReaderStream::new(file), guard),
        |(mut reader, guard)| async move { reader.next().await.map(|item| (item, (reader, guard))) },
    );
    Body::from_stream(stream.fuse())
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct WorkspaceFileEntry {
    /// File or directory name (no path separators).
    pub name: String,
    /// Path relative to the worktree root (forward slashes).
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size_bytes: i64,
    pub modified: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct WorkspaceDirListing {
    /// The directory that was listed, relative to the worktree root.
    pub path: String,
    pub entries: Vec<WorkspaceFileEntry>,
    /// True if the directory had more than `MAX_LIST_ENTRIES` entries.
    pub truncated: bool,
}

#[derive(Debug, Deserialize)]
pub struct PathQuery {
    #[serde(default)]
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct UploadQuery {
    /// Target directory relative to the worktree root. Absent/empty → `.bettercoding-uploads/`.
    #[serde(default)]
    pub path: Option<String>,
    /// Allow replacing an existing file. Defaults to false (409 on conflict).
    #[serde(default)]
    pub overwrite: bool,
}

/// Resolve the worktree root (`container_ref`) for a workspace.
async fn workspace_root(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
) -> Result<PathBuf, ApiError> {
    let container_ref = deployment
        .container()
        .ensure_container_exists(workspace)
        .await?;
    Ok(PathBuf::from(container_ref))
}

/// Every Files handler must resolve paths only while holding the read side of
/// this lock, keyed by the canonical worktree root.
async fn canonical_workspace(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
) -> Result<(PathBuf, PathBuf, WorkspaceFilesystemLock), ApiError> {
    let base = workspace_root(deployment, workspace).await?;
    let canonical_base = tokio::fs::canonicalize(&base)
        .await
        .map_err(|_| ApiError::File(FileError::NotFound))?;
    let filesystem_lock = workspace_filesystem_lock(&canonical_base);
    Ok((base, canonical_base, filesystem_lock))
}

/// Set by [`guard_relay_requests`] on every Files request: true when the
/// request arrived through the WebRTC host relay.
#[derive(Clone, Copy, Debug)]
pub struct HostRelayed(pub bool);

/// Resolve a viewer read: host-relay requests use the relay refusals.
#[allow(clippy::result_large_err)]
fn resolve_read_path(base: &Path, relative: &str, relayed: bool) -> Result<PathBuf, ApiError> {
    if relayed {
        file_policy::resolve_remote_path(base, relative)
    } else {
        file_policy::resolve_viewer_path(base, relative)
    }
}

/// Render `full` as a worktree-relative, forward-slash path. Fails closed if
/// `full` is not under `base` rather than leaking an absolute server path.
#[allow(clippy::result_large_err)]
fn relative_to(base: &Path, full: &Path) -> Result<String, ApiError> {
    Ok(full
        .strip_prefix(base)
        .map_err(|_| ApiError::File(FileError::NotFound))?
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/"))
}

// --- GET /list ---

pub async fn list_files(
    Extension(workspace): Extension<Workspace>,
    Extension(HostRelayed(relayed)): Extension<HostRelayed>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<PathQuery>,
) -> Result<ResponseJson<ApiResponse<WorkspaceDirListing>>, ApiError> {
    let (base, canonical_base, filesystem_lock) =
        canonical_workspace(&deployment, &workspace).await?;
    let _read_guard = filesystem_lock.read_owned().await;
    let listing = list_dir(&base, &canonical_base, &query.path, relayed).await?;
    Ok(ResponseJson(ApiResponse::success(listing)))
}

async fn list_dir(
    base: &Path,
    canonical_base: &Path,
    relative: &str,
    relayed: bool,
) -> Result<WorkspaceDirListing, ApiError> {
    let dir = resolve_read_path(base, relative, relayed)?;
    if !dir.is_dir() {
        return Err(ApiError::BadRequest("Path is not a directory".to_string()));
    }
    let dir_path = relative_to(canonical_base, &dir)?;
    let parent = dir_path.rsplit('/').next();

    let mut entries = Vec::new();
    let mut truncated = false;
    let mut read_dir = tokio::fs::read_dir(&dir)
        .await
        .map_err(|_| ApiError::File(FileError::NotFound))?;

    while let Some(entry) = read_dir.next_entry().await? {
        // A lossy name could collide with a real U+FFFD name, so skip it.
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if relayed
            && (file_policy::is_hidden(&name) || file_policy::is_refused_remote(parent, &name))
        {
            continue;
        }
        if entries.len() >= MAX_LIST_ENTRIES {
            truncated = true;
            break;
        }
        // symlink_metadata: never follow symlinks for type/size decisions.
        let meta = tokio::fs::symlink_metadata(entry.path()).await.ok();
        let is_symlink = meta
            .as_ref()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        entries.push(WorkspaceFileEntry {
            path: relative_to(canonical_base, &entry.path())?,
            name,
            is_dir: meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
            is_symlink,
            size_bytes: meta.as_ref().map(|m| m.len() as i64).unwrap_or(0),
            modified: meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .map(DateTime::<Utc>::from),
        });
    }

    entries.sort_by(|a, b| match (a.is_dir, b.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    });

    Ok(WorkspaceDirListing {
        path: dir_path,
        entries,
        truncated,
    })
}

// --- GET /download ---

/// Build a header-injection-proof `Content-Disposition` with an RFC 5987 filename.
/// Percent-encoding every non-unreserved byte makes CRLF/quote injection impossible.
fn attachment_disposition(name: &str) -> String {
    format!("attachment; filename*=UTF-8''{}", percent_encode(name))
}

fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub async fn download_file(
    Extension(workspace): Extension<Workspace>,
    Extension(HostRelayed(relayed)): Extension<HostRelayed>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<PathQuery>,
) -> Result<Response, ApiError> {
    let (base, _canonical_base, filesystem_lock) =
        canonical_workspace(&deployment, &workspace).await?;
    let read_guard = filesystem_lock.read_owned().await;
    download_response(&base, &query.path, read_guard, relayed).await
}

async fn download_response(
    base: &Path,
    relative: &str,
    read_guard: OwnedRwLockReadGuard<()>,
    relayed: bool,
) -> Result<Response, ApiError> {
    let path = resolve_read_path(base, relative, relayed)?;
    // Open once, then read metadata from the handle so the streamed bytes and
    // the Content-Length come from the same inode (no reopen/swap race).
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|_| ApiError::File(FileError::NotFound))?;
    let meta = file
        .metadata()
        .await
        .map_err(|_| ApiError::File(FileError::NotFound))?;
    if !meta.is_file() {
        return Err(ApiError::File(FileError::NotFound));
    }
    let body = guarded_file_body(file, read_guard);

    let filename = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());

    // Always force a download as octet-stream + nosniff so no worktree file is
    // ever rendered inline (mirrors the hardened attachment serving path).
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, meta.len())
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CACHE_CONTROL, "no-store")
        .header(
            header::CONTENT_DISPOSITION,
            attachment_disposition(&filename),
        )
        .body(body)
        .map_err(|e| ApiError::File(FileError::ResponseBuildError(e.to_string())))
}

// --- GET /preview/{*path} ---

fn request_host(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
}

/// Serve `relative` under the canonical worktree root `base`.
async fn serve_preview(
    base: &Path,
    relative: &str,
    workspace_id: Uuid,
    mut request: Request,
    relayed: bool,
) -> Result<Response, ApiError> {
    let path = resolve_read_path(base, relative, relayed)?;
    let Some(meta) = std::fs::metadata(&path).ok().filter(|meta| meta.is_file()) else {
        return Err(ApiError::File(FileError::NotFound));
    };
    // ServeFile answers a range on an empty file with 206 and a body it never sends.
    if meta.len() == 0 {
        request.headers_mut().remove(header::RANGE);
    }
    // A refused name in the requested path or the served path never runs as
    // script or markup: it previews as text.
    let (content_type, class) = if file_policy::is_refused_target(base, relative, &path) {
        (
            "text/plain; charset=utf-8",
            file_policy::PreviewClass::Inline,
        )
    } else {
        // Use the requested extension so relative URLs and the declared format agree.
        file_policy::preview_type(Path::new(relative))
    };
    let csp = file_policy::preview_csp(class, request_host(request.headers()), workspace_id);
    let mime = content_type.parse().expect("static preview MIME type");
    let mut response = ServeFile::new_with_mime(&path, &mime)
        .try_call(request)
        .await?
        .map(Body::new);
    // Single-file serving has no redirects; keep that invariant explicit.
    if response.headers().contains_key(header::LOCATION)
        || matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308)
    {
        return Err(ApiError::File(FileError::NotFound));
    }
    let name = Path::new(relative)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download");
    let disposition = attachment_disposition(name);
    let disposition = if class == file_policy::PreviewClass::Attachment {
        disposition
    } else {
        disposition.replacen("attachment;", "inline;", 1)
    };
    let headers = response.headers_mut();
    if content_type.starts_with("video/")
        || content_type.starts_with("audio/")
        || content_type == "application/pdf"
        || content_type.starts_with("font/woff")
    {
        // Preserve the representation length for browser seeking through compression.
        headers.insert(header::CONTENT_ENCODING, "identity".parse().unwrap());
    }
    headers.insert(header::CONTENT_DISPOSITION, disposition.parse().unwrap());
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    if let Some(csp) = csp {
        headers.insert(header::CONTENT_SECURITY_POLICY, csp.parse().unwrap());
    }
    Ok(response)
}

pub async fn preview_file(
    Extension(workspace): Extension<Workspace>,
    Extension(HostRelayed(relayed)): Extension<HostRelayed>,
    State(deployment): State<DeploymentImpl>,
    RoutePath((_id, path)): RoutePath<(Uuid, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let (_, canonical_base, filesystem_lock) = canonical_workspace(&deployment, &workspace).await?;
    let _read_guard = filesystem_lock.read_owned().await;
    serve_preview(&canonical_base, &path, workspace.id, request, relayed).await
}

// --- GET /input-image/{*path} ---

/// Return only decoded raster pixels, bounded before any transport buffers them.
async fn input_image_file(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    RoutePath((_id, path)): RoutePath<(Uuid, String)>,
) -> Result<Response, ApiError> {
    let (base, _, filesystem_lock) = canonical_workspace(&deployment, &workspace).await?;
    let guard = filesystem_lock.read_owned().await;
    let bytes = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        super::input_image::raster_file(&base, &path)
    })
    .await
    .map_err(|_| ApiError::BadRequest("Input image read failed".into()))?
    .map_err(|error| *error)?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response())
}

// --- PUT /inputs ---

#[derive(Debug, Deserialize)]
pub struct InputQuery {
    pub name: String,
}

async fn write_input(base: &Path, slug: &str, body: &[u8]) -> Result<WorkspaceFileEntry, ApiError> {
    if !file_policy::valid_input_slug(slug) {
        return Err(ApiError::BadRequest("Invalid input name".to_string()));
    }
    let name = format!("{slug}.json");
    if file_policy::is_refused(Some("inputs"), &name) {
        return Err(file_policy::refused_error());
    }
    serde_json::from_slice::<serde_json::Value>(body)
        .map_err(|_| ApiError::BadRequest("Input body must be JSON".to_string()))?;
    let uploads = resolve_uploads_dir(base).await?;
    let directory = uploads.join("inputs");
    match tokio::fs::create_dir(&directory).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    if !is_real_directory(&directory).await? {
        return Err(ApiError::BadRequest(
            "Inputs must be a real directory".to_string(),
        ));
    }
    let temp_name = format!(".bc-input-{}.tmp", Uuid::new_v4());
    let temp_path = directory.join(&temp_name);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .await?;
    let result = async {
        file.write_all(body).await?;
        file.flush().await?;
        file.metadata().await
    }
    .await;
    drop(file);
    let metadata = match result {
        Ok(metadata) => metadata,
        Err(error) => {
            cleanup_upload_temp(&temp_path).await;
            return Err(error.into());
        }
    };
    let path = publish_streamed_upload(&directory, &temp_name, &name, true).await?;
    Ok(WorkspaceFileEntry {
        name,
        path: relative_to(base, &path)?,
        is_dir: false,
        is_symlink: false,
        size_bytes: metadata.len() as i64,
        modified: metadata.modified().ok().map(DateTime::<Utc>::from),
    })
}

pub async fn save_input(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<InputQuery>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let (_, canonical_base, filesystem_lock) = canonical_workspace(&deployment, &workspace).await?;
    let _read_guard = filesystem_lock.read_owned().await;
    input_response(&canonical_base, workspace.id, &query.name, &body).await
}

async fn input_response(
    base: &Path,
    workspace_id: Uuid,
    slug: &str,
    body: &[u8],
) -> Result<Response, ApiError> {
    let entry = write_input(base, slug, body).await?;
    tracing::info!(%workspace_id, %slug, size_bytes = body.len(), "Workspace input saved");
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        ResponseJson(ApiResponse::<WorkspaceFileEntry>::success(entry)),
    )
        .into_response())
}

// --- GET /link ---

#[derive(Debug, Serialize)]
pub struct WorkspaceFileLink {
    pub url: String,
    pub path: String,
}

pub async fn file_link(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<PathQuery>,
    headers: HeaderMap,
) -> Result<ResponseJson<ApiResponse<WorkspaceFileLink>>, ApiError> {
    let (_, canonical_base, filesystem_lock) = canonical_workspace(&deployment, &workspace).await?;
    let _read_guard = filesystem_lock.read_owned().await;
    let link = link_for(&canonical_base, workspace.id, &query.path, &headers)?;
    Ok(ResponseJson(ApiResponse::success(link)))
}

#[allow(clippy::result_large_err)]
fn link_for(
    canonical_base: &Path,
    workspace_id: Uuid,
    relative: &str,
    headers: &HeaderMap,
) -> Result<WorkspaceFileLink, ApiError> {
    let full = file_policy::resolve_link_path(canonical_base, relative)?;
    let path = relative_to(canonical_base, &full)?;
    let allowed_origins = std::env::var("BC_ALLOWED_ORIGINS").ok();
    let base = file_policy::preview_base(allowed_origins.as_deref(), request_host(headers))
        .ok_or_else(|| ApiError::BadRequest("A valid Host header is required".to_string()))?;
    let encoded = path
        .split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/");
    Ok(WorkspaceFileLink {
        url: format!("{base}/api/workspaces/{workspace_id}/files/preview/{encoded}"),
        path,
    })
}

// --- GET /download-zip ---

fn zip_io_error(msg: impl std::fmt::Display) -> ApiError {
    ApiError::Io(std::io::Error::other(msg.to_string()))
}

/// Build a safe, forward-slash zip entry name for `path` relative to `root`.
/// Only `Normal` components are accepted, and none may contain a path separator,
/// so a Unix filename containing `\` can't become a `../` zip-slip entry.
#[allow(clippy::result_large_err)]
fn zip_entry_name(root: &Path, path: &Path) -> Result<String, ApiError> {
    let rel = path.strip_prefix(root).map_err(zip_io_error)?;
    let mut parts = Vec::new();
    for component in rel.components() {
        let Component::Normal(part) = component else {
            return Err(ApiError::BadRequest("Unsafe archive path".to_string()));
        };
        let part = part.to_string_lossy();
        if part == "." || part == ".." || part.contains('/') || part.contains('\\') {
            return Err(ApiError::BadRequest("Unsafe archive path".to_string()));
        }
        parts.push(part.into_owned());
    }
    Ok(parts.join("/"))
}

/// Build a bounded zip of `root` into an anonymous temp file (auto-deleted when the
/// returned handle drops). Includes dot files and secret names; skips `.git` and
/// `node_modules` folders below the root (size) and symlinks. A `relayed` zip
/// skips every refused and hidden name. Fails loud when any cap is exceeded
/// rather than emitting a silent partial archive.
#[allow(clippy::result_large_err)]
fn build_zip(root: &Path, relayed: bool) -> Result<std::fs::File, ApiError> {
    let tmp = tempfile::tempfile()?;
    let mut zip = zip::ZipWriter::new(tmp);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);

    let start = Instant::now();
    let mut entry_count: usize = 0;
    let mut total_bytes: u64 = 0;

    let walker = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true; // never skip the chosen root itself
            }
            // A lossy name could collide with a real U+FFFD name, so skip it.
            let Some(name) = e.file_name().to_str() else {
                return false;
            };
            if !relayed {
                return !file_policy::is_denied_component(name);
            }
            let parent = e
                .path()
                .parent()
                .and_then(Path::file_name)
                .map(|parent| parent.to_string_lossy());
            !(file_policy::is_refused_remote(parent.as_deref(), name)
                || file_policy::is_hidden(name))
        });

    for entry in walker {
        if start.elapsed() > ZIP_WALL_TIME {
            return Err(ApiError::BadRequest(
                "Archive generation timed out; select a smaller folder".to_string(),
            ));
        }
        let entry = entry.map_err(zip_io_error)?;
        let file_type = entry.file_type();
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        let name = zip_entry_name(root, entry.path())?;
        if name.is_empty() {
            continue;
        }

        entry_count += 1;
        if entry_count > MAX_ZIP_ENTRIES {
            return Err(ApiError::BadRequest(
                "Folder has too many files to archive; select a smaller folder".to_string(),
            ));
        }

        // Bound the copy so a single oversized file can't blow the uncompressed
        // cap (or the temp disk) before a post-copy check would fire.
        let remaining = MAX_ZIP_UNCOMPRESSED_BYTES.saturating_sub(total_bytes);
        if remaining == 0 {
            return Err(ApiError::PayloadTooLarge);
        }
        zip.start_file(name, options).map_err(zip_io_error)?;
        let mut src = std::fs::File::open(entry.path())?;
        let written = std::io::copy(&mut src.by_ref().take(remaining + 1), &mut zip)?;
        if written > remaining {
            return Err(ApiError::PayloadTooLarge);
        }
        total_bytes += written;
    }

    let mut file = zip.finish().map_err(zip_io_error)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

pub async fn download_zip(
    Extension(workspace): Extension<Workspace>,
    Extension(HostRelayed(relayed)): Extension<HostRelayed>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<PathQuery>,
) -> Result<Response, ApiError> {
    let (base, _canonical_base, filesystem_lock) =
        canonical_workspace(&deployment, &workspace).await?;
    let read_guard = filesystem_lock.read_owned().await;
    let root = resolve_read_path(&base, &query.path, relayed)?;
    if !root.is_dir() {
        return Err(ApiError::BadRequest(
            "Zip target is not a directory".to_string(),
        ));
    }

    let archive_name = root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "workspace".to_string());

    let (std_file, read_guard) = tokio::task::spawn_blocking(move || {
        build_zip(&root, relayed).map(|file| (file, read_guard))
    })
    .await
    .map_err(zip_io_error)??;
    let file = tokio::fs::File::from_std(std_file);
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let body = guarded_file_body(file, read_guard);

    Response::builder()
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_LENGTH, len)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CACHE_CONTROL, "no-store")
        .header(
            header::CONTENT_DISPOSITION,
            attachment_disposition(&format!("{archive_name}.zip")),
        )
        .body(body)
        .map_err(|e| ApiError::File(FileError::ResponseBuildError(e.to_string())))
}

// --- POST /upload ---

async fn is_real_directory(path: &Path) -> Result<bool, ApiError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => Ok(metadata.file_type().is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

async fn is_symlink(path: &Path) -> Result<bool, ApiError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => Ok(metadata.file_type().is_symlink()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

async fn move_aside_non_regular_gitignore(
    uploads_dir: &Path,
    gitignore: &Path,
) -> Result<(), ApiError> {
    let backup = uploads_dir.join(format!(".gitignore.bak.{}", Uuid::new_v4()));
    tokio::fs::rename(gitignore, &backup).await?;
    tracing::warn!(
        original_path = %gitignore.display(),
        backup_path = %backup.display(),
        "Moved non-regular uploads .gitignore aside before repair"
    );
    Ok(())
}

async fn ensure_uploads_gitignore(uploads_dir: &Path) -> Result<(), ApiError> {
    let gitignore = uploads_dir.join(".gitignore");
    loop {
        match tokio::fs::symlink_metadata(&gitignore).await {
            Ok(metadata) if metadata.file_type().is_file() => {
                // Deliberately do not parse, validate, or rewrite an existing
                // regular .gitignore: it is user-owned data. The app guarantees
                // only that one exists (app-seeded files contain "*"); users own
                // any edits they make.
                return Ok(());
            }
            Ok(_) => {
                // Preserve directories, symlinks, sockets, and every other
                // non-regular entry. If the move fails, fail closed rather than
                // deleting user data or continuing without an ignore file.
                move_aside_non_regular_gitignore(uploads_dir, &gitignore).await?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match tokio::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&gitignore)
                    .await
                {
                    Ok(mut file) => {
                        // Fail loudly: a missing .gitignore would let uploads leak
                        // into git. create_new ensures a raced-in symlink is never
                        // followed outside the worktree.
                        let write_result = async {
                            file.write_all(b"*\n").await?;
                            file.flush().await
                        }
                        .await;
                        if let Err(error) = write_result {
                            drop(file);
                            let _ = tokio::fs::remove_file(&gitignore).await;
                            return Err(error.into());
                        }
                        return Ok(());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
}

async fn existing_canonical_uploads(
    canonical_base: &Path,
    directory: &Path,
) -> Result<Option<PathBuf>, ApiError> {
    let metadata = match tokio::fs::symlink_metadata(directory).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_dir() {
        return Err(ApiError::BadRequest(
            "Upload directory must be a real directory".to_string(),
        ));
    }

    let canonical = tokio::fs::canonicalize(directory).await?;
    if !canonical.starts_with(canonical_base) {
        return Err(ApiError::BadRequest(
            "Upload directory escapes the workspace".to_string(),
        ));
    }
    Ok(Some(canonical))
}

async fn create_real_uploads_directory(uploads_dir: &Path) -> Result<(), ApiError> {
    tokio::fs::create_dir_all(uploads_dir).await?;
    if !is_real_directory(uploads_dir).await? {
        return Err(ApiError::BadRequest(
            "Upload directory must be a real directory".to_string(),
        ));
    }
    Ok(())
}

/// Resolve the default upload directory, creating it on first use. A symlink
/// at the uploads path is refused rather than followed.
async fn resolve_uploads_dir(canonical_base: &Path) -> Result<PathBuf, ApiError> {
    let uploads_dir = canonical_base.join(UPLOADS_DIR);
    if is_symlink(&uploads_dir).await? {
        return Err(ApiError::BadRequest(
            "Upload directory must be a real directory".to_string(),
        ));
    }
    if !is_real_directory(&uploads_dir).await? {
        create_real_uploads_directory(&uploads_dir).await?;
    }
    let directory = existing_canonical_uploads(canonical_base, &uploads_dir)
        .await?
        .ok_or_else(|| ApiError::BadRequest("Upload directory no longer exists".to_string()))?;
    ensure_uploads_gitignore(&directory).await?;
    Ok(directory)
}

async fn publish_upload_once(
    tmp_path: &Path,
    final_path: &Path,
    overwrite: bool,
) -> std::io::Result<()> {
    if overwrite {
        tokio::fs::rename(tmp_path, final_path).await
    } else {
        tokio::fs::hard_link(tmp_path, final_path).await
    }
}

async fn cleanup_upload_temp(path: &Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "Failed to clean up temporary upload file"
            );
        }
    }
}

fn map_upload_publish_error(error: std::io::Error, name: &str, overwrite: bool) -> ApiError {
    if !overwrite && error.kind() == std::io::ErrorKind::AlreadyExists {
        ApiError::Conflict(format!("File '{name}' already exists"))
    } else {
        error.into()
    }
}

async fn publish_streamed_upload(
    target_dir: &Path,
    tmp_name: &str,
    name: &str,
    overwrite: bool,
) -> Result<PathBuf, ApiError> {
    let tmp_path = target_dir.join(tmp_name);
    let final_path = target_dir.join(name);
    let result = publish_upload_once(&tmp_path, &final_path, overwrite).await;
    // The hard-link publication leaves the temp file behind, and so does every
    // failure.
    cleanup_upload_temp(&tmp_path).await;
    result
        .map(|()| final_path)
        .map_err(|error| map_upload_publish_error(error, name, overwrite))
}

/// Name one uploaded file in `target_dir`, whose folder goes by the names in
/// `parents`; a taken name is a conflict unless `overwrite`. A refused name
/// gets 403 before the existence check, so a 409 never reveals it.
async fn upload_name(
    target_dir: &Path,
    parents: &[&str],
    raw_name: &str,
    overwrite: bool,
) -> Result<String, ApiError> {
    let name = file_policy::safe_basename(parents, raw_name)?;
    if !overwrite
        && tokio::fs::try_exists(target_dir.join(&name))
            .await
            .unwrap_or(false)
    {
        return Err(ApiError::Conflict(format!("File '{name}' already exists")));
    }
    Ok(name)
}

pub async fn upload_files(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<UploadQuery>,
    multipart: Multipart,
) -> Result<ResponseJson<ApiResponse<Vec<WorkspaceFileEntry>>>, ApiError> {
    let (base, canonical_base, filesystem_lock) =
        canonical_workspace(&deployment, &workspace).await?;
    let _read_guard = filesystem_lock.read_owned().await;
    upload_response(&base, &canonical_base, query, multipart).await
}

/// Write the multipart files; the caller holds the workspace read guard.
async fn upload_response(
    base: &Path,
    canonical_base: &Path,
    query: UploadQuery,
    mut multipart: Multipart,
) -> Result<ResponseJson<ApiResponse<Vec<WorkspaceFileEntry>>>, ApiError> {
    let custom_path = query.path.as_deref().filter(|path| !path.trim().is_empty());
    let target_dir = match custom_path {
        Some(path) => file_policy::resolve_existing_dir(base, path)?,
        None => resolve_uploads_dir(canonical_base).await?,
    };
    let folder = relative_to(canonical_base, &target_dir)?;
    // A symlinked folder has a requested and a resolved name; refuse by both.
    let requested = custom_path
        .and_then(|path| Path::new(path).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let parents = [folder.rsplit('/').next().unwrap_or_default(), requested];

    let mut uploaded = Vec::new();
    while let Some(mut field) = multipart.next_field().await? {
        let Some(raw_name) = field.file_name().map(|s| s.to_string()) else {
            continue; // skip non-file form fields
        };
        if uploaded.len() >= MAX_UPLOAD_FILES {
            return Err(ApiError::BadRequest(format!(
                "Too many files (max {MAX_UPLOAD_FILES})"
            )));
        }
        let name = upload_name(&target_dir, &parents, &raw_name, query.overwrite).await?;

        // Stream to a temp file in the target dir (same filesystem → atomic rename).
        let tmp_name = format!(".bc-upload-{}.tmp", Uuid::new_v4());
        let tmp_path = target_dir.join(&tmp_name);
        let mut out = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .await?;

        let mut written: u64 = 0;
        let mut over_limit = false;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    written += chunk.len() as u64;
                    if written > MAX_UPLOAD_FILE_BYTES {
                        over_limit = true;
                        break;
                    }
                    if let Err(e) = out.write_all(&chunk).await {
                        let _ = tokio::fs::remove_file(&tmp_path).await;
                        return Err(e.into());
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return Err(e.into());
                }
            }
        }
        if over_limit {
            let _ = out.shutdown().await;
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(ApiError::PayloadTooLarge);
        }
        out.flush().await?;
        drop(out);

        // Publish atomically. For no-overwrite, hard_link fails if the target
        // already exists, closing the try_exists -> rename race (TOCTOU).
        let final_path =
            publish_streamed_upload(&target_dir, &tmp_name, &name, query.overwrite).await?;

        let meta = tokio::fs::symlink_metadata(&final_path).await.ok();
        uploaded.push(WorkspaceFileEntry {
            path: relative_to(canonical_base, &final_path)?,
            name,
            is_dir: false,
            is_symlink: false,
            size_bytes: meta
                .as_ref()
                .map(|m| m.len() as i64)
                .unwrap_or(written as i64),
            modified: meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .map(DateTime::<Utc>::from),
        });
    }

    if uploaded.is_empty() {
        return Err(ApiError::BadRequest("No files in upload".to_string()));
    }
    Ok(ResponseJson(ApiResponse::success(uploaded)))
}

// --- local-only guard ---

/// Return the tunnel and WebRTC relay markers, respectively.
pub(super) fn relay_markers(headers: &HeaderMap) -> (bool, bool) {
    (
        crate::relay_pairing::server::is_relay_request(headers),
        headers.contains_key(relay_webrtc::WEBRTC_RELAY_HEADER),
    )
}

/// Reject relay-tunnel requests so the Files API is local-direct only, and
/// record whether the request came through the WebRTC host relay. The peer
/// sets that marker itself and drops any client copy.
async fn guard_relay_requests(mut request: Request, next: Next) -> Result<Response, ApiError> {
    let (tunnel, webrtc) = relay_markers(request.headers());
    if tunnel {
        return Err(ApiError::Forbidden(
            "The Files browser is only available on local deployments".to_string(),
        ));
    }
    request.extensions_mut().insert(HostRelayed(webrtc));
    Ok(next.run(request).await.into_response())
}

/// `Query` decodes invalid UTF-8 into U+FFFD, which could select a file whose
/// name holds U+FFFD, so a `path` query value must decode to valid UTF-8.
async fn refuse_lossy_query_path(request: Request, next: Next) -> Result<Response, ApiError> {
    let lossy = request.uri().query().is_some_and(|query| {
        query.split('&').any(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            percent_decode_str(key).decode_utf8_lossy() == "path"
                && percent_decode_str(value).decode_utf8().is_err()
        })
    });
    if lossy {
        return Err(ApiError::BadRequest("Invalid path encoding".to_string()));
    }
    Ok(next.run(request).await)
}

pub fn router(deployment: &DeploymentImpl) -> Router<DeploymentImpl> {
    Router::new()
        .route("/list", get(list_files))
        .route("/download", get(download_file))
        .route("/preview/{*path}", get(preview_file))
        .route("/input-image/{*path}", get(input_image_file))
        .route("/link", get(file_link))
        .route(
            "/inputs",
            put(save_input).layer(DefaultBodyLimit::max(file_policy::MAX_INPUT_BYTES)),
        )
        .route("/download-zip", get(download_zip))
        .route(
            "/upload",
            post(upload_files).layer(DefaultBodyLimit::max(MAX_UPLOAD_REQUEST_BYTES)),
        )
        .layer(from_fn_with_state(
            deployment.clone(),
            load_workspace_middleware,
        ))
        .layer(from_fn(refuse_lossy_query_path))
        .layer(from_fn(guard_relay_requests))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use axum::http::StatusCode;
    use tower::ServiceExt;
    use tower_http::compression::CompressionLayer;

    use super::*;

    const GITIGNORE_CONTENTS: &str = "*\n";

    #[test]
    fn relay_markers_keep_tunnel_value_and_webrtc_presence_rules() {
        let mut headers = HeaderMap::new();
        assert_eq!(relay_markers(&headers), (false, false));

        headers.insert(relay_client::RELAY_HEADER, "0".parse().unwrap());
        assert_eq!(relay_markers(&headers), (false, false));

        headers.insert(relay_client::RELAY_HEADER, " 1 ".parse().unwrap());
        assert_eq!(relay_markers(&headers), (true, false));

        headers.insert(relay_webrtc::WEBRTC_RELAY_HEADER, "".parse().unwrap());
        assert_eq!(relay_markers(&headers), (true, true));

        headers.remove(relay_client::RELAY_HEADER);
        assert_eq!(relay_markers(&headers), (false, true));
    }

    fn preview_app(base: PathBuf) -> Router {
        let base = fs::canonicalize(base).unwrap();
        let files = Router::new().route(
            "/preview/{*path}",
            get(
                move |RoutePath((id, path)): RoutePath<(Uuid, String)>, request: Request| {
                    let base = base.clone();
                    async move { serve_preview(&base, &path, id, request, false).await }
                },
            ),
        );
        Router::new()
            .nest("/api/workspaces/{id}/files", files)
            .layer(CompressionLayer::new())
    }

    #[tokio::test]
    async fn preview_resolves_the_served_path_once() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(tempdir.path().join("secrets.js"), "fixture").unwrap();
        let app = preview_app(tempdir.path().to_path_buf());
        file_policy::RESOLUTION_COUNT.set(0);
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/workspaces/{}/files/preview/secrets.js",
                        Uuid::nil()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        assert_eq!(file_policy::RESOLUTION_COUNT.get(), 1);
    }

    #[tokio::test]
    async fn preview_headers_and_ranges_through_compression() {
        let tempdir = tempfile::tempdir().unwrap();
        let base = tempdir.path();
        let contents = b"0123456789abcdef".repeat(256);
        for name in [
            "page.html",
            "drawing.svg",
            "paper.pdf",
            "movie.mp4",
            "unknown.bin",
            "data.xml",
        ] {
            fs::write(base.join(name), &contents).unwrap();
        }
        let id = Uuid::nil();
        let prefix = format!("/api/workspaces/{id}/files/preview/");
        let app = preview_app(base.to_path_buf());
        for (name, content_type, disposition) in [
            ("page.html", "text/html; charset=utf-8", "inline"),
            ("drawing.svg", "image/svg+xml", "inline"),
            ("paper.pdf", "application/pdf", "inline"),
            ("movie.mp4", "video/mp4", "inline"),
            ("unknown.bin", "application/octet-stream", "attachment"),
            ("data.xml", "text/plain; charset=utf-8", "inline"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("{prefix}{name}"))
                        .header(header::HOST, "miguel.bettercoding.io")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{name}");
            assert!(!response.headers().contains_key(header::LOCATION));
            assert_eq!(response.headers()[header::CONTENT_TYPE], content_type);
            assert_eq!(
                response.headers()[header::CONTENT_DISPOSITION],
                format!("{disposition}; filename*=UTF-8''{name}")
            );
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(
                response.headers()[header::X_CONTENT_TYPE_OPTIONS],
                "nosniff"
            );
            let csp = response
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .map(|v| v.to_str().unwrap());
            match name {
                "page.html" => {
                    let csp = csp.unwrap();
                    assert!(csp.contains(&format!(
                        "script-src 'unsafe-inline' miguel.bettercoding.io{prefix};"
                    )));
                    assert!(csp.contains("sandbox allow-scripts allow-modals;"));
                    assert!(!csp.contains("allow-same-origin"));
                }
                "drawing.svg" => assert!(!csp.unwrap().contains("script-src")),
                _ => assert!(csp.is_none(), "{name}"),
            }
            assert_eq!(
                axum::body::to_bytes(response.into_body(), contents.len())
                    .await
                    .unwrap(),
                contents
            );
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("{prefix}{name}"))
                        .header(header::RANGE, "bytes=0-9")
                        .header(header::ACCEPT_ENCODING, "gzip")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT, "{name}");
            assert_eq!(
                response.headers()[header::CONTENT_RANGE],
                format!("bytes 0-9/{}", contents.len())
            );
            if matches!(name, "paper.pdf" | "movie.mp4") {
                assert_eq!(response.headers()[header::CONTENT_ENCODING], "identity");
            } else {
                assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
            }
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 10)
                    .await
                    .unwrap(),
                &contents[..10]
            );
        }
        let response = app
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri(format!("{prefix}page.html"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            contents.len().to_string()
        );
        assert!(
            axum::body::to_bytes(response.into_body(), 0)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn preview_serves_empty_file_to_range_request_as_ok() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(tempdir.path().join("empty.md"), b"").unwrap();
        let response = preview_app(tempdir.path().to_path_buf())
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/workspaces/{}/files/preview/empty.md",
                        Uuid::nil()
                    ))
                    .header(header::RANGE, "bytes=0-1048575")
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::CONTENT_RANGE));
        assert!(
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .is_none_or(|length| length == "0")
        );
        assert!(
            axum::body::to_bytes(response.into_body(), 1)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn preview_media_preserves_full_representation_through_compression() {
        let tempdir = tempfile::tempdir().unwrap();
        let contents = b"seekable workspace media".repeat(256);
        let app = preview_app(tempdir.path().to_path_buf());
        for name in [
            "movie.mp4",
            "sound.mp3",
            "paper.pdf",
            "font.woff",
            "font.woff2",
        ] {
            fs::write(tempdir.path().join(name), &contents).unwrap();
            let uri = format!("/api/workspaces/{}/files/preview/{name}", Uuid::nil());
            for range in [false, true] {
                let mut request = Request::builder()
                    .uri(&uri)
                    .header(header::ACCEPT_ENCODING, "gzip");
                if range {
                    request = request.header(header::RANGE, "bytes=0-9");
                }
                let response = app
                    .clone()
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    if range {
                        StatusCode::PARTIAL_CONTENT
                    } else {
                        StatusCode::OK
                    }
                );
                assert_eq!(response.headers()[header::CONTENT_ENCODING], "identity");
                assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
                let expected = if range {
                    &contents[..10]
                } else {
                    &contents[..]
                };
                assert_eq!(
                    response.headers()[header::CONTENT_LENGTH],
                    expected.len().to_string()
                );
                if range {
                    assert_eq!(
                        response.headers()[header::CONTENT_RANGE],
                        format!("bytes 0-9/{}", contents.len())
                    );
                }
                assert_eq!(
                    axum::body::to_bytes(response.into_body(), contents.len())
                        .await
                        .unwrap(),
                    expected
                );
            }
        }
    }

    #[tokio::test]
    async fn preview_opens_git_and_rejects_traversal_and_directories_without_redirects() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::create_dir(tempdir.path().join("folder")).unwrap();
        fs::create_dir(tempdir.path().join(".git")).unwrap();
        fs::write(tempdir.path().join(".git/config"), "secret").unwrap();
        let app = preview_app(tempdir.path().to_path_buf());
        for (path, status) in [
            ("%2e%2e/escape", StatusCode::BAD_REQUEST),
            (".git/config", StatusCode::OK),
            ("folder", StatusCode::NOT_FOUND),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/api/workspaces/{}/files/preview/{path}",
                            Uuid::nil()
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{path}");
            assert!(!response.headers().contains_key(header::LOCATION));
        }
    }

    /// Test routes that call the production list, download and link helpers.
    fn files_app(base: PathBuf) -> Router {
        Router::new()
            .route(
                "/list",
                get(
                    |State(base): State<PathBuf>, Query(query): Query<PathQuery>| async move {
                        let listing = list_dir(&base, &base, &query.path, false).await?;
                        Ok::<_, ApiError>(ResponseJson(
                            ApiResponse::<WorkspaceDirListing>::success(listing),
                        ))
                    },
                ),
            )
            .route(
                "/download",
                get(
                    |State(base): State<PathBuf>, Query(query): Query<PathQuery>| async move {
                        let guard = Arc::new(RwLock::new(())).read_owned().await;
                        download_response(&base, &query.path, guard, false).await
                    },
                ),
            )
            .route(
                "/link",
                get(
                    |State(base): State<PathBuf>,
                     Query(query): Query<PathQuery>,
                     headers: HeaderMap| async move {
                        let link = link_for(&base, Uuid::nil(), &query.path, &headers)?;
                        Ok::<_, ApiError>(ResponseJson(ApiResponse::<WorkspaceFileLink>::success(
                            link,
                        )))
                    },
                ),
            )
            .with_state(base)
    }

    /// A canonical temp workspace with secret files next to ordinary ones.
    fn secret_workspace() -> (tempfile::TempDir, PathBuf) {
        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        fs::create_dir_all(base.join("config")).unwrap();
        fs::create_dir_all(base.join(".claude")).unwrap();
        for name in [
            ".env",
            "readme.md",
            "config/.env",
            "config/server.key",
            "config/id_rsa",
            "config/app.toml",
            ".claude/settings.local.json",
            ".claude/other.json",
        ] {
            fs::write(base.join(name), b"value").unwrap();
        }
        (tempdir, base)
    }

    async fn get_response(app: &Router, uri: &str) -> Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::HOST, "localhost:4111")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn listed_names(app: &Router, path: &str) -> Vec<String> {
        let response = get_response(app, &format!("/list?path={path}")).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        json["data"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap().to_string())
            .collect()
    }

    async fn body_bytes(response: Response) -> Bytes {
        axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn list_shows_secret_and_dot_files() {
        let (_tempdir, base) = secret_workspace();
        let app = files_app(base);
        assert_eq!(
            listed_names(&app, "").await,
            [".claude", "config", ".env", "readme.md"]
        );
        assert_eq!(
            listed_names(&app, "config").await,
            [".env", "app.toml", "id_rsa", "server.key"]
        );
        assert_eq!(
            listed_names(&app, ".claude").await,
            ["other.json", "settings.local.json"]
        );
    }

    #[tokio::test]
    async fn preview_opens_secret_files() {
        let (_tempdir, base) = secret_workspace();
        let app = preview_app(base);
        let prefix = format!("/api/workspaces/{}/files/preview", Uuid::nil());
        for path in [
            ".env",
            "config/server.key",
            ".claude/settings.local.json",
            ".claude/other.json",
        ] {
            let response = get_response(&app, &format!("{prefix}/{path}")).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(body_bytes(response).await, "value", "{path}");
        }
    }

    #[tokio::test]
    async fn dot_file_preview_is_inline_text() {
        let (_tempdir, base) = secret_workspace();
        let response = get_response(
            &preview_app(base),
            &format!("/api/workspaces/{}/files/preview/.env", Uuid::nil()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            "inline; filename*=UTF-8''.env"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refused_paths_preview_as_plain_text() {
        let (_tempdir, base) = secret_workspace();
        fs::create_dir(base.join("docs")).unwrap();
        std::os::unix::fs::symlink("../.env", base.join("docs/x.js")).unwrap();
        fs::write(base.join("secrets.js"), b"value").unwrap();
        fs::write(base.join("readme.js"), b"value").unwrap();
        let app = preview_app(base);
        for (path, content_type) in [
            ("docs/x.js", "text/plain; charset=utf-8"),
            ("secrets.js", "text/plain; charset=utf-8"),
            ("readme.js", "text/javascript; charset=utf-8"),
        ] {
            let response = get_response(
                &app,
                &format!("/api/workspaces/{}/files/preview/{path}", Uuid::nil()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let headers = response.headers();
            assert_eq!(headers[header::CONTENT_TYPE], content_type, "{path}");
            assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert!(
                headers[header::CONTENT_DISPOSITION]
                    .to_str()
                    .unwrap()
                    .starts_with("inline;"),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn host_relay_requests_keep_refusals() {
        let (_tempdir, base) = secret_workspace();
        let preview_base = base.clone();
        let app =
            Router::new()
                .route(
                    "/preview/{*path}",
                    get(
                        move |Extension(HostRelayed(relayed)): Extension<HostRelayed>,
                              RoutePath(path): RoutePath<String>,
                              request: Request| {
                            let base = preview_base.clone();
                            async move {
                                serve_preview(&base, &path, Uuid::nil(), request, relayed).await
                            }
                        },
                    ),
                )
                .layer(from_fn(guard_relay_requests));
        let marker = relay_webrtc::WEBRTC_RELAY_HEADER;
        for (path, header, status) in [
            (".env", None, StatusCode::OK),
            (".env", Some(marker), StatusCode::FORBIDDEN),
            ("readme.md", Some(marker), StatusCode::OK),
            (
                "readme.md",
                Some(relay_client::RELAY_HEADER),
                StatusCode::FORBIDDEN,
            ),
        ] {
            let mut request = Request::builder().uri(format!("/preview/{path}"));
            if let Some(header) = header {
                request = request.header(header, "1");
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{path} {header:?}");
        }
        let listing = list_dir(&base, &base, "", true).await.unwrap();
        let listed: Vec<_> = listing.entries.iter().map(|entry| &entry.name).collect();
        assert_eq!(listed, ["config", "readme.md"]);
        let mut archive = zip::ZipArchive::new(build_zip(&base, true).unwrap()).unwrap();
        let mut zipped: Vec<_> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().to_string())
            .collect();
        zipped.sort();
        assert_eq!(zipped, ["config/app.toml", "readme.md"]);
    }

    #[tokio::test]
    async fn download_opens_secret_files() {
        let (_tempdir, base) = secret_workspace();
        let app = files_app(base);
        for path in [
            ".env",
            "config/id_rsa",
            ".claude/settings.local.json",
            ".claude/other.json",
        ] {
            let response = get_response(&app, &format!("/download?path={path}")).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(body_bytes(response).await, "value", "{path}");
        }
    }

    #[tokio::test]
    async fn viewer_opens_dot_and_gitignored_files() {
        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        fs::create_dir_all(base.join("build")).unwrap();
        fs::create_dir_all(base.join(".scratch")).unwrap();
        fs::write(base.join(".gitignore"), "build/\n.scratch/\n").unwrap();
        fs::write(base.join("build/out.txt"), "built output").unwrap();
        fs::write(base.join(".scratch/notes.md"), "scratch notes").unwrap();
        fs::write(base.join(".env"), "DUMMY=1").unwrap();
        assert_eq!(
            listed_names(&files_app(base.clone()), "").await,
            [".scratch", "build", ".env", ".gitignore"]
        );
        let app = preview_app(base);
        for (path, contents) in [
            (".scratch/notes.md", "scratch notes"),
            ("build/out.txt", "built output"),
        ] {
            let response = get_response(
                &app,
                &format!("/api/workspaces/{}/files/preview/{path}", Uuid::nil()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(body_bytes(response).await, contents, "{path}");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn list_and_zip_skip_non_utf8_names() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        fs::write(base.join(OsStr::from_bytes(b"name\xff.txt")), "invalid").unwrap();
        fs::write(base.join("name\u{FFFD}.txt"), "valid").unwrap();
        let listing = list_dir(&base, &base, "", false).await.unwrap();
        let listed: Vec<_> = listing.entries.iter().map(|entry| &entry.name).collect();
        assert_eq!(listed, ["name\u{FFFD}.txt"]);
        let mut archive = zip::ZipArchive::new(build_zip(&base, false).unwrap()).unwrap();
        assert_eq!(archive.len(), 1);
        let mut entry = archive.by_index(0).unwrap();
        assert_eq!(entry.name(), "name\u{FFFD}.txt");
        let mut contents = String::new();
        entry.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "valid");
    }

    #[tokio::test]
    async fn upload_refuses_secret_names_before_existence_check() {
        let (_tempdir, base) = secret_workspace();
        for overwrite in [false, true] {
            for (folder, name) in [
                ("", ".env"),
                ("", ".git"),
                ("config", "server.key"),
                (".claude", "settings.local.json"),
                ("config", "new.KEY"),
            ] {
                let err = upload_name(&base.join(folder), &[folder], name, overwrite)
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err, ApiError::Forbidden(_)),
                    "{folder}/{name} overwrite={overwrite}"
                );
                assert!(!err.to_string().contains(name), "{err}");
            }
        }
        assert!(matches!(
            upload_name(&base, &[""], "readme.md", false).await,
            Err(ApiError::Conflict(_))
        ));
        assert_eq!(
            upload_name(&base.join(".claude"), &[".claude"], "other.json", true)
                .await
                .unwrap(),
            "other.json"
        );
        assert_eq!(
            upload_name(
                &base.join("config"),
                &["config"],
                "settings.local.json",
                false
            )
            .await
            .unwrap(),
            "settings.local.json"
        );
    }

    /// Upload `name` into `folder` with overwrite=true through the production
    /// upload body and return the status.
    async fn upload_status(base: &Path, folder: &str, name: &str) -> StatusCode {
        let root = base.to_path_buf();
        let app = Router::new().route(
            "/upload",
            post(
                move |Query(query): Query<UploadQuery>, multipart: Multipart| async move {
                    upload_response(&root, &root, query, multipart).await
                },
            ),
        );
        let body = format!(
            "--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\r\nreplaced\r\n--x--\r\n"
        );
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/upload?path={folder}&overwrite=true"))
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=x")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    #[tokio::test]
    async fn upload_handler_refuses_secret_overwrite_and_keeps_bytes() {
        let (_tempdir, base) = secret_workspace();
        for (folder, name) in [
            (".", ".env"),
            ("config", ".env"),
            (".claude", "settings.local.json"),
        ] {
            assert_eq!(
                upload_status(&base, folder, name).await,
                StatusCode::FORBIDDEN,
                "{folder}/{name}"
            );
            assert_eq!(fs::read(base.join(folder).join(name)).unwrap(), b"value");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn upload_refuses_claude_settings_through_symlinked_folder() {
        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        fs::create_dir(base.join("config")).unwrap();
        fs::write(base.join("config/settings.local.json"), b"value").unwrap();
        std::os::unix::fs::symlink(base.join("config"), base.join(".claude")).unwrap();
        assert_eq!(
            upload_status(&base, ".claude", "settings.local.json").await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            fs::read(base.join("config/settings.local.json")).unwrap(),
            b"value"
        );
    }

    #[tokio::test]
    async fn upload_refuses_denied_target_folder() {
        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        for folder in [".git", ".git/hooks", "node_modules"] {
            fs::create_dir_all(base.join(folder)).unwrap();
        }
        for folder in [".git/hooks", ".git", "node_modules"] {
            assert_eq!(
                upload_status(&base, folder, "new.txt").await,
                StatusCode::FORBIDDEN,
                "{folder}"
            );
        }
        assert_eq!(fs::read_dir(base.join(".git/hooks")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(base.join(".git")).unwrap().count(), 1);
        assert_eq!(fs::read_dir(base.join("node_modules")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn link_refuses_secret_files() {
        let (_tempdir, base) = secret_workspace();
        let app = files_app(base);
        for path in [".env", "config/server.key"] {
            let response = get_response(&app, &format!("/link?path={path}")).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        }
        let response = get_response(&app, "/link?path=readme.md").await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    fn inputs_app(base: PathBuf) -> Router {
        Router::new().route(
            "/inputs",
            put(move |Query(query): Query<InputQuery>, body: Bytes| {
                let base = base.clone();
                async move { input_response(&base, Uuid::nil(), &query.name, &body).await }
            }),
        )
    }

    #[tokio::test]
    async fn inputs_validate_json_and_write_exact_bytes_atomically() {
        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        let app = inputs_app(base.clone());
        for (name, body, status) in [
            ("../escape", "{}".to_string(), StatusCode::BAD_REQUEST),
            ("valid", "invalid JSON".to_string(), StatusCode::BAD_REQUEST),
            ("credentials", "{}".to_string(), StatusCode::FORBIDDEN),
            ("auth", "{}".to_string(), StatusCode::FORBIDDEN),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(format!("/inputs?name={name}"))
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status);
        }
        assert!(!base.join(UPLOADS_DIR).exists());
        let path = format!("{UPLOADS_DIR}/inputs/answers.json");
        for body in ["{ \"answer\": 42 }\n", "[true, null, 7]\n"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri("/inputs?name=answers")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json["data"]["path"], path);
            assert_eq!(json["data"]["size_bytes"], body.len());
            assert_eq!(fs::read(base.join(&path)).unwrap(), body.as_bytes());
        }
        assert_gitignored(&base.join(UPLOADS_DIR));
        assert_eq!(
            fs::read_dir(base.join(UPLOADS_DIR).join("inputs"))
                .unwrap()
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inputs_refuse_symlink_and_regular_file_directories() {
        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        let uploads = seed_upload_dir(&base, UPLOADS_DIR);
        let outside = tempfile::tempdir().unwrap();
        let inputs = uploads.join("inputs");
        std::os::unix::fs::symlink(outside.path(), &inputs).unwrap();
        let app = inputs_app(base.clone());
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri("/inputs?name=answers")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
            fs::remove_file(&inputs).unwrap();
            fs::write(&inputs, b"keep").unwrap();
        }
    }

    #[test]
    fn preview_url_segments_use_disposition_encoding() {
        assert_eq!(percent_encode("a b#?%.html"), "a%20b%23%3F%25.html");
        assert_eq!(percent_encode("café.html"), "caf%C3%A9.html");
    }

    fn seed_upload_dir(base: &Path, name: &str) -> PathBuf {
        let path = base.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(".gitignore"), GITIGNORE_CONTENTS).unwrap();
        path
    }

    fn assert_gitignored(path: &Path) {
        let metadata = fs::symlink_metadata(path.join(".gitignore")).unwrap();
        assert!(metadata.file_type().is_file());
        assert_eq!(
            fs::read_to_string(path.join(".gitignore")).unwrap(),
            GITIGNORE_CONTENTS
        );
    }

    fn gitignore_backups(path: &Path) -> Vec<PathBuf> {
        let mut backups = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|entry| {
                entry
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".gitignore.bak."))
            })
            .collect::<Vec<_>>();
        backups.sort();
        backups
    }

    /// Compressed downloads deliver every file byte through the production layer.
    /// Both download_file and download_zip stream through guarded_file_body.
    #[tokio::test]
    async fn compressed_downloads_complete() {
        use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder};
        use tokio::io::AsyncReadExt;
        use tower::ServiceExt;
        use tower_http::compression::CompressionLayer;

        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path().join("download.bin");
        let contents = b"complete compressed workspace download\n".repeat(128);
        fs::write(&path, &contents).unwrap();
        let filesystem_lock = Arc::new(RwLock::new(()));
        let handler_lock = filesystem_lock.clone();
        let app = Router::new()
            .route(
                "/download",
                get(move || {
                    let path = path.clone();
                    let filesystem_lock = handler_lock.clone();
                    async move {
                        let guard = filesystem_lock.read_owned().await;
                        let file = tokio::fs::File::open(path).await.unwrap();
                        let len = file.metadata().await.unwrap().len();
                        Response::builder()
                            .header(header::CONTENT_TYPE, "application/octet-stream")
                            .header(header::CONTENT_LENGTH, len)
                            .body(guarded_file_body(file, guard))
                            .unwrap()
                    }
                }),
            )
            .layer(CompressionLayer::new());

        for encoding in ["gzip", "br"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/download")
                        .header(header::ACCEPT_ENCODING, encoding)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.headers()[header::CONTENT_ENCODING], encoding);
            assert!(filesystem_lock.try_write().is_err());
            let compressed = axum::body::to_bytes(response.into_body(), contents.len())
                .await
                .unwrap();
            let mut decoded = Vec::new();
            match encoding {
                "gzip" => GzipDecoder::new(&compressed[..])
                    .read_to_end(&mut decoded)
                    .await
                    .unwrap(),
                "br" => BrotliDecoder::new(&compressed[..])
                    .read_to_end(&mut decoded)
                    .await
                    .unwrap(),
                _ => unreachable!(),
            };
            assert_eq!(decoded, contents, "{encoding}");
            assert!(filesystem_lock.try_write().is_ok());
        }
    }

    #[tokio::test]
    async fn uploads_dir_resolver_creates_new_dir_when_neither_exists() {
        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        let expected = base.join(UPLOADS_DIR);

        let resolved = resolve_uploads_dir(&base).await.unwrap();

        assert_eq!(resolved, expected);
        assert!(expected.is_dir());
        assert_gitignored(&expected);
    }

    #[tokio::test]
    async fn uploads_dir_resolver_returns_new_only_dir_untouched() {
        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        let expected = seed_upload_dir(&base, UPLOADS_DIR);
        fs::write(expected.join("new.txt"), b"new data").unwrap();
        fs::remove_file(expected.join(".gitignore")).unwrap();

        let resolved = resolve_uploads_dir(&base).await.unwrap();

        assert_eq!(resolved, expected);
        assert!(expected.is_dir());
        assert_gitignored(&expected);
        assert_eq!(fs::read(expected.join("new.txt")).unwrap(), b"new data");
    }

    #[tokio::test]
    async fn uploads_dir_resolver_preserves_regular_gitignore_contents() {
        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        let expected = seed_upload_dir(&base, UPLOADS_DIR);
        fs::write(expected.join(".gitignore"), b"*.secret\n").unwrap();

        let resolved = resolve_uploads_dir(&base).await.unwrap();

        assert_eq!(resolved, expected);
        assert_eq!(
            fs::read_to_string(expected.join(".gitignore")).unwrap(),
            "*.secret\n"
        );
    }

    #[tokio::test]
    async fn uploads_dir_resolver_preserves_gitignore_directory_as_backup() {
        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        let expected = seed_upload_dir(&base, UPLOADS_DIR);
        let gitignore = expected.join(".gitignore");
        fs::remove_file(&gitignore).unwrap();
        fs::create_dir(&gitignore).unwrap();
        fs::write(gitignore.join("nested"), b"not an ignore file").unwrap();

        let resolved = resolve_uploads_dir(&base).await.unwrap();

        assert_eq!(resolved, expected);
        let backups = gitignore_backups(&expected);
        assert_eq!(backups.len(), 1);
        assert_eq!(
            fs::read(backups[0].join("nested")).unwrap(),
            b"not an ignore file"
        );
        assert_gitignored(&expected);
    }

    #[tokio::test]
    async fn uploads_dir_resolver_preserves_existing_gitignore_backup_without_clobbering() {
        let tempdir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        let expected = seed_upload_dir(&base, UPLOADS_DIR);
        let gitignore = expected.join(".gitignore");
        fs::remove_file(&gitignore).unwrap();
        fs::create_dir(&gitignore).unwrap();
        fs::write(gitignore.join("nested"), b"preserve me").unwrap();
        let existing_backup = expected.join(".gitignore.bak.00000000-0000-0000-0000-000000000000");
        fs::create_dir(&existing_backup).unwrap();
        fs::write(existing_backup.join("nested"), b"existing backup").unwrap();

        let resolved = resolve_uploads_dir(&base).await.unwrap();

        assert_eq!(resolved, expected);
        let backups = gitignore_backups(&expected);
        assert_eq!(backups.len(), 2);
        assert_eq!(
            fs::read(existing_backup.join("nested")).unwrap(),
            b"existing backup"
        );
        let new_backup = backups
            .iter()
            .find(|backup| **backup != existing_backup)
            .unwrap();
        assert_eq!(fs::read(new_backup.join("nested")).unwrap(), b"preserve me");
        assert_gitignored(&expected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn uploads_dir_resolver_preserves_gitignore_symlink_as_backup() {
        use std::os::unix::fs::symlink;

        let tempdir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        let expected = seed_upload_dir(&base, UPLOADS_DIR);
        let gitignore = expected.join(".gitignore");
        let outside_file = outside.path().join("outside-ignore");
        fs::write(&outside_file, b"outside data").unwrap();
        fs::remove_file(&gitignore).unwrap();
        symlink(&outside_file, &gitignore).unwrap();

        let resolved = resolve_uploads_dir(&base).await.unwrap();

        assert_eq!(resolved, expected);
        assert_gitignored(&expected);
        let backups = gitignore_backups(&expected);
        assert_eq!(backups.len(), 1);
        let backup = &backups[0];
        assert!(
            fs::symlink_metadata(backup)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(backup).unwrap(), outside_file);
        assert_eq!(fs::read(outside_file).unwrap(), b"outside data");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn uploads_dir_resolver_rejects_current_symlink_outside_workspace() {
        use std::os::unix::fs::symlink;

        let tempdir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tempdir.path()).unwrap();
        let current = base.join(UPLOADS_DIR);
        symlink(outside.path(), &current).unwrap();

        let error = resolve_uploads_dir(&base).await.unwrap_err();

        assert!(matches!(error, ApiError::BadRequest(_)));
        assert!(
            fs::symlink_metadata(current)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!outside.path().join(".gitignore").exists());
    }

    #[test]
    fn workspace_filesystem_lock_prunes_dead_entries() {
        let first_tempdir = tempfile::tempdir().unwrap();
        let first_base = fs::canonicalize(first_tempdir.path()).unwrap();
        let first_lock = workspace_filesystem_lock(&first_base);
        drop(first_lock);

        let second_tempdir = tempfile::tempdir().unwrap();
        let second_base = fs::canonicalize(second_tempdir.path()).unwrap();
        let second_lock = workspace_filesystem_lock(&second_base);

        let locks = WORKSPACE_FILESYSTEM_LOCKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(!locks.contains_key(&first_base));
        assert!(locks.get(&second_base).and_then(Weak::upgrade).is_some());
        drop(locks);
        drop(second_lock);
    }

    #[test]
    fn attachment_disposition_is_injection_proof() {
        // CRLF + quote in a malicious filename must be percent-encoded away.
        let d = attachment_disposition("evil\r\nSet-Cookie: x=\"y\".txt");
        assert!(d.starts_with("attachment; filename*=UTF-8''"));
        assert!(!d.contains('\r'));
        assert!(!d.contains('\n'));
        assert!(!d.contains('"'));
        // unreserved chars survive; the ".txt" extension stays readable
        assert!(d.contains(".txt"));
        // a plain name round-trips its safe chars
        assert_eq!(
            attachment_disposition("report.csv"),
            "attachment; filename*=UTF-8''report.csv"
        );
    }

    #[test]
    fn build_zip_includes_dot_files_and_skips_git_node_modules_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("keep.txt"), b"hello").unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/inner.txt"), b"world").unwrap();
        fs::create_dir_all(root.join(".git/hooks")).unwrap();
        fs::write(root.join(".git/hooks/post-checkout"), b"#!/bin/sh\n").unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), b"x").unwrap();
        fs::write(root.join(".secret"), b"shh").unwrap();
        for secret in [".env", "server.key", "id_rsa", "sub/.env", "sub/server.key"] {
            fs::write(root.join(secret), b"secret").unwrap();
        }
        fs::create_dir_all(root.join(".claude")).unwrap();
        fs::write(root.join(".claude/settings.local.json"), b"{}").unwrap();
        fs::write(root.join(".claude/other.json"), b"{}").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("keep.txt"), root.join("link.txt")).unwrap();

        let zip_names = |root: &Path| -> std::collections::BTreeSet<String> {
            let file = build_zip(root, false).unwrap();
            let mut archive = zip::ZipArchive::new(file).unwrap();
            (0..archive.len())
                .map(|i| archive.by_index(i).unwrap().name().to_string())
                .collect()
        };
        let set = |names: &[&str]| -> std::collections::BTreeSet<String> {
            names.iter().map(|name| name.to_string()).collect()
        };

        // Dot and secret files are archived; `.git`, `node_modules` and
        // symlinks are not.
        assert_eq!(
            zip_names(root),
            set(&[
                "keep.txt",
                "sub/inner.txt",
                ".secret",
                ".env",
                "server.key",
                "id_rsa",
                "sub/.env",
                "sub/server.key",
                ".claude/settings.local.json",
                ".claude/other.json",
            ])
        );
        assert_eq!(
            zip_names(&root.join(".claude")),
            set(&["other.json", "settings.local.json"])
        );
    }

    #[test]
    fn zip_entry_name_rejects_backslash_and_traversal() {
        let root = Path::new("/base");
        assert_eq!(
            zip_entry_name(root, Path::new("/base/a/b.txt")).unwrap(),
            "a/b.txt"
        );
        // A Unix filename containing a backslash must be rejected, never
        // rewritten into a "/" separator (zip-slip on extraction).
        assert!(zip_entry_name(root, Path::new("/base/..\\evil.txt")).is_err());
    }
}
