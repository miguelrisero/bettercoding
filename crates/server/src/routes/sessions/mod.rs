pub mod queue;
pub mod review;

use std::str::FromStr;

use axum::{
    Extension, Json, Router,
    extract::{Query, State},
    http::StatusCode,
    middleware::from_fn_with_state,
    response::Json as ResponseJson,
    routing::{get, post},
};
use db::models::{
    cli_native_record::CliNativeRecord,
    coding_agent_turn::CodingAgentTurn,
    execution_process::{ExecutionProcess, ExecutionProcessRunReason},
    requests::UpdateSession,
    scratch::{Scratch, ScratchType},
    session::{CreateSession, Session, SessionError},
    session_queued_message::QueuedMessageSource,
    workspace::{Workspace, WorkspaceError},
    workspace_repo::WorkspaceRepo,
};
use deployment::Deployment;
use executors::{
    executors::{BaseCodingAgent, claude::native::adapt_native_claude_line},
    profile::ExecutorConfig,
};
use serde::{Deserialize, Serialize};
use services::services::{
    cli_collab::{CliCollabError, DispatchOutcome, RetryDispatchContext, needs_retry_preflight},
    container::ContainerService,
};
use ts_rs::TS;
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{
    DeploymentImpl, error::ApiError, middleware::load_session_middleware,
    routes::workspaces::execution::RunScriptError,
};

#[derive(Debug, Deserialize)]
pub struct SessionQuery {
    pub workspace_id: Uuid,
}

#[derive(Debug, Deserialize, TS)]
pub struct CreateSessionRequest {
    pub workspace_id: Uuid,
    pub executor: Option<String>,
    pub name: Option<String>,
}

pub async fn get_sessions(
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<SessionQuery>,
) -> Result<ResponseJson<ApiResponse<Vec<Session>>>, ApiError> {
    let pool = &deployment.db().pool;
    let sessions = Session::find_by_workspace_id(pool, query.workspace_id).await?;
    Ok(ResponseJson(ApiResponse::success(sessions)))
}

pub async fn get_session(
    Extension(session): Extension<Session>,
) -> Result<ResponseJson<ApiResponse<Session>>, ApiError> {
    Ok(ResponseJson(ApiResponse::success(session)))
}

pub async fn create_session(
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<CreateSessionRequest>,
) -> Result<ResponseJson<ApiResponse<Session>>, ApiError> {
    let pool = &deployment.db().pool;

    // Verify workspace exists
    let _workspace = Workspace::find_by_id(pool, payload.workspace_id)
        .await?
        .ok_or(ApiError::Workspace(WorkspaceError::ValidationError(
            "Workspace not found".to_string(),
        )))?;

    let session = Session::create(
        pool,
        &CreateSession {
            executor: payload.executor,
            name: payload.name,
        },
        Uuid::new_v4(),
        payload.workspace_id,
    )
    .await?;

    Ok(ResponseJson(ApiResponse::success(session)))
}

/// The model and effort a session runs with. `None` means unknown: the
/// composer then shows no model rather than a guess.
#[derive(Debug, PartialEq, Serialize, TS)]
pub struct SessionModel {
    pub model_id: Option<String>,
    pub reasoning_id: Option<String>,
}

async fn session_model(
    pool: &sqlx::SqlitePool,
    session: &Session,
) -> Result<SessionModel, ApiError> {
    let (model_id, reasoning_id) =
        crate::routes::terminal::resolve_cli_model_effort(pool, Some(session)).await?;
    Ok(SessionModel {
        model_id,
        reasoning_id,
    })
}

pub async fn get_session_model(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
) -> Result<ResponseJson<ApiResponse<SessionModel>>, ApiError> {
    let model = session_model(&deployment.db().pool, &session).await?;
    Ok(ResponseJson(ApiResponse::success(model)))
}

