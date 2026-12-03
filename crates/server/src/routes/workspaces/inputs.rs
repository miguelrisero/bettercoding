use api_types::{INPUT_OWNER_URL_HEADER, SendCliTextResponse};
use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use db::models::workspace_input::*;
use deployment::Deployment;
use serde::Deserialize;
use sqlx::SqlitePool;
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{DeploymentImpl, error::ApiError, routes::terminal::send_text_to_cli_agent};

pub const INPUT_CONTENT_CSP: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; frame-src 'none'; worker-src 'none'; object-src 'none'; form-action 'none'; base-uri 'none'; navigate-to 'none'; frame-ancestors *";

struct RouteError(InputError);
impl From<InputError> for RouteError {
    fn from(error: InputError) -> Self {
        Self(error)
    }
}
impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            InputError::Sequence(_) => StatusCode::CONFLICT,
            InputError::Code("NOT_FOUND") => StatusCode::NOT_FOUND,
            InputError::Code("FORBIDDEN" | "WORKSPACE_SCOPE") => StatusCode::FORBIDDEN,
            InputError::Code("VERSION_CONFLICT" | "IDEMPOTENCY_CONFLICT") => StatusCode::CONFLICT,
            InputError::Code("PAYLOAD_TOO_LARGE") => StatusCode::PAYLOAD_TOO_LARGE,
            InputError::Database(_) | InputError::Json(_) => StatusCode::INTERNAL_SERVER_ERROR,
            _ => StatusCode::BAD_REQUEST,
        };
        let message = match &self.0 {
            InputError::Code("IMAGE_SOURCE_INVALID") => {
                "IMAGE_SOURCE_INVALID: Embed each image as a base64 PNG, JPEG, GIF, WebP, AVIF, BMP or ICO data: URL.".to_string()
            }
            error if status == StatusCode::INTERNAL_SERVER_ERROR => {
                tracing::error!(%error, "Input request failed");
                "Input storage error".to_string()
            }
            error => error.to_string(),
        };
        (status, Json(ApiResponse::<()>::error(&message))).into_response()
    }
}
type RouteResult<T> = Result<Json<ApiResponse<T>>, RouteError>;

#[derive(Default, Deserialize)]
struct ReadQuery {
    version: Option<i64>,
    #[serde(default)]
    include_html: bool,
    status: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
    input_id: Option<String>,
}
fn agent(headers: &HeaderMap) -> Result<&str, RouteError> {
    headers
        .get("x-bc-input-requester")
        .and_then(|h| h.to_str().ok())
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(|| InputError::Code("FORBIDDEN").into())
}

#[derive(Clone)]
struct InputBrowserOrigin(Option<String>);

async fn write_agent_receipt(
    pool: &SqlitePool,
    workspace: Uuid,
    id: Option<&str>,
    headers: &HeaderMap,
    origin: InputBrowserOrigin,
    write: InputWrite,
) -> RouteResult<InputReceipt> {
    let mut receipt = WorkspaceInput::write(
        pool,
        workspace,
        id,
        InputActorKind::AgentMcp,
        agent(headers)?,
        write,
    )
    .await?;
    // Older MCP clients prefix every receipt with their API base.
    if let Some(origin) = origin.0
        && headers
            .get(INPUT_OWNER_URL_HEADER)
            .is_some_and(|value| value == "absolute")
    {
        receipt.owner_url.insert_str(0, &origin);
    }
    Ok(Json(ApiResponse::success(receipt)))
}

async fn create(
    State(pool): State<SqlitePool>,
    Extension(origin): Extension<InputBrowserOrigin>,
    Path(workspace): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<CreateInput>,
) -> RouteResult<InputReceipt> {
    write_agent_receipt(
        &pool,
        workspace,
        None,
        &headers,
        origin,
        InputWrite::Create(body),
    )
    .await
}
async fn publish(
    State(pool): State<SqlitePool>,
    Extension(origin): Extension<InputBrowserOrigin>,
    Path((workspace, id)): Path<(Uuid, String)>,
    headers: HeaderMap,
    Json(body): Json<PublishInput>,
) -> RouteResult<InputReceipt> {
    write_agent_receipt(
        &pool,
        workspace,
        Some(&id),
        &headers,
        origin,
        InputWrite::Publish(body),
    )
    .await
}
async fn agent_status(
    State(pool): State<SqlitePool>,
    Extension(origin): Extension<InputBrowserOrigin>,
    Path((workspace, id)): Path<(Uuid, String)>,
    headers: HeaderMap,
    Json(body): Json<InputStatusWrite>,
) -> RouteResult<InputReceipt> {
    write_agent_receipt(
        &pool,
        workspace,
        Some(&id),
        &headers,
        origin,
        InputWrite::Status(body),
    )
    .await
}
async fn answer(
    State(pool): State<SqlitePool>,
    Path((workspace, id)): Path<(Uuid, String)>,
    Json(body): Json<AnswerInput>,
) -> RouteResult<InputReceipt> {
    let receipt = WorkspaceInput::write(
        &pool,
        workspace,
        Some(&id),
        InputActorKind::OwnerUi,
        "owner",
        InputWrite::Answer(body),
    )
    .await?;
    spawn_agent_notice(pool, workspace, &receipt);
    Ok(Json(ApiResponse::success(receipt)))
}
async fn follow_up(
    State(pool): State<SqlitePool>,
    Path((workspace, id)): Path<(Uuid, String)>,
    Json(body): Json<FollowUpInput>,
) -> RouteResult<InputReceipt> {
    let receipt = WorkspaceInput::write(
        &pool,
        workspace,
        Some(&id),
        InputActorKind::OwnerUi,
        "owner",
        InputWrite::FollowUp(body),
    )
    .await?;
    spawn_agent_notice(pool, workspace, &receipt);
    Ok(Json(ApiResponse::success(receipt)))
}
fn spawn_agent_notice(pool: SqlitePool, workspace: Uuid, receipt: &InputReceipt) {
    let event = receipt.event.clone();
    tokio::spawn(async move {
        let send_pool = pool.clone();
        notify_agent(&pool, &event, |text| async move {
            send_text_to_cli_agent(&send_pool, workspace, &text).await
        })
        .await
    });
}

