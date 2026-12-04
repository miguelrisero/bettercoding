use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use anyhow::anyhow;
use async_trait::async_trait;
use command_group::AsyncGroupChild;
use db::{
    DBService,
    models::{
        coding_agent_turn::{CodingAgentResumeInfo, CodingAgentTurn},
        execution_process::{
            AntigravityContinuation, ExecutionContext, ExecutionProcess, ExecutionProcessRunReason,
            ExecutionProcessStatus,
        },
        execution_process_repo_state::ExecutionProcessRepoState,
        repo::Repo,
        scratch::{DraftFollowUpData, Scratch, ScratchType},
        session::{Session, SessionError},
        workspace::Workspace,
        workspace_repo::WorkspaceRepo,
    },
};
use deployment::DeploymentError;
use executors::{
    actions::{
        ExecutorAction, ExecutorActionType, coding_agent_follow_up::CodingAgentFollowUpRequest,
        coding_agent_initial::CodingAgentInitialRequest,
    },
    approvals::{ExecutorApprovalService, NoopExecutorApprovalService},
    env::{ExecutionEnv, RepoContext},
    executors::{BaseCodingAgent, CancellationToken, ExecutorExitResult, ExecutorExitSignal},
    logs::{NormalizedEntryType, utils::patch::extract_normalized_entry_from_patch},
};
use futures::{FutureExt, TryStreamExt, stream::select};
use git::GitService;
use serde_json::json;
use services::services::{
    analytics::AnalyticsContext,
    approvals::{Approvals, executor_approvals::ExecutorApprovalBridge},
    cli_collab::{
        CliCollabService, CliExecutorDispatcher, DestructiveRetryResetAppliedError, PreparedRetry,
        RetryDispatchContext, needs_retry_preflight,
    },
    config::{Config, DEFAULT_COMMIT_REMINDER_PROMPT},
    container::{ContainerError, ContainerRef, ContainerService},
    diff_stream::{self, DiffStreamHandle},
    file::FileService,
    notification::NotificationService,
    remote_client::RemoteClient,
    remote_sync,
};
use tokio::{
    sync::{RwLock, watch},
    task::JoinHandle,
};
use tokio_util::io::ReaderStream;
use utils::{
    log_msg::LogMsg,
    msg_store::MsgStore,
    text::{git_branch_id, short_uuid, truncate_to_char_boundary},
};
use uuid::Uuid;
use workspace_manager::{RepoWorkspaceInput, WorkspaceError, WorkspaceManager};

use crate::{cli_activity::AgentPresence, command, copy};

fn queued_action_type(
    queued_data: &DraftFollowUpData,
    latest_session_info: Option<CodingAgentResumeInfo>,
    working_dir: Option<String>,
    reset_to_message_id: Option<String>,
) -> ExecutorActionType {
    if let Some(info) = latest_session_info {
        ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
            prompt: queued_data.message.clone(),
            session_id: info.session_id,
            reset_to_message_id,
            executor_config: queued_data.executor_config.clone(),
            working_dir,
        })
    } else {
        ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
            prompt: queued_data.message.clone(),
            executor_config: queued_data.executor_config.clone(),
            working_dir,
        })
    }
}

const WORKSPACE_TOUCH_DEBOUNCE: Duration = Duration::from_mins(2);

type PreparedLaunch = Box<
    dyn FnOnce(
            Arc<dyn ExecutorApprovalService>,
            CancellationToken,
            Option<(Uuid, watch::Sender<Option<Uuid>>)>,
        ) -> futures::future::BoxFuture<
            'static,
            Result<executors::executors::SpawnedChild, executors::executors::ExecutorError>,
        > + Send,
>;

#[derive(Clone, Default)]
struct PendingStart {
    cancel: CancellationToken,
    done: CancellationToken,
    spawn_notice: Option<watch::Sender<Option<Uuid>>>,
    prepared: Option<Arc<tokio::sync::Mutex<Option<PreparedLaunch>>>>,
}

struct TrackedChild {
    spawned: executors::executors::SpawnedChild,
    reaped: bool,
    #[cfg(target_os = "linux")]
    reaped_group: Option<i32>,
    #[cfg(target_os = "linux")]
    cleanup_timed_out: bool,
}

impl TrackedChild {
    fn is_guarded(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self.spawned.claude_lock.is_some() {
            return true;
        }
        self.reaped
    }

    async fn reap_guarded(&mut self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if self.spawned.claude_lock.is_some() {
            if self.cleanup_timed_out {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "process group still exists after leader reap",
                ));
            }
            if let Err(error) = utils::process::reap_guarded_process_group(
                &mut self.spawned.child,
                &mut self.reaped_group,
            )
            .await
            {
                self.cleanup_timed_out =
                    error.kind() == io::ErrorKind::TimedOut && self.reaped_group.is_some();
                return Err(error);
            }
            self.reaped = true;
            drop(self.spawned.claude_lock.take());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    async fn wait_for_reaped_group_exit<'a>(
        child: &'a RwLock<Self>,
        shutdown: &CancellationToken,
    ) -> Option<tokio::sync::RwLockWriteGuard<'a, Self>> {
        let mut delay = Duration::from_secs(1);
        loop {
            let mut tracked = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return None,
                tracked = async {
                    tokio::time::sleep(delay).await;
                    child.write().await
                } => tracked,
            };
            let group = tracked.reaped_group?;
            if utils::process::reaped_process_group_gone(group) && !shutdown.is_cancelled() {
                tracked.reaped = true;
                drop(tracked.spawned.claude_lock.take());
                return Some(tracked);
            }
            delay = (delay * 2).min(Duration::from_secs(30));
        }
    }
}

type ChildStore = RwLock<HashMap<Uuid, Arc<RwLock<TrackedChild>>>>;

async fn expired_workspace_safe_to_delete<F>(
    workspace_id: Uuid,
    tmux_missing: bool,
    probe: impl FnOnce(Uuid) -> F,
) -> bool
where
    F: std::future::Future<Output = AgentPresence>,
{
    if tmux_missing {
        return true;
    }
    let reason = match probe(workspace_id).await {
        AgentPresence::Alive => "pane busy",
        // Directory deletion is irreversible, so an unreadable pane must survive.
        AgentPresence::Unknown => "pane state unknown",
        AgentPresence::Absent | AgentPresence::NoSession => return true,
    };
    tracing::info!(%workspace_id, reason, "Skipping expired workspace cleanup");
    false
}

#[derive(Clone)]
pub struct LocalContainerService {
    db: DBService,
    workspace_manager: WorkspaceManager,
    child_store: Arc<ChildStore>,
    cancellation_tokens: Arc<RwLock<HashMap<Uuid, CancellationToken>>>,
    pending_starts: Arc<RwLock<HashMap<Uuid, PendingStart>>>,
    #[cfg(target_os = "linux")]
    shutdown: CancellationToken,
    #[cfg(all(debug_assertions, target_os = "linux"))]
    fixture_spawn_observer: Arc<OnceLock<fn(u32)>>,
    msg_stores: Arc<RwLock<HashMap<Uuid, Arc<MsgStore>>>>,
    /// Tracks background tasks that stream logs to the database.
    /// When stopping execution, we await these to ensure logs are fully persisted.
    db_stream_handles: Arc<RwLock<HashMap<Uuid, JoinHandle<()>>>>,
    exit_monitor_handles: Arc<RwLock<HashMap<Uuid, JoinHandle<()>>>>,
    workspace_touch_times: Arc<RwLock<HashMap<Uuid, Instant>>>,
    config: Arc<RwLock<Config>>,
    git: GitService,
    file_service: FileService,
    analytics: Option<AnalyticsContext>,
    approvals: Approvals,
    cli_collab: Arc<OnceLock<Arc<CliCollabService>>>,
    notification_service: NotificationService,
    remote_client: Option<RemoteClient>,
}

