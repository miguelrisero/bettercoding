//! Detect and recover a CLI tmux session whose agent has died.
//!
//! `tmux new-session -A` — how every CLI attach reaches its session — runs its
//! bootstrap ONLY when it creates the session. Attaching to an existing one
//! silently discards it. So once a session's agent exits (crash, `kill -9`, OOM)
//! the pane keeps the fallback shell the bootstrap dropped it into, and no
//! amount of reloading the workspace will bring the agent back: every reload
//! just reattaches to the same dead pane.
//!
//! The recovery is `respawn-pane -k`, which replaces the pane's process with a
//! fresh bootstrap on a fresh pty. It is exposed as an explicit user action
//! rather than something that fires on load, because "no agent in this pane" is
//! ALSO what a user quitting their agent to use the shell looks like, and those
//! two states are indistinguishable from the outside. Restarting automatically
//! would yank a shell out from under someone mid-command.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

use axum::{
    Json, Router,
    extract::{Path, State},
    response::Json as ResponseJson,
    routing::{get, post},
};
use db::models::{
    cli_pane_binding::{CliPaneBinding, CliPaneBoundVia},
    execution_process::{AntigravityContinuation, ExecutionProcess},
    session::Session,
    workspace::Workspace,
    workspace_spawn_reservation::{SpawnReservationHolder, WorkspaceSpawnReservation},
};
use deployment::Deployment;
use local_deployment::{
    cli_activity::{AgentPresence, probe_workspace_agent},
    pty::{
        CliRespawnClaim, PtyError, cli_restart_bootstrap, cli_tmux_available,
        cli_tmux_session_exists_checked, kill_cli_tmux_session, respawn_cli_tmux_pane,
    },
};
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{DeploymentImpl, error::ApiError, routes::terminal};

/// Why a workspace's CLI pane cannot be restarted right now.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum CliRestartBlocker {
    /// No CLI tmux session exists. A normal attach creates one and runs its
    /// bootstrap, so there is nothing to repair.
    NoSession,
    /// A headless executor still owns this conversation. Respawning would put a
    /// second agent on the same transcript and fork it.
    ExecutorRunning,
    /// tmux or /proc could not be read, so liveness is unknown. Never offer a
    /// restart on evidence this weak.
    Unknown,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CliAgentStatus {
    /// `Some(false)` is the only state that warrants offering a restart.
    /// `None` means liveness could not be established and the UI must stay
    /// quiet rather than guess.
    pub agent_alive: Option<bool>,
    /// Present so the UI can distinguish "no session yet" from "session with a
    /// dead agent" without inferring it from `agent_alive`.
    pub session_present: bool,
    /// Whether a restart would be accepted right now.
    pub restartable: bool,
    /// Why not, when `restartable` is false and the agent is not simply alive.
    pub blocker: Option<CliRestartBlocker>,
    /// The agent binary the liveness probe looked for, for diagnostics.
    pub program: String,
    pub binding_id: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CliRestartResponse {
    /// Always true on success; a failure is reported as an API error instead.
    pub restarted: bool,
    /// Whether the restart resumed a known conversation. When false the agent
    /// falls back to its own continue/fresh behaviour.
    pub resumed: bool,
}

pub(super) fn cli_lifecycle_lock(workspace_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    locks.entry(workspace_id).or_default().clone()
}

#[derive(Debug, Deserialize, TS)]
pub struct SwitchCliSessionRequest {
    pub acknowledge_agent_shutdown: bool,
    pub expected_binding_id: Option<Uuid>,
}

/// Everything the two handlers need about a workspace's CLI launch.
pub(super) struct CliContext {
    pub(super) program: String,
    pub(super) workspace_name: Option<String>,
    pub(super) working_dir: std::path::PathBuf,
    session_id: Option<Uuid>,
    resume_session_id: Option<String>,
    executor_active: bool,
    pub(super) spec: executors::executors::cli::CliLaunchSpec,
}

impl CliContext {
    fn restart_blocker(&self) -> Option<CliRestartBlocker> {
        if self.executor_active {
            Some(CliRestartBlocker::ExecutorRunning)
        } else if self.program == executors::executors::antigravity::PROGRAM
            && self.resume_session_id.is_none()
        {
            Some(CliRestartBlocker::Unknown)
        } else {
            None
        }
    }
}

/// Resolve a workspace's CLI launch parameters the same way the terminal attach
/// does, so a restart lands on the same agent, model, effort and directory as
/// the launch it is replacing.
pub(super) async fn cli_context(
    deployment: &DeploymentImpl,
    workspace_id: Uuid,
) -> Result<CliContext, ApiError> {
    cli_context_from_pool(&deployment.db().pool, workspace_id).await
}

async fn cli_context_from_pool(
    pool: &sqlx::SqlitePool,
    workspace_id: Uuid,
) -> Result<CliContext, ApiError> {
    let workspace = Workspace::find_by_id(pool, workspace_id)
        .await?
        .ok_or_else(|| ApiError::BadRequest("Workspace not found".to_string()))?;
    let container_ref = workspace
        .container_ref
        .ok_or_else(|| ApiError::BadRequest("Workspace has no directory".to_string()))?;
    let base_dir = std::path::PathBuf::from(&container_ref);
    if !base_dir.exists() {
        return Err(ApiError::BadRequest(
            "Workspace directory does not exist".to_string(),
        ));
    }

    let session = Session::find_for_cli(pool, workspace_id, None).await?;

    // Mirrors the attach path: the agent must run where the coding agent runs,
    // because agents key conversation storage by cwd and a resume started from
    // the wrong directory finds no transcript.
    let mut working_dir = base_dir.clone();
    if let Some(rel) = session
        .as_ref()
        .and_then(|s| s.agent_working_dir.as_deref())
        .filter(|d| !d.is_empty())
    {
        let candidate = base_dir.join(rel);
        if candidate.exists() {
            working_dir = candidate;
        }
    }

    // Fail CLOSED on the executor probe: an unreadable answer must read as
    // "an executor may be running", never as permission to respawn.
    let (executor_active, known_session_id) = match &session {
        Some(s) => {
            let active = ExecutionProcess::has_running_coding_agent_for_session(pool, s.id)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(?error, session_id = %s.id, "restart writer guard failed closed");
                    true
                });
            let sid = CliPaneBinding::resume_session_id(pool, s.id).await?;
            (active, sid)
        }
        None => (false, None),
    };

    let (mut model_id, reasoning_id) =
        terminal::resolve_cli_model_effort(pool, session.as_ref()).await?;
    let mut known_session_id = known_session_id;
    if let Some(session) = &session
        && session.executor.as_deref() == Some("ANTIGRAVITY")
    {
        known_session_id = None;
        if let AntigravityContinuation::Verified { id, model } =
            ExecutionProcess::antigravity_continuation(pool, session.id).await?
        {
            known_session_id = Some(id);
            model_id = Some(model);
        }
    }
    let spec =
        terminal::resolve_cli_agent_spec(session.as_ref(), model_id, reasoning_id, &working_dir);

    Ok(CliContext {
        program: spec.program.clone(),
        workspace_name: workspace.name,
        working_dir,
        session_id: session.as_ref().map(|session| session.id),
        resume_session_id: (!executor_active).then_some(known_session_id).flatten(),
        executor_active,
        spec,
    })
}