/// Longest owner text, in characters, that the answer notice carries.
const NOTICE_TEXT_CHARS: usize = 2000;

#[derive(Debug, PartialEq)]
enum AnswerDelivery {
    Skipped,
    Delivered,
    NoSession,
    Failed,
}

fn notice_text(text: &str) -> String {
    text.trim().chars().take(NOTICE_TEXT_CHARS).collect()
}

/// The line typed into the agent's prompt when the owner answers an Input.
/// Control characters other than newline and tab become spaces, because the
/// CLI send path refuses them.
fn answer_notice(input_id: &str, title: &str, answer: &InputAnswer) -> String {
    let text = notice_text(answer.text.as_deref().unwrap_or(""));
    let choice = answer.choice_id.as_deref().unwrap_or("none");
    strip_controls(format!(
        "[BetterCoding Input answered] {input_id} \"{title}\" choice={choice} text={text}"
    ))
}

/// The line typed into the agent's prompt when the owner posts a follow-up.
/// The Input stays open; the agent adapts it with update_input.
fn follow_up_notice(input_id: &str, title: &str, text: &str) -> String {
    let text = notice_text(text);
    strip_controls(format!(
        "[BetterCoding Input follow-up, not an answer; the Input stays open] {input_id} \"{title}\" text={text}"
    ))
}