impl LocalContainerService {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        db: DBService,
        workspace_manager: WorkspaceManager,
        msg_stores: Arc<RwLock<HashMap<Uuid, Arc<MsgStore>>>>,
        config: Arc<RwLock<Config>>,
        git: GitService,
        file_service: FileService,
        analytics: Option<AnalyticsContext>,
        approvals: Approvals,
        remote_client: Option<RemoteClient>,
        #[cfg(target_os = "linux")] shutdown: CancellationToken,
    ) -> Self {
        let child_store = Arc::new(RwLock::new(HashMap::new()));
        let cancellation_tokens = Arc::new(RwLock::new(HashMap::new()));
        let db_stream_handles = Arc::new(RwLock::new(HashMap::new()));
        let exit_monitor_handles = Arc::new(RwLock::new(HashMap::new()));
        let workspace_touch_times = Arc::new(RwLock::new(HashMap::new()));
        let notification_service = NotificationService::new(config.clone());

        let container = LocalContainerService {
            db,
            workspace_manager,
            child_store,
            cancellation_tokens,
            pending_starts: Default::default(),
            #[cfg(target_os = "linux")]
            shutdown,
            #[cfg(all(debug_assertions, target_os = "linux"))]
            fixture_spawn_observer: Default::default(),
            msg_stores,
            db_stream_handles,
            exit_monitor_handles,
            workspace_touch_times,
            config,
            git,
            file_service,
            analytics,
            approvals,
            cli_collab: Arc::new(OnceLock::new()),
            notification_service,
            remote_client,
        };

        container.reconcile_workspace_short_tmp().await;
        container.spawn_workspace_cleanup();

        container
    }

    #[cfg(unix)]
    fn set_short_tmp_env(env: &mut ExecutionEnv, root: &Path, workspace_id: Uuid) {
        match utils::workspace_tmp::validate_in(root, workspace_id) {
            Ok(path) => env.set_short_tmp(Some(&path)),
            Err(error) => {
                env.set_short_tmp(None);
                tracing::warn!(%workspace_id, %error, "Headless launch withholds BC_SHORT_TMP because the managed directory is unavailable");
            }
        }
    }

    async fn ensure_short_tmp(
        &self,
        workspace_id: Uuid,
    ) -> Result<Option<PathBuf>, ContainerError> {
        #[cfg(unix)]
        {
            WorkspaceManager::ensure_short_tmp(&self.db.pool, workspace_id)
                .await
                .map(Some)
                .map_err(Self::map_workspace_manager_error)
        }
        #[cfg(not(unix))]
        {
            let _ = workspace_id;
            Ok(None)
        }
    }

    /// Reconcile serially before the cleanup task starts; never restore worktrees
    /// or restart agents to advertise the supported discovery endpoint.
    async fn reconcile_workspace_short_tmp(&self) {
        #[cfg(unix)]
        {
            let workspaces = match Workspace::fetch_all(&self.db.pool).await {
                Ok(workspaces) => workspaces,
                Err(error) => {
                    tracing::warn!(%error, "Cannot reconcile workspace short temporary directories");
                    return;
                }
            };
            for workspace in workspaces {
                let result = async {
                    let short_tmp = self.ensure_short_tmp(workspace.id).await?;
                    let Some(root) = workspace.container_ref.as_deref().map(Path::new) else {
                        return Ok(());
                    };
                    if !std::fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir()) {
                        return Ok(());
                    }
                    Self::create_workspace_config_files(root, &[], short_tmp.as_deref(), false)
                        .await
                }
                .await;
                if let Err(error) = result {
                    tracing::warn!(workspace_id = %workspace.id, %error, "Workspace short temporary directory reconciliation failed");
                }
            }
        }
    }

    pub fn set_cli_collab(&self, cli_collab: Arc<CliCollabService>) {
        assert!(
            self.cli_collab.set(cli_collab).is_ok(),
            "CLI collaboration service is initialized exactly once"
        );
    }

    fn map_workspace_manager_error(err: WorkspaceError) -> ContainerError {
        match err {
            WorkspaceError::Database(err) => ContainerError::Sqlx(err),
            WorkspaceError::Worktree(err) => ContainerError::Worktree(err),
            WorkspaceError::GitService(err) => ContainerError::GitServiceError(err),
            WorkspaceError::Io(err) => ContainerError::Io(err),
            WorkspaceError::NoRepositories => {
                ContainerError::Other(anyhow!("No repositories provided"))
            }
            WorkspaceError::Repo(err) => ContainerError::Other(anyhow!(err)),
            WorkspaceError::WorkspaceNotFound => {
                ContainerError::Other(anyhow!("Workspace not found"))
            }
            WorkspaceError::RepoAlreadyAttached => {
                ContainerError::Other(anyhow!("Repository already attached to workspace"))
            }
            WorkspaceError::BranchNotFound { repo_name, branch } => ContainerError::Other(anyhow!(
                "Branch '{}' does not exist in repository '{}'",
                branch,
                repo_name
            )),
            WorkspaceError::PartialCreation(msg) => ContainerError::Other(anyhow!(msg)),
        }
    }

    async fn workspace_repo_inputs(
        &self,
        workspace_id: Uuid,
    ) -> Result<(Vec<Repo>, Vec<RepoWorkspaceInput>), ContainerError> {
        let workspace_repos =
            WorkspaceRepo::find_by_workspace_id(&self.db.pool, workspace_id).await?;
        if workspace_repos.is_empty() {
            return Err(ContainerError::Other(anyhow!(
                "Workspace has no repositories configured"
            )));
        }

        let repositories =
            WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace_id).await?;
        let target_branches: HashMap<_, _> = workspace_repos
            .iter()
            .map(|wr| (wr.repo_id, wr.target_branch.clone()))
            .collect();

        let workspace_inputs: Vec<RepoWorkspaceInput> = repositories
            .iter()
            .map(|repo| {
                let target_branch = target_branches.get(&repo.id).cloned().ok_or_else(|| {
                    ContainerError::Other(anyhow!(
                        "Missing target branch mapping for repo {} in workspace {}",
                        repo.id,
                        workspace_id
                    ))
                })?;
                Ok(RepoWorkspaceInput::new(repo.clone(), target_branch))
            })
            .collect::<Result<_, ContainerError>>()?;

        Ok((repositories, workspace_inputs))
    }

    async fn get_child_from_store(&self, id: &Uuid) -> Option<Arc<RwLock<TrackedChild>>> {
        let map = self.child_store.read().await;
        map.get(id).cloned()
    }

    async fn add_child_to_store(&self, id: Uuid, child: TrackedChild) {
        let mut map = self.child_store.write().await;
        map.insert(id, Arc::new(RwLock::new(child)));
    }

    async fn remove_child_from_store(&self, id: &Uuid) {
        let mut map = self.child_store.write().await;
        map.remove(id);
    }

    async fn add_cancellation_token(&self, id: Uuid, token: CancellationToken) {
        let mut map = self.cancellation_tokens.write().await;
        map.insert(id, token);
    }

    async fn take_cancellation_token(&self, id: &Uuid) -> Option<CancellationToken> {
        let mut map = self.cancellation_tokens.write().await;
        map.remove(id)
    }

    async fn add_db_stream_handle(&self, id: Uuid, handle: JoinHandle<()>) {
        let mut map = self.db_stream_handles.write().await;
        map.insert(id, handle);
    }

    async fn take_db_stream_handle(&self, id: &Uuid) -> Option<JoinHandle<()>> {
        let mut map = self.db_stream_handles.write().await;
        map.remove(id)
    }

    async fn add_exit_monitor_handle(&self, id: Uuid, handle: JoinHandle<()>) {
        let mut map = self.exit_monitor_handles.write().await;
        map.insert(id, handle);
    }

    async fn take_exit_monitor_handle(&self, id: &Uuid) -> Option<JoinHandle<()>> {
        let mut map = self.exit_monitor_handles.write().await;
        map.remove(id)
    }

    async fn cleanup_workspace(&self, workspace: &Workspace) {
        // The workspace's CLI tmux session (if any) must not outlive its
        // worktree. Best-effort.
        crate::pty::kill_cli_tmux_session(workspace.id, "cleanup_workspace:worktree_cleanup").await;

        let Some(container_ref) = &workspace.container_ref else {
            return;
        };
        let workspace_dir = PathBuf::from(container_ref);

        let repositories = WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace.id)
            .await
            .unwrap_or_default();

        if repositories.is_empty() {
            tracing::warn!(
                "No repositories found for workspace {}, cleaning up workspace directory only",
                workspace.id
            );
            if workspace_dir.exists()
                && let Err(e) = tokio::fs::remove_dir_all(&workspace_dir).await
            {
                tracing::warn!("Failed to remove workspace directory: {}", e);
            }
        } else {
            WorkspaceManager::cleanup_workspace(&workspace_dir, &repositories)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(
                        "Failed to clean up workspace for workspace {}: {}",
                        workspace.id,
                        e
                    );
                });
        }

        let _ = Workspace::mark_worktree_deleted(&self.db.pool, workspace.id).await;
    }

    async fn cleanup_expired_workspaces(&self) -> Result<(), DeploymentError> {
        if utils::env::disable_flag_set("DISABLE_WORKTREE_CLEANUP") {
            tracing::info!(
                "Expired workspace cleanup is disabled via DISABLE_WORKTREE_CLEANUP environment variable"
            );
            return Ok(());
        }

        let expired_workspaces = Workspace::find_expired_for_cleanup(&self.db.pool).await?;
        if expired_workspaces.is_empty() {
            tracing::debug!("No expired workspaces found");
            return Ok(());
        }
        tracing::info!(
            "Found {} expired workspace cleanup candidates",
            expired_workspaces.len()
        );
        // The cached capability check also fails on probe errors; only a missing
        // executable permits cleanup without a readable pane snapshot.
        let tmux_missing = !crate::pty::tmux_available()
            && matches!(
                tokio::process::Command::new("tmux")
                    .arg("-V")
                    .output()
                    .await,
                Err(error) if error.kind() == io::ErrorKind::NotFound
            );
        for candidate in &expired_workspaces {
            let workspace_id = candidate.id;
            let workspace = match Workspace::find_by_id(&self.db.pool, workspace_id).await {
                Ok(Some(workspace)) => workspace,
                Ok(None) => {
                    tracing::info!(%workspace_id, reason = "workspace missing", "Skipping expired workspace cleanup");
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%workspace_id, %error, "Skipping expired workspace cleanup: workspace reload failed");
                    continue;
                }
            };
            let skip_reason = if workspace.pinned {
                Some("workspace pinned")
            } else if workspace.worktree_deleted {
                Some("worktree deleted")
            } else {
                None
            };
            if let Some(reason) = skip_reason {
                tracing::info!(%workspace_id, reason, "Skipping expired workspace cleanup");
                continue;
            }
            if expired_workspace_safe_to_delete(
                workspace_id,
                tmux_missing,
                crate::cli_activity::probe_workspace_pane_busy,
            )
            .await
            {
                self.cleanup_workspace(&workspace).await;
            }
        }
        Ok(())
    }

    /// Reap CLI tmux sessions that have outlived their usefulness. This is the
    /// SAFETY NET complementing the immediate kills on delete/archive: it
    /// catches sessions whose workspace was hard-deleted (orphans), whose
    /// worktree was already cleaned, that were archived, or that have been idle
    /// past the TTL. Reopening any live workspace recreates its session and
    /// resumes the conversation from disk, so reaping is non-destructive.
    ///
    /// Kill authority is FRESH tmux state, not the `WorkspaceCliActivity` UI
    /// projection (a lossy 2s `/proc` poll): never reap an attached session; for
    /// non-terminal (archived / idle-TTL) sessions also require a settle grace
    /// since last activity and no running coding agent, so a freshly-resumed
    /// detached turn is spared. A per-session recheck closes the list→kill race.
    async fn reap_idle_cli_sessions(&self) {
        const IDLE_REAP_HOURS: i64 = 24;
        const ACTIVITY_GRACE_SECS: i64 = 60;

        if utils::env::disable_flag_set("DISABLE_CLI_SESSION_REAP") {
            return;
        }
        let sessions = match crate::pty::list_cli_tmux_sessions().await {
            Ok(sessions) => sessions,
            Err(error) => {
                tracing::warn!(
                    error,
                    "Reaper: aborting CLI tmux round because the dual-socket snapshot is incomplete"
                );
                return;
            }
        };
        if sessions.is_empty() {
            return;
        }
        let idle_ttl = IDLE_REAP_HOURS * 3600;
        let mut reaped = 0usize;

        for (workspace_id, attached, idle_secs) in sessions {
            // An attached session is spared unless it has also been completely
            // silent past the TTL. Attachment alone is not evidence of use: a
            // browser tab left open on a workspace holds its attach forever,
            // and while it does neither the session nor its worktree can ever
            // be reclaimed. `idle_secs` comes from tmux `session_activity`,
            // which advances on pane OUTPUT — a live agent, or someone
            // actually typing, keeps it fresh.
            if attached && idle_secs <= idle_ttl {
                continue;
            }
            // Fail CLOSED: a transient DB error must never read as "workspace
            // missing", which would classify a live session as an orphan and
            // kill it. Skip this session for the round on any error.
            let workspace = match Workspace::find_by_id(&self.db.pool, workspace_id).await {
                Ok(ws) => ws,
                Err(e) => {
                    tracing::warn!("Reaper: skipping workspace {workspace_id}; load failed: {e}");
                    continue;
                }
            };
            // Terminal: workspace hard-deleted (no row) or worktree already
            // removed — the session is pure garbage, reaped once detached.
            let terminal = workspace
                .as_ref()
                .map(|w| w.worktree_deleted)
                .unwrap_or(true);
            let reason = if terminal {
                "orphan"
            } else if workspace.as_ref().is_some_and(|w| w.archived) {
                "archived"
            } else if idle_secs > idle_ttl {
                "idle"
            } else {
                continue; // live, recent workspace — leave it alone
            };

            // NEVER kill a pane that is still doing something, whatever the
            // reason says. This guard applies to orphans too: "the worktree is
            // gone" does not mean "the agent stopped", and killing a working
            // agent mid-task was disruptive enough that operators disabled the
            // whole reaper with DISABLE_CLI_SESSION_REAP to stop it.
            //
            // The DB guard below cannot cover this. An interactive CLI agent
            // lives in tmux and is never an `execution_process`, so it is
            // invisible to `has_running_non_dev_server_processes_for_workspace`.
            // Only the pane's own process tree can answer.
            //
            // A busy pane is still reapable once it passes the full idle TTL, so
            // a wedged agent cannot pin a session forever. Unknown fails closed.
            match crate::cli_activity::probe_workspace_pane_busy(workspace_id).await {
                AgentPresence::Alive if idle_secs <= idle_ttl => {
                    tracing::debug!(
                        %workspace_id, reason, idle_secs,
                        "Reaper: pane still running something; leaving it"
                    );
                    continue;
                }
                AgentPresence::Unknown => {
                    tracing::warn!(
                        %workspace_id,
                        "Reaper: could not determine whether the pane is busy; leaving it"
                    );
                    continue;
                }
                AgentPresence::Alive | AgentPresence::Absent | AgentPresence::NoSession => {}
            }

            // Non-terminal sessions get extra protection: a settle grace since
            // last activity, and no running coding agent (this catches a
            // tracked headless executor tied to the same workspace).
            if !terminal {
                if idle_secs < ACTIVITY_GRACE_SECS {
                    continue;
                }
                match ExecutionProcess::has_running_non_dev_server_processes_for_workspace(
                    &self.db.pool,
                    workspace_id,
                )
                .await
                {
                    Ok(true) => continue, // a coding agent is running — leave it
                    Ok(false) => {}
                    Err(e) => {
                        // Fail closed: don't kill if we can't confirm it's idle.
                        tracing::warn!(
                            "Reaper: skipping workspace {workspace_id}; running-process check failed: {e}"
                        );
                        continue;
                    }
                }
            }

            // Pre-kill recheck against fresh tmux state (TOCTOU): make the
            // decision independently for each home. A user may have attached,
            // activity may be fresh, or one socket may now be unreadable.
            let killed = crate::pty::reap_cli_tmux_session_if_inactive(
                workspace_id,
                crate::pty::ReapThresholds {
                    detached_idle_secs: ACTIVITY_GRACE_SECS,
                    // The recheck re-derives attachment from FRESH tmux state,
                    // so an attached home must clear the full TTL again here —
                    // the settle grace that suffices for a detached home would
                    // let a session someone just attached to be killed.
                    attached_idle_secs: Some(idle_ttl),
                },
            )
            .await;
            if killed == 0 {
                continue;
            }
            reaped += killed;
            tracing::info!(
                "Reaped {killed} CLI tmux home(s) for workspace {workspace_id} (reason={reason}, idle_secs={idle_secs})"
            );
        }

        if reaped > 0 {
            tracing::info!("CLI session reaper killed {reaped} home(s)");
        }
    }

    fn spawn_workspace_cleanup(&self) {
        let container = self.clone();
        tokio::spawn(async move {
            container
                .workspace_manager
                .cleanup_orphan_workspaces()
                .await;

            let mut cleanup_interval =
                tokio::time::interval(tokio::time::Duration::from_secs(1800)); // 30 minutes
            loop {
                cleanup_interval.tick().await;
                tracing::info!("Starting periodic workspace cleanup...");
                container
                    .cleanup_expired_workspaces()
                    .await
                    .unwrap_or_else(|e| {
                        tracing::error!("Failed to clean up expired workspaces: {}", e)
                    });
                // Backstop for CLI tmux sessions the explicit delete/archive
                // kills missed (hard-deleted orphans, archived, idle > TTL).
                container.reap_idle_cli_sessions().await;
            }
        });
    }

    /// Record the current HEAD commit for each repository as the "after" state.
    /// Errors are silently ignored since this runs after the main execution completes
    /// and failure should not block process finalization.
    async fn update_after_head_commits(&self, exec_id: Uuid) {
        if let Ok(ctx) = ExecutionProcess::load_context(&self.db.pool, exec_id).await {
            let workspace_root = self.workspace_to_current_dir(&ctx.workspace);
            for repo in &ctx.repos {
                let repo_path = workspace_root.join(&repo.name);
                if let Ok(head) = self.git().get_head_info(&repo_path) {
                    let _ = ExecutionProcessRepoState::update_after_head_commit(
                        &self.db.pool,
                        exec_id,
                        repo.id,
                        &head.oid,
                    )
                    .await;
                }
            }
        }
    }

    /// Get the commit message based on the execution run reason.
    async fn get_commit_message(&self, ctx: &ExecutionContext) -> String {
        match ctx.execution_process.run_reason {
            ExecutionProcessRunReason::CodingAgent => {
                // Try to retrieve the task summary from the coding agent turn
                // otherwise fallback to default message
                match CodingAgentTurn::find_by_execution_process_id(
                    &self.db().pool,
                    ctx.execution_process.id,
                )
                .await
                {
                    Ok(Some(turn)) if turn.summary.is_some() => turn.summary.unwrap(),
                    Ok(_) => {
                        tracing::debug!(
                            "No summary found for execution process {}, using default message",
                            ctx.execution_process.id
                        );
                        format!(
                            "Commit changes from coding agent for workspace {}",
                            ctx.workspace.id
                        )
                    }
                    Err(e) => {
                        tracing::debug!(
                            "Failed to retrieve summary for execution process {}: {}",
                            ctx.execution_process.id,
                            e
                        );
                        format!(
                            "Commit changes from coding agent for workspace {}",
                            ctx.workspace.id
                        )
                    }
                }
            }
            ExecutionProcessRunReason::CleanupScript => {
                format!("Cleanup script changes for workspace {}", ctx.workspace.id)
            }
            _ => format!(
                "Changes from execution process {}",
                ctx.execution_process.id
            ),
        }
    }

    /// Check which repos have uncommitted changes. Fails if any repo is inaccessible.
    fn check_repos_for_changes(
        &self,
        workspace_root: &Path,
        repos: &[Repo],
    ) -> Result<Vec<(Repo, PathBuf)>, ContainerError> {
        let git = GitService::new();
        let mut repos_with_changes = Vec::new();

        for repo in repos {
            let worktree_path = workspace_root.join(&repo.name);

            match git.get_worktree_status(&worktree_path) {
                Ok(ws) if !ws.entries.is_empty() => {
                    repos_with_changes.push((repo.clone(), worktree_path));
                }
                Ok(_) => {
                    tracing::debug!("No changes in repo '{}'", repo.name);
                }
                Err(e) => {
                    return Err(ContainerError::Other(anyhow!(
                        "Pre-flight check failed for repo '{}': {}",
                        repo.name,
                        e
                    )));
                }
            }
        }

        Ok(repos_with_changes)
    }

    async fn has_commits_from_execution(
        &self,
        ctx: &ExecutionContext,
    ) -> Result<bool, ContainerError> {
        let workspace_root = self.workspace_to_current_dir(&ctx.workspace);

        let repo_states = ExecutionProcessRepoState::find_by_execution_process_id(
            &self.db.pool,
            ctx.execution_process.id,
        )
        .await?;

        for repo in &ctx.repos {
            let repo_path = workspace_root.join(&repo.name);
            let current_head = self.git().get_head_info(&repo_path).ok().map(|h| h.oid);

            let before_head = repo_states
                .iter()
                .find(|s| s.repo_id == repo.id)
                .and_then(|s| s.before_head_commit.clone());

            if current_head != before_head {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Commit changes to each repo. Logs failures but continues with other repos.
    fn commit_repos(&self, repos_with_changes: Vec<(Repo, PathBuf)>, message: &str) -> bool {
        let mut any_committed = false;

        for (repo, worktree_path) in repos_with_changes {
            tracing::debug!(
                "Committing changes for repo '{}' at {:?}",
                repo.name,
                &worktree_path
            );

            match self.git().commit(&worktree_path, message) {
                Ok(true) => {
                    any_committed = true;
                    tracing::info!("Committed changes in repo '{}'", repo.name);
                }
                Ok(false) => {
                    tracing::warn!("No changes committed in repo '{}' (unexpected)", repo.name);
                }
                Err(e) => {
                    tracing::warn!("Failed to commit in repo '{}': {}", repo.name, e);
                }
            }
        }

        any_committed
    }

    async fn cleanup_failed_start(
        &self,
        id: Uuid,
        mut tracked: TrackedChild,
        start: ContainerError,
        startup: Option<PendingStart>,
    ) -> ContainerError {
        #[cfg(not(target_os = "linux"))]
        let _ = startup;
        if tracked.is_guarded() {
            if let Err(cleanup) = tracked.reap_guarded().await {
                #[cfg(target_os = "linux")]
                let retry = tracked.cleanup_timed_out;
                self.add_child_to_store(id, tracked).await;
                #[cfg(target_os = "linux")]
                if retry {
                    let monitor = self.spawn_exit_monitor(&id, None, startup);
                    self.add_exit_monitor_handle(id, monitor).await;
                }
                return ContainerError::GuardedStartCleanupFailed {
                    start: Box::new(start),
                    cleanup,
                };
            }
        } else if let Err(error) = command::kill_process_group(&mut tracked.spawned.child).await {
            return error;
        }
        start
    }

    /// Spawn a background task that polls the child process for completion and
    /// cleans up the execution entry when it exits.
    fn spawn_exit_monitor(
        &self,
        exec_id: &Uuid,
        exit_signal: Option<ExecutorExitSignal>,
        startup: Option<PendingStart>,
    ) -> JoinHandle<()> {
        let exec_id = *exec_id;
        let child_store = self.child_store.clone();
        let msg_stores = self.msg_stores.clone();
        let db = self.db.clone();
        let config = self.config.clone();
        let container = self.clone();
        let analytics = self.analytics.clone();

        tokio::spawn(async move {
            if let Some(startup) = &startup {
                startup.done.cancelled().await;
            }
            if container.get_child_from_store(&exec_id).await.is_none() {
                return;
            }
            let start_cancelled = async {
                if let Some(startup) = &startup {
                    startup.cancel.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let mut process_exit_rx = container.spawn_os_exit_watcher(exec_id);
            let mut exit_signal_future = exit_signal
                .map(|rx| rx.boxed()) // wait for result
                .unwrap_or_else(|| std::future::pending().boxed()); // no signal, stall forever

            // Wait for process exit, an executor exit signal, or startup cancellation.
            let exit = tokio::select! {
                biased;
                _ = start_cancelled => None,
                // Exit signal with result.
                // Some coding agent processes do not automatically exit after processing the user request; instead the executor
                // signals when processing has finished to gracefully kill the process.
                exit_result = &mut exit_signal_future => {
                    // Executor signaled completion: kill group and use the provided result
                    if let Some(child_lock) = child_store.read().await.get(&exec_id).cloned() {
                        let mut child = child_lock.write().await ;
                        if let Err(err) = command::kill_process_group(&mut child.spawned.child).await {
                            tracing::error!("Failed to kill process group after exit signal: {} {}", exec_id, err);
                        }
                    }

                    // Map the exit result to appropriate exit status
                    Some(match exit_result {
                        Ok(ExecutorExitResult::Success) => Ok(success_exit_status()),
                        Ok(ExecutorExitResult::Failure) => Ok(failure_exit_status()),
                        Err(_) => Ok(success_exit_status()), // Channel closed, assume success
                    })
                }
                // Process exit
                exit_status_result = &mut process_exit_rx => {
                    Some(exit_status_result.unwrap_or_else(|e| Err(io::Error::other(e))))
                }
            };

            let cancelled_startup = exit.is_none();
            let completion = match exit {
                Some(Ok(exit_status)) => {
                    let code = exit_status.code().unwrap_or(-1) as i64;
                    let status = if exit_status.success() {
                        ExecutionProcessStatus::Completed
                    } else {
                        ExecutionProcessStatus::Failed
                    };
                    (Some(code), status)
                }
                Some(Err(_)) => (None, ExecutionProcessStatus::Failed),
                None => (None, ExecutionProcessStatus::Killed),
            };

            // Serialize guarded completion with stop_execution through the completion write.
            let child = container.get_child_from_store(&exec_id).await;
            let mut tracked = match &child {
                Some(child) => Some(child.write().await),
                None => None,
            };
            if cancelled_startup {
                if !tracked.as_ref().is_some_and(|child| child.is_guarded()) {
                    drop(tracked);
                    // Stop must not join this monitor from inside itself.
                    drop(container.take_exit_monitor_handle(&exec_id).await);
                    if let Err(error) = container
                        .stop_started_execution(exec_id, ExecutionProcessStatus::Killed)
                        .await
                    {
                        tracing::error!(%exec_id, %error, "Failed to stop cancelled executor");
                    }
                    return;
                }
                if let Some(cancel) = container.take_cancellation_token(&exec_id).await {
                    cancel.cancel();
                }
            }
            let (exit_code, status) = if let Some(tracked_child) = &mut tracked
                && let Err(error) = tracked_child.reap_guarded().await
            {
                let message = format!("Guarded Claude process group could not be reaped: {error}");
                tracing::error!(%exec_id, %message);
                if let Some(store) = msg_stores.read().await.get(&exec_id).cloned() {
                    store.push(LogMsg::Stderr(message));
                }
                #[cfg(not(target_os = "linux"))]
                {
                    return;
                }
                #[cfg(target_os = "linux")]
                {
                    if !tracked_child.cleanup_timed_out {
                        return;
                    }
                    let Some(child) = &child else { return };
                    drop(tracked);
                    let Some(reaped) =
                        TrackedChild::wait_for_reaped_group_exit(child, &container.shutdown).await
                    else {
                        return;
                    };
                    tracked = Some(reaped);
                    (None, ExecutionProcessStatus::Failed)
                }
            } else {
                completion
            };
            if !ExecutionProcess::was_stopped(&db.pool, exec_id).await
                && let Err(e) =
                    ExecutionProcess::update_completion(&db.pool, exec_id, status, exit_code).await
            {
                tracing::error!("Failed to update execution process completion: {}", e);
            }
            drop(tracked);

            if let Ok(ctx) = ExecutionProcess::load_context(&db.pool, exec_id).await {
                // Update executor session summary if available
                if let Err(e) = container.update_executor_session_summary(&exec_id).await {
                    tracing::warn!("Failed to update executor session summary: {}", e);
                }

                let success = matches!(
                    ctx.execution_process.status,
                    ExecutionProcessStatus::Completed
                ) && exit_code == Some(0);

                let cleanup_done = matches!(
                    ctx.execution_process.run_reason,
                    ExecutionProcessRunReason::CleanupScript
                ) && !matches!(
                    ctx.execution_process.status,
                    ExecutionProcessStatus::Running
                );

                let mut skipped_cleanup = false;

                if success || cleanup_done {
                    // Commit changes (if any) and get feedback about whether changes were made
                    let changes_committed = match container.try_commit_changes(&ctx).await {
                        Ok(committed) => committed,
                        Err(e) => {
                            tracing::error!("Failed to commit changes after execution: {}", e);
                            // Treat commit failures as if changes were made to be safe
                            true
                        }
                    };

                    let should_start_next = if matches!(
                        ctx.execution_process.run_reason,
                        ExecutionProcessRunReason::CodingAgent
                    ) {
                        // Check if agent made commits OR if we just committed uncommitted changes
                        changes_committed
                            || container
                                .has_commits_from_execution(&ctx)
                                .await
                                .unwrap_or(false)
                    } else {
                        true
                    };

                    if should_start_next {
                        // If the process exited successfully, start the next action
                        if let Err(e) = container.try_start_next_action(&ctx).await {
                            tracing::error!("Failed to start next action after completion: {}", e);
                        }
                    } else {
                        tracing::info!(
                            "Skipping cleanup script for workspace {} - no changes made by coding agent",
                            ctx.workspace.id
                        );
                        skipped_cleanup = true;
                    }
                }

                // The completion hook is invoked exactly once for every
                // process. It self-guards chained actions, while setup
                // completion remains eligible to release a queue only when no
                // coding-agent writer was started next.
                let should_finalize = skipped_cleanup || container.should_finalize(&ctx);
                let releases_collaboration_writer = should_finalize
                    || matches!(
                        ctx.execution_process.run_reason,
                        ExecutionProcessRunReason::SetupScript
                    );
                let started_queued_follow_up = match container.cli_collab.get() {
                    Some(cli_collab) => match cli_collab
                        .on_executor_finished(
                            ctx.session.id,
                            ctx.execution_process.status.clone(),
                            releases_collaboration_writer,
                        )
                        .await
                    {
                        Ok(started) => started,
                        Err(error) => {
                            tracing::error!(
                                ?error,
                                session_id = %ctx.session.id,
                                "CLI collaboration finish hook failed closed"
                            );
                            false
                        }
                    },
                    None => false,
                };

                // A no-change coding turn bypasses its configured cleanup action,
                // but it still finalizes like the normal final action in the chain.
                if should_finalize {
                    let has_chained_follow_up = ctx
                        .execution_process
                        .executor_action()
                        .ok()
                        .and_then(|action| action.next_action())
                        .is_some();
                    if !started_queued_follow_up {
                        container.finalize_task(&ctx).await;
                    }

                    let should_mark_turn_unseen = matches!(
                        ctx.execution_process.run_reason,
                        ExecutionProcessRunReason::CodingAgent
                    ) && !skipped_cleanup
                        && !has_chained_follow_up
                        && !started_queued_follow_up;

                    if should_mark_turn_unseen
                        && let Err(e) = CodingAgentTurn::mark_unseen_by_execution_process_id(
                            &db.pool,
                            ctx.execution_process.id,
                        )
                        .await
                    {
                        tracing::warn!(
                            "Failed to mark coding agent turn unseen for execution {}: {}",
                            ctx.execution_process.id,
                            e
                        );
                    }
                }

                // Fire analytics event when CodingAgent execution has finished
                if config.read().await.analytics_enabled
                    && matches!(
                        &ctx.execution_process.run_reason,
                        ExecutionProcessRunReason::CodingAgent
                    )
                    && let Some(analytics) = &analytics
                {
                    analytics.analytics_service.track_event(&analytics.user_id, "task_attempt_finished", Some(json!({
                        "workspace_id": ctx.workspace.id.to_string(),
                        "session_id": ctx.session.id.to_string(),
                        "execution_success": matches!(ctx.execution_process.status, ExecutionProcessStatus::Completed),
                        "exit_code": ctx.execution_process.exit_code,
                    })));
                }

                // Sync workspace to remote after CodingAgent execution
                if matches!(
                    &ctx.execution_process.run_reason,
                    ExecutionProcessRunReason::CodingAgent
                ) && let Some(client) = &container.remote_client
                {
                    let stats = diff_stream::compute_diff_stats(
                        &container.db.pool,
                        &container.git,
                        &ctx.workspace,
                    )
                    .await;
                    let workspace_name =
                        Workspace::find_by_id_with_status(&container.db.pool, ctx.workspace.id)
                            .await
                            .ok()
                            .flatten()
                            .and_then(|ws| ws.workspace.name);
                    let client = client.clone();
                    let workspace_id = ctx.workspace.id;
                    let archived = ctx.workspace.archived;
                    tokio::spawn(async move {
                        remote_sync::sync_workspace_to_remote(
                            &client,
                            workspace_id,
                            workspace_name.map(Some),
                            Some(archived),
                            stats.as_ref(),
                        )
                        .await;
                    });
                }
            }

            // Now that commit/next-action/finalization steps for this process are complete,
            // capture the HEAD OID as the definitive "after" state (best-effort).
            container.update_after_head_commits(exec_id).await;

            // Wait for DB persistence to complete before cleaning up MsgStore
            let db_stream_handle = container.take_db_stream_handle(&exec_id).await;
            if let Some(msg_arc) = msg_stores.write().await.remove(&exec_id) {
                msg_arc.push_finished();
            }
            if let Some(handle) = db_stream_handle {
                let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
            }

            // SIGKILL any orphaned children (e.g. MCP servers) still in the
            // process group. The executor itself is already done — either it
            // exited naturally or was killed in the exit-signal branch above.
            if let Some(child_lock) = child_store.read().await.get(&exec_id).cloned() {
                let mut child = child_lock.write().await;
                if !child.is_guarded() {
                    let _ = child.spawned.child.start_kill();
                }
            }
            child_store.write().await.remove(&exec_id);
        })
    }

    fn spawn_os_exit_watcher(
        &self,
        exec_id: Uuid,
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<std::process::ExitStatus>> {
        let (tx, rx) = tokio::sync::oneshot::channel::<std::io::Result<std::process::ExitStatus>>();
        let child_store = self.child_store.clone();
        tokio::spawn(async move {
            loop {
                let child_lock = {
                    let map = child_store.read().await;
                    map.get(&exec_id).cloned()
                };
                if let Some(child_lock) = child_lock {
                    let mut child_handler = child_lock.write().await;
                    #[cfg(target_os = "linux")]
                    let status = if child_handler.reaped || child_handler.cleanup_timed_out {
                        Ok(Some(failure_exit_status()))
                    } else if child_handler.is_guarded() {
                        utils::process::process_exit_status(&child_handler.spawned.child)
                    } else {
                        child_handler.spawned.child.try_wait()
                    };
                    #[cfg(not(target_os = "linux"))]
                    let status = child_handler.spawned.child.try_wait();
                    match status {
                        Ok(Some(status)) => {
                            let _ = tx.send(Ok(status));
                            break;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            break;
                        }
                    }
                } else {
                    let _ = tx.send(Err(io::Error::other(format!(
                        "Child handle missing for {exec_id}"
                    ))));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
        rx
    }

    fn dir_name_from_workspace(workspace_id: &Uuid, task_title: &str) -> String {
        let task_title_id = git_branch_id(task_title);
        format!("{}-{}", short_uuid(workspace_id), task_title_id)
    }

    async fn track_child_msgs_in_store(
        &self,
        id: Uuid,
        child: &mut AsyncGroupChild,
    ) -> Result<(), ContainerError> {
        let store = self
            .get_msg_store_by_id(&id)
            .await
            .ok_or_else(|| ContainerError::Other(anyhow!("MsgStore not found for execution")))?;
        let out = child.inner().stdout.take().expect("no stdout");
        let err = child.inner().stderr.take().expect("no stderr");

        // Map stdout bytes -> LogMsg::Stdout
        let out = ReaderStream::new(out)
            .map_ok(|chunk| LogMsg::Stdout(String::from_utf8_lossy(&chunk).into_owned()));

        // Map stderr bytes -> LogMsg::Stderr
        let err = ReaderStream::new(err)
            .map_ok(|chunk| LogMsg::Stderr(String::from_utf8_lossy(&chunk).into_owned()));

        // If you have a JSON Patch source, map it to LogMsg::JsonPatch too, then select all three.

        // Merge and forward into the store
        let merged = select(out, err); // Stream<Item = Result<LogMsg, io::Error>>
        store.clone().spawn_forwarder(merged);
        Ok(())
    }

    /// Create a live diff log stream for ongoing attempts for WebSocket
    /// Returns a stream that owns the filesystem watcher - when dropped, watcher is cleaned up
    async fn create_live_diff_stream(
        &self,
        args: diff_stream::DiffStreamArgs,
    ) -> Result<DiffStreamHandle, ContainerError> {
        diff_stream::create(args)
            .await
            .map_err(|e| ContainerError::Other(anyhow!("{e}")))
    }

    /// Extract the last assistant message from the MsgStore history
    fn extract_last_assistant_message(&self, exec_id: &Uuid) -> Option<String> {
        // Get the MsgStore for this execution
        let msg_stores = self.msg_stores.try_read().ok()?;
        let msg_store = msg_stores.get(exec_id)?;

        // Get the history and scan in reverse for the last assistant message
        let history = msg_store.get_history();

        for msg in history.iter().rev() {
            if let LogMsg::JsonPatch(patch) = msg {
                // Try to extract a NormalizedEntry from the patch
                if let Some((_, entry)) = extract_normalized_entry_from_patch(patch)
                    && matches!(entry.entry_type, NormalizedEntryType::AssistantMessage)
                {
                    let content = entry.content.trim();
                    if !content.is_empty() {
                        const MAX_SUMMARY_LENGTH: usize = 4096;
                        if content.len() > MAX_SUMMARY_LENGTH {
                            let truncated = truncate_to_char_boundary(content, MAX_SUMMARY_LENGTH);
                            return Some(format!("{truncated}..."));
                        }
                        return Some(content.to_string());
                    }
                }
            }
        }

        None
    }

    /// Update the coding agent turn summary with the final assistant message
    async fn update_executor_session_summary(&self, exec_id: &Uuid) -> Result<(), anyhow::Error> {
        // Check if there's a coding agent turn for this execution process
        let turn = CodingAgentTurn::find_by_execution_process_id(&self.db.pool, *exec_id).await?;

        if let Some(turn) = turn {
            // Only update if summary is not already set
            if turn.summary.is_none() {
                if let Some(summary) = self.extract_last_assistant_message(exec_id) {
                    CodingAgentTurn::update_summary(&self.db.pool, *exec_id, &summary).await?;
                } else {
                    tracing::debug!("No assistant message found for execution {}", exec_id);
                }
            }
        }

        Ok(())
    }

    /// Copy project files and workspace attachments to the workspace.
    /// Skips files that already exist (fast no-op if all exist).
    async fn copy_files_and_images(
        &self,
        workspace_dir: &Path,
        workspace: &Workspace,
    ) -> Result<(), ContainerError> {
        let repos = WorkspaceRepo::find_repos_with_copy_files(&self.db.pool, workspace.id).await?;

        for repo in &repos {
            if let Some(copy_files) = &repo.copy_files
                && !copy_files.trim().is_empty()
            {
                let worktree_path = workspace_dir.join(&repo.name);
                self.copy_project_files(&repo.path, &worktree_path, copy_files)
                    .await
                    .unwrap_or_else(|e| {
                        tracing::warn!(
                            "Failed to copy project files for repo '{}': {}",
                            repo.name,
                            e
                        );
                    });
            }
        }

        let agent_working_dir = Session::find_latest_by_workspace_id(&self.db.pool, workspace.id)
            .await?
            .and_then(|session| session.agent_working_dir);

        if let Err(e) = self
            .file_service
            .copy_files_by_workspace_to_worktree(
                workspace_dir,
                workspace.id,
                agent_working_dir.as_deref(),
            )
            .await
        {
            tracing::warn!("Failed to copy workspace files to workspace: {}", e);
        }

        Ok(())
    }

    /// Markers that identify the managed hygiene block and prevent duplicates.
    const HYGIENE_MARKER: &'static str = "<!-- bettercoding:workspace-hygiene -->";
    const HYGIENE_END: &'static str = "<!-- /bettercoding:workspace-hygiene -->\n";

    /// Directory agents are told to keep scratch work in. It sits at the
    /// workspace root, next to the repo checkouts rather than inside one, so
    /// nothing written there can dirty `git status` or reach a commit — and
    /// `cleanup_workspace` removes it with the rest of the workspace.
    const SCRATCH_DIR: &'static str = ".scratch";

    /// Exact legacy text is the only unbounded block eligible for migration.
    fn legacy_workspace_hygiene_block() -> String {
        format!(
            "{marker}\n\
             ## Workspace file hygiene\n\n\
             This directory is a disposable workspace. It is deleted whole when the \
             workspace is cleaned up, and nothing outside it is ever deleted.\n\n\
             - Keep every file you create inside this directory.\n\
             - Put scratch work in `{scratch}/`: plans, notes, logs, reports, downloads, \
             screenshots, one-off scripts, analysis output. It sits outside every repo \
             checkout, so it never appears in `git status` and never lands in a commit.\n\
             - Do not write outside this directory. Files left in `/tmp`, `/var/tmp`, \
             `$HOME`, `$HOME/.cache` or any parent of this directory survive cleanup as \
             orphans nobody finds again. If a tool needs a temp path, point it at \
             `{scratch}/`.\n\
             - Do not park scratch files in a repo checkout. A repo directory is for the \
             changes the task actually asks for.\n\
             - Create any extra git worktree inside this directory too, not beside it.\n",
            marker = Self::HYGIENE_MARKER,
            scratch = Self::SCRATCH_DIR,
        )
    }

    fn previous_workspace_hygiene_block(short_tmp: Option<&Path>) -> String {
        let mut block = Self::legacy_workspace_hygiene_block()
            .replace("and nothing outside it is ever deleted.", "and its managed short temporary directory is deleted with the workspace.")
            .replace("- Keep every file you create inside this directory.", "- Keep files inside this directory, except for the managed short temporary directory below.")
            .replace("- Do not write outside this directory.", "- Use only the managed short temporary directory as an outside-workspace exception.");
        let location = short_tmp
            .map(|path| format!("`{}`", path.display()))
            .unwrap_or_else(|| "the path in `BC_SHORT_TMP`".to_string());
        block.push_str(&format!("- Use {location} (`BC_SHORT_TMP`) when a tool needs a short temporary path. This private directory is deleted with the workspace. Keep `TMPDIR` unchanged.\n"));
        block.push_str(Self::HYGIENE_END);
        block
    }

    fn workspace_hygiene_block(short_tmp: Option<&Path>) -> String {
        let mut block = Self::previous_workspace_hygiene_block(short_tmp)
            .replacen("- Keep files inside this directory, except for the managed short temporary directory below.", "- Keep files inside this directory, except for the managed short temporary directory and the plugin state directory below.", 1)
            .replacen("- Use only the managed short temporary directory as an outside-workspace exception.", "- Use only the managed short temporary directory and the plugin state directory as outside-workspace exceptions.", 1);
        block.insert_str(
            block.len() - Self::HYGIENE_END.len(),
            "- A plugin may keep its own state under `${XDG_STATE_HOME:-$HOME/.local/state}/<plugin>/`. Write there only through that plugin's documented route.\n",
        );
        block
    }

    /// Create workspace-level CLAUDE.md and AGENTS.md files: `@import` lines for
    /// each repo's own config file, plus the workspace hygiene block that keeps
    /// agent-created files inside the workspace.
    ///
    /// Both files live at the workspace root, above every repo checkout, which
    /// is where each agent picks up parent-directory project instructions from.
    /// An existing file is appended to rather than replaced, so a file the user
    /// (or a prior run) edited keeps its content and still gains the block.
    async fn create_workspace_config_files(
        workspace_dir: &Path,
        repos: &[Repo],
        short_tmp: Option<&Path>,
        create_missing: bool,
    ) -> Result<(), ContainerError> {
        Self::create_workspace_config_files_with_reservation(
            workspace_dir,
            repos,
            short_tmp,
            create_missing,
            Self::reserve_workspace_config_space,
        )
        .await
    }

    async fn create_workspace_config_files_with_reservation(
        workspace_dir: &Path,
        repos: &[Repo],
        short_tmp: Option<&Path>,
        create_missing: bool,
        reserve: impl Fn(&std::fs::File, usize) -> std::io::Result<()>,
    ) -> Result<(), ContainerError> {
        const CONFIG_FILES: [&str; 2] = ["CLAUDE.md", "AGENTS.md"];

        if create_missing
            && let Err(e) = tokio::fs::create_dir_all(workspace_dir.join(Self::SCRATCH_DIR)).await
        {
            tracing::warn!("Failed to create workspace scratch directory: {}", e);
        }

        let hygiene = Self::workspace_hygiene_block(short_tmp);
        let migratable = [
            Self::previous_workspace_hygiene_block(short_tmp),
            Self::legacy_workspace_hygiene_block(),
        ];

        for config_file in CONFIG_FILES {
            let workspace_config_path = workspace_dir.join(config_file);

            use std::io::Read;
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
                options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            }
            let mut file = match options.open(&workspace_config_path) {
                Ok(file) if file.metadata()?.is_file() => file,
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && create_missing => {
                    options.create_new(true).open(&workspace_config_path)?
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(path = %workspace_config_path.display(), %error, "Refusing unsafe workspace instruction file");
                    continue;
                }
            };
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
                if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    continue;
                }
            }
            let mut existing = String::new();
            if let Err(error) = file.read_to_string(&mut existing) {
                tracing::warn!(path = %workspace_config_path.display(), %error, "Cannot read workspace instruction file");
                continue;
            }

            let content = if existing.contains(Self::HYGIENE_MARKER) {
                let migratable = if existing.contains(Self::HYGIENE_END.trim_end()) {
                    &migratable[..1]
                } else {
                    &migratable[..]
                };
                let Some((before, after)) = migratable
                    .iter()
                    .find_map(|block| existing.split_once(block.as_str()))
                else {
                    continue;
                };
                // Preserve every byte outside the exact application-owned text.
                format!("{before}{hygiene}{after}")
            } else {
                let mut sections = Vec::new();
                if existing.is_empty() {
                    let mut import_lines = Vec::new();
                    for repo in repos {
                        let repo_config_path = workspace_dir.join(&repo.name).join(config_file);
                        if repo_config_path.exists() {
                            import_lines.push(format!("@{}/{}", repo.name, config_file));
                        }
                    }
                    if !import_lines.is_empty() {
                        sections.push(import_lines.join("\n"));
                    }
                } else {
                    sections.push(existing);
                }
                sections.push(hygiene.clone());
                sections.join("\n\n")
            };

            Self::write_workspace_config(&mut file, &workspace_config_path, &content, &reserve)?;
        }

        Ok(())
    }

    fn write_workspace_config(
        file: &mut std::fs::File,
        path: &Path,
        content: &str,
        reserve: impl FnOnce(&std::fs::File, usize) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        use std::io::{Seek, Write};

        if let Err(error) = reserve(file, content.len()) {
            #[cfg(target_os = "linux")]
            let unsupported = matches!(error.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOSYS));
            #[cfg(not(target_os = "linux"))]
            let unsupported = false;
            if !unsupported {
                tracing::warn!(path = %path.display(), %error, "Cannot reserve space for workspace instruction file");
                return Ok(());
            }
        }
        file.rewind()?;
        file.write_all(content.as_bytes())?;
        file.set_len(content.len() as u64)?;
        tracing::info!(path = %path.display(), "Wrote workspace instruction file");
        Ok(())
    }

    // shortcut: space is reserved on Linux only; add a platform reservation if a macOS or Windows host runs the start-up rewrite.
    fn reserve_workspace_config_space(file: &std::fs::File, len: usize) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;

            let len = libc::off_t::try_from(len).map_err(std::io::Error::other)?;
            // SAFETY: The open file owns the descriptor for the duration of the call.
            let result =
                unsafe { libc::fallocate(file.as_raw_fd(), libc::FALLOC_FL_KEEP_SIZE, 0, len) };
            if result != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (file, len);
        Ok(())
    }

    async fn stop_started_execution(
        &self,
        id: Uuid,
        status: ExecutionProcessStatus,
    ) -> Result<(), ContainerError> {
        let Some(child) = self.get_child_from_store(&id).await else {
            if status == ExecutionProcessStatus::Killed
                && ExecutionProcess::find_by_id(&self.db.pool, id)
                    .await?
                    .is_some_and(|process| process.status == ExecutionProcessStatus::Killed)
            {
                return Ok(());
            }
            return Err(ContainerError::Other(anyhow!(
                "Child process not found for execution"
            )));
        };
        let exit_code = (status == ExecutionProcessStatus::Completed).then_some(0);
        let guarded = {
            let mut child = child.write().await;
            let guarded = child.is_guarded();
            #[cfg(target_os = "linux")]
            if child.cleanup_timed_out && child.reaped {
                return Ok(());
            }
            if guarded {
                if let Some(cancel) = self.take_cancellation_token(&id).await {
                    cancel.cancel();
                }
                child
                    .reap_guarded()
                    .await
                    .map_err(ContainerError::KillFailed)?;
            }
            ExecutionProcess::update_completion(&self.db.pool, id, status, exit_code).await?;
            guarded
        };

        if let Some(cancel) = self.take_cancellation_token(&id).await {
            cancel.cancel();
            if let Some(monitor) = self.take_exit_monitor_handle(&id).await {
                match tokio::time::timeout(Duration::from_secs(5), monitor).await {
                    Ok(_) => tracing::debug!(%id, "Process exited gracefully"),
                    Err(_) => tracing::debug!(%id, "Graceful shutdown timed out, force killing"),
                }
            }
        }
        if !guarded {
            let mut child = child.write().await;
            command::kill_process_group(&mut child.spawned.child).await?;
        }
        self.remove_child_from_store(&id).await;
        let stream = self.take_db_stream_handle(&id).await;
        if let Some(msg) = self.msg_stores.write().await.remove(&id) {
            msg.push_finished();
        }
        if let Some(stream) = stream {
            let _ = tokio::time::timeout(Duration::from_secs(5), stream).await;
        }
        self.update_after_head_commits(id).await;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_execution_cancellable(
        &self,
        workspace: &Workspace,
        session: &Session,
        executor_action: &ExecutorAction,
        run_reason: &ExecutionProcessRunReason,
        cancel: CancellationToken,
        spawn_notice: Option<watch::Sender<Option<Uuid>>>,
        prepared: Option<PreparedLaunch>,
    ) -> Result<ExecutionProcess, ContainerError> {
        let id = Uuid::new_v4();
        let pending = PendingStart {
            cancel: cancel.child_token(),
            done: CancellationToken::new(),
            spawn_notice,
            prepared: prepared.map(|launch| Arc::new(tokio::sync::Mutex::new(Some(launch)))),
        };
        self.pending_starts
            .write()
            .await
            .insert(id, pending.clone());
        let cancel_on_drop = pending.cancel.clone().drop_guard();
        let container = self.clone();
        let (workspace, session, action, reason) = (
            workspace.clone(),
            session.clone(),
            executor_action.clone(),
            run_reason.clone(),
        );
        let result = tokio::spawn(async move {
            let _done = pending.done.drop_guard();
            let result = container
                .start_execution_with_id(&workspace, &session, &action, &reason, id)
                .await;
            let mut starts = container.pending_starts.write().await;
            starts.remove(&id);
            if result.is_ok() && pending.cancel.is_cancelled() {
                return Err(executors::executors::ExecutorError::StartCancelled.into());
            }
            result
        })
        .await
        .map_err(|error| ContainerError::Other(error.into()))?;
        cancel_on_drop.disarm();
        result
    }

    async fn execution_env(
        &self,
        workspace: &Workspace,
        current_dir: &Path,
    ) -> Result<ExecutionEnv, ContainerError> {
        let repos = WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace.id).await?;
        let config = self.config.read().await;
        let mut env = ExecutionEnv::new(
            RepoContext::new(
                current_dir.to_path_buf(),
                repos.into_iter().map(|repo| repo.name).collect(),
            ),
            config.commit_reminder_enabled,
            config
                .commit_reminder_prompt
                .clone()
                .unwrap_or_else(|| DEFAULT_COMMIT_REMINDER_PROMPT.to_string()),
        );
        env.insert("BC_WORKSPACE_ID", workspace.id.to_string());
        env.insert("BC_WORKSPACE_BRANCH", &workspace.branch);
        #[cfg(unix)]
        Self::set_short_tmp_env(&mut env, Path::new("/tmp"), workspace.id);
        Ok(env)
    }

    #[cfg(target_os = "linux")]
    async fn claude_inventory_hint(
        &self,
        native_id: &str,
    ) -> Result<Option<PathBuf>, ContainerError> {
        use db::models::cli_native_file::CliNativeFile;
        use executors::executors::ExecutorError;

        let rows = CliNativeFile::list_latest_by_sid(&self.db.pool, native_id).await?;
        match rows.as_slice() {
            [] => Ok(None),
            [row] => Ok(Some(Path::new(&row.dir_path).join(&row.file_name))),
            _ => Err(ExecutorError::ClaudeTranscriptRestore(
                "multiple inventory paths for the conversation".into(),
            )
            .into()),
        }
    }

    async fn validate_retry_executor(
        &self,
        session: &Session,
        executor: BaseCodingAgent,
    ) -> Result<(), ContainerError> {
        let expected =
            ExecutionProcess::latest_executor_profile_for_session(&self.db.pool, session.id)
                .await?
                .map(|profile| profile.executor.to_string())
                .or_else(|| session.executor.clone());
        let actual = executor.to_string();
        if let Some(expected) = expected
            && expected != actual
        {
            return Err(SessionError::ExecutorMismatch { expected, actual }.into());
        }
        Ok(())
    }

    /// Start a follow-up execution from a queued message
    async fn start_queued_follow_up(
        &self,
        workspace: &Workspace,
        session: &Session,
        queued_data: &DraftFollowUpData,
        reset_to_message_id: Option<String>,
        cancel: CancellationToken,
        spawn_notice: watch::Sender<Option<Uuid>>,
    ) -> Result<ExecutionProcess, ContainerError> {
        let executor = queued_data.executor_config.executor;
        self.validate_retry_executor(session, executor).await?;
        if session.executor.is_none() {
            Session::update_executor(&self.db.pool, session.id, &executor.to_string()).await?;
        }

        let mut queued_data = queued_data.clone();
        let latest_session_info = if executor.requires_verified_cli_identity() {
            match ExecutionProcess::antigravity_continuation(&self.db.pool, session.id).await? {
                AntigravityContinuation::FirstTurn => None,
                AntigravityContinuation::Verified { id, model } => {
                    queued_data.executor_config.model_id = Some(model);
                    Some(CodingAgentResumeInfo {
                        session_id: id,
                        message_id: None,
                    })
                }
                AntigravityContinuation::Unverified
                | AntigravityContinuation::PendingCliFirstTurn => {
                    return Err(executors::executors::ExecutorError::FollowUpNotSupported(
                        executors::executors::antigravity::UNVERIFIED_CONVERSATION.into(),
                    )
                    .into());
                }
            }
        } else {
            CodingAgentTurn::find_latest_session_info(&self.db.pool, session.id).await?
        };

        let repos = WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace.id).await?;
        let cleanup_action = self.cleanup_actions_for_repos(&repos);

        let working_dir = session
            .agent_working_dir
            .as_ref()
            .filter(|dir| !dir.is_empty())
            .cloned();

        let action_type = queued_action_type(
            &queued_data,
            latest_session_info,
            working_dir,
            reset_to_message_id,
        );

        let action = ExecutorAction::new(action_type, cleanup_action.map(Box::new));

        self.start_execution_cancellable(
            workspace,
            session,
            &action,
            &ExecutionProcessRunReason::CodingAgent,
            cancel,
            Some(spawn_notice),
            None,
        )
        .await
    }
}

#[async_trait]
impl CliExecutorDispatcher for LocalContainerService {
    async fn dispatch(
        &self,
        session: &Session,
        prompt: &str,
        executor_config: &executors::profile::ExecutorConfig,
        retry: Option<&RetryDispatchContext>,
    ) -> anyhow::Result<ExecutionProcess> {
        self.dispatch_cancellable(
            session,
            prompt,
            executor_config,
            retry,
            CancellationToken::new(),
            watch::channel(None).0,
        )
        .await
    }

    async fn prepare_retry(
        &self,
        session: &Session,
        prompt: &str,
        executor_config: &executors::profile::ExecutorConfig,
        retry: &RetryDispatchContext,
        cancel: CancellationToken,
    ) -> anyhow::Result<Option<PreparedRetry>> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (session, prompt, executor_config, retry, cancel);
            Ok(None)
        }
        #[cfg(target_os = "linux")]
        {
            use executors::{
                executors::{CodingAgent, ExecutorError},
                profile::ExecutorConfigs,
            };

            if !needs_retry_preflight(executor_config) {
                return Ok(None);
            }
            self.validate_retry_executor(session, executor_config.executor)
                .await?;
            let pool = &self.db.pool;
            let target = self
                .session_reset_target(session.id, retry.process_id)
                .await?;
            let workspace = Workspace::find_by_id(pool, session.workspace_id)
                .await?
                .ok_or_else(|| anyhow!("Workspace not found"))?;
            let current_dir = PathBuf::from(
                workspace
                    .container_ref
                    .as_ref()
                    .ok_or_else(|| anyhow!("Retry requires an existing worktree"))?,
            );
            let profile_id = executor_config.profile_id();
            let Some(CodingAgent::ClaudeCode(claude)) =
                ExecutorConfigs::get_cached().get_coding_agent(&profile_id)
            else {
                return Err(ExecutorError::UnknownExecutorType(profile_id.to_string()).into());
            };
            let info = CodingAgentTurn::find_session_info_before_reset(pool, session.id, target.id)
                .await?;
            let message_id = info.as_ref().and_then(|info| info.message_id.clone());
            let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id).await?;
            let data = DraftFollowUpData {
                message: prompt.to_owned(),
                executor_config: executor_config.clone(),
            };
            let action = ExecutorAction::new(
                queued_action_type(
                    &data,
                    info,
                    session
                        .agent_working_dir
                        .clone()
                        .filter(|dir| !dir.is_empty()),
                    message_id,
                ),
                self.cleanup_actions_for_repos(&repos).map(Box::new),
            );
            let hint = match action.claude_resume_id() {
                Some(native_id) => self.claude_inventory_hint(native_id).await?,
                None => None,
            };
            let env = self.execution_env(&workspace, &current_dir).await?;
            let prepared = claude
                .prepare_retry_launch(current_dir, action.typ().clone(), env, hint, cancel)
                .await?;
            let container = self.clone();
            let session = session.clone();
            let retry = retry.clone();
            let launch: PreparedRetry = Box::new(move |cancel, spawn_notice, expires_at| {
                Box::pin(async move {
                    if cancel.is_cancelled() {
                        return Err(ContainerError::from(ExecutorError::StartCancelled).into());
                    }
                    if chrono::Utc::now() >= expires_at {
                        return Err(ContainerError::from(ExecutorError::LaunchTimeout).into());
                    }
                    let prepared: PreparedLaunch = Box::new(move |approvals, cancel, notice| {
                        prepared(approvals, cancel, notice, expires_at)
                    });
                    container
                        .reset_session_to_process(
                            session.id,
                            retry.process_id,
                            retry.perform_git_reset,
                            retry.force_when_dirty,
                        )
                        .await?;
                    if session.executor.is_none() {
                        Session::update_executor(
                            &container.db.pool,
                            session.id,
                            &profile_id.executor.to_string(),
                        )
                        .await?;
                    }
                    let process = container
                        .start_execution_cancellable(
                            &workspace,
                            &session,
                            &action,
                            &ExecutionProcessRunReason::CodingAgent,
                            cancel,
                            Some(spawn_notice),
                            Some(prepared),
                        )
                        .await
                        .map_err(|error| {
                            if retry.perform_git_reset {
                                DestructiveRetryResetAppliedError::new(error.into()).into()
                            } else {
                                anyhow::Error::from(error)
                            }
                        })?;
                    if let Err(error) =
                        Scratch::delete(&container.db.pool, session.id, &ScratchType::DraftFollowUp)
                            .await
                    {
                        tracing::warn!(?error, session_id = %session.id, "failed to clear dispatched follow-up scratch");
                    }
                    Ok(process)
                })
            });
            Ok(Some(launch))
        }
    }

    async fn dispatch_cancellable(
        &self,
        session: &Session,
        prompt: &str,
        executor_config: &executors::profile::ExecutorConfig,
        retry: Option<&RetryDispatchContext>,
        cancel: CancellationToken,
        spawn_notice: watch::Sender<Option<Uuid>>,
    ) -> anyhow::Result<ExecutionProcess> {
        if retry.is_some() {
            if needs_retry_preflight(executor_config) {
                anyhow::bail!(
                    "Claude retry requires a prepared launch under a workspace reservation"
                );
            }
            if executor_config.executor == BaseCodingAgent::Antigravity {
                return Err(ContainerError::from(
                    executors::executors::ExecutorError::FollowUpNotSupported(
                        "Antigravity cannot rewind a conversation".into(),
                    ),
                )
                .into());
            }
        }
        let workspace = Workspace::find_by_id(&self.db.pool, session.workspace_id)
            .await?
            .ok_or_else(|| anyhow!("workspace {} not found", session.workspace_id))?;
        let data = DraftFollowUpData {
            message: prompt.to_string(),
            executor_config: executor_config.clone(),
        };
        if cancel.is_cancelled() {
            return Err(
                ContainerError::from(executors::executors::ExecutorError::StartCancelled).into(),
            );
        }
        let destructive_reset_completed = if let Some(retry) = retry {
            self.reset_session_to_process(
                session.id,
                retry.process_id,
                retry.perform_git_reset,
                retry.force_when_dirty,
            )
            .await?;
            retry.perform_git_reset
        } else {
            false
        };
        let process = match self
            .start_queued_follow_up(
                &workspace,
                session,
                &data,
                retry.and_then(|retry| retry.reset_to_message_id.clone()),
                cancel,
                spawn_notice,
            )
            .await
        {
            Ok(process) => process,
            Err(error) if destructive_reset_completed => {
                return Err(anyhow::Error::new(DestructiveRetryResetAppliedError::new(
                    anyhow::Error::new(error),
                )));
            }
            Err(error) => return Err(error.into()),
        };
        if let Err(error) =
            Scratch::delete(&self.db.pool, session.id, &ScratchType::DraftFollowUp).await
        {
            tracing::warn!(?error, session_id = %session.id, "failed to clear dispatched follow-up scratch");
        }
        Ok(process)
    }
}

