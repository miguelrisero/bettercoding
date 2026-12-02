use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use ts_rs::TS;
use uuid::Uuid;

/// Live state of a workspace's CLI-mode tmux claude session.
///
/// Agent hooks and the tmux poller record four states:
/// - `idle`: the pane has no current work or unread activity.
/// - `running`: the agent is working.
/// - `attention`: the agent is waiting or finished while unattended.
/// - `seen`: the workspace acknowledged the current CLI attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliActivityState {
    Idle,
    Running,
    Attention,
    /// The workspace was marked seen while it was waiting for attention.
    Seen,
}

impl CliActivityState {
    pub fn as_str(&self) -> &'static str {
        match self {
            CliActivityState::Idle => "idle",
            CliActivityState::Running => "running",
            CliActivityState::Attention => "attention",
            CliActivityState::Seen => "seen",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "running" => CliActivityState::Running,
            "attention" => CliActivityState::Attention,
            "seen" => CliActivityState::Seen,
            _ => CliActivityState::Idle,
        }
    }
}

/// What a CLI-mode Claude Code session reports it is doing, reduced from its
/// own hook events (see [`reduce_hook`]).
///
/// Distinct from [`CliActivityState`], which stays the coarse sidebar bucket
/// the tmux poller can also produce for agents that report nothing. A phase is
/// the agent's own account of itself; a bucket is what the sidebar does with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum CliPhase {
    /// Session started, nothing asked of it yet.
    Ready,
    /// A turn is in flight.
    Working,
    /// Blocked on an answer from the user (AskUserQuestion / elicitation).
    Question,
    /// Blocked on a tool-permission decision.
    Approval,
    /// Claude's own idle notification: it has been waiting a while.
    Attention,
    /// The turn ended. `tasks`/`crons` say whether anything is still armed.
    Stopped,
    /// Compacting the context window.
    Compacting,
    /// The last tool call failed.
    ToolFailed,
    /// The turn could not end because the account is rate limited.
    RateLimit,
    /// The turn could not end because of an API error.
    Error,
    /// The session exited.
    Ended,
}

impl CliPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            CliPhase::Ready => "ready",
            CliPhase::Working => "working",
            CliPhase::Question => "question",
            CliPhase::Approval => "approval",
            CliPhase::Attention => "attention",
            CliPhase::Stopped => "stopped",
            CliPhase::Compacting => "compacting",
            CliPhase::ToolFailed => "tool_failed",
            CliPhase::RateLimit => "rate_limit",
            CliPhase::Error => "error",
            CliPhase::Ended => "ended",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "ready" => CliPhase::Ready,
            "working" => CliPhase::Working,
            "question" => CliPhase::Question,
            "approval" => CliPhase::Approval,
            "attention" => CliPhase::Attention,
            "stopped" => CliPhase::Stopped,
            "compacting" => CliPhase::Compacting,
            "tool_failed" => CliPhase::ToolFailed,
            "rate_limit" => CliPhase::RateLimit,
            "error" => CliPhase::Error,
            "ended" => CliPhase::Ended,
            _ => return None,
        })
    }

    /// The sidebar bucket this phase implies.
    ///
    /// `Stopped` maps to `Attention` rather than `Idle`: a finished turn is the
    /// thing the user has to come back to. The poller clears it as before, the
    /// moment a terminal attaches.
    pub fn bucket(&self) -> CliActivityState {
        match self {
            CliPhase::Working | CliPhase::Compacting => CliActivityState::Running,
            CliPhase::Question
            | CliPhase::Approval
            | CliPhase::Attention
            | CliPhase::Stopped
            | CliPhase::ToolFailed
            | CliPhase::RateLimit
            | CliPhase::Error => CliActivityState::Attention,
            CliPhase::Ready | CliPhase::Ended => CliActivityState::Idle,
        }
    }
}

/// The sidebar bucket for a reported phase, given the background tasks the
/// turn left armed. A turn that ended with background tasks still running is
/// working, not waiting for the user. Scheduled wake-ups alone are not work in
/// progress, so they keep the stopped phase's bucket.
pub fn hook_bucket(phase: CliPhase, tasks: Option<i64>) -> CliActivityState {
    if phase == CliPhase::Stopped && tasks.unwrap_or(0) > 0 {
        CliActivityState::Running
    } else {
        phase.bucket()
    }
}

/// One workspace's hook-reported CLI session state — the reduced form of every
/// hook event the session has sent so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliHookState {
    /// The agent's own session id, which `--resume` and the rename integration
    /// both key on.
    pub agent_session_id: String,
    /// Absolute path of the session transcript, straight from the payload. The
    /// rename integration derives claude's title sidecar from it.
    pub transcript_path: Option<String>,
    pub phase: CliPhase,
    /// Background tasks still armed at the last turn end. `None` means unknown
    /// (the payload carried no list) — never an authoritative zero, and never a
    /// stale count from an earlier turn.
    pub tasks: Option<i64>,
    pub crons: Option<i64>,
    /// Monotonic nanosecond stamp minted by the reporting hook. Reports that do
    /// not advance it are dropped, so events that overtake each other in flight
    /// cannot rewind the phase.
    pub seq: i64,
    /// The provider stop the agent waits at, while it waits there.
    pub stop: Option<CliStop>,
}

/// A `StopFailure` report: the stop an agent waits at after a provider error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliStop {
    /// The report's `seq` stamp.
    pub seq: i64,
    /// The raw `error` reason, such as `rate_limit` or `server_error`.
    pub reason: String,
}

impl CliStop {
    fn from_row(seq: Option<i64>, reason: Option<String>) -> Option<Self> {
        Some(Self {
            seq: seq?,
            reason: reason?,
        })
    }
}

/// Hook events a CLI-mode session reports. Anything else is ignored outright,
/// so a future event cannot be mistaken for one of these.
pub const HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionRequest",
    "Notification",
    "Stop",
    "SubagentStop",
    "PreCompact",
    "PostCompact",
    "StopFailure",
    "SessionEnd",
    "Elicitation",
    "ElicitationResult",
];

