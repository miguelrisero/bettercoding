use std::{path::Path, sync::Arc};

use api_types::INPUT_OWNER_URL_HEADER;
use db::models::workspace_input::{
    CreateInput, InputContent, InputReceipt, InputStatusWrite, MAX_HTML_BYTES, PublishInput,
};
use rmcp::{
    handler::server::{common::schema_for_type, wrapper::Parameters},
    model::JsonObject,
    schemars, tool, tool_router,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{McpServer, ToolCallResult, ToolError};

// Mirrors the backend Input route's JSON body limit.
const MAX_INPUT_JSON_BYTES: usize = MAX_HTML_BYTES + 64 * 1024;

/// A verified HTML file (Unix only).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct HtmlFile {
    /// Absolute NFC path inside the caller's workspace, with no symlinks.
    path: String,
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"))]
    sha256: String,
    #[schemars(range(min = 1, max = MAX_HTML_BYTES))]
    bytes: u64,
}

#[derive(Serialize)]
struct HtmlIntegrity {
    html_sha256: String,
    html_bytes: usize,
}

impl HtmlIntegrity {
    fn new(html: &[u8]) -> Self {
        Self {
            html_sha256: format!("{:x}", Sha256::digest(html)),
            html_bytes: html.len(),
        }
    }
}

#[derive(Serialize)]
struct HtmlReceipt {
    #[serde(flatten)]
    receipt: InputReceipt,
    #[serde(flatten)]
    integrity: Option<HtmlIntegrity>,
}

fn input_write_schema<T: schemars::JsonSchema + 'static>() -> Arc<JsonObject> {
    let mut schema = Arc::unwrap_or_clone(schema_for_type::<T>());
    let content = schema
        .get_mut("$defs")
        .and_then(|defs| defs.get_mut("InputContent"))
        .and_then(Value::as_object_mut)
        .expect("InputContent schema definition");
    let mut html_file = Arc::unwrap_or_clone(schema_for_type::<HtmlFile>());
    html_file.remove("$schema");
    content
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .expect("InputContent schema properties")
        .insert("html_file".into(), Value::Object(html_file));
    content.insert("required".into(), json!(["title", "contract"]));
    content.insert(
        "oneOf".into(),
        json!([{"required": ["html"]}, {"required": ["html_file"]}]),
    );
    Arc::new(schema)
}

fn parse_input_write<T: DeserializeOwned>(
    mut args: JsonObject,
) -> Result<(T, Option<HtmlFile>), ToolError> {
    let content = args
        .get_mut("content")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| ToolError::message("INPUT_CONTENT_REQUIRED"))?;
    let file = match (content.contains_key("html"), content.remove("html_file")) {
        (true, None) => None,
        (false, Some(file)) => {
            let file = serde_json::from_value(file)
                .map_err(|e| ToolError::new("HTML_FILE_INVALID", Some(e.to_string())))?;
            content.insert("html".into(), Value::String(String::new()));
            Some(file)
        }
        _ => return Err(ToolError::message("INPUT_HTML_SOURCE")),
    };
    let input = serde_json::from_value(Value::Object(args))
        .map_err(|e| ToolError::new("INPUT_WRITE_INVALID", Some(e.to_string())))?;
    Ok((input, file))
}

fn read_html_file(
    source: HtmlFile,
    workspace: &Path,
) -> Result<(String, HtmlIntegrity), ToolError> {
    let path = Path::new(&source.path);
    if !source.path.starts_with('/')
        || source.path.contains('\0')
        || !unicode_normalization::is_nfc(&source.path)
        || source.path[1..]
            .split('/')
            .any(|s| matches!(s, "" | "." | ".."))
    {
        return Err(ToolError::message("HTML_FILE_PATH_FORMAT"));
    }
    if !path.starts_with(workspace) || path == workspace {
        return Err(ToolError::message("HTML_FILE_OUTSIDE_WORKSPACE"));
    }
    if !(1..=MAX_HTML_BYTES as u64).contains(&source.bytes) {
        return Err(ToolError::message("HTML_FILE_SIZE_RANGE"));
    }
    if source.sha256.len() != 64
        || !source
            .sha256
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(ToolError::message("HTML_FILE_DIGEST_FORMAT"));
    }

    read_checked_html_file(source)
}

#[cfg(unix)]
fn read_checked_html_file(source: HtmlFile) -> Result<(String, HtmlIntegrity), ToolError> {
    use std::{fs::File, os::unix::fs::MetadataExt};

    use rustix::{
        fs::{Mode, OFlags, open, openat},
        process::geteuid,
    };

    // Open each component relative to its parent descriptor to prevent symlink races.
    #[cfg(target_os = "linux")]
    let access = OFlags::PATH;
    #[cfg(not(target_os = "linux"))]
    let access = OFlags::RDONLY;
    let dir_flags = access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let path_component_error = |_| ToolError::message("HTML_FILE_PATH_COMPONENT");
    let mut dir = open("/", dir_flags, Mode::empty()).map_err(path_component_error)?;
    let mut components = source.path[1..].split('/');
    let name = components.next_back().expect("validated file name");
    for component in components {
        dir = openat(&dir, component, dir_flags, Mode::empty()).map_err(path_component_error)?;
    }
    let fd = openat(
        &dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| ToolError::message("HTML_FILE_OPEN"))?;
    let file = File::from(fd);
    let meta = file
        .metadata()
        .map_err(|_| ToolError::message("HTML_FILE_STAT"))?;
    if !meta.is_file() {
        return Err(ToolError::message("HTML_FILE_NOT_REGULAR"));
    }
    if meta.nlink() != 1 {
        return Err(ToolError::message("HTML_FILE_LINK_COUNT"));
    }
    if meta.uid() != geteuid().as_raw() {
        return Err(ToolError::message("HTML_FILE_OWNER"));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(ToolError::message("HTML_FILE_WRITABLE"));
    }
    let data = read_html_bytes(file, source.bytes, meta.len())?;
    let integrity = HtmlIntegrity::new(&data);
    if integrity.html_sha256 != source.sha256 {
        return Err(ToolError::message("HTML_FILE_DIGEST_MISMATCH"));
    }
    let html = String::from_utf8(data).map_err(|_| ToolError::message("HTML_FILE_UTF8"))?;
    Ok((html, integrity))
}