fn strip_controls(notice: String) -> String {
    notice
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Push an owner answer or follow-up into the workspace's running agent
/// session. The event is already stored, so every outcome is only logged:
/// with no running agent the agent reads the event from the Input log later.
async fn notify_agent<F, Fut>(pool: &SqlitePool, event: &InputEvent, send: F) -> AnswerDelivery
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<SendCliTextResponse, ApiError>>,
{
    // "No answer yet" is not a decision, so it does not wake the agent.
    if event.payload["no_answer_yet"] == true {
        return AnswerDelivery::Skipped;
    }
    let title = WorkspaceInput::detail(
        pool,
        event.workspace_id,
        &event.input_id,
        Some(event.version),
        false,
    )
    .await
    .map(|detail| detail.version.title)
    .unwrap_or_else(|error| {
        tracing::warn!(input_id = %event.input_id, %error, "Input title lookup failed for the agent notice");
        String::new()
    });
    let notice = if event.event_type == "follow_up_posted" {
        follow_up_notice(
            &event.input_id,
            &title,
            event.payload["text"].as_str().unwrap_or(""),
        )
    } else {
        let answer: InputAnswer =
            serde_json::from_value(event.payload["answer"].clone()).unwrap_or_default();
        let mut notice = answer_notice(&event.input_id, &title, &answer);
        if event.payload["disposition"] == "keep_open" {
            notice.push_str("\nThe owner chose Submit and keep. Leave this Input open.");
        }
        notice
    };
    let (workspace_id, input_id, event_type) =
        (event.workspace_id, &event.input_id, &event.event_type);
    match send(notice).await {
        Ok(SendCliTextResponse { submitted }) => {
            tracing::info!(%workspace_id, %input_id, %event_type, submitted, "Delivered the Input notice to the workspace agent");
            AnswerDelivery::Delivered
        }
        Err(ApiError::Conflict(_)) => {
            tracing::info!(%workspace_id, %input_id, %event_type, "No running agent for the Input notice; the event stays in the log");
            AnswerDelivery::NoSession
        }
        Err(error) => {
            tracing::warn!(%workspace_id, %input_id, %event_type, %error, "Input notice delivery to the workspace agent failed");
            AnswerDelivery::Failed
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PriorityWrite {
    priority: String,
}
async fn priority(
    State(pool): State<SqlitePool>,
    Path((workspace, id)): Path<(Uuid, String)>,
    Json(body): Json<PriorityWrite>,
) -> RouteResult<WorkspaceInput> {
    Ok(Json(ApiResponse::success(
        WorkspaceInput::set_priority(&pool, workspace, &id, &body.priority).await?,
    )))
}

async fn close(
    State(pool): State<SqlitePool>,
    Path((workspace, id)): Path<(Uuid, String)>,
    Json(body): Json<InputStatusWrite>,
) -> RouteResult<InputReceipt> {
    if body.status != "closed" {
        return Err(InputError::Code("INVALID_TRANSITION").into());
    }
    Ok(Json(ApiResponse::success(
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&id),
            InputActorKind::OwnerUi,
            "owner",
            InputWrite::Status(body),
        )
        .await?,
    )))
}
async fn snooze(
    State(pool): State<SqlitePool>,
    Path((workspace, id)): Path<(Uuid, String)>,
    Json(body): Json<SnoozeInput>,
) -> RouteResult<InputReceipt> {
    Ok(Json(ApiResponse::success(
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&id),
            InputActorKind::OwnerUi,
            "owner",
            InputWrite::Snooze(body),
        )
        .await?,
    )))
}
async fn undo(
    State(pool): State<SqlitePool>,
    Path((workspace, id)): Path<(Uuid, String)>,
    Json(body): Json<InputStatusWrite>,
) -> RouteResult<InputReceipt> {
    Ok(Json(ApiResponse::success(
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&id),
            InputActorKind::OwnerUi,
            "owner",
            InputWrite::Undo(body),
        )
        .await?,
    )))
}
async fn list(
    State(pool): State<SqlitePool>,
    Path(workspace): Path<Uuid>,
    Query(query): Query<ReadQuery>,
) -> RouteResult<InputPage> {
    Ok(Json(ApiResponse::success(
        WorkspaceInput::list(
            &pool,
            workspace,
            query.status.as_deref(),
            query.cursor.as_deref().unwrap_or(""),
            query.limit.unwrap_or(50),
        )
        .await?,
    )))
}
async fn detail(
    State(pool): State<SqlitePool>,
    Path((workspace, id)): Path<(Uuid, String)>,
    Query(query): Query<ReadQuery>,
) -> RouteResult<InputDetail> {
    Ok(Json(ApiResponse::success(
        WorkspaceInput::detail(&pool, workspace, &id, query.version, query.include_html).await?,
    )))
}
async fn events(
    State(pool): State<SqlitePool>,
    Path(workspace): Path<Uuid>,
    Query(query): Query<ReadQuery>,
) -> RouteResult<InputEventPage> {
    let cursor = query
        .cursor
        .as_deref()
        .unwrap_or("0")
        .parse()
        .map_err(|_| InputError::Code("SCHEMA_INVALID"))?;
    Ok(Json(ApiResponse::success(
        WorkspaceInput::events(
            &pool,
            workspace,
            query.input_id.as_deref(),
            cursor,
            query.limit.unwrap_or(100),
        )
        .await?,
    )))
}
async fn verify(
    State(pool): State<SqlitePool>,
    Path((workspace, id)): Path<(Uuid, String)>,
) -> RouteResult<InputVerification> {
    Ok(Json(ApiResponse::success(
        WorkspaceInput::verify(&pool, workspace, &id).await?,
    )))
}
/// Readable defaults for agent-written Input pages. The styles sit in a
/// cascade layer, so any style the page sets itself wins over them. They go
/// at the end of the document so a leading doctype keeps standards mode.
const INPUT_BASE_STYLE: &str = "<style>@layer bc-base{:root{color-scheme:light;background:#fff;color:#1f2328;font:16px/1.65 \"IBM Plex Sans\",system-ui,-apple-system,\"Segoe UI\",Roboto,sans-serif;-webkit-text-size-adjust:100%}body{overflow-wrap:break-word}h1,h2,h3,h4{font-weight:600;line-height:1.3;margin:2em 0 .5em;text-wrap:balance}h1{font-size:1.6rem}h2{font-size:1.3rem}h3{font-size:1.1rem}h4{font-size:1rem}body>:first-child{margin-top:0}p,ul,ol,dl,table,pre,blockquote{margin:0 0 1em}p,li{text-wrap:pretty}ul,ol{padding-left:1.4em}li{margin:.3em 0}li::marker{color:#8c959f}b,strong{font-weight:600}a{color:#b4530a;text-decoration-thickness:1px;text-underline-offset:2px}a:hover{color:#8a3d06}code,kbd,pre{font-family:\"IBM Plex Mono\",ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.875em}:not(pre)>code{background:#f2f3f5;border-radius:4px;padding:.1em .35em;overflow-wrap:anywhere}pre{background:#f6f8fa;border:1px solid #e4e7eb;border-radius:6px;padding:.85em 1em;overflow-x:auto;line-height:1.5}table{display:block;width:max-content;max-width:100%;overflow-x:auto;border:1px solid #e4e7eb;border-radius:6px;border-collapse:separate;border-spacing:0;font-size:.9rem;line-height:1.45}th,td{border:0;border-bottom:1px solid #e4e7eb;padding:.55em .8em;text-align:left;vertical-align:top}th{background:#f6f8fa;color:#0d1117;font-weight:600}tr:last-child>td{border-bottom:0}blockquote{border-left:3px solid #e4e7eb;padding-left:1em;color:#57606a}hr{border:0;border-top:1px solid #e4e7eb;margin:2em 0}img,video,svg{max-width:100%;height:auto}}</style>";