/// The subset of [`HOOK_EVENTS`] Codex fires. Codex rejects a hook config that
/// names an event it does not know, so it is only ever registered for these.
pub const CODEX_HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Stop",
    "SubagentStop",
    "PreCompact",
    "PostCompact",
    "SessionEnd",
];

/// Events only Codex fires (codex-cli 0.158: `Interrupt`, when the user
/// interrupts a turn). They are registered for Codex alongside
/// [`CODEX_HOOK_EVENTS`] and never for Claude Code, whose `--settings` list
/// is [`HOOK_EVENTS`].
pub const CODEX_ONLY_HOOK_EVENTS: &[&str] = &["Interrupt"];

fn payload_str<'a>(payload: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(|v| v.as_str())
}

/// Is a payload field set, in the sense the reference implementation means it?
///
/// It tests `agent_id` for plain truthiness, so an empty or zero value counts
/// as absent. Spelled out here rather than narrowed to "a non-empty string",
/// because this guard's job is to behave identically to the reducer it was
/// ported from for every payload shape, not just the shapes seen so far.
fn payload_truthy(payload: &serde_json::Value, key: &str) -> bool {
    match payload.get(key) {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(set)) => *set,
        Some(serde_json::Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(serde_json::Value::Array(items)) => !items.is_empty(),
        Some(serde_json::Value::Object(fields)) => !fields.is_empty(),
    }
}

/// Reduce one Claude Code hook payload into the workspace's new session state,
/// or `None` when the event must not change anything.
///
/// Pure: every decision is a function of the previous state, the payload and
/// the caller's sequence number, so the whole table is unit-testable without a
/// tmux pane, a socket or a database.
pub fn reduce_hook(
    previous: Option<&CliHookState>,
    payload: &serde_json::Value,
    seq: i64,
) -> Option<CliHookState> {
    let event = payload_str(payload, "hook_event_name")?;
    if !HOOK_EVENTS.contains(&event) && !CODEX_ONLY_HOOK_EVENTS.contains(&event) {
        return None;
    }
    let session_id = payload_str(payload, "session_id").filter(|s| !s.is_empty())?;

    // A subagent's events describe the subagent, not the pane. Only its
    // terminal event is useful, and only for refreshing background counts.
    if payload_truthy(payload, "agent_id") && event != "SubagentStop" {
        return None;
    }
    // Cursor ships a fork of the hook protocol whose payloads mean other things.
    if payload.get("cursor_version").is_some() {
        return None;
    }
    if previous.is_some_and(|p| seq <= p.seq) {
        return None;
    }
    // A different session in the same pane only takes over by starting.
    if previous.is_some_and(|p| p.agent_session_id != session_id) && event != "SessionStart" {
        return None;
    }
    if previous.is_some_and(|p| p.phase == CliPhase::Ended) && event != "SessionStart" {
        return None;
    }

    let fresh = CliHookState {
        agent_session_id: session_id.to_string(),
        transcript_path: None,
        phase: CliPhase::Ready,
        tasks: None,
        crons: None,
        seq,
        stop: None,
    };
    let mut state = match previous {
        Some(previous) if event != "SessionStart" => previous.clone(),
        _ => fresh,
    };
    state.seq = seq;
    // Every payload carries it; keep the last known one if one ever omits it.
    if let Some(path) = payload_str(payload, "transcript_path").filter(|s| !s.is_empty()) {
        state.transcript_path = Some(path.to_string());
    }

    // Only the parent's own turn-end events carry authoritative registries.
    // An interrupt ends the turn too, so earlier counts must not survive it.
    if event == "Stop" || event == "SubagentStop" || event == "Interrupt" {
        let len = |key: &str| {
            payload
                .get(key)
                .and_then(|v| v.as_array())
                .map(|items| items.len() as i64)
        };
        state.tasks = len("background_tasks");
        state.crons = len("session_crons");
    }

    state.phase = match event {
        "SessionStart" => CliPhase::Ready,
        "UserPromptSubmit" | "PostToolUse" | "ElicitationResult" | "PostCompact" => {
            CliPhase::Working
        }
        "PreToolUse" => match payload_str(payload, "tool_name") {
            // Claude's and Codex's ask-the-user tools.
            Some("AskUserQuestion" | "request_user_input") => CliPhase::Question,
            _ => CliPhase::Working,
        },
        "PostToolUseFailure" => CliPhase::ToolFailed,
        "PermissionRequest" => CliPhase::Approval,
        "Elicitation" => CliPhase::Question,
        "Notification" => match payload_str(payload, "notification_type") {
            Some("permission_prompt") => CliPhase::Approval,
            // Claude sends an idle notification AFTER Stop. Letting it through
            // would overwrite a turn-ended-with-background-work observation
            // with a generic "waiting", so the known phase wins.
            Some("idle_prompt") => match state.phase {
                CliPhase::Stopped | CliPhase::Error | CliPhase::RateLimit => state.phase,
                _ => CliPhase::Attention,
            },
            _ => return None,
        },
        "Stop" | "Interrupt" => CliPhase::Stopped,
        "PreCompact" => CliPhase::Compacting,
        "StopFailure" => match payload_str(payload, "error") {
            Some("rate_limit") => CliPhase::RateLimit,
            _ => CliPhase::Error,
        },
        "SessionEnd" => CliPhase::Ended,
        // SubagentStop refreshed the counts above without taking the pane's
        // foreground phase: a subagent finishing mid-turn is not a turn end.
        _ => state.phase,
    };
    // A report that keeps the stop phase (Claude's idle notification) keeps
    // the stop; any other phase ends it.
    if event == "StopFailure" {
        state.stop = Some(CliStop {
            seq,
            reason: payload_str(payload, "error")
                .unwrap_or_default()
                .to_string(),
        });
    } else if !matches!(state.phase, CliPhase::RateLimit | CliPhase::Error) {
        state.stop = None;
    }
    Some(state)
}

/// A state the user sets on a workspace by hand (ported from Herdr's manual
/// pane states). It replaces what the phase would show until the session is
/// engaged again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum CliManualKind {
    /// Parked, usually waiting on something outside this workspace.
    Locked,
    /// A manual display override, separate from the automatic `CliActivityState::Seen`.
    Seen,
}

