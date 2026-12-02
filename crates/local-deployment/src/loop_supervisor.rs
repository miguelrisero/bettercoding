//! Agentic-loop supervisor — keeps a workspace's CLI agent going when a chat
//! stops for a NON-completion reason.
//!
//! CLI pane output is ephemeral (streamed to the browser, never persisted), so a
//! background poller is the only way to notice that an agent stalled on a usage
//! or rate limit. Each tick this:
//!
//! 1. **Delivers** any due [`ScheduledWakeup`] by typing the continuation prompt
//!    into the live tmux pane. If the session died, a manual wake-up re-parks
//!    for the next attach and an automatic retry waits for a live pane.
//! 2. **Detects** limit banners in every enabled workspace's pane and schedules
//!    a wake-up: a short retry for a transient rate limit, or a wake at the
//!    parsed reset time for a usage-window limit.
//!
//! Enabled by default per workspace. Kill-switch: `DISABLE_LOOP_AUTOMATION`.
//! An automatic retry is scheduled and sent only while the agent waits on that
//! limit with an empty prompt: the newest message above the agent's empty
//! input box starts with an exact limit banner, the agent waits at the
//! StopFailure that banner comes with, and no client typed or attached since.
//! A retry answers one stop and is sent only while the agent still waits at
//! that stop. Agents without those hook reports get no automatic retries.

use std::time::Duration;

use chrono::{DateTime, FixedOffset, Local, Offset, TimeZone, Utc};
use db::{
    DBService,
    models::{
        loop_automation::{LoopAutomation, ScheduledWakeup, WakeupKind, WakeupStop, retry_gate},
        session::Session,
        workspace_cli_activity::WorkspaceCliActivity,
    },
};
use uuid::Uuid;

use crate::pty::{
    CliPromptDelivery, LockedCliPane, capture_cli_pane, cli_tmux_available, list_cli_tmux_sessions,
    now_unix_secs,
};

/// What the supervisor reads from and types into CLI panes. Production uses
/// tmux; tests use a fake, so no test touches a real tmux server.
trait Panes {
    /// A live agent pane, pinned while the workspace's send lock is held.
    type Pinned;
    /// Workspaces with a live CLI tmux session.
    async fn sessions(&self) -> Result<Vec<Uuid>, String>;
    async fn capture(&self, workspace_id: Uuid) -> Option<String>;
    /// Unix seconds of the last client keystroke or attach on the session.
    /// tmux sends (`send-keys`, `paste-buffer`) do not move it.
    async fn last_input(&self, workspace_id: Uuid) -> Option<i64>;
    /// Take the workspace's send lock and pin the pane its agent owns. `None`
    /// when no agent owns a live pane.
    async fn pin(&self, workspace_id: Uuid) -> Option<Self::Pinned>;
    async fn capture_pinned(&self, pane: &Self::Pinned) -> Option<String>;
    /// Stage `text`, then run `commit` and paste and submit the text only
    /// while the pinned pane still holds the processes it was pinned with.
    /// Nothing reaches the pane unless `commit` returned true.
    async fn send_pinned(
        &self,
        pane: &Self::Pinned,
        text: &str,
        commit: impl Future<Output = bool>,
    ) -> Sent;
}

/// How far a send into a pane got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sent {
    /// The text reached the pane.
    Delivered,
    /// The paste ran, and the text may not have reached the pane.
    Failed,
    /// Nothing reached the pane: the text was not staged, the pane changed,
    /// or `commit` returned false.
    NotStarted,
}

struct Tmux;

impl Panes for Tmux {
    type Pinned = LockedCliPane;

    async fn sessions(&self) -> Result<Vec<Uuid>, String> {
        let sessions = list_cli_tmux_sessions().await?;
        Ok(sessions.into_iter().map(|(wid, _, _)| wid).collect())
    }

    async fn capture(&self, workspace_id: Uuid) -> Option<String> {
        capture_cli_pane(workspace_id).await
    }

    async fn last_input(&self, workspace_id: Uuid) -> Option<i64> {
        // `idle_secs` comes from tmux `session_activity`, which only client
        // input and attaches advance.
        let sessions = list_cli_tmux_sessions().await.ok()?;
        let (_, _, idle_secs) = sessions
            .into_iter()
            .find(|(wid, _, _)| *wid == workspace_id)?;
        Some(now_unix_secs() - idle_secs)
    }

    async fn pin(&self, workspace_id: Uuid) -> Option<LockedCliPane> {
        LockedCliPane::lock(workspace_id).await
    }

    async fn capture_pinned(&self, pane: &LockedCliPane) -> Option<String> {
        pane.capture().await
    }

    async fn send_pinned(
        &self,
        pane: &LockedCliPane,
        text: &str,
        commit: impl Future<Output = bool>,
    ) -> Sent {
        match pane.send(text, commit).await {
            Some(result) if result.delivered() => Sent::Delivered,
            Some(_) => Sent::Failed,
            None => Sent::NotStarted,
        }
    }
}

/// How often to poll panes for limit banners and check for due wake-ups.
const POLL_INTERVAL: Duration = Duration::from_secs(20);

/// Fallback wake delay for a usage-window limit whose reset time couldn't be
/// parsed from the banner — re-detection at wake time reschedules if still
/// limited, so this only bounds how often we re-check during a long window.
const USAGE_BACKOFF_SECS: i64 = 1800; // 30 minutes

/// Wake this long after a usage/session window's stated reset time, so the
/// window has actually rolled before we re-prompt (a "resets 3:10pm" banner is
/// only precise to the minute, and the provider clears the cap slightly late).
const USAGE_POST_RESET_BUFFER_SECS: i64 = 300; // 5 minutes

/// Backoff for an Anthropic "API Error: 529 Overloaded" — a transient
/// server-side error that usually clears within a few minutes; re-detection at
/// wake time reschedules another backoff if it hasn't. Kept inside the
/// provider's suggested 3–5 minute window.
const OVERLOAD_BACKOFF_SECS: i64 = 240; // 4 minutes

/// Env kill-switch (mirrors `DISABLE_CLI_SESSION_REAP`).
const DISABLE_ENV: &str = "DISABLE_LOOP_AUTOMATION";

/// What a CLI pane's tail tells us about why the agent stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitSignal {
    /// Transient provider throttling ("temporarily limiting requests · Rate
    /// limited") — retry after a short backoff.
    RateLimited,
    /// Anthropic "API Error: 529 Overloaded" — a transient server-side error;
    /// retry a few minutes out.
    Overloaded,
    /// A usage- or session-window limit ("reached your usage limit", "You've
    /// hit your session limit · resets 3:10pm") — wake at the reset time when we
    /// can parse one.
    UsageLimited { reset_at: Option<DateTime<Utc>> },
}

impl LimitSignal {
    /// The wake-up kind used to schedule (and dedupe) a retry for this signal,
    /// and to check on delivery that the *same* limit is still showing.
    fn wakeup_kind(&self) -> WakeupKind {
        match self {
            LimitSignal::RateLimited => WakeupKind::RateLimitRetry,
            LimitSignal::Overloaded => WakeupKind::OverloadRetry,
            LimitSignal::UsageLimited { .. } => WakeupKind::UsageLimitWake,
        }
    }
}

/// The machine's current UTC offset — CLI-agent banners render reset times in
/// the host's local zone (the supervisor runs on the same host), so this is the
/// default used to interpret a reset clock time that carries no explicit zone.
fn local_offset() -> FixedOffset {
    Local::now().offset().fix()
}

/// Provider limit banners, matched at the start of the agent's stop message.
/// A form either ends the message or runs on after `. ` or Claude Code's ` · `
/// separator. Claude Code 2.1.334 prints its API errors as `API Error:
/// <message>`: both 429 forms come with a `rate_limit` StopFailure, and the
/// repeated-529 form with a `server_error` one.
const RATE_LIMIT_BANNERS: &[&str] = &[
    "API Error: Server is temporarily limiting requests (not your usage limit)",
    "API Error: Request rejected (429)",
];
const OVERLOAD_BANNERS: &[&str] = &["API Error: Repeated 529 Overloaded errors"];

/// The usage windows Claude Code 2.1.334 names in "You've hit your <name>",
/// which come with a `rate_limit` StopFailure. Spend and credit limits are
/// billing limits, so they get no retry.
const USAGE_LIMITS: &[&str] = &[
    "session limit",
    "5-hour limit",
    "weekly limit",
    "Opus limit",
    "Sonnet limit",
    "Fable limit",
];

/// A pane line without the spaces and glyphs Claude Code draws in front of a
/// message. A `>` (the user's own prompt) is kept, so typed text never matches.
fn banner_text(line: &str) -> &str {
    line.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '⎿' | '⏺' | '●' | '│'))
}

/// The limit the agent waits on, read from its pane: the box below its stop
/// message holds no draft, and the stop message starts with an exact limit
/// banner. Older messages and ordinary output never count.
fn waiting_limit(pane: &str, now: DateTime<Utc>, default_tz: FixedOffset) -> Option<LimitSignal> {
    let lines: Vec<&str> = pane.lines().collect();
    let top = empty_prompt_box(&lines)?;
    classify_stop(&stop_message(&lines[..top])?, now, default_tz)
}

