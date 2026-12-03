use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, Weak},
    time::Duration,
};

use anyhow::Result as AnyhowResult;
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use db::{
    DBService,
    models::{
        claude_session_link::ClaudeSessionLink,
        cli_pane_binding::{CliPaneBinding, is_codex_thread_id},
        coding_agent_turn::CodingAgentTurn,
        execution_process::{
            AntigravityContinuation, ExecutionProcess, ExecutionProcessRunReason,
            ExecutionProcessStatus,
        },
        session::Session,
        session_queued_message::{
            ABNORMAL_EXECUTOR_QUEUE_HOLD, QueuedMessageSource, QueuedMessageState,
            SessionQueuedMessage, StoreQueuedMessageResult,
        },
        workspace::Workspace,
        workspace_spawn_reservation::{SpawnReservationHolder, WorkspaceSpawnReservation},
    },
};
use executors::{
    executors::{
        antigravity::UNVERIFIED_CONVERSATION,
        claude::{RETRY_RESERVATION_TTL, RETRY_RESTORE_TIMEOUT},
    },
    profile::ExecutorConfig,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, watch};
use tokio_util::sync::CancellationToken;
use ts_rs::TS;
use uuid::Uuid;

use super::{
    claude_transcript_ingest::ClaudeTranscriptIngest,
    queued_message::{QueueMutation, QueueStatus, QueuedMessage, QueuedMessageError},
};

const DRAIN_INTERVAL: Duration = Duration::from_secs(1);
const RESUME_SIGNAL_ATTEMPTS: u32 = 3;
const RESUME_SIGNAL_RETRY_DELAY: Duration = Duration::from_millis(100);
const PASTING_STARTUP_GRACE: ChronoDuration = ChronoDuration::seconds(5);
const PASTE_ACK_HARD_CAP: ChronoDuration = ChronoDuration::minutes(15);
const RETRY_PREFLIGHT_RESERVATION_TTL: ChronoDuration = ChronoDuration::seconds(
    RETRY_RESTORE_TIMEOUT.as_secs() as i64 + WorkspaceSpawnReservation::DEFAULT_TTL.num_seconds(),
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidEvidence {
    ConfirmedResume(String),
    NoResumeArg,
    Ambiguous,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub pane_session_exists: bool,
    pub agent_running: Option<bool>,
    /// The CLI agent that owns the pane (`claude` or `codex`) when
    /// `agent_running` is `Some(true)`. `sid_evidence` is read from this
    /// agent's command line, and a paste may only go to this agent.
    pub agent_program: Option<String>,
    pub sid_evidence: SidEvidence,
    /// True when any authoritative tmux/process/DB component of the probe was
    /// unreadable. Lease derivation treats this as busy.
    pub probe_failed: bool,
    /// Used by cli-fresh discovery: `Some(true)` means exactly one live
    /// process of the pane's agent has `effective_dir` as its cwd, and it is
    /// the pane's process.
    pub only_active_claude_in_cwd: Option<bool>,
}

impl ProbeReport {
    pub fn failed() -> Self {
        Self {
            pane_session_exists: false,
            agent_running: None,
            agent_program: None,
            sid_evidence: SidEvidence::Unknown,
            probe_failed: true,
            only_active_claude_in_cwd: None,
        }
    }
}

#[async_trait]
pub trait CliWriterProbe: Send + Sync {
    async fn probe(
        &self,
        workspace_id: Uuid,
        effective_dir: &Path,
        expected_sid: Option<&str>,
        binding: Option<&CliPaneBinding>,
        check_cwd_uniqueness: bool,
    ) -> ProbeReport;
}

#[async_trait]
pub trait CliPasteTransport: Send + Sync {
    /// Paste `text` and submit it, only if `program` still owns the pane when
    /// the send lock is held. `program` is the agent the lease was derived
    /// for, so the lease probe and the delivery can never disagree about
    /// which agent receives the text. A guarded send also pins the pane ID.
    async fn paste_and_submit(
        &self,
        workspace_id: Uuid,
        program: &str,
        native_id: Option<&str>,
        guarded_pane: Option<&str>,
        text: &str,
    ) -> bool;
    async fn guarded_pane(
        &self,
        _workspace_id: Uuid,
        _native_id: Option<&str>,
    ) -> Option<GuardedPane> {
        Some(GuardedPane::Unguarded)
    }
    async fn resume_waiter_ready(&self, _workspace_id: Uuid) -> AnyhowResult<bool> {
        Ok(false)
    }
    async fn pane_alive(&self, workspace_id: Uuid) -> AnyhowResult<bool>;
    async fn agent_running(&self, workspace_id: Uuid) -> Option<bool>;
    async fn signal_resume_ready(
        &self,
        workspace_id: Uuid,
        sid: &str,
        attempt: Uuid,
    ) -> AnyhowResult<()>;
    async fn resume_state(
        &self,
        _binding: &CliPaneBinding,
    ) -> AnyhowResult<Option<QueuedResumeState>> {
        Ok(None)
    }
}

pub enum GuardedPane {
    Unguarded,
    Blocked,
    /// A Claude resume helper from an earlier BetterCoding build holds the pane.
    EarlierBuild,
    Confirmed(String),
}

pub const EARLIER_BUILD_RESUME_REASON: &str = "The CLI pane runs a Claude resume from an earlier BetterCoding build. Exit Claude in the pane, then use Restart.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuedResumeState {
    Pending,
    Blocked,
    Confirmed,
    Expired,
    Interrupted,
}

pub const INTERRUPTED_RESUME_REASON: &str =
    "The waiting pane or Claude resume helper exited before confirmation. Use Restart to retry.";

impl QueuedResumeState {
    fn park_reason(self) -> Option<&'static str> {
        match self {
            Self::Expired => Some(
                "The waiting pane did not consume the Claude resume signal. Use Restart to retry.",
            ),
            Self::Interrupted => Some(INTERRUPTED_RESUME_REASON),
            _ => None,
        }
    }
}

pub fn needs_retry_preflight(config: &ExecutorConfig) -> bool {
    cfg!(all(target_os = "linux", not(feature = "qa-mode")))
        && config.executor == executors::executors::BaseCodingAgent::ClaudeCode
}

pub type PreparedRetry = Box<
    dyn FnOnce(
            CancellationToken,
            watch::Sender<Option<Uuid>>,
            chrono::DateTime<Utc>,
        ) -> futures::future::BoxFuture<'static, AnyhowResult<ExecutionProcess>>
        + Send,
>;

/// Deployment-owned executor bridge. The trait lives in services so
/// `CliCollabService` never imports local-deployment; the local implementation
/// reuses `ContainerService::start_execution` and its normal bookkeeping.
#[async_trait]
pub trait CliExecutorDispatcher: Send + Sync {
    async fn dispatch(
        &self,
        session: &Session,
        prompt: &str,
        executor_config: &ExecutorConfig,
        retry: Option<&RetryDispatchContext>,
    ) -> AnyhowResult<ExecutionProcess>;

    async fn prepare_retry(
        &self,
        _session: &Session,
        _prompt: &str,
        _executor_config: &ExecutorConfig,
        _retry: &RetryDispatchContext,
        _cancel: CancellationToken,
    ) -> AnyhowResult<Option<PreparedRetry>> {
        Ok(None)
    }

    /// Report a successful child spawn before doing any further startup work.
    async fn dispatch_cancellable(
        &self,
        session: &Session,
        prompt: &str,
        executor_config: &ExecutorConfig,
        retry: Option<&RetryDispatchContext>,
        _cancel: CancellationToken,
        _spawned: watch::Sender<Option<Uuid>>,
    ) -> AnyhowResult<ExecutionProcess> {
        self.dispatch(session, prompt, executor_config, retry).await
    }
}

const RESTORE_QUEUE_HOLD: &str =
    "Claude transcript restore refused; resolve the transcript and retry the prompt";

fn transcript_restore_failure(error: &anyhow::Error) -> Option<&str> {
    use executors::executors::ExecutorError;

    use super::container::ContainerError;

    error.chain().find_map(|source| {
        if let Some(ExecutorError::ClaudeTranscriptRestore(reason)) =
            source.downcast_ref::<ExecutorError>()
        {
            return Some(reason.as_str());
        }
        match source.downcast_ref::<ContainerError>() {
            Some(ContainerError::ExecutorError(ExecutorError::ClaudeTranscriptRestore(reason))) => {
                Some(reason.as_str())
            }
            _ => None,
        }
    })
}

pub const DESTRUCTIVE_RETRY_START_FAILURE_REASON: &str =
    "Git reset completed, but the executor failed to start; message queued for retry";

#[derive(Debug, Error)]
#[error("executor start failed after destructive retry reset: {source}")]
pub struct DestructiveRetryResetAppliedError {
    #[source]
    source: anyhow::Error,
}