fn failure_exit_status() -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatusExt::from_raw(256) // Exit code 1 (shifted by 8 bits)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        ExitStatusExt::from_raw(1)
    }
}

#[async_trait]
impl ContainerService for LocalContainerService {
    fn msg_stores(&self) -> &Arc<RwLock<HashMap<Uuid, Arc<MsgStore>>>> {
        &self.msg_stores
    }

    async fn kill_cli_session(&self, workspace_id: Uuid) {
        crate::pty::kill_cli_tmux_session(workspace_id, "kill_cli_session:explicit_cleanup").await;
    }

    fn db(&self) -> &DBService {
        &self.db
    }

    fn git(&self) -> &GitService {
        &self.git
    }

    fn notification_service(&self) -> &NotificationService {
        &self.notification_service
    }

    fn cli_collab(&self) -> Option<&Arc<CliCollabService>> {
        self.cli_collab.get()
    }

    async fn touch(&self, workspace: &Workspace) -> Result<(), ContainerError> {
        let now = Instant::now();

        // We debounce touches to avoid excessive database writes, which in SQLites causes DB locks
        let should_debounce = |last_touch: &Instant| -> bool {
            now.duration_since(*last_touch) < WORKSPACE_TOUCH_DEBOUNCE
        };

        // Quick check with read lock
        if self
            .workspace_touch_times
            .read()
            .await
            .get(&workspace.id)
            .is_some_and(should_debounce)
        {
            return Ok(());
        }

        let mut map = self.workspace_touch_times.write().await;
        // Clean up stale entries older than the debounce window, reduce memory usage over time
        map.retain(|_, time| should_debounce(time));
        // check in case another thread has touched already
        if map.get(&workspace.id).is_some_and(should_debounce) {
            return Ok(());
        }
        map.insert(workspace.id, now);
        drop(map);

        Workspace::touch(&self.db.pool, workspace.id).await?;
        Ok(())
    }

