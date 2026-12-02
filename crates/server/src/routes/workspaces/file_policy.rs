//! Centralized path-safety + denylist + size policy for the workspace Files
//! feature (`/api/workspaces/{id}/files`).
//!
//! Every list/download/zip/upload handler routes filesystem access through these
//! helpers so the rules live in exactly one auditable place. The core guarantee:
//! a caller-supplied relative path can never escape the workspace worktree root
//! or follow a symlink out of bounds. The viewer reads ([`resolve_viewer_path`])
//! open every name inside the root, including dot files, `.git`, `node_modules`
//! and secret file names. Writes and share links ([`resolve_existing_path`])
//! refuse git/control directories and secret file names (see `is_refused` in
//! `crates/utils/src/path.rs`).
//!
//! These helpers return `Result<_, ApiError>`; `ApiError` is a large enum, so
//! `clippy::result_large_err` is allowed module-wide (matching `error.rs`'s
//! per-fn allows) rather than boxing it through every call site.
#![allow(clippy::result_large_err)]

use std::{
    ffi::OsStr,
    path::{Component, Path, PathBuf},
};

use services::services::file::FileError;
// The refused-name rule is shared with the workspace diff stream (crates/git).
pub use utils::path::{is_denied_component, is_refused, is_secret_name};
use uuid::Uuid;

use crate::error::ApiError;

/// Git-ignored directory that uploads land in by default.
pub const UPLOADS_DIR: &str = ".bettercoding-uploads";

// --- Caps (tunable). Concrete limits, never `DefaultBodyLimit::disable()`. ---

/// Max directory entries returned by a single `list` call before truncation.
pub const MAX_LIST_ENTRIES: usize = 2000;
/// Max bytes accepted for a single uploaded file (streaming abort past this).
pub const MAX_UPLOAD_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Max total multipart request body (axum `DefaultBodyLimit`).
pub const MAX_UPLOAD_REQUEST_BYTES: usize = 5 * 1024 * 1024 * 1024;
/// Max number of files accepted in a single upload request.
pub const MAX_UPLOAD_FILES: usize = 50;
/// Max JSON body accepted by a workspace input write.
pub const MAX_INPUT_BYTES: usize = 256 * 1024;
/// Max length (bytes) of an uploaded file's basename.
pub const MAX_FILENAME_LEN: usize = 255;
/// Max entries included in a generated zip before the archive fails loudly.
pub const MAX_ZIP_ENTRIES: usize = 10_000;
/// Max total uncompressed bytes in a generated zip before it fails loudly.
pub const MAX_ZIP_UNCOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The 403 for a refused name. The text is fixed so a symlink never reveals
/// the name it resolves to.
pub fn refused_error() -> ApiError {
    ApiError::Forbidden("Access to this file is not allowed".to_string())
}

/// True for dotfiles/dot-dirs. The upload drop folder is exempt so users can
/// browse what they uploaded.
pub fn is_hidden(name: &str) -> bool {
    name.starts_with('.') && name != UPLOADS_DIR
}

/// [`is_refused`] plus credential files that only relayed requests (tunnel,
/// WebRTC and their preview-proxy hops) refuse; local reads open them. A
/// refused directory refuses its whole subtree. Case-insensitive, as
/// [`is_refused`].
pub fn is_refused_remote(parent: Option<&str>, name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let parent = parent.map(str::to_ascii_lowercase);
    is_refused(parent.as_deref(), name)
        || matches!(
            lower.as_str(),
            // Folders: SSH keys under any name and host config, GnuPG keyrings,
            // AWS and Azure CLI credentials and token caches, kubeconfigs.
            ".ssh" | ".gnupg" | ".aws" | ".azure" | ".kube"
            // Terraform CLI, Vault, MySQL, s3cmd, boto, legacy Docker and
            // rclone credentials.
                | ".terraformrc"
                | "terraform.rc"
                | ".vault-token"
                | ".my.cnf"
                | ".s3cfg"
                | ".boto"
                | ".dockercfg"
                | "rclone.conf"
        )
        // Wrangler local secrets and kubeconfigs outside `.kube`.
        || lower.starts_with(".dev.vars")
        || lower.contains("kubeconfig")
        || lower.contains("kube_config")
        // Terraform variables, state and plans can hold plain-text secrets.
        || lower.contains(".tfstate")
        || lower.contains(".tfvars")
        || lower.ends_with(".tfplan")
        || lower == "tfplan"
        // KeePass databases and copies that keep the `.kdbx` extension.
        || lower.contains(".kdbx")
        || lower.ends_with(".kdb")
        // Docker registry auths, GitHub CLI tokens, the gcloud folder, hub token.
        || matches!(
            (parent.as_deref(), lower.as_str()),
            (Some(".docker"), "config.json")
                | (Some("gh"), "hosts.yml")
                | (Some(".config"), "gcloud" | "hub")
        )
}

