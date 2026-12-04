use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use executors::{
    actions::{ExecutorAction, ExecutorActionType},
    executors::BaseCodingAgent,
    profile::{ExecutorConfig, ExecutorProfileId},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{FromRow, SqlitePool, Type};
use thiserror::Error;
use ts_rs::TS;
use uuid::Uuid;

use super::{
    cli_pane_binding::CliPaneBinding,
    coding_agent_turn::CodingAgentTurn,
    execution_process_repo_state::{CreateExecutionProcessRepoState, ExecutionProcessRepoState},
    repo::Repo,
    session::Session,
    workspace::Workspace,
    workspace_repo::WorkspaceRepo,
};

#[derive(Debug, PartialEq, Eq)]
pub enum AntigravityContinuation {
    FirstTurn,
    PendingCliFirstTurn,
    Verified { id: String, model: String },
    Unverified,
}

#[derive(Debug, Error)]
pub enum ExecutionProcessError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("Execution process not found")]
    ExecutionProcessNotFound,
    #[error("Failed to create execution process: {0}")]
    CreateFailed(String),
    #[error("Failed to update execution process: {0}")]
    UpdateFailed(String),
    #[error("Invalid executor action format")]
    InvalidExecutorAction,
    #[error("Validation error: {0}")]
    ValidationError(String),
}

#[derive(Debug, Clone, Type, Serialize, Deserialize, PartialEq, TS)]
#[sqlx(type_name = "execution_process_status", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
#[ts(use_ts_enum)]
pub enum ExecutionProcessStatus {
    Running,
    Completed,
    Failed,
    Killed,
}

#[derive(Debug, Clone, Type, Serialize, Deserialize, PartialEq, TS)]
#[sqlx(type_name = "execution_process_run_reason", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum ExecutionProcessRunReason {
    SetupScript,
    CleanupScript,
    ArchiveScript,
    CodingAgent,
    DevServer,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, TS)]
pub struct ExecutionProcess {
    pub id: Uuid,
    pub session_id: Uuid,
    pub run_reason: ExecutionProcessRunReason,
    #[ts(type = "ExecutorAction")]
    pub executor_action: sqlx::types::Json<ExecutorActionField>,
    pub status: ExecutionProcessStatus,
    pub exit_code: Option<i64>,
    /// dropped: true if this process is excluded from the current
    /// history view (due to restore/trimming). Hidden from logs/timeline;
    /// still listed in the Processes tab.
    pub dropped: bool,
    pub started_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, TS)]
pub struct CreateExecutionProcess {
    pub session_id: Uuid,
    pub executor_action: ExecutorAction,
    pub run_reason: ExecutionProcessRunReason,
}

#[derive(Debug)]
pub struct ExecutionContext {
    pub execution_process: ExecutionProcess,
    pub session: Session,
    pub workspace: Workspace,
    pub repos: Vec<Repo>,
}

/// Summary info about the latest execution process for a workspace
#[derive(Debug, Clone, FromRow)]
pub struct LatestProcessInfo {
    pub workspace_id: Uuid,
    pub execution_process_id: Uuid,
    pub session_id: Uuid,
    pub status: ExecutionProcessStatus,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExecutorActionField {
    ExecutorAction(ExecutorAction),
    Other(Value),
}

#[derive(Debug, Clone)]
pub struct MissingBeforeContext {
    pub id: Uuid,
    pub session_id: Uuid,
    pub workspace_id: Uuid,
    pub repo_id: Uuid,
    pub prev_after_head_commit: Option<String>,
    pub target_branch: String,
    pub repo_path: Option<String>,
}

impl ExecutionProcess {
    /// A typed launch refusal supplies positive evidence that no child started.
    /// Reserve a value outside the native i32 exit-code range. Legacy NULL remains unknown.
    pub const FAILED_BEFORE_LAUNCH: i64 = i32::MIN as i64 - 1;

    pub fn is_active_writer(&self) -> bool {
        self.run_reason == ExecutionProcessRunReason::CodingAgent
            && self.status == ExecutionProcessStatus::Running
    }

    pub fn writer_released_after(&self, after: DateTime<Utc>) -> bool {
        self.run_reason == ExecutionProcessRunReason::CodingAgent
            && self
                .completed_at
                .is_some_and(|completed_at| completed_at >= after)
    }