    async fn store_db_stream_handle(&self, id: Uuid, handle: JoinHandle<()>) {
        self.add_db_stream_handle(id, handle).await;
    }

    async fn take_db_stream_handle(&self, id: &Uuid) -> Option<JoinHandle<()>> {
        LocalContainerService::take_db_stream_handle(self, id).await
    }

    async fn git_branch_prefix(&self) -> String {
        self.config.read().await.git_branch_prefix.clone()
    }

    fn workspace_to_current_dir(&self, workspace: &Workspace) -> PathBuf {
        PathBuf::from(workspace.container_ref.clone().unwrap_or_default())
    }

    async fn create(&self, workspace: &Workspace) -> Result<ContainerRef, ContainerError> {
        let short_tmp = self.ensure_short_tmp(workspace.id).await?;
        let _materialization = WorkspaceManager::materialization_guard().await;
        let label = workspace.name.as_deref().unwrap_or("workspace");
        let workspace_dir_name =
            LocalContainerService::dir_name_from_workspace(&workspace.id, label);
        let workspace_dir = WorkspaceManager::get_workspace_base_dir().join(&workspace_dir_name);

        let (repositories, workspace_inputs) = self.workspace_repo_inputs(workspace.id).await?;

        let created_workspace = WorkspaceManager::create_workspace(
            &workspace_dir,
            &workspace_inputs,
            &workspace.branch,
        )
        .await
        .map_err(Self::map_workspace_manager_error)?;

        // Copy project files and images to workspace
        self.copy_files_and_images(&created_workspace.workspace_dir, workspace)
            .await?;

        Self::create_workspace_config_files(
            &created_workspace.workspace_dir,
            &repositories,
            short_tmp.as_deref(),
            true,
        )
        .await?;

        Workspace::update_container_ref(
            &self.db.pool,
            workspace.id,
            &created_workspace.workspace_dir.to_string_lossy(),
        )
        .await?;

        Ok(created_workspace
            .workspace_dir
            .to_string_lossy()
            .to_string())
    }