/// The newest message in `lines`: the last line that starts with a message
/// glyph, joined with the indented lines Claude Code wraps it onto.
fn stop_message(lines: &[&str]) -> Option<String> {
    let start = lines
        .iter()
        .rposition(|line| matches!(line.trim_start().chars().next(), Some('⎿' | '⏺' | '●')))?;
    let mut message = banner_text(lines[start]).trim_end().to_string();
    for line in lines[start + 1..]
        .iter()
        .map(|line| line.trim())
        .take_while(|line| !line.is_empty())
    {
        message.push(' ');
        message.push_str(line);
    }
    Some(message)
}

/// Classify a stop message by its exact limit banner.
fn classify_stop(
    message: &str,
    now: DateTime<Utc>,
    default_tz: FixedOffset,
) -> Option<LimitSignal> {
    let starts_any = |forms: &[&str]| forms.iter().any(|form| starts_banner(message, form));
    if starts_any(RATE_LIMIT_BANNERS) {
        Some(LimitSignal::RateLimited)
    } else if starts_any(OVERLOAD_BANNERS) {
        Some(LimitSignal::Overloaded)
    } else if USAGE_LIMITS
        .iter()
        .any(|name| starts_banner(message, &format!("You've hit your {name}")))
    {
        Some(LimitSignal::UsageLimited {
            reset_at: parse_reset_at(message, now, default_tz),
        })
    } else {
        None
    }
}

/// Whether `message` is `form`, alone or followed by a separator.
fn starts_banner(message: &str, form: &str) -> bool {
    message.strip_prefix(form).is_some_and(|rest| {
        rest.is_empty() || rest == "." || rest.starts_with(". ") || rest.starts_with(" · ")
    })
}

/// Best-effort parse of a reset time ("resets at 3:45pm", "limit will reset at
/// 23:00", "resets 3:10pm (UTC)") into the UTC instant for that clock time on
/// *today's* date. The clock is interpreted in the timezone the banner states
/// (`(UTC)`, `(GMT)`, `Z`, or an explicit `±HH[:MM]` offset); when no zone is
/// stated it's read in `default_tz` — the host's local zone in production, since
/// CLI agents render reset times in local time — then converted to UTC so
/// scheduling (always in UTC) lands on the right absolute instant. An imperfect
/// guess self-corrects because re-detection at wake time reschedules while the
/// limit persists.
///
/// The result may be in the past (we detected the banner after its reset
/// elapsed) — deciding whether that means "wake soon" or "the next reset is
/// tomorrow" belongs to [`usage_wake_at`], not here, so the day-roll accounts
/// for the post-reset buffer. Returns None when no time is found.
fn parse_reset_at(
    text: &str,
    now: DateTime<Utc>,
    default_tz: FixedOffset,
) -> Option<DateTime<Utc>> {
    let lower = text.to_lowercase();
    let anchor = lower.find("reset")?;
    let after = &lower[anchor..];
    let (hour, minute, clock_end) = parse_clock_after(after)?;

    let zone = match parse_tz_offset_secs(&after[clock_end..]) {
        Some(secs) => FixedOffset::east_opt(secs)?,
        None => default_tz,
    };

    let today = now.with_timezone(&zone).date_naive();
    let naive = today.and_hms_opt(hour, minute, 0)?;
    Some(
        zone.from_local_datetime(&naive)
            .single()?
            .with_timezone(&Utc),
    )
}

/// When to actually re-prompt after a usage/session-window limit whose window
/// resets at `reset_at` (None if the banner named no time). Adds the post-reset
/// buffer to the stated reset; if that instant has *already elapsed* (we saw the
/// banner well after its reset — e.g. after a supervisor restart), assume the
/// next same-clock reset is a day out rather than hammering the provider
/// immediately. Falls back to a coarse backoff when the banner named no time.
fn usage_wake_at(reset_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> DateTime<Utc> {
    match reset_at {
        Some(reset) => {
            let fire = reset + chrono::Duration::seconds(USAGE_POST_RESET_BUFFER_SECS);
            if fire <= now {
                fire + chrono::Duration::days(1)
            } else {
                fire
            }
        }
        None => now + chrono::Duration::seconds(USAGE_BACKOFF_SECS),
    }
}

/// Scan for the first `H`, `H:MM`, optionally `am`/`pm` token in `s` and return
/// `(hour24, minute, end_index)`, where `end_index` is the byte offset just past
/// the matched time (so the caller can look for a trailing timezone). Returns
/// None if nothing time-like is found or it's out of range.
fn parse_clock_after(s: &str) -> Option<(u32, u32, usize)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && !bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }

    // Hour (1-2 digits).
    let h_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() && i - h_start < 2 {
        i += 1;
    }
    let mut hour: u32 = s[h_start..i].parse().ok()?;

    // Optional ":MM".
    let mut minute: u32 = 0;
    if i < bytes.len() && bytes[i] == b':' {
        let m_start = i + 1;
        let mut j = m_start;
        while j < bytes.len() && bytes[j].is_ascii_digit() && j - m_start < 2 {
            j += 1;
        }
        if j > m_start {
            minute = s[m_start..j].parse().ok()?;
            i = j;
        }
    }

    // Optional am/pm (allowing a space and "a.m."-style dots).
    let marker: String = s[i..]
        .chars()
        .take(6)
        .filter(|c| !c.is_whitespace() && *c != '.')
        .collect();
    if marker.starts_with("pm") {
        if hour < 12 {
            hour += 12;
        }
        i = advance_past_ampm(s, i);
    } else if marker.starts_with("am") {
        if hour == 12 {
            hour = 0;
        }
        i = advance_past_ampm(s, i);
    }

    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute, i))
}

/// Advance past an `am`/`pm` marker starting at/after `i`, tolerating a leading
/// space and interspersed/trailing dots ("a.m."). Consumes the two meridiem
/// letters plus surrounding dots and spaces, so a following timezone token
/// (`(UTC-5)`) is left cleanly for the caller. The two-letter cap keeps it from
/// eating into a trailing word (e.g. the "m" of a later "may").
fn advance_past_ampm(s: &str, mut i: usize) -> usize {
    let bytes = s.as_bytes();
    let mut letters = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'a' | b'p' | b'm' if letters < 2 => {
                letters += 1;
                i += 1;
            }
            b'.' | b' ' => i += 1,
            _ => break,
        }
    }
    i
}

/// Parse an explicit timezone token at the start of `s` (already lowercased),
/// returning its offset from UTC in seconds. Recognizes `utc`/`gmt`/`z`
/// (optionally followed by a `±HH[:MM]` offset) and bare numeric offsets like
/// `+05:30`, `-0800`, `+2`, tolerating a leading space and `(`. Returns None
/// when no timezone-like token is present — or when a `utc`/`gmt` token is
/// followed by a malformed offset (e.g. `UTC+99`, `UTCx`) — so the caller falls
/// back to its default zone rather than silently pretending it's UTC.
fn parse_tz_offset_secs(s: &str) -> Option<i32> {
    let t = s.trim_start_matches([' ', '(']);
    if let Some(rest) = t.strip_prefix("utc").or_else(|| t.strip_prefix("gmt")) {
        let rest = rest.trim_start();
        if rest.starts_with(['+', '-']) {
            // An explicit offset attached to UTC/GMT: honor it, or reject the
            // whole token if it's out of range / unparseable.
            return parse_signed_offset(rest);
        }
        // Bare `UTC`/`GMT` — allow only a trailing separator (closing paren,
        // comma, period). Anything else is unrecognized, not UTC.
        return rest
            .trim_start_matches([')', ',', '.', ' '])
            .is_empty()
            .then_some(0);
    }
    if t.starts_with('z') {
        return Some(0);
    }
    if t.starts_with(['+', '-']) {
        return parse_signed_offset(t);
    }
    None
}

/// Parse a leading `±HH[:MM]` / `±HHMM` offset into seconds. Returns None if `s`
/// doesn't start with a sign followed by an hour.
fn parse_signed_offset(s: &str) -> Option<i32> {
    let (sign, rest) = match s.strip_prefix('+') {
        Some(r) => (1, r),
        None => (-1, s.strip_prefix('-')?),
    };
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() && i < 2 {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    let hours: i32 = rest[..i].parse().ok()?;

    // Optional minutes as ":MM" or a bare "MM" tail ("HHMM").
    let mut minutes: i32 = 0;
    if i < bytes.len() && bytes[i] == b':' {
        let tail = &rest[i + 1..];
        let mm: String = tail
            .chars()
            .take(2)
            .filter(|c| c.is_ascii_digit())
            .collect();
        if !mm.is_empty() {
            minutes = mm.parse().ok()?;
        }
    } else if i < bytes.len() && bytes[i].is_ascii_digit() {
        let tail = &rest[i..];
        if tail.len() >= 2 && tail.as_bytes()[1].is_ascii_digit() {
            minutes = tail[..2].parse().ok()?;
        }
    }

    if hours > 14 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3600 + minutes * 60))
}

pub struct LoopSupervisor;

impl LoopSupervisor {
    pub fn spawn(db: DBService) {
        tokio::spawn(async move {
            if utils::env::disable_flag_set(DISABLE_ENV) {
                tracing::info!("{DISABLE_ENV} set; loop automation supervisor disabled");
                return;
            }
            if !cli_tmux_available() {
                tracing::debug!("tmux unavailable; loop automation supervisor not started");
                return;
            }

            let mut interval = tokio::time::interval(POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                interval.tick().await;
                // Each tick runs in its own task, so even a panic ends only that tick.
                let db = db.clone();
                match tokio::spawn(async move { tick(&db, &Tmux).await }).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!("loop automation tick failed: {e}"),
                    Err(e) => tracing::error!("loop automation tick panicked: {e}"),
                }
            }
        });
    }
}

