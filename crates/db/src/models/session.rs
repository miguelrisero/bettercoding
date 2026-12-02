use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};
use thiserror::Error;
use ts_rs::TS;
use uuid::Uuid;

use super::workspace_repo::WorkspaceRepo;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("Session not found")]
    NotFound,
    #[error("Workspace not found")]
    WorkspaceNotFound,
    #[error("Executor mismatch: session uses {expected} but request specified {actual}")]
    ExecutorMismatch { expected: String, actual: String },
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, TS)]
pub struct Session {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub name: Option<String>,
    pub executor: Option<String>,
    pub agent_working_dir: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A workspace's parked CLI prompt and the session row that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParkedCliPrompt {
    pub session_id: Uuid,
    pub prompt: String,
    /// Parked before prompt sources were stored, so it may be automatic retry
    /// text. Attach never sends it; the user sends or discards it.
    pub held: bool,
}

#[derive(Debug, Deserialize, TS)]
pub struct CreateSession {
    pub executor: Option<String>,
    pub name: Option<String>,
}

impl Session {
    /// Resolve the directory used by the coding agent within a local
    /// workspace. A missing configured subdirectory falls back to the
    /// workspace root, matching CLI handover behavior.
    pub fn effective_working_dir(&self, container_ref: &Path) -> Option<PathBuf> {
        if container_ref.as_os_str().is_empty() {
            return None;
        }
        if let Some(relative) = self
            .agent_working_dir
            .as_deref()
            .filter(|dir| !dir.is_empty())
        {
            let joined = container_ref.join(relative);
            if joined.exists() {
                return Some(joined);
            }
        }
        Some(container_ref.to_path_buf())
    }