    async fn delete(&self, workspace: &Workspace) -> Result<(), ContainerError> {
        self.try_stop(workspace, true).await;
        self.cleanup_workspace(workspace).await;
        Ok(())
    }

    async fn ensure_container_exists(
        &self,
        workspace: &Workspace,
    ) -> Result<ContainerRef, ContainerError> {
        let short_tmp = self.ensure_short_tmp(workspace.id).await?;
        let _materialization = WorkspaceManager::materialization_guard().await;
        self.touch(workspace).await?;
        let (repositories, workspace_inputs) = self.workspace_repo_inputs(workspace.id).await?;

        let workspace_dir = if let Some(container_ref) = &workspace.container_ref {
            PathBuf::from(container_ref)
        } else {
            let label = workspace.name.as_deref().unwrap_or("workspace");
            let workspace_dir_name =
                LocalContainerService::dir_name_from_workspace(&workspace.id, label);
            WorkspaceManager::get_workspace_base_dir().join(&workspace_dir_name)
        };

        WorkspaceManager::ensure_workspace_exists(
            &workspace_dir,
            &workspace_inputs,
            &workspace.branch,
        )
        .await
        .map_err(Self::map_workspace_manager_error)?;

        if workspace.container_ref.is_none() {
            Workspace::update_container_ref(
                &self.db.pool,
                workspace.id,
                &workspace_dir.to_string_lossy(),
            )
            .await?;
        }

        if workspace.worktree_deleted {
            Workspace::clear_worktree_deleted(&self.db.pool, workspace.id).await?;
        }

        // Copy project files and images (fast no-op if already exist)
        self.copy_files_and_images(&workspace_dir, workspace)
            .await?;

        Self::create_workspace_config_files(
            &workspace_dir,
            &repositories,
            short_tmp.as_deref(),
            true,
        )
        .await?;

        Ok(workspace_dir.to_string_lossy().to_string())
    }

