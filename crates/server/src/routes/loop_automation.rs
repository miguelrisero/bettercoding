//! REST API for agentic-loop automation (part 1): the per-workspace "keep
//! going" policy plus manual wake-ups ("ping at 05:00 UTC"). The supervisor
//! (`local_deployment::loop_supervisor`) consumes what these write.

use axum::{
    Json, Router,
    extract::{Path, State},
    response::Json as ResponseJson,
    routing::{delete, get, post},
};
use chrono::{DateTime, Utc};
use db::models::{
    loop_automation::{LoopAutomation, ScheduledWakeup, WakeupKind},
    session::Session,
};
use deployment::Deployment;
use local_deployment::pty::{CliPromptDelivery, send_cli_keys};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use ts_rs::TS;
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{DeploymentImpl, error::ApiError};

/// Combined policy + pending wake-ups for a workspace (one round-trip for the UI).
#[derive(Debug, Serialize, TS)]
#[ts(export)]
pub struct LoopAutomationStatus {
    /// The effective policy, or `None` if the workspace does not exist.
    pub policy: Option<LoopAutomation>,
    pub pending_wakeups: Vec<ScheduledWakeup>,
    /// A prompt parked by an earlier build, which may be automatic retry text.
    /// It waits until the user sends or discards it.
    pub held_prompt: Option<String>,
}

#[derive(Debug, Deserialize, TS)]
#[ts(export)]
pub struct UpsertLoopAutomationRequest {
    /// The Keep going switch as the client shows it. Hosts that predate
    /// `toggled` require it on every save.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// `true` when the user flipped the switch, so `enabled` is applied.
    /// `false` for a settings save, which keeps the stored switch.
    #[serde(default)]
    pub toggled: Option<bool>,
    #[serde(default)]
    pub retry_interval_secs: Option<i64>,
    #[serde(default)]
    pub continuation_prompt: Option<String>,
    #[serde(default)]
    pub max_attempts: Option<i64>,
}

#[derive(Debug, Deserialize, TS)]
#[ts(export)]
pub struct CreateWakeupRequest {
    /// When to fire (UTC). The supervisor delivers the prompt into the CLI pane.
    #[ts(type = "string")]
    pub fire_at: DateTime<Utc>,
    /// Message to deliver; falls back to the policy's continuation prompt.
    #[serde(default)]
    pub prompt: Option<String>,
}

/// The held prompt the user acts on, as the status showed it.
#[derive(Debug, Deserialize)]
pub struct HeldPromptRequest {
    pub prompt: String,
}

/// Lower bound on the retry interval so a misconfiguration can't hammer the pane.
const MIN_RETRY_INTERVAL_SECS: i64 = 60;
/// Upper bound on the retry interval (one week), so the supervisor's time math
/// stays in range.
const MAX_RETRY_INTERVAL_SECS: i64 = 7 * 24 * 60 * 60;

async fn status_for(
    pool: &SqlitePool,
    workspace_id: Uuid,
) -> Result<LoopAutomationStatus, sqlx::Error> {
    let policy = LoopAutomation::get(pool, workspace_id).await?;
    let pending_wakeups = ScheduledWakeup::list_for_workspace(pool, workspace_id, false).await?;
    let held_prompt = Session::peek_pending_cli_prompt_for_workspace(pool, workspace_id)
        .await?
        .filter(|parked| parked.held)
        .map(|parked| parked.prompt);
    Ok(LoopAutomationStatus {
        policy,
        pending_wakeups,
        held_prompt,
    })
}

pub async fn get_status(
    State(deployment): State<DeploymentImpl>,
    Path(workspace_id): Path<Uuid>,
) -> Result<ResponseJson<ApiResponse<LoopAutomationStatus>>, ApiError> {
    Ok(ResponseJson(ApiResponse::success(
        status_for(&deployment.db().pool, workspace_id).await?,
    )))
}

pub async fn upsert_policy(
    State(deployment): State<DeploymentImpl>,
    Path(workspace_id): Path<Uuid>,
    Json(payload): Json<UpsertLoopAutomationRequest>,
) -> Result<ResponseJson<ApiResponse<LoopAutomationStatus>>, ApiError> {
    apply_upsert(&deployment.db().pool, workspace_id, payload).await?;
    Ok(ResponseJson(ApiResponse::success(
        status_for(&deployment.db().pool, workspace_id).await?,
    )))
}

async fn apply_upsert(
    pool: &SqlitePool,
    workspace_id: Uuid,
    payload: UpsertLoopAutomationRequest,
) -> Result<(), sqlx::Error> {
    let retry_interval_secs = payload
        .retry_interval_secs
        .unwrap_or(LoopAutomation::DEFAULT_RETRY_INTERVAL_SECS)
        .clamp(MIN_RETRY_INTERVAL_SECS, MAX_RETRY_INTERVAL_SECS);
    let continuation_prompt = payload
        .continuation_prompt
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| LoopAutomation::DEFAULT_CONTINUATION.to_string());
    let max_attempts = payload
        .max_attempts
        .unwrap_or(LoopAutomation::DEFAULT_MAX_ATTEMPTS)
        .max(0);

    LoopAutomation::upsert(
        pool,
        workspace_id,
        switch_change(payload.enabled, payload.toggled),
        retry_interval_secs,
        &continuation_prompt,
        max_attempts,
    )
    .await?;

    Ok(())
}

