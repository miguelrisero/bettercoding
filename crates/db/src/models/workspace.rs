use chrono::{DateTime, Utc};
use executors::actions::{ExecutorAction, ExecutorActionType};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};
use thiserror::Error;
use ts_rs::TS;
use uuid::Uuid;

/// Maximum length for auto-generated workspace names (derived from first user prompt)
const WORKSPACE_NAME_MAX_LEN: usize = 60;

use super::{
    execution_process::ExecutorActionField,
    loop_automation::retry_gate,
    session::Session,
    workspace_repo::{RepoWithTargetBranch, WorkspaceRepo},
};

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("Workspace not found")]
    WorkspaceNotFound,
    #[error("Validation error: {0}")]
    ValidationError(String),
    #[error("Branch not found: {0}")]
    BranchNotFound(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct ContainerInfo {
    pub workspace_id: Uuid,
}

#[derive(Debug)]
struct WorkspaceContainerRefRow {
    id: Uuid,
    container_ref: String,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, TS)]
pub struct Workspace {
    pub id: Uuid,
    pub task_id: Option<Uuid>,
    pub container_ref: Option<String>,
    pub branch: String,
    pub setup_completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived: bool,
    pub archived_at: Option<DateTime<Utc>>,
    pub pinned: bool,
    pub name: Option<String>,
    pub worktree_deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct WorkspaceWithStatus {
    #[serde(flatten)]
    #[ts(flatten)]
    pub workspace: Workspace,
    /// Anything is actively running here: an executor process OR the
    /// CLI-mode tmux claude. Drives the sidebar "Running" bucket.
    pub is_running: bool,
    /// An executor process (setup/cleanup/coding agent) is running. The CLI
    /// pane uses this to hold off attaching while the chat agent owns the
    /// conversation (resuming a session mid-write would fork it).
    #[serde(default)]
    pub is_executor_running: bool,
    /// Specifically a CODING AGENT process is running (vs. setup/cleanup
    /// scripts). Lets the CLI gate phrase itself correctly: "claude is
    /// working in chat" vs "preparing the workspace".
    #[serde(default)]
    pub is_coding_agent_running: bool,
    pub is_errored: bool,
}

impl std::ops::Deref for WorkspaceWithStatus {
    type Target = Workspace;
    fn deref(&self) -> &Self::Target {
        &self.workspace
    }
}

#[derive(Debug, Deserialize, TS)]
pub struct CreateFollowUpAttempt {
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceContext {
    pub workspace: Workspace,
    pub workspace_repos: Vec<RepoWithTargetBranch>,
    pub orchestrator_session_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, TS)]
pub struct CreateWorkspace {
    pub branch: String,
    pub name: Option<String>,
}

impl Workspace {
    /// Fetch all workspaces. Newest first.
    pub async fn fetch_all(pool: &SqlitePool) -> Result<Vec<Self>, WorkspaceError> {
        let workspaces = sqlx::query_as!(
            Workspace,
            r#"SELECT id AS "id!: Uuid",
                          task_id AS "task_id: Uuid",
                          container_ref,
                          branch,
                          setup_completed_at AS "setup_completed_at: DateTime<Utc>",
                          created_at AS "created_at!: DateTime<Utc>",
                          updated_at AS "updated_at!: DateTime<Utc>",
                          archived AS "archived!: bool",
                          archived_at AS "archived_at: DateTime<Utc>",
                          pinned AS "pinned!: bool",
                          name,
                          worktree_deleted AS "worktree_deleted!: bool"
                   FROM workspaces
                   ORDER BY created_at DESC"#
        )
        .fetch_all(pool)
        .await
        .map_err(WorkspaceError::Database)?;

        Ok(workspaces)
    }