async fn get_agent_status(
    State(deployment): State<DeploymentImpl>,
    Path(workspace_id): Path<Uuid>,
) -> Result<ResponseJson<ApiResponse<CliAgentStatus>>, ApiError> {
    let _guard = cli_lifecycle_lock(workspace_id).lock_owned().await;
    let context = cli_context(&deployment, workspace_id).await?;
    let binding_id = CliPaneBinding::find_active_for_workspace(&deployment.db().pool, workspace_id)
        .await?
        .map(|binding| binding.id);

    if !cli_tmux_available() {
        return Ok(ResponseJson(ApiResponse::success(CliAgentStatus {
            agent_alive: None,
            session_present: false,
            restartable: false,
            blocker: Some(CliRestartBlocker::Unknown),
            program: context.program,
            binding_id,
        })));
    }

    let presence = probe_workspace_agent(workspace_id, &context.program).await;
    let (agent_alive, session_present, blocker) = match presence {
        AgentPresence::Alive => (Some(true), true, None),
        AgentPresence::Absent => (Some(false), true, None),
        AgentPresence::NoSession => (None, false, Some(CliRestartBlocker::NoSession)),
        AgentPresence::Unknown => (None, false, Some(CliRestartBlocker::Unknown)),
    };

    // Precedence matters: a dead agent under a running executor must report
    // ExecutorRunning, so the UI explains the wait instead of offering a button
    // that would only ever be refused.
    let blocker = if agent_alive == Some(false) {
        context.restart_blocker()
    } else {
        blocker
    };

    Ok(ResponseJson(ApiResponse::success(CliAgentStatus {
        agent_alive,
        session_present,
        restartable: agent_alive == Some(false) && blocker.is_none(),
        blocker,
        program: context.program,
        binding_id,
    })))
}