/// The switch value a save writes, or `None` to keep the stored one. A client
/// that predates `toggled` sends `enabled: true` with every settings save, so
/// only its `false` is applied: an explicit OFF survives its saves.
fn switch_change(enabled: Option<bool>, toggled: Option<bool>) -> Option<bool> {
    match toggled {
        Some(true) => enabled,
        Some(false) => None,
        None => enabled.filter(|on| !on),
    }
}

pub async fn create_wakeup(
    State(deployment): State<DeploymentImpl>,
    Path(workspace_id): Path<Uuid>,
    Json(payload): Json<CreateWakeupRequest>,
) -> Result<ResponseJson<ApiResponse<ScheduledWakeup>>, ApiError> {
    let pool = &deployment.db().pool;
    let prompt = payload.prompt.filter(|p| !p.trim().is_empty());
    let wakeup = ScheduledWakeup::create(
        pool,
        workspace_id,
        payload.fire_at,
        WakeupKind::Manual,
        prompt.as_deref(),
        1,
    )
    .await?;
    Ok(ResponseJson(ApiResponse::success(wakeup)))
}

pub async fn delete_wakeup(
    State(deployment): State<DeploymentImpl>,
    Path(wakeup_id): Path<Uuid>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    ScheduledWakeup::delete(&deployment.db().pool, wakeup_id).await?;
    Ok(ResponseJson(ApiResponse::success(())))
}

/// Send the held prompt the user chose to send: to the agent's live pane now,
/// or with the next terminal attach.
pub async fn send_held_prompt(
    State(deployment): State<DeploymentImpl>,
    Path(workspace_id): Path<Uuid>,
    Json(payload): Json<HeldPromptRequest>,
) -> Result<ResponseJson<ApiResponse<LoopAutomationStatus>>, ApiError> {
    let pool = &deployment.db().pool;
    let Some(_claim) = CliPromptDelivery::try_claim(workspace_id) else {
        return Err(ApiError::Conflict(
            "A prompt delivery is in progress".to_string(),
        ));
    };
    if !Session::release_held_cli_prompt(pool, workspace_id, &payload.prompt).await? {
        return Err(held_prompt_changed());
    }
    if let Some(parked) = Session::peek_pending_cli_prompt_for_workspace(pool, workspace_id).await?
        && parked.prompt == payload.prompt
        && send_cli_keys(workspace_id, &parked.prompt).await
    {
        Session::clear_pending_cli_prompt(pool, parked.session_id, &parked.prompt).await?;
    }
    Ok(ResponseJson(ApiResponse::success(
        status_for(&deployment.db().pool, workspace_id).await?,
    )))
}

pub async fn discard_held_prompt(
    State(deployment): State<DeploymentImpl>,
    Path(workspace_id): Path<Uuid>,
    Json(payload): Json<HeldPromptRequest>,
) -> Result<ResponseJson<ApiResponse<LoopAutomationStatus>>, ApiError> {
    if !Session::discard_held_cli_prompt(&deployment.db().pool, workspace_id, &payload.prompt)
        .await?
    {
        return Err(held_prompt_changed());
    }
    Ok(ResponseJson(ApiResponse::success(
        status_for(&deployment.db().pool, workspace_id).await?,
    )))
}

fn held_prompt_changed() -> ApiError {
    ApiError::Conflict("The held prompt was sent, discarded or replaced".to_string())
}

pub fn router() -> Router<DeploymentImpl> {
    Router::new()
        .route(
            "/workspaces/{workspace_id}/loop-automation",
            get(get_status).put(upsert_policy),
        )
        .route(
            "/workspaces/{workspace_id}/loop-automation/wakeups",
            post(create_wakeup),
        )
        .route(
            "/workspaces/{workspace_id}/loop-automation/held-prompt/send",
            post(send_held_prompt),
        )
        .route(
            "/workspaces/{workspace_id}/loop-automation/held-prompt/discard",
            post(discard_held_prompt),
        )
        .route(
            "/loop-automation/wakeups/{wakeup_id}",
            delete(delete_wakeup),
        )
}

#[cfg(test)]
mod tests {
    use db::models::workspace::{CreateWorkspace, Workspace};
    use serde_json::{Value, json};

    use super::*;

    async fn workspace() -> (SqlitePool, Uuid) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations_for_tests(&pool).await.unwrap();
        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "keep-going".into(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        (pool, workspace.id)
    }