async fn tick<P: Panes>(db: &DBService, panes: &P) -> Result<(), sqlx::Error> {
    let now = Utc::now();
    deliver_due_wakeups(db, panes, now).await?;
    detect_and_schedule(db, panes, now).await?;
    Ok(())
}

/// Deliver (or skip) every wake-up whose fire time has passed.
async fn deliver_due_wakeups<P: Panes>(
    db: &DBService,
    panes: &P,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    for wakeup in ScheduledWakeup::list_due(&db.pool, now).await? {
        // One wake-up's error must not stop the others or the supervisor.
        if let Err(e) = deliver_wakeup(&db.pool, panes, &wakeup, now).await {
            tracing::warn!(
                "loop: wake-up {} for workspace {} failed: {e}",
                wakeup.id,
                wakeup.workspace_id
            );
        }
    }
    Ok(())
}

async fn deliver_wakeup<P: Panes>(
    pool: &sqlx::SqlitePool,
    panes: &P,
    wakeup: &ScheduledWakeup,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if wakeup.kind == WakeupKind::Manual {
        deliver_manual(pool, panes, wakeup).await
    } else {
        deliver_retry(pool, panes, wakeup, now).await
    }
}

/// Send an automatic retry at most once, and only while retries are allowed
/// and the agent still waits at the exact stop the retry answers, with an
/// empty prompt.
async fn deliver_retry<P: Panes>(
    pool: &sqlx::SqlitePool,
    panes: &P,
    wakeup: &ScheduledWakeup,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let wid = wakeup.workspace_id;
    let Some(_claim) = CliPromptDelivery::try_claim(wid) else {
        tracing::debug!("loop: prompt delivery in flight for workspace {wid}; deferring wake-up");
        return Ok(());
    };
    if parked_prompt_waits(pool, wid).await? {
        return Ok(());
    }

    // Check, claim and send under the gate that OFF and archive take, and
    // under the pane's send lock, so no OFF, archive, other pane write or pane
    // swap lands between the check and the send.
    let _gate = retry_gate().await;
    let Some(policy) = LoopAutomation::get(pool, wid)
        .await?
        .filter(LoopAutomation::retries_allowed)
    else {
        // The user turned the loop OFF or archived the workspace since.
        ScheduledWakeup::mark_fired(pool, wakeup.id).await?;
        return Ok(());
    };
    // A retry waits for a live agent pane, where turning the loop OFF still
    // cancels it. It never parks on a session row, where OFF could not cancel it.
    let Some(pane) = panes.pin(wid).await else {
        return Ok(());
    };
    // A failed capture is transient, so the retry stays pending.
    let Some(content) = panes.capture_pinned(&pane).await else {
        tracing::warn!("loop: pane capture failed for due wake-up on workspace {wid}");
        return Ok(());
    };
    // A resumed agent must not be interrupted, a retry must not answer another
    // stop, and a typed draft must not be submitted. An `Unknown` kind matches
    // no signal and skips itself.
    let answers = ScheduledWakeup::stop(pool, wakeup.id).await?;
    let waits = match waiting_limit(&content, now, local_offset())
        .filter(|signal| signal.wakeup_kind() == wakeup.kind)
    {
        Some(signal) => waiting_stop(pool, panes, wid, &signal)
            .await?
            .is_some_and(|stop| answers.as_ref() == Some(&stop)),
        None => false,
    };
    if !waits {
        ScheduledWakeup::mark_fired(pool, wakeup.id).await?;
        return Ok(());
    }

    // The claim and its attempt commit together right before the paste, so
    // the attempt cap bounds every send, and a failure before the paste leaves
    // the retry pending and uncounted. Claiming fails when OFF deleted the row.
    let prompt = wakeup.prompt.clone().unwrap_or(policy.continuation_prompt);
    let mut claim_error = None;
    let claim = async {
        ScheduledWakeup::claim_retry(pool, wakeup.id, wid)
            .await
            .unwrap_or_else(|error| {
                claim_error = Some(error);
                false
            })
    };
    let sent = panes.send_pinned(&pane, &prompt, claim).await;
    if let Some(error) = claim_error {
        return Err(error);
    }
    match sent {
        Sent::Delivered => tracing::info!(
            "loop: delivered {} wake-up to workspace {wid}",
            wakeup.kind.as_str()
        ),
        // The text may be in the pane, so a resend could submit it twice.
        Sent::Failed => tracing::warn!(
            "loop: automatic retry to workspace {wid} not delivered; attempt counted"
        ),
        Sent::NotStarted => {
            tracing::warn!("loop: automatic retry to workspace {wid} not sent; not claimed")
        }
    }
    Ok(())
}

/// Deliver a user-scheduled wake-up. It is the user's explicit prompt, so it
/// re-parks for the next attach when no agent pane is live or the paste
/// fails. It runs under the gate that OFF and wake-up deletion take, and
/// claims the live row right before it pastes or parks, so a cancelled
/// wake-up never goes out and a failure before that leaves it pending.
async fn deliver_manual<P: Panes>(
    pool: &sqlx::SqlitePool,
    panes: &P,
    wakeup: &ScheduledWakeup,
) -> Result<(), sqlx::Error> {
    let wid = wakeup.workspace_id;
    // Serialize with any in-flight parked-prompt delivery (terminal attach):
    // two concurrent paste+Enter pairs into the same pane would interleave
    // into one garbled submission. The next tick retries.
    let Some(_claim) = CliPromptDelivery::try_claim(wid) else {
        tracing::debug!("loop: prompt delivery in flight for workspace {wid}; deferring wake-up");
        return Ok(());
    };
    if parked_prompt_waits(pool, wid).await? {
        return Ok(());
    }
    let prompt = match &wakeup.prompt {
        Some(prompt) => prompt.clone(),
        None => LoopAutomation::get(pool, wid).await?.map_or_else(
            || LoopAutomation::DEFAULT_CONTINUATION.to_string(),
            |policy| policy.continuation_prompt,
        ),
    };

    let _gate = retry_gate().await;
    // The agent may have exited before the wake-up came due, or the paste may
    // fail (e.g. tmux rejected an over-long send). Claiming fails when OFF or
    // the user deleted the wake-up since the tick read it.
    match panes.pin(wid).await {
        Some(pane) => {
            let mut claim_error = None;
            let claim = async {
                ScheduledWakeup::mark_fired(pool, wakeup.id)
                    .await
                    .unwrap_or_else(|error| {
                        claim_error = Some(error);
                        false
                    })
            };
            let sent = panes.send_pinned(&pane, &prompt, claim).await;
            if let Some(error) = claim_error {
                return Err(error);
            }
            match sent {
                Sent::Delivered => {
                    tracing::info!("loop: delivered manual wake-up to workspace {wid}");
                    return Ok(());
                }
                // Not claimed and nothing sent: the next tick tries again.
                Sent::NotStarted => return Ok(()),
                Sent::Failed => {}
            }
        }
        None => {
            if !ScheduledWakeup::mark_fired(pool, wakeup.id).await? {
                return Ok(());
            }
        }
    }

    // Re-park so the next attach delivers it.
    let outcome = repark_prompt(pool, wid, &prompt).await;
    if wakeup_stays_pending(&outcome) {
        // Not re-parked (transient DB error, or blocked behind an
        // already-parked prompt): leave it pending so a later tick delivers
        // it, rather than dropping the user's prompt.
        tracing::warn!(
            "loop: wake-up for workspace {wid} not delivered or re-parked ({outcome:?}); \
             leaving pending"
        );
        ScheduledWakeup::release(pool, wakeup.id).await?;
    } else {
        tracing::info!(
            "loop: wake-up for workspace {wid} not delivered; re-park outcome {outcome:?}"
        );
    }
    Ok(())
}

/// The stop the agent waits at for `signal`, if it still waits there: the
/// stop's raw `StopFailure` reason is the one that banner comes with
/// (`rate_limit` for a rate or usage limit, `server_error` for an overload),
/// and no client typed or attached since the agent's last hook report. An
/// unknown input time counts as input. The stop is read without the display
/// TTL, because a usage limit can outlast that TTL.
async fn waiting_stop<P: Panes>(
    pool: &sqlx::SqlitePool,
    panes: &P,
    wid: Uuid,
    signal: &LimitSignal,
) -> Result<Option<WakeupStop>, sqlx::Error> {
    let Some(activity) = WorkspaceCliActivity::find_by_workspace_id(pool, wid).await? else {
        return Ok(None);
    };
    let (Some(hook), Some(reported_at)) = (activity.hook, activity.hook_at) else {
        return Ok(None);
    };
    let Some(stop) = hook.stop else {
        return Ok(None);
    };
    let reason = match signal {
        LimitSignal::Overloaded => "server_error",
        LimitSignal::RateLimited | LimitSignal::UsageLimited { .. } => "rate_limit",
    };
    if stop.reason != reason {
        return Ok(None);
    }
    let idle = panes
        .last_input(wid)
        .await
        .is_some_and(|input| input < reported_at.timestamp());
    Ok(idle.then(|| WakeupStop {
        seq: stop.seq,
        session_id: hook.agent_session_id,
        reason: stop.reason,
    }))
}