/// Decides whether the component `name` under `parent` is refused.
type Refusal = fn(Option<&str>, &str) -> bool;

/// The viewer refuses no name.
fn refuse_nothing(_: Option<&str>, _: &str) -> bool {
    false
}

/// Check one path segment: 400 for non-UTF-8, then 403 if `refused` matches it
/// under `parent`. On success the segment becomes the next segment's parent.
fn refuse_segment<'a>(
    refused: Refusal,
    parent: &mut Option<&'a str>,
    seg: &'a OsStr,
) -> Result<(), ApiError> {
    let s = seg
        .to_str()
        .ok_or_else(|| ApiError::BadRequest("Invalid path encoding".to_string()))?;
    if refused(*parent, s) {
        return Err(refused_error());
    }
    *parent = Some(s);
    Ok(())
}

/// Run [`refuse_segment`] over the named segments of `path`, skipping `.`,
/// `..` and the root.
fn refuse_segments(refused: Refusal, path: &Path) -> Result<(), ApiError> {
    let mut parent = None;
    for comp in path.components() {
        if let Component::Normal(seg) = comp {
            refuse_segment(refused, &mut parent, seg)?;
        }
    }
    Ok(())
}

pub(super) fn is_refused_remote_path(path: &str) -> bool {
    refuse_segments(is_refused_remote, Path::new(path)).is_err()
}

/// Validate a caller-supplied relative path string. Rejects absolute paths,
/// `..`/root/prefix components, non-UTF-8 segments, and components that
/// `refused` matches. `.`/empty segments are ignored. Returns the cleaned
/// relative `PathBuf` (no filesystem access).
fn validate_relative(refused: Refusal, rel: &str) -> Result<PathBuf, ApiError> {
    let mut out = PathBuf::new();
    let mut parent = None;
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => {
                refuse_segment(refused, &mut parent, seg)?;
                out.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ApiError::BadRequest(
                    "Path traversal is not allowed".to_string(),
                ));
            }
        }
    }
    Ok(out)
}

/// Resolve `rel` under `base` with the refusing rule (see [`is_refused`]): the
/// target must exist. Used by upload targets, share links and input images.
/// Canonicalizes both sides and enforces containment. Any canonicalize error is
/// a hard reject (never falls back to the raw join). Returns the canonical
/// absolute path.
///
/// A residual check-then-open symlink TOCTOU remains (a worktree process could
/// swap a component to an escaping symlink after this returns). This is accepted
/// for the local single-user threat model — the user already owns the machine
/// and worktree, so escaping it grants no access they don't already have.
pub fn resolve_existing_path(base: &Path, rel: &str) -> Result<PathBuf, ApiError> {
    resolve_contained(base, rel, is_refused)
}

/// Resolve `rel` under `base` for a viewer READ (list/preview/download/zip):
/// the same traversal, non-UTF-8, containment and symlink-escape checks as
/// [`resolve_existing_path`], with no name refusal.
pub fn resolve_viewer_path(base: &Path, rel: &str) -> Result<PathBuf, ApiError> {
    resolve_contained(base, rel, refuse_nothing)
}

/// Resolve `rel` under `base` for a relayed viewer read: the checks of
/// [`resolve_existing_path`] with [`is_refused_remote`].
pub fn resolve_remote_path(base: &Path, rel: &str) -> Result<PathBuf, ApiError> {
    resolve_contained(base, rel, is_refused_remote)
}