    /// Save `body` as the PUT route does and return the effective policy.
    async fn save(pool: &SqlitePool, id: Uuid, body: Value) -> LoopAutomation {
        let payload: UpsertLoopAutomationRequest = serde_json::from_value(body).unwrap();
        apply_upsert(pool, id, payload).await.unwrap();
        LoopAutomation::get(pool, id).await.unwrap().unwrap()
    }

    fn toggle(on: bool) -> Value {
        json!({ "enabled": on, "toggled": true })
    }

    #[tokio::test]
    async fn toggle_sets_the_switch() {
        let (pool, id) = workspace().await;
        assert!(!save(&pool, id, toggle(false)).await.enabled);
        assert!(save(&pool, id, toggle(true)).await.enabled);
    }

    #[tokio::test]
    async fn settings_save_keeps_an_explicit_off() {
        let (pool, id) = workspace().await;
        save(&pool, id, toggle(false)).await;

        // The client opened its form while the switch showed ON.
        let body = json!({ "enabled": true, "toggled": false, "retry_interval_secs": 900 });
        let policy = save(&pool, id, body).await;

        assert!(!policy.enabled);
        assert_eq!(policy.retry_interval_secs, 900);
    }

    #[tokio::test]
    async fn legacy_settings_save_keeps_an_explicit_off() {
        let (pool, id) = workspace().await;
        save(&pool, id, toggle(false)).await;

        // A client older than `toggled` sends `enabled: true` with every save.
        let body = json!({
            "enabled": true,
            "retry_interval_secs": 900,
            "continuation_prompt": "Go on.",
            "max_attempts": 5,
        });

        assert!(!save(&pool, id, body).await.enabled);
    }

    #[tokio::test]
    async fn legacy_off_turns_the_loop_off() {
        let (pool, id) = workspace().await;
        assert!(!save(&pool, id, json!({ "enabled": false })).await.enabled);
    }

    #[tokio::test]
    async fn explicit_null_keeps_the_switch() {
        let (pool, id) = workspace().await;
        save(&pool, id, toggle(false)).await;

        let nulls = json!({ "enabled": null, "toggled": null, "retry_interval_secs": null });
        assert!(!save(&pool, id, nulls).await.enabled);
        let null_toggle = json!({ "enabled": null, "toggled": true });
        assert!(!save(&pool, id, null_toggle).await.enabled);
    }

    #[tokio::test]
    async fn first_settings_save_stores_an_on_policy() {
        let (pool, id) = workspace().await;

        let body = json!({ "enabled": true, "toggled": false, "retry_interval_secs": 900 });
        let policy = save(&pool, id, body).await;

        assert!(policy.enabled);
        let stored: Option<bool> =
            sqlx::query_scalar("SELECT enabled FROM loop_automations WHERE workspace_id = ?")
                .bind(id)
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert_eq!(stored, Some(true));
    }

    #[tokio::test]
    async fn retry_interval_is_kept_in_bounds() {
        let (pool, id) = workspace().await;

        let huge = json!({ "toggled": false, "retry_interval_secs": i64::MAX });
        assert_eq!(
            save(&pool, id, huge).await.retry_interval_secs,
            MAX_RETRY_INTERVAL_SECS
        );
        let tiny = json!({ "toggled": false, "retry_interval_secs": 1 });
        assert_eq!(
            save(&pool, id, tiny).await.retry_interval_secs,
            MIN_RETRY_INTERVAL_SECS
        );
    }

    #[tokio::test]
    async fn status_shows_only_a_held_prompt() {
        let (pool, id) = workspace().await;
        let session = Session::create(
            &pool,
            &db::models::session::CreateSession {
                executor: None,
                name: None,
            },
            Uuid::new_v4(),
            id,
        )
        .await
        .unwrap();
        // A prompt parked by a build without prompt sources.
        sqlx::query("UPDATE sessions SET pending_cli_prompt = 'Continue.' WHERE id = ?")
            .bind(session.id)
            .execute(&pool)
            .await
            .unwrap();
        // The status names the held row, so Discard drops only that row.
        let held = status_for(&pool, id).await.unwrap().held_prompt;
        assert_eq!(
            serde_json::to_value(held).unwrap(),
            json!({ "session_id": session.id, "prompt": "Continue." })
        );

        Session::discard_held_cli_prompt(&pool, session.id, "Continue.")
            .await
            .unwrap();
        assert!(status_for(&pool, id).await.unwrap().held_prompt.is_none());
    }

    #[tokio::test]
    async fn turning_off_deletes_pending_wakeups() {
        let (pool, id) = workspace().await;
        for kind in [WakeupKind::RateLimitRetry, WakeupKind::Manual] {
            ScheduledWakeup::create(&pool, id, Utc::now(), kind, None, 1)
                .await
                .unwrap();
        }

        save(&pool, id, toggle(false)).await;

        let pending = ScheduledWakeup::list_for_workspace(&pool, id, false)
            .await
            .unwrap();
        assert!(pending.is_empty());
    }
}