    pub async fn find_by_id(pool: &SqlitePool, id: Uuid) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            Session,
            r#"SELECT id AS "id!: Uuid",
                      workspace_id AS "workspace_id!: Uuid",
                      name,
                      executor,
                      agent_working_dir,
                      created_at AS "created_at!: DateTime<Utc>",
                      updated_at AS "updated_at!: DateTime<Utc>"
               FROM sessions
               WHERE id = $1"#,
            id
        )
        .fetch_optional(pool)
        .await
    }

    /// Find all sessions for a workspace, ordered by most recently used.
    /// "Most recently used" is defined as the most recent non-dev server execution process.
    /// Sessions with no executions fall back to created_at for ordering.
    pub async fn find_by_workspace_id(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as!(
            Session,
            r#"SELECT s.id AS "id!: Uuid",
                      s.workspace_id AS "workspace_id!: Uuid",
                      s.name,
                      s.executor,
                      s.agent_working_dir,
                      s.created_at AS "created_at!: DateTime<Utc>",
                      s.updated_at AS "updated_at!: DateTime<Utc>"
               FROM sessions s
               LEFT JOIN (
                   SELECT ep.session_id, MAX(ep.created_at) as last_used
                   FROM execution_processes ep
                   WHERE ep.run_reason != 'devserver' AND ep.dropped = FALSE
                   GROUP BY ep.session_id
               ) latest_ep ON s.id = latest_ep.session_id
               WHERE s.workspace_id = $1
               ORDER BY COALESCE(latest_ep.last_used, s.created_at) DESC"#,
            workspace_id
        )
        .fetch_all(pool)
        .await
    }

    /// Find the most recently used session for a workspace.
    /// "Most recently used" is defined as the most recent non-dev server execution process.
    /// Sessions with no executions fall back to created_at for ordering.
    pub async fn find_latest_by_workspace_id(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            Session,
            r#"SELECT s.id AS "id!: Uuid",
                      s.workspace_id AS "workspace_id!: Uuid",
                      s.name,
                      s.executor,
                      s.agent_working_dir,
                      s.created_at AS "created_at!: DateTime<Utc>",
                      s.updated_at AS "updated_at!: DateTime<Utc>"
               FROM sessions s
               LEFT JOIN (
                   SELECT ep.session_id, MAX(ep.created_at) as last_used
                   FROM execution_processes ep
                   WHERE ep.run_reason != 'devserver' AND ep.dropped = FALSE
                   GROUP BY ep.session_id
               ) latest_ep ON s.id = latest_ep.session_id
               WHERE s.workspace_id = $1
               ORDER BY COALESCE(latest_ep.last_used, s.created_at) DESC
               LIMIT 1"#,
            workspace_id
        )
        .fetch_optional(pool)
        .await
    }

    /// Resolve the pane's session independently of headless side-task sessions.
    /// Released bindings retain the conversation after a tmux session exits.
    pub async fn find_for_cli(
        pool: &SqlitePool,
        workspace_id: Uuid,
        requested_session_id: Option<Uuid>,
    ) -> Result<Option<Self>, sqlx::Error> {
        let bound = sqlx::query_as::<_, Self>(
            "SELECT s.id, s.workspace_id, s.name, s.executor, s.agent_working_dir, \
                    s.created_at, s.updated_at \
             FROM cli_pane_bindings b JOIN sessions s ON s.id = b.session_id \
             WHERE b.workspace_id = ?1 AND s.workspace_id = ?1 \
             ORDER BY (b.released_at IS NULL) DESC, b.created_at DESC, b.rowid DESC LIMIT 1",
        )
        .bind(workspace_id)
        .fetch_optional(pool)
        .await?;
        if bound.is_some() {
            return Ok(bound);
        }
        if let Some(id) = requested_session_id
            && let Some(session) = Self::find_by_id(pool, id).await?
            && session.workspace_id == workspace_id
        {
            return Ok(Some(session));
        }
        Self::find_latest_by_workspace_id(pool, workspace_id).await
    }

    /// Find the first-created session for a workspace.
    /// This is a temporary policy for orchestrator MCP session discovery.
    pub async fn find_first_by_workspace_id(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as::<_, Session>(
            r#"SELECT id,
                      workspace_id,
                      name,
                      executor,
                      agent_working_dir,
                      created_at,
                      updated_at
               FROM sessions
               WHERE workspace_id = ?
               ORDER BY created_at ASC, id ASC
               LIMIT 1"#,
        )
        .bind(workspace_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn create(
        pool: &SqlitePool,
        data: &CreateSession,
        id: Uuid,
        workspace_id: Uuid,
    ) -> Result<Self, SessionError> {
        let agent_working_dir = Self::resolve_agent_working_dir(pool, workspace_id).await?;
        let name = data.name.as_deref().filter(|s| !s.is_empty());

        Ok(sqlx::query_as!(
            Session,
            r#"INSERT INTO sessions (id, workspace_id, name, executor, agent_working_dir)
               VALUES ($1, $2, $3, $4, $5)
               RETURNING id AS "id!: Uuid",
                         workspace_id AS "workspace_id!: Uuid",
                         name,
                         executor,
                         agent_working_dir,
                         created_at AS "created_at!: DateTime<Utc>",
                         updated_at AS "updated_at!: DateTime<Utc>""#,
            id,
            workspace_id,
            name,
            data.executor,
            agent_working_dir
        )
        .fetch_one(pool)
        .await?)
    }

    async fn resolve_agent_working_dir(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Option<String>, sqlx::Error> {
        let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace_id).await?;
        if repos.len() != 1 {
            return Ok(None);
        }

        let repo = &repos[0];
        let path = match repo.default_working_dir.as_deref() {
            Some(subdir) if !subdir.is_empty() => std::path::PathBuf::from(&repo.name).join(subdir),
            _ => std::path::PathBuf::from(&repo.name),
        };

        Ok(Some(path.to_string_lossy().to_string()))
    }

    /// Park the workspace's initial prompt for the CLI terminal (CLI-first
    /// creation: the headless executor never runs it; the tmux bootstrap
    /// hands it to interactive claude instead). Deliberately NOT part of the
    /// `Session` struct — it's transport between creation and first terminal
    /// attach, not session state worth serializing to clients.
    pub async fn set_pending_cli_prompt(
        pool: &SqlitePool,
        id: Uuid,
        prompt: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"UPDATE sessions
               SET pending_cli_prompt = $1, pending_cli_prompt_source = 'initial'
               WHERE id = $2"#,
            prompt,
            id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Park `prompt` ONLY if nothing is parked yet. Loop wake-up re-parks use
    /// this so continuation boilerplate can never overwrite a parked-but-
    /// undelivered user prompt — the "never destroy the prompt" invariant has
    /// to hold on the write side too, not just the CAS-guarded clear. Returns
    /// whether the park happened; a skipped park is fine (the parked prompt
    /// is delivered first and the loop re-detects its limit banner).
    pub async fn set_pending_cli_prompt_if_empty(
        pool: &SqlitePool,
        id: Uuid,
        prompt: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE sessions
               SET pending_cli_prompt = $1, pending_cli_prompt_source = 'manual_wakeup'
               WHERE id = $2 AND pending_cli_prompt IS NULL"#,
            prompt,
            id
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// The workspace's parked CLI prompt, wherever it lives: creation parks it
    /// on the CLI-first session, loop wake-ups re-park on the LATEST session,
    /// and an attach may resolve a third (frontend-selected) session — so the
    /// peek must be workspace-scoped or a prompt parked on a sibling session
    /// row would be stranded forever. Returns the owning session's id (for
    /// the eventual CAS clear), the prompt, and whether it is held.
    pub async fn peek_pending_cli_prompt_for_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Option<ParkedCliPrompt>, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT id AS "id!: Uuid", pending_cli_prompt AS "prompt!: String",
                      pending_cli_prompt_source AS "source?: String"
               FROM sessions
               WHERE workspace_id = $1 AND pending_cli_prompt IS NOT NULL
               ORDER BY created_at DESC
               LIMIT 1"#,
            workspace_id
        )
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|r| ParkedCliPrompt {
            session_id: r.id,
            prompt: r.prompt,
            held: r.source.is_none(),
        }))
    }

    /// Let the next attach deliver the workspace's held CLI prompt, if it is
    /// still `prompt`. Returns whether a held prompt was released.
    pub async fn release_held_cli_prompt(
        pool: &SqlitePool,
        workspace_id: Uuid,
        prompt: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE sessions SET pending_cli_prompt_source = 'user'
               WHERE workspace_id = $1 AND pending_cli_prompt = $2
                 AND pending_cli_prompt_source IS NULL"#,
            workspace_id,
            prompt
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Drop the workspace's held CLI prompt, if it is still `prompt`. Returns
    /// whether a held prompt was dropped.
    pub async fn discard_held_cli_prompt(
        pool: &SqlitePool,
        workspace_id: Uuid,
        prompt: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE sessions SET pending_cli_prompt = NULL
               WHERE workspace_id = $1 AND pending_cli_prompt = $2
                 AND pending_cli_prompt_source IS NULL"#,
            workspace_id,
            prompt
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Read the parked CLI prompt WITHOUT clearing it. The clear is deferred
    /// to [`clear_pending_cli_prompt`] until delivery is CONFIRMED — the
    /// launch bootstrap consumed the staged prompt file with the agent up, or
    /// the paste into the agent's pane succeeded — so neither a failure
    /// between attach and spawn nor tmux rejecting the launch command after
    /// spawn can destroy the user's only copy of the prompt. Racing
    /// first-attaches are serialized by an in-process delivery claim
    /// (`CliPromptDelivery` in local-deployment); the losing attach simply
    /// doesn't carry the prompt.
    pub async fn peek_pending_cli_prompt(
        pool: &SqlitePool,
        id: Uuid,
    ) -> Result<Option<String>, sqlx::Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT pending_cli_prompt FROM sessions WHERE id = $1"#,
            id
        )
        .fetch_optional(pool)
        .await?
        .flatten())
    }

    /// Clear the parked CLI prompt once THIS delivery's copy of it has been
    /// confirmed delivered. Compare-and-swap on the exact delivered value —
    /// a prompt parked mid-confirmation (e.g. a loop wake-up re-parked while
    /// an initial prompt's delivery was still being confirmed) is newer,
    /// undelivered, and must not be destroyed by the older delivery's clear.
    /// Returns whether the clear happened (`false` = superseded; the newer
    /// prompt stays parked for its own delivery). Idempotent and atomic (a
    /// single guarded UPDATE), so a double-call from racing attaches is a
    /// no-op.
    pub async fn clear_pending_cli_prompt(
        pool: &SqlitePool,
        id: Uuid,
        delivered: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE sessions
               SET pending_cli_prompt = NULL, pending_cli_prompt_source = NULL
               WHERE id = $1 AND pending_cli_prompt = $2"#,
            id,
            delivered
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Persist the model + reasoning effort chosen at CLI-first creation so the
    /// workspace's CLI terminal launches interactive claude with the same
    /// selection. Like [`set_pending_cli_prompt`], this is launch transport
    /// rather than session state worth serializing to clients, so it stays off
    /// the `Session` struct. Either value may be `None` (then the launch falls
    /// back to its defaults).
    pub async fn set_cli_model_effort(
        pool: &SqlitePool,
        id: Uuid,
        model_id: Option<&str>,
        reasoning_id: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"UPDATE sessions SET cli_model_id = $1, cli_reasoning_id = $2 WHERE id = $3"#,
            model_id,
            reasoning_id,
            id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Read the CLI launch model + reasoning effort persisted at creation.
    /// Returns `(model_id, reasoning_id)`; either may be `None`.
    pub async fn get_cli_model_effort(
        pool: &SqlitePool,
        id: Uuid,
    ) -> Result<(Option<String>, Option<String>), sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT cli_model_id, cli_reasoning_id FROM sessions WHERE id = $1"#,
            id
        )
        .fetch_optional(pool)
        .await?;
        Ok(row
            .map(|r| (r.cli_model_id, r.cli_reasoning_id))
            .unwrap_or((None, None)))
    }

    pub async fn update(
        pool: &SqlitePool,
        id: Uuid,
        name: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        let name_value = name.filter(|s| !s.is_empty());
        let name_provided = name.is_some();

        sqlx::query!(
            r#"UPDATE sessions SET
                name = CASE WHEN $1 THEN $2 ELSE name END,
                updated_at = datetime('now', 'subsec')
            WHERE id = $3"#,
            name_provided,
            name_value,
            id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn update_executor(
        pool: &SqlitePool,
        id: Uuid,
        executor: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"UPDATE sessions SET executor = $1, updated_at = CURRENT_TIMESTAMP WHERE id = $2"#,
            executor,
            id
        )
        .execute(pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(agent_working_dir: Option<&str>) -> Session {
        Session {
            id: Uuid::nil(),
            workspace_id: Uuid::nil(),
            name: None,
            executor: None,
            agent_working_dir: agent_working_dir.map(str::to_string),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn cli_selection_keeps_bound_agent_and_conversation_after_side_tasks_and_exit() {
        use super::super::{
            cli_pane_binding::{CliPaneBinding, CliPaneBoundVia},
            workspace::{CreateWorkspace, Workspace},
        };

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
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
        let claude = Session::create(
            &pool,
            &CreateSession {
                executor: Some("CLAUDE_CODE".into()),
                name: None,
            },
            Uuid::new_v4(),
            workspace_id,
        )
        .await
        .unwrap();
        let native_id = Uuid::new_v4().to_string();
        let binding = CliPaneBinding::record_launch(
            &pool,
            workspace_id,
            claude.id,
            Some(&native_id),
            CliPaneBoundVia::CliResume,
        )
        .await
        .unwrap();
        let codex = Session::create(
            &pool,
            &CreateSession {
                executor: Some("CODEX".into()),
                name: None,
            },
            Uuid::new_v4(),
            workspace_id,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE sessions SET created_at = '2099-01-01 00:00:00' WHERE id = ?")
            .bind(codex.id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            Session::find_latest_by_workspace_id(&pool, workspace_id)
                .await
                .unwrap()
                .unwrap()
                .id,
            codex.id
        );
        for requested in [None, Some(codex.id), Some(Uuid::new_v4())] {
            let selected = Session::find_for_cli(&pool, workspace_id, requested)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(selected.id, claude.id);
            assert_eq!(selected.executor.as_deref(), Some("CLAUDE_CODE"));
            assert_eq!(
                CliPaneBinding::resume_session_id(&pool, selected.id)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(native_id.as_str())
            );
        }
        CliPaneBinding::release(&pool, binding.id).await.unwrap();
        let selected = Session::find_for_cli(&pool, workspace_id, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected.id, claude.id);
        assert_eq!(
            CliPaneBinding::resume_session_id(&pool, selected.id)
                .await
                .unwrap(),
            Some(native_id)
        );
    }

    #[tokio::test]
    async fn cli_handover_discards_foreign_session_and_honors_local_session_without_binding() {
        use super::super::workspace::{CreateWorkspace, Workspace};
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::run_migrations_for_tests(&pool).await.unwrap();
        let mut sessions = Vec::new();
        for _ in 0..2 {
            let workspace = Uuid::new_v4();
            Workspace::create(
                &pool,
                &CreateWorkspace {
                    branch: "main".into(),
                    name: None,
                },
                workspace,
            )
            .await
            .unwrap();
            sessions.push(
                Session::create(
                    &pool,
                    &CreateSession {
                        executor: Some("CLAUDE_CODE".into()),
                        name: None,
                    },
                    Uuid::new_v4(),
                    workspace,
                )
                .await
                .unwrap(),
            );
        }
        let local = &sessions[0];
        let newer = Session::create(
            &pool,
            &CreateSession {
                executor: Some("CODEX".into()),
                name: None,
            },
            Uuid::new_v4(),
            local.workspace_id,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE sessions SET created_at = '2099-01-01 00:00:00' WHERE id = ?")
            .bind(newer.id)
            .execute(&pool)
            .await
            .unwrap();
        for (requested, expected) in [
            (None, newer.id),
            (Some(local.id), local.id),
            (Some(sessions[1].id), newer.id),
        ] {
            assert_eq!(
                Session::find_for_cli(&pool, local.workspace_id, requested)
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
                expected
            );
        }
    }

    #[test]
    fn effective_working_dir_uses_existing_relative_path() {
        let base = std::env::temp_dir();
        assert_eq!(
            session(Some(".")).effective_working_dir(&base),
            Some(base.join("."))
        );
    }

    #[test]
    fn effective_working_dir_falls_back_for_missing_relative_path() {
        let base = std::env::temp_dir();
        let missing = format!("missing-session-dir-{}", Uuid::new_v4());
        assert_eq!(
            session(Some(&missing)).effective_working_dir(&base),
            Some(base)
        );
    }

    #[test]
    fn effective_working_dir_rejects_empty_container_path() {
        assert_eq!(session(None).effective_working_dir(Path::new("")), None);
    }

    async fn parked_workspace() -> (SqlitePool, Uuid, Uuid) {
        use super::super::workspace::{CreateWorkspace, Workspace};

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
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
        let session = Session::create(
            &pool,
            &CreateSession {
                executor: None,
                name: None,
            },
            Uuid::new_v4(),
            workspace_id,
        )
        .await
        .unwrap();
        (pool, workspace_id, session.id)
    }

    /// Park `prompt` the way builds without prompt sources did.
    async fn park_without_source(pool: &SqlitePool, session_id: Uuid, prompt: &str) {
        sqlx::query("UPDATE sessions SET pending_cli_prompt = ? WHERE id = ?")
            .bind(prompt)
            .bind(session_id)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn parked(pool: &SqlitePool, workspace_id: Uuid) -> Option<ParkedCliPrompt> {
        Session::peek_pending_cli_prompt_for_workspace(pool, workspace_id)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn only_a_prompt_without_a_source_is_held() {
        let (pool, workspace_id, session_id) = parked_workspace().await;

        park_without_source(&pool, session_id, "Continue.").await;
        assert!(parked(&pool, workspace_id).await.unwrap().held);

        Session::clear_pending_cli_prompt(&pool, session_id, "Continue.")
            .await
            .unwrap();
        Session::set_pending_cli_prompt_if_empty(&pool, session_id, "Check the build.")
            .await
            .unwrap();
        assert!(!parked(&pool, workspace_id).await.unwrap().held);

        Session::clear_pending_cli_prompt(&pool, session_id, "Check the build.")
            .await
            .unwrap();
        Session::set_pending_cli_prompt(&pool, session_id, "Fix the login test.")
            .await
            .unwrap();
        assert!(!parked(&pool, workspace_id).await.unwrap().held);
    }

    #[tokio::test]
    async fn release_and_discard_touch_only_the_shown_held_prompt() {
        let (pool, workspace_id, session_id) = parked_workspace().await;
        park_without_source(&pool, session_id, "Continue.").await;

        assert!(
            !Session::release_held_cli_prompt(&pool, workspace_id, "Go on.")
                .await
                .unwrap()
        );
        assert!(
            Session::release_held_cli_prompt(&pool, workspace_id, "Continue.")
                .await
                .unwrap()
        );
        let released = parked(&pool, workspace_id).await.unwrap();
        assert_eq!(
            (released.prompt.as_str(), released.held),
            ("Continue.", false)
        );

        // A released prompt is no longer held, so discard leaves it for delivery.
        assert!(
            !Session::discard_held_cli_prompt(&pool, workspace_id, "Continue.")
                .await
                .unwrap()
        );
        Session::clear_pending_cli_prompt(&pool, session_id, "Continue.")
            .await
            .unwrap();

        park_without_source(&pool, session_id, "Go on.").await;
        assert!(
            Session::discard_held_cli_prompt(&pool, workspace_id, "Go on.")
                .await
                .unwrap()
        );
        assert_eq!(parked(&pool, workspace_id).await, None);
    }
}