    /// Load full workspace context by workspace ID.
    pub async fn load_context(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<WorkspaceContext, WorkspaceError> {
        let workspace = Workspace::find_by_id(pool, workspace_id)
            .await?
            .ok_or(WorkspaceError::WorkspaceNotFound)?;

        let workspace_repos =
            WorkspaceRepo::find_repos_with_target_branch_for_workspace(pool, workspace_id).await?;
        let orchestrator_session_id = Session::find_first_by_workspace_id(pool, workspace_id)
            .await?
            .map(|session| session.id);

        Ok(WorkspaceContext {
            workspace,
            workspace_repos,
            orchestrator_session_id,
        })
    }

    /// Update container reference
    pub async fn update_container_ref(
        pool: &SqlitePool,
        workspace_id: Uuid,
        container_ref: &str,
    ) -> Result<(), sqlx::Error> {
        let now = Utc::now();
        sqlx::query!(
            "UPDATE workspaces SET container_ref = $1, updated_at = $2 WHERE id = $3",
            container_ref,
            now,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn mark_worktree_deleted(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE workspaces SET worktree_deleted = TRUE, updated_at = datetime('now') WHERE id = ?",
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn clear_worktree_deleted(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE workspaces SET worktree_deleted = FALSE, updated_at = datetime('now') WHERE id = ?",
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Update the workspace's updated_at timestamp to prevent cleanup.
    /// Call this when the workspace is accessed (e.g., opened in editor).
    pub async fn touch(pool: &SqlitePool, workspace_id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE workspaces SET updated_at = datetime('now', 'subsec') WHERE id = ?",
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn find_by_id(pool: &SqlitePool, id: Uuid) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            Workspace,
            r#"SELECT  id                AS "id!: Uuid",
                       task_id           AS "task_id: Uuid",
                       container_ref,
                       branch,
                       setup_completed_at AS "setup_completed_at: DateTime<Utc>",
                       created_at        AS "created_at!: DateTime<Utc>",
                       updated_at        AS "updated_at!: DateTime<Utc>",
                       archived          AS "archived!: bool",
                       archived_at       AS "archived_at: DateTime<Utc>",
                       pinned            AS "pinned!: bool",
                       name,
                       worktree_deleted  AS "worktree_deleted!: bool"
               FROM    workspaces
               WHERE   id = $1"#,
            id
        )
        .fetch_optional(pool)
        .await
    }

    pub async fn find_by_rowid(pool: &SqlitePool, rowid: i64) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            Workspace,
            r#"SELECT  id                AS "id!: Uuid",
                       task_id           AS "task_id: Uuid",
                       container_ref,
                       branch,
                       setup_completed_at AS "setup_completed_at: DateTime<Utc>",
                       created_at        AS "created_at!: DateTime<Utc>",
                       updated_at        AS "updated_at!: DateTime<Utc>",
                       archived          AS "archived!: bool",
                       archived_at       AS "archived_at: DateTime<Utc>",
                       pinned            AS "pinned!: bool",
                       name,
                       worktree_deleted  AS "worktree_deleted!: bool"
               FROM    workspaces
               WHERE   rowid = $1"#,
            rowid
        )
        .fetch_optional(pool)
        .await
    }

    pub async fn container_ref_exists(
        pool: &SqlitePool,
        container_ref: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"SELECT EXISTS(SELECT 1 FROM workspaces WHERE container_ref = ?) as "exists!: bool""#,
            container_ref
        )
        .fetch_one(pool)
        .await?;

        Ok(result.exists)
    }

    /// Find unpinned workspaces with an existing worktree and no running executions.
    /// Expiration requires 1 hour of inactivity when archived, or 72 hours otherwise.
    /// Freshness includes workspace updates, completed executions, CLI activity
    /// transitions, and CLI hook reports. All timestamps are normalized to UTC.
    ///
    /// SQLite's scalar `max()` returns NULL if any argument is NULL, so missing
    /// execution and CLI timestamps fall back to the workspace's update time.
    pub async fn find_expired_for_cleanup(
        pool: &SqlitePool,
    ) -> Result<Vec<Workspace>, sqlx::Error> {
        sqlx::query_as!(
            Workspace,
            r#"
            WITH cleanup_candidates AS (
                SELECT w.*,
                    MAX(
                        max(
                            datetime(w.updated_at),
                            datetime(COALESCE(ep.completed_at, w.updated_at)),
                            datetime(COALESCE(ca.hook_at, w.updated_at)),
                            datetime(COALESCE(ca.updated_at, w.updated_at))
                        )
                    ) AS last_activity
                FROM workspaces w
                LEFT JOIN sessions s ON w.id = s.workspace_id
                LEFT JOIN execution_processes ep ON s.id = ep.session_id AND ep.completed_at IS NOT NULL
                LEFT JOIN workspace_cli_activity ca ON w.id = ca.workspace_id
                WHERE w.container_ref IS NOT NULL
                    AND w.worktree_deleted = FALSE
                    AND w.pinned = FALSE
                    AND w.id NOT IN (
                        SELECT DISTINCT s2.workspace_id
                        FROM sessions s2
                        JOIN execution_processes ep2 ON s2.id = ep2.session_id
                        WHERE ep2.completed_at IS NULL
                    )
                GROUP BY w.id, w.container_ref, w.updated_at
            )
            SELECT
                w.id as "id!: Uuid",
                w.task_id as "task_id: Uuid",
                w.container_ref,
                w.branch as "branch!",
                w.setup_completed_at as "setup_completed_at: DateTime<Utc>",
                w.created_at as "created_at!: DateTime<Utc>",
                w.updated_at as "updated_at!: DateTime<Utc>",
                w.archived as "archived!: bool",
                w.archived_at as "archived_at: DateTime<Utc>",
                w.pinned as "pinned!: bool",
                w.name,
                w.worktree_deleted as "worktree_deleted!: bool"
            FROM cleanup_candidates w
            WHERE datetime('now',
                CASE
                    WHEN w.archived = 1
                    THEN '-1 hours'
                    ELSE '-72 hours'
                END
            ) > datetime(w.last_activity)
            ORDER BY w.last_activity ASC
            "#
        )
        .fetch_all(pool)
        .await
    }

    pub async fn create(
        pool: &SqlitePool,
        data: &CreateWorkspace,
        id: Uuid,
    ) -> Result<Self, WorkspaceError> {
        Ok(sqlx::query_as!(
            Workspace,
            r#"INSERT INTO workspaces (id, task_id, container_ref, branch, setup_completed_at, name)
               VALUES ($1, $2, $3, $4, $5, $6)
               RETURNING id as "id!: Uuid", task_id as "task_id: Uuid", container_ref, branch, setup_completed_at as "setup_completed_at: DateTime<Utc>", created_at as "created_at!: DateTime<Utc>", updated_at as "updated_at!: DateTime<Utc>", archived as "archived!: bool", archived_at as "archived_at: DateTime<Utc>", pinned as "pinned!: bool", name, worktree_deleted as "worktree_deleted!: bool""#,
            id,
            Option::<Uuid>::None,
            Option::<String>::None,
            data.branch,
            Option::<DateTime<Utc>>::None,
            data.name
        )
        .fetch_one(pool)
        .await?)
    }

    pub async fn update_branch_name(
        pool: &SqlitePool,
        workspace_id: Uuid,
        new_branch_name: &str,
    ) -> Result<(), WorkspaceError> {
        sqlx::query!(
            "UPDATE workspaces SET branch = $1, updated_at = datetime('now') WHERE id = $2",
            new_branch_name,
            workspace_id,
        )
        .execute(pool)
        .await?;

        Ok(())
    }

    /// Compare-and-set rename: only updates `branch` if it still equals
    /// `expected_old`. Returns `true` if a row was updated (the branch was
    /// unchanged since the caller read it), `false` if it changed concurrently.
    /// Lets the async generated-branch rename avoid clobbering a manual rename
    /// that landed in the meantime.
    pub async fn update_branch_name_if_unchanged(
        pool: &SqlitePool,
        workspace_id: Uuid,
        new_branch_name: &str,
        expected_old: &str,
    ) -> Result<bool, WorkspaceError> {
        let result = sqlx::query!(
            "UPDATE workspaces SET branch = $1, updated_at = datetime('now') WHERE id = $2 AND branch = $3",
            new_branch_name,
            workspace_id,
            expected_old,
        )
        .execute(pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// Compare-and-set name update: only sets `name` if it still equals
    /// `expected_old` (NULL-safe via SQLite `IS`). Returns `true` if a row was
    /// updated (the name was unchanged since the caller snapshotted it), `false`
    /// if it changed concurrently. Lets the async generated-title write avoid
    /// clobbering a manual rename (or an MCP-provided name) that landed in the
    /// meantime. `expected_old` must be the pre-spawn workspace-row snapshot
    /// name, NOT a value re-derived from the prompt (they can differ).
    pub async fn update_name_if_unchanged(
        pool: &SqlitePool,
        workspace_id: Uuid,
        new_name: &str,
        expected_old: Option<&str>,
    ) -> Result<bool, WorkspaceError> {
        let result = sqlx::query!(
            "UPDATE workspaces SET name = $1, updated_at = datetime('now', 'subsec') WHERE id = $2 AND name IS $3",
            new_name,
            workspace_id,
            expected_old,
        )
        .execute(pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// Find workspace by path using container-ref path containment.
    /// Used by clients that may open a repo subfolder rather than the workspace root.
    ///
    /// `Ok(None)` means no workspace contains the path. Callers ask this about
    /// arbitrary directories — an editor or MCP client probing its working
    /// directory — so "not a workspace" is an ordinary answer, not a failure,
    /// and must stay distinguishable from a database error. Reporting the miss
    /// as `sqlx::Error::RowNotFound` previously made every such probe a 500.
    pub async fn resolve_container_ref_by_prefix(
        pool: &SqlitePool,
        path: &str,
    ) -> Result<Option<ContainerInfo>, sqlx::Error> {
        let workspaces = sqlx::query_as!(
            WorkspaceContainerRefRow,
            r#"SELECT id as "id!: Uuid",
                      container_ref as "container_ref!"
               FROM workspaces
               WHERE container_ref IS NOT NULL"#,
        )
        .fetch_all(pool)
        .await?;

        Ok(Self::best_matching_container_ref(
            path,
            workspaces
                .iter()
                .map(|ws| (ws.id, ws.container_ref.as_str())),
        )
        .map(|workspace_id| ContainerInfo { workspace_id }))
    }

    fn best_matching_container_ref<'a>(
        path: &str,
        candidates: impl Iterator<Item = (Uuid, &'a str)>,
    ) -> Option<Uuid> {
        let path = std::path::Path::new(path);

        candidates
            .filter(|(_, container_ref)| {
                let container_ref = std::path::Path::new(container_ref);
                path.starts_with(container_ref) || container_ref.starts_with(path)
            })
            .max_by_key(|(_, container_ref)| {
                std::path::Path::new(container_ref).components().count()
            })
            .map(|(workspace_id, _)| workspace_id)
    }

    pub async fn set_archived(
        pool: &SqlitePool,
        workspace_id: Uuid,
        archived: bool,
    ) -> Result<(), sqlx::Error> {
        // Archiving stops automatic retries, so it waits for an in-flight send.
        let _gate = retry_gate().await;
        sqlx::query!(
            r#"UPDATE workspaces SET
                archived = $1,
                archived_at = CASE
                    WHEN $1 = TRUE AND archived = FALSE THEN datetime('now', 'subsec')
                    WHEN $1 = FALSE THEN NULL
                    ELSE archived_at
                END,
                updated_at = datetime('now', 'subsec')
            WHERE id = $2"#,
            archived,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Update workspace fields. Only non-None values will be updated.
    /// For `name`, pass `Some("")` to clear the name, `Some("foo")` to set it, or `None` to leave unchanged.
    pub async fn update(
        pool: &SqlitePool,
        workspace_id: Uuid,
        archived: Option<bool>,
        pinned: Option<bool>,
        name: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        // Archiving stops automatic retries, so it waits for an in-flight send.
        let _gate = match archived {
            Some(_) => Some(retry_gate().await),
            None => None,
        };
        // Convert empty string to None for name field (to store as NULL)
        let name_value = name.filter(|s| !s.is_empty());
        let name_provided = name.is_some();

        sqlx::query!(
            r#"UPDATE workspaces SET
                archived = COALESCE($1, archived),
                archived_at = CASE
                    WHEN $1 = TRUE AND archived = FALSE THEN datetime('now', 'subsec')
                    WHEN $1 = FALSE THEN NULL
                    ELSE archived_at
                END,
                pinned = COALESCE($2, pinned),
                name = CASE WHEN $3 THEN $4 ELSE name END,
                updated_at = datetime('now', 'subsec')
            WHERE id = $5"#,
            archived,
            pinned,
            name_provided,
            name_value,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn get_first_user_message(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Option<String>, sqlx::Error> {
        let actions = sqlx::query_scalar!(
            r#"SELECT ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>"
               FROM sessions s
               JOIN execution_processes ep ON ep.session_id = s.id
               WHERE s.workspace_id = $1
               ORDER BY s.created_at ASC, ep.created_at ASC"#,
            workspace_id
        )
        .fetch_all(pool)
        .await?;

        for action in actions {
            if let ExecutorActionField::ExecutorAction(action) = action.0
                && let Some(prompt) = Self::extract_first_prompt_from_executor_action(&action)
            {
                return Ok(Some(prompt));
            }
        }

        Ok(None)
    }

    fn extract_first_prompt_from_executor_action(action: &ExecutorAction) -> Option<String> {
        let mut current = Some(action);
        while let Some(action) = current {
            match action.typ() {
                ExecutorActionType::CodingAgentInitialRequest(request) => {
                    return Some(request.prompt.clone());
                }
                ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                    return Some(request.prompt.clone());
                }
                ExecutorActionType::ReviewRequest(request) => {
                    return Some(request.prompt.clone());
                }
                ExecutorActionType::ScriptRequest(_) => {
                    current = action.next_action();
                }
            }
        }
        None
    }

    pub fn truncate_to_name(prompt: &str, max_len: usize) -> String {
        let trimmed = prompt.trim();
        if trimmed.chars().count() <= max_len {
            trimmed.to_string()
        } else {
            let truncated: String = trimmed.chars().take(max_len).collect();
            if let Some(last_space) = truncated.rfind(' ') {
                format!("{}...", &truncated[..last_space])
            } else {
                format!("{}...", truncated)
            }
        }
    }

    pub async fn find_all_with_status(
        pool: &SqlitePool,
        archived: Option<bool>,
        limit: Option<i64>,
    ) -> Result<Vec<WorkspaceWithStatus>, sqlx::Error> {
        // Fetch all workspaces with status (uses cached SQLx query)
        let records = sqlx::query!(
            r#"SELECT
                w.id AS "id!: Uuid",
                w.task_id AS "task_id: Uuid",
                w.container_ref,
                w.branch,
                w.setup_completed_at AS "setup_completed_at: DateTime<Utc>",
                w.created_at AS "created_at!: DateTime<Utc>",
                w.updated_at AS "updated_at!: DateTime<Utc>",
                w.archived AS "archived!: bool",
                w.archived_at AS "archived_at: DateTime<Utc>",
                w.pinned AS "pinned!: bool",
                w.name,
                w.worktree_deleted AS "worktree_deleted!: bool",

                CASE WHEN EXISTS (
                    SELECT 1
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.status = 'running'
                      AND ep.run_reason IN ('setupscript','cleanupscript','codingagent')
                    LIMIT 1
                ) OR EXISTS (
                    -- CLI-mode tmux claude actively producing output
                    SELECT 1
                    FROM workspace_cli_activity ca
                    WHERE ca.workspace_id = w.id
                      AND ca.state = 'running'
                ) THEN 1 ELSE 0 END AS "is_running!: i64",

                CASE WHEN EXISTS (
                    SELECT 1
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.status = 'running'
                      AND ep.run_reason IN ('setupscript','cleanupscript','codingagent')
                    LIMIT 1
                ) THEN 1 ELSE 0 END AS "is_executor_running!: i64",

                CASE WHEN EXISTS (
                    SELECT 1
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.status = 'running'
                      AND ep.run_reason = 'codingagent'
                    LIMIT 1
                ) THEN 1 ELSE 0 END AS "is_coding_agent_running!: i64",

                CASE WHEN (
                    SELECT ep.status
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.run_reason IN ('setupscript','cleanupscript','codingagent')
                    ORDER BY ep.created_at DESC
                    LIMIT 1
                ) IN ('failed','killed') THEN 1 ELSE 0 END AS "is_errored!: i64"

            FROM workspaces w
            ORDER BY w.updated_at DESC"#
        )
        .fetch_all(pool)
        .await?;

        let mut workspaces: Vec<WorkspaceWithStatus> = records
            .into_iter()
            .map(|rec| WorkspaceWithStatus {
                workspace: Workspace {
                    id: rec.id,
                    task_id: rec.task_id,
                    container_ref: rec.container_ref,
                    branch: rec.branch,
                    setup_completed_at: rec.setup_completed_at,
                    created_at: rec.created_at,
                    updated_at: rec.updated_at,
                    archived: rec.archived,
                    archived_at: rec.archived_at,
                    pinned: rec.pinned,
                    name: rec.name,
                    worktree_deleted: rec.worktree_deleted,
                },
                is_running: rec.is_running != 0,
                is_executor_running: rec.is_executor_running != 0,
                is_coding_agent_running: rec.is_coding_agent_running != 0,
                is_errored: rec.is_errored != 0,
            })
            // Apply archived filter if provided
            .filter(|ws| archived.is_none_or(|a| ws.workspace.archived == a))
            .collect();

        // Apply limit if provided (already sorted by updated_at DESC from query)
        if let Some(lim) = limit {
            workspaces.truncate(lim as usize);
        }

        for ws in &mut workspaces {
            if ws.workspace.name.is_none()
                && let Some(prompt) = Self::get_first_user_message(pool, ws.workspace.id).await?
            {
                let name = Self::truncate_to_name(&prompt, WORKSPACE_NAME_MAX_LEN);
                Self::update(pool, ws.workspace.id, None, None, Some(&name)).await?;
                ws.workspace.name = Some(name);
            }
        }

        Ok(workspaces)
    }

    /// Delete a workspace by ID
    pub async fn delete(pool: &SqlitePool, id: Uuid) -> Result<u64, sqlx::Error> {
        let result = sqlx::query!("DELETE FROM workspaces WHERE id = $1", id)
            .execute(pool)
            .await?;
        Ok(result.rows_affected())
    }

    /// Count total workspaces across all projects
    pub async fn find_by_id_with_status(
        pool: &SqlitePool,
        id: Uuid,
    ) -> Result<Option<WorkspaceWithStatus>, sqlx::Error> {
        let rec = sqlx::query!(
            r#"SELECT
                w.id AS "id!: Uuid",
                w.task_id AS "task_id: Uuid",
                w.container_ref,
                w.branch,
                w.setup_completed_at AS "setup_completed_at: DateTime<Utc>",
                w.created_at AS "created_at!: DateTime<Utc>",
                w.updated_at AS "updated_at!: DateTime<Utc>",
                w.archived AS "archived!: bool",
                w.archived_at AS "archived_at: DateTime<Utc>",
                w.pinned AS "pinned!: bool",
                w.name,
                w.worktree_deleted AS "worktree_deleted!: bool",

                CASE WHEN EXISTS (
                    SELECT 1
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.status = 'running'
                      AND ep.run_reason IN ('setupscript','cleanupscript','codingagent')
                    LIMIT 1
                ) OR EXISTS (
                    -- CLI-mode tmux claude actively producing output
                    SELECT 1
                    FROM workspace_cli_activity ca
                    WHERE ca.workspace_id = w.id
                      AND ca.state = 'running'
                ) THEN 1 ELSE 0 END AS "is_running!: i64",

                CASE WHEN EXISTS (
                    SELECT 1
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.status = 'running'
                      AND ep.run_reason IN ('setupscript','cleanupscript','codingagent')
                    LIMIT 1
                ) THEN 1 ELSE 0 END AS "is_executor_running!: i64",

                CASE WHEN EXISTS (
                    SELECT 1
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.status = 'running'
                      AND ep.run_reason = 'codingagent'
                    LIMIT 1
                ) THEN 1 ELSE 0 END AS "is_coding_agent_running!: i64",

                CASE WHEN (
                    SELECT ep.status
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.run_reason IN ('setupscript','cleanupscript','codingagent')
                    ORDER BY ep.created_at DESC
                    LIMIT 1
                ) IN ('failed','killed') THEN 1 ELSE 0 END AS "is_errored!: i64"

            FROM workspaces w
            WHERE w.id = $1"#,
            id
        )
        .fetch_optional(pool)
        .await?;

        let Some(rec) = rec else {
            return Ok(None);
        };

        let mut ws = WorkspaceWithStatus {
            workspace: Workspace {
                id: rec.id,
                task_id: rec.task_id,
                container_ref: rec.container_ref,
                branch: rec.branch,
                setup_completed_at: rec.setup_completed_at,
                created_at: rec.created_at,
                updated_at: rec.updated_at,
                archived: rec.archived,
                archived_at: rec.archived_at,
                pinned: rec.pinned,
                name: rec.name,
                worktree_deleted: rec.worktree_deleted,
            },
            is_running: rec.is_running != 0,
            is_executor_running: rec.is_executor_running != 0,
            is_coding_agent_running: rec.is_coding_agent_running != 0,
            is_errored: rec.is_errored != 0,
        };

        if ws.workspace.name.is_none()
            && let Some(prompt) = Self::get_first_user_message(pool, ws.workspace.id).await?
        {
            let name = Self::truncate_to_name(&prompt, WORKSPACE_NAME_MAX_LEN);
            Self::update(pool, ws.workspace.id, None, None, Some(&name)).await?;
            ws.workspace.name = Some(name);
        }

        Ok(Some(ws))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};
    use uuid::Uuid;

    use super::{CreateWorkspace, Workspace};

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::run_migrations_for_tests(&pool).await.unwrap();
        pool
    }

    async fn create_test_workspace(pool: &SqlitePool) -> Workspace {
        Workspace::create(
            pool,
            &CreateWorkspace {
                branch: "archive-timestamp-test".to_string(),
                name: Some("Archive timestamp test".to_string()),
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap()
    }

    /// Age a workspace so both cleanup TTLs (1h archived / 72h live) are past.
    async fn backdate_workspace(pool: &SqlitePool, workspace_id: Uuid, hours: i64) {
        let stamp = format!("-{hours} hours");
        sqlx::query("UPDATE workspaces SET updated_at = datetime('now', ?) WHERE id = ?")
            .bind(&stamp)
            .bind(workspace_id)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn add_session(pool: &SqlitePool, workspace_id: Uuid) -> Uuid {
        let session_id = Uuid::new_v4();
        sqlx::query("INSERT INTO sessions (id, workspace_id, executor) VALUES (?, ?, ?)")
            .bind(session_id)
            .bind(workspace_id)
            .bind("CLAUDE_CODE")
            .execute(pool)
            .await
            .unwrap();
        session_id
    }

    /// A CLI-mode workspace: it has a session, but the interactive agent runs
    /// inside tmux and is never recorded as an `execution_process`, so nothing
    /// ever populates `ep.completed_at`. SQLite's scalar `max(X, NULL)` is NULL,
    /// which made the cleanup HAVING clause unsatisfiable and exempted these
    /// workspaces from cleanup forever.
    #[tokio::test]
    async fn expired_cleanup_includes_workspaces_with_no_completed_executions() {
        let pool = test_pool().await;
        let workspace = create_test_workspace(&pool).await;
        Workspace::update_container_ref(&pool, workspace.id, "/tmp/ws/no-executions")
            .await
            .unwrap();
        add_session(&pool, workspace.id).await;
        backdate_workspace(&pool, workspace.id, 96).await;

        let expired = Workspace::find_expired_for_cleanup(&pool).await.unwrap();

        assert!(
            expired.iter().any(|w| w.id == workspace.id),
            "a 96h-old workspace with zero completed executions must be eligible for cleanup"
        );
    }

    /// The same shape, archived, against the accelerated 1-hour TTL.
    #[tokio::test]
    async fn expired_cleanup_includes_archived_workspace_with_no_executions() {
        let pool = test_pool().await;
        let workspace = create_test_workspace(&pool).await;
        Workspace::update_container_ref(&pool, workspace.id, "/tmp/ws/archived")
            .await
            .unwrap();
        add_session(&pool, workspace.id).await;
        Workspace::set_archived(&pool, workspace.id, true)
            .await
            .unwrap();
        backdate_workspace(&pool, workspace.id, 4).await;

        let expired = Workspace::find_expired_for_cleanup(&pool).await.unwrap();

        assert!(
            expired.iter().any(|w| w.id == workspace.id),
            "a 4h-old archived workspace must be past the 1-hour accelerated TTL"
        );
    }

    /// The NULL-safe COALESCE must not make everything eligible: a workspace
    /// touched inside its TTL still has to be spared.
    #[tokio::test]
    async fn expired_cleanup_spares_recently_updated_workspace() {
        let pool = test_pool().await;
        let workspace = create_test_workspace(&pool).await;
        Workspace::update_container_ref(&pool, workspace.id, "/tmp/ws/fresh")
            .await
            .unwrap();
        add_session(&pool, workspace.id).await;

        let expired = Workspace::find_expired_for_cleanup(&pool).await.unwrap();

        assert!(
            !expired.iter().any(|w| w.id == workspace.id),
            "a workspace updated just now must not be eligible for cleanup"
        );
    }

    /// A completed execution newer than `updated_at` still extends the window,
    /// so the surviving `max()` half must keep working.
    #[tokio::test]
    async fn expired_cleanup_respects_recent_completed_execution() {
        let pool = test_pool().await;
        let workspace = create_test_workspace(&pool).await;
        Workspace::update_container_ref(&pool, workspace.id, "/tmp/ws/recent-exec")
            .await
            .unwrap();
        let session_id = add_session(&pool, workspace.id).await;
        sqlx::query(
            "INSERT INTO execution_processes
                (id, session_id, run_reason, status, created_at, updated_at, started_at, completed_at)
             VALUES (?, ?, 'codingagent', 'completed', datetime('now'), datetime('now'),
                     datetime('now'), datetime('now'))",
        )
        .bind(Uuid::new_v4())
        .bind(session_id)
        .execute(&pool)
        .await
        .unwrap();
        backdate_workspace(&pool, workspace.id, 96).await;

        let expired = Workspace::find_expired_for_cleanup(&pool).await.unwrap();

        assert!(
            !expired.iter().any(|w| w.id == workspace.id),
            "a just-completed execution must keep an otherwise-stale workspace alive"
        );
    }

    /// Recent hook reports protect CLI agents whose executions have no database row.
    #[tokio::test]
    async fn expired_cleanup_spares_recent_cli_hook() {
        let pool = test_pool().await;
        let workspace = create_test_workspace(&pool).await;
        Workspace::update_container_ref(&pool, workspace.id, "/tmp/ws/recent-hook")
            .await
            .unwrap();
        add_session(&pool, workspace.id).await;
        backdate_workspace(&pool, workspace.id, 96).await;
        sqlx::query(
            "INSERT INTO workspace_cli_activity (workspace_id, updated_at, hook_at)
             VALUES (?, datetime('now', '-96 hours'), ?)",
        )
        .bind(workspace.id)
        .bind(chrono::Utc::now())
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            Workspace::find_expired_for_cleanup(&pool)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// A poller transition protects CLI agents that send no hook reports.
    #[tokio::test]
    async fn expired_cleanup_spares_recent_cli_activity_transition() {
        use crate::models::workspace_cli_activity::{CliActivityState, WorkspaceCliActivity};

        let pool = test_pool().await;
        let workspace = create_test_workspace(&pool).await;
        Workspace::update_container_ref(&pool, workspace.id, "/tmp/ws/recent-cli-activity")
            .await
            .unwrap();
        add_session(&pool, workspace.id).await;
        backdate_workspace(&pool, workspace.id, 96).await;
        WorkspaceCliActivity::upsert(&pool, workspace.id, CliActivityState::Idle)
            .await
            .unwrap();

        assert!(
            Workspace::find_expired_for_cleanup(&pool)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Owner pins protect stale worktrees under both archived and standard cleanup rules.
    #[tokio::test]
    async fn expired_cleanup_spares_pinned_workspaces() {
        let pool = test_pool().await;
        for archived in [false, true] {
            let workspace = create_test_workspace(&pool).await;
            Workspace::update_container_ref(&pool, workspace.id, "/tmp/ws/pinned")
                .await
                .unwrap();
            add_session(&pool, workspace.id).await;
            Workspace::set_archived(&pool, workspace.id, archived)
                .await
                .unwrap();
            sqlx::query("UPDATE workspaces SET pinned = TRUE WHERE id = ?")
                .bind(workspace.id)
                .execute(&pool)
                .await
                .unwrap();
            backdate_workspace(&pool, workspace.id, 96).await;
        }

        assert!(
            Workspace::find_expired_for_cleanup(&pool)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Stale CLI rows must allow idle, unpinned worktrees to expire, including nullable hook timestamps.
    #[tokio::test]
    async fn expired_cleanup_includes_stale_cli_activity() {
        let pool = test_pool().await;
        let mut expected_ids = Vec::new();
        for has_hook in [false, true] {
            let workspace = create_test_workspace(&pool).await;
            Workspace::update_container_ref(&pool, workspace.id, "/tmp/ws/stale-cli-activity")
                .await
                .unwrap();
            add_session(&pool, workspace.id).await;
            backdate_workspace(&pool, workspace.id, 96).await;
            sqlx::query(
                "INSERT INTO workspace_cli_activity (workspace_id, state, updated_at, hook_at)
                 VALUES (?, 'idle', datetime('now', '-96 hours'),
                         CASE WHEN ? THEN strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-96 hours') END)",
            )
            .bind(workspace.id)
            .bind(has_hook)
            .execute(&pool)
            .await
            .unwrap();
            expected_ids.push(workspace.id);
        }

        let expired = Workspace::find_expired_for_cleanup(&pool).await.unwrap();
        assert_eq!(expired.len(), expected_ids.len());
        for id in expected_ids {
            assert!(expired.iter().any(|workspace| workspace.id == id));
        }
    }

    #[test]
    fn best_matching_container_ref_prefers_deepest_match() {
        let broad_id = Uuid::new_v4();
        let exact_id = Uuid::new_v4();
        let selected = Workspace::best_matching_container_ref(
            "/tmp/ws/repo/packages/app",
            [(broad_id, "/tmp"), (exact_id, "/tmp/ws")].into_iter(),
        );

        assert_eq!(selected, Some(exact_id));
    }

    #[test]
    fn best_matching_container_ref_supports_parent_request_path() {
        let workspace_id = Uuid::new_v4();
        let selected = Workspace::best_matching_container_ref(
            "/tmp/ws/repo",
            [(workspace_id, "/tmp/ws/repo/packages/app")].into_iter(),
        );

        assert_eq!(selected, Some(workspace_id));
    }

    #[test]
    fn best_matching_container_ref_ignores_unrelated_paths() {
        let workspace_id = Uuid::new_v4();
        let selected = Workspace::best_matching_container_ref(
            "/tmp/other/path",
            [(workspace_id, "/tmp/ws")].into_iter(),
        );

        assert_eq!(selected, None);
    }

    #[tokio::test]
    async fn resolving_a_path_outside_every_workspace_is_a_miss_not_an_error() {
        let pool = test_pool().await;
        let workspace = create_test_workspace(&pool).await;
        Workspace::update_container_ref(&pool, workspace.id, "/tmp/ws")
            .await
            .unwrap();

        // Editors and MCP clients probe whatever directory they were started
        // in, so this is the common case, not an exceptional one. Reporting it
        // as sqlx::Error::RowNotFound made every such probe answer HTTP 500.
        let resolved = Workspace::resolve_container_ref_by_prefix(&pool, "/home/someone")
            .await
            .expect("a path outside every workspace is not a database failure");

        assert!(resolved.is_none());
    }

    #[tokio::test]
    async fn resolving_finds_the_workspace_containing_a_subdirectory() {
        let pool = test_pool().await;
        let workspace = create_test_workspace(&pool).await;
        Workspace::update_container_ref(&pool, workspace.id, "/tmp/ws")
            .await
            .unwrap();

        for path in ["/tmp/ws", "/tmp/ws/repo/packages/app"] {
            let resolved = Workspace::resolve_container_ref_by_prefix(&pool, path)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{path} should resolve to the workspace"));
            assert_eq!(resolved.workspace_id, workspace.id);
        }
    }

    #[tokio::test]
    async fn resolving_against_no_workspaces_at_all_is_a_miss() {
        let pool = test_pool().await;

        let resolved = Workspace::resolve_container_ref_by_prefix(&pool, "/tmp/ws")
            .await
            .unwrap();

        assert!(resolved.is_none());
    }

    #[tokio::test]
    async fn update_tracks_archive_timestamp_transitions() {
        let pool = test_pool().await;
        let workspace = create_test_workspace(&pool).await;

        Workspace::update(&pool, workspace.id, Some(true), None, None)
            .await
            .unwrap();
        let first_archived_at = Workspace::find_by_id(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap()
            .archived_at
            .expect("archiving should set archived_at");

        Workspace::update(&pool, workspace.id, Some(true), None, None)
            .await
            .unwrap();
        Workspace::set_archived(&pool, workspace.id, true)
            .await
            .unwrap();
        assert_eq!(
            Workspace::find_by_id(&pool, workspace.id)
                .await
                .unwrap()
                .unwrap()
                .archived_at,
            Some(first_archived_at),
            "redundant archive writes must preserve the original transition time"
        );

        Workspace::update(&pool, workspace.id, Some(false), None, None)
            .await
            .unwrap();
        assert_eq!(
            Workspace::find_by_id(&pool, workspace.id)
                .await
                .unwrap()
                .unwrap()
                .archived_at,
            None,
            "unarchiving through update must clear archived_at"
        );

        tokio::time::sleep(Duration::from_millis(10)).await;
        Workspace::update(&pool, workspace.id, Some(true), None, None)
            .await
            .unwrap();
        let rearchived_at = Workspace::find_by_id(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap()
            .archived_at
            .expect("re-archiving should set archived_at again");
        assert!(rearchived_at > first_archived_at);
    }

    #[tokio::test]
    async fn set_archived_tracks_archive_timestamp_transitions() {
        let pool = test_pool().await;
        let workspace = create_test_workspace(&pool).await;

        Workspace::set_archived(&pool, workspace.id, true)
            .await
            .unwrap();
        let first_archived_at = Workspace::find_by_id(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap()
            .archived_at
            .expect("archiving should set archived_at");

        Workspace::set_archived(&pool, workspace.id, true)
            .await
            .unwrap();
        Workspace::update(&pool, workspace.id, Some(true), None, None)
            .await
            .unwrap();
        assert_eq!(
            Workspace::find_by_id(&pool, workspace.id)
                .await
                .unwrap()
                .unwrap()
                .archived_at,
            Some(first_archived_at),
            "redundant archive writes must preserve the original transition time"
        );

        Workspace::set_archived(&pool, workspace.id, false)
            .await
            .unwrap();
        assert_eq!(
            Workspace::find_by_id(&pool, workspace.id)
                .await
                .unwrap()
                .unwrap()
                .archived_at,
            None,
            "unarchiving through set_archived must clear archived_at"
        );

        tokio::time::sleep(Duration::from_millis(10)).await;
        Workspace::set_archived(&pool, workspace.id, true)
            .await
            .unwrap();
        let rearchived_at = Workspace::find_by_id(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap()
            .archived_at
            .expect("re-archiving should set archived_at again");
        assert!(rearchived_at > first_archived_at);
    }
}