impl DestructiveRetryResetAppliedError {
    pub fn new(source: anyhow::Error) -> Self {
        Self { source }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryDispatchContext {
    pub process_id: Uuid,
    pub force_when_dirty: bool,
    pub perform_git_reset: bool,
    pub reset_to_message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterLease {
    Executor,
    /// `claude_session_id` is the agent's own session id (a Codex thread id
    /// for Codex); `program` is the pane agent the paste must reach.
    Cli {
        claude_session_id: Option<String>,
        program: String,
        guarded_pane: Option<String>,
    },
    CliAmbiguous,
    Free,
    Busy,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DispatchOutcome {
    Started { execution_process: ExecutionProcess },
    Queued { status: QueueStatus },
    RoutedToCli { delivery: QueueStatus },
    Conflict { status: QueueStatus },
}

#[derive(Debug, Error)]
pub enum CliCollabError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Queue(#[from] QueuedMessageError),
    #[error(transparent)]
    Serialize(#[from] serde_json::Error),
    #[error("session {0} has no workspace")]
    WorkspaceMissing(Uuid),
    #[error("Claude transcript restore failed: {0}")]
    ClaudeTranscriptRestore(String),
    #[error("Claude retry preflight failed: {0}")]
    RetryPreflight(String),
    #[error("{0}")]
    FollowUpNotSupported(String),
    #[error(transparent)]
    InvalidPrompt(#[from] executors::executors::ExecutorError),
    #[error("queued message {0} lost its executor dispatch claim")]
    ExecutorClaimLost(Uuid),
    #[error("executor dispatch task failed: {0}")]
    DispatchTask(#[from] tokio::task::JoinError),
    #[error("executor {execution_id} startup failed after spawn: {source}")]
    ExecutorStartupAfterSpawn {
        execution_id: Uuid,
        #[source]
        source: anyhow::Error,
    },
    #[error("queued message {0} lost its CLI paste claim")]
    PasteClaimLost(Uuid),
    #[error("CLI transport failed for workspace {workspace_id}: {source}")]
    Transport {
        workspace_id: Uuid,
        #[source]
        source: anyhow::Error,
    },
}

pub struct CliCollabService {
    db: DBService,
    probe: Arc<dyn CliWriterProbe>,
    transport: Arc<dyn CliPasteTransport>,
    dispatcher: Arc<dyn CliExecutorDispatcher>,
    ingest: Option<Arc<ClaudeTranscriptIngest>>,
    session_locks: Mutex<HashMap<Uuid, Weak<Mutex<()>>>>,
    resume_signaled_bindings: Mutex<HashSet<Uuid>>,
    executor_claim_owner: String,
    paste_claim_owner: String,
    notify: Notify,
    routing_disabled: bool,
    #[cfg(debug_assertions)]
    fixture_finish_drains: Mutex<HashSet<Uuid>>,
    shutdown: CancellationToken,
}

impl CliCollabService {
    pub fn spawn(
        db: DBService,
        probe: Arc<dyn CliWriterProbe>,
        transport: Arc<dyn CliPasteTransport>,
        dispatcher: Arc<dyn CliExecutorDispatcher>,
        ingest: Option<Arc<ClaudeTranscriptIngest>>,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        let routing_disabled = !utils::feature_flags::cli_handover_enabled();
        let service = Arc::new(Self {
            db,
            probe,
            transport,
            dispatcher,
            ingest,
            session_locks: Mutex::new(HashMap::new()),
            resume_signaled_bindings: Mutex::new(HashSet::new()),
            executor_claim_owner: Uuid::new_v4().to_string(),
            paste_claim_owner: Uuid::new_v4().to_string(),
            notify: Notify::new(),
            routing_disabled,
            #[cfg(debug_assertions)]
            fixture_finish_drains: Mutex::new(HashSet::new()),
            shutdown,
        });
        // With routing disabled the drain loop has nothing to dispatch and the
        // ingest wakeup has nothing to observe, so neither task is spawned at
        // all. Previously `run_drain` ran unconditionally and woke on every
        // notify even when the gate rejected everything it found.
        if routing_disabled {
            tracing::info!(
                flag = utils::feature_flags::CLI_HANDOVER_ENV,
                "CLI collaboration routing is disabled; no drain or ingest-wakeup task started"
            );
            return service;
        }
        tokio::spawn(service.clone().run_drain());
        if let Some(ingest) = &service.ingest {
            let updates = ingest.subscribe();
            tokio::spawn(service.clone().run_ingest_wakeup(updates));
        }
        service
    }

    pub fn wake_after_cli_reservation_release(&self) {
        self.notify.notify_one();
    }

    pub async fn session_lock(&self, session_id: Uuid) -> Arc<Mutex<()>> {
        let mut locks = self.session_locks.lock().await;
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&session_id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(session_id, Arc::downgrade(&lock));
        lock
    }

    #[cfg(test)]
    pub async fn derive_lease(&self, session: &Session) -> WriterLease {
        let lock = self.session_lock(session.id).await;
        let _guard = lock.lock().await;
        self.derive_lease_locked(session).await
    }

    async fn derive_lease_locked(&self, session: &Session) -> WriterLease {
        self.probe_writer_lease(session, true).await
    }

    async fn probe_writer_lease(&self, session: &Session, park_failed_resume: bool) -> WriterLease {
        match ExecutionProcess::has_running_coding_agent_for_session(&self.db.pool, session.id)
            .await
        {
            Ok(true) => return WriterLease::Executor,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(?error, session_id = %session.id, "executor lease probe failed closed");
                return WriterLease::Busy;
            }
        }

        let binding = match CliPaneBinding::find_active_for_workspace(
            &self.db.pool,
            session.workspace_id,
        )
        .await
        {
            Ok(binding) => binding,
            Err(error) => {
                tracing::warn!(?error, session_id = %session.id, "pane binding probe failed closed");
                return WriterLease::Busy;
            }
        };
        let workspace = match Workspace::find_by_id(&self.db.pool, session.workspace_id).await {
            Ok(Some(workspace)) => workspace,
            Ok(None) => return WriterLease::Busy,
            Err(error) => {
                tracing::warn!(?error, session_id = %session.id, "workspace lease probe failed closed");
                return WriterLease::Busy;
            }
        };
        let Some(effective_dir) = workspace
            .container_ref
            .as_deref()
            .and_then(|root| session.effective_working_dir(Path::new(root)))
        else {
            return WriterLease::Busy;
        };
        let expected_sid = match self.expected_sid(session.id).await {
            Ok(sid) => sid,
            Err(error) => {
                tracing::warn!(?error, session_id = %session.id, "sid lease probe failed closed");
                return WriterLease::Busy;
            }
        };
        // Resolve a terminal receipt even when tmux cannot read the selected pane.
        let resume_state = if let Some(binding) = &binding {
            self.transport
                .resume_state(binding)
                .await
                .inspect_err(|error| {
                    tracing::warn!(
                        %error,
                        session_id = %session.id,
                        attempt_id = %binding.id,
                        "could not resolve CLI resume receipt"
                    );
                })
        } else {
            Ok(None)
        };
        if park_failed_resume
            && let Ok(Some(state)) = resume_state.as_ref()
            && let Some(reason) = state.park_reason()
            && binding
                .as_ref()
                .is_some_and(|binding| binding.session_id == session.id)
            && let Err(error) = self.park_resume(session.id, reason).await
        {
            tracing::warn!(%error, session_id = %session.id, "could not record failed CLI resume");
        }
        let report = self
            .probe
            .probe(
                session.workspace_id,
                &effective_dir,
                expected_sid.as_deref(),
                binding.as_ref(),
                false,
            )
            .await;
        if report.probe_failed {
            return WriterLease::Busy;
        }
        if !report.pane_session_exists {
            return WriterLease::Free;
        }
        let Ok(resume_state) = resume_state else {
            return WriterLease::Busy;
        };
        if matches!(
            resume_state,
            Some(
                QueuedResumeState::Blocked
                    | QueuedResumeState::Pending
                    | QueuedResumeState::Expired
                    | QueuedResumeState::Interrupted
            )
        ) {
            return WriterLease::CliAmbiguous;
        }
        let guarded_sid = expected_sid.as_deref().filter(|_| {
            report.agent_running == Some(true)
                && report.agent_program.as_deref() == Some("claude")
                && binding
                    .as_ref()
                    .is_some_and(|binding| binding.session_id == session.id)
        });
        let guarded_pane = match self
            .transport
            .guarded_pane(session.workspace_id, guarded_sid)
            .await
        {
            None => return WriterLease::Busy,
            Some(GuardedPane::Blocked) => return WriterLease::CliAmbiguous,
            Some(GuardedPane::EarlierBuild) => {
                if park_failed_resume
                    && binding
                        .as_ref()
                        .is_some_and(|binding| binding.session_id == session.id)
                    && let Err(error) = self
                        .park_resume(session.id, EARLIER_BUILD_RESUME_REASON)
                        .await
                {
                    tracing::warn!(%error, session_id = %session.id, "could not record an earlier-build CLI resume");
                }
                return WriterLease::CliAmbiguous;
            }
            Some(GuardedPane::Unguarded) => None,
            Some(GuardedPane::Confirmed(pane)) => Some(pane),
        };
        // The Claude helper confirms after it verifies Claude. A Codex pane confirms before exec.
        let claude_binding = binding
            .as_ref()
            .and_then(|binding| binding.claude_session_id.as_deref())
            .is_some_and(|sid| !is_codex_thread_id(sid));
        match report.agent_running {
            None => return WriterLease::Busy,
            Some(false) if claude_binding && resume_state == Some(QueuedResumeState::Confirmed) => {
                return WriterLease::Free;
            }
            Some(false) => {
                match self
                    .transport
                    .resume_waiter_ready(session.workspace_id)
                    .await
                {
                    Ok(true) => return WriterLease::CliAmbiguous,
                    Err(_) => return WriterLease::Busy,
                    Ok(false) => {}
                }
                let handoff_pending = match binding.as_ref() {
                    Some(binding) => self
                        .resume_signaled_bindings
                        .lock()
                        .await
                        .contains(&binding.id),
                    None => false,
                };
                return if handoff_pending {
                    WriterLease::CliAmbiguous
                } else {
                    WriterLease::Free
                };
            }
            Some(true) => {
                if let Some(binding) = binding.as_ref() {
                    self.resume_signaled_bindings
                        .lock()
                        .await
                        .remove(&binding.id);
                }
            }
        }
        let Some(program) = report.agent_program else {
            return WriterLease::Busy;
        };

        if session.executor.as_deref() == Some("ANTIGRAVITY") {
            return WriterLease::CliAmbiguous;
        }
        let Some(binding) = binding.filter(|binding| binding.session_id == session.id) else {
            return WriterLease::CliAmbiguous;
        };
        match (expected_sid.as_deref(), &report.sid_evidence) {
            (Some(expected), SidEvidence::ConfirmedResume(observed)) if expected == observed => {
                WriterLease::Cli {
                    claude_session_id: Some(expected.to_string()),
                    program,
                    guarded_pane,
                }
            }
            (None, SidEvidence::NoResumeArg) if binding.claude_session_id.is_none() => {
                WriterLease::Cli {
                    claude_session_id: None,
                    program,
                    guarded_pane: None,
                }
            }
            _ => WriterLease::CliAmbiguous,
        }
    }

    async fn expected_sid(&self, session_id: Uuid) -> Result<Option<String>, sqlx::Error> {
        if let Some(info) =
            CodingAgentTurn::find_latest_session_info(&self.db.pool, session_id).await?
        {
            return Ok(Some(info.session_id));
        }
        Ok(
            ClaudeSessionLink::find_latest_for_session(&self.db.pool, session_id)
                .await?
                .map(|link| link.claude_session_id),
        )
    }

    pub async fn dispatch_gate(
        self: &Arc<Self>,
        session: &Session,
        prompt: String,
        executor_config: ExecutorConfig,
        source: QueuedMessageSource,
        replace: bool,
    ) -> Result<DispatchOutcome, CliCollabError> {
        self.dispatch_gate_with_context(session, prompt, executor_config, source, replace, None)
            .await
    }

    pub async fn dispatch_retry(
        self: &Arc<Self>,
        session: &Session,
        prompt: String,
        executor_config: ExecutorConfig,
        source: QueuedMessageSource,
        replace: bool,
        retry: RetryDispatchContext,
    ) -> Result<DispatchOutcome, CliCollabError> {
        self.dispatch_gate_with_context(
            session,
            prompt,
            executor_config,
            source,
            replace,
            Some(retry),
        )
        .await
    }

    async fn dispatch_gate_with_context(
        self: &Arc<Self>,
        session: &Session,
        prompt: String,
        executor_config: ExecutorConfig,
        source: QueuedMessageSource,
        replace: bool,
        dispatch_context: Option<RetryDispatchContext>,
    ) -> Result<DispatchOutcome, CliCollabError> {
        executor_config.executor.validate_prompt(&prompt)?;
        let guard = self.session_lock(session.id).await.lock_owned().await;
        if dispatch_context.is_some() && needs_retry_preflight(&executor_config) {
            let existing = SessionQueuedMessage::find_active(&self.db.pool, session.id).await?;
            if let Some(row) = &existing
                && (!replace || row.state != QueuedMessageState::Queued)
            {
                return Ok(DispatchOutcome::Conflict {
                    status: Self::status_from_row(row.clone())?,
                });
            }
            let outcome = self
                .dispatch_executor_supervised(
                    session,
                    prompt,
                    executor_config,
                    dispatch_context,
                    source,
                    existing,
                    replace,
                    guard,
                )
                .await?;
            if matches!(outcome, DispatchOutcome::Queued { .. }) {
                self.notify.notify_one();
            }
            return Ok(outcome);
        }
        let existing = self
            .prepare_existing_slot(
                session.id,
                &prompt,
                &executor_config,
                dispatch_context.as_ref(),
                source,
                replace,
            )
            .await?;
        let existing = match existing {
            PreparedSlot::None => None,
            PreparedSlot::Stored(row) => Some(row),
            PreparedSlot::Conflict(status) => {
                return Ok(DispatchOutcome::Conflict { status });
            }
        };

        let lease = self.derive_lease_locked(session).await;
        let outcome = match lease {
            WriterLease::Executor | WriterLease::CliAmbiguous | WriterLease::Busy => {
                self.queue_or_status(
                    session.id,
                    &prompt,
                    &executor_config,
                    dispatch_context.as_ref(),
                    source,
                    existing,
                )
                .await?
            }
            WriterLease::Cli { .. } if dispatch_context.is_some() => {
                self.queue_or_status(
                    session.id,
                    &prompt,
                    &executor_config,
                    dispatch_context.as_ref(),
                    source,
                    existing,
                )
                .await?
            }
            WriterLease::Cli {
                claude_session_id,
                program,
                guarded_pane,
            } if !self.routing_disabled => {
                let row = match existing {
                    Some(row) => row,
                    None => {
                        self.store_slot(session.id, &prompt, &executor_config, None, source, false)
                            .await?
                    }
                };
                self.paste_slot(
                    session,
                    row,
                    claude_session_id.as_deref(),
                    &program,
                    guarded_pane.as_deref(),
                )
                .await?
            }
            WriterLease::Cli { .. } => {
                self.queue_or_status(
                    session.id,
                    &prompt,
                    &executor_config,
                    dispatch_context.as_ref(),
                    source,
                    existing,
                )
                .await?
            }
            WriterLease::Free => {
                self.dispatch_executor_supervised(
                    session,
                    prompt,
                    executor_config,
                    dispatch_context,
                    source,
                    existing,
                    false,
                    guard,
                )
                .await?
            }
        };
        if matches!(outcome, DispatchOutcome::Queued { .. }) {
            self.notify.notify_one();
        }
        Ok(outcome)
    }

    pub async fn queue_message(
        &self,
        session: &Session,
        prompt: String,
        executor_config: ExecutorConfig,
        source: QueuedMessageSource,
        replace: bool,
    ) -> Result<QueueMutation, CliCollabError> {
        let lock = self.session_lock(session.id).await;
        let _guard = lock.lock().await;
        let result = self
            .store_slot_result(session.id, &prompt, &executor_config, None, source, replace)
            .await?;
        let outcome = match result {
            StoreQueuedMessageResult::Stored(row) => {
                QueueMutation::Stored(Self::status_from_row(row)?)
            }
            StoreQueuedMessageResult::Conflict(row) => {
                QueueMutation::Conflict(Self::status_from_row(row)?)
            }
        };
        if matches!(outcome, QueueMutation::Stored(_)) {
            self.notify.notify_one();
        }
        Ok(outcome)
    }

    pub async fn cancel_queued(&self, session_id: Uuid) -> Result<QueueMutation, CliCollabError> {
        let lock = self.session_lock(session_id).await;
        let _guard = lock.lock().await;
        match db::models::session_queued_message::SessionQueuedMessage::cancel_queued(
            &self.db.pool,
            session_id,
        )
        .await?
        {
            db::models::session_queued_message::CancelQueuedMessageResult::Empty
            | db::models::session_queued_message::CancelQueuedMessageResult::Cancelled(_) => {
                Ok(QueueMutation::Stored(QueueStatus::Empty))
            }
            db::models::session_queued_message::CancelQueuedMessageResult::Conflict(row) => {
                Ok(QueueMutation::Conflict(Self::status_from_row(row)?))
            }
        }
    }

    async fn status(&self, session_id: Uuid) -> Result<QueueStatus, CliCollabError> {
        match SessionQueuedMessage::find_active(&self.db.pool, session_id).await? {
            Some(row) => Self::status_from_row(row),
            None => Ok(QueueStatus::Empty),
        }
    }

    async fn prepare_existing_slot(
        &self,
        session_id: Uuid,
        prompt: &str,
        executor_config: &ExecutorConfig,
        dispatch_context: Option<&RetryDispatchContext>,
        source: QueuedMessageSource,
        replace: bool,
    ) -> Result<PreparedSlot, CliCollabError> {
        let Some(active) = SessionQueuedMessage::find_active(&self.db.pool, session_id).await?
        else {
            return Ok(PreparedSlot::None);
        };
        if !replace || active.state != QueuedMessageState::Queued {
            return Ok(PreparedSlot::Conflict(Self::status_from_row(active)?));
        }
        Ok(PreparedSlot::Stored(
            self.store_slot(
                session_id,
                prompt,
                executor_config,
                dispatch_context,
                source,
                true,
            )
            .await?,
        ))
    }

    async fn queue_or_status(
        &self,
        session_id: Uuid,
        prompt: &str,
        executor_config: &ExecutorConfig,
        dispatch_context: Option<&RetryDispatchContext>,
        source: QueuedMessageSource,
        existing: Option<SessionQueuedMessage>,
    ) -> Result<DispatchOutcome, CliCollabError> {
        let row = match existing {
            Some(row) => row,
            None => {
                self.store_slot(
                    session_id,
                    prompt,
                    executor_config,
                    dispatch_context,
                    source,
                    false,
                )
                .await?
            }
        };
        Ok(DispatchOutcome::Queued {
            status: Self::status_from_row(row)?,
        })
    }

    async fn store_slot(
        &self,
        session_id: Uuid,
        prompt: &str,
        executor_config: &ExecutorConfig,
        dispatch_context: Option<&RetryDispatchContext>,
        source: QueuedMessageSource,
        replace: bool,
    ) -> Result<SessionQueuedMessage, CliCollabError> {
        match self
            .store_slot_result(
                session_id,
                prompt,
                executor_config,
                dispatch_context,
                source,
                replace,
            )
            .await?
        {
            StoreQueuedMessageResult::Stored(row) | StoreQueuedMessageResult::Conflict(row) => {
                Ok(row)
            }
        }
    }

    async fn store_slot_result(
        &self,
        session_id: Uuid,
        prompt: &str,
        executor_config: &ExecutorConfig,
        dispatch_context: Option<&RetryDispatchContext>,
        source: QueuedMessageSource,
        replace: bool,
    ) -> Result<StoreQueuedMessageResult, CliCollabError> {
        executor_config.executor.validate_prompt(prompt)?;
        let config = serde_json::to_string(executor_config)?;
        let dispatch_context = dispatch_context.map(serde_json::to_string).transpose()?;
        Ok(SessionQueuedMessage::store_with_context(
            &self.db.pool,
            session_id,
            prompt,
            Some(&config),
            dispatch_context.as_deref(),
            source,
            replace,
        )
        .await?)
    }

    async fn paste_slot(
        &self,
        session: &Session,
        row: SessionQueuedMessage,
        claude_session_id: Option<&str>,
        program: &str,
        guarded_pane: Option<&str>,
    ) -> Result<DispatchOutcome, CliCollabError> {
        let Some(claimed) = SessionQueuedMessage::claim_for_paste(
            &self.db.pool,
            row.id,
            claude_session_id,
            &self.paste_claim_owner,
        )
        .await?
        else {
            return Ok(DispatchOutcome::Conflict {
                status: self.status(session.id).await?,
            });
        };
        if self
            .transport
            .paste_and_submit(
                session.workspace_id,
                program,
                claude_session_id,
                guarded_pane,
                &claimed.prompt,
            )
            .await
        {
            if !SessionQueuedMessage::mark_pasted(
                &self.db.pool,
                claimed.id,
                &self.paste_claim_owner,
            )
            .await?
            {
                return Err(CliCollabError::PasteClaimLost(claimed.id));
            }
            let status = self.status(session.id).await?;
            Ok(DispatchOutcome::RoutedToCli { delivery: status })
        } else {
            SessionQueuedMessage::requeue(
                &self.db.pool,
                claimed.id,
                Some("CLI paste failed; queued for retry"),
            )
            .await?;
            Ok(DispatchOutcome::Queued {
                status: self.status(session.id).await?,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_executor_supervised(
        self: &Arc<Self>,
        session: &Session,
        prompt: String,
        executor_config: ExecutorConfig,
        dispatch_context: Option<RetryDispatchContext>,
        source: QueuedMessageSource,
        existing: Option<SessionQueuedMessage>,
        replace_after_preflight: bool,
        guard: OwnedMutexGuard<()>,
    ) -> Result<DispatchOutcome, CliCollabError> {
        let cancel = CancellationToken::new();
        let cancel_on_drop = cancel.clone().drop_guard();
        let service = self.clone();
        let session = session.clone();
        let result = tokio::spawn(async move {
            let _guard = guard;
            service
                .dispatch_executor_locked(
                    &session,
                    &prompt,
                    &executor_config,
                    dispatch_context.as_ref(),
                    source,
                    existing,
                    replace_after_preflight,
                    cancel,
                )
                .await
        })
        .await?;
        cancel_on_drop.disarm();
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_executor_locked(
        &self,
        session: &Session,
        prompt: &str,
        executor_config: &ExecutorConfig,
        dispatch_context: Option<&RetryDispatchContext>,
        source: QueuedMessageSource,
        existing: Option<SessionQueuedMessage>,
        replace_after_preflight: bool,
        cancel: CancellationToken,
    ) -> Result<DispatchOutcome, CliCollabError> {
        let guarded_retry = dispatch_context.filter(|_| needs_retry_preflight(executor_config));
        let defer = |existing: Option<SessionQueuedMessage>| async move {
            if guarded_retry.is_some()
                && let Some(row) = &existing
            {
                return Ok(DispatchOutcome::Conflict {
                    status: Self::status_from_row(row.clone())?,
                });
            }
            self.queue_or_status(
                session.id,
                prompt,
                executor_config,
                dispatch_context,
                source,
                existing,
            )
            .await
        };
        let ttl = if guarded_retry.is_some() {
            RETRY_PREFLIGHT_RESERVATION_TTL
        } else {
            WorkspaceSpawnReservation::DEFAULT_TTL
        };
        let reservation = match WorkspaceSpawnReservation::acquire_at(
            &self.db.pool,
            session.workspace_id,
            SpawnReservationHolder::Executor,
            Utc::now(),
            ttl,
        )
        .await
        {
            Ok(Some(reservation)) => reservation,
            Ok(None) => return defer(existing).await,
            Err(error) => {
                tracing::warn!(?error, session_id = %session.id, "spawn reservation failed closed");
                return defer(existing).await;
            }
        };

        // The reservation can follow a newer CLI launch than the caller's Free lease.
        if !matches!(
            self.probe_writer_lease(session, guarded_retry.is_none())
                .await,
            WriterLease::Free
        ) {
            WorkspaceSpawnReservation::release(
                &self.db.pool,
                session.workspace_id,
                &reservation.fence,
            )
            .await?;
            return defer(existing).await;
        }

        let claim = async {
            if executor_config.executor.requires_verified_cli_identity()
                && matches!(
                    ExecutionProcess::antigravity_continuation(&self.db.pool, session.id).await?,
                    AntigravityContinuation::Unverified
                        | AntigravityContinuation::PendingCliFirstTurn
                )
            {
                if let Some(row) = &existing {
                    SessionQueuedMessage::set_failure_reason_for_snapshot(
                        &self.db.pool,
                        row,
                        UNVERIFIED_CONVERSATION,
                    )
                    .await?;
                }
                return Err(CliCollabError::FollowUpNotSupported(
                    UNVERIFIED_CONVERSATION.into(),
                ));
            }
            if let Some(retry) = guarded_retry {
                let launch = self
                    .dispatcher
                    .prepare_retry(session, prompt, executor_config, retry, cancel.clone())
                    .await
                    .map_err(|error| match transcript_restore_failure(&error) {
                        Some(reason) => CliCollabError::ClaudeTranscriptRestore(reason.to_owned()),
                        None => CliCollabError::RetryPreflight(error.to_string()),
                    })?;
                let mut tx = self.db.pool.begin_with("BEGIN IMMEDIATE").await?;
                if cancel.is_cancelled() {
                    return Err(CliCollabError::RetryPreflight("request cancelled".into()));
                }
                let expires_at = reservation
                    .renew_executor(&mut *tx, RETRY_RESERVATION_TTL)
                    .await?
                    .ok_or_else(|| {
                        CliCollabError::RetryPreflight("executor reservation expired".into())
                    })?;
                let claimed = match &existing {
                    Some(row) if replace_after_preflight => {
                        let config = serde_json::to_string(executor_config)?;
                        let context = serde_json::to_string(retry)?;
                        SessionQueuedMessage::replace_and_claim_for_executor(
                            &mut tx,
                            row.id,
                            prompt,
                            &config,
                            Some(&context),
                            source,
                            &self.executor_claim_owner,
                        )
                        .await?
                    }
                    Some(row) => {
                        SessionQueuedMessage::claim_retry_for_executor(
                            &mut tx,
                            row.id,
                            &self.executor_claim_owner,
                        )
                        .await?
                    }
                    None => None,
                };
                if existing.is_some() && claimed.is_none() {
                    tx.rollback().await?;
                } else {
                    tx.commit().await?;
                }
                Ok((launch.map(|launch| (launch, expires_at)), claimed))
            } else {
                let claimed = match &existing {
                    Some(row) => {
                        SessionQueuedMessage::claim_for_executor(
                            &self.db.pool,
                            row.id,
                            &self.executor_claim_owner,
                        )
                        .await?
                    }
                    None => None,
                };
                Ok((None, claimed))
            }
        }
        .await;
        let (prepared, claimed) = match claim {
            Ok(result) if existing.is_none() || result.1.is_some() => result,
            result => {
                WorkspaceSpawnReservation::release(
                    &self.db.pool,
                    session.workspace_id,
                    &reservation.fence,
                )
                .await?;
                if let Err(CliCollabError::ClaudeTranscriptRestore(_)) = &result
                    && let Some(row) = &existing
                    && row.prompt == prompt
                    && row
                        .parsed_executor_config()
                        .is_ok_and(|config| config.as_ref() == Some(executor_config))
                    && row
                        .dispatch_context
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()
                        .is_ok_and(|context: Option<RetryDispatchContext>| {
                            context.as_ref() == guarded_retry
                        })
                {
                    SessionQueuedMessage::set_failure_reason_for_snapshot(
                        &self.db.pool,
                        row,
                        RESTORE_QUEUE_HOLD,
                    )
                    .await?;
                }
                result?;
                return Ok(DispatchOutcome::Conflict {
                    status: self.status(session.id).await?,
                });
            }
        };

        let (spawn_notice, mut spawned) = watch::channel(None);
        let dispatch = match prepared {
            Some((launch, expires_at)) => launch(cancel.clone(), spawn_notice.clone(), expires_at),
            None => self.dispatcher.dispatch_cancellable(
                session,
                prompt,
                executor_config,
                dispatch_context,
                cancel.clone(),
                spawn_notice.clone(),
            ),
        };
        tokio::pin!(dispatch);
        let early_result = if cancel.is_cancelled() {
            Some(Err(super::container::ContainerError::from(
                executors::executors::ExecutorError::StartCancelled,
            )
            .into()))
        } else {
            tokio::select! {
                biased;
                _ = spawned.changed() => None,
                result = &mut dispatch => Some(result),
            }
        };
        let execution_id = *spawned.borrow();
        // shortcut: a cancel between spawn and the first prompt write loses that prompt, upgrade with a delivery-uncertain state
        let settlement = if let Some(row) = &claimed
            && (execution_id.is_some() || early_result.as_ref().is_some_and(Result::is_ok))
        {
            self.consume_executor_claim(row.id).await
        } else {
            Ok(())
        };
        let dispatched = match early_result {
            Some(result) => result,
            None => dispatch.await,
        };
        if let Err(error) = WorkspaceSpawnReservation::release(
            &self.db.pool,
            session.workspace_id,
            &reservation.fence,
        )
        .await
        {
            tracing::warn!(?error, workspace_id = %session.workspace_id, "failed to release executor spawn reservation");
        }

        if let Some(execution_id) = execution_id {
            let result = match settlement {
                Ok(()) => dispatched,
                Err(error) => Err(error.into()),
            };
            return result
                .map(|execution_process| DispatchOutcome::Started { execution_process })
                .map_err(|source| CliCollabError::ExecutorStartupAfterSpawn {
                    execution_id,
                    source,
                });
        }

        settlement?;
        match dispatched {
            Ok(execution_process) => Ok(DispatchOutcome::Started { execution_process }),
            Err(error) => {
                tracing::warn!(?error, session_id = %session.id, "executor dispatch failed; preserving prompt in queue");
                let destructive_reset_applied = error
                    .downcast_ref::<DestructiveRetryResetAppliedError>()
                    .is_some();
                let cancelled = cancel.is_cancelled()
                    || error.chain().any(|source| {
                        matches!(
                            source.downcast_ref::<super::container::ContainerError>(),
                            Some(super::container::ContainerError::ExecutorError(
                                executors::executors::ExecutorError::StartCancelled
                            ))
                        )
                    });
                let restore_failure = (!cancelled)
                    .then(|| transcript_restore_failure(&error))
                    .flatten();
                let failure_reason = if cancelled {
                    ABNORMAL_EXECUTOR_QUEUE_HOLD
                } else if restore_failure.is_some() {
                    RESTORE_QUEUE_HOLD
                } else if destructive_reset_applied {
                    DESTRUCTIVE_RETRY_START_FAILURE_REASON
                } else {
                    "executor start failed; queued for retry"
                };
                if let Some(row) = claimed {
                    if !SessionQueuedMessage::requeue(&self.db.pool, row.id, Some(failure_reason))
                        .await?
                    {
                        return Err(CliCollabError::ExecutorClaimLost(row.id));
                    }
                } else {
                    let config = serde_json::to_string(executor_config)?;
                    let context = dispatch_context.map(serde_json::to_string).transpose()?;
                    let reason =
                        (restore_failure.is_some() || destructive_reset_applied || cancelled)
                            .then_some(failure_reason);
                    SessionQueuedMessage::insert_with_context(
                        &self.db.pool,
                        session.id,
                        prompt,
                        Some(&config),
                        context.as_deref(),
                        source,
                        reason,
                    )
                    .await?;
                }
                if let Some(reason) = restore_failure {
                    return Err(CliCollabError::ClaudeTranscriptRestore(reason.to_owned()));
                }
                Ok(DispatchOutcome::Queued {
                    status: self.status(session.id).await?,
                })
            }
        }
    }

    async fn consume_executor_claim(&self, id: Uuid) -> Result<(), CliCollabError> {
        let mut delays = [50, 100, 200, 400].into_iter();
        loop {
            match SessionQueuedMessage::mark_consumed(&self.db.pool, id, &self.executor_claim_owner)
                .await
            {
                Ok(true) => return Ok(()),
                Ok(false) => return Err(CliCollabError::ExecutorClaimLost(id)),
                Err(error) => {
                    let Some(delay) = delays.next() else {
                        tracing::warn!(queue_id = %id, %error, "Continuing executor claim settlement in the background");
                        self.retry_executor_claim_consumption(id);
                        return Err(error.into());
                    };
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
            }
        }
    }

    fn retry_executor_claim_consumption(&self, id: Uuid) {
        let db = self.db.clone();
        let owner = self.executor_claim_owner.clone();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            let mut delay = Duration::from_secs(1);
            loop {
                let result = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    result = async {
                        tokio::time::sleep(delay).await;
                        SessionQueuedMessage::mark_consumed(&db.pool, id, &owner).await
                    } => result,
                };
                match result {
                    Ok(true) => return,
                    Ok(false) => {
                        tracing::warn!(queue_id = %id, "Executor claim no longer belongs to settlement task");
                        return;
                    }
                    Err(error) => {
                        tracing::debug!(queue_id = %id, %error, "Executor claim settlement will retry");
                    }
                }
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        });
    }

    fn status_from_row(row: SessionQueuedMessage) -> Result<QueueStatus, CliCollabError> {
        Ok(QueueStatus::from_message(QueuedMessage::try_from(row)?))
    }

    pub async fn on_executor_finished(
        self: &Arc<Self>,
        session_id: Uuid,
        finished_status: ExecutionProcessStatus,
        releases_collaboration_writer: bool,
    ) -> Result<bool, CliCollabError> {
        let lock = self.session_lock(session_id).await;
        let guard = lock.lock().await;
        if !releases_collaboration_writer {
            return Ok(false);
        }
        if matches!(
            finished_status,
            ExecutionProcessStatus::Failed | ExecutionProcessStatus::Killed
        ) {
            if let Some(row) = SessionQueuedMessage::find_active(&self.db.pool, session_id).await?
                && row.state == QueuedMessageState::Queued
            {
                self.hold_after_abnormal_writer(&row).await?;
            }
            self.notify.notify_one();
            return Ok(false);
        }
        let session = Session::find_by_id(&self.db.pool, session_id)
            .await?
            .ok_or(CliCollabError::WorkspaceMissing(session_id))?;
        match ExecutionProcess::has_running_coding_agent_for_session(&self.db.pool, session_id)
            .await
        {
            Ok(true) => {
                tracing::debug!(
                    %session_id,
                    "CLI resume handoff deferred while another executor is running"
                );
                return Ok(false);
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(?error, %session_id, "finish hook executor probe failed closed");
                return Err(error.into());
            }
        }
        if let Some(binding) =
            CliPaneBinding::find_active_for_session(&self.db.pool, session_id).await?
            && self
                .hold_or_resume_bound_pane_locked(&session, binding)
                .await?
        {
            // Keep the prompt in the queue until the pane finishes the handoff.
            self.notify.notify_one();
            return Ok(false);
        }
        drop(guard);
        #[cfg(debug_assertions)]
        if self.fixture_finish_drains.lock().await.remove(&session_id) {
            return self.drain_session_once(session_id).await;
        }
        let started = self.drain_session(session_id).await?;
        self.notify.notify_one();
        Ok(started)
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn drain_on_executor_finish_in_fixture(&self, session_id: Uuid) {
        assert!(
            self.routing_disabled,
            "fixture requires disabled automatic routing"
        );
        self.fixture_finish_drains.lock().await.insert(session_id);
    }

    async fn hold_after_abnormal_writer(
        &self,
        row: &SessionQueuedMessage,
    ) -> Result<bool, CliCollabError> {
        if row.failure_reason.as_deref() == Some(ABNORMAL_EXECUTOR_QUEUE_HOLD) {
            return Ok(true);
        }
        if !ExecutionProcess::has_abnormal_coding_agent_completion_after(
            &self.db.pool,
            row.session_id,
            row.updated_at,
        )
        .await?
        {
            return Ok(false);
        }
        Ok(SessionQueuedMessage::set_failure_reason(
            &self.db.pool,
            row.id,
            ABNORMAL_EXECUTOR_QUEUE_HOLD,
        )
        .await?)
    }

    async fn park_resume(&self, session_id: Uuid, reason: &str) -> Result<(), CliCollabError> {
        if let Some(row) = SessionQueuedMessage::find_active(&self.db.pool, session_id).await?
            && row.state == QueuedMessageState::Queued
            && !matches!(row.failure_reason.as_deref(), Some(hold) if hold == reason || hold == ABNORMAL_EXECUTOR_QUEUE_HOLD)
        {
            SessionQueuedMessage::set_failure_reason(&self.db.pool, row.id, reason).await?;
        }
        Ok(())
    }

    async fn hold_or_resume_bound_pane_locked(
        &self,
        session: &Session,
        binding: CliPaneBinding,
    ) -> Result<bool, CliCollabError> {
        let pane_alive = self
            .transport
            .pane_alive(session.workspace_id)
            .await
            .map_err(|source| CliCollabError::Transport {
                workspace_id: session.workspace_id,
                source,
            })?;
        if !pane_alive {
            CliPaneBinding::release(&self.db.pool, binding.id).await?;
            self.resume_signaled_bindings
                .lock()
                .await
                .remove(&binding.id);
            return Ok(false);
        }
        let resume_state = self
            .transport
            .resume_state(&binding)
            .await
            .map_err(|source| CliCollabError::Transport {
                workspace_id: session.workspace_id,
                source,
            })?;
        if let Some(reason) = resume_state.and_then(QueuedResumeState::park_reason) {
            self.park_resume(session.id, reason).await?;
            return Ok(true);
        }
        if matches!(
            resume_state,
            Some(QueuedResumeState::Blocked | QueuedResumeState::Pending)
        ) {
            return Ok(true);
        }
        match self.transport.agent_running(session.workspace_id).await {
            Some(true) => {
                self.resume_signaled_bindings
                    .lock()
                    .await
                    .remove(&binding.id);
                return Ok(true);
            }
            None => {
                tracing::warn!(
                    session_id = %session.id,
                    workspace_id = %session.workspace_id,
                    "busy CLI pane agent probe failed closed; resume handoff will retry"
                );
                return Ok(true);
            }
            Some(false) => {}
        }
        if self
            .resume_signaled_bindings
            .lock()
            .await
            .contains(&binding.id)
        {
            return Ok(true);
        }

        // The attach registers the binding before releasing its CLI reservation.
        if WorkspaceSpawnReservation::find(&self.db.pool, session.workspace_id)
            .await?
            .is_some_and(|reservation| reservation.expires_at > Utc::now())
        {
            return Ok(true);
        }
        let waiter = self
            .transport
            .resume_waiter_ready(session.workspace_id)
            .await
            .map_err(|source| CliCollabError::Transport {
                workspace_id: session.workspace_id,
                source,
            })?;
        if !waiter {
            return Ok(false);
        }

        let sid = match binding.claude_session_id.as_ref() {
            Some(sid) => Some(sid.clone()),
            None => self.expected_sid(session.id).await?,
        };
        let Some(sid) = sid else {
            tracing::warn!(
                session_id = %session.id,
                workspace_id = %session.workspace_id,
                "busy CLI pane has no resume sid yet; resume handoff will retry"
            );
            return Ok(true);
        };
        if binding.bound_via == db::models::cli_pane_binding::CliPaneBoundVia::CliFresh
            && binding.claude_session_id.is_none()
            && !CliPaneBinding::bind_discovered_sid(&self.db.pool, binding.id, &sid).await?
        {
            tracing::warn!(
                session_id = %session.id,
                binding_id = %binding.id,
                "busy CLI pane sid binding changed before resume handoff; retrying from fresh state"
            );
            return Ok(true);
        }

        self.signal_resume_ready_with_retry(session.workspace_id, &sid, binding.id)
            .await?;
        self.resume_signaled_bindings
            .lock()
            .await
            .insert(binding.id);
        tracing::info!(
            session_id = %session.id,
            workspace_id = %session.workspace_id,
            binding_id = %binding.id,
            claude_session_id = %sid,
            "signaled busy CLI pane to resume"
        );
        Ok(true)
    }

    async fn signal_resume_ready_with_retry(
        &self,
        workspace_id: Uuid,
        sid: &str,
        attempt_id: Uuid,
    ) -> Result<(), CliCollabError> {
        let mut last_error = None;
        for attempt in 1..=RESUME_SIGNAL_ATTEMPTS {
            match self
                .transport
                .signal_resume_ready(workspace_id, sid, attempt_id)
                .await
            {
                Ok(()) => return Ok(()),
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        %workspace_id,
                        attempt,
                        max_attempts = RESUME_SIGNAL_ATTEMPTS,
                        "failed to write CLI resume-ready signal"
                    );
                    last_error = Some(error);
                    if attempt < RESUME_SIGNAL_ATTEMPTS {
                        tokio::time::sleep(RESUME_SIGNAL_RETRY_DELAY).await;
                    }
                }
            }
        }
        let source = last_error.expect("resume signaling always makes at least one attempt");
        tracing::error!(
            ?source,
            %workspace_id,
            attempts = RESUME_SIGNAL_ATTEMPTS,
            "CLI resume-ready signal exhausted retries; busy pane remains blocked"
        );
        Err(CliCollabError::Transport {
            workspace_id,
            source,
        })
    }

    async fn drain_session(self: &Arc<Self>, session_id: Uuid) -> Result<bool, CliCollabError> {
        if self.routing_disabled {
            return Ok(false);
        }
        self.drain_session_once(session_id).await
    }

    /// Exercise the real probe and transport without automatic routing or cached state.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn drain_session_in_fixture(&self, session_id: Uuid) -> Result<bool, CliCollabError> {
        assert!(
            self.routing_disabled,
            "fixture requires disabled automatic routing"
        );
        Self::spawn(
            self.db.clone(),
            self.probe.clone(),
            self.transport.clone(),
            self.dispatcher.clone(),
            None,
            self.shutdown.child_token(),
        )
        .drain_session_once(session_id)
        .await
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn reconcile_waiting_pane_in_fixture(&self, binding: CliPaneBinding) {
        assert!(
            self.routing_disabled,
            "fixture requires disabled automatic routing"
        );
        self.reconcile_waiting_panes(vec![binding]).await;
    }

    async fn drain_session_once(
        self: &Arc<Self>,
        session_id: Uuid,
    ) -> Result<bool, CliCollabError> {
        let guard = self.session_lock(session_id).await.lock_owned().await;
        let Some(row) = SessionQueuedMessage::find_active(&self.db.pool, session_id).await? else {
            return Ok(false);
        };
        if row.state != QueuedMessageState::Queued
            || matches!(
                row.failure_reason.as_deref(),
                Some(RESTORE_QUEUE_HOLD | UNVERIFIED_CONVERSATION)
            )
        {
            return Ok(false);
        }
        if self.hold_after_abnormal_writer(&row).await? {
            return Ok(false);
        }
        let session = Session::find_by_id(&self.db.pool, session_id)
            .await?
            .ok_or(CliCollabError::WorkspaceMissing(session_id))?;
        let executor_config = match row.parsed_executor_config() {
            Ok(Some(config)) => config,
            Ok(None) => {
                SessionQueuedMessage::set_failure_reason(
                    &self.db.pool,
                    row.id,
                    "queued message has no executor configuration",
                )
                .await?;
                return Ok(false);
            }
            Err(error) => {
                SessionQueuedMessage::set_failure_reason(
                    &self.db.pool,
                    row.id,
                    "queued message has invalid executor configuration",
                )
                .await?;
                tracing::warn!(?error, queue_id = %row.id, "invalid durable queue executor config");
                return Ok(false);
            }
        };
        let dispatch_context = match row
            .dispatch_context
            .as_deref()
            .map(serde_json::from_str::<RetryDispatchContext>)
            .transpose()
        {
            Ok(context) => context,
            Err(error) => {
                SessionQueuedMessage::set_failure_reason(
                    &self.db.pool,
                    row.id,
                    "queued message has invalid dispatch context",
                )
                .await?;
                tracing::warn!(?error, queue_id = %row.id, "invalid durable queue dispatch context");
                return Ok(false);
            }
        };
        let guarded_retry = dispatch_context.is_some() && needs_retry_preflight(&executor_config);
        match self.probe_writer_lease(&session, !guarded_retry).await {
            WriterLease::Executor | WriterLease::CliAmbiguous | WriterLease::Busy => Ok(false),
            WriterLease::Cli { .. } if dispatch_context.is_some() => Ok(false),
            WriterLease::Cli {
                claude_session_id,
                program,
                guarded_pane,
            } => {
                if self.original_paste_binding_is_active(&row).await? {
                    return Ok(false);
                }
                let routed = self
                    .paste_slot(
                        &session,
                        row,
                        claude_session_id.as_deref(),
                        &program,
                        guarded_pane.as_deref(),
                    )
                    .await?;
                Ok(matches!(routed, DispatchOutcome::RoutedToCli { .. }))
            }
            WriterLease::Free => {
                let prompt = row.prompt.clone();
                let source = row.source;
                let outcome = self
                    .dispatch_executor_supervised(
                        &session,
                        prompt,
                        executor_config,
                        dispatch_context,
                        source,
                        Some(row),
                        false,
                        guard,
                    )
                    .await?;
                Ok(matches!(outcome, DispatchOutcome::Started { .. }))
            }
        }
    }

    async fn original_paste_binding_is_active(
        &self,
        row: &SessionQueuedMessage,
    ) -> Result<bool, CliCollabError> {
        if !row.was_requeued_from_pasted() {
            return Ok(false);
        }
        let Some(pasted_at) = row.pasted_at else {
            return Ok(false);
        };
        Ok(
            CliPaneBinding::find_active_for_session(&self.db.pool, row.session_id)
                .await?
                .is_some_and(|binding| binding.created_at <= pasted_at),
        )
    }

    async fn reconcile_pasted_delivery(
        &self,
        row: SessionQueuedMessage,
    ) -> Result<bool, CliCollabError> {
        let lock = self.session_lock(row.session_id).await;
        let _guard = lock.lock().await;
        let Some(row) = SessionQueuedMessage::find_by_id(&self.db.pool, row.id).await? else {
            return Ok(false);
        };
        if row.state != QueuedMessageState::Pasted {
            return Ok(false);
        }
        let session = Session::find_by_id(&self.db.pool, row.session_id)
            .await?
            .ok_or(CliCollabError::WorkspaceMissing(row.session_id))?;
        let binding =
            CliPaneBinding::find_active_for_session(&self.db.pool, row.session_id).await?;
        let Some(binding) = binding else {
            return Ok(SessionQueuedMessage::requeue_pasted(&self.db.pool, row.id).await?);
        };
        if row
            .pasted_at
            .is_some_and(|pasted_at| binding.created_at > pasted_at)
        {
            return Ok(SessionQueuedMessage::requeue_pasted(&self.db.pool, row.id).await?);
        }
        let workspace = Workspace::find_by_id(&self.db.pool, session.workspace_id)
            .await?
            .ok_or(CliCollabError::WorkspaceMissing(row.session_id))?;
        let Some(effective_dir) = workspace
            .container_ref
            .as_deref()
            .and_then(|root| session.effective_working_dir(Path::new(root)))
        else {
            return Ok(false);
        };
        let report = self
            .probe
            .probe(
                session.workspace_id,
                &effective_dir,
                row.claude_session_id.as_deref(),
                Some(&binding),
                false,
            )
            .await;
        if report.probe_failed || report.agent_running.is_none() {
            return Ok(false);
        }
        if !report.pane_session_exists {
            CliPaneBinding::release(&self.db.pool, binding.id).await?;
        }
        if !report.pane_session_exists || report.agent_running == Some(false) {
            return Ok(SessionQueuedMessage::requeue_pasted(&self.db.pool, row.id).await?);
        }
        Ok(false)
    }

    async fn reconcile_delivery_state(&self, pasted_rows: Vec<SessionQueuedMessage>) {
        let reconciled = match SessionQueuedMessage::reconcile(
            &self.db.pool,
            Utc::now(),
            PASTING_STARTUP_GRACE,
            PASTE_ACK_HARD_CAP,
            Some(&self.executor_claim_owner),
            Some(&self.paste_claim_owner),
        )
        .await
        {
            Ok(reconciled) => reconciled,
            Err(error) => {
                tracing::warn!(?error, "failed to reconcile CLI delivery state");
                return;
            }
        };
        let mut requeued_lost_evidence = 0_u64;
        for row in pasted_rows {
            let queue_id = row.id;
            let session_id = row.session_id;
            match self.reconcile_pasted_delivery(row).await {
                Ok(true) => requeued_lost_evidence += 1,
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    ?error,
                    %queue_id,
                    %session_id,
                    "failed closed while reconciling CLI delivery evidence"
                ),
            }
        }
        if reconciled.imported > 0
            || reconciled.requeued_pasting > 0
            || reconciled.requeued_pasted > 0
            || requeued_lost_evidence > 0
        {
            tracing::info!(
                imported = reconciled.imported,
                requeued_pasting = reconciled.requeued_pasting,
                requeued_pasted = reconciled.requeued_pasted,
                requeued_lost_evidence,
                "reconciled durable CLI delivery state"
            );
        }
    }

    #[cfg(test)]
    async fn reconcile_delivery_state_from_db(&self) {
        let pasted_rows = SessionQueuedMessage::list_active(&self.db.pool)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.state == QueuedMessageState::Pasted)
            .collect();
        self.reconcile_delivery_state(pasted_rows).await;
    }

    async fn reconcile_waiting_panes(&self, bindings: Vec<CliPaneBinding>) {
        let active_ids: HashSet<_> = bindings.iter().map(|binding| binding.id).collect();
        self.resume_signaled_bindings
            .lock()
            .await
            .retain(|id| active_ids.contains(id));

        for observed_binding in bindings {
            let session_id = observed_binding.session_id;
            let lock = self.session_lock(session_id).await;
            let _guard = lock.lock().await;
            let binding =
                match CliPaneBinding::find_active_for_session(&self.db.pool, session_id).await {
                    Ok(Some(binding)) if binding.id == observed_binding.id => binding,
                    Ok(_) => continue,
                    Err(error) => {
                        tracing::warn!(
                            ?error,
                            %session_id,
                            "failed to refresh CLI pane binding during resume reconciliation"
                        );
                        continue;
                    }
                };
            match ExecutionProcess::has_running_coding_agent_for_session(&self.db.pool, session_id)
                .await
            {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        %session_id,
                        "resume reconciliation executor probe failed closed"
                    );
                    continue;
                }
            }
            let processes =
                match ExecutionProcess::find_by_session_id(&self.db.pool, session_id, true).await {
                    Ok(processes) => processes,
                    Err(error) => {
                        tracing::warn!(
                            ?error,
                            %session_id,
                            "failed to load executor release evidence for CLI resume"
                        );
                        continue;
                    }
                };
            let writer_released_after_binding = processes
                .iter()
                .any(|process| process.writer_released_after(binding.created_at));
            // A real waiter can register just after its executor completes.
            if !writer_released_after_binding
                && !matches!(
                    self.transport
                        .resume_waiter_ready(binding.workspace_id)
                        .await,
                    Ok(true)
                )
            {
                continue;
            }
            let session = match Session::find_by_id(&self.db.pool, session_id).await {
                Ok(Some(session)) => session,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        %session_id,
                        "failed to load session during CLI resume reconciliation"
                    );
                    continue;
                }
            };
            if let Err(error) = self
                .hold_or_resume_bound_pane_locked(&session, binding)
                .await
            {
                tracing::error!(
                    ?error,
                    %session_id,
                    "failed to reconcile busy CLI resume handoff; will retry"
                );
            }
        }
    }

    async fn drain_all(self: &Arc<Self>) {
        let bindings = match CliPaneBinding::list_active(&self.db.pool).await {
            Ok(bindings) => bindings,
            Err(error) => {
                tracing::warn!(?error, "failed to scan active CLI pane bindings");
                return;
            }
        };
        let active_rows = match SessionQueuedMessage::list_active(&self.db.pool).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(?error, "durable CLI queue scan failed closed");
                return;
            }
        };
        if bindings.is_empty() && active_rows.is_empty() {
            self.resume_signaled_bindings.lock().await.clear();
            return;
        }

        let mut pasted_rows = Vec::new();
        let mut queued_session_ids = Vec::new();
        for row in active_rows {
            match row.state {
                QueuedMessageState::Pasted => pasted_rows.push(row),
                QueuedMessageState::Queued => queued_session_ids.push(row.session_id),
                QueuedMessageState::Pasting => {}
                QueuedMessageState::Imported
                | QueuedMessageState::Failed
                | QueuedMessageState::Consumed
                | QueuedMessageState::Cancelled => {
                    debug_assert!(false, "active queue scan returned a terminal row");
                }
            }
        }

        self.reconcile_waiting_panes(bindings).await;
        self.reconcile_delivery_state(pasted_rows).await;
        if self.routing_disabled {
            return;
        }
        for session_id in queued_session_ids {
            if let Err(error) = self.drain_session(session_id).await {
                tracing::warn!(?error, %session_id, "durable CLI queue drain failed");
            }
        }
    }

    async fn run_drain(self: Arc<Self>) {
        self.drain_all().await;
        let mut interval = tokio::time::interval(DRAIN_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                _ = interval.tick() => self.drain_all().await,
                _ = self.notify.notified() => self.drain_all().await,
            }
        }
    }