    async fn is_container_clean(&self, workspace: &Workspace) -> Result<bool, ContainerError> {
        let Some(container_ref) = &workspace.container_ref else {
            return Ok(true);
        };

        let workspace_dir = PathBuf::from(container_ref);
        if !workspace_dir.exists() {
            return Ok(true);
        }

        let repositories =
            WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace.id).await?;

        for repo in &repositories {
            let worktree_path = workspace_dir.join(&repo.name);
            if worktree_path.exists() {
                let (uncommitted, untracked) =
                    self.git().get_worktree_change_counts(&worktree_path)?;
                if uncommitted > 0 || untracked > 0 {
                    return Ok(false);
                }
            }
        }

        Ok(true)
    }

    async fn start_execution(
        &self,
        workspace: &Workspace,
        session: &Session,
        executor_action: &ExecutorAction,
        run_reason: &ExecutionProcessRunReason,
    ) -> Result<ExecutionProcess, ContainerError> {
        self.start_execution_cancellable(
            workspace,
            session,
            executor_action,
            run_reason,
            CancellationToken::new(),
            None,
            None,
        )
        .await
    }

    #[cfg(all(debug_assertions, target_os = "linux"))]
    fn observe_fixture_spawn(&self, observer: fn(u32)) {
        self.fixture_spawn_observer
            .set(observer)
            .expect("one fixture observer");
    }

    async fn start_execution_inner(
        &self,
        workspace: &Workspace,
        execution_process: &ExecutionProcess,
        executor_action: &ExecutorAction,
    ) -> Result<(), ContainerError> {
        use executors::executors::ExecutorError;

        let track_identity = executor_action
            .base_executor()
            .is_some_and(BaseCodingAgent::requires_verified_cli_identity);
        let before_launch = |error| {
            if track_identity {
                ContainerError::FailedBeforeLaunch(Box::new(error))
            } else {
                error
            }
        };
        let id = execution_process.id;
        let pending = self.pending_starts.read().await.get(&id).cloned();
        if pending
            .as_ref()
            .is_some_and(|start| start.cancel.is_cancelled())
        {
            return Err(before_launch(ExecutorError::StartCancelled.into()));
        }
        // Get the worktree path
        let container_ref = workspace
            .container_ref
            .as_ref()
            .ok_or(ContainerError::Other(anyhow!(
                "Container ref not found for workspace"
            )))
            .map_err(before_launch)?;
        let current_dir = PathBuf::from(container_ref);

        let approvals_service: Arc<dyn ExecutorApprovalService> =
            match executor_action.base_executor() {
                Some(BaseCodingAgent::Codex | BaseCodingAgent::ClaudeCode) => {
                    ExecutorApprovalBridge::new(
                        self.approvals.clone(),
                        self.db.clone(),
                        self.notification_service.clone(),
                        execution_process.id,
                    )
                }
                _ => Arc::new(NoopExecutorApprovalService {}),
            };

        let cancel = pending.as_ref().map(|start| start.cancel.clone());
        let notice = pending
            .as_ref()
            .and_then(|start| start.spawn_notice.clone());
        let prepared = match pending.as_ref().and_then(|start| start.prepared.as_ref()) {
            Some(slot) => Some(slot.lock().await.take().ok_or_else(|| {
                before_launch(anyhow!("Prepared retry launch already used").into())
            })?),
            None => None,
        };
        let result = if let Some(launch) = prepared {
            launch(
                approvals_service,
                cancel.unwrap_or_default(),
                notice.map(|notice| (id, notice)),
            )
            .await
        } else {
            let mut env = self
                .execution_env(workspace, &current_dir)
                .await
                .map_err(before_launch)?;
            if let Some(notice) = notice {
                env.set_spawn_notice(id, notice);
            }
            #[cfg(target_os = "linux")]
            let inventory_hint = match executor_action.claude_resume_id() {
                Some(native_id) => self.claude_inventory_hint(native_id).await?,
                None => None,
            };
            #[cfg(not(target_os = "linux"))]
            let inventory_hint = None;
            executor_action
                .spawn_with_budget(
                    &current_dir,
                    approvals_service,
                    &env,
                    Duration::from_secs(30),
                    inventory_hint,
                    cancel,
                )
                .await
        };
        let (spawned, stdio_error) = match result {
            Ok(spawned) => (spawned, None),
            #[cfg(target_os = "linux")]
            Err(executors::executors::ExecutorError::ClaudeStdio { error, child }) => {
                (*child, Some(error))
            }
            Err(error) => {
                if !track_identity
                    && pending
                        .as_ref()
                        .is_some_and(|start| start.cancel.is_cancelled())
                {
                    return Err(executors::executors::ExecutorError::StartCancelled.into());
                }
                return Err(error.into());
            }
        };
        #[cfg(all(debug_assertions, target_os = "linux"))]
        if let (Some(observer), Some(pid)) = (self.fixture_spawn_observer.get(), spawned.child.id())
        {
            observer(pid);
        }
        let mut tracked = TrackedChild {
            spawned,
            reaped: false,
            #[cfg(target_os = "linux")]
            reaped_group: None,
            #[cfg(target_os = "linux")]
            cleanup_timed_out: false,
        };
        if let Some(error) = stdio_error {
            return Err(self
                .cleanup_failed_start(id, tracked, ContainerError::Io(error), pending)
                .await);
        }
        let tracking = self
            .track_child_msgs_in_store(execution_process.id, &mut tracked.spawned.child)
            .await;
        if let Err(error) = tracking {
            return Err(self.cleanup_failed_start(id, tracked, error, pending).await);
        }

        let cancel = tracked.spawned.cancel.take();
        let exit_signal = tracked.spawned.exit_signal.take();
        self.add_child_to_store(execution_process.id, tracked).await;

        // Store cancellation token for graceful shutdown
        if let Some(cancel) = cancel {
            self.add_cancellation_token(execution_process.id, cancel)
                .await;
        }

        // Spawn unified exit monitor: watches OS exit and optional executor signal
        let hn = self.spawn_exit_monitor(&execution_process.id, exit_signal, pending);
        self.add_exit_monitor_handle(execution_process.id, hn).await;
        Ok(())
    }

    async fn stop_execution(
        &self,
        execution_process: &ExecutionProcess,
        status: ExecutionProcessStatus,
    ) -> Result<(), ContainerError> {
        let pending = {
            let starts = self.pending_starts.read().await;
            starts.get(&execution_process.id).map(|start| {
                start.cancel.cancel();
                start.done.clone()
            })
        };
        if let Some(done) = pending {
            done.cancelled().await;
            self.pending_starts
                .write()
                .await
                .remove(&execution_process.id);
            if self
                .get_child_from_store(&execution_process.id)
                .await
                .is_none()
            {
                if ExecutionProcess::find_by_id(&self.db.pool, execution_process.id)
                    .await?
                    .is_some_and(|process| process.status == ExecutionProcessStatus::Running)
                {
                    ExecutionProcess::update_completion(
                        &self.db.pool,
                        execution_process.id,
                        status,
                        None,
                    )
                    .await?;
                }
                return Ok(());
            }
        }
        self.stop_started_execution(execution_process.id, status)
            .await
    }

    async fn stream_diff(
        &self,
        workspace: &Workspace,
        stats_only: bool,
    ) -> Result<futures::stream::BoxStream<'static, Result<LogMsg, std::io::Error>>, ContainerError>
    {
        let workspace_repos =
            WorkspaceRepo::find_by_workspace_id(&self.db.pool, workspace.id).await?;
        let target_branches: HashMap<_, _> = workspace_repos
            .iter()
            .map(|wr| (wr.repo_id, wr.target_branch.clone()))
            .collect();

        let repositories =
            WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace.id).await?;

        let mut streams = Vec::new();

        let container_ref = self.ensure_container_exists(workspace).await?;
        let workspace_root = PathBuf::from(container_ref);

        for repo in repositories {
            let worktree_path = workspace_root.join(&repo.name);
            let branch = &workspace.branch;

            let Some(target_branch) = target_branches.get(&repo.id) else {
                tracing::warn!(
                    "Skipping diff stream for repo {}: no target branch configured",
                    repo.name
                );
                continue;
            };

            let base_commit = match self
                .git()
                .get_base_commit(&repo.path, branch, target_branch)
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(
                        "Skipping diff stream for repo {}: failed to get base commit: {}",
                        repo.name,
                        e
                    );
                    continue;
                }
            };

            let stream = self
                .create_live_diff_stream(diff_stream::DiffStreamArgs {
                    git_service: self.git().clone(),
                    db: self.db().clone(),
                    workspace_id: workspace.id,
                    repo_id: repo.id,
                    repo_path: repo.path.clone(),
                    worktree_path: worktree_path.clone(),
                    branch: branch.to_string(),
                    target_branch: target_branch.clone(),
                    base_commit: base_commit.clone(),
                    stats_only,
                    path_prefix: Some(repo.name.clone()),
                })
                .await?;

            streams.push(Box::pin(stream));
        }

        if streams.is_empty() {
            return Ok(Box::pin(futures::stream::empty()));
        }

        // Merge all streams into one
        Ok(Box::pin(futures::stream::select_all(streams)))
    }

    async fn try_commit_changes(&self, ctx: &ExecutionContext) -> Result<bool, ContainerError> {
        if !matches!(
            ctx.execution_process.run_reason,
            ExecutionProcessRunReason::CodingAgent | ExecutionProcessRunReason::CleanupScript,
        ) {
            return Ok(false);
        }

        let message = self.get_commit_message(ctx).await;

        let container_ref = ctx
            .workspace
            .container_ref
            .as_ref()
            .ok_or_else(|| ContainerError::Other(anyhow!("Container reference not found")))?;
        let workspace_root = PathBuf::from(container_ref);

        let repos_with_changes = self.check_repos_for_changes(&workspace_root, &ctx.repos)?;
        if repos_with_changes.is_empty() {
            tracing::debug!("No changes to commit in any repository");
            return Ok(false);
        }

        Ok(self.commit_repos(repos_with_changes, &message))
    }

    /// Copy files from the original project directory to the worktree.
    /// Skips files that already exist at target with same size.
    async fn copy_project_files(
        &self,
        source_dir: &Path,
        target_dir: &Path,
        copy_files: &str,
    ) -> Result<(), ContainerError> {
        let source_dir = source_dir.to_path_buf();
        let target_dir = target_dir.to_path_buf();
        let copy_files = copy_files.to_string();

        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            tokio::task::spawn_blocking(move || {
                copy::copy_project_files_impl(&source_dir, &target_dir, &copy_files)
            }),
        )
        .await
        .map_err(|_| ContainerError::Other(anyhow!("Copy project files timed out after 30s")))?
        .map_err(|e| ContainerError::Other(anyhow!("Copy files task failed: {e}")))?
    }

    async fn kill_all_running_processes(&self) -> Result<(), ContainerError> {
        tracing::info!("Killing all running processes");
        let running_processes = ExecutionProcess::find_running(&self.db.pool).await?;

        tracing::info!(
            "Found {} running processes to kill",
            running_processes.len()
        );

        for process in running_processes {
            tracing::info!(
                "Killing process: id={}, run_reason={:?}",
                process.id,
                process.run_reason
            );
            if let Err(error) = self
                .stop_execution(&process, ExecutionProcessStatus::Killed)
                .await
            {
                tracing::error!(
                    "Failed to cleanly kill running execution process {:?}: {:?}",
                    process,
                    error
                );
            } else {
                tracing::info!("Successfully killed process: id={}", process.id);
            }
        }

        Ok(())
    }
}
fn success_exit_status() -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatusExt::from_raw(0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        ExitStatusExt::from_raw(0)
    }
}

#[cfg(test)]
mod tests {
    use db::models::{
        coding_agent_turn::CreateCodingAgentTurn,
        execution_process::CreateExecutionProcess,
        repo::Repo,
        session::CreateSession,
        workspace::CreateWorkspace,
        workspace_repo::{CreateWorkspaceRepo, WorkspaceRepo},
    };
    use executors::{executors::BaseCodingAgent, profile::ExecutorConfig};
    use sqlx::sqlite::SqlitePoolOptions;
    use tempfile::TempDir;

    use super::*;