/// A session plus the model and effort its next CLI launch uses.
#[derive(Debug, Serialize)]
pub struct UpdatedSession {
    #[serde(flatten)]
    pub session: Session,
    pub cli_model_id: Option<String>,
    pub cli_reasoning_id: Option<String>,
}

/// A CLI launch value goes into the agent argv: allow model-id characters only.
/// An empty value clears the setting.
fn cli_launch_value(value: &str) -> Result<Option<String>, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || "-._:/[]".contains(c);
    if value.len() > 128 || !value.chars().all(allowed) {
        return Err(format!("invalid CLI launch value: {value:?}"));
    }
    Ok(Some(value.to_string()))
}

pub async fn update_session(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<UpdateSession>,
) -> Result<ResponseJson<ApiResponse<UpdatedSession>>, ApiError> {
    let pool = &deployment.db().pool;

    let (mut model, mut reasoning) = Session::get_cli_model_effort(pool, session.id).await?;
    let launch_changed = request.cli_model_id.is_some() || request.cli_reasoning_id.is_some();
    if let Some(value) = request.cli_model_id.as_deref() {
        model = cli_launch_value(value).map_err(ApiError::BadRequest)?;
    }
    if let Some(value) = request.cli_reasoning_id.as_deref() {
        reasoning = cli_launch_value(value).map_err(ApiError::BadRequest)?;
    }

    Session::update(pool, session.id, request.name.as_deref()).await?;
    if launch_changed {
        Session::set_cli_model_effort(pool, session.id, model.as_deref(), reasoning.as_deref())
            .await?;
    }

    let updated = Session::find_by_id(pool, session.id)
        .await?
        .ok_or(ApiError::Session(SessionError::NotFound))?;
    let (cli_model_id, cli_reasoning_id) = Session::get_cli_model_effort(pool, session.id).await?;

    Ok(ResponseJson(ApiResponse::success(UpdatedSession {
        session: updated,
        cli_model_id,
        cli_reasoning_id,
    })))
}

#[derive(Debug, Deserialize, TS)]
pub struct CreateFollowUpAttempt {
    pub prompt: String,
    pub executor_config: ExecutorConfig,
    pub retry_process_id: Option<Uuid>,
    pub force_when_dirty: Option<bool>,
    pub perform_git_reset: Option<bool>,
    #[serde(default)]
    pub replace: bool,
}

#[derive(Debug, Deserialize, TS)]
pub struct ResetProcessRequest {
    pub process_id: Uuid,
    pub force_when_dirty: Option<bool>,
    pub perform_git_reset: Option<bool>,
}

type DispatchResponse = (
    StatusCode,
    ResponseJson<ApiResponse<DispatchOutcome, DispatchOutcome>>,
);

fn dispatch_response(outcome: DispatchOutcome) -> DispatchResponse {
    if matches!(&outcome, DispatchOutcome::Conflict { .. }) {
        (
            StatusCode::CONFLICT,
            ResponseJson(ApiResponse::error_with_data(outcome)),
        )
    } else {
        (StatusCode::OK, ResponseJson(ApiResponse::success(outcome)))
    }
}