async fn restart_agent(
    State(deployment): State<DeploymentImpl>,
    Path(workspace_id): Path<Uuid>,
) -> Result<ResponseJson<ApiResponse<CliRestartResponse>>, ApiError> {
    let _guard = cli_lifecycle_lock(workspace_id).lock_owned().await;
    let context = cli_context(&deployment, workspace_id).await?;

    if let Some(blocker) = context.restart_blocker() {
        return Err(ApiError::Conflict(match blocker {
            CliRestartBlocker::ExecutorRunning => "A headless run still owns this conversation; wait for it to finish before restarting",
            _ => executors::executors::antigravity::UNVERIFIED_CONVERSATION,
        }.into()));
    }

    // Re-probe rather than trusting the status the client saw: the agent may
    // have recovered, or a user may have started something in the fallback
    // shell, between the banner rendering and the button being pressed.
    let presence = probe_workspace_agent(workspace_id, &context.program).await;
    let guarded = cfg!(target_os = "linux")
        && context.program == "claude"
        && context.resume_session_id.is_some();
    match presence {
        AgentPresence::Absent => {}
        AgentPresence::Alive if guarded => {}
        AgentPresence::Alive => {
            return Err(ApiError::Conflict(
                "The agent is already running in this workspace".to_string(),
            ));
        }
        AgentPresence::NoSession => {
            return Err(ApiError::BadRequest(
                "No CLI session exists for this workspace; open the terminal to start one"
                    .to_string(),
            ));
        }
        AgentPresence::Unknown => {
            return Err(ApiError::Conflict(
                "Could not determine whether an agent is running; nothing was restarted. Please retry"
                    .to_string(),
            ));
        }
    }

    // Two tabs showing the same dead pane will both POST this. Without the
    // claim the second respawn would kill the agent the first just started.
    let Some(claim) = CliRespawnClaim::try_claim(workspace_id) else {
        return Err(ApiError::Conflict(
            "A restart is already in progress for this workspace".to_string(),
        ));
    };

    let pool = &deployment.db().pool;
    let antigravity = context.program == executors::executors::antigravity::PROGRAM;
    let needs_fence = guarded || antigravity;
    let reservation = if needs_fence {
        Some(
            WorkspaceSpawnReservation::acquire(pool, workspace_id, SpawnReservationHolder::Cli)
                .await?
                .ok_or_else(|| {
                    ApiError::Conflict("Another writer is starting for this workspace".into())
                })?,
        )
    } else {
        None
    };
    let mut helper_owns_reservation = false;
    let result = async {
        if needs_fence {
            let current = cli_context_from_pool(pool, workspace_id).await?;
            if current.executor_active {
                return Err(ApiError::Conflict(
                    "A headless run still owns this conversation".into(),
                ));
            }
            if antigravity
                && (current.session_id != context.session_id
                    || current.resume_session_id != context.resume_session_id
                    || current.spec != context.spec
                    || current.working_dir != context.working_dir)
            {
                return Err(ApiError::Conflict(
                    "The Antigravity conversation changed. Check the terminal and retry.".into(),
                ));
            }
        }
        #[cfg(target_os = "linux")]
        let checked_pane = if let Some(native_id) =
            context.resume_session_id.as_deref().filter(|_| guarded)
        {
            Some(
                local_deployment::pty::wait_for_claude_restart_holder(workspace_id, native_id)
                    .await
                    .map_err(|error| ApiError::from_pty_or(error, ApiError::BadGateway))?
                    .ok_or_else(|| {
                        ApiError::Conflict("The agent is already running in this workspace".into())
                    })?,
            )
        } else {
            None
        };
        let mut spec = terminal::prepare_cli_launch_spec(
            pool,
            context.spec,
            workspace_id,
            context.workspace_name.as_deref(),
        )
        .await?;
        let resume = match reservation.as_ref() {
            Some(reservation) => terminal::claude_resume_attempt(
                &deployment,
                &spec,
                context.resume_session_id.as_deref(),
                reservation,
            )
            .await
            .map_err(|error| ApiError::from_pty_or(error, ApiError::BadGateway))?,
            None => None,
        };
        let agy_receipt = if antigravity {
            let (Some(session_id), Some(reservation)) = (context.session_id, reservation.as_ref())
            else {
                return Err(ApiError::Conflict(
                    "No Antigravity launch reservation is available. Reopen the terminal.".into(),
                ));
            };
            Some(
                terminal::agy_launch_attempt(
                    pool,
                    &mut spec,
                    session_id,
                    context.resume_session_id.clone(),
                    reservation,
                )
                .await?,
            )
        } else {
            None
        };
        let bootstrap =
            cli_restart_bootstrap(&spec, context.resume_session_id.as_deref(), resume.as_ref());
        // Surface the tmux failure verbatim rather than letting `?` fold it into
        // `ApiError::Pty(_)`, which renders as a bare "An internal error occurred"
        // with the cause dropped. A failed respawn is an operational condition the
        // user (or whoever reads the report) can act on — "can't find pane",
        // "no server running" — and hiding it turns a one-line diagnosis into a
        // log dig. 502 rather than 500: the failing dependency is the tmux server
        // we shell out to, not this handler.
        let respawn = async {
            #[cfg(target_os = "linux")]
            if let Some(pane) = checked_pane {
                return local_deployment::pty::respawn_checked_claude_pane(
                    workspace_id,
                    &claim,
                    &pane,
                    &context.working_dir,
                    &bootstrap,
                )
                .await;
            }
            respawn_cli_tmux_pane(
                workspace_id,
                &claim,
                &context.program,
                &context.working_dir,
                &bootstrap,
            )
            .await
        };
        let pane_id = match respawn.await {
            Ok(pane) => pane,
            Err(error) => {
                // An ambiguous transport failure can leave the helper running.
                if antigravity {
                    helper_owns_reservation = !matches!(
                        error,
                        PtyError::CliRespawnRejected(_) | PtyError::AgentRunning
                    );
                }
                if let Some(attempt) = &resume {
                    if matches!(
                        error,
                        PtyError::CliRespawnRejected(_) | PtyError::AgentRunning
                    ) {
                        attempt.discard_unlaunched();
                    } else {
                        helper_owns_reservation = true;
                    }
                }
                return Err(match error {
                    PtyError::AgentRunning => ApiError::Conflict(error.to_string()),
                    error => ApiError::BadGateway(error.to_string()),
                });
            }
        };
        helper_owns_reservation = resume.is_some();
        if let Some(attempt) = resume
            && let Err(error) = attempt.wait(workspace_id, Some(pane_id)).await
        {
            // A refused attempt has no helper left to release the fence.
            helper_owns_reservation = !matches!(error, PtyError::ClaudeResumeBlocked(_));
            return Err(ApiError::from_pty_or(error, ApiError::BadGateway));
        }
        if let Some(receipt) = agy_receipt {
            if let Err(error) =
                local_deployment::pty::wait_for_agy_pane_receipt(receipt.path()).await
            {
                helper_owns_reservation = !matches!(error, PtyError::AgyLaunchRejected(_));
                return Err(ApiError::BadGateway(error.to_string()));
            }
        } else if let Some(binding) =
            CliPaneBinding::find_active_for_workspace(&deployment.db().pool, workspace_id).await?
        {
            CliPaneBinding::record_launch(
                &deployment.db().pool,
                workspace_id,
                binding.session_id,
                context.resume_session_id.as_deref(),
                binding.bound_via,
            )
            .await?;
        }
        terminal::forget_ended_session(&deployment.db().pool, workspace_id).await;

        Ok(ResponseJson(ApiResponse::success(CliRestartResponse {
            restarted: true,
            resumed: context.resume_session_id.is_some(),
        })))
    }
    .await;
    if let Some(reservation) = reservation.filter(|_| !helper_owns_reservation) {
        if WorkspaceSpawnReservation::release(pool, workspace_id, &reservation.fence).await? {
            deployment.cli_collab().wake_after_cli_reservation_release();
        } else if result.is_ok() {
            return Err(ApiError::Conflict(
                "CLI writer reservation expired or changed owner".into(),
            ));
        }
    }
    result
}

