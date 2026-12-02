use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use db::models::workspace::{CreateWorkspace, Workspace};
use deployment::Deployment;
use local_deployment::LocalDeployment;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

async fn put_policy(app: &Router, workspace_id: Uuid, body: Value) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::put(format!("/workspaces/{workspace_id}/loop-automation"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice::<Value>(&body).unwrap()["data"]["policy"].clone()
}

#[tokio::test]
async fn settings_save_keeps_an_explicit_off() {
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

    shutdown.cancel();
}