    async fn run_ingest_wakeup(
        self: Arc<Self>,
        mut updates: tokio::sync::broadcast::Receiver<
            super::claude_transcript_ingest::NativeFeedUpdate,
        >,
    ) {
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                update = updates.recv() => match update {
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        self.notify.notify_one();
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

enum PreparedSlot {
    None,
    Stored(SessionQueuedMessage),
    Conflict(QueueStatus),
}

/// Kept here so local dispatcher implementations and server validation use the
/// same run reason without restating its storage spelling.
pub const COLLAB_RUN_REASON: ExecutionProcessRunReason = ExecutionProcessRunReason::CodingAgent;

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex as StdMutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use db::models::{
        claude_session_link::ClaudeSessionLink,
        cli_native_file::{CliNativeFile, RegisterCliNativeFile},
        cli_pane_binding::{CliPaneBinding, CliPaneBoundVia},
        execution_process::{
            CreateExecutionProcess, ExecutionProcessRunReason, ExecutionProcessStatus,
        },
        session::CreateSession,
        workspace::CreateWorkspace,
    };
    use executors::{
        actions::{
            ExecutorAction, ExecutorActionType, coding_agent_initial::CodingAgentInitialRequest,
        },
        executors::BaseCodingAgent,
    };
    use sqlx::sqlite::SqlitePoolOptions;

    use super::*;

    #[derive(Clone)]
    struct FakeProbe(Arc<StdMutex<ProbeReport>>);

    #[async_trait]
    impl CliWriterProbe for FakeProbe {
        async fn probe(
            &self,
            _workspace_id: Uuid,
            _effective_dir: &Path,
            _expected_sid: Option<&str>,
            _binding: Option<&CliPaneBinding>,
            _check_cwd_uniqueness: bool,
        ) -> ProbeReport {
            self.0.lock().unwrap().clone()
        }
    }

    struct FakeTransport;

    #[async_trait]
    impl CliPasteTransport for FakeTransport {
        async fn paste_and_submit(
            &self,
            _workspace_id: Uuid,
            _program: &str,
            _native_id: Option<&str>,
            _guarded_pane: Option<&str>,
            _text: &str,
        ) -> bool {
            true
        }

        async fn pane_alive(&self, _workspace_id: Uuid) -> AnyhowResult<bool> {
            Ok(true)
        }

        async fn agent_running(&self, _workspace_id: Uuid) -> Option<bool> {
            Some(true)
        }

        async fn signal_resume_ready(
            &self,
            _workspace_id: Uuid,
            _sid: &str,
            _attempt: Uuid,
        ) -> AnyhowResult<()> {
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct TransportState {
        pasted_prompts: Vec<String>,
        programs: Vec<String>,
        observed_states: Vec<QueuedMessageState>,
    }

    struct RecordingTransport {
        db: DBService,
        session_id: Uuid,
        state: Arc<StdMutex<TransportState>>,
        paste_succeeds: bool,
    }

    #[async_trait]
    impl CliPasteTransport for RecordingTransport {
        async fn paste_and_submit(
            &self,
            _workspace_id: Uuid,
            program: &str,
            _native_id: Option<&str>,
            _guarded_pane: Option<&str>,
            text: &str,
        ) -> bool {
            let state = SessionQueuedMessage::find_active(&self.db.pool, self.session_id)
                .await
                .unwrap()
                .map(|row| row.state)
                .expect("paste transport must observe an active delivery row");
            let mut observations = self.state.lock().unwrap();
            observations.pasted_prompts.push(text.to_string());
            observations.programs.push(program.to_string());
            observations.observed_states.push(state);
            self.paste_succeeds
        }

        async fn pane_alive(&self, _workspace_id: Uuid) -> AnyhowResult<bool> {
            Ok(true)
        }

        async fn agent_running(&self, _workspace_id: Uuid) -> Option<bool> {
            Some(true)
        }

        async fn signal_resume_ready(
            &self,
            _workspace_id: Uuid,
            _sid: &str,
            _attempt: Uuid,
        ) -> AnyhowResult<()> {
            Ok(())
        }
    }

    struct SlowPasteTransport {
        calls: Arc<AtomicUsize>,
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl CliPasteTransport for SlowPasteTransport {
        async fn paste_and_submit(
            &self,
            _workspace_id: Uuid,
            _program: &str,
            _native_id: Option<&str>,
            _guarded_pane: Option<&str>,
            _text: &str,
        ) -> bool {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                self.started.notify_one();
                self.release.notified().await;
            }
            true
        }

        async fn pane_alive(&self, _workspace_id: Uuid) -> AnyhowResult<bool> {
            Ok(true)
        }

        async fn agent_running(&self, _workspace_id: Uuid) -> Option<bool> {
            Some(true)
        }

        async fn signal_resume_ready(
            &self,
            _workspace_id: Uuid,
            _sid: &str,
            _attempt: Uuid,
        ) -> AnyhowResult<()> {
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct ResumeTransportState {
        signals: Vec<(Uuid, String)>,
        failures_remaining: u32,
        waiter_gone: bool,
    }

    struct ResumeRecordingTransport {
        state: Arc<StdMutex<ResumeTransportState>>,
    }

    #[async_trait]
    impl CliPasteTransport for ResumeRecordingTransport {
        async fn resume_waiter_ready(&self, _: Uuid) -> AnyhowResult<bool> {
            Ok(!self.state.lock().unwrap().waiter_gone)
        }

        async fn paste_and_submit(
            &self,
            _workspace_id: Uuid,
            _program: &str,
            _native_id: Option<&str>,
            _guarded_pane: Option<&str>,
            _text: &str,
        ) -> bool {
            true
        }

        async fn pane_alive(&self, _workspace_id: Uuid) -> AnyhowResult<bool> {
            Ok(true)
        }

        async fn agent_running(&self, _workspace_id: Uuid) -> Option<bool> {
            Some(false)
        }

        async fn signal_resume_ready(
            &self,
            workspace_id: Uuid,
            sid: &str,
            _attempt: Uuid,
        ) -> AnyhowResult<()> {
            let mut state = self.state.lock().unwrap();
            state.signals.push((workspace_id, sid.to_string()));
            if state.failures_remaining > 0 {
                state.failures_remaining -= 1;
                anyhow::bail!("intentional resume signal failure");
            }
            Ok(())
        }
    }

    struct BlockedResumeTransport(Uuid, QueuedResumeState);

    #[async_trait]
    impl CliPasteTransport for BlockedResumeTransport {
        async fn paste_and_submit(
            &self,
            _: Uuid,
            _: &str,
            _: Option<&str>,
            _: Option<&str>,
            _: &str,
        ) -> bool {
            panic!("a blocked pane must receive no prompt")
        }

        async fn pane_alive(&self, _: Uuid) -> AnyhowResult<bool> {
            Ok(true)
        }

        async fn agent_running(&self, _: Uuid) -> Option<bool> {
            Some(false)
        }

        async fn signal_resume_ready(&self, _: Uuid, _: &str, _: Uuid) -> AnyhowResult<()> {
            panic!("a blocked binding must receive no signal")
        }

        async fn resume_state(
            &self,
            binding: &CliPaneBinding,
        ) -> AnyhowResult<Option<QueuedResumeState>> {
            Ok((binding.id == self.0).then_some(self.1))
        }
    }

    struct NeverDispatcher;

    #[async_trait]
    impl CliExecutorDispatcher for NeverDispatcher {
        async fn dispatch(
            &self,
            _session: &Session,
            _prompt: &str,
            _executor_config: &ExecutorConfig,
            _retry: Option<&RetryDispatchContext>,
        ) -> AnyhowResult<ExecutionProcess> {
            panic!("lease-only tests must not dispatch")
        }
    }

    #[derive(Debug, Default)]
    struct DispatcherState {
        prompts: Vec<String>,
        retry_contexts: Vec<Option<RetryDispatchContext>>,
        reservation_seen: bool,
    }

    struct RecordingDispatcher {
        db: DBService,
        state: Arc<StdMutex<DispatcherState>>,
    }

    #[async_trait]
    impl CliExecutorDispatcher for RecordingDispatcher {
        async fn dispatch(
            &self,
            session: &Session,
            prompt: &str,
            _executor_config: &ExecutorConfig,
            retry: Option<&RetryDispatchContext>,
        ) -> AnyhowResult<ExecutionProcess> {
            let reservation_seen =
                WorkspaceSpawnReservation::find(&self.db.pool, session.workspace_id)
                    .await?
                    .is_some();
            {
                let mut state = self.state.lock().unwrap();
                state.prompts.push(prompt.to_string());
                state.retry_contexts.push(retry.cloned());
                state.reservation_seen = reservation_seen;
            }
            Ok(create_running_executor(&self.db, session.id, prompt).await)
        }
    }

    #[cfg(target_os = "linux")]
    struct LockCheckingDispatcher {
        db: DBService,
        home: std::path::PathBuf,
        sid: String,
        uid: u32,
    }

    #[cfg(target_os = "linux")]
    #[async_trait]
    impl CliExecutorDispatcher for LockCheckingDispatcher {
        async fn dispatch(
            &self,
            session: &Session,
            prompt: &str,
            _: &ExecutorConfig,
            _: Option<&RetryDispatchContext>,
        ) -> AnyhowResult<ExecutionProcess> {
            let _lock = utils::claude_transcript_restore::ConversationLock::acquire(
                &self.home,
                Some(&self.home),
                &self.home,
                &self.sid,
                self.uid,
            )
            .expect("the follow-up must acquire the conversation lock on its first attempt");
            Ok(create_running_executor(&self.db, session.id, prompt).await)
        }
    }

    struct FailingDispatcher {
        db: DBService,
        state: Arc<StdMutex<DispatcherState>>,
    }

    struct ResetThenFailingDispatcher {
        reset_succeeded: Arc<AtomicBool>,
    }

    struct SlowDispatcher {
        db: DBService,
        calls: Arc<AtomicUsize>,
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl CliExecutorDispatcher for SlowDispatcher {
        async fn dispatch(
            &self,
            session: &Session,
            prompt: &str,
            _executor_config: &ExecutorConfig,
            _retry: Option<&RetryDispatchContext>,
        ) -> AnyhowResult<ExecutionProcess> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            self.release.notified().await;
            Ok(create_running_executor(&self.db, session.id, prompt).await)
        }
    }

    #[async_trait]
    impl CliExecutorDispatcher for FailingDispatcher {
        async fn dispatch(
            &self,
            session: &Session,
            prompt: &str,
            _executor_config: &ExecutorConfig,
            _retry: Option<&RetryDispatchContext>,
        ) -> AnyhowResult<ExecutionProcess> {
            let reservation_seen =
                WorkspaceSpawnReservation::find(&self.db.pool, session.workspace_id)
                    .await?
                    .is_some();
            let mut state = self.state.lock().unwrap();
            state.prompts.push(prompt.to_string());
            state.reservation_seen = reservation_seen;
            Err(anyhow::anyhow!("intentional dispatcher failure"))
        }
    }

    #[async_trait]
    impl CliExecutorDispatcher for ResetThenFailingDispatcher {
        async fn dispatch(
            &self,
            _session: &Session,
            _prompt: &str,
            _executor_config: &ExecutorConfig,
            retry: Option<&RetryDispatchContext>,
        ) -> AnyhowResult<ExecutionProcess> {
            let retry = retry.expect("test dispatch must be a retry");
            assert!(retry.perform_git_reset);
            self.reset_succeeded.store(true, Ordering::SeqCst);
            Err(anyhow::Error::new(DestructiveRetryResetAppliedError::new(
                anyhow::anyhow!("spawn failed after reset"),
            )))
        }
    }

    async fn fixture() -> (DBService, Workspace, Session) {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations_for_tests(&pool).await.unwrap();
        let db = DBService { pool };
        let workspace_id = Uuid::new_v4();
        Workspace::create(
            &db.pool,
            &CreateWorkspace {
                branch: "main".to_string(),
                name: Some("collaboration fixture".to_string()),
            },
            workspace_id,
        )
        .await
        .unwrap();
        Workspace::update_container_ref(&db.pool, workspace_id, "/tmp/collab-fixture")
            .await
            .unwrap();
        let workspace = Workspace::find_by_id(&db.pool, workspace_id)
            .await
            .unwrap()
            .unwrap();
        let session = Session::create(
            &db.pool,
            &CreateSession {
                executor: Some("CLAUDE_CODE".to_string()),
                name: None,
            },
            Uuid::new_v4(),
            workspace_id,
        )
        .await
        .unwrap();
        (db, workspace, session)
    }

    fn service_with_components(
        db: DBService,
        report: ProbeReport,
        transport: Arc<dyn CliPasteTransport>,
        dispatcher: Arc<dyn CliExecutorDispatcher>,
    ) -> (Arc<CliCollabService>, FakeProbe) {
        let probe = FakeProbe(Arc::new(StdMutex::new(report)));
        (
            Arc::new(CliCollabService {
                db,
                probe: Arc::new(probe.clone()),
                transport,
                dispatcher,
                ingest: None,
                session_locks: Mutex::new(HashMap::new()),
                resume_signaled_bindings: Mutex::new(HashSet::new()),
                executor_claim_owner: Uuid::new_v4().to_string(),
                paste_claim_owner: Uuid::new_v4().to_string(),
                notify: Notify::new(),
                routing_disabled: false,
                #[cfg(debug_assertions)]
                fixture_finish_drains: Mutex::new(HashSet::new()),
                shutdown: CancellationToken::new(),
            }),
            probe,
        )
    }

    fn service(db: DBService, report: ProbeReport) -> (Arc<CliCollabService>, FakeProbe) {
        service_with_components(
            db,
            report,
            Arc::new(FakeTransport),
            Arc::new(NeverDispatcher),
        )
    }

    fn report(
        pane_session_exists: bool,
        agent_running: Option<bool>,
        sid_evidence: SidEvidence,
    ) -> ProbeReport {
        ProbeReport {
            pane_session_exists,
            agent_running,
            agent_program: (agent_running == Some(true)).then(|| "claude".to_string()),
            sid_evidence,
            probe_failed: false,
            only_active_claude_in_cwd: None,
        }
    }

    struct PausedFreeProbe {
        captured: Arc<Notify>,
        release: Arc<Notify>,
        calls: AtomicUsize,
    }
    #[async_trait]
    impl CliWriterProbe for PausedFreeProbe {
        async fn probe(
            &self,
            _: Uuid,
            _: &Path,
            _: Option<&str>,
            _: Option<&CliPaneBinding>,
            _: bool,
        ) -> ProbeReport {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.captured.notify_one();
                self.release.notified().await;
                report(true, Some(false), SidEvidence::Unknown)
            } else {
                report(
                    true,
                    Some(true),
                    SidEvidence::ConfirmedResume("11111111-1111-4111-8111-111111111111".into()),
                )
            }
        }
    }

    #[tokio::test]
    async fn executor_rechecks_a_free_lease_after_a_new_cli_generation_launches() {
        let (db, workspace, session) = fixture().await;
        let (mut service, _) = service(db.clone(), report(true, Some(false), SidEvidence::Unknown));
        let probe = Arc::new(PausedFreeProbe {
            captured: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            calls: AtomicUsize::new(0),
        });
        Arc::get_mut(&mut service).unwrap().probe = probe.clone();
        let task = {
            let service = service.clone();
            let session = session.clone();
            tokio::spawn(async move {
                service
                    .dispatch_gate(
                        &session,
                        "racing request".into(),
                        executor_config(),
                        QueuedMessageSource::Ui,
                        false,
                    )
                    .await
            })
        };
        probe.captured.notified().await;
        let reservation =
            WorkspaceSpawnReservation::acquire(&db.pool, workspace.id, SpawnReservationHolder::Cli)
                .await
                .unwrap()
                .unwrap();
        CliPaneBinding::record_launch(
            &db.pool,
            workspace.id,
            session.id,
            Some("11111111-1111-4111-8111-111111111111"),
            CliPaneBoundVia::CliResume,
        )
        .await
        .unwrap();
        WorkspaceSpawnReservation::release(&db.pool, workspace.id, &reservation.fence)
            .await
            .unwrap();
        probe.release.notify_one();
        assert!(matches!(
            task.await.unwrap().unwrap(),
            DispatchOutcome::Queued { .. }
        ));
        assert!(
            !ExecutionProcess::has_running_coding_agent_for_session(&db.pool, session.id)
                .await
                .unwrap()
        );
    }

    fn executor_config() -> ExecutorConfig {
        ExecutorConfig::new(BaseCodingAgent::ClaudeCode)
    }

    async fn create_running_executor(
        db: &DBService,
        session_id: Uuid,
        prompt: &str,
    ) -> ExecutionProcess {
        let action = ExecutorAction::new(
            ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                prompt: prompt.to_string(),
                executor_config: executor_config(),
                working_dir: None,
            }),
            None,
        );
        ExecutionProcess::create(
            &db.pool,
            &CreateExecutionProcess {
                session_id,
                executor_action: action,
                run_reason: ExecutionProcessRunReason::CodingAgent,
            },
            Uuid::new_v4(),
            &[],
        )
        .await
        .unwrap()
    }

    async fn store_message(
        db: &DBService,
        session_id: Uuid,
        prompt: &str,
        source: QueuedMessageSource,
    ) -> SessionQueuedMessage {
        let serialized = serde_json::to_string(&executor_config()).unwrap();
        match SessionQueuedMessage::store(
            &db.pool,
            session_id,
            prompt,
            Some(&serialized),
            source,
            false,
        )
        .await
        .unwrap()
        {
            StoreQueuedMessageResult::Stored(row) => row,
            StoreQueuedMessageResult::Conflict(_) => panic!("fixture slot must be empty"),
        }
    }

    async fn bind_confirmed_cli(
        db: &DBService,
        workspace: &Workspace,
        session: &Session,
        sid: &str,
    ) -> CliPaneBinding {
        let binding = CliPaneBinding::record_launch(
            &db.pool,
            workspace.id,
            session.id,
            Some(sid),
            CliPaneBoundVia::CliResume,
        )
        .await
        .unwrap();
        ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, "/tmp/collab-fixture")
            .await
            .unwrap()
            .unwrap();
        binding
    }

    #[tokio::test]
    async fn lease_derivation_covers_executor_confirmed_cli_ambiguous_and_free() {
        let (db, workspace, session) = fixture().await;
        let (service, probe) =
            service(db.clone(), report(false, Some(false), SidEvidence::Unknown));
        assert_eq!(service.derive_lease(&session).await, WriterLease::Free);

        CliPaneBinding::record_launch(
            &db.pool,
            workspace.id,
            session.id,
            Some("11111111-1111-4111-8111-111111111111"),
            CliPaneBoundVia::CliResume,
        )
        .await
        .unwrap();
        ClaudeSessionLink::assign_manual(
            &db.pool,
            "11111111-1111-4111-8111-111111111111",
            session.id,
            "/tmp/collab-fixture",
        )
        .await
        .unwrap()
        .unwrap();
        *probe.0.lock().unwrap() = report(
            true,
            Some(true),
            SidEvidence::ConfirmedResume("11111111-1111-4111-8111-111111111111".to_string()),
        );
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::Cli {
                claude_session_id: Some("11111111-1111-4111-8111-111111111111".to_string()),
                program: "claude".to_string(),
                guarded_pane: None,
            }
        );

        *probe.0.lock().unwrap() = report(true, Some(true), SidEvidence::Ambiguous);
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::CliAmbiguous
        );

        create_running_executor(&db, session.id, "running").await;
        assert_eq!(service.derive_lease(&session).await, WriterLease::Executor);
    }