/// Explicit chat-to-pane handover. Passive terminal attaches never call this route.
async fn switch_agent_session(
    State(deployment): State<DeploymentImpl>,
    Path((workspace_id, session_id)): Path<(Uuid, Uuid)>,
    Json(request): Json<SwitchCliSessionRequest>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    if !request.acknowledge_agent_shutdown {
        return Err(ApiError::BadRequest(
            "Confirm the current CLI agent shutdown before switching".into(),
        ));
    }
    let _guard = cli_lifecycle_lock(workspace_id).lock_owned().await;
    let pool = &deployment.db().pool;
    let session = Session::find_by_id(pool, session_id)
        .await?
        .filter(|session| session.workspace_id == workspace_id)
        .ok_or_else(|| ApiError::BadRequest("Session does not belong to this workspace".into()))?;
    // The handover selection row cannot attest that an agy pane ran this conversation.
    if session.executor.as_deref() == Some("ANTIGRAVITY") {
        return Err(ApiError::Conflict(
            "Switch Antigravity conversations in the CLI pane.".into(),
        ));
    }
    let reservation =
        WorkspaceSpawnReservation::acquire(pool, workspace_id, SpawnReservationHolder::Cli)
            .await?
            .ok_or_else(|| {
                ApiError::Conflict("Another writer is starting for this workspace".into())
            })?;
    let result = async {
        let binding_id = CliPaneBinding::find_active_for_workspace(pool, workspace_id).await?.map(|binding| binding.id);
        if binding_id != request.expected_binding_id {
            return Err(ApiError::Conflict("The CLI agent changed. Confirm the conversation switch again".into()));
        }
        if ExecutionProcess::has_running_coding_agent_for_session(pool, session.id).await? {
            return Err(ApiError::Conflict(
                "Wait for the headless run to finish before opening this conversation in the CLI pane".into(),
            ));
        }
        let native_id = CliPaneBinding::resume_session_id(pool, session.id).await?;
        if cli_tmux_session_exists_checked(workspace_id).await? {
            kill_cli_tmux_session(workspace_id, "switch_agent_session:explicit_handover").await;
            if cli_tmux_session_exists_checked(workspace_id).await? {
                return Err(ApiError::BadGateway(
                    "The CLI pane could not close for the conversation switch".into(),
                ));
            }
        }
        CliPaneBinding::record_launch(
            pool, workspace_id, session.id, native_id.as_deref(),
            if native_id.is_some() {
                CliPaneBoundVia::CliResume
            } else {
                CliPaneBoundVia::CliFresh
            },
        ).await?;
        Ok(ResponseJson(ApiResponse::success(())))
    }.await;
    WorkspaceSpawnReservation::release(pool, workspace_id, &reservation.fence).await?;
    result
}