pub async fn follow_up(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<CreateFollowUpAttempt>,
) -> Result<DispatchResponse, ApiError> {
    let pool = &deployment.db().pool;
    payload
        .executor_config
        .executor
        .validate_prompt(&payload.prompt)
        .map_err(ApiError::Executor)?;

    if payload
        .executor_config
        .executor
        .requires_verified_cli_identity()
        && payload.retry_process_id.is_some()
    {
        return Err(ApiError::BadRequest(
            "Antigravity cannot rewind a conversation. Send a new message or start a new session."
                .into(),
        ));
    }

    // Load workspace from session
    let workspace = Workspace::find_by_id(pool, session.workspace_id)
        .await?
        .ok_or(ApiError::Workspace(WorkspaceError::ValidationError(
            "Workspace not found".to_string(),
        )))?;

    tracing::info!("{:?}", workspace);

    let guarded_retry =
        payload.retry_process_id.is_some() && needs_retry_preflight(&payload.executor_config);
    // A guarded retry recreates only a removed worktree before its preflight; it touches no transcript.
    let worktree_missing = workspace.worktree_deleted
        || workspace
            .container_ref
            .as_deref()
            .is_none_or(|dir| !std::path::Path::new(dir).exists());
    if !guarded_retry || worktree_missing {
        deployment
            .container()
            .ensure_container_exists(&workspace)
            .await?;
    }

    let executor_profile_id = payload.executor_config.profile_id();

    // Validate executor matches session if session has prior executions
    let expected_executor: Option<String> =
        ExecutionProcess::latest_executor_profile_for_session(pool, session.id)
            .await?
            .map(|profile| profile.executor.to_string())
            .or_else(|| session.executor.clone());

    if let Some(expected) = expected_executor {
        let actual = executor_profile_id.executor.to_string();
        if expected != actual {
            return Err(ApiError::Session(SessionError::ExecutorMismatch {
                expected,
                actual,
            }));
        }
    }

    if session.executor.is_none() && !guarded_retry {
        Session::update_executor(pool, session.id, &executor_profile_id.executor.to_string())
            .await?;
    }

    let retry = if let Some(process_id) = payload.retry_process_id {
        let reset_to_message_id = if guarded_retry {
            None
        } else {
            CodingAgentTurn::find_latest_session_info(pool, session.id)
                .await?
                .and_then(|info| info.message_id)
        };
        Some(RetryDispatchContext {
            process_id,
            force_when_dirty: payload.force_when_dirty.unwrap_or(false),
            perform_git_reset: payload.perform_git_reset.unwrap_or(true),
            reset_to_message_id,
        })
    } else {
        None
    };

    let dispatch = if let Some(retry) = retry {
        deployment
            .cli_collab()
            .dispatch_retry(
                &session,
                payload.prompt,
                payload.executor_config,
                QueuedMessageSource::Ui,
                payload.replace,
                retry,
            )
            .await
    } else {
        deployment
            .cli_collab()
            .dispatch_gate(
                &session,
                payload.prompt,
                payload.executor_config,
                QueuedMessageSource::Ui,
                payload.replace,
            )
            .await
    };
    let outcome = match dispatch {
        Ok(outcome) => outcome,
        Err(error @ CliCollabError::ClaudeTranscriptRestore(_)) => return Err(error.into()),
        Err(
            error @ (CliCollabError::RetryPreflight(_) | CliCollabError::FollowUpNotSupported(_)),
        ) => {
            return Err(ApiError::Conflict(error.to_string()));
        }
        Err(CliCollabError::ExecutorStartupAfterSpawn {
            execution_id,
            source,
        }) => {
            tracing::warn!(?source, %execution_id, session_id = %session.id, "follow-up dispatch failed after spawn");
            return Ok((
                StatusCode::CONFLICT,
                ResponseJson(ApiResponse::error(&format!(
                    "Execution {execution_id} started. The executor may have received the prompt before it stopped."
                ))),
            ));
        }
        Err(error) => {
            tracing::warn!(?error, session_id = %session.id, "follow-up dispatch gate failed closed");
            return Err(ApiError::Conflict(
                "Writer state could not be verified; the message was not dispatched".to_string(),
            ));
        }
    };
    let conflict = matches!(&outcome, DispatchOutcome::Conflict { .. });

    // Clear the draft follow-up scratch on successful spawn
    // This ensures the scratch is wiped even if the user navigates away quickly
    if !conflict
        && (!guarded_retry || matches!(&outcome, DispatchOutcome::Started { .. }))
        && let Err(e) = Scratch::delete(pool, session.id, &ScratchType::DraftFollowUp).await
    {
        // Log but don't fail the request - scratch deletion is best-effort
        tracing::debug!(
            "Failed to delete draft follow-up scratch for session {}: {}",
            session.id,
            e
        );
    }

    Ok(dispatch_response(outcome))
}

