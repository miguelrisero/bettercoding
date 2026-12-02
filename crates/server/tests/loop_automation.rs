use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use db::models::{
    session::{CreateSession, Session},
    workspace::{CreateWorkspace, Workspace},
};
use deployment::Deployment;
use local_deployment::LocalDeployment;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

async fn call(
    app: &Router,
    request: axum::http::request::Builder,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            request
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn put_policy(app: &Router, workspace_id: Uuid, body: Value) -> Value {
    let request = Request::put(format!("/workspaces/{workspace_id}/loop-automation"));
    let (status, body) = call(app, request, body).await;
    assert_eq!(status, StatusCode::OK);
    body["data"]["policy"].clone()
}

/// One test: the deployment's caches are process-wide.
#[tokio::test]
async fn settings_keep_an_explicit_off_and_a_held_prompt_is_only_discarded() {
    let data_dir = TempDir::new().unwrap();
    // This integration test is its own process and owns the environment before
    // LocalDeployment initializes its process-wide caches.
    unsafe {
        std::env::set_var("BC_DATA_DIR", data_dir.path());
        std::env::set_var("DISABLE_LOOP_AUTOMATION", "1");
        std::env::set_var("DISABLE_CLI_SESSION_REAP", "1");
        std::env::set_var("DISABLE_WORKTREE_CLEANUP", "1");
        std::env::remove_var("BC_SHARED_API_BASE");
        std::env::remove_var("BC_SHARED_RELAY_API_BASE");
    }
    let shutdown = CancellationToken::new();
    let deployment = LocalDeployment::new(shutdown.child_token()).await.unwrap();
    let app = Router::new()
        .merge(server::routes::loop_automation::router())
        .with_state(deployment.clone());
    let workspace = Workspace::create(
        &deployment.db().pool,
        &CreateWorkspace {
            branch: "keep-going".into(),
            name: None,
        },
        Uuid::new_v4(),
    )
    .await
    .unwrap();

    // Client B turns Keep going OFF.
    let off = json!({ "enabled": false, "toggled": true });
    let policy = put_policy(&app, workspace.id, off).await;
    assert_eq!(policy["enabled"], false);

    // Client A then saves the settings form it opened while the switch showed ON.
    let settings = json!({
        "enabled": true,
        "toggled": false,
        "retry_interval_secs": 900,
        "continuation_prompt": "Go on.",
        "max_attempts": 5,
    });
    let policy = put_policy(&app, workspace.id, settings).await;
    assert_eq!(policy["enabled"], false);
    assert_eq!(policy["retry_interval_secs"], 900);

    // A client older than `toggled` sends `enabled: true` with every settings save.
    let legacy = json!({ "enabled": true, "retry_interval_secs": 600 });
    let policy = put_policy(&app, workspace.id, legacy).await;
    assert_eq!(policy["enabled"], false);

    // Only the toggle changes the switch.
    let on = json!({ "enabled": true, "toggled": true });
    let policy = put_policy(&app, workspace.id, on).await;
    assert_eq!(policy["enabled"], true);

    // A prompt parked by a build without prompt sources is held. The user can
    // only discard it, by its row and its text.
    let session = Session::create(
        &deployment.db().pool,
        &CreateSession {
            executor: None,
            name: None,
        },
        Uuid::new_v4(),
        workspace.id,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE sessions SET pending_cli_prompt = 'Continue.' WHERE id = ?")
        .bind(session.id)
        .execute(&deployment.db().pool)
        .await
        .unwrap();
    let held = format!("/workspaces/{}/loop-automation/held-prompt", workspace.id);
    let prompt = json!({ "prompt": "Continue." });
    let (status, _) = call(&app, Request::post(format!("{held}/send")), prompt).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let row = json!({ "session_id": session.id, "prompt": "Continue." });
    let (status, body) = call(&app, Request::post(format!("{held}/discard")), row).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["held_prompt"], Value::Null);

    shutdown.cancel();
}