pub(super) fn router() -> Router<DeploymentImpl> {
    Router::new()
        .route(
            "/workspaces/{workspace_id}/cli/session/{session_id}",
            post(switch_agent_session),
        )
        .route(
            "/workspaces/{workspace_id}/cli/agent-status",
            get(get_agent_status),
        )
        .route(
            "/workspaces/{workspace_id}/cli/restart",
            post(restart_agent),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_restart_requires_verified_identity_and_free_writer() {
        let mut context = CliContext {
            program: "agy".into(),
            workspace_name: None,
            working_dir: "synthetic".into(),
            session_id: None,
            resume_session_id: None,
            executor_active: false,
            spec: executors::executors::cli::CliLaunchSpec::new("agy", vec![]),
        };
        assert_eq!(context.restart_blocker(), Some(CliRestartBlocker::Unknown));
        context.executor_active = true;
        assert_eq!(
            context.restart_blocker(),
            Some(CliRestartBlocker::ExecutorRunning)
        );
        context.executor_active = false;
        context.resume_session_id = Some(Uuid::new_v4().to_string());
        assert_eq!(context.restart_blocker(), None);
    }

    #[tokio::test]
    async fn status_context_resolves_without_generating_launch_settings() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE workspaces (
                id BLOB PRIMARY KEY, task_id BLOB, container_ref TEXT, branch TEXT NOT NULL,
                setup_completed_at TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                archived INTEGER NOT NULL, archived_at TEXT, pinned INTEGER NOT NULL,
                name TEXT, worktree_deleted INTEGER NOT NULL
             );
             CREATE TABLE sessions (
                id BLOB PRIMARY KEY, workspace_id BLOB, name TEXT, executor TEXT,
                agent_working_dir TEXT, created_at TEXT, updated_at TEXT
             );
             CREATE TABLE cli_pane_bindings (
                session_id BLOB, workspace_id BLOB, released_at TEXT, created_at TEXT
             );
             CREATE TABLE execution_processes (
                session_id BLOB, created_at TEXT, run_reason TEXT, dropped INTEGER
             );",
        )
        .execute(&pool)
        .await
        .unwrap();
        let id = Uuid::new_v4();
        let cwd = std::env::current_dir().unwrap();
        sqlx::query(
            "INSERT INTO workspaces VALUES
             (?, NULL, ?, 'synthetic', NULL, '2026-01-01T00:00:00Z',
              '2026-01-01T00:00:00Z', 0, NULL, 0, 'Synthetic', 0)",
        )
        .bind(id)
        .bind(cwd.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
        let context = cli_context_from_pool(&pool, id).await.unwrap();
        assert_eq!(context.program, "claude");
        assert_eq!(context.working_dir, cwd);
        assert!(!context.executor_active);
        assert!(context.resume_session_id.is_none());
        for flag in ["--settings", "--mcp-config", "--strict-mcp-config"] {
            assert!(!context.spec.base_args.iter().any(|arg| arg == flag));
        }
    }
}