#[derive(Debug, Deserialize, TS)]
pub struct ForkRecoveryRequest {
    pub fork_parent_uuid: String,
    pub branch_leaf_uuid: String,
}

async fn latest_executor_config(
    pool: &sqlx::SqlitePool,
    session: &Session,
) -> Result<ExecutorConfig, ApiError> {
    if let Some(config) =
        ExecutionProcess::latest_executor_config_for_session(pool, session.id).await?
    {
        return Ok(config);
    }
    let executor = session
        .executor
        .as_deref()
        .and_then(|executor| BaseCodingAgent::from_str(executor).ok())
        .ok_or_else(|| {
            ApiError::BadRequest("No executor configuration exists for this session".to_string())
        })?;
    Ok(ExecutorConfig::new(executor))
}

pub async fn fork_recovery(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<ForkRecoveryRequest>,
) -> Result<DispatchResponse, ApiError> {
    let pool = &deployment.db().pool;
    let workspace = Workspace::find_by_id(pool, session.workspace_id)
        .await?
        .ok_or(ApiError::Workspace(WorkspaceError::ValidationError(
            "Workspace not found".to_string(),
        )))?;
    deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;
    let path = CliNativeRecord::dropped_branch_path(
        pool,
        session.id,
        &payload.fork_parent_uuid,
        &payload.branch_leaf_uuid,
    )
    .await?
    .ok_or_else(|| ApiError::BadRequest("The requested fork branch was not found".to_string()))?;
    let mut prompts = Vec::new();
    for record in path {
        if record.uuid.as_deref() == Some(payload.fork_parent_uuid.as_str())
            || record.kind != "user"
        {
            continue;
        }
        if let Ok(line) = adapt_native_claude_line(&record.raw, &record.claude_session_id)
            && let Some(prompt) = line.plain_user_text()
        {
            prompts.push(prompt);
        }
    }
    if prompts.is_empty() {
        return Err(ApiError::BadRequest(
            "The requested fork branch has no recoverable user messages".to_string(),
        ));
    }
    let prompt = if prompts.len() == 1 {
        prompts.pop().expect("one prompt exists")
    } else {
        format!(
            "Recovered messages from an alternate CLI branch:\n\n{}",
            prompts.join("\n\n--- recovered message ---\n\n")
        )
    };
    let executor_config = latest_executor_config(pool, &session).await?;
    let outcome = match deployment
        .cli_collab()
        .dispatch_gate(
            &session,
            prompt,
            executor_config,
            QueuedMessageSource::Recovery,
            false,
        )
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(?error, session_id = %session.id, "fork recovery dispatch failed closed");
            return Err(ApiError::Conflict(
                "Writer state could not be verified; recovery was not dispatched".to_string(),
            ));
        }
    };
    Ok(dispatch_response(outcome))
}

pub async fn reset_process(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<ResetProcessRequest>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    let force_when_dirty = payload.force_when_dirty.unwrap_or(false);
    let perform_git_reset = payload.perform_git_reset.unwrap_or(true);
    let lock = deployment.cli_collab().session_lock(session.id).await;
    let _guard = lock.lock().await;

    deployment
        .container()
        .reset_session_to_process(
            session.id,
            payload.process_id,
            perform_git_reset,
            force_when_dirty,
        )
        .await?;

    Ok(ResponseJson(ApiResponse::success(())))
}