/// Index of the top border of Claude Code's input box when the box holds no
/// draft. Claude Code 2.1.334 draws the box as a border line, a line that
/// starts with its pointer (`❯`, or `>` without Unicode), any further draft
/// lines, and a border line. `None` when no box shows or it holds any text,
/// placeholder text included.
fn empty_prompt_box(lines: &[&str]) -> Option<usize> {
    let pointer = (1..lines.len())
        .rev()
        .find(|&i| is_box_border(lines[i - 1]) && pointer_text(lines[i]).is_some())?;
    let bottom = (pointer + 1..lines.len()).find(|&i| is_box_border(lines[i]))?;
    let draft_empty = pointer_text(lines[pointer]).is_some_and(|text| text.trim().is_empty())
        && lines[pointer + 1..bottom]
            .iter()
            .all(|line| line.trim().is_empty());
    draft_empty.then_some(pointer - 1)
}

/// The text after Claude Code's prompt pointer, if `line` starts with one.
fn pointer_text(line: &str) -> Option<&str> {
    let line = line.trim_start();
    line.strip_prefix('❯').or_else(|| line.strip_prefix('>'))
}

fn is_box_border(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty()
        && line
            .chars()
            .all(|c| matches!(c, '─' | '╭' | '╮' | '╰' | '╯'))
}

/// "Parked prompt delivers first": a wake-up sent ahead of an undelivered
/// parked prompt would reach the agent out of order. The wake-up stays pending
/// until a terminal attach delivers the parked prompt. A held prompt waits for
/// the user, never for an attach, so it does not block the wake-up.
async fn parked_prompt_waits(pool: &sqlx::SqlitePool, wid: Uuid) -> Result<bool, sqlx::Error> {
    let delivers_first = Session::peek_pending_cli_prompt_for_workspace(pool, wid)
        .await?
        .is_some_and(|parked| !parked.held);
    if !delivers_first {
        return Ok(false);
    }
    tracing::debug!("loop: workspace {wid} has a parked prompt; deferring wake-up");
    Ok(true)
}

/// Outcome of a [`repark_prompt`] attempt, so callers can decide whether to
/// mark the wake-up fired or leave it pending for a retry.
#[derive(Debug, PartialEq, Eq)]
enum ReparkOutcome {
    /// This wake-up's prompt is now parked for the next attach to deliver.
    Parked,
    /// The workspace already had an undelivered prompt parked, so this wake-up's
    /// prompt was NOT parked (the parked one delivers first). A manual wake-up
    /// is the user's explicit prompt and must not be dropped — the caller
    /// leaves it pending until the slot frees.
    AlreadyParked,
    /// No session row exists to park on — nothing more the loop can do.
    NoSession,
    /// A transient DB error — leave the wake-up pending so the next tick retries
    /// rather than silently dropping it.
    Failed,
}

/// Best-effort: park a manual wake-up's `prompt` on the workspace's latest
/// session so a terminal attach delivers it (the attach path pastes a parked
/// prompt into a live agent pane, or hands it to the next fresh launch).
/// Automatic retries never park here.
///
/// Parks only when the workspace has NO undelivered prompt anywhere: attach
/// delivery peeks the workspace's newest pending prompt across ALL its session
/// rows ([`Session::peek_pending_cli_prompt_for_workspace`]), so parking onto a
/// newer, empty session while an OLDER session still holds an undelivered
/// prompt would let this one be delivered first. Skipping keeps the older
/// prompt ahead.
async fn repark_prompt(pool: &sqlx::SqlitePool, wid: Uuid, prompt: &str) -> ReparkOutcome {
    // Workspace-scoped guard, matching the workspace-scoped delivery peek — not
    // just the latest session row's slot (which `set_pending_cli_prompt_if_empty`
    // checks): a prompt parked on ANY row means one is already queued to deliver.
    match Session::peek_pending_cli_prompt_for_workspace(pool, wid).await {
        Ok(Some(_)) => {
            tracing::info!(
                "loop: workspace {wid} already has a parked prompt; wake-up not re-parked"
            );
            return ReparkOutcome::AlreadyParked;
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!("loop: failed to check parked prompt for workspace {wid}: {e}");
            return ReparkOutcome::Failed;
        }
    }
    match Session::find_latest_by_workspace_id(pool, wid).await {
        Ok(Some(session)) => {
            match Session::set_pending_cli_prompt_if_empty(pool, session.id, prompt).await {
                Ok(true) => ReparkOutcome::Parked,
                // A prompt was parked between our check and here (raced an
                // attach/another wake-up); treat it like the already-parked case.
                Ok(false) => ReparkOutcome::AlreadyParked,
                Err(e) => {
                    tracing::warn!(
                        "loop: failed to re-park wake-up prompt for workspace {wid}: {e}"
                    );
                    ReparkOutcome::Failed
                }
            }
        }
        Ok(None) => {
            tracing::warn!("loop: no session to re-park wake-up prompt for workspace {wid}");
            ReparkOutcome::NoSession
        }
        Err(e) => {
            tracing::warn!("loop: failed to re-park wake-up prompt for workspace {wid}: {e}");
            ReparkOutcome::Failed
        }
    }
}

/// Whether a manual wake-up whose re-park had this `outcome` must be left
/// PENDING (not marked fired). A transient DB error retries. `AlreadyParked`
/// also waits: the wake-up is the user's explicit prompt and there is no
/// second parking slot to hold it while the existing prompt delivers.
fn wakeup_stays_pending(outcome: &ReparkOutcome) -> bool {
    matches!(
        outcome,
        ReparkOutcome::Failed | ReparkOutcome::AlreadyParked
    )
}

/// Scan each enabled workspace's pane and schedule a wake-up on a fresh limit.
async fn detect_and_schedule<P: Panes>(
    db: &DBService,
    panes: &P,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let sessions = match panes.sessions().await {
        Ok(sessions) => sessions,
        Err(error) => {
            tracing::warn!(%error, "loop: cannot list CLI sessions");
            return Ok(());
        }
    };
    for wid in sessions {
        // One workspace's error must not stop the others or the supervisor.
        if let Err(e) = schedule_retry(&db.pool, panes, wid, now).await {
            tracing::warn!("loop: limit detection for workspace {wid} failed: {e}");
        }
    }
    Ok(())
}