#[cfg(test)]
thread_local! {
    pub(super) static RESOLUTION_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn resolve_contained(base: &Path, rel: &str, refused: Refusal) -> Result<PathBuf, ApiError> {
    #[cfg(test)]
    RESOLUTION_COUNT.with(|count| count.set(count.get() + 1));
    let cleaned = validate_relative(refused, rel)?;
    let joined = base.join(cleaned);

    let canonical =
        std::fs::canonicalize(&joined).map_err(|_| ApiError::File(FileError::NotFound))?;
    let canonical_base =
        std::fs::canonicalize(base).map_err(|_| ApiError::File(FileError::NotFound))?;

    if !canonical.starts_with(&canonical_base) {
        return Err(ApiError::File(FileError::NotFound));
    }

    // Re-check the *canonical* (symlink-resolved) components against the
    // refusal rule: a symlink under the worktree could resolve to `.git` or a
    // secret file while staying under canonical_base, bypassing validate_relative.
    let canonical_rel = canonical
        .strip_prefix(&canonical_base)
        .map_err(|_| ApiError::File(FileError::NotFound))?;
    refuse_segments(refused, canonical_rel)?;

    Ok(canonical)
}

/// True when the requested `rel` or the `served` path a resolver returned has
/// a refused component (see [`is_refused`]). `served` counts from
/// `canonical_base`; a path outside it counts as refused. This classifies one
/// resolution and does no filesystem lookup.
pub fn is_refused_target(canonical_base: &Path, rel: &str, served: &Path) -> bool {
    refuse_segments(is_refused, Path::new(rel)).is_err()
        || served
            .strip_prefix(canonical_base)
            .map_or(true, |inside| refuse_segments(is_refused, inside).is_err())
}

/// Resolve `rel` under `base` and require it to be an existing directory.
/// Used to validate an upload target directory.
pub fn resolve_existing_dir(base: &Path, rel: &str) -> Result<PathBuf, ApiError> {
    let path = resolve_existing_path(base, rel)?;
    if !path.is_dir() {
        return Err(ApiError::BadRequest(
            "Upload target is not a directory".to_string(),
        ));
    }
    Ok(path)
}

/// Reduce a multipart-supplied filename to a safe basename: strips any directory
/// components, rejects empty/`..`/separators/NUL, over-long names, and names
/// refused on their own or under any of `parents`, the names the target folder
/// goes by (see [`is_refused`]).
pub fn safe_basename(parents: &[&str], raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    let base = Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| ApiError::BadRequest("Invalid file name".to_string()))?;

    if base.is_empty()
        || base == "."
        || base == ".."
        || base.len() > MAX_FILENAME_LEN
        || base.contains('/')
        || base.contains('\\')
        || base.contains('\0')
    {
        return Err(ApiError::BadRequest("Invalid file name".to_string()));
    }
    if is_refused(None, base) || parents.iter().any(|&parent| is_refused(Some(parent), base)) {
        return Err(refused_error());
    }
    Ok(base.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewClass {
    Html,
    Svg,
    Inline,
    Attachment,
}

/// A known extension picks the format. A dot file with no known extension, such
/// as `.env` or `.gitignore`, previews as text. Every other name downloads.
pub fn preview_type(path: &Path) -> (&'static str, PreviewClass) {
    use PreviewClass::*;
    let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    let mime = match extension.to_ascii_lowercase().as_str() {
        "html" | "htm" => return ("text/html; charset=utf-8", Html),
        "svg" => return ("image/svg+xml", Svg),
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "txt" | "md" | "markdown" | "csv" | "tsv" | "log" | "yaml" | "yml" | "toml" | "xml"
        | "xhtml" | "ini" | "conf" | "rs" | "ts" | "tsx" | "jsx" | "py" | "sh" | "go" | "java"
        | "rb" | "c" | "h" | "cpp" | "sql" => "text/plain; charset=utf-8",
        _ if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with('.')) =>
        {
            "text/plain; charset=utf-8"
        }
        _ => return ("application/octet-stream", Attachment),
    };
    (mime, Inline)
}

const PREVIEW_SANDBOX: &str = "sandbox allow-scripts allow-modals";

pub fn preview_csp(class: PreviewClass, host: Option<&str>, workspace_id: Uuid) -> Option<String> {
    if !matches!(class, PreviewClass::Html | PreviewClass::Svg) {
        return None;
    }
    let scope = host.filter(|host| valid_preview_host(host));
    let preview = scope.map_or_else(
        || "'none'".to_string(),
        |host| format!("{host}/api/workspaces/{workspace_id}/files/preview/"),
    );
    let inputs = scope.map_or_else(
        || "'none'".to_string(),
        |host| format!("{host}/api/workspaces/{workspace_id}/files/inputs"),
    );
    let script = if class == PreviewClass::Html {
        format!(" script-src 'unsafe-inline' {preview};")
    } else {
        String::new()
    };
    Some(format!(
        "{PREVIEW_SANDBOX}; default-src 'none';{script} style-src 'unsafe-inline' {preview}; img-src {preview} data: blob:; media-src {preview} data: blob:; font-src {preview} data:; connect-src {preview} {inputs}; frame-src 'none'; worker-src 'none'; object-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'self'"
    ))
}

pub fn valid_input_slug(slug: &str) -> bool {
    (1..=64).contains(&slug.len())
        && slug.as_bytes()[0].is_ascii_alphanumeric()
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// Require a regular file, including for absolute agent-supplied link paths.
/// An absolute path under `base` is stripped lexically, so the refusal check
/// runs before any filesystem call and a refused name gets the same 403
/// whether or not it exists. A remainder with `..` gets the same name check
/// and then resolves on disk, as do absolute paths outside `base`.
pub fn resolve_link_path(base: &Path, path: &str) -> Result<PathBuf, ApiError> {
    let relative = if Path::new(path).is_absolute() {
        let inside = match Path::new(path).strip_prefix(base) {
            Ok(inside)
                if !inside
                    .components()
                    .any(|comp| matches!(comp, Component::ParentDir)) =>
            {
                inside.to_path_buf()
            }
            stripped => {
                if let Ok(inside) = stripped {
                    refuse_segments(is_refused, inside)?;
                }
                std::fs::canonicalize(path)
                    .map_err(|_| ApiError::File(FileError::NotFound))?
                    .strip_prefix(base)
                    .map_err(|_| ApiError::BadRequest("Path is outside the workspace".to_string()))?
                    .to_path_buf()
            }
        };
        inside
            .to_str()
            .ok_or_else(|| ApiError::BadRequest("Invalid path encoding".to_string()))?
            .to_string()
    } else {
        path.to_string()
    };
    let resolved = resolve_existing_path(base, &relative)?;
    if !resolved.is_file() {
        return Err(ApiError::File(FileError::NotFound));
    }
    Ok(resolved)
}

pub fn valid_preview_host(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-' | b'[' | b']'))
        && host.parse::<http::uri::Authority>().is_ok()
}

/// Select a public HTTP origin without trusting forwarded headers.
pub fn preview_base(allowed_origins: Option<&str>, host: Option<&str>) -> Option<String> {
    if let Some(origins) = allowed_origins {
        for origin in origins.split(',').map(str::trim) {
            let Ok(url) = url::Url::parse(origin) else {
                continue;
            };
            if matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
            {
                return Some(url.origin().ascii_serialization());
            }
        }
    }
    host.filter(|host| valid_preview_host(host))
        .map(|host| format!("http://{host}"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn refused_target_classifies_the_served_path() {
        let base = Path::new("/w");
        for (rel, served, refused) in [
            ("docs/x.js", "/w/.env", true),
            ("docs/x.js", "/w/node_modules/x.js", true),
            ("secrets.js", "/w/secrets.js", true),
            ("docs/x.js", "/elsewhere/x.js", true),
            ("readme.js", "/w/readme.js", false),
            ("docs/x.js", "/w/docs/readme.js", false),
        ] {
            assert_eq!(
                is_refused_target(base, rel, Path::new(served)),
                refused,
                "{rel} -> {served}"
            );
        }
    }

    #[test]
    fn remote_refusal_matches_credential_paths_by_segment() {
        for path in [
            "a/.kube/config",
            ".KUBE/cache/x",
            ".docker/config.json",
            "a/.config/gh/hosts.yml",
            ".ssh/config",
            ".ssh/deploy",
            ".dev.vars",
            ".dev.vars.production",
            "infra/prod.tfvars",
            "prod.tfvars.json",
            "PROD.TFVARS.JSON",
            "terraform.tfvars.bak",
            "prod.tfvars.json.bak",
            "prod.tfvars~",
            ".prod.tfvars.swp",
            "tfplan",
            "prod.tfplan",
            "terraform.tfstate",
            "terraform.tfstate.backup",
            "terraform.tfstate.backup.20261202",
            "terraform.tfstate.1700000000.backup",
            ".aws/sso/cache/token.json",
            ".config/gcloud/x/y",
            ".Config/GCloud/access_tokens.db",
            ".config/hub",
            ".terraformrc",
            "terraform.rc",
            "vault.KDBX",
            "vault.kdbx.bak",
            "vault.kdb",
            ".gnupg/pubring.kbx",
            ".azure/msal_token_cache.json",
            ".vault-token",
            ".my.cnf",
            ".s3cfg",
            ".boto",
            ".dockercfg",
            "rclone.conf",
            "kubeconfig.yaml",
            "infra/admin.kubeconfig",
            "admin.kubeconfig.yaml",
            "admin.kubeconfig.bak",
            "admin.kubeconfig~",
            "kind-kubeconfig",
            "prod-kubeconfig.yaml",
            "kube_config_cluster.yml",
            // The relay keeps every local refusal.
            "docs/.env",
            ".git/config",
        ] {
            assert!(
                refuse_segments(is_refused_remote, Path::new(path)).is_err(),
                "{path}"
            );
        }
        for path in [
            "README.md",
            "docs/config",
            "docker/config.json",
            ".config/gh/config.yml",
            "gcloud/notes.md",
            "kube/config",
            "dev.vars.md",
        ] {
            assert!(
                refuse_segments(is_refused_remote, Path::new(path)).is_ok(),
                "{path}"
            );
        }
    }

    #[test]
    fn preview_formats_follow_extension_and_dot_names() {
        for (name, expected, class) in [
            ("page.HTML", "text/html; charset=utf-8", PreviewClass::Html),
            (".page.html", "text/html; charset=utf-8", PreviewClass::Html),
            (".env", "text/plain; charset=utf-8", PreviewClass::Inline),
            (
                ".env.local",
                "text/plain; charset=utf-8",
                PreviewClass::Inline,
            ),
            (
                ".gitignore",
                "text/plain; charset=utf-8",
                PreviewClass::Inline,
            ),
            (
                "config/.npmrc",
                "text/plain; charset=utf-8",
                PreviewClass::Inline,
            ),
            (
                "id_rsa",
                "application/octet-stream",
                PreviewClass::Attachment,
            ),
            ("image.svg", "image/svg+xml", PreviewClass::Svg),
            ("file.pdf", "application/pdf", PreviewClass::Inline),
            ("video.mp4", "video/mp4", PreviewClass::Inline),
            (
                "data.xml",
                "text/plain; charset=utf-8",
                PreviewClass::Inline,
            ),
            (
                "page.xhtml",
                "text/plain; charset=utf-8",
                PreviewClass::Inline,
            ),
            (
                "unknown.bin",
                "application/octet-stream",
                PreviewClass::Attachment,
            ),
        ] {
            assert_eq!(preview_type(Path::new(name)), (expected, class), "{name}");
        }
    }

    #[test]
    fn document_csp_scopes_sources_and_sandboxes_scripts() {
        let id = Uuid::nil();
        let csp = preview_csp(PreviewClass::Html, Some("miguel.bettercoding.io"), id).unwrap();
        assert_eq!(
            csp.split(';').next().unwrap(),
            "sandbox allow-scripts allow-modals"
        );
        assert!(!csp.contains("allow-same-origin"));
        let preview = format!("miguel.bettercoding.io/api/workspaces/{id}/files/preview/");
        let inputs = format!("miguel.bettercoding.io/api/workspaces/{id}/files/inputs");
        assert!(csp.contains(&format!("script-src 'unsafe-inline' {preview};")));
        assert!(csp.contains(&format!("connect-src {preview} {inputs};")));
        assert!(csp.contains("frame-ancestors 'self'"));
        let svg = preview_csp(PreviewClass::Svg, Some("localhost:4111"), id).unwrap();
        assert!(!svg.contains("script-src"));
        assert!(svg.contains("default-src 'none'"));
        assert!(preview_csp(PreviewClass::Inline, Some("localhost"), id).is_none());
        for host in [
            None,
            Some("evil.com; script-src *"),
            Some("host/path"),
            Some(""),
        ] {
            let csp = preview_csp(PreviewClass::Html, host, id).unwrap();
            assert!(csp.contains("connect-src 'none' 'none';"));
            assert!(!csp.contains("/api/"));
        }
    }

    #[test]
    fn preview_link_base_selects_first_valid_origin_or_host() {
        assert_eq!(
            preview_base(
                Some(" invalid, https://miguel.bettercoding.io/, https://second.example "),
                Some("localhost:4111")
            ),
            Some("https://miguel.bettercoding.io".into())
        );
        assert_eq!(
            preview_base(
                Some("ftp://example.com, https://example.com/path"),
                Some("localhost:4111")
            ),
            Some("http://localhost:4111".into())
        );
        assert_eq!(
            preview_base(None, Some("[::1]:4111")),
            Some("http://[::1]:4111".into())
        );
        assert_eq!(preview_base(None, Some("host/path")), None);
        assert_eq!(preview_base(None, None), None);
    }

    #[test]
    fn input_slug_has_exact_alphabet_and_length() {
        for slug in ["a", "0", "answer_1-v2", &"a".repeat(64)] {
            assert!(valid_input_slug(slug), "{slug}");
        }
        for slug in [
            "",
            "A",
            "-a",
            "_a",
            "../a",
            "a/b",
            "a.b",
            "é",
            &"a".repeat(65),
        ] {
            assert!(!valid_input_slug(slug), "{slug}");
        }
    }

    #[test]
    fn links_require_regular_files_inside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        fs::write(base.join("page.html"), b"hello").unwrap();
        let absolute = base.join("page.html");
        assert_eq!(
            resolve_link_path(&base, absolute.to_str().unwrap()).unwrap(),
            absolute
        );
        assert_eq!(resolve_link_path(&base, "page.html").unwrap(), absolute);
        fs::create_dir(base.join("sub")).unwrap();
        let dotted = base.join("sub/../page.html");
        assert_eq!(
            resolve_link_path(&base, dotted.to_str().unwrap()).unwrap(),
            absolute
        );
        let outside = tempfile::NamedTempFile::new().unwrap();
        assert!(is_bad_request(
            &resolve_link_path(&base, outside.path().to_str().unwrap()).unwrap_err()
        ));
        assert!(resolve_link_path(&base, "").is_err());
    }

    #[test]
    fn absolute_link_refusal_does_not_depend_on_existence() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(base.join("sub")).unwrap();
        for exists in [false, true] {
            if exists {
                fs::write(base.join(".env"), b"x").unwrap();
            }
            for absolute in [base.join(".env"), base.join("sub/../.env")] {
                let err = resolve_link_path(&base, absolute.to_str().unwrap()).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    refused_error().to_string(),
                    "{} exists={exists}",
                    absolute.display()
                );
            }
        }
    }

    fn is_bad_request(err: &ApiError) -> bool {
        matches!(err, ApiError::BadRequest(_))
    }
    fn is_forbidden(err: &ApiError) -> bool {
        matches!(err, ApiError::Forbidden(_))
    }
    fn is_not_found(err: &ApiError) -> bool {
        matches!(err, ApiError::File(FileError::NotFound))
    }

    #[test]
    fn secret_names_match_case_insensitively() {
        for name in [
            ".env",
            ".env.local",
            ".ENV.production",
            "server.pem",
            "server.key",
            "SERVER.KEY",
            "id_rsa",
            "id_ed25519",
            "id_rsa.pub",
            "ID_RSA",
            "credentials",
            "credentials.json",
            "credentials-service",
            ".npmrc",
            ".netrc",
            "auth.json",
            ".mcp.json",
            ".NPMRC",
            "id_rsa.bak",
            "id_rsa.old",
            "id_dsa.orig",
            "id_ecdsa.backup",
            "id_ed25519-old",
            "ID_ED25519.BAK",
            "client.p12",
            "client.pfx",
            "putty.ppk",
            "release.jks",
            "debug.keystore",
            "Store.KEYSTORE",
            ".git-credentials",
            ".credentials.json",
            "application_default_credentials.json",
            ".pypirc",
            ".pgpass",
            ".htpasswd",
            ".HTPASSWD",
            "service-account.json",
            "service-account-prod.json",
            "Service-Account-Key.JSON",
            "secrets.yaml",
            "secrets.json",
            "Secrets.env",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in [
            "id_mapping.rs",
            ".scratch",
            "env.md",
            "key.rs",
            "monkey.md",
            "keys.txt",
            "my.env",
            "settings.local.json",
            "npmrc",
            "auth.json.md",
            "secrets-guide.md",
            "secrets",
            "service-account.md",
            "keystore.rs",
            "p12.md",
            "git-credentials.md",
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
    }

    #[test]
    fn refuses_claude_local_settings_only_under_claude() {
        assert!(is_refused(Some(".claude"), "settings.local.json"));
        assert!(is_refused(Some(".Claude"), "Settings.Local.json"));
        assert!(!is_refused(Some(".claude"), "other.json"));
        assert!(!is_refused(Some(".claude"), "settings.json"));
        assert!(!is_refused(Some("config"), "settings.local.json"));
        assert!(!is_refused(None, "settings.local.json"));
        assert!(is_refused(None, ".git"));
        assert!(is_refused(None, ".env"));
    }

    #[test]
    fn rejects_secret_paths_and_keeps_other_claude_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(base.join(".claude")).unwrap();
        fs::create_dir_all(base.join("config")).unwrap();
        for name in [
            ".env",
            "config/server.key",
            "config/id_rsa",
            ".claude/settings.local.json",
            ".claude/other.json",
        ] {
            fs::write(base.join(name), b"x").unwrap();
        }
        for path in [
            ".env",
            "./.env",
            "config/server.key",
            "config/id_rsa",
            ".claude/settings.local.json",
            "missing/.env",
        ] {
            let err = resolve_existing_path(&base, path).unwrap_err();
            assert!(is_forbidden(&err), "{path}");
        }
        assert_eq!(
            resolve_existing_path(&base, ".claude/other.json").unwrap(),
            base.join(".claude/other.json")
        );
        let absolute = base.join(".env");
        let err = resolve_link_path(&base, absolute.to_str().unwrap()).unwrap_err();
        assert!(is_forbidden(&err));
        assert!(is_forbidden(&resolve_link_path(&base, ".env").unwrap_err()));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_to_secret_file() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        fs::write(base.join(".env.production"), b"x").unwrap();
        fs::create_dir_all(base.join(".claude")).unwrap();
        fs::write(base.join(".claude/settings.local.json"), b"{}").unwrap();
        std::os::unix::fs::symlink(base.join(".env.production"), base.join("env.txt")).unwrap();
        std::os::unix::fs::symlink(base.join(".claude"), base.join("claude")).unwrap();
        for path in ["env.txt", "claude/settings.local.json"] {
            let err = resolve_existing_path(&base, path).unwrap_err();
            assert!(is_forbidden(&err), "{path}");
            // The 403 text must not reveal the resolved name behind a symlink.
            let message = err.to_string();
            assert!(
                !message.contains(".env") && !message.contains("settings.local"),
                "{message}"
            );
        }
    }

    #[test]
    fn upload_dir_is_not_hidden() {
        assert!(!is_hidden(UPLOADS_DIR));
        assert!(is_hidden(".gitignore"));
        assert!(is_hidden(".other-dotfile"));
        assert!(!is_hidden("visible.txt"));
    }

    #[test]
    fn accepts_valid_nested_path() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        fs::create_dir_all(base.join("a/b")).unwrap();
        fs::write(base.join("a/b/c.txt"), b"hi").unwrap();

        let resolved = resolve_existing_path(base, "a/b/c.txt").unwrap();
        assert!(resolved.ends_with("c.txt"));
        // root resolves to the (canonical) base
        let root = resolve_existing_path(base, "").unwrap();
        assert_eq!(root, fs::canonicalize(base).unwrap());
    }

    #[test]
    fn rejects_parent_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_existing_path(dir.path(), "../etc/passwd").unwrap_err();
        assert!(is_bad_request(&err));
    }

    #[test]
    fn rejects_absolute_path() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_existing_path(dir.path(), "/etc/passwd").unwrap_err();
        assert!(is_bad_request(&err));
    }

    #[test]
    fn rejects_git_and_node_modules_components() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        fs::create_dir_all(base.join(".git/hooks")).unwrap();
        fs::write(base.join(".git/hooks/post-checkout"), b"x").unwrap();
        fs::create_dir_all(base.join("node_modules/pkg")).unwrap();

        let g = resolve_existing_path(base, ".git/hooks/post-checkout").unwrap_err();
        assert!(is_forbidden(&g));
        let n = resolve_existing_path(base, "node_modules/pkg").unwrap_err();
        assert!(is_forbidden(&n));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, base.join("link")).unwrap();

        // A symlink that escapes base must be rejected (canonicalize + starts_with).
        let err = resolve_existing_path(&base, "link/secret.txt").unwrap_err();
        assert!(is_not_found(&err));
    }

    #[test]
    fn viewer_path_keeps_containment() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();
        for path in ["../etc/passwd", "/etc/passwd", "sub/../../escape"] {
            let err = resolve_viewer_path(&base, path).unwrap_err();
            assert!(is_bad_request(&err), "{path}");
        }
        #[cfg(unix)]
        {
            let base = fs::canonicalize(&base).unwrap();
            fs::write(outside.join("notes.txt"), b"x").unwrap();
            fs::write(base.join(".env"), b"x").unwrap();
            std::os::unix::fs::symlink(&outside, base.join("escape")).unwrap();
            std::os::unix::fs::symlink(base.join(".env"), base.join("env.txt")).unwrap();
            let err = resolve_viewer_path(&base, "escape/notes.txt").unwrap_err();
            assert!(is_not_found(&err));
            assert_eq!(
                resolve_viewer_path(&base, "env.txt").unwrap(),
                base.join(".env")
            );
        }
    }

    #[test]
    fn safe_basename_strips_dirs_and_rejects_traversal() {
        assert_eq!(safe_basename(&[], "report.txt").unwrap(), "report.txt");
        assert_eq!(safe_basename(&[], "a/b/c.txt").unwrap(), "c.txt");
        assert_eq!(safe_basename(&[], "  spaced.bin  ").unwrap(), "spaced.bin");
        // Traversal components are stripped to a safe basename (lands in the
        // target dir, never escapes it), not rejected.
        assert_eq!(safe_basename(&[], "../escape").unwrap(), "escape");
        assert_eq!(safe_basename(&[], "../../etc/passwd").unwrap(), "passwd");
        // A path that reduces to nothing usable IS rejected.
        assert!(safe_basename(&[], "..").is_err());
        assert!(safe_basename(&[], "a/b/..").is_err());
        assert!(safe_basename(&[], "").is_err());
        assert!(safe_basename(&[], "a\\b.txt").is_err());
        assert!(safe_basename(&[], ".git").is_err());
        assert!(safe_basename(&[], &"x".repeat(MAX_FILENAME_LEN + 1)).is_err());
    }

    #[test]
    fn resolve_existing_dir_rejects_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f.txt"), b"x").unwrap();
        assert!(resolve_existing_dir(dir.path(), "f.txt").is_err());
        assert!(resolve_existing_dir(dir.path(), "").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_to_denied_dir() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        fs::create_dir_all(base.join(".git")).unwrap();
        fs::write(base.join(".git/config"), b"x").unwrap();
        // A symlink under the worktree pointing at .git must not become a read
        // path just because its canonical target stays under the base.
        std::os::unix::fs::symlink(base.join(".git"), base.join("link")).unwrap();
        let err = resolve_existing_path(base, "link/config").unwrap_err();
        assert!(is_forbidden(&err));
    }
}