impl CliManualKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            CliManualKind::Locked => "locked",
            CliManualKind::Seen => "seen",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "locked" => Some(CliManualKind::Locked),
            "seen" => Some(CliManualKind::Seen),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct CliManual {
    pub kind: CliManualKind,
    pub note: Option<String>,
}

/// Hook events that mean someone is working in the session, and so clear a
/// manual state. A background reply that makes no tool call fires none of
/// these and leaves the state alone. `SessionStart` is deliberately absent:
/// restarting the agent inside a parked workspace keeps it parked.
pub const CLEARING_EVENTS: &[&str] = &[
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "ElicitationResult",
    "PostCompact",
];

/// Does this (accepted) hook payload clear the workspace's manual state?
pub fn clears_manual(payload: &serde_json::Value) -> bool {
    payload_str(payload, "hook_event_name").is_some_and(|event| CLEARING_EVENTS.contains(&event))
}

/// These reports can describe the same wait after the user acknowledges it.
fn preserves_seen(payload: &serde_json::Value) -> bool {
    match payload_str(payload, "hook_event_name") {
        Some("SubagentStop") => true,
        Some("Notification") => payload_str(payload, "notification_type") == Some("idle_prompt"),
        _ => false,
    }
}

/// Longest manual note kept, in characters.
pub const MANUAL_NOTE_MAX_CHARS: usize = 48;

/// Collapse a note to one line of at most [`MANUAL_NOTE_MAX_CHARS`]
/// characters. An empty result is no note.
pub fn normalize_manual_note(note: &str) -> Option<String> {
    let line = note.split_whitespace().collect::<Vec<_>>().join(" ");
    let note: String = line.chars().take(MANUAL_NOTE_MAX_CHARS).collect();
    let note = note.trim_end().to_string();
    (!note.is_empty()).then_some(note)
}

#[derive(Debug, Clone)]
pub struct WorkspaceCliActivity {
    pub workspace_id: Uuid,
    pub state: CliActivityState,
    pub updated_at: DateTime<Utc>,
    /// The agent's own account of what it is doing. `None` for agents that
    /// report nothing (codex, gemini, a claude too old for the hook).
    pub phase: Option<CliPhase>,
    pub hook: Option<CliHookState>,
    /// When the phase was last reported. `None` for a row the poller alone
    /// has ever written.
    pub hook_at: Option<DateTime<Utc>>,
}

/// How long a reported phase keeps describing the pane. Ported from the
/// reference implementation's one-hour metadata TTL: a session that has not
/// reported for an hour is no longer making a claim about itself, so the tmux
/// poller's guess takes over again.
pub const HOOK_PHASE_TTL_SECS: i64 = 3600;

impl WorkspaceCliActivity {
    /// The agent's own phase, but only while its last report is recent enough
    /// to still be about the current pane. Every consumer of `phase` goes
    /// through this, so "how stale is too stale" is decided in one place.
    pub fn fresh_phase(&self, now: DateTime<Utc>) -> Option<CliPhase> {
        let at = self.hook_at?;
        (now.signed_duration_since(at).num_seconds() < HOOK_PHASE_TTL_SECS)
            .then_some(self.phase)
            .flatten()
    }

    /// The phase to show for this workspace. An `ended` report stops counting
    /// once the pane changes after it: the poller only writes on a change, so
    /// a later write means a newer agent that has not reported (or cannot).
    pub fn shown_phase(&self) -> Option<CliPhase> {
        match (self.phase, self.hook_at) {
            (Some(CliPhase::Ended), Some(at)) if self.updated_at > at => None,
            (phase, _) => phase,
        }
    }