    #[tokio::test]
    async fn stale_database_sid_never_overrides_live_resume_evidence() {
        let (db, workspace, session) = fixture().await;
        let expected = "11111111-1111-4111-8111-111111111111";
        bind_confirmed_cli(&db, &workspace, &session, expected).await;
        let (service, probe) = service(
            db,
            report(
                true,
                Some(true),
                SidEvidence::ConfirmedResume("22222222-2222-4222-8222-222222222222".to_string()),
            ),
        );

        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::CliAmbiguous
        );

        *probe.0.lock().unwrap() = report(true, Some(true), SidEvidence::NoResumeArg);
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::CliAmbiguous
        );
    }

    #[tokio::test]
    async fn lease_derivation_fails_closed_on_database_and_probe_errors() {
        let (db, _workspace, session) = fixture().await;
        let (service, probe) =
            service(db.clone(), report(false, Some(false), SidEvidence::Unknown));

        *probe.0.lock().unwrap() = ProbeReport::failed();
        assert_eq!(service.derive_lease(&session).await, WriterLease::Busy);

        db.pool.close().await;
        assert_eq!(service.derive_lease(&session).await, WriterLease::Busy);
    }

    #[tokio::test]
    async fn dispatch_gate_queues_while_executor_is_running() {
        let (db, _workspace, session) = fixture().await;
        create_running_executor(&db, session.id, "already running").await;
        let transport_state = Arc::new(StdMutex::new(TransportState::default()));
        let transport = Arc::new(RecordingTransport {
            db: db.clone(),
            session_id: session.id,
            state: transport_state.clone(),
            paste_succeeds: true,
        });
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            transport,
            Arc::new(NeverDispatcher),
        );

        let outcome = service
            .dispatch_gate(
                &session,
                "wait for executor".to_string(),
                executor_config(),
                QueuedMessageSource::Ui,
                false,
            )
            .await
            .unwrap();
        let DispatchOutcome::Queued { status } = outcome else {
            panic!("running executor must queue the prompt");
        };
        let message = status.message().unwrap();
        assert_eq!(message.data.message, "wait for executor");
        assert_eq!(message.state, QueuedMessageState::Queued);
        assert!(transport_state.lock().unwrap().pasted_prompts.is_empty());
    }

    #[tokio::test]
    async fn finish_hook_waits_for_auto_drained_executor_before_resuming_busy_pane() {
        let (db, workspace, session) = fixture().await;
        let sid = "24242424-2424-4242-8242-242424242424";
        let first = create_running_executor(&db, session.id, "blocking writer").await;
        bind_confirmed_cli(&db, &workspace, &session, sid).await;
        ExecutionProcess::update_completion(
            &db.pool,
            first.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        let second = create_running_executor(&db, session.id, "auto-drained follow-up").await;
        let transport_state = Arc::new(StdMutex::new(ResumeTransportState::default()));
        let transport = Arc::new(ResumeRecordingTransport {
            state: transport_state.clone(),
        });
        let (service, probe) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            transport,
            Arc::new(NeverDispatcher),
        );

        assert!(
            !service
                .on_executor_finished(session.id, ExecutionProcessStatus::Completed, true)
                .await
                .unwrap()
        );
        assert!(
            transport_state.lock().unwrap().signals.is_empty(),
            "a prior finish hook must not resume the pane over a newer executor"
        );

        ExecutionProcess::update_completion(
            &db.pool,
            second.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        assert!(
            !service
                .on_executor_finished(session.id, ExecutionProcessStatus::Completed, true)
                .await
                .unwrap()
        );
        assert_eq!(
            transport_state.lock().unwrap().signals,
            [(workspace.id, sid.to_string())]
        );

        *probe.0.lock().unwrap() = report(
            true,
            Some(true),
            SidEvidence::ConfirmedResume(sid.to_string()),
        );
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::Cli {
                claude_session_id: Some(sid.to_string()),
                program: "claude".to_string(),
                guarded_pane: None,
            }
        );
        transport_state.lock().unwrap().waiter_gone = true;
        *probe.0.lock().unwrap() = report(true, Some(false), SidEvidence::Unknown);
        assert_eq!(service.derive_lease(&session).await, WriterLease::Free);
    }

    #[tokio::test]
    async fn killed_executor_holds_queued_follow_up_until_explicit_retry() {
        let (db, _workspace, session) = fixture().await;
        let execution = create_running_executor(&db, session.id, "running writer").await;
        let row = store_message(
            &db,
            session.id,
            "do not run after kill",
            QueuedMessageSource::Ui,
        )
        .await;
        ExecutionProcess::update_completion(
            &db.pool,
            execution.id,
            ExecutionProcessStatus::Killed,
            None,
        )
        .await
        .unwrap();
        let dispatcher_state = Arc::new(StdMutex::new(DispatcherState::default()));
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            Arc::new(RecordingDispatcher {
                db: db.clone(),
                state: dispatcher_state.clone(),
            }),
        );

        assert!(
            !service
                .on_executor_finished(session.id, ExecutionProcessStatus::Killed, true)
                .await
                .unwrap()
        );
        assert!(!service.drain_session(session.id).await.unwrap());
        assert!(dispatcher_state.lock().unwrap().prompts.is_empty());
        let held = SessionQueuedMessage::find_by_id(&db.pool, row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(held.state, QueuedMessageState::Queued);
        assert_eq!(
            held.failure_reason.as_deref(),
            Some(ABNORMAL_EXECUTOR_QUEUE_HOLD)
        );
    }

    #[tokio::test]
    async fn cancelled_start_consumes_the_claim_after_a_transient_write_failure() {
        struct CancelAfterSpawn {
            settled: CancellationToken,
            execution_id: Uuid,
            calls: AtomicUsize,
        }

        #[async_trait]
        impl CliExecutorDispatcher for CancelAfterSpawn {
            async fn dispatch(
                &self,
                _: &Session,
                _: &str,
                _: &ExecutorConfig,
                _: Option<&RetryDispatchContext>,
            ) -> AnyhowResult<ExecutionProcess> {
                unreachable!("dispatch uses the spawn notice")
            }

            async fn dispatch_cancellable(
                &self,
                _: &Session,
                _: &str,
                _: &ExecutorConfig,
                _: Option<&RetryDispatchContext>,
                cancel: CancellationToken,
                spawned: watch::Sender<Option<Uuid>>,
            ) -> AnyhowResult<ExecutionProcess> {
                assert_eq!(self.calls.fetch_add(1, Ordering::SeqCst), 0);
                spawned.send_replace(Some(self.execution_id));
                self.settled.cancelled().await;
                cancel.cancel();
                Err(super::super::container::ContainerError::ExecutorError(
                    executors::executors::ExecutorError::StartCancelled,
                )
                .into())
            }
        }

        let (db, _, session) = fixture().await;
        let row = store_message(&db, session.id, "consume at spawn", QueuedMessageSource::Ui).await;
        sqlx::query("CREATE TABLE consume_failures (id INTEGER PRIMARY KEY)")
            .execute(&db.pool)
            .await
            .unwrap();
        // RAISE(FAIL) preserves the insert but aborts the first consume write.
        sqlx::query(
            "CREATE TRIGGER fail_first_consume BEFORE UPDATE OF state ON session_queued_messages
             WHEN NEW.state = 'consumed' AND NOT EXISTS (SELECT 1 FROM consume_failures)
             BEGIN
                 INSERT INTO consume_failures VALUES (1);
                 SELECT RAISE(FAIL, 'transient consume failure');
             END",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let settled = CancellationToken::new();
        let execution_id = Uuid::new_v4();
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            Arc::new(CancelAfterSpawn {
                settled: settled.clone(),
                execution_id,
                calls: AtomicUsize::new(0),
            }),
        );
        let id = session.id;
        let drain = tokio::spawn(async move { service.drain_session(id).await });
        let consumption = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let stored = SessionQueuedMessage::find_by_id(&db.pool, row.id)
                    .await
                    .unwrap()
                    .unwrap();
                if stored.state == QueuedMessageState::Consumed {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        settled.cancel();
        assert!(matches!(
            drain.await.unwrap(),
            Err(CliCollabError::ExecutorStartupAfterSpawn { execution_id: actual, .. })
                if actual == execution_id
        ));
        consumption.expect("the claim must be consumed while startup is still pending");
        let failures: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM consume_failures")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(failures, 1);
        assert!(
            SessionQueuedMessage::find_active(&db.pool, id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn consume_retry_recovers_after_the_request_budget() {
        let (db, _, session) = fixture().await;
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            Arc::new(NeverDispatcher),
        );
        let row = store_message(
            &db,
            session.id,
            "consume after retry",
            QueuedMessageSource::Ui,
        )
        .await;
        SessionQueuedMessage::claim_for_executor(&db.pool, row.id, &service.executor_claim_owner)
            .await
            .unwrap()
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER block_consume BEFORE UPDATE OF state ON session_queued_messages
             WHEN NEW.state = 'consumed'
             BEGIN SELECT RAISE(ABORT, 'consume unavailable'); END",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        assert!(matches!(
            service.consume_executor_claim(row.id).await,
            Err(CliCollabError::Database(_))
        ));
        assert_eq!(
            SessionQueuedMessage::find_by_id(&db.pool, row.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            QueuedMessageState::Pasting
        );
        sqlx::query("DROP TRIGGER block_consume")
            .execute(&db.pool)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let stored = SessionQueuedMessage::find_by_id(&db.pool, row.id)
                    .await
                    .unwrap()
                    .unwrap();
                if stored.state == QueuedMessageState::Consumed {
                    break;
                }
                assert_eq!(stored.state, QueuedMessageState::Pasting);
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the detached task must consume the original claim");
    }

    #[tokio::test]
    async fn cancelled_resume_holds_new_and_claimed_prompts_until_explicit_retry() {
        struct CancelOnce {
            calls: AtomicUsize,
            db: DBService,
        }

        #[async_trait]
        impl CliExecutorDispatcher for CancelOnce {
            async fn dispatch(
                &self,
                session: &Session,
                prompt: &str,
                _: &ExecutorConfig,
                _: Option<&RetryDispatchContext>,
            ) -> AnyhowResult<ExecutionProcess> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(super::super::container::ContainerError::ExecutorError(
                        executors::executors::ExecutorError::StartCancelled,
                    )
                    .into());
                }
                Ok(create_running_executor(&self.db, session.id, prompt).await)
            }
        }

        for claimed in [false, true] {
            let (db, workspace, session) = fixture().await;
            if !claimed {
                sqlx::query(
                    "CREATE TRIGGER forbid_second_hold_write BEFORE UPDATE OF failure_reason \
                     ON session_queued_messages BEGIN SELECT RAISE(ABORT, 'hold must be inserted'); END",
                )
                .execute(&db.pool)
                .await
                .unwrap();
            }
            let dispatcher = Arc::new(CancelOnce {
                calls: AtomicUsize::new(0),
                db: db.clone(),
            });
            let (service, _) = service_with_components(
                db.clone(),
                report(false, Some(false), SidEvidence::Unknown),
                Arc::new(FakeTransport),
                dispatcher.clone(),
            );
            let config = ExecutorConfig::new(BaseCodingAgent::ClaudeCode);
            if claimed {
                store_message(&db, session.id, "keep the prompt", QueuedMessageSource::Ui).await;
                assert!(!service.drain_session(session.id).await.unwrap());
            } else {
                assert!(matches!(
                    service
                        .dispatch_gate(
                            &session,
                            "keep the prompt".into(),
                            config.clone(),
                            QueuedMessageSource::Ui,
                            false
                        )
                        .await
                        .unwrap(),
                    DispatchOutcome::Queued { .. }
                ));
            }
            let held = SessionQueuedMessage::find_active(&db.pool, session.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                held.failure_reason.as_deref(),
                Some(ABNORMAL_EXECUTOR_QUEUE_HOLD)
            );
            assert_eq!(held.prompt, "keep the prompt");
            let binding = bind_confirmed_cli(
                &db,
                &workspace,
                &session,
                "22222222-2222-4222-8222-222222222222",
            )
            .await;
            let completed = create_running_executor(&db, session.id, "other work").await;
            ExecutionProcess::update_completion(
                &db.pool,
                completed.id,
                ExecutionProcessStatus::Completed,
                Some(0),
            )
            .await
            .unwrap();
            let (restarted, _) = service_with_components(
                db.clone(),
                report(true, Some(false), SidEvidence::Unknown),
                Arc::new(BlockedResumeTransport(
                    binding.id,
                    QueuedResumeState::Interrupted,
                )),
                dispatcher.clone(),
            );
            restarted.drain_all().await;
            assert_eq!(
                SessionQueuedMessage::find_active(&db.pool, session.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .failure_reason
                    .as_deref(),
                Some(ABNORMAL_EXECUTOR_QUEUE_HOLD)
            );
            CliPaneBinding::release(&db.pool, binding.id).await.unwrap();
            let (restarted, _) = service_with_components(
                db.clone(),
                report(false, Some(false), SidEvidence::Unknown),
                Arc::new(FakeTransport),
                dispatcher.clone(),
            );
            assert!(!restarted.drain_session(session.id).await.unwrap());
            assert_eq!(dispatcher.calls.load(Ordering::SeqCst), 1);
            if claimed {
                assert!(matches!(
                    restarted
                        .dispatch_gate(&session, held.prompt, config, QueuedMessageSource::Ui, true)
                        .await
                        .unwrap(),
                    DispatchOutcome::Started { .. }
                ));
            } else {
                restarted.cancel_queued(session.id).await.unwrap();
            }
            assert!(
                SessionQueuedMessage::find_active(&db.pool, session.id)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn orphaned_executor_claim_requeue_remains_held_from_automatic_dispatch() {
        let (db, _workspace, session) = fixture().await;
        let row = store_message(
            &db,
            session.id,
            "do not redispatch an orphaned claim",
            QueuedMessageSource::Ui,
        )
        .await;
        SessionQueuedMessage::claim_for_executor(&db.pool, row.id, "pre-crash-owner")
            .await
            .unwrap()
            .unwrap();
        let orphaned = create_running_executor(&db, session.id, "orphaned writer").await;
        ExecutionProcess::update_completion(
            &db.pool,
            orphaned.id,
            ExecutionProcessStatus::Failed,
            None,
        )
        .await
        .unwrap();

        let dispatcher_state = Arc::new(StdMutex::new(DispatcherState::default()));
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            Arc::new(RecordingDispatcher {
                db: db.clone(),
                state: dispatcher_state.clone(),
            }),
        );

        service.reconcile_delivery_state_from_db().await;
        let held = SessionQueuedMessage::find_by_id(&db.pool, row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(held.state, QueuedMessageState::Queued);
        assert_eq!(
            held.failure_reason.as_deref(),
            Some(ABNORMAL_EXECUTOR_QUEUE_HOLD)
        );

        assert!(!service.drain_session(session.id).await.unwrap());
        assert!(dispatcher_state.lock().unwrap().prompts.is_empty());
        assert_eq!(
            ExecutionProcess::find_by_session_id(&db.pool, session.id, true)
                .await
                .unwrap()
                .len(),
            1,
            "the held prompt must not create a replacement execution"
        );
    }

    #[tokio::test]
    async fn finish_hook_self_guards_a_non_releasing_chained_action() {
        let (db, _workspace, session) = fixture().await;
        let row = store_message(
            &db,
            session.id,
            "wait for the chained action",
            QueuedMessageSource::Ui,
        )
        .await;
        let dispatcher_state = Arc::new(StdMutex::new(DispatcherState::default()));
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            Arc::new(RecordingDispatcher {
                db: db.clone(),
                state: dispatcher_state.clone(),
            }),
        );

        assert!(
            !service
                .on_executor_finished(session.id, ExecutionProcessStatus::Completed, false)
                .await
                .unwrap()
        );
        assert!(dispatcher_state.lock().unwrap().prompts.is_empty());
        assert_eq!(
            SessionQueuedMessage::find_by_id(&db.pool, row.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            QueuedMessageState::Queued
        );
    }

    #[tokio::test]
    async fn drain_recovers_busy_resume_pane_when_finish_hook_was_missed() {
        let (db, workspace, session) = fixture().await;
        let sid = "25252525-2525-4252-8252-252525252525";
        let execution = create_running_executor(&db, session.id, "blocking writer").await;
        bind_confirmed_cli(&db, &workspace, &session, sid).await;
        ExecutionProcess::update_completion(
            &db.pool,
            execution.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        let transport_state = Arc::new(StdMutex::new(ResumeTransportState::default()));
        let transport = Arc::new(ResumeRecordingTransport {
            state: transport_state.clone(),
        });
        let (service, _) = service_with_components(
            db,
            report(false, Some(false), SidEvidence::Unknown),
            transport,
            Arc::new(NeverDispatcher),
        );

        service.drain_all().await;

        assert_eq!(
            transport_state.lock().unwrap().signals,
            [(workspace.id, sid.to_string())]
        );
    }

    #[tokio::test]
    async fn resume_ready_signal_retries_transient_failures() {
        let (db, workspace, session) = fixture().await;
        let sid = "26262626-2626-4262-8262-262626262626";
        let execution = create_running_executor(&db, session.id, "blocking writer").await;
        bind_confirmed_cli(&db, &workspace, &session, sid).await;
        ExecutionProcess::update_completion(
            &db.pool,
            execution.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        let transport_state = Arc::new(StdMutex::new(ResumeTransportState {
            signals: Vec::new(),
            failures_remaining: 2,
            waiter_gone: false,
        }));
        let transport = Arc::new(ResumeRecordingTransport {
            state: transport_state.clone(),
        });
        let (service, _) = service_with_components(
            db,
            report(false, Some(false), SidEvidence::Unknown),
            transport,
            Arc::new(NeverDispatcher),
        );

        assert!(
            !service
                .on_executor_finished(session.id, ExecutionProcessStatus::Completed, true)
                .await
                .unwrap()
        );

        assert_eq!(
            transport_state.lock().unwrap().signals,
            vec![(workspace.id, sid.to_string()); 3]
        );
    }

    #[tokio::test]
    async fn resume_ready_signal_exhaustion_is_returned_to_finish_hook() {
        let (db, workspace, session) = fixture().await;
        let sid = "27272727-2727-4272-8272-272727272727";
        let execution = create_running_executor(&db, session.id, "blocking writer").await;
        bind_confirmed_cli(&db, &workspace, &session, sid).await;
        ExecutionProcess::update_completion(
            &db.pool,
            execution.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        let transport_state = Arc::new(StdMutex::new(ResumeTransportState {
            signals: Vec::new(),
            failures_remaining: RESUME_SIGNAL_ATTEMPTS,
            waiter_gone: false,
        }));
        let transport = Arc::new(ResumeRecordingTransport {
            state: transport_state.clone(),
        });
        let (service, _) = service_with_components(
            db,
            report(false, Some(false), SidEvidence::Unknown),
            transport,
            Arc::new(NeverDispatcher),
        );

        let error = service
            .on_executor_finished(session.id, ExecutionProcessStatus::Completed, true)
            .await
            .unwrap_err();

        assert!(matches!(error, CliCollabError::Transport { .. }));
        assert_eq!(
            transport_state.lock().unwrap().signals,
            vec![(workspace.id, sid.to_string()); RESUME_SIGNAL_ATTEMPTS as usize]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn finish_hook_follow_up_takes_released_lock_on_first_attempt() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        use utils::claude_transcript_restore::ConversationLock;

        let (db, _, session) = fixture().await;
        let temp = tempfile::tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/../../..")).unwrap();
        let home = temp.path().to_path_buf();
        let projects = home.join("projects");
        std::fs::create_dir(&projects).unwrap();
        std::fs::set_permissions(&projects, std::fs::Permissions::from_mode(0o700)).unwrap();
        let uid = std::fs::metadata(&home).unwrap().uid();
        let sid = Uuid::new_v4().to_string();
        let executor_lock =
            ConversationLock::acquire(&home, Some(&home), &home, &sid, uid).unwrap();
        let finished = create_running_executor(&db, session.id, "first turn").await;
        let serialized = serde_json::to_string(&executor_config()).unwrap();
        SessionQueuedMessage::store(
            &db.pool,
            session.id,
            "follow-up",
            Some(&serialized),
            QueuedMessageSource::Ui,
            false,
        )
        .await
        .unwrap();
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            Arc::new(LockCheckingDispatcher {
                db: db.clone(),
                home,
                sid,
                uid,
            }),
        );
        // Slice 6 must release the real executor lock before this completion write.
        drop(executor_lock);
        ExecutionProcess::update_completion(
            &db.pool,
            finished.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        assert!(
            service
                .on_executor_finished(session.id, ExecutionProcessStatus::Completed, true)
                .await
                .unwrap()
        );
        assert!(
            SessionQueuedMessage::find_active(&db.pool, session.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn blocked_resume_binding_holds_queue_until_release() {
        let (db, workspace, session) = fixture().await;
        let sid = "22222222-2222-4222-8222-222222222222";
        let binding = bind_confirmed_cli(&db, &workspace, &session, sid).await;
        let (service, probe) = service_with_components(
            db.clone(),
            report(true, Some(false), SidEvidence::Unknown),
            Arc::new(BlockedResumeTransport(
                binding.id,
                QueuedResumeState::Blocked,
            )),
            Arc::new(NeverDispatcher),
        );
        let serialized = serde_json::to_string(&executor_config()).unwrap();
        SessionQueuedMessage::store(
            &db.pool,
            session.id,
            "keep queued",
            Some(&serialized),
            QueuedMessageSource::Ui,
            false,
        )
        .await
        .unwrap();
        // Use a fresh service: the durable marker must work without an in-memory signal.
        assert!(!service.drain_session(session.id).await.unwrap());
        assert!(
            !service
                .on_executor_finished(session.id, ExecutionProcessStatus::Completed, true)
                .await
                .unwrap()
        );
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::CliAmbiguous
        );
        assert_eq!(
            SessionQueuedMessage::find_active(&db.pool, session.id)
                .await
                .unwrap()
                .unwrap()
                .prompt,
            "keep queued"
        );
        assert!(CliPaneBinding::release(&db.pool, binding.id).await.unwrap());
        *probe.0.lock().unwrap() =
            report(true, Some(true), SidEvidence::ConfirmedResume(sid.into()));
        assert!(!service.drain_session(session.id).await.unwrap());
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::CliAmbiguous
        );
        bind_confirmed_cli(&db, &workspace, &session, sid).await;
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::Cli {
                claude_session_id: Some(sid.into()),
                program: "claude".into(),
                guarded_pane: None,
            }
        );
    }

    #[tokio::test]
    async fn interrupted_resume_parks_prompt_when_selected_pane_probe_fails() {
        let (db, workspace, session) = fixture().await;
        let binding = bind_confirmed_cli(
            &db,
            &workspace,
            &session,
            "22222222-2222-4222-8222-222222222222",
        )
        .await;
        store_message(&db, session.id, "keep queued", QueuedMessageSource::Ui).await;
        let (service, _) = service_with_components(
            db.clone(),
            ProbeReport::failed(),
            Arc::new(BlockedResumeTransport(
                binding.id,
                QueuedResumeState::Interrupted,
            )),
            Arc::new(NeverDispatcher),
        );

        assert!(!service.drain_session(session.id).await.unwrap());
        let row = SessionQueuedMessage::find_active(&db.pool, session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, QueuedMessageState::Queued);
        assert_eq!(row.prompt, "keep queued");
        assert_eq!(
            row.failure_reason.as_deref(),
            Some(INTERRUPTED_RESUME_REASON)
        );
    }

    #[tokio::test]
    async fn dispatch_gate_routes_confirmed_cli_through_pasting_to_pasted() {
        let (db, workspace, session) = fixture().await;
        let sid = "22222222-2222-4222-8222-222222222222";
        bind_confirmed_cli(&db, &workspace, &session, sid).await;
        let transport_state = Arc::new(StdMutex::new(TransportState::default()));
        let transport = Arc::new(RecordingTransport {
            db: db.clone(),
            session_id: session.id,
            state: transport_state.clone(),
            paste_succeeds: true,
        });
        let (service, _) = service_with_components(
            db.clone(),
            report(
                true,
                Some(true),
                SidEvidence::ConfirmedResume(sid.to_string()),
            ),
            transport,
            Arc::new(NeverDispatcher),
        );

        let outcome = service
            .dispatch_gate(
                &session,
                "route to CLI".to_string(),
                executor_config(),
                QueuedMessageSource::Ui,
                false,
            )
            .await
            .unwrap();
        let DispatchOutcome::RoutedToCli { delivery } = outcome else {
            panic!("confirmed CLI must receive the prompt");
        };
        let message = delivery.message().unwrap();
        assert_eq!(message.data.message, "route to CLI");
        assert_eq!(message.state, QueuedMessageState::Pasted);
        assert_eq!(message.claude_session_id.as_deref(), Some(sid));
        let observations = transport_state.lock().unwrap();
        assert_eq!(observations.pasted_prompts, ["route to CLI"]);
        assert_eq!(observations.observed_states, [QueuedMessageState::Pasting]);
    }

    fn codex_report(agent_running: Option<bool>, sid_evidence: SidEvidence) -> ProbeReport {
        ProbeReport {
            agent_program: (agent_running == Some(true)).then(|| "codex".to_string()),
            ..report(true, agent_running, sid_evidence)
        }
    }

    #[tokio::test]
    async fn dispatch_gate_routes_a_resumed_codex_thread_to_codex_only() {
        let (db, workspace, session) = fixture().await;
        let thread = "019e6f10-4f27-7d02-9a4b-4f3c2d1e0a55";
        bind_confirmed_cli(&db, &workspace, &session, thread).await;
        let transport_state = Arc::new(StdMutex::new(TransportState::default()));
        let transport = Arc::new(RecordingTransport {
            db: db.clone(),
            session_id: session.id,
            state: transport_state.clone(),
            paste_succeeds: true,
        });
        let (service, _) = service_with_components(
            db.clone(),
            codex_report(Some(true), SidEvidence::ConfirmedResume(thread.to_string())),
            transport,
            Arc::new(NeverDispatcher),
        );

        let outcome = service
            .dispatch_gate(
                &session,
                "route to Codex".to_string(),
                executor_config(),
                QueuedMessageSource::Ui,
                false,
            )
            .await
            .unwrap();
        let DispatchOutcome::RoutedToCli { delivery } = outcome else {
            panic!("a resumed Codex thread must receive the prompt");
        };
        let message = delivery.message().unwrap();
        assert_eq!(message.state, QueuedMessageState::Pasted);
        assert_eq!(message.claude_session_id.as_deref(), Some(thread));
        let observations = transport_state.lock().unwrap();
        assert_eq!(observations.pasted_prompts, ["route to Codex"]);
        assert_eq!(observations.programs, ["codex"]);
    }

    #[tokio::test]
    async fn a_live_codex_pane_is_never_a_free_writer() {
        let (db, workspace, session) = fixture().await;
        let thread = "019e6f10-4f27-7d02-9a4b-4f3c2d1e0a55";
        let other = "019e6f10-4f27-7d02-9a4b-4f3c2d1e0a66";
        bind_confirmed_cli(&db, &workspace, &session, thread).await;
        let (service, probe) = service(
            db.clone(),
            codex_report(Some(true), SidEvidence::ConfirmedResume(other.to_string())),
        );
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::CliAmbiguous
        );
        *probe.0.lock().unwrap() = codex_report(Some(true), SidEvidence::NoResumeArg);
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::CliAmbiguous
        );
        *probe.0.lock().unwrap() = codex_report(Some(true), SidEvidence::Ambiguous);
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::CliAmbiguous
        );
        // A running agent the probe cannot name fails closed.
        *probe.0.lock().unwrap() = ProbeReport {
            agent_program: None,
            ..codex_report(Some(true), SidEvidence::ConfirmedResume(thread.to_string()))
        };
        assert_eq!(service.derive_lease(&session).await, WriterLease::Busy);
        *probe.0.lock().unwrap() =
            codex_report(Some(true), SidEvidence::ConfirmedResume(thread.to_string()));
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::Cli {
                claude_session_id: Some(thread.to_string()),
                program: "codex".to_string(),
                guarded_pane: None,
            }
        );
    }

    #[tokio::test]
    async fn a_confirmed_codex_resume_keeps_the_handoff_guard_until_codex_runs() {
        let (db, workspace, session) = fixture().await;
        let thread = "019e6f10-4f27-7d02-9a4b-4f3c2d1e0a55";
        let binding = bind_confirmed_cli(&db, &workspace, &session, thread).await;
        let (service, probe) = service_with_components(
            db.clone(),
            codex_report(Some(false), SidEvidence::Unknown),
            Arc::new(BlockedResumeTransport(
                binding.id,
                QueuedResumeState::Confirmed,
            )),
            Arc::new(NeverDispatcher),
        );
        // The pane wrote its receipt and has yet to exec Codex.
        service
            .resume_signaled_bindings
            .lock()
            .await
            .insert(binding.id);
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::CliAmbiguous
        );
        *probe.0.lock().unwrap() =
            codex_report(Some(true), SidEvidence::ConfirmedResume(thread.to_string()));
        assert_eq!(
            service.derive_lease(&session).await,
            WriterLease::Cli {
                claude_session_id: Some(thread.to_string()),
                program: "codex".to_string(),
                guarded_pane: None,
            }
        );
    }

    #[tokio::test]
    async fn dispatch_gate_queues_ambiguous_sid_without_pasting() {
        let (db, workspace, session) = fixture().await;
        let sid = "23232323-2323-4232-8232-232323232323";
        bind_confirmed_cli(&db, &workspace, &session, sid).await;
        let transport_state = Arc::new(StdMutex::new(TransportState::default()));
        let transport = Arc::new(RecordingTransport {
            db: db.clone(),
            session_id: session.id,
            state: transport_state.clone(),
            paste_succeeds: true,
        });
        let (service, _) = service_with_components(
            db,
            report(true, Some(true), SidEvidence::Ambiguous),
            transport,
            Arc::new(NeverDispatcher),
        );

        let outcome = service
            .dispatch_gate(
                &session,
                "do not paste ambiguously".to_string(),
                executor_config(),
                QueuedMessageSource::Ui,
                false,
            )
            .await
            .unwrap();
        let DispatchOutcome::Queued { status } = outcome else {
            panic!("ambiguous CLI sid must queue the prompt");
        };
        assert_eq!(
            status.message().unwrap().data.message,
            "do not paste ambiguously"
        );
        assert!(transport_state.lock().unwrap().pasted_prompts.is_empty());
    }

    #[tokio::test]
    async fn antigravity_follow_up_refuses_a_released_cli_first_pane() {
        let (db, workspace, mut session) = fixture().await;
        let executor = BaseCodingAgent::Antigravity;
        Session::update_executor(&db.pool, session.id, &executor.to_string())
            .await
            .unwrap();
        session.executor = Some(executor.to_string());
        Session::set_cli_model_effort(&db.pool, session.id, Some("fixture-model"), None)
            .await
            .unwrap();
        let binding = CliPaneBinding::record_launch(
            &db.pool,
            workspace.id,
            session.id,
            None,
            CliPaneBoundVia::CliFresh,
        )
        .await
        .unwrap();
        CliPaneBinding::release(&db.pool, binding.id).await.unwrap();
        let (service, _) = service(db.clone(), report(false, Some(false), SidEvidence::Unknown));

        let result = service
            .dispatch_gate(
                &session,
                "follow-up".into(),
                ExecutorConfig::new(executor),
                QueuedMessageSource::Ui,
                false,
            )
            .await;
        assert!(
            matches!(result, Err(CliCollabError::FollowUpNotSupported(reason)) if reason == UNVERIFIED_CONVERSATION)
        );
        assert!(
            SessionQueuedMessage::find_active(&db.pool, session.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            WorkspaceSpawnReservation::acquire(&db.pool, workspace.id, SpawnReservationHolder::Cli)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn antigravity_oversized_prompt_creates_no_queue_row() {
        let (db, _, session) = fixture().await;
        let (service, _) = service(db.clone(), report(false, Some(false), SidEvidence::Unknown));
        let config = ExecutorConfig::new(BaseCodingAgent::Antigravity);
        let prompt = "x".repeat(100_001);
        let result = service
            .queue_message(
                &session,
                prompt.clone(),
                config.clone(),
                QueuedMessageSource::Ui,
                false,
            )
            .await;
        assert!(matches!(result, Err(CliCollabError::InvalidPrompt(_))));
        let result = service
            .dispatch_gate(&session, prompt, config, QueuedMessageSource::Ui, false)
            .await;
        assert!(matches!(result, Err(CliCollabError::InvalidPrompt(_))));
        assert!(
            SessionQueuedMessage::find_active(&db.pool, session.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn dispatch_gate_starts_free_executor_with_scoped_reservation() {
        let (db, _workspace, session) = fixture().await;
        let dispatcher_state = Arc::new(StdMutex::new(DispatcherState::default()));
        let dispatcher = Arc::new(RecordingDispatcher {
            db: db.clone(),
            state: dispatcher_state.clone(),
        });
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            dispatcher,
        );

        let outcome = service
            .dispatch_gate(
                &session,
                "start immediately".to_string(),
                executor_config(),
                QueuedMessageSource::Ui,
                false,
            )
            .await
            .unwrap();
        let DispatchOutcome::Started { execution_process } = outcome else {
            panic!("free lease must start the executor");
        };
        assert_eq!(execution_process.session_id, session.id);
        let (prompts, reservation_seen) = {
            let state = dispatcher_state.lock().unwrap();
            (state.prompts.clone(), state.reservation_seen)
        };
        assert_eq!(prompts, ["start immediately"]);
        assert!(reservation_seen);
        assert!(
            WorkspaceSpawnReservation::find(&db.pool, session.workspace_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            SessionQueuedMessage::find_active(&db.pool, session.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[cfg(all(target_os = "linux", not(feature = "qa-mode")))]
    #[tokio::test]
    async fn refused_restore_holds_follow_up_and_retry_until_explicit_dispatch() {
        use executors::executors::ExecutorError;

        struct RefusingRestore {
            db: DBService,
            calls: AtomicUsize,
        }
        #[async_trait]
        impl CliExecutorDispatcher for RefusingRestore {
            async fn dispatch(
                &self,
                session: &Session,
                prompt: &str,
                _: &ExecutorConfig,
                _: Option<&RetryDispatchContext>,
            ) -> AnyhowResult<ExecutionProcess> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let process = create_running_executor(&self.db, session.id, prompt).await;
                ExecutionProcess::update_completion(
                    &self.db.pool,
                    process.id,
                    db::models::execution_process::ExecutionProcessStatus::Failed,
                    Some(1),
                )
                .await?;
                Err(super::super::container::ContainerError::from(
                    ExecutorError::ClaudeTranscriptRestore("fixture refusal".into()),
                )
                .into())
            }

            async fn prepare_retry(
                &self,
                _: &Session,
                _: &str,
                _: &ExecutorConfig,
                _: &RetryDispatchContext,
                _: CancellationToken,
            ) -> AnyhowResult<Option<PreparedRetry>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(ExecutorError::ClaudeTranscriptRestore("fixture refusal".into()).into())
            }
        }

        for retry in [false, true] {
            let (db, _, session) = fixture().await;
            let dispatcher = Arc::new(RefusingRestore {
                db: db.clone(),
                calls: AtomicUsize::new(0),
            });
            let (service, _) = service_with_components(
                db.clone(),
                report(false, Some(false), SidEvidence::Unknown),
                Arc::new(FakeTransport),
                dispatcher.clone(),
            );
            let config = executor_config();
            let context = retry.then(|| RetryDispatchContext {
                process_id: Uuid::new_v4(),
                force_when_dirty: false,
                perform_git_reset: true,
                reset_to_message_id: None,
            });
            let json = context
                .as_ref()
                .map(|context| serde_json::to_string(context).unwrap());
            SessionQueuedMessage::insert_with_context(
                &db.pool,
                session.id,
                "held prompt",
                Some(&serde_json::to_string(&config).unwrap()),
                json.as_deref(),
                QueuedMessageSource::Ui,
                None,
            )
            .await
            .unwrap();
            let initial_calls = if let Some(context) = &context {
                let before = SessionQueuedMessage::find_active(&db.pool, session.id)
                    .await
                    .unwrap()
                    .unwrap();
                let mut other_config = config.clone();
                other_config.variant = Some("other".into());
                let mut other_context = context.clone();
                other_context.force_when_dirty = true;
                for (prompt, config, context) in [
                    ("replacement", config.clone(), context.clone()),
                    ("held prompt", other_config, context.clone()),
                    ("held prompt", config.clone(), other_context),
                ] {
                    assert!(matches!(
                        service
                            .dispatch_retry(
                                &session,
                                prompt.into(),
                                config,
                                QueuedMessageSource::Ui,
                                true,
                                context
                            )
                            .await,
                        Err(CliCollabError::ClaudeTranscriptRestore(_))
                    ));
                    let after = SessionQueuedMessage::find_active(&db.pool, session.id)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        serde_json::to_vec(&after).unwrap(),
                        serde_json::to_vec(&before).unwrap()
                    );
                    assert_eq!(after.dispatch_context, before.dispatch_context);
                }
                3
            } else {
                0
            };
            for _ in 0..3 {
                service.drain_all().await;
            }
            let held = SessionQueuedMessage::find_active(&db.pool, session.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(held.state, QueuedMessageState::Queued);
            assert_eq!(held.prompt, "held prompt");
            assert_eq!(held.dispatch_context, json);
            assert_eq!(held.failure_reason.as_deref(), Some(RESTORE_QUEUE_HOLD));
            assert_eq!(dispatcher.calls.load(Ordering::SeqCst), initial_calls + 1);
            let count: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM execution_processes WHERE session_id = ?")
                    .bind(session.id)
                    .fetch_one(&db.pool)
                    .await
                    .unwrap();
            assert_eq!(count, i64::from(!retry));
            if let Some(context) = context {
                assert!(matches!(
                    service.dispatch_retry(&session, "held prompt".into(), config, QueuedMessageSource::Ui, true, context).await,
                    Err(CliCollabError::ClaudeTranscriptRestore(reason)) if reason == "fixture refusal"
                ));
            }
        }
    }

    #[tokio::test]
    async fn dispatcher_error_releases_reservation_and_requeues_prompt() {
        let (db, _workspace, session) = fixture().await;
        let dispatcher_state = Arc::new(StdMutex::new(DispatcherState::default()));
        let dispatcher = Arc::new(FailingDispatcher {
            db: db.clone(),
            state: dispatcher_state.clone(),
        });
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            dispatcher,
        );

        let outcome = service
            .dispatch_gate(
                &session,
                "preserve failed dispatch".to_string(),
                executor_config(),
                QueuedMessageSource::Ui,
                false,
            )
            .await
            .unwrap();

        let DispatchOutcome::Queued { status } = outcome else {
            panic!("dispatcher failure must return the prompt to the queue");
        };
        assert_eq!(
            status.message().unwrap().data.message,
            "preserve failed dispatch"
        );
        let (prompts, reservation_seen) = {
            let state = dispatcher_state.lock().unwrap();
            (state.prompts.clone(), state.reservation_seen)
        };
        assert_eq!(prompts, ["preserve failed dispatch"]);
        assert!(reservation_seen);
        assert!(
            WorkspaceSpawnReservation::find(&db.pool, session.workspace_id)
                .await
                .unwrap()
                .is_none()
        );
        let queued = SessionQueuedMessage::find_active(&db.pool, session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued.state, QueuedMessageState::Queued);
        assert_eq!(queued.prompt, "preserve failed dispatch");
    }

    #[tokio::test]
    async fn destructive_retry_spawn_failure_reports_reset_before_queueing() {
        let (db, _workspace, session) = fixture().await;
        let reset_succeeded = Arc::new(AtomicBool::new(false));
        let (service, _) = service_with_components(
            db,
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            Arc::new(ResetThenFailingDispatcher {
                reset_succeeded: reset_succeeded.clone(),
            }),
        );
        let retry = RetryDispatchContext {
            process_id: Uuid::new_v4(),
            force_when_dirty: true,
            perform_git_reset: true,
            reset_to_message_id: Some("assistant-message".to_string()),
        };

        let outcome = service
            .dispatch_retry(
                &session,
                "retry after reset".to_string(),
                executor_config(),
                QueuedMessageSource::Ui,
                false,
                retry,
            )
            .await
            .unwrap();

        assert!(reset_succeeded.load(Ordering::SeqCst));
        let DispatchOutcome::Queued { status } = outcome else {
            panic!("a post-reset spawn failure must preserve the prompt");
        };
        assert_eq!(
            status.message().unwrap().failure_reason.as_deref(),
            Some(DESTRUCTIVE_RETRY_START_FAILURE_REASON)
        );
    }

    #[tokio::test]
    async fn retry_conflict_never_invokes_destructive_dispatcher() {
        let (db, _workspace, session) = fixture().await;
        store_message(&db, session.id, "already queued", QueuedMessageSource::Ui).await;
        let dispatcher_state = Arc::new(StdMutex::new(DispatcherState::default()));
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            Arc::new(RecordingDispatcher {
                db,
                state: dispatcher_state.clone(),
            }),
        );
        let retry = RetryDispatchContext {
            process_id: Uuid::new_v4(),
            force_when_dirty: false,
            perform_git_reset: true,
            reset_to_message_id: Some("assistant-message".to_string()),
        };

        let outcome = service
            .dispatch_retry(
                &session,
                "retry prompt".to_string(),
                executor_config(),
                QueuedMessageSource::Ui,
                false,
                retry,
            )
            .await
            .unwrap();

        assert!(matches!(outcome, DispatchOutcome::Conflict { .. }));
        assert!(dispatcher_state.lock().unwrap().prompts.is_empty());
    }

    #[tokio::test]
    async fn queued_retry_preserves_reset_and_transcript_context_until_dispatch() {
        let (db, _workspace, session) = fixture().await;
        let blocker = create_running_executor(&db, session.id, "block retry").await;
        let dispatcher_state = Arc::new(StdMutex::new(DispatcherState::default()));
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            Arc::new(RecordingDispatcher {
                db,
                state: dispatcher_state.clone(),
            }),
        );
        let retry = RetryDispatchContext {
            process_id: Uuid::new_v4(),
            force_when_dirty: true,
            perform_git_reset: true,
            reset_to_message_id: Some("assistant-message".to_string()),
        };

        let outcome = service
            .dispatch_retry(
                &session,
                "retry prompt".to_string(),
                executor_config(),
                QueuedMessageSource::Ui,
                false,
                retry.clone(),
            )
            .await
            .unwrap();

        assert!(matches!(outcome, DispatchOutcome::Queued { .. }));
        assert!(dispatcher_state.lock().unwrap().retry_contexts.is_empty());

        ExecutionProcess::update_completion(
            &service.db.pool,
            blocker.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        assert!(service.drain_session(session.id).await.unwrap());
        assert_eq!(
            dispatcher_state.lock().unwrap().retry_contexts,
            [Some(retry)]
        );
    }

    #[tokio::test]
    async fn slow_executor_dispatch_is_not_reconciled_or_run_twice() {
        let (db, _workspace, session) = fixture().await;
        let row = store_message(&db, session.id, "run exactly once", QueuedMessageSource::Ui).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            Arc::new(FakeTransport),
            Arc::new(SlowDispatcher {
                db: db.clone(),
                calls: calls.clone(),
                started: started.clone(),
                release: release.clone(),
            }),
        );
        let service = Arc::new(service);
        let draining = {
            let service = service.clone();
            tokio::spawn(async move { service.drain_session(session.id).await })
        };

        started.notified().await;
        let older_than_paste_grace =
            Utc::now() - PASTING_STARTUP_GRACE - ChronoDuration::seconds(1);
        sqlx::query("UPDATE session_queued_messages SET updated_at = ? WHERE id = ?")
            .bind(older_than_paste_grace)
            .bind(row.id)
            .execute(&db.pool)
            .await
            .unwrap();
        let reconciled = SessionQueuedMessage::reconcile(
            &db.pool,
            Utc::now(),
            PASTING_STARTUP_GRACE,
            PASTE_ACK_HARD_CAP,
            Some(&service.executor_claim_owner),
            Some(&service.paste_claim_owner),
        )
        .await
        .unwrap();
        assert_eq!(reconciled.requeued_pasting, 0);
        assert_eq!(
            SessionQueuedMessage::find_by_id(&db.pool, row.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            QueuedMessageState::Pasting
        );

        release.notify_one();
        assert!(draining.await.unwrap().unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            SessionQueuedMessage::find_by_id(&db.pool, row.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            QueuedMessageState::Consumed
        );

        let execution = ExecutionProcess::find_running(&db.pool)
            .await
            .unwrap()
            .pop()
            .unwrap();
        ExecutionProcess::update_completion(
            &db.pool,
            execution.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        assert!(
            !service
                .on_executor_finished(session.id, ExecutionProcessStatus::Completed, true)
                .await
                .unwrap()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn slow_paste_is_not_reconciled_or_submitted_twice() {
        let (db, workspace, session) = fixture().await;
        let sid = "41414141-4141-4141-8141-414141414141";
        bind_confirmed_cli(&db, &workspace, &session, sid).await;
        let row = store_message(
            &db,
            session.id,
            "paste exactly once",
            QueuedMessageSource::Ui,
        )
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (service, _) = service_with_components(
            db.clone(),
            report(
                true,
                Some(true),
                SidEvidence::ConfirmedResume(sid.to_string()),
            ),
            Arc::new(SlowPasteTransport {
                calls: calls.clone(),
                started: started.clone(),
                release: release.clone(),
            }),
            Arc::new(NeverDispatcher),
        );
        let service = Arc::new(service);
        let draining = {
            let service = service.clone();
            tokio::spawn(async move { service.drain_session(session.id).await })
        };

        started.notified().await;
        let older_than_paste_grace =
            Utc::now() - PASTING_STARTUP_GRACE - ChronoDuration::seconds(1);
        sqlx::query("UPDATE session_queued_messages SET updated_at = ? WHERE id = ?")
            .bind(older_than_paste_grace)
            .bind(row.id)
            .execute(&db.pool)
            .await
            .unwrap();
        service.reconcile_delivery_state_from_db().await;

        release.notify_one();
        assert!(draining.await.unwrap().unwrap());
        let _ = service.drain_session(session.id).await.unwrap();

        let native_file = CliNativeFile::register(
            &db.pool,
            &RegisterCliNativeFile {
                claude_session_id: sid,
                dir_path: "/tmp/slow-paste-native",
                file_name: "slow-paste.jsonl",
                discovered_workspace_id: Some(workspace.id),
                dev: 1,
                inode: 41,
                observed_size: 1,
                observed_mtime_ms: None,
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO cli_native_records \
                 (file_id, line_seq, claude_session_id, uuid, kind, raw, \
                  disposition, bound_queued_message_id) \
             VALUES (?, 0, ?, ?, 'user', '{}', 'renderable', ?)",
        )
        .bind(native_file.id)
        .bind(sid)
        .bind("slow-paste-user")
        .bind(row.id)
        .execute(&db.pool)
        .await
        .unwrap();
        service.reconcile_delivery_state_from_db().await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let delivered = SessionQueuedMessage::find_by_id(&db.pool, row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.state, QueuedMessageState::Imported);
        assert!(delivered.acked_at.is_some());
    }

    #[tokio::test]
    async fn paste_slot_does_not_report_delivery_after_losing_its_claim() {
        let (db, workspace, session) = fixture().await;
        let sid = "42424242-4242-4242-8242-424242424242";
        bind_confirmed_cli(&db, &workspace, &session, sid).await;
        let row = store_message(&db, session.id, "lose paste claim", QueuedMessageSource::Ui).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (service, _) = service_with_components(
            db.clone(),
            report(
                true,
                Some(true),
                SidEvidence::ConfirmedResume(sid.to_string()),
            ),
            Arc::new(SlowPasteTransport {
                calls: calls.clone(),
                started: started.clone(),
                release: release.clone(),
            }),
            Arc::new(NeverDispatcher),
        );
        let service = Arc::new(service);
        let draining = {
            let service = service.clone();
            tokio::spawn(async move { service.drain_session(session.id).await })
        };

        started.notified().await;
        assert!(
            SessionQueuedMessage::requeue(&db.pool, row.id, Some("claim cancelled"))
                .await
                .unwrap()
        );
        release.notify_one();

        let result = draining.await.unwrap();
        assert!(matches!(
            result,
            Err(CliCollabError::PasteClaimLost(id)) if id == row.id
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            SessionQueuedMessage::find_by_id(&db.pool, row.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            QueuedMessageState::Queued
        );
    }

    #[tokio::test]
    async fn paste_claim_crash_before_delivery_requeues_without_false_evidence() {
        let (db, workspace, session) = fixture().await;
        let sid = "43434343-4343-4343-8343-434343434343";
        bind_confirmed_cli(&db, &workspace, &session, sid).await;
        let row = store_message(
            &db,
            session.id,
            "retry a paste that never reached the pane",
            QueuedMessageSource::Ui,
        )
        .await;
        SessionQueuedMessage::claim_for_paste(&db.pool, row.id, Some(sid), "pre-crash-paste-owner")
            .await
            .unwrap()
            .unwrap();

        let transport_state = Arc::new(StdMutex::new(TransportState::default()));
        let transport = Arc::new(RecordingTransport {
            db: db.clone(),
            session_id: session.id,
            state: transport_state.clone(),
            paste_succeeds: true,
        });
        let (service, _) = service_with_components(
            db.clone(),
            report(
                true,
                Some(true),
                SidEvidence::ConfirmedResume(sid.to_string()),
            ),
            transport,
            Arc::new(NeverDispatcher),
        );

        service.reconcile_delivery_state_from_db().await;
        let requeued = SessionQueuedMessage::find_by_id(&db.pool, row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(requeued.state, QueuedMessageState::Queued);
        assert!(requeued.pasted_at.is_none());
        assert!(!requeued.was_requeued_from_pasted());

        assert!(service.drain_session(session.id).await.unwrap());
        assert_eq!(
            transport_state.lock().unwrap().pasted_prompts,
            ["retry a paste that never reached the pane"]
        );
        let delivered = SessionQueuedMessage::find_by_id(&db.pool, row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.state, QueuedMessageState::Pasted);
        assert!(delivered.pasted_at.is_some());
    }

    #[tokio::test]
    async fn replace_contract_preserves_conflict_details_and_rejects_in_flight_replace() {
        let (db, _workspace, session) = fixture().await;
        let (service, _) = service(db.clone(), report(false, Some(false), SidEvidence::Unknown));

        let first = service
            .queue_message(
                &session,
                "queued from recovery".to_string(),
                executor_config(),
                QueuedMessageSource::Recovery,
                false,
            )
            .await
            .unwrap();
        let QueueMutation::Stored(status) = first else {
            panic!("empty slot must accept the first prompt");
        };
        let first_id = status.message().unwrap().id;

        let conflict = service
            .queue_message(
                &session,
                "new UI prompt".to_string(),
                executor_config(),
                QueuedMessageSource::Ui,
                false,
            )
            .await
            .unwrap();
        let QueueMutation::Conflict(status) = conflict else {
            panic!("queued replacement requires explicit confirmation");
        };
        let conflict_message = status.message().unwrap();
        assert_eq!(conflict_message.id, first_id);
        assert_eq!(conflict_message.data.message, "queued from recovery");
        assert_eq!(conflict_message.source, QueuedMessageSource::Recovery);

        let replaced = service
            .queue_message(
                &session,
                "new UI prompt".to_string(),
                executor_config(),
                QueuedMessageSource::Ui,
                true,
            )
            .await
            .unwrap();
        let QueueMutation::Stored(status) = replaced else {
            panic!("explicit queued replacement must succeed");
        };
        let replaced_message = status.message().unwrap();
        assert_eq!(replaced_message.id, first_id);
        assert_eq!(replaced_message.data.message, "new UI prompt");
        assert_eq!(replaced_message.source, QueuedMessageSource::Ui);

        SessionQueuedMessage::claim_for_paste(&db.pool, first_id, Some("sid"), "test-paste-owner")
            .await
            .unwrap()
            .unwrap();
        assert!(
            SessionQueuedMessage::mark_pasted(&db.pool, first_id, "test-paste-owner")
                .await
                .unwrap()
        );
        let in_flight = service
            .queue_message(
                &session,
                "replace pasted".to_string(),
                executor_config(),
                QueuedMessageSource::Recovery,
                true,
            )
            .await
            .unwrap();
        let QueueMutation::Conflict(status) = in_flight else {
            panic!("pasted delivery must never be replaced");
        };
        let in_flight_message = status.message().unwrap();
        assert_eq!(in_flight_message.id, first_id);
        assert_eq!(in_flight_message.data.message, "new UI prompt");
        assert_eq!(in_flight_message.state, QueuedMessageState::Pasted);
    }

    #[tokio::test]
    async fn delivery_reconciliation_keeps_long_live_paste_without_repasting() {
        let (db, workspace, session) = fixture().await;
        let sid = "31313131-3131-4131-8131-313131313131";
        let binding = bind_confirmed_cli(&db, &workspace, &session, sid).await;
        let row = store_message(
            &db,
            session.id,
            "wait through long CLI turn",
            QueuedMessageSource::Ui,
        )
        .await;
        SessionQueuedMessage::claim_for_paste(&db.pool, row.id, Some(sid), "test-paste-owner")
            .await
            .unwrap()
            .unwrap();
        SessionQueuedMessage::mark_pasted(&db.pool, row.id, "test-paste-owner")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE cli_pane_bindings \
             SET created_at = datetime('now', '-32 seconds') WHERE id = ?",
        )
        .bind(binding.id)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE session_queued_messages \
             SET pasted_at = datetime('now', '-31 seconds') WHERE id = ?",
        )
        .bind(row.id)
        .execute(&db.pool)
        .await
        .unwrap();
        let transport_state = Arc::new(StdMutex::new(TransportState::default()));
        let transport = Arc::new(RecordingTransport {
            db: db.clone(),
            session_id: session.id,
            state: transport_state.clone(),
            paste_succeeds: true,
        });
        let (service, _) = service_with_components(
            db.clone(),
            report(
                true,
                Some(true),
                SidEvidence::ConfirmedResume(sid.to_string()),
            ),
            transport,
            Arc::new(NeverDispatcher),
        );

        service.reconcile_delivery_state_from_db().await;

        let row = SessionQueuedMessage::find_by_id(&db.pool, row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, QueuedMessageState::Pasted);
        assert_eq!(row.prompt, "wait through long CLI turn");
        assert!(row.failure_reason.is_none());
        assert!(!service.drain_session(session.id).await.unwrap());
        assert!(transport_state.lock().unwrap().pasted_prompts.is_empty());
    }

    #[tokio::test]
    async fn delivery_reconciliation_requeues_dead_pane_with_notice() {
        let (db, workspace, session) = fixture().await;
        let sid = "32323232-3232-4232-8232-323232323232";
        let binding = bind_confirmed_cli(&db, &workspace, &session, sid).await;
        let row = store_message(
            &db,
            session.id,
            "recover after pane death",
            QueuedMessageSource::Recovery,
        )
        .await;
        SessionQueuedMessage::claim_for_paste(&db.pool, row.id, Some(sid), "test-paste-owner")
            .await
            .unwrap()
            .unwrap();
        SessionQueuedMessage::mark_pasted(&db.pool, row.id, "test-paste-owner")
            .await
            .unwrap();
        let pasted_at = SessionQueuedMessage::find_by_id(&db.pool, row.id)
            .await
            .unwrap()
            .unwrap()
            .pasted_at;
        let (service, _) = service(db.clone(), report(false, Some(false), SidEvidence::Unknown));

        service.reconcile_delivery_state_from_db().await;

        let row = SessionQueuedMessage::find_by_id(&db.pool, row.id)
            .await
            .unwrap()
            .unwrap();
        assert!(row.was_requeued_from_pasted());
        assert_eq!(row.pasted_at, pasted_at);
        assert_eq!(
            row.failure_reason.as_deref(),
            Some(db::models::session_queued_message::PASTED_REQUEUE_FAILURE_REASON)
        );
        assert!(
            CliPaneBinding::find_by_id(&db.pool, binding.id)
                .await
                .unwrap()
                .unwrap()
                .released_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn delivery_reconciliation_hard_cap_requeues_with_notice() {
        let (db, workspace, session) = fixture().await;
        let sid = "33333333-3333-4333-8333-333333333333";
        let binding = bind_confirmed_cli(&db, &workspace, &session, sid).await;
        let row = store_message(
            &db,
            session.id,
            "hard capped CLI delivery",
            QueuedMessageSource::Ui,
        )
        .await;
        SessionQueuedMessage::claim_for_paste(&db.pool, row.id, Some(sid), "test-paste-owner")
            .await
            .unwrap()
            .unwrap();
        SessionQueuedMessage::mark_pasted(&db.pool, row.id, "test-paste-owner")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE cli_pane_bindings \
             SET created_at = datetime('now', '-17 minutes') WHERE id = ?",
        )
        .bind(binding.id)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE session_queued_messages \
             SET pasted_at = datetime('now', '-16 minutes') WHERE id = ?",
        )
        .bind(row.id)
        .execute(&db.pool)
        .await
        .unwrap();
        let transport_state = Arc::new(StdMutex::new(TransportState::default()));
        let transport = Arc::new(RecordingTransport {
            db: db.clone(),
            session_id: session.id,
            state: transport_state.clone(),
            paste_succeeds: true,
        });
        let (service, _) = service_with_components(
            db.clone(),
            report(
                true,
                Some(true),
                SidEvidence::ConfirmedResume(sid.to_string()),
            ),
            transport,
            Arc::new(NeverDispatcher),
        );

        service.reconcile_delivery_state_from_db().await;

        let row = SessionQueuedMessage::find_by_id(&db.pool, row.id)
            .await
            .unwrap()
            .unwrap();
        assert!(row.was_requeued_from_pasted());
        assert_eq!(
            row.failure_reason.as_deref(),
            Some(db::models::session_queued_message::PASTED_REQUEUE_FAILURE_REASON)
        );
        assert!(!service.drain_session(session.id).await.unwrap());
        assert!(transport_state.lock().unwrap().pasted_prompts.is_empty());
    }

    #[tokio::test]
    async fn requeued_paste_waits_for_original_binding_then_drains_after_release() {
        let (db, workspace, session) = fixture().await;
        let sid = "34343434-3434-4434-8434-343434343434";
        let binding = bind_confirmed_cli(&db, &workspace, &session, sid).await;
        let row = store_message(
            &db,
            session.id,
            "dispatch only after pane release",
            QueuedMessageSource::Ui,
        )
        .await;
        SessionQueuedMessage::claim_for_paste(&db.pool, row.id, Some(sid), "test-paste-owner")
            .await
            .unwrap()
            .unwrap();
        SessionQueuedMessage::mark_pasted(&db.pool, row.id, "test-paste-owner")
            .await
            .unwrap();
        SessionQueuedMessage::requeue_pasted(&db.pool, row.id)
            .await
            .unwrap();
        let transport_state = Arc::new(StdMutex::new(TransportState::default()));
        let transport = Arc::new(RecordingTransport {
            db: db.clone(),
            session_id: session.id,
            state: transport_state.clone(),
            paste_succeeds: true,
        });
        let dispatcher_state = Arc::new(StdMutex::new(DispatcherState::default()));
        let dispatcher = Arc::new(RecordingDispatcher {
            db: db.clone(),
            state: dispatcher_state.clone(),
        });
        let (service, probe) = service_with_components(
            db.clone(),
            report(
                true,
                Some(true),
                SidEvidence::ConfirmedResume(sid.to_string()),
            ),
            transport,
            dispatcher,
        );

        assert!(!service.drain_session(session.id).await.unwrap());
        assert!(transport_state.lock().unwrap().pasted_prompts.is_empty());
        assert!(dispatcher_state.lock().unwrap().prompts.is_empty());

        CliPaneBinding::release(&db.pool, binding.id).await.unwrap();
        *probe.0.lock().unwrap() = report(false, Some(false), SidEvidence::Unknown);
        assert!(service.drain_session(session.id).await.unwrap());

        assert!(transport_state.lock().unwrap().pasted_prompts.is_empty());
        assert_eq!(
            dispatcher_state.lock().unwrap().prompts,
            ["dispatch only after pane release"]
        );
        assert_eq!(
            SessionQueuedMessage::find_by_id(&db.pool, row.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            QueuedMessageState::Consumed
        );
    }

    #[tokio::test]
    async fn startup_reconciliation_recovers_pasting_and_honors_ack_without_repaste() {
        let (db, workspace, interrupted_session) = fixture().await;
        let acknowledged_session = Session::create(
            &db.pool,
            &CreateSession {
                executor: Some("CLAUDE_CODE".to_string()),
                name: None,
            },
            Uuid::new_v4(),
            workspace.id,
        )
        .await
        .unwrap();
        let interrupted = store_message(
            &db,
            interrupted_session.id,
            "recover interrupted paste",
            QueuedMessageSource::Recovery,
        )
        .await;
        SessionQueuedMessage::claim_for_paste(
            &db.pool,
            interrupted.id,
            Some("interrupted-sid"),
            "crashed-paste-owner",
        )
        .await
        .unwrap()
        .unwrap();
        sqlx::query(
            "UPDATE session_queued_messages \
             SET updated_at = datetime('now', '-6 seconds') WHERE id = ?",
        )
        .bind(interrupted.id)
        .execute(&db.pool)
        .await
        .unwrap();

        let acknowledged = store_message(
            &db,
            acknowledged_session.id,
            "already imported",
            QueuedMessageSource::Ui,
        )
        .await;
        SessionQueuedMessage::claim_for_paste(
            &db.pool,
            acknowledged.id,
            Some("acknowledged-sid"),
            "test-paste-owner",
        )
        .await
        .unwrap()
        .unwrap();
        SessionQueuedMessage::mark_pasted(&db.pool, acknowledged.id, "test-paste-owner")
            .await
            .unwrap();
        let native_file = CliNativeFile::register(
            &db.pool,
            &RegisterCliNativeFile {
                claude_session_id: "acknowledged-sid",
                dir_path: "/tmp/collab-native",
                file_name: "acknowledged-sid.jsonl",
                discovered_workspace_id: Some(workspace.id),
                dev: 1,
                inode: 1,
                observed_size: 1,
                observed_mtime_ms: None,
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO cli_native_records \
                 (file_id, line_seq, claude_session_id, uuid, kind, raw, \
                  disposition, bound_queued_message_id) \
             VALUES (?, 0, ?, ?, 'user', '{}', 'renderable', ?)",
        )
        .bind(native_file.id)
        .bind("acknowledged-sid")
        .bind("acknowledged-user")
        .bind(acknowledged.id)
        .execute(&db.pool)
        .await
        .unwrap();

        let transport_state = Arc::new(StdMutex::new(TransportState::default()));
        let transport = Arc::new(RecordingTransport {
            db: db.clone(),
            session_id: acknowledged_session.id,
            state: transport_state.clone(),
            paste_succeeds: true,
        });
        let (service, _) = service_with_components(
            db.clone(),
            report(false, Some(false), SidEvidence::Unknown),
            transport,
            Arc::new(NeverDispatcher),
        );
        service.reconcile_delivery_state_from_db().await;

        let interrupted = SessionQueuedMessage::find_by_id(&db.pool, interrupted.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(interrupted.state, QueuedMessageState::Queued);
        assert_eq!(interrupted.prompt, "recover interrupted paste");
        let acknowledged = SessionQueuedMessage::find_by_id(&db.pool, acknowledged.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(acknowledged.state, QueuedMessageState::Imported);
        assert!(acknowledged.acked_at.is_some());
        assert!(
            !service
                .drain_session(acknowledged_session.id)
                .await
                .unwrap()
        );
        assert!(transport_state.lock().unwrap().pasted_prompts.is_empty());
    }
}