    fn test_container(db: DBService, git: GitService) -> LocalContainerService {
        let config = Arc::new(RwLock::new(Config::default()));
        LocalContainerService {
            workspace_manager: WorkspaceManager::new(db.clone()),
            file_service: FileService::new(db.pool.clone()).unwrap(),
            db,
            child_store: Default::default(),
            cancellation_tokens: Default::default(),
            pending_starts: Default::default(),
            #[cfg(target_os = "linux")]
            shutdown: CancellationToken::new(),
            #[cfg(all(debug_assertions, target_os = "linux"))]
            fixture_spawn_observer: Default::default(),
            msg_stores: Default::default(),
            db_stream_handles: Default::default(),
            exit_monitor_handles: Default::default(),
            workspace_touch_times: Default::default(),
            notification_service: NotificationService::new(config.clone()),
            config,
            git,
            analytics: None,
            approvals: Approvals::new(),
            cli_collab: Default::default(),
            remote_client: None,
        }
    }

    /// Cleanup must preserve busy or unreadable panes while reclaiming confirmed idle or missing panes.
    #[tokio::test]
    async fn expired_cleanup_requires_safe_pane_state() {
        let workspace_id = Uuid::new_v4();
        for (presence, safe) in [
            (AgentPresence::Alive, false),
            (AgentPresence::Unknown, false),
            (AgentPresence::Absent, true),
            (AgentPresence::NoSession, true),
        ] {
            let actual = expired_workspace_safe_to_delete(workspace_id, false, |id| async move {
                assert_eq!(id, workspace_id);
                presence
            })
            .await;
            assert_eq!(actual, safe, "{presence:?}");
        }
    }

    /// Hosts without tmux must reclaim expired worktrees without probing nonexistent panes.
    #[tokio::test]
    async fn expired_cleanup_runs_without_tmux() {
        assert!(
            expired_workspace_safe_to_delete(Uuid::new_v4(), true, |_| async {
                panic!("tmux-less hosts must bypass the pane probe")
            })
            .await
        );
    }

    #[tokio::test]
    async fn workspace_config_files_carry_hygiene_and_stay_idempotent() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        LocalContainerService::create_workspace_config_files(root, &[], None, true)
            .await
            .unwrap();

        // Every agent that reads parent-directory project instructions gets the
        // rules, and the directory they point at exists before the agent starts.
        assert!(root.join(".scratch").is_dir(), "{}", root.display());
        let claude = std::fs::read_to_string(root.join("CLAUDE.md")).unwrap();
        let agents = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
        for content in [&claude, &agents] {
            assert_eq!(
                content.matches("## Workspace file hygiene").count(),
                1,
                "{content}"
            );
            assert!(content.contains("`.scratch/`"), "{content}");
            assert_eq!(content.matches(PLUGIN_STATE_BULLET).count(), 1, "{content}");
            assert!(
                !content.contains("- Keep files inside this directory, except for the managed short temporary directory below.")
                    && !content.contains("- Use only the managed short temporary directory as an outside-workspace exception."),
                "{content}"
            );
        }

        // Workspace restore runs this again; the block must not accumulate.
        LocalContainerService::create_workspace_config_files(root, &[], None, true)
            .await
            .unwrap();
        for (config_file, expected) in [("CLAUDE.md", claude), ("AGENTS.md", agents)] {
            let content = std::fs::read_to_string(root.join(config_file)).unwrap();
            assert_eq!(content, expected, "{config_file}: {content}");
        }