    /// Set a workspace's CLI activity state. The poller only writes transitions.
    pub async fn upsert(
        pool: &SqlitePool,
        workspace_id: Uuid,
        state: CliActivityState,
    ) -> Result<(), sqlx::Error> {
        let state = state.as_str();
        sqlx::query!(
            r#"INSERT INTO workspace_cli_activity (workspace_id, state, updated_at)
               VALUES ($1, $2, datetime('now', 'subsec'))
               ON CONFLICT(workspace_id) DO UPDATE SET
                 state = excluded.state,
                 updated_at = excluded.updated_at"#,
            workspace_id,
            state
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn mark_seen(pool: &SqlitePool, workspace_id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE workspace_cli_activity SET state = 'seen'
             WHERE workspace_id = $1 AND state = 'attention'",
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Reduce a raw report and return its state and whether the agent session switched.
    pub async fn record_hook(
        pool: &SqlitePool,
        workspace_id: Uuid,
        payload: &serde_json::Value,
        seq: i64,
        at: DateTime<Utc>,
    ) -> Result<Option<(CliHookState, bool)>, sqlx::Error> {
        let previous = Self::find_by_workspace_id(pool, workspace_id).await?;
        let previous_hook = previous.as_ref().and_then(|row| row.hook.as_ref());
        let Some(hook) = reduce_hook(previous_hook, payload, seq) else {
            return Ok(None);
        };
        let switched =
            previous_hook.is_some_and(|old| old.agent_session_id != hook.agent_session_id);
        // A failed activity write must not block the hook's other consumers.
        if let Err(error) = Self::upsert_hook(
            pool,
            workspace_id,
            &hook,
            clears_manual(payload),
            preserves_seen(payload),
            at,
        )
        .await
        {
            tracing::debug!(?error, %workspace_id, "failed to record a CLI hook report");
        }
        Ok(Some((hook, switched)))
    }

    /// Record a hook-reduced state. Stale `seq` is dropped silently.
    /// Metadata reports preserve acknowledgment of the current wait.
    pub async fn upsert_hook(
        pool: &SqlitePool,
        workspace_id: Uuid,
        hook: &CliHookState,
        clear_manual: bool,
        preserve_seen: bool,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        let state = hook_bucket(hook.phase, hook.tasks).as_str();
        let phase = hook.phase.as_str();
        let transcript_path = hook.transcript_path.as_deref();
        let stop_seq = hook.stop.as_ref().map(|stop| stop.seq);
        let stop_reason = hook.stop.as_ref().map(|stop| stop.reason.as_str());
        sqlx::query!(
            r#"INSERT INTO workspace_cli_activity
                 (workspace_id, state, updated_at, phase, tasks, crons,
                  agent_session_id, transcript_path, seq, hook_at, stop_seq, stop_reason)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $13, $14)
               ON CONFLICT(workspace_id) DO UPDATE SET
                 state = CASE
                   WHEN workspace_cli_activity.state = 'seen' AND excluded.state = 'attention'
                     AND ($11 OR excluded.seq = workspace_cli_activity.seq)
                   THEN 'seen' ELSE excluded.state END,
                 updated_at = excluded.updated_at,
                 phase = excluded.phase,
                 tasks = excluded.tasks,
                 crons = excluded.crons,
                 agent_session_id = excluded.agent_session_id,
                 transcript_path = excluded.transcript_path,
                 seq = excluded.seq,
                 hook_at = excluded.hook_at,
                 stop_seq = excluded.stop_seq,
                 stop_reason = excluded.stop_reason,
                 manual_kind = CASE WHEN $12 THEN NULL ELSE workspace_cli_activity.manual_kind END,
                 manual_note = CASE WHEN $12 THEN NULL ELSE workspace_cli_activity.manual_note END
               WHERE excluded.seq >= workspace_cli_activity.seq"#,
            workspace_id,
            state,
            at,
            phase,
            hook.tasks,
            hook.crons,
            hook.agent_session_id,
            transcript_path,
            hook.seq,
            at,
            preserve_seen,
            clear_manual,
            stop_seq,
            stop_reason,
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Set (`Some`) or clear (`None`) a workspace's manual state. `seen` does
    /// not replace a lock: dismissing a parked workspace leaves it parked.
    pub async fn set_manual(
        pool: &SqlitePool,
        workspace_id: Uuid,
        manual: Option<&CliManual>,
    ) -> Result<(), sqlx::Error> {
        let kind = manual.map(|m| m.kind.as_str());
        let note = manual.and_then(|m| m.note.as_deref());
        sqlx::query!(
            r#"INSERT INTO workspace_cli_activity (workspace_id, manual_kind, manual_note)
               VALUES ($1, $2, $3)
               ON CONFLICT(workspace_id) DO UPDATE SET
                 manual_kind = excluded.manual_kind,
                 manual_note = excluded.manual_note
               WHERE NOT (excluded.manual_kind IS 'seen'
                          AND workspace_cli_activity.manual_kind IS 'locked')"#,
            workspace_id,
            kind,
            note
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Forget a finished session's `ended` phase when a new agent is launched
    /// in the workspace. Without this a pane relaunched after an archive and
    /// restore reads "Closed" until its agent reports, and an agent that
    /// reports nothing never does.
    pub async fn clear_ended_phase(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"UPDATE workspace_cli_activity
               SET phase = NULL, tasks = NULL, crons = NULL
               WHERE workspace_id = $1 AND phase = 'ended'"#,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Every workspace's manual state, for the summary endpoint.
    pub async fn find_all_manual(
        pool: &SqlitePool,
    ) -> Result<std::collections::HashMap<Uuid, CliManual>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT workspace_id as "workspace_id!: Uuid", manual_kind as "manual_kind!", manual_note
               FROM workspace_cli_activity
               WHERE manual_kind IS NOT NULL"#
        )
        .fetch_all(pool)
        .await?;

        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let kind = CliManualKind::parse(&r.manual_kind)?;
                Some((
                    r.workspace_id,
                    CliManual {
                        kind,
                        note: r.manual_note,
                    },
                ))
            })
            .collect())
    }

    /// Current states for all workspaces that have a row.
    pub async fn find_all(pool: &SqlitePool) -> Result<Vec<Self>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT
                 workspace_id as "workspace_id!: Uuid",
                 state,
                 updated_at as "updated_at!: DateTime<Utc>",
                 phase,
                 tasks,
                 crons,
                 agent_session_id,
                 transcript_path,
                 seq,
                 hook_at as "hook_at?: DateTime<Utc>",
                 stop_seq,
                 stop_reason
               FROM workspace_cli_activity"#
        )
        .fetch_all(pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| Self {
                workspace_id: r.workspace_id,
                state: CliActivityState::parse(&r.state),
                updated_at: r.updated_at,
                phase: r.phase.as_deref().and_then(CliPhase::parse),
                hook: r.agent_session_id.map(|agent_session_id| CliHookState {
                    agent_session_id,
                    transcript_path: r.transcript_path,
                    phase: r
                        .phase
                        .as_deref()
                        .and_then(CliPhase::parse)
                        .unwrap_or(CliPhase::Ready),
                    tasks: r.tasks,
                    crons: r.crons,
                    seq: r.seq,
                    stop: CliStop::from_row(r.stop_seq, r.stop_reason),
                }),
                hook_at: r.hook_at,
            })
            .collect())
    }

    /// Workspaces whose CLI session finished while unattended (for the
    /// "Needs Attention" sidebar bucket), filtered by archived status.
    pub async fn find_workspaces_needing_attention(
        pool: &SqlitePool,
        archived: bool,
    ) -> Result<std::collections::HashSet<Uuid>, sqlx::Error> {
        let result: Vec<Uuid> = sqlx::query_scalar!(
            r#"SELECT ca.workspace_id as "workspace_id!: Uuid"
               FROM workspace_cli_activity ca
               JOIN workspaces w ON ca.workspace_id = w.id
               WHERE ca.state = 'attention' AND w.archived = $1"#,
            archived
        )
        .fetch_all(pool)
        .await?;

        Ok(result.into_iter().collect())
    }

    /// One workspace's row, for reducing the next hook report against the
    /// state the previous one left.
    pub async fn find_by_workspace_id(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Option<Self>, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT
                 workspace_id as "workspace_id!: Uuid",
                 state,
                 updated_at as "updated_at!: DateTime<Utc>",
                 phase,
                 tasks,
                 crons,
                 agent_session_id,
                 transcript_path,
                 seq,
                 hook_at as "hook_at?: DateTime<Utc>",
                 stop_seq,
                 stop_reason
               FROM workspace_cli_activity
               WHERE workspace_id = $1"#,
            workspace_id
        )
        .fetch_optional(pool)
        .await?;

        Ok(row.map(|r| Self {
            workspace_id: r.workspace_id,
            state: CliActivityState::parse(&r.state),
            updated_at: r.updated_at,
            phase: r.phase.as_deref().and_then(CliPhase::parse),
            hook: r.agent_session_id.map(|agent_session_id| CliHookState {
                agent_session_id,
                transcript_path: r.transcript_path,
                phase: r
                    .phase
                    .as_deref()
                    .and_then(CliPhase::parse)
                    .unwrap_or(CliPhase::Ready),
                tasks: r.tasks,
                crons: r.crons,
                seq: r.seq,
                stop: CliStop::from_row(r.stop_seq, r.stop_reason),
            }),
            hook_at: r.hook_at,
        }))
    }

    /// Row lookup for the SQLite update hook (hooks only get a rowid).
    pub async fn find_by_rowid(pool: &SqlitePool, rowid: i64) -> Result<Option<Self>, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT
                 workspace_id as "workspace_id!: Uuid",
                 state,
                 updated_at as "updated_at!: DateTime<Utc>",
                 phase,
                 tasks,
                 crons,
                 agent_session_id,
                 transcript_path,
                 seq,
                 hook_at as "hook_at?: DateTime<Utc>",
                 stop_seq,
                 stop_reason
               FROM workspace_cli_activity
               WHERE rowid = $1"#,
            rowid
        )
        .fetch_optional(pool)
        .await?;

        Ok(row.map(|r| Self {
            workspace_id: r.workspace_id,
            state: CliActivityState::parse(&r.state),
            updated_at: r.updated_at,
            phase: r.phase.as_deref().and_then(CliPhase::parse),
            hook: r.agent_session_id.map(|agent_session_id| CliHookState {
                agent_session_id,
                transcript_path: r.transcript_path,
                phase: r
                    .phase
                    .as_deref()
                    .and_then(CliPhase::parse)
                    .unwrap_or(CliPhase::Ready),
                tasks: r.tasks,
                crons: r.crons,
                seq: r.seq,
                stop: CliStop::from_row(r.stop_seq, r.stop_reason),
            }),
            hook_at: r.hook_at,
        }))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::sqlite::SqlitePoolOptions;

    use super::*;
    use crate::models::workspace::{CreateWorkspace, Workspace};

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::run_migrations_for_tests(&pool).await.unwrap();
        pool
    }

    /// The coarse `state` column has two writers: this hook path, which knows
    /// the phase, and the tmux poller, which knows whether anyone is looking at
    /// the pane. A reported `stopped` buckets to attention, which is right
    /// until the user opens the pane — at which point the poller's correction
    /// has to stick, or the sidebar bell stays lit for work already seen.
    #[tokio::test]
    async fn the_poller_can_clear_a_bucket_the_hook_path_raised() {
        let pool = test_pool().await;
        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "cli-activity-two-writers".to_string(),
                name: Some("Two writers".to_string()),
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();

        let hook = CliHookState {
            agent_session_id: "s1".to_string(),
            transcript_path: Some("/tmp/s1.jsonl".to_string()),
            phase: CliPhase::Stopped,
            tasks: Some(0),
            crons: None,
            seq: 7,
            stop: None,
        };
        WorkspaceCliActivity::upsert_hook(&pool, workspace.id, &hook, false, false, Utc::now())
            .await
            .unwrap();

        let row = WorkspaceCliActivity::find_by_workspace_id(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, CliActivityState::Attention);
        assert_eq!(row.phase, Some(CliPhase::Stopped));

        WorkspaceCliActivity::upsert(&pool, workspace.id, CliActivityState::Idle)
            .await
            .unwrap();

        let row = WorkspaceCliActivity::find_by_workspace_id(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, CliActivityState::Idle);
        // The correction clears the bell without erasing what the agent said.
        assert_eq!(row.phase, Some(CliPhase::Stopped));
        assert_eq!(row.hook.as_ref().unwrap().seq, 7);
        assert_eq!(row.hook.as_ref().unwrap().tasks, Some(0));

        let needing = WorkspaceCliActivity::find_workspaces_needing_attention(&pool, false)
            .await
            .unwrap();
        assert!(!needing.contains(&workspace.id));
    }

    #[tokio::test]
    async fn manual_state_follows_the_lock_seen_rules() {
        let pool = test_pool().await;
        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "cli-activity-manual".to_string(),
                name: Some("Manual".to_string()),
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        let manual = |pool: SqlitePool| async move {
            WorkspaceCliActivity::find_all_manual(&pool)
                .await
                .unwrap()
                .remove(&workspace.id)
        };
        let locked = CliManual {
            kind: CliManualKind::Locked,
            note: Some("waiting on c2".to_string()),
        };
        let seen = CliManual {
            kind: CliManualKind::Seen,
            note: None,
        };

        // A lock works before the agent ever reported (no row yet).
        WorkspaceCliActivity::set_manual(&pool, workspace.id, Some(&locked))
            .await
            .unwrap();
        assert_eq!(manual(pool.clone()).await, Some(locked.clone()));

        // `seen` leaves a lock alone.
        WorkspaceCliActivity::set_manual(&pool, workspace.id, Some(&seen))
            .await
            .unwrap();
        assert_eq!(manual(pool.clone()).await, Some(locked.clone()));

        // A non-engaging hook report (e.g. SessionStart, Stop) keeps it.
        let mut hook = CliHookState {
            agent_session_id: "s1".to_string(),
            transcript_path: None,
            phase: CliPhase::Stopped,
            tasks: Some(0),
            crons: Some(0),
            seq: 1,
            stop: None,
        };
        WorkspaceCliActivity::upsert_hook(&pool, workspace.id, &hook, false, false, Utc::now())
            .await
            .unwrap();
        assert_eq!(manual(pool.clone()).await, Some(locked.clone()));

        // An engaging report clears it.
        hook.seq = 2;
        hook.phase = CliPhase::Working;
        WorkspaceCliActivity::upsert_hook(&pool, workspace.id, &hook, true, false, Utc::now())
            .await
            .unwrap();
        assert_eq!(manual(pool.clone()).await, None);

        // `seen` on an unlocked row sets it; clearing removes it.
        WorkspaceCliActivity::set_manual(&pool, workspace.id, Some(&seen))
            .await
            .unwrap();
        assert_eq!(manual(pool.clone()).await, Some(seen));
        WorkspaceCliActivity::set_manual(&pool, workspace.id, None)
            .await
            .unwrap();
        assert_eq!(manual(pool.clone()).await, None);
    }

    #[test]
    fn an_ended_report_stops_counting_once_the_pane_changes() {
        let at = Utc::now();
        let row = |updated_at| WorkspaceCliActivity {
            workspace_id: Uuid::new_v4(),
            state: CliActivityState::Idle,
            updated_at,
            phase: Some(CliPhase::Ended),
            hook: None,
            hook_at: Some(at),
        };
        assert_eq!(row(at).shown_phase(), Some(CliPhase::Ended));
        assert_eq!(row(at + chrono::Duration::seconds(5)).shown_phase(), None);
    }

    #[test]
    fn only_engaging_events_clear_a_manual_state() {
        for event in CLEARING_EVENTS {
            assert!(clears_manual(&event_json(event)), "{event}");
        }
        for event in [
            "SessionStart",
            "Stop",
            "SubagentStop",
            "Notification",
            "SessionEnd",
            "PreCompact",
        ] {
            assert!(!clears_manual(&event_json(event)), "{event}");
        }
    }

    fn event_json(event: &str) -> serde_json::Value {
        json!({ "hook_event_name": event, "session_id": "s1" })
    }

    #[test]
    fn manual_notes_collapse_to_one_short_line() {
        assert_eq!(
            normalize_manual_note("  waiting\n on   c2 \t"),
            Some("waiting on c2".to_string())
        );
        assert_eq!(normalize_manual_note(" \n "), None);
        let long = "é".repeat(60);
        assert_eq!(
            normalize_manual_note(&long).unwrap().chars().count(),
            MANUAL_NOTE_MAX_CHARS
        );
    }

    #[test]
    fn a_turn_with_background_tasks_is_running_not_waiting() {
        assert_eq!(
            hook_bucket(CliPhase::Stopped, Some(2)),
            CliActivityState::Running
        );
        assert_eq!(
            hook_bucket(CliPhase::Stopped, Some(0)),
            CliActivityState::Attention
        );
        assert_eq!(
            hook_bucket(CliPhase::Stopped, None),
            CliActivityState::Attention
        );
        assert_eq!(
            hook_bucket(CliPhase::Working, Some(0)),
            CliActivityState::Running
        );
    }

    #[test]
    fn codex_events_are_a_subset_and_its_question_tool_is_a_question() {
        for event in CODEX_HOOK_EVENTS {
            assert!(HOOK_EVENTS.contains(event), "{event}");
        }
        let state = run(&[
            with_session(event("SessionStart"), "s1"),
            with_session(
                json!({ "hook_event_name": "PreToolUse", "tool_name": "request_user_input" }),
                "s1",
            ),
        ])
        .unwrap();
        assert_eq!(state.phase, CliPhase::Question);
    }

    #[test]
    fn a_codex_interrupt_ends_the_turn_and_is_never_registered_for_claude() {
        for event in CODEX_ONLY_HOOK_EVENTS {
            assert!(!HOOK_EVENTS.contains(event), "{event}");
        }
        let mut stop = event("Stop");
        stop["background_tasks"] = json!([{"id": "t1"}]);
        let state = run(&[
            event("SessionStart"),
            stop,
            event("UserPromptSubmit"),
            event("Interrupt"),
        ])
        .unwrap();
        assert_eq!(state.phase, CliPhase::Stopped);
        assert_eq!(
            state.tasks, None,
            "an interrupt drops the last turn's counts"
        );
    }

    #[test]
    fn a_falsy_agent_id_is_not_a_subagent() {
        // The reference guard tests `agent_id` for truthiness, so every empty
        // or zero form is a parent event and must still be reduced.
        for empty in [
            json!(null),
            json!(""),
            json!(false),
            json!(0),
            json!([]),
            json!({}),
        ] {
            let mut payload = event("PostToolUse");
            payload["agent_id"] = empty.clone();
            let state = run(&[event("SessionStart"), payload]);
            assert_eq!(
                state.map(|s| s.phase),
                Some(CliPhase::Working),
                "agent_id {empty}"
            );
        }
        let mut payload = event("PostToolUse");
        payload["agent_id"] = json!("child");
        assert!(run(&[event("SessionStart"), payload]).is_none());
    }

    fn event(event: &str) -> serde_json::Value {
        json!({"session_id": "s1", "hook_event_name": event})
    }

    fn with_session(payload: serde_json::Value, session_id: &str) -> serde_json::Value {
        let mut payload = payload;
        payload["session_id"] = json!(session_id);
        payload
    }

    /// Reduce a sequence of payloads from a fresh state.
    fn run(events: &[serde_json::Value]) -> Option<CliHookState> {
        let mut state: Option<CliHookState> = None;
        for (i, payload) in events.iter().enumerate() {
            state = reduce_hook(state.as_ref(), payload, (i + 1) as i64);
        }
        state
    }

    #[test]
    fn session_start_is_ready_with_null_counts() {
        let state = run(&[event("SessionStart")]).unwrap();
        assert_eq!(state.phase, CliPhase::Ready);
        assert_eq!(state.agent_session_id, "s1");
        assert_eq!(state.tasks, None);
        assert_eq!(state.crons, None);
        assert_eq!(state.transcript_path, None);
    }

    #[test]
    fn unknown_event_is_dropped() {
        assert!(run(&[event("SomethingNew")]).is_none());
    }

    #[test]
    fn missing_or_empty_session_id_is_dropped() {
        assert!(run(&[json!({"hook_event_name": "SessionStart"})]).is_none());
        assert!(
            run(&[json!({
                "hook_event_name": "SessionStart",
                "session_id": ""
            })])
            .is_none()
        );
    }

    #[test]
    fn phase_table_covers_every_registered_event() {
        let cases: &[(&str, CliPhase)] = &[
            ("UserPromptSubmit", CliPhase::Working),
            ("PostToolUse", CliPhase::Working),
            ("ElicitationResult", CliPhase::Working),
            ("PostCompact", CliPhase::Working),
            ("PreToolUse", CliPhase::Working),
            ("PostToolUseFailure", CliPhase::ToolFailed),
            ("PermissionRequest", CliPhase::Approval),
            ("Elicitation", CliPhase::Question),
            ("Stop", CliPhase::Stopped),
            ("PreCompact", CliPhase::Compacting),
            ("SessionEnd", CliPhase::Ended),
        ];
        for (name, expected) in cases {
            let state = run(&[event("SessionStart"), event(name)]).unwrap();
            assert_eq!(state.phase, *expected, "event {name}");
        }
    }

    #[test]
    fn ask_user_question_tool_is_question_not_working() {
        let payload = json!({
            "session_id": "s1",
            "hook_event_name": "PreToolUse",
            "tool_name": "AskUserQuestion"
        });
        let state = run(&[event("SessionStart"), payload]).unwrap();
        assert_eq!(state.phase, CliPhase::Question);
    }

    #[test]
    fn stopfailure_splits_rate_limit_from_other_errors() {
        let rate = with_session(
            json!({
                "hook_event_name": "StopFailure",
                "error": "rate_limit"
            }),
            "s1",
        );
        let state = run(&[event("SessionStart"), rate]).unwrap();
        assert_eq!(state.phase, CliPhase::RateLimit);

        let other = with_session(
            json!({
                "hook_event_name": "StopFailure",
                "error": "overloaded"
            }),
            "s1",
        );
        let state = run(&[event("SessionStart"), other]).unwrap();
        assert_eq!(state.phase, CliPhase::Error);
    }

    #[test]
    fn notification_permission_prompt_is_approval_idle_is_attention() {
        let permission = with_session(
            json!({
                "hook_event_name": "Notification",
                "notification_type": "permission_prompt"
            }),
            "s1",
        );
        let state = run(&[event("SessionStart"), permission]).unwrap();
        assert_eq!(state.phase, CliPhase::Approval);

        let idle = with_session(
            json!({
                "hook_event_name": "Notification",
                "notification_type": "idle_prompt"
            }),
            "s1",
        );
        let state = run(&[event("SessionStart"), idle]).unwrap();
        assert_eq!(state.phase, CliPhase::Attention);
    }

    #[test]
    fn unknown_notification_type_is_dropped() {
        let payload = with_session(
            json!({
                "hook_event_name": "Notification",
                "notification_type": "something_else"
            }),
            "s1",
        );
        assert!(run(&[event("SessionStart"), payload]).is_none());
    }

    #[test]
    fn stale_seq_is_dropped() {
        let first = run(&[event("SessionStart")]).unwrap();
        // An equal seq cannot rewind; only a strictly newer one applies.
        assert!(reduce_hook(Some(&first), &event("UserPromptSubmit"), first.seq).is_none());
        assert!(reduce_hook(Some(&first), &event("UserPromptSubmit"), first.seq - 1).is_none());
        assert!(reduce_hook(Some(&first), &event("UserPromptSubmit"), first.seq + 1).is_some());
    }

    #[test]
    fn subagent_events_are_dropped_except_subagent_stop() {
        let payload = with_session(
            json!({"hook_event_name": "PostToolUse", "agent_id": "child"}),
            "s1",
        );
        assert!(run(&[event("SessionStart"), payload]).is_none());
    }

    #[test]
    fn cursor_payloads_are_dropped() {
        let payload = with_session(
            json!({"hook_event_name": "SessionStart", "cursor_version": "1.0"}),
            "s1",
        );
        assert!(run(&[payload]).is_none());
    }

    #[test]
    fn different_session_only_takes_over_by_starting() {
        let state = run(&[event("SessionStart"), event("UserPromptSubmit")]).unwrap();
        assert_eq!(state.phase, CliPhase::Working);
        // A foreign session's events must not touch the pane's state…
        let foreign = with_session(event("Stop"), "s2");
        assert!(reduce_hook(Some(&state), &foreign, state.seq + 1).is_none());
        // …but its SessionStart does take the pane over.
        let takeover = with_session(event("SessionStart"), "s2");
        let state = reduce_hook(Some(&state), &takeover, state.seq + 1).unwrap();
        assert_eq!(state.agent_session_id, "s2");
        assert_eq!(state.phase, CliPhase::Ready);
    }

    #[test]
    fn events_after_ended_are_dropped_except_session_start() {
        let state = run(&[event("SessionStart"), event("SessionEnd")]).unwrap();
        assert_eq!(state.phase, CliPhase::Ended);
        assert!(reduce_hook(Some(&state), &event("UserPromptSubmit"), state.seq + 1).is_none());
        let state = reduce_hook(Some(&state), &event("SessionStart"), state.seq + 1).unwrap();
        assert_eq!(state.phase, CliPhase::Ready);
    }

    #[test]
    fn stop_stores_counts_and_missing_lists_mean_unknown() {
        let stop = with_session(
            json!({
                "hook_event_name": "Stop",
                "background_tasks": [{}, {}],
                "session_crons": []
            }),
            "s1",
        );
        let state = run(&[event("SessionStart"), stop.clone()]).unwrap();
        assert_eq!(state.phase, CliPhase::Stopped);
        assert_eq!(state.tasks, Some(2));
        assert_eq!(state.crons, Some(0));

        // A Stop with no registries stores unknown, never an authoritative
        // zero and never the stale count from the previous turn.
        let bare = event("Stop");
        let state = run(&[event("SessionStart"), stop.clone(), bare]).unwrap();
        assert_eq!(state.tasks, None);
        assert_eq!(state.crons, None);
    }

    #[test]
    fn subagent_stop_refreshes_counts_without_changing_phase() {
        let working = event("UserPromptSubmit");
        let stop = with_session(
            json!({
                "hook_event_name": "Stop",
                "background_tasks": [{}],
                "session_crons": [{}]
            }),
            "s1",
        );
        let subagent = with_session(
            json!({
                "hook_event_name": "SubagentStop",
                "agent_id": "child",
                "background_tasks": [],
                "session_crons": []
            }),
            "s1",
        );
        let state = run(&[event("SessionStart"), working, stop, subagent]).unwrap();
        // Still mid-turn as far as the pane is concerned…
        assert_eq!(state.phase, CliPhase::Stopped);
        // …but the counts refreshed to the authoritative zero.
        assert_eq!(state.tasks, Some(0));
        assert_eq!(state.crons, Some(0));
    }

    #[test]
    fn subagent_stop_mid_turn_does_not_flip_phase_to_turn_ended() {
        let subagent = with_session(
            json!({
                "hook_event_name": "SubagentStop",
                "agent_id": "child",
                "background_tasks": [{}, {}],
                "session_crons": []
            }),
            "s1",
        );
        let state = run(&[event("SessionStart"), event("UserPromptSubmit"), subagent]).unwrap();
        // A subagent finishing mid-turn is not a turn end.
        assert_eq!(state.phase, CliPhase::Working);
        assert_eq!(state.tasks, Some(2));
        assert_eq!(state.crons, Some(0));
    }

    #[test]
    fn idle_notification_preserves_stopped_error_and_rate_limit() {
        let idle = with_session(
            json!({"hook_event_name": "Notification", "notification_type": "idle_prompt"}),
            "s1",
        );
        for phase in [CliPhase::Stopped, CliPhase::Error, CliPhase::RateLimit] {
            let state = CliHookState {
                agent_session_id: "s1".to_string(),
                transcript_path: None,
                phase,
                tasks: Some(1),
                crons: None,
                seq: 1,
                stop: None,
            };
            let state = reduce_hook(Some(&state), &idle, 2).unwrap();
            assert_eq!(state.phase, phase, "phase {phase:?}");
        }
        // Any other phase gives way to attention.
        for phase in [CliPhase::Ready, CliPhase::Working, CliPhase::Approval] {
            let state = CliHookState {
                agent_session_id: "s1".to_string(),
                transcript_path: None,
                phase,
                tasks: None,
                crons: None,
                seq: 1,
                stop: None,
            };
            let state = reduce_hook(Some(&state), &idle, 2).unwrap();
            assert_eq!(state.phase, CliPhase::Attention, "phase {phase:?}");
        }
    }

    #[test]
    fn transcript_path_is_kept_from_the_last_payload_that_carried_it() {
        let with_path = with_session(
            json!({
                "hook_event_name": "SessionStart",
                "transcript_path": "/tmp/s1.jsonl"
            }),
            "s1",
        );
        let state = run(&[with_path, event("UserPromptSubmit")]).unwrap();
        assert_eq!(state.transcript_path.as_deref(), Some("/tmp/s1.jsonl"));
    }

    #[test]
    fn first_event_without_session_start_still_seeds_a_state() {
        // A server restart can lose the stored row between two hook events;
        // the reducer must not depend on having seen SessionStart first.
        let state = run(&[event("UserPromptSubmit")]).unwrap();
        assert_eq!(state.phase, CliPhase::Working);
        assert_eq!(state.agent_session_id, "s1");
    }

    fn row(phase: Option<CliPhase>, hook_at: Option<DateTime<Utc>>) -> WorkspaceCliActivity {
        WorkspaceCliActivity {
            workspace_id: Uuid::nil(),
            state: CliActivityState::Idle,
            updated_at: Utc::now(),
            phase,
            hook: None,
            hook_at,
        }
    }

    #[test]
    fn a_phase_stops_describing_the_pane_once_its_report_ages_out() {
        let now = Utc::now();
        let ago = |secs: i64| Some(now - chrono::Duration::seconds(secs));
        assert_eq!(
            row(Some(CliPhase::Working), ago(HOOK_PHASE_TTL_SECS - 1)).fresh_phase(now),
            Some(CliPhase::Working)
        );
        assert_eq!(
            row(Some(CliPhase::Working), ago(HOOK_PHASE_TTL_SECS)).fresh_phase(now),
            None
        );
        // A row the poller alone has ever written never claims a phase.
        assert_eq!(row(None, ago(0)).fresh_phase(now), None);
        assert_eq!(row(Some(CliPhase::Working), None).fresh_phase(now), None);
    }

    #[test]
    fn phase_strings_round_trip_and_bucket() {
        for phase in [
            CliPhase::Ready,
            CliPhase::Working,
            CliPhase::Question,
            CliPhase::Approval,
            CliPhase::Attention,
            CliPhase::Stopped,
            CliPhase::Compacting,
            CliPhase::ToolFailed,
            CliPhase::RateLimit,
            CliPhase::Error,
            CliPhase::Ended,
        ] {
            assert_eq!(CliPhase::parse(phase.as_str()), Some(phase));
        }
        assert_eq!(CliPhase::parse("nope"), None);

        assert_eq!(CliPhase::Working.bucket(), CliActivityState::Running);
        assert_eq!(CliPhase::Compacting.bucket(), CliActivityState::Running);
        assert_eq!(CliPhase::Ready.bucket(), CliActivityState::Idle);
        assert_eq!(CliPhase::Ended.bucket(), CliActivityState::Idle);
        for phase in [
            CliPhase::Question,
            CliPhase::Approval,
            CliPhase::Attention,
            CliPhase::Stopped,
            CliPhase::ToolFailed,
            CliPhase::RateLimit,
            CliPhase::Error,
        ] {
            assert_eq!(phase.bucket(), CliActivityState::Attention);
        }
    }
}