#[cfg(unix)]
fn read_html_bytes(
    reader: impl std::io::Read,
    declared: u64,
    stat_size: u64,
) -> Result<Vec<u8>, ToolError> {
    use std::io::Read;

    if stat_size != declared {
        return Err(ToolError::message("HTML_FILE_SIZE_MISMATCH"));
    }
    let mut data = Vec::with_capacity(declared as usize);
    reader
        .take(declared + 1)
        .read_to_end(&mut data)
        .map_err(|_| ToolError::message("HTML_FILE_READ"))?;
    if data.len() as u64 != declared {
        return Err(ToolError::message("HTML_FILE_SIZE_MISMATCH"));
    }
    Ok(data)
}

#[cfg(not(unix))]
fn read_checked_html_file(_: HtmlFile) -> Result<(String, HtmlIntegrity), ToolError> {
    Err(ToolError::message("HTML_FILE_UNSUPPORTED_PLATFORM"))
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    workspace_id: Option<Uuid>,
    #[serde(flatten)]
    input: CreateInput,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateRequest {
    workspace_id: Option<Uuid>,
    input_id: Uuid,
    #[serde(flatten)]
    input: PublishInput,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct StatusRequest {
    workspace_id: Option<Uuid>,
    input_id: Uuid,
    #[serde(flatten)]
    input: InputStatusWrite,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListRequest {
    workspace_id: Option<Uuid>,
    /// Comma-separated open, answered, closed, cancelled or expired.
    status: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetRequest {
    workspace_id: Option<Uuid>,
    input_id: Uuid,
    version: Option<i64>,
    #[serde(default)]
    include_html: bool,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct EventsRequest {
    workspace_id: Option<Uuid>,
    input_id: Option<Uuid>,
    cursor: Option<i64>,
    limit: Option<i64>,
}

impl McpServer {
    fn input_scope(&self, workspace: Option<Uuid>) -> Result<Uuid, ToolError> {
        let workspace = self
            .resolve_workspace_id(workspace)
            .map_err(|e| ToolError::new("WORKSPACE_SCOPE", Some(e.message)))?;
        self.scope_allows_workspace(workspace)
            .map_err(|e| ToolError::new("WORKSPACE_SCOPE", Some(e.message)))?;
        Ok(workspace)
    }
    fn input_requester(&self) -> String {
        self.orchestrator_session_id()
            .map_or_else(|| "global_mcp".into(), |id| id.to_string())
    }
    async fn prepare_input_write(
        &self,
        workspace: Option<Uuid>,
        content: &mut InputContent,
        file: Option<HtmlFile>,
    ) -> Result<(Uuid, HtmlIntegrity), ToolError> {
        let Some(file) = file else {
            return Ok((
                self.input_scope(workspace)?,
                HtmlIntegrity::new(content.html.as_bytes()),
            ));
        };
        if cfg!(not(unix)) {
            return Err(ToolError::message("HTML_FILE_UNSUPPORTED_PLATFORM"));
        }
        let directory = self
            .workspace_directory
            .clone()
            .ok_or_else(|| ToolError::message("HTML_FILE_NO_WORKSPACE_CONTEXT"))?;
        let workspace = self.input_scope(workspace)?;
        let (html, integrity) =
            tokio::task::spawn_blocking(move || read_html_file(file, &directory))
                .await
                .map_err(|_| ToolError::message("HTML_FILE_READ"))??;
        content.html = html;
        Ok((workspace, integrity))
    }

    async fn publish_input_response(
        &self,
        request: reqwest::RequestBuilder,
        input: &impl Serialize,
        integrity: HtmlIntegrity,
        from_file: bool,
    ) -> ToolCallResult {
        let request = if from_file {
            let body = match serde_json::to_vec(input) {
                Ok(body) => body,
                Err(e) => {
                    return Ok(Self::tool_error(ToolError::new(
                        "INPUT_WRITE_INVALID",
                        Some(e.to_string()),
                    )));
                }
            };
            if body.len() > MAX_INPUT_JSON_BYTES {
                return Self::err("HTML_FILE_ENCODED_TOO_LARGE", None);
            }
            request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
        } else {
            request.json(input)
        };
        self.input_write_response(request, Some(integrity)).await
    }

    async fn input_write_response(
        &self,
        request: reqwest::RequestBuilder,
        integrity: Option<HtmlIntegrity>,
    ) -> ToolCallResult {
        let response = self
            .send_json::<InputReceipt>(
                request
                    .header("x-bc-input-requester", self.input_requester())
                    .header(INPUT_OWNER_URL_HEADER, "absolute"),
            )
            .await;
        match response {
            Ok(mut receipt) => {
                if receipt.owner_url.starts_with('/') {
                    receipt.owner_url = self.url(&receipt.owner_url);
                }
                Self::success(&HtmlReceipt { receipt, integrity })
            }
            Err(e) => Ok(Self::tool_error(e)),
        }
    }
}

#[tool_router(router = inputs_tools_router, vis = "pub")]
impl McpServer {
    #[tool(
        input_schema = input_write_schema::<CreateRequest>(),
        description = "Create one independently answerable workspace Input with self-contained HTML and a fixed answer contract. Supply exactly one of content.html (inline) or content.html_file (Unix only; path, sha256 and bytes). Files must be inside the caller's workspace. expected_sequence must be 0. Returns input_id, version, sequence, status, owner_url, event, html_sha256 and html_bytes. Answers come only from the owner's UI. Application-enforced history includes a per-event hash chain; same-user processes can edit SQLite directly. Use bc.input.init and bc.input.propose protocol version 1 for page proposals; the owner must submit in trusted chrome. Optional priority P0 through P4; when omitted, a leading \"P<n> · \" in the title sets it, else P2. Optional show_at is a timezone-bearing RFC3339 timestamp; null means immediate. Future open Inputs stay hidden until due. Optional expires_at requires timezone-bearing RFC3339 and normalizes to UTC; omit or null for no deadline. Open Inputs expire at the deadline and remain readable with their history. Past deadlines expire immediately without notification. Never collect secrets."
    )]
    async fn create_input(&self, args: JsonObject) -> ToolCallResult {
        let (mut request, file) = match parse_input_write::<CreateRequest>(args) {
            Ok(parsed) => parsed,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        let from_file = file.is_some();
        let (workspace, integrity) = match self
            .prepare_input_write(request.workspace_id, &mut request.input.content, file)
            .await
        {
            Ok(prepared) => prepared,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        self.publish_input_response(
            self.client
                .post(self.url(&format!("/api/workspaces/{workspace}/inputs/agent"))),
            &request.input,
            integrity,
            from_file,
        )
        .await
    }
    #[tool(
        input_schema = input_write_schema::<UpdateRequest>(),
        description = "Publish an immutable Input version. Supply exactly one of content.html (inline) or content.html_file (Unix only; path, sha256 and bytes). Files must be inside the caller's workspace. The receipt includes html_sha256 and html_bytes. Requires requester ownership, request_id and expected_sequence. request_answer=true returns an answered Input to open. Optional priority P0 through P4; when omitted, a leading \"P<n> · \" in the title sets it, else the current value stays. Optional show_at: omit to preserve, null to clear, or supply timezone-bearing RFC3339. Optional expires_at: omit to preserve, null to clear, or supply timezone-bearing RFC3339 normalized to UTC. Open Inputs expire at the deadline. Closed, cancelled or expired Inputs cannot be reopened. Use it to adapt an Input in place after an owner follow-up: request_answer=false keeps an open Input open, every follow-up stays in the thread, and awaiting_agent clears. An owner follow-up advances the sequence, so a stale expected_sequence fails until you read it."
    )]
    async fn update_input(&self, args: JsonObject) -> ToolCallResult {
        let (mut request, file) = match parse_input_write::<UpdateRequest>(args) {
            Ok(parsed) => parsed,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        let from_file = file.is_some();
        let (workspace, integrity) = match self
            .prepare_input_write(request.workspace_id, &mut request.input.content, file)
            .await
        {
            Ok(prepared) => prepared,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        self.publish_input_response(
            self.client.post(self.url(&format!(
                "/api/workspaces/{workspace}/inputs/{}/agent/versions",
                request.input_id
            ))),
            &request.input,
            integrity,
            from_file,
        )
        .await
    }
    #[tool(
        description = "List workspace Input summaries with status filter and cursor. Returns inputs, next_cursor, pending_count and awaiting_agent_count. Each Input carries answers, thread and awaiting_agent. awaiting_agent_count counts open Inputs whose newest owner follow-up has no later version from you. HTML is excluded. Limits are 1 through 100."
    )]
    async fn list_inputs(&self, Parameters(request): Parameters<ListRequest>) -> ToolCallResult {
        let workspace = match self.input_scope(request.workspace_id) {
            Ok(id) => id,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        let mut query = vec![("limit", request.limit.unwrap_or(50).to_string())];
        if let Some(status) = request.status {
            query.push(("status", status));
        }
        if let Some(cursor) = request.cursor {
            query.push(("cursor", cursor));
        }
        match self
            .send_json::<Value>(
                self.client
                    .get(self.url(&format!("/api/workspaces/{workspace}/inputs")))
                    .query(&query),
            )
            .await
        {
            Ok(response) => Self::success(&response),
            Err(e) => Ok(Self::tool_error(e)),
        }
    }
    #[tool(
        description = "Read Input metadata, the selected immutable version, answer contract and answers with actor provenance. include_html defaults to false. Act only on answer_submitted events whose actor_kind is owner_ui; no_answer_yet is not a decision. thread lists owner follow_up_posted events and published versions in order. A follow-up is an owner message, not an answer, and the Input stays open. awaiting_agent=true means a follow-up is newer than your last version: read payload.text and adapt the same Input with update_input."
    )]
    async fn get_input(&self, Parameters(request): Parameters<GetRequest>) -> ToolCallResult {
        let workspace = match self.input_scope(request.workspace_id) {
            Ok(id) => id,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        let mut query = vec![("include_html", request.include_html.to_string())];
        if let Some(version) = request.version {
            query.push(("version", version.to_string()));
        }
        match self
            .send_json::<Value>(
                self.client
                    .get(self.url(&format!(
                        "/api/workspaces/{workspace}/inputs/{}",
                        request.input_id
                    )))
                    .query(&query),
            )
            .await
        {
            Ok(response) => Self::success(&response),
            Err(e) => Ok(Self::tool_error(e)),
        }
    }
    #[tool(
        description = "Read append-only workspace Input events after an event cursor. Returns events and next_cursor without long polling. Persist pending actions before advancing the cursor. Only owner_ui answer_submitted events carry owner decisions. owner_ui follow_up_posted events carry an owner message in payload.text on an open Input; they are not answers."
    )]
    async fn get_input_events(
        &self,
        Parameters(request): Parameters<EventsRequest>,
    ) -> ToolCallResult {
        let workspace = match self.input_scope(request.workspace_id) {
            Ok(id) => id,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        let mut query = vec![
            ("cursor", request.cursor.unwrap_or(0).to_string()),
            ("limit", request.limit.unwrap_or(100).to_string()),
        ];
        if let Some(id) = request.input_id {
            query.push(("input_id", id.to_string()));
        }
        match self
            .send_json::<Value>(
                self.client
                    .get(self.url(&format!("/api/workspaces/{workspace}/inputs/events")))
                    .query(&query),
            )
            .await
        {
            Ok(response) => Self::success(&response),
            Err(e) => Ok(Self::tool_error(e)),
        }
    }
    #[tool(
        description = "Close or cancel an Input created by this requester. Requires request_id and expected_sequence. Returns the status and event receipt. No answer, reopen or answer replacement operation exists."
    )]
    async fn set_input_status(
        &self,
        Parameters(request): Parameters<StatusRequest>,
    ) -> ToolCallResult {
        let workspace = match self.input_scope(request.workspace_id) {
            Ok(id) => id,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        self.input_write_response(
            self.client
                .post(self.url(&format!(
                    "/api/workspaces/{workspace}/inputs/{}/agent/status",
                    request.input_id
                )))
                .json(&request.input),
            None,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    mod file_inputs {
        use std::{
            fs,
            os::unix::fs::{PermissionsExt, symlink},
            path::{Path, PathBuf},
            sync::{Arc, Mutex},
        };

        use axum::{Json, Router, extract::Request, http::StatusCode};
        use rmcp::{
            ServerHandler,
            model::{CallToolRequestParams, CallToolResult, NumberOrString},
            service::{RequestContext, serve_directly},
        };
        use serde_json::json;

        use super::*;

        const HTML: &str = "<p>Café</p>\r\n";
        const HTML_SHA256: &str =
            "947ac0dd0552fc56953447ef8c357e09cfff0aef5a353e60a5b2bcf73b3a7c4d";
        const HTML_BYTES: u64 = 14;
        const WRITE_TOOLS: [(&str, bool); 2] = [("create_input", false), ("update_input", true)];

        struct Fixture {
            _dir: tempfile::TempDir,
            workspace: PathBuf,
            file: PathBuf,
            workspace_id: Uuid,
            input_id: Uuid,
            server: McpServer,
            calls: Arc<Mutex<Vec<(String, Value)>>>,
            backend: tokio::task::JoinHandle<()>,
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                self.backend.abort();
            }
        }

        impl Fixture {
            async fn new() -> Self {
                Self::with_context("workspace/reports", |path| json!(path)).await
            }

            async fn with_context(cwd: &str, container_ref: impl FnOnce(&Path) -> Value) -> Self {
                Self::with_backend(cwd, container_ref, None).await
            }

            async fn with_backend(
                cwd: &str,
                container_ref: impl FnOnce(&Path) -> Value,
                browser_origin: Option<&'static str>,
            ) -> Self {
                super::super::super::tests::install_rustls_provider();
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path().canonicalize().unwrap();
                let workspace = root.join("workspace");
                fs::create_dir_all(workspace.join("reports")).unwrap();
                let file = workspace.join("reports/report.html");
                fs::write(&file, HTML).unwrap();
                fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
                let workspace_id = Uuid::new_v4();
                let input_id = Uuid::new_v4();
                let calls = Arc::new(Mutex::new(Vec::new()));
                let observed = calls.clone();
                let container_ref = container_ref(&workspace);
                let router = Router::new().fallback(move |request: Request| {
                    let observed = observed.clone();
                    let container_ref = container_ref.clone();
                    async move {
                        let path = request.uri().path().to_string();
                        let origin = browser_origin
                            .filter(|_| request.headers().get("x-bc-input-owner-url").is_some_and(|value| value == "absolute"))
                            .unwrap_or_default();
                        let Ok(bytes) = axum::body::to_bytes(request.into_body(), 4096).await else {
                            observed.lock().unwrap().push((path, Value::Null));
                            return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"success": false})));
                        };
                        let body = if bytes.is_empty() {
                            Value::Null
                        } else {
                            serde_json::from_slice(&bytes).unwrap()
                        };
                        observed.lock().unwrap().push((path.clone(), body));
                        let data = match path.as_str() {
                            "/api/containers/attempt-context" => json!({
                                "workspace": {
                                    "id": workspace_id, "task_id": null, "container_ref": container_ref,
                                    "branch": "main", "setup_completed_at": null,
                                    "created_at": "2026-11-02T00:00:00Z",
                                    "updated_at": "2026-11-02T00:00:00Z", "archived": false,
                                    "archived_at": null, "pinned": false, "name": null,
                                    "worktree_deleted": false
                                },
                                "workspace_repos": [], "orchestrator_session_id": null
                            }),
                            _ if path.ends_with("/agent") || path.ends_with("/agent/versions") || path.ends_with("/agent/status") => json!({
                                "input_id": input_id, "version": 1, "sequence": 1, "status": "open",
                                "owner_url": format!("{origin}/workspaces/{workspace_id}#input={input_id}"),
                                "event": {
                                    "cursor": 1, "id": "event", "workspace_id": workspace_id,
                                    "input_id": input_id, "sequence": 1, "actor_kind": "agent",
                                    "actor": "agent", "event_type": "version_published", "version": 1,
                                    "payload": {}, "request_id": "r", "request_hash": "hash",
                                    "created_at": "2026-11-02T00:00:00Z", "prev_hash": "", "hash": "hash"
                                }
                            }),
                            _ => return (StatusCode::NOT_FOUND, Json(json!({"success": false}))),
                        };
                        (StatusCode::OK, Json(json!({"success": true, "data": data})))
                    }
                });
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base_url = format!("http://{}", listener.local_addr().unwrap());
                let backend =
                    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
                let mut server = McpServer::new_orchestrator(&base_url);
                server.client = reqwest::Client::builder().no_proxy().build().unwrap();
                let server = server.init_from_dir(&root.join(cwd)).await.unwrap();
                calls.lock().unwrap().clear();
                Self {
                    _dir: dir,
                    workspace,
                    file,
                    workspace_id,
                    input_id,
                    server,
                    calls,
                    backend,
                }
            }

            fn args(&self, content: Value, update: bool) -> Value {
                let mut args = json!({
                    "workspace_id": self.workspace_id, "expected_sequence": 0,
                    "request_id": "r", "content": content,
                });
                if update {
                    args["input_id"] = json!(self.input_id);
                    args["request_answer"] = json!(false);
                } else {
                    args["external_key"] = json!("k");
                }
                args
            }

            async fn call(&self, tool: &'static str, args: Value) -> CallToolResult {
                let (network, _client) = tokio::io::duplex(4096);
                let service = serve_directly::<rmcp::RoleServer, _, _, _, _>(
                    self.server.clone(),
                    network,
                    None,
                );
                let context =
                    RequestContext::new(NumberOrString::Number(1), service.peer().clone());
                service
                    .service()
                    .call_tool(
                        CallToolRequestParams::new(tool)
                            .with_arguments(args.as_object().unwrap().clone()),
                        context,
                    )
                    .await
                    .unwrap()
            }

            async fn assert_refusal(&self, content: Option<Value>, code: &str) {
                for (tool, update) in WRITE_TOOLS {
                    let mut args = self.args(content.clone().unwrap_or(Value::Null), update);
                    if content.is_none() {
                        args.as_object_mut().unwrap().remove("content");
                    }
                    let result = self.call(tool, args).await;
                    assert_eq!(result.is_error, Some(true), "{tool}: {code}");
                    let body = text_receipt(result);
                    assert_eq!(body["success"], false, "{tool}: {code}");
                    assert_eq!(body["error"], code, "{tool}");
                    assert!(body.get("html_sha256").is_none());
                    assert!(body.get("html_bytes").is_none());
                    assert!(self.calls.lock().unwrap().is_empty(), "{tool}: {code}");
                }
            }

            async fn assert_success(&self, content: Value) {
                for (tool, update) in WRITE_TOOLS {
                    let result = self.call(tool, self.args(content.clone(), update)).await;
                    assert_eq!(result.is_error, Some(false), "{tool}: {result:?}");
                    let receipt = text_receipt(result);
                    assert_eq!(receipt["html_sha256"], HTML_SHA256);
                    assert_eq!(receipt["html_bytes"], HTML_BYTES);
                    assert_eq!(receipt["input_id"], self.input_id.to_string());
                    assert_eq!(
                        receipt["owner_url"],
                        self.server.url(&format!(
                            "/workspaces/{}#input={}",
                            self.workspace_id, self.input_id
                        ))
                    );
                    assert!(receipt.get("success").is_none());
                    let suffix = if update {
                        format!("/{}/agent/versions", self.input_id)
                    } else {
                        "/agent".into()
                    };
                    let calls = std::mem::take(&mut *self.calls.lock().unwrap());
                    assert_eq!(calls.len(), 1);
                    assert_eq!(
                        calls[0].0,
                        format!("/api/workspaces/{}/inputs{suffix}", self.workspace_id)
                    );
                    let sent = &calls[0].1["content"];
                    assert_eq!(sent["html"].as_str().unwrap().as_bytes(), HTML.as_bytes());
                    assert!(sent.get("html_file").is_none());
                }
            }
        }

        fn content() -> Value {
            json!({"title": "Result", "contract": {"choices": [], "allow_no_answer_yet": false}})
        }

        fn file_content(path: impl AsRef<Path>) -> Value {
            let mut content = content();
            content["html_file"] =
                json!({"path": path.as_ref(), "sha256": HTML_SHA256, "bytes": HTML_BYTES});
            content
        }

        fn text_receipt(result: CallToolResult) -> Value {
            assert_eq!(result.content.len(), 1);
            assert!(result.structured_content.is_none());
            serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap()
        }

        #[tokio::test]
        async fn file_writes_send_exact_bytes_and_return_receipts() {
            let f = Fixture::new().await;
            f.assert_success(file_content(&f.file)).await;
        }

        #[tokio::test]
        async fn inline_writes_return_receipts() {
            let f = Fixture::new().await;
            let mut content = content();
            content["html"] = json!(HTML);
            f.assert_success(content).await;
        }

        #[tokio::test]
        async fn input_write_receipts_preserve_the_configured_browser_origin() {
            let f = Fixture::with_backend(
                "workspace/reports",
                |path| json!(path),
                Some("https://inputs.example.test"),
            )
            .await;
            let mut content = content();
            content["html"] = json!(HTML);
            let status = json!({
                "workspace_id": f.workspace_id, "input_id": f.input_id,
                "request_id": "close", "expected_sequence": 2, "status": "closed"
            });
            let expected = format!(
                "https://inputs.example.test/workspaces/{}#input={}",
                f.workspace_id, f.input_id
            );
            for (tool, args, suffix) in [
                (
                    "create_input",
                    f.args(content.clone(), false),
                    "/agent".into(),
                ),
                (
                    "update_input",
                    f.args(content, true),
                    format!("/{}/agent/versions", f.input_id),
                ),
                (
                    "set_input_status",
                    status,
                    format!("/{}/agent/status", f.input_id),
                ),
            ] {
                let result = f.call(tool, args).await;
                assert_eq!(result.is_error, Some(false), "{tool}: {result:?}");
                assert_eq!(text_receipt(result)["owner_url"], expected, "{tool}");
                let calls = std::mem::take(&mut *f.calls.lock().unwrap());
                assert_eq!(calls.len(), 1);
                assert_eq!(
                    calls[0].0,
                    format!("/api/workspaces/{}/inputs{suffix}", f.workspace_id)
                );
            }
        }

        #[tokio::test]
        async fn relative_input_receipt_keeps_an_https_api_base() {
            let f = Fixture::new().await;
            let request = f.server.client.post(f.server.url(&format!(
                "/api/workspaces/{}/inputs/{}/agent/status",
                f.workspace_id, f.input_id
            )));
            let mut server = f.server.clone();
            server.base_url = "https://api.example.test/".into();
            let result = server.input_write_response(request, None).await.unwrap();
            assert_eq!(result.is_error, Some(false), "{result:?}");
            assert_eq!(
                text_receipt(result)["owner_url"],
                format!(
                    "https://api.example.test/workspaces/{}#input={}",
                    f.workspace_id, f.input_id
                )
            );
        }

        #[tokio::test]
        async fn file_writes_refuse_invalid_integrity_and_metadata() {
            let f = Fixture::new().await;
            for (field, value, reason) in [
                ("sha256", json!("0".repeat(64)), "HTML_FILE_DIGEST_MISMATCH"),
                (
                    "sha256",
                    json!(HTML_SHA256.to_uppercase()),
                    "HTML_FILE_DIGEST_FORMAT",
                ),
                ("bytes", json!(HTML_BYTES - 1), "HTML_FILE_SIZE_MISMATCH"),
                ("bytes", json!(0), "HTML_FILE_SIZE_RANGE"),
                ("bytes", json!(2_097_153), "HTML_FILE_SIZE_RANGE"),
            ] {
                let mut content = file_content(&f.file);
                content["html_file"][field] = value;
                f.assert_refusal(Some(content), reason).await;
            }
            let extra_link = f.workspace.join("extra-link.html");
            fs::hard_link(&f.file, &extra_link).unwrap();
            f.assert_refusal(Some(file_content(&f.file)), "HTML_FILE_LINK_COUNT")
                .await;
            fs::remove_file(extra_link).unwrap();
            for mode in [0o620, 0o602] {
                fs::set_permissions(&f.file, fs::Permissions::from_mode(mode)).unwrap();
                f.assert_refusal(Some(file_content(&f.file)), "HTML_FILE_WRITABLE")
                    .await;
            }
            fs::set_permissions(&f.file, fs::Permissions::from_mode(0o600)).unwrap();
            fs::write(&f.file, [0xff]).unwrap();
            let mut content = file_content(&f.file);
            content["html_file"]["bytes"] = json!(1);
            content["html_file"]["sha256"] =
                json!("a8100ae6aa1940d0b663bb31cd466142ebbdbd5187131b92d93818987832eb89");
            f.assert_refusal(Some(content), "HTML_FILE_UTF8").await;
        }

        #[tokio::test]
        async fn file_writes_refuse_unsafe_paths_and_missing_workspace_context() {
            let mut f = Fixture::new().await;
            let workspace = f.workspace.to_str().unwrap();
            for path in [
                "reports/report.html".to_string(),
                format!("{workspace}/reports/../reports/report.html"),
                format!("{workspace}/reports/./report.html"),
                format!("{workspace}//reports/report.html"),
                format!("{workspace}/reports/cafe\u{301}.html"),
            ] {
                f.assert_refusal(Some(file_content(path)), "HTML_FILE_PATH_FORMAT")
                    .await;
            }
            symlink(f.file.parent().unwrap(), f.workspace.join("alias")).unwrap();
            f.assert_refusal(
                Some(file_content(f.workspace.join("alias/report.html"))),
                "HTML_FILE_PATH_COMPONENT",
            )
            .await;
            symlink(&f.file, f.workspace.join("alias.html")).unwrap();
            f.assert_refusal(
                Some(file_content(f.workspace.join("alias.html"))),
                "HTML_FILE_OPEN",
            )
            .await;
            let outside = f.workspace.with_file_name("workspace-outside");
            fs::create_dir(&outside).unwrap();
            let outside = outside.join("report.html");
            fs::write(&outside, HTML).unwrap();
            f.assert_refusal(Some(file_content(outside)), "HTML_FILE_OUTSIDE_WORKSPACE")
                .await;
            f.server.context = None;
            f.server.workspace_directory = None;
            f.assert_refusal(
                Some(file_content(&f.file)),
                "HTML_FILE_NO_WORKSPACE_CONTEXT",
            )
            .await;
        }

        #[tokio::test]
        async fn file_writes_refuse_when_startup_cwd_is_a_parent_of_the_workspace() {
            let f = Fixture::with_context("", |path| json!(path)).await;
            f.assert_refusal(
                Some(file_content(&f.file)),
                "HTML_FILE_NO_WORKSPACE_CONTEXT",
            )
            .await;
        }

        #[tokio::test]
        async fn file_writes_require_an_absolute_container_ref() {
            for use_relative_ref in [false, true] {
                let f = Fixture::with_context("workspace", |workspace| {
                    if !use_relative_ref {
                        return Value::Null;
                    }
                    let cwd = std::env::current_dir().unwrap();
                    let mut relative = PathBuf::new();
                    for _ in cwd.strip_prefix("/").unwrap().components() {
                        relative.push("..");
                    }
                    relative.push(workspace.strip_prefix("/").unwrap());
                    assert!(!relative.is_absolute());
                    assert_eq!(cwd.join(&relative).canonicalize().unwrap(), workspace);
                    json!(relative)
                })
                .await;
                f.assert_refusal(
                    Some(file_content(&f.file)),
                    "HTML_FILE_NO_WORKSPACE_CONTEXT",
                )
                .await;
            }
        }

        #[tokio::test]
        async fn file_writes_refuse_html_that_exceeds_the_encoded_limit() {
            let f = Fixture::new().await;
            let html = "\"".repeat(1_100_000);
            fs::write(&f.file, &html).unwrap();
            let mut content = file_content(&f.file);
            content["html_file"]["bytes"] = json!(html.len());
            content["html_file"]["sha256"] =
                json!(format!("{:x}", Sha256::digest(html.as_bytes())));
            f.assert_refusal(Some(content), "HTML_FILE_ENCODED_TOO_LARGE")
                .await;
        }

        #[test]
        fn file_size_check_compares_declared_size_with_stat_size() {
            let data = b"abc";
            let mut reader = std::io::Cursor::new(data);
            let err = read_html_bytes(&mut reader, 3, 4).unwrap_err();
            assert_eq!(err.message, "HTML_FILE_SIZE_MISMATCH");
            assert_eq!(reader.position(), 0);
        }

        #[test]
        fn file_size_check_compares_declared_size_with_bounded_read() {
            for (data, read) in [(b"ab".as_slice(), 2), (b"abcdef".as_slice(), 4)] {
                let mut reader = std::io::Cursor::new(data);
                let err = read_html_bytes(&mut reader, 3, 3).unwrap_err();
                assert_eq!(err.message, "HTML_FILE_SIZE_MISMATCH");
                assert_eq!(reader.position(), read);
            }
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn file_writes_accept_search_only_ancestors() {
            let f = Fixture::new().await;
            let parent = f.file.parent().unwrap();
            let permissions = fs::metadata(parent).unwrap().permissions();
            fs::set_permissions(parent, fs::Permissions::from_mode(0o100)).unwrap();
            let result = f
                .call("create_input", f.args(file_content(&f.file), false))
                .await;
            fs::set_permissions(parent, permissions).unwrap();
            assert_eq!(result.is_error, Some(false), "{result:?}");
        }

        #[tokio::test]
        async fn input_writes_require_content_and_exactly_one_html_source() {
            let f = Fixture::new().await;
            for html in [json!(HTML), json!(""), Value::Null] {
                let mut content = file_content(&f.file);
                content["html"] = html;
                f.assert_refusal(Some(content), "INPUT_HTML_SOURCE").await;
            }
            f.assert_refusal(Some(content()), "INPUT_HTML_SOURCE").await;
            f.assert_refusal(None, "INPUT_CONTENT_REQUIRED").await;
        }
    }

    #[test]
    fn input_tools_exclude_answers_and_require_workspace_scope() {
        super::super::tests::install_rustls_provider();
        let server = McpServer::new_orchestrator("http://127.0.0.1:1");
        assert_eq!(
            server.input_scope(None).unwrap_err().message,
            "WORKSPACE_SCOPE"
        );
        let names: Vec<_> = McpServer::inputs_tools_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(names.len(), 6);
        for name in names {
            assert!(!name.contains("answer"));
        }
    }
    #[test]
    fn input_tools_preserve_schedule_presence_and_schema() {
        let mut body = serde_json::json!({"expected_sequence":0,"request_id":"r","external_key":"k","content":{"title":"t","html":"<p>yes</p>","contract":{"choices":[],"allow_text":true,"allow_no_answer_yet":false}}});
        let omitted: CreateRequest = serde_json::from_value(body.clone()).unwrap();
        assert!(
            serde_json::to_value(omitted.input)
                .unwrap()
                .get("show_at")
                .is_none()
        );
        for value in [Value::Null, serde_json::json!("2026-11-02T09:00:00+01:00")] {
            body["show_at"] = value.clone();
            let parsed: CreateRequest = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(
                serde_json::to_value(parsed.input).unwrap()["show_at"],
                value
            );
        }
        body.as_object_mut().unwrap().remove("external_key");
        body["input_id"] = serde_json::json!(Uuid::new_v4());
        body["request_answer"] = serde_json::json!(false);
        let parsed: UpdateRequest = serde_json::from_value(body).unwrap();
        assert_eq!(
            serde_json::to_value(parsed.input).unwrap()["show_at"],
            "2026-11-02T09:00:00+01:00"
        );
        for schema in [
            schemars::schema_for!(CreateRequest),
            schemars::schema_for!(UpdateRequest),
        ] {
            let schema = serde_json::to_value(schema).unwrap();
            assert_eq!(
                schema["properties"]["show_at"]["type"],
                serde_json::json!(["string", "null"])
            );
            assert!(
                !schema["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v == "show_at")
            );
        }
    }

    #[test]
    fn input_tools_preserve_expiry_presence_and_schema() {
        let mut body = serde_json::json!({"expected_sequence":0,"request_id":"r","external_key":"k","content":{"title":"t","html":"<p>yes</p>","contract":{"choices":[],"allow_text":true,"allow_no_answer_yet":false}}});
        let omitted: CreateRequest = serde_json::from_value(body.clone()).unwrap();
        assert!(
            serde_json::to_value(omitted.input)
                .unwrap()
                .get("expires_at")
                .is_none()
        );
        for value in [Value::Null, serde_json::json!("2026-11-02T09:00:00+01:00")] {
            body["expires_at"] = value.clone();
            let parsed: CreateRequest = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(
                serde_json::to_value(parsed.input).unwrap()["expires_at"],
                value
            );
        }
        body.as_object_mut().unwrap().remove("external_key");
        body["input_id"] = serde_json::json!(Uuid::new_v4());
        body["request_answer"] = serde_json::json!(false);
        let parsed: UpdateRequest = serde_json::from_value(body).unwrap();
        assert_eq!(
            serde_json::to_value(parsed.input).unwrap()["expires_at"],
            "2026-11-02T09:00:00+01:00"
        );
        for schema in [
            schemars::schema_for!(CreateRequest),
            schemars::schema_for!(UpdateRequest),
        ] {
            let schema = serde_json::to_value(schema).unwrap();
            assert_eq!(
                schema["properties"]["expires_at"]["type"],
                serde_json::json!(["string", "null"])
            );
            assert!(
                !schema["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v == "expires_at")
            );
        }
    }

    #[test]
    fn input_write_schemas_require_one_html_source() {
        for tool in McpServer::inputs_tools_router()
            .list_all()
            .into_iter()
            .filter(|tool| matches!(tool.name.as_ref(), "create_input" | "update_input"))
        {
            let schema = &tool.input_schema;
            assert!(
                schema["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("content"))
            );
            assert_eq!(
                schema["properties"]["content"]["$ref"],
                "#/$defs/InputContent"
            );
            let content = &schema["$defs"]["InputContent"];
            assert_eq!(content["required"], json!(["title", "contract"]));
            assert_eq!(
                content["oneOf"],
                json!([{"required": ["html"]}, {"required": ["html_file"]}])
            );
            assert_eq!(content["properties"]["html"]["type"], "string");
            let html_file = &content["properties"]["html_file"];
            assert_eq!(html_file["required"], json!(["path", "sha256", "bytes"]));
            assert!(
                html_file["description"]
                    .as_str()
                    .unwrap()
                    .contains("Unix only")
            );
            assert!(tool.description.unwrap().contains("Unix only"));
        }
    }

    #[test]
    fn input_tools_accept_optional_priority() {
        let mut request = serde_json::json!({"expected_sequence":0,"request_id":"r","external_key":"k","content":{"title":"t","html":"<p>yes</p>","contract":{"choices":[],"allow_text":true,"allow_no_answer_yet":false}}});
        assert!(
            serde_json::from_value::<CreateRequest>(request.clone())
                .unwrap()
                .input
                .priority
                .is_none()
        );
        request["priority"] = serde_json::json!("P1");
        assert_eq!(
            serde_json::from_value::<CreateRequest>(request)
                .unwrap()
                .input
                .priority
                .as_deref(),
            Some("P1")
        );
        let schema = serde_json::to_value(schemars::schema_for!(CreateRequest)).unwrap();
        assert!(schema["properties"].get("priority").is_some());
        let schema = serde_json::to_value(schemars::schema_for!(UpdateRequest)).unwrap();
        assert!(schema["properties"].get("priority").is_some());
    }
}