/// Schedule one wake-up for the limit `wid`'s pane shows, if it shows one.
async fn schedule_retry<P: Panes>(
    pool: &sqlx::SqlitePool,
    panes: &P,
    wid: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if !LoopAutomation::get(pool, wid)
        .await?
        .is_some_and(|policy| policy.retries_allowed())
    {
        return Ok(());
    }
    let Some(pane) = panes.capture(wid).await else {
        return Ok(());
    };

    // All three limit kinds schedule the same way — dedupe by kind, then
    // create one wake-up — differing only in when to fire, so compute the
    // kind + fire time and share the insert.
    let Some(signal) = waiting_limit(&pane, now, local_offset()) else {
        return Ok(());
    };
    let Some(stop) = waiting_stop(pool, panes, wid, &signal).await? else {
        return Ok(());
    };
    let kind = signal.wakeup_kind();

    // Insert under the gate, after a re-check, so a detection that raced OFF
    // or archive queues nothing.
    let _gate = retry_gate().await;
    let Some(policy) = LoopAutomation::get(pool, wid)
        .await?
        .filter(LoopAutomation::retries_allowed)
    else {
        return Ok(());
    };
    if ScheduledWakeup::has_pending(pool, wid, kind).await? {
        return Ok(());
    }
    // Stored values may predate the API's bounds, so the time math is checked.
    let fire_at = match &signal {
        LimitSignal::RateLimited => {
            chrono::Duration::try_seconds(policy.retry_interval_secs.max(1))
                .and_then(|interval| now.checked_add_signed(interval))
        }
        LimitSignal::Overloaded => Some(now + chrono::Duration::seconds(OVERLOAD_BACKOFF_SECS)),
        LimitSignal::UsageLimited { reset_at } => Some(usage_wake_at(*reset_at, now)),
    };
    let Some(fire_at) = fire_at else {
        tracing::warn!(
            "loop: retry interval {}s for workspace {wid} is out of range; no retry queued",
            policy.retry_interval_secs
        );
        return Ok(());
    };
    let attempt = policy.attempts_used.saturating_add(1);
    ScheduledWakeup::create_retry(pool, wid, fire_at, kind, attempt, &stop).await?;
    tracing::info!(
        "loop: {} on workspace {wid}; wake at {fire_at}",
        kind.as_str()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use chrono::TimeZone;
    use db::models::{
        session::{CreateSession, ParkedCliPrompt},
        workspace::{CreateWorkspace, Workspace},
        workspace_cli_activity::WorkspaceCliActivity,
    };
    use futures::FutureExt;
    use serde_json::json;

    use super::*;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    /// The agent stopped on a provider limit at this time.
    fn stopped() -> DateTime<Utc> {
        at(2026, 1, 1, 0, 0)
    }

    /// The supervisor's clock in these tests: ten minutes after the stop.
    fn now() -> DateTime<Utc> {
        at(2026, 1, 1, 0, 10)
    }

    /// Claude Code 2.1.334's input box with no draft.
    const EMPTY_BOX: &str = "────────────────────\n❯ \n────────────────────\n  ? for shortcuts";

    /// Claude Code's rate-limit stop message.
    const RATE_LIMIT_STOP: &str = "  ⎿  API Error: Server is temporarily limiting requests (not your usage limit) · Rate limited";

    /// Claude Code's stop message after repeated 529 responses.
    const OVERLOAD_STOP: &str = "  ⎿  API Error: Repeated 529 Overloaded errors. The API is at capacity — this is usually temporary. Try again in a moment.";

    /// A pane whose newest message is `stop`, above an empty input box.
    fn pane(stop: &str) -> String {
        format!("⏺ Running the suite.\n{stop}\n\n{EMPTY_BOX}\n")
    }

    /// A write that lands while the supervisor works on a pane.
    enum Probe {
        TurnOff(sqlx::SqlitePool, Uuid),
        Archive(sqlx::SqlitePool, Uuid),
        DeleteWakeup(sqlx::SqlitePool, Uuid),
    }

    impl Probe {
        async fn run(self, events: Arc<Mutex<Vec<&'static str>>>) {
            let event = match self {
                Probe::TurnOff(pool, wid) => {
                    LoopAutomation::upsert(&pool, wid, Some(false), 600, "Continue.", 50)
                        .await
                        .unwrap();
                    "off"
                }
                Probe::Archive(pool, wid) => {
                    Workspace::set_archived(&pool, wid, true).await.unwrap();
                    "archive"
                }
                Probe::DeleteWakeup(pool, id) => {
                    ScheduledWakeup::delete(&pool, id).await.unwrap();
                    "delete"
                }
            };
            events.lock().unwrap().push(event);
        }
    }

    /// A pane double: `live` workspaces show `pane`. A probe runs inline in
    /// `capture`. In `pin` it runs inline when the gate is free, and in its
    /// own task, waiting on the gate, when the delivery holds the gate.
    #[derive(Default)]
    struct FakePanes {
        live: Vec<Uuid>,
        pane: String,
        last_input: Option<i64>,
        /// The send result; `None` delivers. `NotStarted` stages nothing and
        /// never commits.
        send_outcome: Option<Sent>,
        probe: Mutex<Option<Probe>>,
        writes: Mutex<Vec<tokio::task::JoinHandle<()>>>,
        events: Arc<Mutex<Vec<&'static str>>>,
        sent: Mutex<Vec<String>>,
    }

    impl Panes for FakePanes {
        type Pinned = Uuid;

        async fn sessions(&self) -> Result<Vec<Uuid>, String> {
            Ok(self.live.clone())
        }

        async fn capture(&self, workspace_id: Uuid) -> Option<String> {
            let probe = self.probe.lock().unwrap().take();
            if let Some(probe) = probe {
                probe.run(self.events.clone()).await;
            }
            self.live.contains(&workspace_id).then(|| self.pane.clone())
        }

        async fn last_input(&self, _workspace_id: Uuid) -> Option<i64> {
            self.last_input
        }

        async fn pin(&self, workspace_id: Uuid) -> Option<Uuid> {
            let probe = self.probe.lock().unwrap().take();
            if let Some(probe) = probe {
                if retry_gate().now_or_never().is_some() {
                    probe.run(self.events.clone()).await;
                } else {
                    let write = tokio::spawn(probe.run(self.events.clone()));
                    self.writes.lock().unwrap().push(write);
                }
            }
            self.live.contains(&workspace_id).then_some(workspace_id)
        }

        async fn capture_pinned(&self, _pane: &Uuid) -> Option<String> {
            Some(self.pane.clone())
        }

        async fn send_pinned(
            &self,
            _pane: &Uuid,
            text: &str,
            commit: impl Future<Output = bool>,
        ) -> Sent {
            if self.send_outcome == Some(Sent::NotStarted) || !commit.await {
                return Sent::NotStarted;
            }
            self.sent.lock().unwrap().push(text.to_string());
            self.events.lock().unwrap().push("send");
            self.send_outcome.unwrap_or(Sent::Delivered)
        }
    }

    impl FakePanes {
        fn sent(&self) -> Vec<String> {
            self.sent.lock().unwrap().clone()
        }

        fn probe(&self, probe: Probe) {
            *self.probe.lock().unwrap() = Some(probe);
        }

        /// Wait for the probe writes, then return the event order.
        async fn events(&self) -> Vec<&'static str> {
            let writes: Vec<_> = self.writes.lock().unwrap().drain(..).collect();
            for write in writes {
                write.await.unwrap();
            }
            self.events.lock().unwrap().clone()
        }
    }

    /// A workspace whose agent stopped on a rate limit at [`stopped`], with one
    /// session row and a live pane that shows the limit. Nobody typed or
    /// attached after the stop.
    struct Fixture {
        db: DBService,
        wid: Uuid,
        session_id: Uuid,
        panes: FakePanes,
    }

    async fn fixture() -> Fixture {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations_for_tests(&pool).await.unwrap();
        let (wid, session_id) = add_stopped_workspace(&pool).await;
        let panes = FakePanes {
            live: vec![wid],
            pane: pane(RATE_LIMIT_STOP),
            last_input: Some(stopped().timestamp() - 60),
            ..Default::default()
        };
        Fixture {
            db: DBService { pool },
            wid,
            session_id,
            panes,
        }
    }

    /// A workspace and session whose agent reported a rate-limit stop.
    async fn add_stopped_workspace(pool: &sqlx::SqlitePool) -> (Uuid, Uuid) {
        let workspace = Workspace::create(
            pool,
            &CreateWorkspace {
                branch: "loop".into(),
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
        report(pool, workspace.id, stop_failure("rate_limit"), 1, stopped()).await;
        (workspace.id, session.id)
    }

    /// Record the agent's hook report as the activity route does.
    async fn report(
        pool: &sqlx::SqlitePool,
        wid: Uuid,
        payload: serde_json::Value,
        seq: i64,
        at: DateTime<Utc>,
    ) {
        WorkspaceCliActivity::record_hook(pool, wid, &payload, seq, at)
            .await
            .unwrap();
    }

    /// A Claude Code hook report of `event` in the fixture's conversation.
    fn hook(event: &str) -> serde_json::Value {
        json!({ "session_id": "agent", "hook_event_name": event })
    }

    /// A `StopFailure` report with the raw `error` reason.
    fn stop_failure(reason: &str) -> serde_json::Value {
        let mut report = hook("StopFailure");
        report["error"] = json!(reason);
        report
    }

    /// The automatic retry detection queues for the fixture's stop, due at [`now`].
    async fn due_retry(f: &Fixture) -> Uuid {
        let interval = chrono::Duration::seconds(LoopAutomation::DEFAULT_RETRY_INTERVAL_SECS);
        schedule_retry(&f.db.pool, &f.panes, f.wid, now() - interval)
            .await
            .unwrap();
        let queued = pending(&f.db, f.wid).await;
        let retry = queued
            .iter()
            .find(|wakeup| wakeup.kind == WakeupKind::RateLimitRetry)
            .expect("detection queues a retry");
        assert_eq!(retry.fire_at, now());
        retry.id
    }

    /// A due manual wake-up for the fixture's workspace.
    async fn due_manual(f: &Fixture) -> ScheduledWakeup {
        ScheduledWakeup::create(
            &f.db.pool,
            f.wid,
            at(2026, 1, 1, 0, 5),
            WakeupKind::Manual,
            Some("Check the build."),
            1,
        )
        .await
        .unwrap()
    }

    async fn turn_off(db: &DBService, wid: Uuid) {
        LoopAutomation::upsert(&db.pool, wid, Some(false), 600, "Continue.", 50)
            .await
            .unwrap();
    }

    async fn retry_pending(db: &DBService, id: Uuid) -> bool {
        let retry = ScheduledWakeup::find_by_id(&db.pool, id).await.unwrap();
        retry.unwrap().fired_at.is_none()
    }

    async fn pending(db: &DBService, wid: Uuid) -> Vec<ScheduledWakeup> {
        ScheduledWakeup::list_for_workspace(&db.pool, wid, false)
            .await
            .unwrap()
    }

    async fn attempts_used(db: &DBService, wid: Uuid) -> i64 {
        let policy = LoopAutomation::get(&db.pool, wid).await.unwrap().unwrap();
        policy.attempts_used
    }

    async fn parked_prompt(db: &DBService, wid: Uuid) -> Option<ParkedCliPrompt> {
        Session::peek_pending_cli_prompt_for_workspace(&db.pool, wid)
            .await
            .unwrap()
    }

    /// Park `prompt` the way builds without prompt sources did.
    async fn park_without_source(db: &DBService, session_id: Uuid, prompt: &str) {
        sqlx::query("UPDATE sessions SET pending_cli_prompt = ? WHERE id = ?")
            .bind(prompt)
            .bind(session_id)
            .execute(&db.pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn due_retry_is_sent_once_to_an_idle_agent() {
        let f = fixture().await;
        let retry = due_retry(&f).await;

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();
        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert_eq!(f.panes.sent(), ["Continue."]);
        assert!(!retry_pending(&f.db, retry).await);
        assert_eq!(attempts_used(&f.db, f.wid).await, 1);
    }

    #[tokio::test]
    async fn detection_queues_a_retry_for_an_idle_agent() {
        let f = fixture().await;

        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();

        let queued = pending(&f.db, f.wid).await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].kind, WakeupKind::RateLimitRetry);
    }

    #[tokio::test]
    async fn archived_workspace_gets_no_automatic_retry() {
        let f = fixture().await;
        let retry = due_retry(&f).await;
        Workspace::set_archived(&f.db.pool, f.wid, true)
            .await
            .unwrap();

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert!(f.panes.sent().is_empty());
        assert!(!retry_pending(&f.db, retry).await);
        assert_eq!(parked_prompt(&f.db, f.wid).await, None);
    }

    #[tokio::test]
    async fn turning_off_cancels_a_retry_whose_pane_exited() {
        let mut f = fixture().await;
        let retry = due_retry(&f).await;
        f.panes.live.clear();

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();
        assert!(retry_pending(&f.db, retry).await);
        assert_eq!(parked_prompt(&f.db, f.wid).await, None);

        // The OFF route deletes the pending wake-ups; no automatic prompt may remain.
        ScheduledWakeup::delete_pending_for_workspace(&f.db.pool, f.wid)
            .await
            .unwrap();
        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();
        assert_eq!(parked_prompt(&f.db, f.wid).await, None);
    }

    #[tokio::test]
    async fn turning_off_during_a_retry_lands_after_its_send() {
        let f = fixture().await;
        due_retry(&f).await;
        f.panes.probe(Probe::TurnOff(f.db.pool.clone(), f.wid));

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert_eq!(f.panes.events().await, ["send", "off"]);
    }

    #[tokio::test]
    async fn archiving_during_a_retry_lands_after_its_send() {
        let f = fixture().await;
        due_retry(&f).await;
        f.panes.probe(Probe::Archive(f.db.pool.clone(), f.wid));

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert_eq!(f.panes.events().await, ["send", "archive"]);
    }

    #[tokio::test]
    async fn archiving_during_detection_queues_no_retry() {
        let f = fixture().await;
        f.panes.probe(Probe::Archive(f.db.pool.clone(), f.wid));

        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();

        assert!(pending(&f.db, f.wid).await.is_empty());
    }

    #[tokio::test]
    async fn turning_off_during_detection_queues_no_retry() {
        let f = fixture().await;
        f.panes.probe(Probe::TurnOff(f.db.pool.clone(), f.wid));

        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();

        assert!(pending(&f.db, f.wid).await.is_empty());
    }

    #[tokio::test]
    async fn one_failing_wakeup_does_not_stop_the_others() {
        let f = fixture().await;
        turn_off(&f.db, f.wid).await;
        // Both retries come due after OFF, so the supervisor drops both.
        let broken = ScheduledWakeup::create(
            &f.db.pool,
            f.wid,
            at(2026, 1, 1, 0, 1),
            WakeupKind::RateLimitRetry,
            None,
            99,
        )
        .await
        .unwrap();
        let healthy = ScheduledWakeup::create(
            &f.db.pool,
            f.wid,
            at(2026, 1, 1, 0, 5),
            WakeupKind::RateLimitRetry,
            None,
            1,
        )
        .await
        .unwrap()
        .id;
        sqlx::query(
            "CREATE TRIGGER broken_wakeup BEFORE UPDATE ON scheduled_wakeups
             WHEN OLD.attempt = 99 BEGIN SELECT RAISE(ABORT, 'broken row'); END",
        )
        .execute(&f.db.pool)
        .await
        .unwrap();

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert!(retry_pending(&f.db, broken.id).await);
        assert!(!retry_pending(&f.db, healthy).await);
    }

    #[tokio::test]
    async fn one_failing_workspace_does_not_stop_detection() {
        let mut f = fixture().await;
        let (other, _) = add_stopped_workspace(&f.db.pool).await;
        f.panes.live = vec![f.wid, other];
        // The first workspace has used two attempts, so its retry is attempt 3.
        for _ in 0..2 {
            LoopAutomation::increment_attempts(&f.db.pool, f.wid)
                .await
                .unwrap();
        }
        sqlx::query(
            "CREATE TRIGGER broken_insert BEFORE INSERT ON scheduled_wakeups
             WHEN NEW.attempt = 3 BEGIN SELECT RAISE(ABORT, 'broken insert'); END",
        )
        .execute(&f.db.pool)
        .await
        .unwrap();

        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();

        assert!(pending(&f.db, f.wid).await.is_empty());
        assert_eq!(pending(&f.db, other).await.len(), 1);
    }

    #[tokio::test]
    async fn manual_wakeup_is_not_blocked_by_a_held_prompt() {
        let f = fixture().await;
        park_without_source(&f.db, f.session_id, "Continue.").await;
        due_manual(&f).await;

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert_eq!(f.panes.sent(), ["Check the build."]);
        let held = parked_prompt(&f.db, f.wid).await.unwrap();
        assert_eq!((held.prompt.as_str(), held.held), ("Continue.", true));
    }

    #[tokio::test]
    async fn a_manual_wakeup_that_cannot_park_stays_pending() {
        let mut f = fixture().await;
        f.panes.live.clear();
        park_without_source(&f.db, f.session_id, "Continue.").await;
        let manual = due_manual(&f).await;

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert!(retry_pending(&f.db, manual.id).await);
        assert_eq!(
            parked_prompt(&f.db, f.wid).await.unwrap().prompt,
            "Continue."
        );
    }

    #[tokio::test]
    async fn a_deleted_manual_wakeup_is_neither_sent_nor_parked() {
        let mut f = fixture().await;
        let cached = due_manual(&f).await;
        ScheduledWakeup::delete(&f.db.pool, cached.id)
            .await
            .unwrap();

        deliver_wakeup(&f.db.pool, &f.panes, &cached, now())
            .await
            .unwrap();
        f.panes.live.clear();
        deliver_wakeup(&f.db.pool, &f.panes, &cached, now())
            .await
            .unwrap();

        assert!(f.panes.sent().is_empty());
        assert_eq!(parked_prompt(&f.db, f.wid).await, None);
    }

    #[tokio::test]
    async fn deleting_a_manual_wakeup_waits_for_its_delivery() {
        let f = fixture().await;
        let manual = due_manual(&f).await;
        f.panes
            .probe(Probe::DeleteWakeup(f.db.pool.clone(), manual.id));

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert_eq!(f.panes.events().await, ["send", "delete"]);
    }

    #[tokio::test]
    async fn no_retry_is_queued_while_the_agent_works() {
        let f = fixture().await;
        report(
            &f.db.pool,
            f.wid,
            hook("UserPromptSubmit"),
            2,
            at(2026, 1, 1, 0, 1),
        )
        .await;

        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();

        assert!(pending(&f.db, f.wid).await.is_empty());
    }

    #[tokio::test]
    async fn no_retry_is_queued_after_input_since_the_stop() {
        let mut f = fixture().await;
        f.panes.last_input = Some(stopped().timestamp() + 5);

        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();

        assert!(pending(&f.db, f.wid).await.is_empty());
    }

    #[tokio::test]
    async fn no_retry_is_queued_without_a_known_input_time() {
        let mut f = fixture().await;
        f.panes.last_input = None;

        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();

        assert!(pending(&f.db, f.wid).await.is_empty());
    }

    #[tokio::test]
    async fn a_limit_quoted_in_ordinary_output_queues_no_retry() {
        let mut f = fixture().await;
        for stop in [
            // Tool output that starts like a usage banner.
            "  ⎿  You've hit your coverage target for this module",
            // A banner quoted inside a message.
            "⏺ The log says: API Error: Server is temporarily limiting requests (not your usage limit)",
        ] {
            f.panes.pane = pane(stop);
            detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();
        }
        // An older limit above a newer message.
        f.panes.pane = pane(&format!("{RATE_LIMIT_STOP}\n⏺ All 12 tests pass."));
        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();

        assert!(pending(&f.db, f.wid).await.is_empty());
    }

    #[tokio::test]
    async fn a_banner_without_its_stop_reason_queues_no_retry() {
        let mut f = fixture().await;
        // A 529 overload stops with a server error, never with a rate limit.
        f.panes.pane = pane(OVERLOAD_STOP);

        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();

        assert!(pending(&f.db, f.wid).await.is_empty());
    }

    #[tokio::test]
    async fn input_after_the_stop_cancels_a_due_retry() {
        let mut f = fixture().await;
        let retry = due_retry(&f).await;
        f.panes.last_input = Some(stopped().timestamp() + 5);

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert!(f.panes.sent().is_empty());
        assert!(!retry_pending(&f.db, retry).await);
    }

    #[tokio::test]
    async fn a_draft_in_the_prompt_box_cancels_a_due_retry() {
        let mut f = fixture().await;
        let retry = due_retry(&f).await;
        f.panes.pane = pane(RATE_LIMIT_STOP).replace("❯ \n", "❯ fix the login\n");

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert!(f.panes.sent().is_empty());
        assert!(!retry_pending(&f.db, retry).await);
    }

    #[tokio::test]
    async fn a_later_stop_cancels_a_retry_from_an_earlier_stop() {
        let f = fixture().await;
        let retry = due_retry(&f).await;
        // The agent resumed and stopped on a new limit after the retry was queued.
        let later = Utc::now() + chrono::Duration::minutes(1);
        report(&f.db.pool, f.wid, stop_failure("rate_limit"), 2, later).await;

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert!(f.panes.sent().is_empty());
        assert!(!retry_pending(&f.db, retry).await);
    }

    #[tokio::test]
    async fn an_overload_retry_needs_a_server_error_stop() {
        let mut f = fixture().await;
        f.panes.pane = pane(OVERLOAD_STOP);
        // Any other API error leaves the 529 message above the box unanswered.
        report(
            &f.db.pool,
            f.wid,
            stop_failure("invalid_request"),
            2,
            stopped(),
        )
        .await;
        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();
        assert!(pending(&f.db, f.wid).await.is_empty());

        report(
            &f.db.pool,
            f.wid,
            stop_failure("server_error"),
            3,
            stopped(),
        )
        .await;
        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();
        let queued = pending(&f.db, f.wid).await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].kind, WakeupKind::OverloadRetry);
    }

    #[tokio::test]
    async fn a_retry_answers_only_the_stop_it_was_queued_for() {
        let f = fixture().await;
        let retry = due_retry(&f).await;
        // Another conversation in the pane stops on its own limit. Its reports
        // carry no time later than the retry's.
        let mut start = hook("SessionStart");
        start["session_id"] = json!("next");
        report(&f.db.pool, f.wid, start, 2, stopped()).await;
        let mut stop = stop_failure("rate_limit");
        stop["session_id"] = json!("next");
        report(&f.db.pool, f.wid, stop, 3, stopped()).await;

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert!(f.panes.sent().is_empty());
        assert!(!retry_pending(&f.db, retry).await);
    }

    #[tokio::test]
    async fn the_idle_notice_after_a_stop_keeps_its_retry() {
        let f = fixture().await;
        due_retry(&f).await;
        // Claude Code reports an idle prompt about a minute after it stops.
        let mut idle = hook("Notification");
        idle["notification_type"] = json!("idle_prompt");
        let later = Utc::now() + chrono::Duration::minutes(1);
        report(&f.db.pool, f.wid, idle, 2, later).await;

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert_eq!(f.panes.sent(), ["Continue."]);
    }

    #[tokio::test]
    async fn a_retry_whose_text_cannot_be_staged_is_never_claimed() {
        let mut f = fixture().await;
        f.panes.send_outcome = Some(Sent::NotStarted);
        let retry = due_retry(&f).await;
        // Nothing may return a claimed retry to pending.
        sqlx::query(
            "CREATE TRIGGER no_unclaim BEFORE UPDATE OF fired_at ON scheduled_wakeups
             WHEN OLD.fired_at IS NOT NULL AND NEW.fired_at IS NULL
             BEGIN SELECT RAISE(ABORT, 'unclaimed'); END",
        )
        .execute(&f.db.pool)
        .await
        .unwrap();

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert!(retry_pending(&f.db, retry).await);
        assert_eq!(attempts_used(&f.db, f.wid).await, 0);
    }

    #[tokio::test]
    async fn a_manual_wakeup_whose_prompt_cannot_be_read_stays_pending() {
        let f = fixture().await;
        let manual = ScheduledWakeup::create(
            &f.db.pool,
            f.wid,
            at(2026, 1, 1, 0, 5),
            WakeupKind::Manual,
            None,
            1,
        )
        .await
        .unwrap();
        // A wake-up without its own prompt sends the policy's prompt.
        sqlx::query("ALTER TABLE loop_automations RENAME TO loop_automations_unreadable")
            .execute(&f.db.pool)
            .await
            .unwrap();

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert!(f.panes.sent().is_empty());
        assert!(retry_pending(&f.db, manual.id).await);
    }

    #[tokio::test]
    async fn a_failed_retry_send_counts_an_attempt_and_is_not_repeated() {
        let mut f = fixture().await;
        f.panes.send_outcome = Some(Sent::Failed);
        let retry = due_retry(&f).await;

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();
        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert_eq!(f.panes.sent().len(), 1);
        assert!(!retry_pending(&f.db, retry).await);
        assert_eq!(attempts_used(&f.db, f.wid).await, 1);
    }

    #[tokio::test]
    async fn a_retry_whose_send_never_started_stays_pending() {
        let mut f = fixture().await;
        f.panes.send_outcome = Some(Sent::NotStarted);
        let retry = due_retry(&f).await;

        deliver_due_wakeups(&f.db, &f.panes, now()).await.unwrap();

        assert!(retry_pending(&f.db, retry).await);
        assert_eq!(attempts_used(&f.db, f.wid).await, 0);
    }

    #[tokio::test]
    async fn failed_retry_sends_stop_at_the_attempt_cap() {
        let mut f = fixture().await;
        f.panes.send_outcome = Some(Sent::Failed);
        LoopAutomation::upsert(&f.db.pool, f.wid, None, 600, "Continue.", 2)
            .await
            .unwrap();

        let mut clock = now();
        for _ in 0..3 {
            detect_and_schedule(&f.db, &f.panes, clock).await.unwrap();
            clock += chrono::Duration::seconds(601);
            deliver_due_wakeups(&f.db, &f.panes, clock).await.unwrap();
        }

        assert_eq!(f.panes.sent().len(), 2);
        assert_eq!(attempts_used(&f.db, f.wid).await, 2);
    }

    #[tokio::test]
    async fn an_out_of_range_interval_queues_nothing() {
        let f = fixture().await;
        LoopAutomation::upsert(&f.db.pool, f.wid, None, i64::MAX, "Continue.", 50)
            .await
            .unwrap();

        detect_and_schedule(&f.db, &f.panes, now()).await.unwrap();

        assert!(pending(&f.db, f.wid).await.is_empty());
    }

    /// A fixed UTC offset for the `default_tz` slot — keeps banner-parsing tests
    /// deterministic regardless of the host's actual local zone.
    fn utc() -> FixedOffset {
        FixedOffset::east_opt(0).unwrap()
    }

    /// The limit a pane whose newest message is `stop` waits on, read in a
    /// deterministic (UTC) default zone.
    fn detect(stop: &str, now: DateTime<Utc>) -> Option<LimitSignal> {
        waiting_limit(&pane(stop), now, utc())
    }

    /// `parse_reset_at` with a deterministic (UTC) default zone.
    fn reset_at(text: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        parse_reset_at(text, now, utc())
    }

    #[test]
    fn manual_wakeup_stays_pending_until_it_parks() {
        // Transient DB error, or a prompt already parked: keep the user's prompt.
        assert!(wakeup_stays_pending(&ReparkOutcome::Failed));
        assert!(wakeup_stays_pending(&ReparkOutcome::AlreadyParked));
        // Parked / no-session are final.
        assert!(!wakeup_stays_pending(&ReparkOutcome::Parked));
        assert!(!wakeup_stays_pending(&ReparkOutcome::NoSession));
    }

    #[test]
    fn claude_code_limit_stops_are_classified() {
        // Claude Code 2.1.334 texts, behind the glyphs its TUI draws.
        let now = at(2026, 6, 30, 9, 0);
        for (line, expected) in [
            (
                "  ⎿  API Error: Server is temporarily limiting requests (not your usage limit) · Rate limited",
                LimitSignal::RateLimited,
            ),
            (
                "  ⎿  API Error: Request rejected (429) · this may be a temporary capacity issue.",
                LimitSignal::RateLimited,
            ),
            (
                "⏺ API Error: Repeated 529 Overloaded errors. The API is at capacity — this is usually temporary. Try again in a moment.",
                LimitSignal::Overloaded,
            ),
        ] {
            assert_eq!(detect(line, now), Some(expected), "{line}");
        }
        assert!(matches!(
            detect("  ⎿  You've hit your weekly limit · resets 3pm", now),
            Some(LimitSignal::UsageLimited { .. })
        ));
    }

    #[test]
    fn limit_words_in_ordinary_output_are_not_a_limit() {
        let now = at(2026, 6, 30, 9, 0);
        for stop in [
            "  ⎿  · Rate limited, retrying",
            "⏺ the API rate limited us twice",
            "  ⎿  $ grep 'API Error: Server is temporarily limiting requests' log.txt",
            "> You've hit your session limit · resets 3pm",
            "You've hit your session limit · resets 3pm",
            "⏺ We should raise the usage limit in config.",
            "  ⎿  You've hit your session limits test",
            "  ⎿  API Error: Request rejected (429x)",
            "  ⎿  API Error: 529 Overloaded",
        ] {
            assert_eq!(detect(stop, now), None, "{stop}");
        }
    }

    #[test]
    fn billing_and_mode_limits_are_not_usage_windows() {
        let now = at(2026, 6, 30, 9, 0);
        for stop in [
            "  ⎿  You've hit your monthly spend limit",
            "  ⎿  You've hit your fast limit · resets in 5m",
            "  ⎿  You've reached your usage limit.",
        ] {
            assert_eq!(detect(stop, now), None, "{stop}");
        }
    }

    #[test]
    fn only_an_empty_prompt_box_waits() {
        let now = at(2026, 6, 30, 9, 0);
        let stop = pane(RATE_LIMIT_STOP);
        let ascii = stop.replace("❯ ", "> ");
        assert_eq!(
            waiting_limit(&ascii, now, utc()),
            Some(LimitSignal::RateLimited)
        );

        let draft = stop.replace("❯ \n", "❯ fix the login\n");
        let second_line = stop.replace("❯ \n", "❯ \n  and the tests\n");
        let no_box = format!("⏺ Running the suite.\n{RATE_LIMIT_STOP}\n");
        for text in [draft, second_line, no_box, String::new()] {
            assert_eq!(waiting_limit(&text, now, utc()), None, "{text}");
        }
    }

    #[test]
    fn a_wrapped_usage_banner_keeps_its_reset_time() {
        let now = at(2026, 6, 30, 9, 0);
        let stop = "  ⎿  You've hit your session limit · resets\n     3:10pm (UTC)";
        assert_eq!(
            detect(stop, now),
            Some(LimitSignal::UsageLimited {
                reset_at: Some(at(2026, 6, 30, 15, 10))
            })
        );
    }

    #[test]
    fn parses_12h_reset_time() {
        // now 09:00 UTC, "resets at 3:45pm" -> today 15:45 (raw; buffer + any
        // day-roll are the scheduler's job, not this parser's).
        let now = at(2026, 6, 30, 9, 0);
        let got = reset_at("Your limit will reset at 3:45pm", now).unwrap();
        assert_eq!(got, at(2026, 6, 30, 15, 45));
    }

    #[test]
    fn parses_24h_reset_time() {
        let now = at(2026, 6, 30, 9, 0);
        let got = reset_at("limit will reset at 23:00", now).unwrap();
        assert_eq!(got, at(2026, 6, 30, 23, 0));
    }

    #[test]
    fn parse_reset_at_returns_todays_clock_even_when_past() {
        // now 16:00, "resets 3pm" -> today 15:00 (already past). The parser does
        // NOT roll to tomorrow; usage_wake_at owns that decision.
        let now = at(2026, 6, 30, 16, 0);
        let got = reset_at("resets 3pm", now).unwrap();
        assert_eq!(got, at(2026, 6, 30, 15, 0));
    }

    #[test]
    fn usage_limit_without_a_time_has_no_reset() {
        let now = at(2026, 6, 30, 9, 0);
        match detect("  ⎿  You've hit your weekly limit", now) {
            Some(LimitSignal::UsageLimited { reset_at }) => assert!(reset_at.is_none()),
            other => panic!("expected usage limit, got {other:?}"),
        }
    }

    #[test]
    fn parse_clock_handles_noon_and_midnight() {
        let hm = |s| parse_clock_after(s).map(|(h, m, _)| (h, m));
        assert_eq!(hm("at 12am"), Some((0, 0)));
        assert_eq!(hm("at 12pm"), Some((12, 0)));
        assert_eq!(hm("at 12:30pm"), Some((12, 30)));
    }

    #[test]
    fn session_limit_banner_is_classified_as_usage_with_reset() {
        // The exact Claude Code banner, reset time stated in UTC.
        let now = at(2026, 6, 30, 9, 0);
        let banner = "  ⎿  You've hit your session limit · resets 3:10pm (UTC)";
        match detect(banner, now) {
            Some(LimitSignal::UsageLimited { reset_at }) => {
                assert_eq!(reset_at, Some(at(2026, 6, 30, 15, 10)));
            }
            other => panic!("expected session/usage limit, got {other:?}"),
        }
    }

    #[test]
    fn usage_limit_wins_over_a_stale_overloaded_line() {
        // A pane showing a lingering 529 line ABOVE a current session-limit banner
        // must classify as the usage window (wake once at reset), not as a
        // transient overload (which would hammer the capped agent every 4 min).
        let now = at(2026, 6, 30, 9, 0);
        let stop = "  ⎿  API Error: Repeated 529 Overloaded errors.\n⏺ Retrying.\n  ⎿  You've hit your session limit · resets 3:10pm (UTC)";
        match detect(stop, now) {
            Some(LimitSignal::UsageLimited { reset_at }) => {
                assert_eq!(reset_at, Some(at(2026, 6, 30, 15, 10)));
            }
            other => panic!("expected usage limit to win, got {other:?}"),
        }
    }

    #[test]
    fn tightened_matchers_reject_casual_mentions() {
        let now = at(2026, 6, 30, 9, 0);
        // "overloaded" without the 529 code is ordinary output, not a provider error.
        assert_eq!(detect("⏺ the worker pool looks overloaded", now), None);
        // A bare "session limit" mention (e.g. discussing the feature) is not a cap.
        assert_eq!(
            detect("⏺ TODO: document the session limit behavior", now),
            None
        );
        // 529 and overloaded on DIFFERENT lines is not the provider banner.
        assert_eq!(
            detect(
                "⏺ saw error 529 earlier\n  the queue looked overloaded",
                now
            ),
            None
        );
    }

    #[test]
    fn reset_time_with_explicit_offset_converts_to_utc() {
        let now = at(2026, 6, 30, 9, 0);
        // 3:10pm in UTC-5 == 20:10 UTC.
        assert_eq!(
            reset_at("resets 3:10pm (UTC-5)", now),
            Some(at(2026, 6, 30, 20, 10))
        );
        // 20:00 in UTC+05:30 == 14:30 UTC.
        assert_eq!(
            reset_at("limit will reset at 20:00 (UTC+05:30)", now),
            Some(at(2026, 6, 30, 14, 30))
        );
    }

    #[test]
    fn dotted_meridiem_keeps_explicit_offset() {
        // "3:00 p.m." must not swallow/block the trailing "(UTC+2)".
        let now = at(2026, 6, 30, 9, 0);
        // 15:00 in UTC+2 == 13:00 UTC.
        assert_eq!(
            reset_at("limit will reset at 3:00 p.m. (UTC+2)", now),
            Some(at(2026, 6, 30, 13, 0))
        );
    }

    #[test]
    fn bare_time_uses_the_default_timezone() {
        // No explicit zone → interpret in default_tz (the host's local zone in
        // production). 3:10pm in UTC-7 == 22:10 UTC.
        let now = at(2026, 6, 30, 9, 0);
        let pdt = FixedOffset::east_opt(-7 * 3600).unwrap();
        assert_eq!(
            parse_reset_at("resets 3:10pm", now, pdt),
            Some(at(2026, 6, 30, 22, 10))
        );
    }

    #[test]
    fn utc_label_matches_bare_utc_interpretation() {
        // With a UTC default, a bare time and an explicit "(UTC)" agree.
        let now = at(2026, 6, 30, 9, 0);
        let labeled = reset_at("resets 3:10pm (UTC)", now).unwrap();
        let bare = reset_at("resets 3:10pm", now).unwrap();
        assert_eq!(labeled, bare);
        assert_eq!(labeled, at(2026, 6, 30, 15, 10));
    }

    #[test]
    fn usage_wake_at_applies_buffer_and_rolls_only_when_elapsed() {
        let buffer = chrono::Duration::seconds(USAGE_POST_RESET_BUFFER_SECS);
        let reset = at(2026, 6, 30, 15, 10);
        // Reset ahead of now → wake reset+buffer today.
        assert_eq!(
            usage_wake_at(Some(reset), at(2026, 6, 30, 9, 0)),
            reset + buffer
        );
        // Reset a minute ago but within the buffer → still today (NOT tomorrow).
        assert_eq!(
            usage_wake_at(Some(reset), at(2026, 6, 30, 15, 12)),
            reset + buffer
        );
        // Reset elapsed beyond the buffer → assume next same-clock reset tomorrow.
        assert_eq!(
            usage_wake_at(Some(reset), at(2026, 6, 30, 15, 30)),
            reset + buffer + chrono::Duration::days(1)
        );
        // No parsed time → coarse backoff from now.
        assert_eq!(
            usage_wake_at(None, at(2026, 6, 30, 9, 0)),
            at(2026, 6, 30, 9, 0) + chrono::Duration::seconds(USAGE_BACKOFF_SECS)
        );
    }

    #[test]
    fn signal_maps_to_expected_wakeup_kind() {
        assert_eq!(
            LimitSignal::RateLimited.wakeup_kind(),
            WakeupKind::RateLimitRetry
        );
        assert_eq!(
            LimitSignal::Overloaded.wakeup_kind(),
            WakeupKind::OverloadRetry
        );
        assert_eq!(
            LimitSignal::UsageLimited { reset_at: None }.wakeup_kind(),
            WakeupKind::UsageLimitWake
        );
    }

    #[test]
    fn parses_signed_offsets() {
        assert_eq!(parse_tz_offset_secs("(utc)"), Some(0));
        assert_eq!(parse_tz_offset_secs(" utc"), Some(0));
        assert_eq!(parse_tz_offset_secs("gmt"), Some(0));
        assert_eq!(parse_tz_offset_secs("z"), Some(0));
        assert_eq!(parse_tz_offset_secs("(utc+2)"), Some(2 * 3600));
        assert_eq!(
            parse_tz_offset_secs("(utc-05:30)"),
            Some(-(5 * 3600 + 30 * 60))
        );
        assert_eq!(parse_tz_offset_secs("+0800"), Some(8 * 3600));
        assert_eq!(parse_tz_offset_secs(" reset soon"), None);
        assert_eq!(parse_tz_offset_secs(""), None);
        // A malformed offset on UTC/GMT is rejected (→ caller's default zone),
        // not silently collapsed to UTC.
        assert_eq!(parse_tz_offset_secs("(utc+99)"), None);
        assert_eq!(parse_tz_offset_secs("(utcx)"), None);
    }

    #[test]
    fn parses_bare_hhmm_offset_minutes() {
        // "HHMM" form with non-zero minutes must not be truncated to the hour.
        assert_eq!(parse_tz_offset_secs("+0530"), Some(5 * 3600 + 30 * 60));
        assert_eq!(
            parse_tz_offset_secs("(utc-0830)"),
            Some(-(8 * 3600 + 30 * 60))
        );
    }

    #[test]
    fn parse_clock_after_is_utf8_boundary_safe() {
        // Multi-byte chars (middot, em dash, accented letter) around the clock
        // must never slice on a non-char boundary.
        let hm = |s| parse_clock_after(s).map(|(h, m, _)| (h, m));
        assert_eq!(hm("reset · 3:10pm"), Some((15, 10)));
        assert_eq!(hm("reset — 9am"), Some((9, 0)));
        assert_eq!(hm("résets 23:00"), Some((23, 0)));
        // Full pipeline on the real banner (leading apostrophe + middot).
        let now = at(2026, 6, 30, 9, 0);
        assert_eq!(
            reset_at("You've hit your session limit · resets 3:10pm (UTC)", now),
            Some(at(2026, 6, 30, 15, 10))
        );
    }
}