pub async fn run_setup_script(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
) -> Result<ResponseJson<ApiResponse<ExecutionProcess, RunScriptError>>, ApiError> {
    let pool = &deployment.db().pool;

    let workspace = Workspace::find_by_id(pool, session.workspace_id)
        .await?
        .ok_or(ApiError::Workspace(WorkspaceError::ValidationError(
            "Workspace not found".to_string(),
        )))?;

    if ExecutionProcess::has_running_non_dev_server_processes_for_workspace(pool, workspace.id)
        .await?
    {
        return Ok(ResponseJson(ApiResponse::error_with_data(
            RunScriptError::ProcessAlreadyRunning,
        )));
    }

    deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;

    let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id).await?;
    let executor_action = match deployment.container().setup_actions_for_repos(&repos) {
        Some(action) => action,
        None => {
            return Ok(ResponseJson(ApiResponse::error_with_data(
                RunScriptError::NoScriptConfigured,
            )));
        }
    };

    let execution_process = deployment
        .container()
        .start_execution(
            &workspace,
            &session,
            &executor_action,
            &ExecutionProcessRunReason::SetupScript,
        )
        .await?;

    deployment
        .track_if_analytics_allowed(
            "setup_script_executed",
            serde_json::json!({
                "workspace_id": workspace.id.to_string(),
            }),
        )
        .await;

    Ok(ResponseJson(ApiResponse::success(execution_process)))
}

pub fn router(deployment: &DeploymentImpl) -> Router<DeploymentImpl> {
    let session_id_router = Router::new()
        .route("/", get(get_session).put(update_session))
        .route("/model", get(get_session_model))
        .route("/follow-up", post(follow_up))
        .route("/fork-recovery", post(fork_recovery))
        .route("/reset", post(reset_process))
        .route("/setup", post(run_setup_script))
        .route("/review", post(review::start_review))
        .layer(from_fn_with_state(
            deployment.clone(),
            load_session_middleware,
        ));

    let sessions_router = Router::new()
        .route("/", get(get_sessions).post(create_session))
        .nest("/{session_id}", session_id_router)
        .nest("/{session_id}/queue", queue::router(deployment));

    Router::new().nest("/sessions", sessions_router)
}

#[cfg(test)]
mod tests {
    use db::models::{
        session::{CreateSession, Session},
        workspace::{CreateWorkspace, Workspace},
    };
    use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};
    use uuid::Uuid;

    use super::{SessionModel, cli_launch_value, session_model};

    async fn pool_with_session() -> (SqlitePool, Session) {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations_for_tests(&pool).await.unwrap();
        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "session-model".to_string(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        let session = Session::create(
            &pool,
            &CreateSession {
                executor: Some("CLAUDE_CODE".to_string()),
                name: None,
            },
            Uuid::new_v4(),
            workspace.id,
        )
        .await
        .unwrap();
        (pool, session)
    }

    #[tokio::test]
    async fn session_model_reports_the_cli_launch_model_or_nothing() {
        let (pool, session) = pool_with_session().await;
        let unknown = SessionModel {
            model_id: None,
            reasoning_id: None,
        };
        assert_eq!(session_model(&pool, &session).await.unwrap(), unknown);

        Session::set_cli_model_effort(&pool, session.id, Some("haiku"), None)
            .await
            .unwrap();
        assert_eq!(
            session_model(&pool, &session).await.unwrap(),
            SessionModel {
                model_id: Some("haiku".to_string()),
                reasoning_id: None,
            }
        );
    }

    #[tokio::test]
    async fn session_model_fails_instead_of_reporting_unknown_on_a_database_error() {
        let (pool, session) = pool_with_session().await;
        pool.close().await;
        assert!(session_model(&pool, &session).await.is_err());
    }

    #[test]
    fn cli_launch_value_accepts_model_ids_and_clears_on_empty() {
        assert_eq!(
            cli_launch_value(" claude-opus-5-5 ").unwrap().as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            cli_launch_value("claude-opus-5-5[1m]").unwrap().as_deref(),
            Some("claude-opus-5-5[1m]")
        );
        assert_eq!(cli_launch_value("").unwrap(), None);
        for bad in [
            "opus; rm -rf /",
            "a b",
            "$(id)",
            "--x\nfoo",
            &"x".repeat(129),
        ] {
            assert!(cli_launch_value(bad).is_err(), "{bad}");
        }
    }
}