fn content_response(html: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_SECURITY_POLICY, INPUT_CONTENT_CSP)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .body(Body::from(
            html + INPUT_BASE_STYLE
                + "<script>"
                + include_str!("input-rich-content.js")
                + "</script>",
        ))
        .unwrap()
}
async fn content(
    State(pool): State<SqlitePool>,
    Path((workspace, id, version)): Path<(Uuid, String, i64)>,
) -> Result<Response, RouteError> {
    let detail = WorkspaceInput::detail(&pool, workspace, &id, Some(version), true).await?;
    Ok(content_response(detail.version.html.unwrap_or_default()))
}

async fn require_live_workspace(
    State(pool): State<SqlitePool>,
    Path(params): Path<std::collections::HashMap<String, String>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<Response, RouteError> {
    let workspace = params
        .get("id")
        .or_else(|| params.get("workspace_id"))
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or(InputError::Code("WORKSPACE_SCOPE"))?;
    let live: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM workspaces WHERE id=?")
        .bind(workspace)
        .fetch_optional(&pool)
        .await
        .map_err(InputError::from)?;
    if live.is_none() {
        return Err(InputError::Code("NOT_FOUND").into());
    }
    Ok(next.run(request).await)
}

pub fn router(deployment: &DeploymentImpl) -> Router<DeploymentImpl> {
    let pool = deployment.db().pool.clone();
    let allowed_origins = std::env::var("BC_ALLOWED_ORIGINS").ok();
    input_routes(allowed_origins.as_deref())
        .layer(axum::middleware::from_fn_with_state(
            pool.clone(),
            require_live_workspace,
        ))
        .with_state(pool)
}

fn input_routes(allowed_origins: Option<&str>) -> Router<SqlitePool> {
    let origin = super::file_policy::configured_browser_origin(allowed_origins);
    Router::new()
        .route("/", get(list))
        .route("/events", get(events))
        .route("/agent", post(create))
        .route("/{input_id}", get(detail))
        .route("/{input_id}/agent/versions", post(publish))
        .route("/{input_id}/agent/status", post(agent_status))
        .route(
            "/{input_id}/answer",
            post(answer).layer(DefaultBodyLimit::max(super::file_policy::MAX_INPUT_BYTES)),
        )
        .route(
            "/{input_id}/follow-up",
            post(follow_up).layer(DefaultBodyLimit::max(super::file_policy::MAX_INPUT_BYTES)),
        )
        .route("/{input_id}/priority", post(priority))
        .route("/{input_id}/snooze", post(snooze))
        .route("/{input_id}/close", post(close))
        .route("/{input_id}/undo-close", post(undo))
        .route("/{input_id}/verify", get(verify))
        .route("/{input_id}/versions/{version}/content", get(content))
        .layer(Extension(InputBrowserOrigin(origin)))
        .layer(DefaultBodyLimit::max(MAX_HTML_BYTES + 64 * 1024))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn agent_write_receipts_use_the_configured_browser_origin() {
        use serde_json::json;

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (configured, expected_origin) in [
            (
                Some("*, https://inputs.example.test/path, https://inputs.example.test"),
                "https://inputs.example.test",
            ),
            (None, ""),
        ] {
            let (app, workspace, _) = test_app_with_origins(configured).await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let root = format!(
                "http://{}/api/workspaces/{workspace}/inputs",
                listener.local_addr().unwrap()
            );
            let backend = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let post = |path: String, body: serde_json::Value, absolute: bool| {
                let request = client
                    .post(format!("{root}{path}"))
                    .header("x-bc-input-requester", "test-requester")
                    .header("origin", "https://request.example.test")
                    .header("forwarded", "host=proxy.example.test;proto=https")
                    .header("x-forwarded-host", "proxy.example.test")
                    .header("x-forwarded-proto", "https")
                    .json(&body);
                let request = if absolute {
                    request.header("x-bc-input-owner-url", "absolute")
                } else {
                    request
                };
                async move {
                    request
                        .send()
                        .await
                        .unwrap()
                        .error_for_status()
                        .unwrap()
                        .json::<serde_json::Value>()
                        .await
                        .unwrap()
                }
            };
            let content = json!({"title":"Decision","html":"<p>Choose</p>","contract":{"choices":[],"allow_text":true,"allow_no_answer_yet":false}});
            let create = json!({"request_id":"create", "expected_sequence":0,"external_key":"decision","content":content});
            let created = post("/agent".into(), create.clone(), true).await;
            let id = created["data"]["input_id"].as_str().unwrap();
            let relative = format!("/workspaces/{workspace}#input={id}");
            let expected = format!("{expected_origin}{relative}");
            assert_eq!(created["data"]["owner_url"], expected, "create");

            let legacy = post("/agent".into(), create, false).await;
            assert_eq!(legacy["data"]["owner_url"], relative, "legacy client");

            let published = post(
                format!("/{id}/agent/versions"),
                json!({"request_id":"publish", "expected_sequence":1,"request_answer":false,"content":content}),
                true,
            ).await;
            assert_eq!(published["data"]["owner_url"], expected, "publish");

            let closed = post(
                format!("/{id}/agent/status"),
                json!({"request_id":"close", "expected_sequence":2,"status":"closed"}),
                true,
            )
            .await;
            assert_eq!(closed["data"]["owner_url"], expected, "status");
            backend.abort();
        }
    }

    #[tokio::test]
    async fn owner_snooze_requires_presence_and_preserves_content_and_retry() {
        use serde_json::json;
        let (app, workspace, _) = test_app().await;
        let root = format!("/api/workspaces/{workspace}/inputs");
        let (_, _, created) = request(app.clone(), "POST", &format!("{root}/agent"), json!({
            "request_id":"create", "expected_sequence":0,"external_key":"scheduled","show_at":"2099-01-01T00:00:00Z",
            "content":{"title":"Decision","html":"<p>Choose</p>","contract":{"choices":[],"allow_text":true,"allow_no_answer_yet":false}}
        })).await;
        let id = created["data"]["input_id"].as_str().unwrap();
        let url = format!("{root}/{id}/snooze");
        let body = json!({"request_id":"show","expected_sequence":1,"show_at":null});
        assert_eq!(
            request(
                app.clone(),
                "POST",
                &format!("{root}/{id}/agent/snooze"),
                body.clone()
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            request(
                app.clone(),
                "POST",
                &url,
                json!({"request_id":"show","expected_sequence":1})
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let mut forged = body.clone();
        forged["actor_kind"] = json!("system");
        assert_eq!(
            request(app.clone(), "POST", &url, forged).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let (status, _, receipt) = request(app.clone(), "POST", &url, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["data"]["version"], 1);
        assert_eq!(receipt["data"]["event"]["actor_kind"], "owner_ui");
        assert_eq!(receipt["data"]["event"]["event_type"], "snoozed");
        assert_eq!(request(app.clone(), "POST", &url, body).await.2, receipt);
        let (_, _, list) = request(app, "GET", &root, json!(null)).await;
        assert_eq!(list["data"]["pending_count"], 1);
    }

    #[test]
    fn input_content_has_exact_isolated_headers() {
        let response = content_response("<script>fetch('/api')</script>".into());
        assert_eq!(
            response.headers()[header::CONTENT_SECURITY_POLICY],
            INPUT_CONTENT_CSP
        );
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        assert!(!INPUT_CONTENT_CSP.contains("allow-same-origin"));
        assert!(!INPUT_CONTENT_CSP.contains("allow-modals"));
        assert!(!INPUT_CONTENT_CSP.contains("allow-popups"));
    }

    #[tokio::test]
    async fn input_content_keeps_the_page_and_appends_layered_base_style() {
        let page = "<!doctype html><p>Choose</p>";
        let body = axum::body::to_bytes(content_response(page.into()).into_body(), usize::MAX)
            .await
            .unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert!(body.starts_with(page));
        assert!(body.ends_with("</script>"));
        assert!(body.contains(include_str!("input-rich-content.js")));
        assert!(body.contains("bc.input.open"));
        assert!(body[page.len()..].starts_with("<style>@layer bc-base{"));
    }

    #[tokio::test]
    async fn input_content_preserves_authored_full_width_layout() {
        let page = "<!doctype html><html><head><style>html,body{margin:0;width:100%}main{width:100%}</style></head><body><main>Full-width Input</main></body></html>";
        let body = axum::body::to_bytes(content_response(page.into()).into_body(), usize::MAX)
            .await
            .unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        let appended = body
            .strip_prefix(page)
            .expect("authored HTML stays verbatim");
        let (base_style, _) = appended
            .strip_prefix("<style>@layer bc-base{")
            .unwrap()
            .split_once("</style>")
            .unwrap();
        for rule in base_style.split('}') {
            let Some((selectors, declarations)) = rule.rsplit_once('{') else {
                continue;
            };
            if !selectors
                .split(',')
                .any(|selector| selector.trim() == "body")
            {
                continue;
            }
            for declaration in declarations.split(';') {
                let Some((property, _)) = declaration.split_once(':') else {
                    continue;
                };
                let property = property.trim();
                assert!(
                    property != "max-width"
                        && property != "padding"
                        && !property.starts_with("padding-"),
                    "base body rule constrains the authored layout: {declaration}"
                );
            }
        }
    }

    #[tokio::test]
    async fn input_content_preserves_authored_heading_color_inheritance() {
        let page = "<!doctype html><html><head><style>header{background:navy;color:white}</style></head><body><header><h1>White heading</h1><h2>White subheading</h2><h3>White section</h3><h4>White detail</h4><b>White bold</b><strong>White emphasis</strong></header></body></html>";
        let body = axum::body::to_bytes(content_response(page.into()).into_body(), usize::MAX)
            .await
            .unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        let appended = body
            .strip_prefix(page)
            .expect("authored HTML stays verbatim");
        let (base_style, _) = appended
            .strip_prefix("<style>@layer bc-base{")
            .unwrap()
            .split_once("</style>")
            .unwrap();
        for rule in base_style.split('}') {
            let Some((selectors, declarations)) = rule.rsplit_once('{') else {
                continue;
            };
            if !selectors.split(',').any(|selector| {
                matches!(selector.trim(), "h1" | "h2" | "h3" | "h4" | "b" | "strong")
            }) {
                continue;
            }
            for declaration in declarations.split(';') {
                let Some((property, _)) = declaration.split_once(':') else {
                    continue;
                };
                assert_ne!(
                    property.trim(),
                    "color",
                    "base {selectors} rule overrides the authored color inheritance: {declaration}"
                );
            }
        }
    }

    async fn test_app() -> (axum::Router, Uuid, SqlitePool) {
        test_app_with_origins(None).await
    }

    async fn test_app_with_origins(
        allowed_origins: Option<&str>,
    ) -> (axum::Router, Uuid, SqlitePool) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql("PRAGMA foreign_keys=ON; CREATE TABLE workspaces (id BLOB PRIMARY KEY);")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../../db/migrations/20261027090000_workspace_inputs.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../../db/migrations/20261028120000_workspace_input_priority.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../../db/migrations/20261030120000_workspace_input_schedule.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../../db/migrations/20261122090000_workspace_input_follow_up.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../../db/migrations/20261122090001_workspace_input_expiry.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let workspace = Uuid::new_v4();
        sqlx::query("INSERT INTO workspaces (id) VALUES (?)")
            .bind(workspace)
            .execute(&pool)
            .await
            .unwrap();
        (
            axum::Router::new()
                .nest(
                    "/api/workspaces/{workspace_id}/inputs",
                    input_routes(allowed_origins).layer(axum::middleware::from_fn_with_state(
                        pool.clone(),
                        require_live_workspace,
                    )),
                )
                .with_state(pool.clone()),
            workspace,
            pool,
        )
    }

    async fn request(
        app: axum::Router,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        use tower::ServiceExt;
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .header("x-bc-input-requester", "test-requester")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 3 * 1024 * 1024)
            .await
            .unwrap();
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or_default(),
        )
    }

    #[tokio::test]
    async fn routes_scope_content_answers_and_server_provenance() {
        use serde_json::json;
        let (app, workspace, pool) = test_app().await;
        let root = format!("/api/workspaces/{workspace}/inputs");
        let (status, _, created) = request(app.clone(), "POST", &format!("{root}/agent"), json!({
            "request_id":"create", "expected_sequence":0,"external_key":"decision",
            "content":{"title":"Decision","html":"<p>Choose</p>","contract":{"choices":[],"allow_text":true,"allow_no_answer_yet":true}}
        })).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let id = created["data"]["input_id"].as_str().unwrap();
        assert_eq!(created["data"]["event"]["actor_kind"], "agent_mcp");
        let priority_url = format!("{root}/{id}/priority");
        let (status, _, result) =
            request(app.clone(), "POST", &priority_url, json!({"priority":"P0"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["data"]["priority"], "P0");
        assert_eq!(result["data"]["sequence"], 1);
        assert_eq!(
            request(app.clone(), "POST", &priority_url, json!({"priority":"P5"}))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            request(
                app.clone(),
                "POST",
                &priority_url,
                json!({"priority":"P1", "actor_kind":"agent_mcp"})
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );

        let (status, headers, _) = request(
            app.clone(),
            "GET",
            &format!("{root}/{id}/versions/1/content"),
            json!(null),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_SECURITY_POLICY], INPUT_CONTENT_CSP);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        let foreign = format!("/api/workspaces/{}/inputs/{id}", Uuid::new_v4());
        assert_eq!(
            request(app.clone(), "GET", &foreign, json!(null)).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            request(
                app.clone(),
                "GET",
                &format!("{foreign}/versions/1/content"),
                json!(null)
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        let body = json!({"request_id":"answer","expected_sequence":1,"version":1,"answer":{"text":"yes"}});
        assert_eq!(
            request(
                app.clone(),
                "POST",
                &format!("{root}/{id}/agent/answer"),
                body.clone()
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        let mut forged = body.clone();
        forged["actor_kind"] = json!("agent_mcp");
        assert_eq!(
            request(app.clone(), "POST", &format!("{root}/{id}/answer"), forged)
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let (status, _, answer) =
            request(app.clone(), "POST", &format!("{root}/{id}/answer"), body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["event"]["actor_kind"], "owner_ui");
        assert_eq!(answer["data"]["event"]["payload"]["answer"]["text"], "yes");
        let (status, _, result) =
            request(app.clone(), "POST", &priority_url, json!({"priority":"P1"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["data"]["priority"], "P1");
        assert_eq!(result["data"]["sequence"], 2);
        assert_eq!(
            request(
                app.clone(),
                "POST",
                &format!("{root}/{id}/close"),
                json!({"request_id":"close", "expected_sequence":2, "status":"closed"})
            )
            .await
            .0,
            StatusCode::OK
        );
        let (status, _, result) =
            request(app.clone(), "POST", &priority_url, json!({"priority":"P3"})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(result["message"], "INVALID_TRANSITION");
        assert_eq!(
            WorkspaceInput::get(&pool, workspace, id)
                .await
                .unwrap()
                .priority,
            "P1"
        );

        let (_, _, verified) = request(
            app.clone(),
            "GET",
            &format!("{root}/{id}/verify"),
            json!(null),
        )
        .await;
        assert_eq!(verified["data"]["valid"], true);
        sqlx::query("DELETE FROM workspaces WHERE id=?")
            .bind(workspace)
            .execute(&pool)
            .await
            .unwrap();
        for suffix in [
            String::new(),
            "/events".into(),
            format!("/{id}"),
            format!("/{id}/verify"),
            format!("/{id}/versions/1/content"),
        ] {
            assert_eq!(
                request(app.clone(), "GET", &format!("{root}{suffix}"), json!(null))
                    .await
                    .0,
                StatusCode::NOT_FOUND
            );
        }
        assert!(
            WorkspaceInput::verify(&pool, workspace, id)
                .await
                .unwrap()
                .valid
        );
    }

    #[test]
    fn answer_notice_formats_trims_and_strips_control_characters() {
        let answer = InputAnswer {
            choice_id: Some("a".into()),
            text: Some(format!("  ok\x1b[201~{}  ", "x".repeat(3000))),
        };
        let notice = answer_notice("in-1", "Pick\none", &answer);
        let expected = format!(
            "[BetterCoding Input answered] in-1 \"Pick\none\" choice=a text=ok [201~{}",
            "x".repeat(NOTICE_TEXT_CHARS - 8)
        );
        assert_eq!(notice, expected);
        assert_eq!(
            answer_notice("in-2", "T", &InputAnswer::default()),
            "[BetterCoding Input answered] in-2 \"T\" choice=none text="
        );
    }

    async fn answered_event() -> (SqlitePool, InputEvent) {
        answer_event(serde_json::json!({"choice_id":"yes","text":"go"}), None).await
    }

    async fn answer_event(
        answer: serde_json::Value,
        disposition: Option<&str>,
    ) -> (SqlitePool, InputEvent) {
        use serde_json::json;
        let (app, workspace, pool) = test_app().await;
        let root = format!("/api/workspaces/{workspace}/inputs");
        let (_, _, created) = request(app.clone(), "POST", &format!("{root}/agent"), json!({
            "request_id":"create", "expected_sequence":0,"external_key":"decision",
            "content":{"title":"Ship it?","html":"<p>Choose</p>","contract":{"choices":[{"id":"yes","label":"Yes"}],"allow_text":true,"allow_no_answer_yet":true}}
        })).await;
        let id = created["data"]["input_id"].as_str().unwrap().to_string();
        let mut body =
            json!({"request_id":"answer","expected_sequence":1,"version":1,"answer":answer});
        if let Some(disposition) = disposition {
            body["disposition"] = json!(disposition);
        }
        let (status, _, answer) = request(app, "POST", &format!("{root}/{id}/answer"), body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        (
            pool,
            serde_json::from_value(answer["data"]["event"].clone()).unwrap(),
        )
    }

    #[tokio::test]
    async fn answer_notice_reaches_a_running_agent() {
        let (pool, event) = answered_event().await;
        let sent = std::sync::Mutex::new(None);
        let outcome = notify_agent(&pool, &event, |text| {
            *sent.lock().unwrap() = Some(text);
            async { Ok(SendCliTextResponse { submitted: true }) }
        })
        .await;
        assert_eq!(outcome, AnswerDelivery::Delivered);
        assert_eq!(
            sent.into_inner().unwrap().unwrap(),
            format!(
                "[BetterCoding Input answered] {} \"Ship it?\" choice=yes text=go",
                event.input_id
            )
        );
    }

    #[tokio::test]
    async fn no_answer_yet_does_not_wake_the_agent() {
        let (pool, event) = answer_event(serde_json::json!({}), None).await;
        let outcome = notify_agent(&pool, &event, |_| async {
            panic!("no answer yet must not be sent")
        })
        .await;
        assert_eq!(outcome, AnswerDelivery::Skipped);
    }

    #[tokio::test]
    async fn kept_answer_tells_the_agent_to_leave_the_input_open() {
        let (pool, event) = answer_event(
            serde_json::json!({"text":"more context"}),
            Some("keep_open"),
        )
        .await;
        assert_eq!(event.payload["status"], "open");
        let outcome = notify_agent(&pool, &event, |text| {
            assert!(text.contains("text=more context"));
            assert!(text.contains("The owner chose Submit and keep. Leave this Input open."));
            async { Ok(SendCliTextResponse { submitted: true }) }
        })
        .await;
        assert_eq!(outcome, AnswerDelivery::Delivered);
    }

    #[tokio::test]
    async fn explicit_close_with_no_answer_still_skips_the_agent_notice() {
        let (pool, event) = answer_event(serde_json::json!({}), Some("close")).await;
        assert_eq!(event.payload["status"], "closed");
        assert_eq!(event.payload["no_answer_yet"], true);
        let outcome = notify_agent(&pool, &event, |_| async {
            panic!("no answer yet must not be sent")
        })
        .await;
        assert_eq!(outcome, AnswerDelivery::Skipped);
    }

    #[tokio::test]
    async fn answer_notice_without_a_running_agent_keeps_the_answer() {
        let (pool, event) = answered_event().await;
        let outcome = notify_agent(&pool, &event, |_| async {
            Err(ApiError::Conflict("no agent".into()))
        })
        .await;
        assert_eq!(outcome, AnswerDelivery::NoSession);
        let detail =
            WorkspaceInput::detail(&pool, event.workspace_id, &event.input_id, None, false)
                .await
                .unwrap();
        assert_eq!(detail.input.status, "answered");
        assert_eq!(detail.answers.len(), 1);
    }

    #[tokio::test]
    async fn answer_notice_delivery_error_keeps_the_answer() {
        let (pool, event) = answered_event().await;
        let outcome = notify_agent(&pool, &event, |_| async {
            Err(ApiError::BadGateway("tmux did not confirm".into()))
        })
        .await;
        assert_eq!(outcome, AnswerDelivery::Failed);
        let detail =
            WorkspaceInput::detail(&pool, event.workspace_id, &event.input_id, None, false)
                .await
                .unwrap();
        assert_eq!(detail.input.status, "answered");
        assert_eq!(detail.answers.len(), 1);
    }

    #[tokio::test]
    async fn owner_follow_up_keeps_input_open_and_reaches_the_agent_as_a_follow_up() {
        use serde_json::json;
        let (app, workspace, pool) = test_app().await;
        let root = format!("/api/workspaces/{workspace}/inputs");
        let (_, _, created) = request(app.clone(), "POST", &format!("{root}/agent"), json!({
            "request_id":"create", "expected_sequence":0,"external_key":"decision",
            "content":{"title":"Decision","html":"<p>Choose</p>","contract":{"choices":[],"allow_text":true,"allow_no_answer_yet":false}}
        })).await;
        let id = created["data"]["input_id"].as_str().unwrap();
        let url = format!("{root}/{id}/follow-up");
        let body = json!({"request_id":"follow-up","expected_sequence":1,"text":"Do not act yet"});
        let mut forged = body.clone();
        forged["actor_kind"] = json!("agent_mcp");
        assert_eq!(
            request(app.clone(), "POST", &url, forged).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let (status, _, receipt) = request(app.clone(), "POST", &url, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["data"]["status"], "open");
        assert_eq!(receipt["data"]["version"], 1);
        assert_eq!(receipt["data"]["event"]["actor_kind"], "owner_ui");
        assert_eq!(receipt["data"]["event"]["event_type"], "follow_up_posted");
        assert_eq!(request(app.clone(), "POST", &url, body).await.2, receipt);

        let (_, _, list) = request(app.clone(), "GET", &root, json!(null)).await;
        let listed = &list["data"]["inputs"][0];
        assert_eq!(list["data"]["pending_count"], 1);
        assert_eq!(list["data"]["awaiting_agent_count"], 1);
        assert_eq!(listed["input"]["status"], "open");
        assert_eq!(listed["awaiting_agent"], true);
        assert_eq!(listed["answers"], json!([]));
        assert_eq!(listed["thread"][0]["event_type"], "follow_up_posted");
        assert_eq!(listed["thread"][0]["payload"]["text"], "Do not act yet");

        let event: InputEvent = serde_json::from_value(receipt["data"]["event"].clone()).unwrap();
        let sent = std::sync::Mutex::new(None);
        let outcome = notify_agent(&pool, &event, |text| {
            *sent.lock().unwrap() = Some(text);
            async { Ok(SendCliTextResponse { submitted: true }) }
        })
        .await;
        assert_eq!(outcome, AnswerDelivery::Delivered);
        assert_eq!(
            sent.into_inner().unwrap().unwrap(),
            format!(
                "[BetterCoding Input follow-up, not an answer; the Input stays open] {id} \"Decision\" text=Do not act yet"
            )
        );
    }

    #[test]
    fn write_bodies_refuse_actor_kind() {
        assert!(
            serde_json::from_value::<AnswerInput>(serde_json::json!({
                "request_id":"a", "expected_sequence":1, "version":1,
                "answer":{"text":"yes"}, "actor_kind":"owner_ui"
            }))
            .is_err()
        );
    }
}