        // A file that already has content keeps it and gains the block.
        std::fs::write(root.join("AGENTS.md"), "@repo/AGENTS.md\n").unwrap();
        LocalContainerService::create_workspace_config_files(root, &[], None, true)
            .await
            .unwrap();
        let appended = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
        assert!(appended.starts_with("@repo/AGENTS.md"), "{appended}");
        assert!(appended.contains("## Workspace file hygiene"), "{appended}");
    }

    const PLUGIN_STATE_BULLET: &str = "- A plugin may keep its own state under `${XDG_STATE_HOME:-$HOME/.local/state}/<plugin>/`. Write there only through that plugin's documented route.";

    fn previous_hygiene_fixture(location: &str) -> String {
        format!(
            concat!(
                "<!-- bettercoding:workspace-hygiene -->\n",
                "## Workspace file hygiene\n\n",
                "This directory is a disposable workspace. It is deleted whole when the ",
                "workspace is cleaned up, and its managed short temporary directory is deleted with the workspace.\n\n",
                "- Keep files inside this directory, except for the managed short temporary directory below.\n",
                "- Put scratch work in `.scratch/`: plans, notes, logs, reports, downloads, ",
                "screenshots, one-off scripts, analysis output. It sits outside every repo ",
                "checkout, so it never appears in `git status` and never lands in a commit.\n",
                "- Use only the managed short temporary directory as an outside-workspace exception. Files left in `/tmp`, `/var/tmp`, ",
                "`$HOME`, `$HOME/.cache` or any parent of this directory survive cleanup as ",
                "orphans nobody finds again. If a tool needs a temp path, point it at `.scratch/`.\n",
                "- Do not park scratch files in a repo checkout. A repo directory is for the ",
                "changes the task actually asks for.\n",
                "- Create any extra git worktree inside this directory too, not beside it.\n",
                "- Use {location} (`BC_SHORT_TMP`) when a tool needs a short temporary path. This private directory is deleted with the workspace. Keep `TMPDIR` unchanged.\n",
                "<!-- /bettercoding:workspace-hygiene -->\n",
            ),
            location = location,
        )
    }

    #[tokio::test]
    async fn workspace_config_files_migrate_previous_hygiene_during_reconciliation() {
        let dir = TempDir::new().unwrap();
        let paths = [dir.path().join("CLAUDE.md"), dir.path().join("AGENTS.md")];
        let short_path = dir.path().join("private-short");
        let short_location = format!("`{}`", short_path.display());
        let prefix = "@repo/CLAUDE.md\r\n\r\nUser instructions.  \r\n\n";
        let suffix = "\n\r\n## User instructions\r\n\r\nKeep this suffix.  ";
        let closing = "<!-- /bettercoding:workspace-hygiene -->\n";

        for (short_tmp, location) in [
            (None, "the path in `BC_SHORT_TMP`"),
            (Some(short_path.as_path()), short_location.as_str()),
        ] {
            let previous = previous_hygiene_fixture(location);
            let existing = format!("{prefix}{previous}{suffix}");
            for path in &paths {
                std::fs::write(path, &existing).unwrap();
            }
            let body = previous.strip_suffix(closing).unwrap()
                .replace(
                    "- Keep files inside this directory, except for the managed short temporary directory below.",
                    "- Keep files inside this directory, except for the managed short temporary directory and the plugin state directory below.",
                )
                .replace(
                    "- Use only the managed short temporary directory as an outside-workspace exception.",
                    "- Use only the managed short temporary directory and the plugin state directory as outside-workspace exceptions.",
                );
            let expected = format!("{prefix}{body}{PLUGIN_STATE_BULLET}\n{closing}{suffix}");

            for _ in 0..2 {
                LocalContainerService::create_workspace_config_files(
                    dir.path(),
                    &[],
                    short_tmp,
                    false,
                )
                .await
                .unwrap();
                for path in &paths {
                    let content = std::fs::read_to_string(path).unwrap();
                    assert_eq!(content, expected, "{}: {content}", path.display());
                }
            }
        }
    }

    #[tokio::test]
    async fn workspace_config_files_preserve_previous_hygiene_for_a_different_path() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let previous_path = dir.path().join("old-short");
        let short_path = dir.path().join("new-short");
        let existing = previous_hygiene_fixture(&format!("`{}`", previous_path.display()));
        std::fs::write(&path, &existing).unwrap();

        LocalContainerService::create_workspace_config_files(
            dir.path(),
            &[],
            Some(&short_path),
            false,
        )
        .await
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, existing, "{content}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn workspace_config_files_reservation_keeps_file_length() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let existing = b"User text.\n";
        std::fs::write(&path, existing).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let replacement = "A longer replacement for the workspace instructions.\n";

        LocalContainerService::write_workspace_config(
            &mut file,
            &path,
            replacement,
            |file, len| {
                LocalContainerService::reserve_workspace_config_space(file, len).unwrap();
                let actual = file.metadata().unwrap().len();
                assert_eq!(
                    actual,
                    existing.len() as u64,
                    "Reservation for {replacement:?} changed the length of {existing:?}"
                );
                Err(std::io::Error::other("test stops after reservation"))
            },
        )
        .unwrap();
        let content = std::fs::read(&path).unwrap();
        assert_eq!(content, existing, "{content:?}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn workspace_config_files_write_when_reservation_is_unsupported() {
        let hygiene = LocalContainerService::workspace_hygiene_block(None);
        let prefix = "User instructions.\r\n\n";
        let previous = previous_hygiene_fixture("the path in `BC_SHORT_TMP`");
        for errno in [libc::EOPNOTSUPP, libc::ENOSYS] {
            let dir = TempDir::new().unwrap();
            let claude = dir.path().join("CLAUDE.md");
            let agents = dir.path().join("AGENTS.md");
            std::fs::write(&claude, format!("{prefix}{previous}")).unwrap();

            LocalContainerService::create_workspace_config_files_with_reservation(
                dir.path(),
                &[],
                None,
                true,
                |_, _| Err(std::io::Error::from_raw_os_error(errno)),
            )
            .await
            .unwrap();

            let content = std::fs::read_to_string(&claude).unwrap();
            assert_eq!(
                content,
                format!("{prefix}{hygiene}"),
                "CLAUDE.md ({errno}): {content}"
            );
            let content = std::fs::read_to_string(&agents).unwrap();
            assert_eq!(content, hygiene, "AGENTS.md ({errno}): {content}");
        }
    }

    #[test]
    fn workspace_config_files_preserve_bytes_when_reservation_fails() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let existing = b"Keep these bytes exactly.  \r\n";
        std::fs::write(&path, existing).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let replacement = "This longer replacement must stay out of the file.\n";
        let mut reserved = false;

        LocalContainerService::write_workspace_config(&mut file, &path, replacement, |_, len| {
            let content = std::fs::read(&path).unwrap();
            assert_eq!(len, replacement.len(), "{replacement}");
            assert_eq!(content, existing, "{content:?}");
            reserved = true;
            Err(std::io::Error::other("reservation failed"))
        })
        .unwrap();

        let content = std::fs::read(&path).unwrap();
        assert!(reserved, "{content:?}");
        assert_eq!(content, existing, "{content:?}");
    }

    #[tokio::test]
    async fn workspace_config_files_skip_invalid_utf8_and_migrate_other_file() {
        let dir = TempDir::new().unwrap();
        let claude = dir.path().join("CLAUDE.md");
        let agents = dir.path().join("AGENTS.md");
        let invalid = b"Keep these bytes: \xE9\n";
        std::fs::write(&claude, invalid).unwrap();
        std::fs::write(
            &agents,
            previous_hygiene_fixture("the path in `BC_SHORT_TMP`"),
        )
        .unwrap();

        LocalContainerService::create_workspace_config_files(dir.path(), &[], None, false)
            .await
            .unwrap();

        let content = std::fs::read(&claude).unwrap();
        assert_eq!(content, invalid, "CLAUDE.md: {content:?}");
        let content = std::fs::read_to_string(&agents).unwrap();
        assert_eq!(
            content.matches(PLUGIN_STATE_BULLET).count(),
            1,
            "AGENTS.md: {content}"
        );
    }

    #[tokio::test]
    async fn workspace_config_files_explain_managed_short_tmp_lifetime() {
        let dir = TempDir::new().unwrap();

        LocalContainerService::create_workspace_config_files(dir.path(), &[], None, true)
            .await
            .unwrap();

        for config_file in ["CLAUDE.md", "AGENTS.md"] {
            let content = std::fs::read_to_string(dir.path().join(config_file)).unwrap();
            assert!(
                content.contains("BC_SHORT_TMP"),
                "{config_file} must expose the managed short-temp exception: {content}"
            );
            assert!(
                content.contains("deleted with the workspace"),
                "{config_file} must explain the short-temp cleanup lifetime: {content}"
            );
        }
    }

    const LEGACY_HYGIENE_FIXTURE: &str = concat!(
        "<!-- bettercoding:workspace-hygiene -->\n",
        "## Workspace file hygiene\n\n",
        "This directory is a disposable workspace. It is deleted whole when the ",
        "workspace is cleaned up, and nothing outside it is ever deleted.\n\n",
        "- Keep every file you create inside this directory.\n",
        "- Put scratch work in `.scratch/`: plans, notes, logs, reports, downloads, ",
        "screenshots, one-off scripts, analysis output. It sits outside every repo ",
        "checkout, so it never appears in `git status` and never lands in a commit.\n",
        "- Do not write outside this directory. Files left in `/tmp`, `/var/tmp`, ",
        "`$HOME`, `$HOME/.cache` or any parent of this directory survive cleanup as ",
        "orphans nobody finds again. If a tool needs a temp path, point it at ",
        "`.scratch/`.\n",
        "- Do not park scratch files in a repo checkout. A repo directory is for the ",
        "changes the task actually asks for.\n",
        "- Create any extra git worktree inside this directory too, not beside it.\n",
    );

    #[tokio::test]
    async fn workspace_config_files_preserve_bounded_legacy_text_with_custom_bullet() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let existing = format!(
            "{LEGACY_HYGIENE_FIXTURE}- Keep this custom bullet.\n<!-- /bettercoding:workspace-hygiene -->"
        );
        std::fs::write(&path, &existing).unwrap();

        LocalContainerService::create_workspace_config_files(dir.path(), &[], None, false)
            .await
            .unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, existing, "{content}");
    }

    #[tokio::test]
    async fn workspace_config_files_migrate_managed_hygiene_preserving_user_content() {
        let dir = TempDir::new().unwrap();
        let prefix = "@repo/CLAUDE.md\n\nUser instructions before the managed block.  \n\n";
        let suffix = "\n\n## User instructions\n\nKeep this user-owned suffix.  \n";
        let existing = format!("{prefix}{LEGACY_HYGIENE_FIXTURE}{suffix}");
        for config_file in ["CLAUDE.md", "AGENTS.md"] {
            std::fs::write(dir.path().join(config_file), &existing).unwrap();
        }

        let expected = format!(
            "{prefix}{}{suffix}",
            LocalContainerService::workspace_hygiene_block(None)
        );
        for _ in 0..2 {
            LocalContainerService::create_workspace_config_files(dir.path(), &[], None, true)
                .await
                .unwrap();
            for config_file in ["CLAUDE.md", "AGENTS.md"] {
                let content = std::fs::read_to_string(dir.path().join(config_file)).unwrap();
                assert_eq!(content, expected, "{config_file}: {content}");
                assert_eq!(
                    content.matches(PLUGIN_STATE_BULLET).count(),
                    1,
                    "{config_file}: {content}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn headless_short_tmp_validates_export_and_withholds_unsafe_paths() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDir::new().unwrap();
        let id = Uuid::parse_str("01234567-89ab-cdef-0123-456789abcdef").unwrap();
        let path = root.path().join("bc-0123456789abcdef0123456789abcdef");
        let mut env = ExecutionEnv::new(RepoContext::default(), false, String::new());
        env.insert("TMPDIR", "/fixture/existing-temp");
        env.insert("BC_SHORT_TMP", "/fixture/unsafe");
        for mode in [None, Some(0o700), Some(0o755)] {
            if let Some(mode) = mode {
                std::fs::create_dir_all(&path).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            LocalContainerService::set_short_tmp_env(&mut env, root.path(), id);
            let mut command = tokio::process::Command::new("unused-test-program");
            command.env("BC_SHORT_TMP", "/fixture/inherited");
            env.apply_to_command(&mut command);
            let values = command.as_std().get_envs().collect::<HashMap<_, _>>();
            let expected = (mode == Some(0o700)).then_some(path.as_os_str());
            assert_eq!(
                values.get(std::ffi::OsStr::new("BC_SHORT_TMP")),
                Some(&expected)
            );
            assert_eq!(
                values.get(std::ffi::OsStr::new("TMPDIR")),
                Some(&Some(std::ffi::OsStr::new("/fixture/existing-temp")))
            );
        }
    }

    #[tokio::test]
    async fn workspace_config_files_preserve_unknown_managed_blocks() {
        let dir = TempDir::new().unwrap();
        let existing = "User prefix.\n<!-- bettercoding:workspace-hygiene -->\nCustom managed text.\nUser suffix.  \n";
        std::fs::write(dir.path().join("CLAUDE.md"), existing).unwrap();
        LocalContainerService::create_workspace_config_files(dir.path(), &[], None, false)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("CLAUDE.md")).unwrap(),
            existing
        );
        assert!(!dir.path().join("AGENTS.md").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_config_files_refuse_symlink_targets() {
        let dir = TempDir::new().unwrap();
        let external = dir.path().join("external");
        std::fs::write(&external, "Protected user instructions.\n").unwrap();
        std::os::unix::fs::symlink(&external, dir.path().join("CLAUDE.md")).unwrap();
        LocalContainerService::create_workspace_config_files(dir.path(), &[], None, true)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(external).unwrap(),
            "Protected user instructions.\n"
        );
        assert!(
            std::fs::symlink_metadata(dir.path().join("CLAUDE.md"))
                .unwrap()
                .is_symlink()
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn workspace_config_files_refuse_windows_reparse_targets() {
        let dir = TempDir::new().unwrap();
        let external = dir.path().join("external");
        std::fs::write(&external, "Protected user instructions.\n").unwrap();
        std::os::windows::fs::symlink_file(&external, dir.path().join("CLAUDE.md")).unwrap();
        LocalContainerService::create_workspace_config_files(dir.path(), &[], None, true)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(external).unwrap(),
            "Protected user instructions.\n"
        );
    }

    #[tokio::test]
    async fn workspace_config_files_advertise_the_exact_short_path() {
        let dir = TempDir::new().unwrap();
        let short_tmp = dir.path().join("private-short");
        std::fs::create_dir(&short_tmp).unwrap();
        LocalContainerService::create_workspace_config_files(
            dir.path(),
            &[],
            Some(&short_tmp),
            true,
        )
        .await
        .unwrap();
        for config_file in ["CLAUDE.md", "AGENTS.md"] {
            let content = std::fs::read_to_string(dir.path().join(config_file)).unwrap();
            assert!(
                content.contains(&format!("`{}` (`BC_SHORT_TMP`)", short_tmp.display())),
                "{content}"
            );
        }
    }

    #[test]
    fn retry_threads_transcript_truncation_into_follow_up_action() {
        let reset_to_message_id = "assistant-message-to-retry".to_string();
        let action = queued_action_type(
            &DraftFollowUpData {
                message: "retry this prompt".to_string(),
                executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
            },
            Some(CodingAgentResumeInfo {
                session_id: "claude-session".to_string(),
                message_id: Some(reset_to_message_id.clone()),
            }),
            None,
            Some(reset_to_message_id.clone()),
        );

        let ExecutorActionType::CodingAgentFollowUpRequest(request) = action else {
            panic!("a retry with session continuity must be a follow-up");
        };
        assert_eq!(
            request.reset_to_message_id.as_deref(),
            Some(reset_to_message_id.as_str())
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stdio_start_failure_reports_failed_reap_and_retains_lock() {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};

        use command_group::AsyncCommandGroup;
        use executors::executors::SpawnedChild;
        use utils::claude_transcript_restore::{ConversationLock, RestoreError};

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join("projects"))
            .unwrap();
        let uid = std::fs::metadata(root).unwrap().uid();
        let sid = "11111111-1111-4111-8111-111111111111";
        let acquire = || ConversationLock::acquire(root, Some(root), root, sid, uid);
        let lock = acquire().unwrap();
        let mut child = tokio::process::Command::new("/bin/true")
            .current_dir(root)
            .group_spawn()
            .unwrap();
        // Consume the wait status so guarded cleanup cannot verify the leader.
        child.inner().wait().await.unwrap();
        let mut spawned = SpawnedChild::from(child);
        spawned.claude_lock = Some(lock);
        let pool = SqlitePoolOptions::new()
            .connect_lazy("sqlite::memory:")
            .unwrap();
        let service = test_container(DBService { pool }, GitService::new());
        let id = Uuid::new_v4();

        let error = service
            .cleanup_failed_start(
                id,
                TrackedChild {
                    spawned,
                    reaped: false,
                    reaped_group: None,
                    cleanup_timed_out: false,
                },
                ContainerError::Io(io::Error::other("missing Claude protocol pipe")),
                None,
            )
            .await;
        assert!(error.to_string().contains("missing Claude protocol pipe"));
        assert!(error.to_string().contains("process group leader missing"));
        assert!(service.get_child_from_store(&id).await.is_some());
        assert!(matches!(acquire(), Err(RestoreError::Busy { .. })));
        service.remove_child_from_store(&id).await;
        assert!(acquire().is_ok());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn exit_monitor_releases_lock_after_cleanup_times_out() {
        assert_lock_release_after_cleanup_timeout(CleanupTimeoutPath::Exit).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelled_startup_releases_lock_after_stop_times_out() {
        assert_lock_release_after_cleanup_timeout(CleanupTimeoutPath::CancelledStartup).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn failed_start_releases_lock_after_cleanup_times_out() {
        assert_lock_release_after_cleanup_timeout(CleanupTimeoutPath::FailedStartup).await;
    }

    #[cfg(target_os = "linux")]
    enum CleanupTimeoutPath {
        Exit,
        CancelledStartup,
        FailedStartup,
    }

    #[cfg(target_os = "linux")]
    async fn assert_lock_release_after_cleanup_timeout(path: CleanupTimeoutPath) {
        use std::{
            os::unix::fs::{DirBuilderExt, MetadataExt},
            process::Stdio,
        };

        use command_group::AsyncCommandGroup;
        use executors::executors::SpawnedChild;
        use utils::claude_transcript_restore::{ConversationLock, RestoreError};

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join("projects"))
            .unwrap();
        let uid = std::fs::metadata(root).unwrap().uid();
        let acquire = || {
            ConversationLock::acquire(
                root,
                Some(root),
                root,
                "11111111-1111-4111-8111-111111111111",
                uid,
            )
        };
        let lock = acquire().unwrap();
        let mut leader = tokio::process::Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .group_spawn()
            .unwrap();
        let group = leader.id().unwrap() as i32;
        let mut member = tokio::process::Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .process_group(group)
            .spawn()
            .unwrap();
        drop(leader.inner().stdin.take());
        assert!(leader.inner().wait().await.unwrap().success());

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations_for_tests(&pool).await.unwrap();
        let service = test_container(DBService { pool }, GitService::new());
        let pool = &service.db.pool;
        let workspace = Workspace::create(
            pool,
            &CreateWorkspace {
                branch: "main".into(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        let session = Session::create(
            pool,
            &CreateSession {
                executor: None,
                name: None,
            },
            Uuid::new_v4(),
            workspace.id,
        )
        .await
        .unwrap();
        let process = ExecutionProcess::create(
            pool,
            &CreateExecutionProcess {
                session_id: session.id,
                executor_action: ExecutorAction::new(
                    ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                        prompt: "fixture".into(),
                        executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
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
        let id = process.id;
        let store = Arc::new(MsgStore::new());
        let mut logs = store.get_receiver();
        service.msg_stores.write().await.insert(id, store);
        let mut spawned = SpawnedChild::from(leader);
        spawned.claude_lock = Some(lock);
        let tracked = TrackedChild {
            spawned,
            reaped: false,
            reaped_group: Some(group),
            cleanup_timed_out: false,
        };
        let monitor = match path {
            CleanupTimeoutPath::FailedStartup => {
                let error = service
                    .cleanup_failed_start(
                        id,
                        tracked,
                        ContainerError::Io(io::Error::other("missing Claude protocol pipe")),
                        None,
                    )
                    .await;
                assert!(matches!(
                    error,
                    ContainerError::GuardedStartCleanupFailed { .. }
                ));
                service.take_exit_monitor_handle(&id).await.unwrap()
            }
            CleanupTimeoutPath::Exit | CleanupTimeoutPath::CancelledStartup => {
                service.add_child_to_store(id, tracked).await;
                let startup = matches!(path, CleanupTimeoutPath::CancelledStartup).then(|| {
                    let startup = PendingStart::default();
                    startup.cancel.cancel();
                    startup.done.cancel();
                    startup
                });
                service.spawn_exit_monitor(&id, None, startup)
            }
        };

        let failure = tokio::time::timeout(Duration::from_secs(5), logs.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(failure, LogMsg::Stderr(message) if message.contains("process group still exists after leader reap"))
        );
        assert_eq!(
            ExecutionProcess::find_by_id(pool, id)
                .await
                .unwrap()
                .unwrap()
                .status,
            ExecutionProcessStatus::Running
        );
        assert!(matches!(acquire(), Err(RestoreError::Busy { .. })));
        drop(member.stdin.take());
        assert!(member.wait().await.unwrap().success());
        tokio::time::timeout(Duration::from_secs(5), monitor)
            .await
            .unwrap()
            .unwrap();
        assert!(acquire().is_ok());
        assert_eq!(
            ExecutionProcess::find_by_id(pool, id)
                .await
                .unwrap()
                .unwrap()
                .status,
            ExecutionProcessStatus::Failed
        );
    }

    #[tokio::test]
    async fn local_destructive_retry_classifies_post_reset_spawn_failure() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations_for_tests(&pool).await.unwrap();
        let db = DBService { pool };
        let temp = TempDir::new().unwrap();
        let source_repo_path = temp.path().join("source-repo");
        let workspace_root = temp.path().join("workspace");
        let git = GitService::new();
        git.initialize_repo_with_main_branch(&source_repo_path)
            .unwrap();
        let repo = Repo::find_or_create(&db.pool, &source_repo_path, "source repo")
            .await
            .unwrap();

        let workspace_id = Uuid::new_v4();
        Workspace::create(
            &db.pool,
            &CreateWorkspace {
                branch: "retry-call-site".to_string(),
                name: Some("retry call-site fixture".to_string()),
            },
            workspace_id,
        )
        .await
        .unwrap();
        WorkspaceRepo::create_many(
            &db.pool,
            workspace_id,
            &[CreateWorkspaceRepo {
                repo_id: repo.id,
                target_branch: "main".to_string(),
            }],
        )
        .await
        .unwrap();
        Workspace::update_container_ref(&db.pool, workspace_id, &workspace_root.to_string_lossy())
            .await
            .unwrap();
        let session = Session::create(
            &db.pool,
            &CreateSession {
                executor: Some("CODEX".to_string()),
                name: None,
            },
            Uuid::new_v4(),
            workspace_id,
        )
        .await
        .unwrap();

        let base_process = ExecutionProcess::create(
            &db.pool,
            &CreateExecutionProcess {
                session_id: session.id,
                executor_action: ExecutorAction::new(
                    ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                        prompt: "base turn".to_string(),
                        executor_config: ExecutorConfig::new(BaseCodingAgent::Codex),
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
        CodingAgentTurn::create(
            &db.pool,
            &CreateCodingAgentTurn {
                execution_process_id: base_process.id,
                prompt: Some("base turn".to_string()),
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        CodingAgentTurn::update_agent_session_id(&db.pool, base_process.id, "codex-thread")
            .await
            .unwrap();
        ExecutionProcess::update_completion(
            &db.pool,
            base_process.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE execution_processes SET created_at = datetime('now', '-2 seconds') WHERE id = ?")
            .bind(base_process.id)
            .execute(&db.pool)
            .await
            .unwrap();

        let reset_to_message_id = "assistant-message-to-retry".to_string();
        let retry_process = ExecutionProcess::create(
            &db.pool,
            &CreateExecutionProcess {
                session_id: session.id,
                executor_action: ExecutorAction::new(
                    ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
                        prompt: "turn being retried".to_string(),
                        session_id: "codex-thread".to_string(),
                        reset_to_message_id: None,
                        executor_config: ExecutorConfig::new(BaseCodingAgent::Codex),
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
        CodingAgentTurn::create(
            &db.pool,
            &CreateCodingAgentTurn {
                execution_process_id: retry_process.id,
                prompt: Some("turn being retried".to_string()),
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        CodingAgentTurn::update_agent_session_id(&db.pool, retry_process.id, "codex-thread")
            .await
            .unwrap();
        CodingAgentTurn::update_agent_message_id(&db.pool, retry_process.id, &reset_to_message_id)
            .await
            .unwrap();
        ExecutionProcess::update_completion(
            &db.pool,
            retry_process.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();

        let service = test_container(db.clone(), git);
        let mut missing_profile = ExecutorConfig::new(BaseCodingAgent::Codex);
        missing_profile.variant = Some("__MISSING_RETRY_CALL_SITE_TEST_PROFILE".to_string());
        let retry = RetryDispatchContext {
            process_id: retry_process.id,
            force_when_dirty: false,
            perform_git_reset: true,
            reset_to_message_id: Some(reset_to_message_id.clone()),
        };

        let error = CliExecutorDispatcher::dispatch(
            &service,
            &session,
            "retry this prompt",
            &missing_profile,
            Some(&retry),
        )
        .await
        .expect_err("the missing test profile must fail after the reset");
        assert!(
            error
                .downcast_ref::<DestructiveRetryResetAppliedError>()
                .is_some(),
            "the dispatcher must preserve that the destructive reset already completed"
        );

        let processes = ExecutionProcess::find_by_session_id(&db.pool, session.id, false)
            .await
            .unwrap();
        let dispatched = processes.last().unwrap();
        assert_ne!(dispatched.id, base_process.id);
        let ExecutorActionType::CodingAgentFollowUpRequest(request) =
            dispatched.executor_action().unwrap().typ()
        else {
            panic!("retry dispatch with session continuity must persist a follow-up");
        };
        assert_eq!(request.session_id, "codex-thread");
        assert_eq!(
            request.reset_to_message_id.as_deref(),
            Some(reset_to_message_id.as_str())
        );

        let log_path = utils::execution_logs::process_log_file_path(session.id, dispatched.id);
        std::fs::remove_file(&log_path).unwrap();
        for directory in log_path.ancestors().skip(1).take(3) {
            let _ = std::fs::remove_dir(directory);
        }
    }
}