    /// Find execution process by ID
    pub async fn find_by_id(pool: &SqlitePool, id: Uuid) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                    ep.id as "id!: Uuid",
                    ep.session_id as "session_id!: Uuid",
                    ep.run_reason as "run_reason!: ExecutionProcessRunReason",
                    ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                    ep.status as "status!: ExecutionProcessStatus",
                    ep.exit_code,
                    ep.dropped as "dropped!: bool",
                    ep.started_at as "started_at!: DateTime<Utc>",
                    ep.completed_at as "completed_at?: DateTime<Utc>",
                    ep.created_at as "created_at!: DateTime<Utc>",
                    ep.updated_at as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep WHERE ep.id = ?"#,
            id
        )
        .fetch_optional(pool)
        .await
    }

    /// Context for backfilling before_head_commit for legacy rows
    /// List processes that have after_head_commit set but missing before_head_commit, with join context
    pub async fn list_missing_before_context(
        pool: &SqlitePool,
    ) -> Result<Vec<MissingBeforeContext>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT
                ep.id                         as "id!: Uuid",
                ep.session_id                 as "session_id!: Uuid",
                s.workspace_id                as "workspace_id!: Uuid",
                eprs.repo_id                  as "repo_id!: Uuid",
                eprs.after_head_commit        as after_head_commit,
                prev.after_head_commit        as prev_after_head_commit,
                wr.target_branch              as "target_branch!",
                r.path                        as repo_path
            FROM execution_processes ep
            JOIN sessions s ON s.id = ep.session_id
            JOIN execution_process_repo_states eprs ON eprs.execution_process_id = ep.id
            JOIN repos r ON r.id = eprs.repo_id
            JOIN workspaces w ON w.id = s.workspace_id
            JOIN workspace_repos wr ON wr.workspace_id = w.id AND wr.repo_id = eprs.repo_id
            LEFT JOIN execution_process_repo_states prev
              ON prev.execution_process_id = (
                   SELECT id FROM execution_processes
                     WHERE session_id = ep.session_id
                       AND created_at < ep.created_at
                     ORDER BY created_at DESC
                     LIMIT 1
               )
              AND prev.repo_id = eprs.repo_id
            WHERE eprs.before_head_commit IS NULL
              AND eprs.after_head_commit IS NOT NULL"#
        )
        .fetch_all(pool)
        .await?;

        let result = rows
            .into_iter()
            .map(|r| MissingBeforeContext {
                id: r.id,
                session_id: r.session_id,
                workspace_id: r.workspace_id,
                repo_id: r.repo_id,
                prev_after_head_commit: r.prev_after_head_commit,
                target_branch: r.target_branch,
                repo_path: Some(r.repo_path),
            })
            .collect();
        Ok(result)
    }

    /// Find execution process by rowid
    pub async fn find_by_rowid(pool: &SqlitePool, rowid: i64) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                    ep.id as "id!: Uuid",
                    ep.session_id as "session_id!: Uuid",
                    ep.run_reason as "run_reason!: ExecutionProcessRunReason",
                    ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                    ep.status as "status!: ExecutionProcessStatus",
                    ep.exit_code,
                    ep.dropped as "dropped!: bool",
                    ep.started_at as "started_at!: DateTime<Utc>",
                    ep.completed_at as "completed_at?: DateTime<Utc>",
                    ep.created_at as "created_at!: DateTime<Utc>",
                    ep.updated_at as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep WHERE ep.rowid = ?"#,
            rowid
        )
        .fetch_optional(pool)
        .await
    }

    /// Find all execution processes for a session (optionally include soft-deleted)
    pub async fn find_by_session_id(
        pool: &SqlitePool,
        session_id: Uuid,
        show_soft_deleted: bool,
    ) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                      ep.id              as "id!: Uuid",
                      ep.session_id      as "session_id!: Uuid",
                      ep.run_reason      as "run_reason!: ExecutionProcessRunReason",
                      ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                      ep.status          as "status!: ExecutionProcessStatus",
                      ep.exit_code,
                      ep.dropped as "dropped!: bool",
                      ep.started_at      as "started_at!: DateTime<Utc>",
                      ep.completed_at    as "completed_at?: DateTime<Utc>",
                      ep.created_at      as "created_at!: DateTime<Utc>",
                      ep.updated_at      as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep
               WHERE ep.session_id = ?
                 AND (? OR ep.dropped = FALSE)
               ORDER BY ep.created_at ASC"#,
            session_id,
            show_soft_deleted
        )
        .fetch_all(pool)
        .await
    }

    /// Find running execution processes
    pub async fn find_running(pool: &SqlitePool) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                    ep.id as "id!: Uuid",
                    ep.session_id as "session_id!: Uuid",
                    ep.run_reason as "run_reason!: ExecutionProcessRunReason",
                    ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                    ep.status as "status!: ExecutionProcessStatus",
                    ep.exit_code,
                    ep.dropped as "dropped!: bool",
                    ep.started_at as "started_at!: DateTime<Utc>",
                    ep.completed_at as "completed_at?: DateTime<Utc>",
                    ep.created_at as "created_at!: DateTime<Utc>",
                    ep.updated_at as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep WHERE ep.status = 'running' ORDER BY ep.created_at ASC"#,
        )
        .fetch_all(pool)
        .await
    }

    /// Check if there's a running coding agent process for a session
    pub async fn has_running_coding_agent_for_session(
        pool: &SqlitePool,
        session_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let processes = sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                    ep.id as "id!: Uuid",
                    ep.session_id as "session_id!: Uuid",
                    ep.run_reason as "run_reason!: ExecutionProcessRunReason",
                    ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                    ep.status as "status!: ExecutionProcessStatus",
                    ep.exit_code,
                    ep.dropped as "dropped!: bool",
                    ep.started_at as "started_at!: DateTime<Utc>",
                    ep.completed_at as "completed_at?: DateTime<Utc>",
                    ep.created_at as "created_at!: DateTime<Utc>",
                    ep.updated_at as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep
               WHERE ep.session_id = $1 AND ep.status = 'running'"#,
            session_id
        )
        .fetch_all(pool)
        .await?;
        Ok(processes.iter().any(Self::is_active_writer))
    }

    /// Whether a failed or killed coding-agent writer completed after the
    /// queued row's last user-authorized update.
    pub async fn has_abnormal_coding_agent_completion_after(
        pool: &SqlitePool,
        session_id: Uuid,
        after: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        Ok(Self::find_by_session_id(pool, session_id, true)
            .await?
            .iter()
            .any(|process| {
                process.writer_released_after(after)
                    && matches!(
                        process.status,
                        ExecutionProcessStatus::Failed | ExecutionProcessStatus::Killed
                    )
            }))
    }

    /// Check if there are running processes (excluding dev servers) for a workspace (across all sessions)
    pub async fn has_running_non_dev_server_processes_for_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let count: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) as "count!: i64"
               FROM execution_processes ep
               JOIN sessions s ON ep.session_id = s.id
               WHERE s.workspace_id = $1
                 AND ep.status = 'running'
                 AND ep.run_reason != 'devserver'"#,
            workspace_id
        )
        .fetch_one(pool)
        .await?;
        Ok(count > 0)
    }

    /// Find running dev servers for a specific workspace (across all sessions)
    pub async fn find_running_dev_servers_by_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"
        SELECT
            ep.id as "id!: Uuid",
            ep.session_id as "session_id!: Uuid",
            ep.run_reason as "run_reason!: ExecutionProcessRunReason",
            ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
            ep.status as "status!: ExecutionProcessStatus",
            ep.exit_code,
            ep.dropped as "dropped!: bool",
            ep.started_at as "started_at!: DateTime<Utc>",
            ep.completed_at as "completed_at?: DateTime<Utc>",
            ep.created_at as "created_at!: DateTime<Utc>",
            ep.updated_at as "updated_at!: DateTime<Utc>"
        FROM execution_processes ep
        JOIN sessions s ON ep.session_id = s.id
        WHERE s.workspace_id = ?
          AND ep.status = 'running'
          AND ep.run_reason = 'devserver'
        ORDER BY ep.created_at DESC
        "#,
            workspace_id
        )
        .fetch_all(pool)
        .await
    }

    /// Find latest execution process by session and run reason
    /// Find latest execution process by workspace and run reason (across all sessions)
    pub async fn find_latest_by_workspace_and_run_reason(
        pool: &SqlitePool,
        workspace_id: Uuid,
        run_reason: &ExecutionProcessRunReason,
    ) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                    ep.id as "id!: Uuid",
                    ep.session_id as "session_id!: Uuid",
                    ep.run_reason as "run_reason!: ExecutionProcessRunReason",
                    ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                    ep.status as "status!: ExecutionProcessStatus",
                    ep.exit_code,
                    ep.dropped as "dropped!: bool",
                    ep.started_at as "started_at!: DateTime<Utc>",
                    ep.completed_at as "completed_at?: DateTime<Utc>",
                    ep.created_at as "created_at!: DateTime<Utc>",
                    ep.updated_at as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep
               JOIN sessions s ON ep.session_id = s.id
               WHERE s.workspace_id = ? AND ep.run_reason = ? AND ep.dropped = FALSE
               ORDER BY ep.created_at DESC LIMIT 1"#,
            workspace_id,
            run_reason
        )
        .fetch_optional(pool)
        .await
    }

    /// Create a new execution process
    ///
    /// Note: We intentionally avoid using a transaction here. SQLite update
    /// hooks fire during transactions (before commit), and the hook spawns an
    /// async task that queries `find_by_rowid` on a different connection.
    /// If we used a transaction, that query would not see the uncommitted row,
    /// causing the WebSocket event to be lost.
    pub async fn create(
        pool: &SqlitePool,
        data: &CreateExecutionProcess,
        process_id: Uuid,
        repo_states: &[CreateExecutionProcessRepoState],
    ) -> Result<Self, sqlx::Error> {
        let now = Utc::now();
        let executor_action_json = sqlx::types::Json(&data.executor_action);

        sqlx::query!(
            r#"INSERT INTO execution_processes (
                    id, session_id, run_reason, executor_action,
                    status, exit_code, started_at, completed_at, created_at, updated_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            process_id,
            data.session_id,
            data.run_reason,
            executor_action_json,
            ExecutionProcessStatus::Running,
            None::<i64>,
            now,
            None::<DateTime<Utc>>,
            now,
            now
        )
        .execute(pool)
        .await?;

        ExecutionProcessRepoState::create_many(pool, process_id, repo_states).await?;

        Self::find_by_id(pool, process_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    pub async fn was_stopped(pool: &SqlitePool, id: Uuid) -> bool {
        if let Ok(exp_process) = Self::find_by_id(pool, id).await
            && exp_process.is_some_and(|ep| {
                ep.status == ExecutionProcessStatus::Killed
                    || ep.status == ExecutionProcessStatus::Completed
            })
        {
            return true;
        }
        false
    }

    /// Update execution process status and completion info
    pub async fn update_completion(
        pool: &SqlitePool,
        id: Uuid,
        status: ExecutionProcessStatus,
        exit_code: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        let completed_at = if matches!(status, ExecutionProcessStatus::Running) {
            None
        } else {
            Some(Utc::now())
        };

        sqlx::query!(
            r#"UPDATE execution_processes
               SET status = $1, exit_code = $2, completed_at = $3
               WHERE id = $4"#,
            status,
            exit_code,
            completed_at,
            id
        )
        .execute(pool)
        .await?;

        Ok(())
    }

    pub fn executor_action(&self) -> Result<&ExecutorAction, anyhow::Error> {
        match &self.executor_action.0 {
            ExecutorActionField::ExecutorAction(action) => Ok(action),
            ExecutorActionField::Other(_) => Err(anyhow::anyhow!(
                "Executor action is not a valid ExecutorAction JSON object"
            )),
        }
    }

    /// Soft-drop processes at and after the specified boundary (inclusive)
    pub async fn drop_at_and_after(
        pool: &SqlitePool,
        session_id: Uuid,
        boundary_process_id: Uuid,
    ) -> Result<i64, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE execution_processes
               SET dropped = TRUE
             WHERE session_id = $1
               AND created_at >= (SELECT created_at FROM execution_processes WHERE id = $2)
               AND dropped = FALSE"#,
            session_id,
            boundary_process_id
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() as i64)
    }

    /// Find the previous process's after_head_commit before the given boundary process
    /// for a specific repository
    pub async fn find_prev_after_head_commit(
        pool: &SqlitePool,
        session_id: Uuid,
        boundary_process_id: Uuid,
        repo_id: Uuid,
    ) -> Result<Option<String>, sqlx::Error> {
        let result = sqlx::query_scalar!(
            r#"SELECT eprs.after_head_commit
               FROM execution_process_repo_states eprs
               JOIN execution_processes ep ON ep.id = eprs.execution_process_id
              WHERE ep.session_id = $1
                AND eprs.repo_id = $2
                AND ep.created_at < (SELECT created_at FROM execution_processes WHERE id = $3)
              ORDER BY ep.created_at DESC
              LIMIT 1"#,
            session_id,
            repo_id,
            boundary_process_id
        )
        .fetch_optional(pool)
        .await?;
        Ok(result.flatten())
    }

    /// Get both the parent Workspace and Session for this execution process
    pub async fn parent_workspace_and_session(
        &self,
        pool: &SqlitePool,
    ) -> Result<Option<(Workspace, Session)>, sqlx::Error> {
        let session = match Session::find_by_id(pool, self.session_id).await? {
            Some(s) => s,
            None => return Ok(None),
        };
        let workspace = match Workspace::find_by_id(pool, session.workspace_id).await? {
            Some(w) => w,
            None => return Ok(None),
        };
        Ok(Some((workspace, session)))
    }

    /// Load execution context with related session, workspace, task, project, and repos
    pub async fn load_context(
        pool: &SqlitePool,
        exec_id: Uuid,
    ) -> Result<ExecutionContext, sqlx::Error> {
        let execution_process = Self::find_by_id(pool, exec_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;

        let session = Session::find_by_id(pool, execution_process.session_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;

        let workspace = Workspace::find_by_id(pool, session.workspace_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;

        let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id).await?;

        Ok(ExecutionContext {
            execution_process,
            session,
            workspace,
            repos,
        })
    }

    async fn latest_coding_agent_for_session(
        pool: &SqlitePool,
        session_id: Uuid,
    ) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                    ep.id as "id!: Uuid",
                    ep.session_id as "session_id!: Uuid",
                    ep.run_reason as "run_reason!: ExecutionProcessRunReason",
                    ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                    ep.status as "status!: ExecutionProcessStatus",
                    ep.exit_code,
                    ep.dropped as "dropped!: bool",
                    ep.started_at as "started_at!: DateTime<Utc>",
                    ep.completed_at as "completed_at?: DateTime<Utc>",
                    ep.created_at as "created_at!: DateTime<Utc>",
                    ep.updated_at as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep
               WHERE ep.session_id = ? AND ep.run_reason = ? AND ep.dropped = FALSE
               ORDER BY ep.created_at DESC LIMIT 1"#,
            session_id,
            ExecutionProcessRunReason::CodingAgent
        )
        .fetch_optional(pool)
        .await
    }

    /// An interactive pane can change its conversation and model without a receipt.
    pub async fn antigravity_continuation(
        pool: &SqlitePool,
        session_id: Uuid,
    ) -> Result<AntigravityContinuation, sqlx::Error> {
        if CliPaneBinding::has_launch_history(pool, session_id).await? {
            return Ok(AntigravityContinuation::Unverified);
        }
        let process_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM execution_processes WHERE session_id = ? AND run_reason = 'codingagent' \
             AND (exit_code IS NOT ? OR status NOT IN ('failed', 'killed') OR dropped) ORDER BY created_at DESC, rowid DESC LIMIT 1",
        ).bind(session_id).bind(Self::FAILED_BEFORE_LAUNCH).fetch_optional(pool).await?;
        let Some(process_id) = process_id else {
            return Ok(
                if Session::peek_pending_cli_prompt(pool, session_id)
                    .await?
                    .is_some()
                {
                    AntigravityContinuation::PendingCliFirstTurn
                } else {
                    AntigravityContinuation::FirstTurn
                },
            );
        };
        let process = Self::find_by_id(pool, process_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;
        if process.dropped {
            return Ok(AntigravityContinuation::Unverified);
        }
        let (config, expected_id) = match process.executor_action().ok().map(ExecutorAction::typ) {
            Some(ExecutorActionType::CodingAgentInitialRequest(request)) => {
                (&request.executor_config, None)
            }
            Some(ExecutorActionType::CodingAgentFollowUpRequest(request)) => {
                let Ok(expected) = Uuid::parse_str(&request.session_id) else {
                    return Ok(AntigravityContinuation::Unverified);
                };
                (&request.executor_config, Some(expected))
            }
            _ => return Ok(AntigravityContinuation::Unverified),
        };
        let turn = CodingAgentTurn::find_by_execution_process_id(pool, process.id).await?;
        let id = turn.and_then(|turn| Uuid::parse_str(turn.agent_session_id.as_deref()?).ok());
        match (id, config.model_id.as_deref()) {
            (Some(id), Some(model))
                if config.executor == BaseCodingAgent::Antigravity
                    && expected_id.is_none_or(|expected| expected == id)
                    && !model.trim().is_empty() =>
            {
                Ok(AntigravityContinuation::Verified {
                    id: id.to_string(),
                    model: model.to_owned(),
                })
            }
            _ => Ok(AntigravityContinuation::Unverified),
        }
    }

    /// Fetch the latest CodingAgent executor configuration for a session.
    /// Returns None if no CodingAgent execution process exists for this session.
    pub async fn latest_executor_config_for_session(
        pool: &SqlitePool,
        session_id: Uuid,
    ) -> Result<Option<ExecutorConfig>, ExecutionProcessError> {
        let Some(latest_execution_process) =
            Self::latest_coding_agent_for_session(pool, session_id).await?
        else {
            return Ok(None);
        };

        let action = latest_execution_process
            .executor_action()
            .map_err(|e| ExecutionProcessError::ValidationError(e.to_string()))?;

        match &action.typ {
            ExecutorActionType::CodingAgentInitialRequest(request) => {
                Ok(Some(request.executor_config.clone()))
            }
            ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                Ok(Some(request.executor_config.clone()))
            }
            ExecutorActionType::ReviewRequest(request) => Ok(Some(request.executor_config.clone())),
            _ => Err(ExecutionProcessError::ValidationError(
                "Couldn't find executor configuration from coding-agent action".to_string(),
            )),
        }
    }

    /// Fetch the latest CodingAgent executor profile for a session.
    /// Returns None if no CodingAgent execution process exists for this session.
    pub async fn latest_executor_profile_for_session(
        pool: &SqlitePool,
        session_id: Uuid,
    ) -> Result<Option<ExecutorProfileId>, ExecutionProcessError> {
        Ok(Self::latest_executor_config_for_session(pool, session_id)
            .await?
            .map(|config| config.profile_id()))
    }

    /// Fetch latest execution process info for all workspaces with the given archived status.
    /// Returns a map of workspace_id -> LatestProcessInfo for the most recent
    /// non-dropped execution process (excluding dev servers).
    pub async fn find_latest_for_workspaces(
        pool: &SqlitePool,
        archived: bool,
    ) -> Result<HashMap<Uuid, LatestProcessInfo>, sqlx::Error> {
        let rows: Vec<LatestProcessInfo> = sqlx::query_as!(
            LatestProcessInfo,
            r#"
            SELECT
                workspace_id as "workspace_id!: Uuid",
                execution_process_id as "execution_process_id!: Uuid",
                session_id as "session_id!: Uuid",
                status as "status!: ExecutionProcessStatus",
                completed_at as "completed_at?: DateTime<Utc>"
            FROM (
                SELECT
                    s.workspace_id,
                    ep.id as execution_process_id,
                    ep.session_id,
                    ep.status,
                    ep.completed_at,
                    ROW_NUMBER() OVER (
                        PARTITION BY s.workspace_id
                        ORDER BY ep.created_at DESC
                    ) as rn
                FROM execution_processes ep
                JOIN sessions s ON ep.session_id = s.id
                JOIN workspaces w ON s.workspace_id = w.id
                WHERE w.archived = $1
                  AND ep.run_reason IN ('codingagent', 'setupscript', 'cleanupscript')
                  AND ep.dropped = FALSE
            )
            WHERE rn = 1
            "#,
            archived
        )
        .fetch_all(pool)
        .await?;

        let result = rows
            .into_iter()
            .map(|info| (info.workspace_id, info))
            .collect();

        Ok(result)
    }

    /// Find all workspaces with running dev servers, filtered by archived status.
    /// Returns a set of workspace IDs that have at least one running dev server.
    pub async fn find_workspaces_with_running_dev_servers(
        pool: &SqlitePool,
        archived: bool,
    ) -> Result<HashSet<Uuid>, sqlx::Error> {
        let rows: Vec<Uuid> = sqlx::query_scalar!(
            r#"
            SELECT DISTINCT s.workspace_id as "workspace_id!: Uuid"
            FROM execution_processes ep
            JOIN sessions s ON ep.session_id = s.id
            JOIN workspaces w ON s.workspace_id = w.id
            WHERE w.archived = $1
              AND ep.status = 'running'
              AND ep.run_reason = 'devserver'
            "#,
            archived
        )
        .fetch_all(pool)
        .await?;

        Ok(rows.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use executors::{
        actions::{ExecutorAction, ExecutorActionType, review::ReviewRequest},
        executors::BaseCodingAgent,
        profile::ExecutorConfig,
    };
    use sqlx::sqlite::SqlitePoolOptions;

    use super::*;
    use crate::models::{
        session::{CreateSession, Session},
        workspace::{CreateWorkspace, Workspace},
    };

    #[tokio::test]
    async fn antigravity_continuation_requires_the_managed_turn_and_model() {
        use executors::actions::{
            coding_agent_follow_up::CodingAgentFollowUpRequest,
            coding_agent_initial::CodingAgentInitialRequest,
        };

        use crate::models::{
            cli_pane_binding::CliPaneBoundVia, coding_agent_turn::CreateCodingAgentTurn,
        };

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::run_migrations_for_tests(&pool).await.unwrap();
        let workspace_id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "main".into(),
                name: None,
            },
            workspace_id,
        )
        .await
        .unwrap();
        let session_id = Uuid::new_v4();
        let agent = BaseCodingAgent::Antigravity;
        Session::create(
            &pool,
            &CreateSession {
                executor: Some(agent.to_string()),
                name: None,
            },
            session_id,
            workspace_id,
        )
        .await
        .unwrap();
        let state = || ExecutionProcess::antigravity_continuation(&pool, session_id);
        assert_eq!(state().await.unwrap(), AntigravityContinuation::FirstTurn);
        Session::set_pending_cli_prompt(&pool, session_id, "first")
            .await
            .unwrap();
        assert_eq!(
            state().await.unwrap(),
            AntigravityContinuation::PendingCliFirstTurn
        );
        Session::clear_pending_cli_prompt(&pool, session_id, "first")
            .await
            .unwrap();

        let process_id = Uuid::new_v4();
        let mut config = ExecutorConfig::new(agent);
        config.model_id = Some("fixture-model".into());
        ExecutionProcess::create(
            &pool,
            &CreateExecutionProcess {
                session_id,
                executor_action: ExecutorAction::new(
                    ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                        executor_config: config,
                        prompt: "first".into(),
                        working_dir: None,
                    }),
                    None,
                ),
                run_reason: ExecutionProcessRunReason::CodingAgent,
            },
            process_id,
            &[],
        )
        .await
        .unwrap();
        CodingAgentTurn::create(
            &pool,
            &CreateCodingAgentTurn {
                execution_process_id: process_id,
                prompt: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        assert_eq!(state().await.unwrap(), AntigravityContinuation::Unverified);
        let id = Uuid::new_v4().to_string();
        CodingAgentTurn::update_agent_session_id(&pool, process_id, &id)
            .await
            .unwrap();
        Session::set_cli_model_effort(&pool, session_id, Some("different-model"), None)
            .await
            .unwrap();
        assert_eq!(
            state().await.unwrap(),
            AntigravityContinuation::Verified {
                id: id.clone(),
                model: "fixture-model".into()
            }
        );

        let mut config = ExecutorConfig::new(agent);
        config.model_id = Some("fixture-model".into());
        let followup_id = Uuid::new_v4();
        ExecutionProcess::create(
            &pool,
            &CreateExecutionProcess {
                session_id,
                executor_action: ExecutorAction::new(
                    ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
                        executor_config: config,
                        prompt: "follow up".into(),
                        session_id: id.clone(),
                        reset_to_message_id: None,
                        working_dir: None,
                    }),
                    None,
                ),
                run_reason: ExecutionProcessRunReason::CodingAgent,
            },
            followup_id,
            &[],
        )
        .await
        .unwrap();
        CodingAgentTurn::create(
            &pool,
            &CreateCodingAgentTurn {
                execution_process_id: followup_id,
                prompt: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        ExecutionProcess::update_completion(
            &pool,
            followup_id,
            ExecutionProcessStatus::Failed,
            Some(ExecutionProcess::FAILED_BEFORE_LAUNCH),
        )
        .await
        .unwrap();
        let verified = AntigravityContinuation::Verified {
            id: id.clone(),
            model: "fixture-model".into(),
        };
        assert_eq!(state().await.unwrap(), verified);
        ExecutionProcess::update_completion(
            &pool,
            followup_id,
            ExecutionProcessStatus::Killed,
            Some(ExecutionProcess::FAILED_BEFORE_LAUNCH),
        )
        .await
        .unwrap();
        assert_eq!(state().await.unwrap(), verified);
        ExecutionProcess::update_completion(
            &pool,
            followup_id,
            ExecutionProcessStatus::Killed,
            None,
        )
        .await
        .unwrap();
        assert_eq!(state().await.unwrap(), AntigravityContinuation::Unverified);
        CodingAgentTurn::update_agent_session_id(&pool, followup_id, &Uuid::new_v4().to_string())
            .await
            .unwrap();
        assert_eq!(state().await.unwrap(), AntigravityContinuation::Unverified);
        CodingAgentTurn::update_agent_session_id(&pool, followup_id, &id)
            .await
            .unwrap();
        assert_eq!(state().await.unwrap(), verified);

        let binding = CliPaneBinding::record_launch(
            &pool,
            workspace_id,
            session_id,
            Some(&id),
            CliPaneBoundVia::CliResume,
        )
        .await
        .unwrap();
        CliPaneBinding::release(&pool, binding.id).await.unwrap();
        assert_eq!(state().await.unwrap(), AntigravityContinuation::Unverified);
    }

    #[tokio::test]
    async fn latest_executor_config_includes_review_only_sessions() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::run_migrations_for_tests(&pool).await.unwrap();
        let workspace_id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "main".to_string(),
                name: Some("review config fixture".to_string()),
            },
            workspace_id,
        )
        .await
        .unwrap();
        let session_id = Uuid::new_v4();
        Session::create(
            &pool,
            &CreateSession {
                executor: Some(BaseCodingAgent::ClaudeCode.to_string()),
                name: None,
            },
            session_id,
            workspace_id,
        )
        .await
        .unwrap();
        let mut expected = ExecutorConfig::new(BaseCodingAgent::Codex);
        expected.model_id = Some("review-model".to_string());
        ExecutionProcess::create(
            &pool,
            &CreateExecutionProcess {
                session_id,
                executor_action: ExecutorAction::new(
                    ExecutorActionType::ReviewRequest(ReviewRequest {
                        executor_config: expected.clone(),
                        context: None,
                        prompt: "review".to_string(),
                        session_id: None,
                        working_dir: None,
                    }),
                    None,
                ),
                run_reason: ExecutionProcessRunReason::CodingAgent,
            },
            Uuid::new_v4(),
            &[],
        )
        .await
        .unwrap();

        assert_eq!(
            ExecutionProcess::latest_executor_config_for_session(&pool, session_id)
                .await
                .unwrap(),
            Some(expected)
        );
    }

    /// Rows written by a release that shipped other agents (here Gemini) must
    /// still load. The action is kept verbatim so it renders as history.
    #[tokio::test]
    async fn rows_naming_a_removed_agent_still_load() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::run_migrations_for_tests(&pool).await.unwrap();
        let workspace_id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "main".to_string(),
                name: Some("legacy agent fixture".to_string()),
            },
            workspace_id,
        )
        .await
        .unwrap();
        let session_id = Uuid::new_v4();
        Session::create(
            &pool,
            &CreateSession {
                executor: Some("GEMINI".to_string()),
                name: None,
            },
            session_id,
            workspace_id,
        )
        .await
        .unwrap();
        let process_id = Uuid::new_v4();
        ExecutionProcess::create(
            &pool,
            &CreateExecutionProcess {
                session_id,
                executor_action: ExecutorAction::new(
                    ExecutorActionType::ReviewRequest(ReviewRequest {
                        executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
                        context: None,
                        prompt: "review".to_string(),
                        session_id: None,
                        working_dir: None,
                    }),
                    None,
                ),
                run_reason: ExecutionProcessRunReason::CodingAgent,
            },
            process_id,
            &[],
        )
        .await
        .unwrap();
        let legacy_action = serde_json::json!({
            "typ": {
                "type": "ReviewRequest",
                "executor_config": { "executor": "GEMINI", "variant": "FLASH" },
                "context": null,
                "prompt": "review",
            },
            "next_action": null,
        });
        sqlx::query("UPDATE execution_processes SET executor_action = ? WHERE id = ?")
            .bind(legacy_action.to_string())
            .bind(process_id)
            .execute(&pool)
            .await
            .unwrap();

        let sessions = Session::find_by_workspace_id(&pool, workspace_id)
            .await
            .unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].executor.as_deref(), Some("GEMINI"));

        let processes = ExecutionProcess::find_by_session_id(&pool, session_id, true)
            .await
            .unwrap();
        assert_eq!(processes.len(), 1);
        assert!(matches!(
            processes[0].executor_action.0,
            ExecutorActionField::Other(_)
        ));
        assert_eq!(
            serde_json::to_value(&processes[0].executor_action).unwrap(),
            legacy_action
        );

        // A follow-up cannot run a removed agent; it is refused, not a panic.
        assert!(
            ExecutionProcess::latest_executor_config_for_session(&pool, session_id)
                .await
                .is_err()
        );
    }
}
