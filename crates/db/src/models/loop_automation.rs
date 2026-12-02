//! Agentic-loop automation persistence.
//!
//! Two entities keep a workspace's CLI agent going when a chat stops for a
//! non-completion reason:
//! - [`LoopAutomation`] — the per-workspace policy (default ON).
//! - [`ScheduledWakeup`] — a pending/delivered re-prompt at a specific time,
//!   created by the supervisor on detecting a limit banner, or by the user
//!   ("ping at 05:00 UTC").

use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};
use ts_rs::TS;
use uuid::Uuid;

/// Serializes the writes that cancel wake-ups (OFF, archive, wake-up deletion)
/// with the supervisor's last check and the send, park or insert after it, so
/// no such write can land between that check and its action.
pub async fn retry_gate() -> futures::lock::MutexGuard<'static, ()> {
    static GATE: LazyLock<futures::lock::Mutex<()>> = LazyLock::new(Default::default);
    GATE.lock().await
}

/// Why a wake-up was scheduled. Stored as a snake_case string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum WakeupKind {
    /// Transient "Server is temporarily limiting requests · Rate limited" — a
    /// short backoff retry (every `retry_interval_secs`).
    RateLimitRetry,
    /// Anthropic "API Error: 529 Overloaded" — a transient server-side error;
    /// retry a few minutes out (distinct from `RateLimitRetry` so the two
    /// dedupe and back off independently).
    OverloadRetry,
    /// A usage- or session-window limit ("usage limit reached", "You've hit
    /// your session limit · resets 3:10pm") — wake shortly after the reset time.
    UsageLimitWake,
    /// User-scheduled ("ping at 05:00 UTC", next-day).
    Manual,
    /// A kind this build doesn't recognize — e.g. a row written by a newer
    /// version and read back after a rollback. Deliberately distinct from
    /// `Manual` (which delivers unconditionally): an `Unknown` wake-up matches
    /// no live limit signal, so the supervisor skips it rather than firing a
    /// spurious prompt. Never produced by this build's own scheduling.
    Unknown,
}

impl WakeupKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            WakeupKind::RateLimitRetry => "rate_limit_retry",
            WakeupKind::OverloadRetry => "overload_retry",
            WakeupKind::UsageLimitWake => "usage_limit_wake",
            WakeupKind::Manual => "manual",
            WakeupKind::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "rate_limit_retry" => WakeupKind::RateLimitRetry,
            "overload_retry" => WakeupKind::OverloadRetry,
            "usage_limit_wake" => WakeupKind::UsageLimitWake,
            "manual" => WakeupKind::Manual,
            _ => WakeupKind::Unknown,
        }
    }
}

/// Per-workspace loop-automation policy. A missing row uses the default ON policy.
#[derive(Debug, Clone, FromRow, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct LoopAutomation {
    pub workspace_id: Uuid,
    pub enabled: bool,
    pub retry_interval_secs: i64,
    pub continuation_prompt: String,
    pub max_attempts: i64,
    pub attempts_used: i64,
    #[ts(type = "string")]
    pub updated_at: DateTime<Utc>,
    /// Archived workspaces get no automatic retries.
    #[serde(skip)]
    #[ts(skip)]
    pub workspace_archived: bool,
}

impl LoopAutomation {
    pub const DEFAULT_RETRY_INTERVAL_SECS: i64 = 600;
    pub const DEFAULT_MAX_ATTEMPTS: i64 = 50;
    pub const DEFAULT_CONTINUATION: &str = "Continue.";

    /// The effective policy, or `None` if the workspace does not exist.
    pub async fn get(pool: &SqlitePool, workspace_id: Uuid) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as(
            "SELECT w.id AS workspace_id,
                    COALESCE(p.enabled, 1) AS enabled,
                    COALESCE(p.retry_interval_secs, ?2) AS retry_interval_secs,
                    COALESCE(p.continuation_prompt, ?3) AS continuation_prompt,
                    COALESCE(p.max_attempts, ?4) AS max_attempts,
                    COALESCE(p.attempts_used, 0) AS attempts_used,
                    COALESCE(p.updated_at, w.created_at) AS updated_at,
                    w.archived AS workspace_archived
             FROM workspaces w
             LEFT JOIN loop_automations p ON p.workspace_id = w.id
             WHERE w.id = ?1",
        )
        .bind(workspace_id)
        .bind(Self::DEFAULT_RETRY_INTERVAL_SECS)
        .bind(Self::DEFAULT_CONTINUATION)
        .bind(Self::DEFAULT_MAX_ATTEMPTS)
        .fetch_optional(pool)
        .await
    }

    /// Create or replace a workspace's policy. Editing the settings re-arms the
    /// loop (attempts_used reset to 0). `enabled: None` keeps the stored switch
    /// (ON for a new row), so a settings save never overwrites the toggle.
    /// `Some(false)` also drops every pending wake-up.
    pub async fn upsert(
        pool: &SqlitePool,
        workspace_id: Uuid,
        enabled: Option<bool>,
        retry_interval_secs: i64,
        continuation_prompt: &str,
        max_attempts: i64,
    ) -> Result<Self, sqlx::Error> {
        let _gate = retry_gate().await;
        let enabled_i = enabled.map(i64::from);
        sqlx::query!(
            r#"INSERT INTO loop_automations
                 (workspace_id, enabled, retry_interval_secs, continuation_prompt,
                  max_attempts, attempts_used, updated_at)
               VALUES ($1, COALESCE($2, 1), $3, $4, $5, 0, datetime('now', 'subsec'))
               ON CONFLICT(workspace_id) DO UPDATE SET
                 enabled = COALESCE($2, loop_automations.enabled),
                 retry_interval_secs = excluded.retry_interval_secs,
                 continuation_prompt = excluded.continuation_prompt,
                 max_attempts = excluded.max_attempts,
                 attempts_used = 0,
                 updated_at = excluded.updated_at"#,
            workspace_id,
            enabled_i,
            retry_interval_secs,
            continuation_prompt,
            max_attempts
        )
        .execute(pool)
        .await?;
        if enabled == Some(false) {
            ScheduledWakeup::delete_pending_for_workspace(pool, workspace_id).await?;
        }

        // A workspace deleted since the write has no policy to return.
        Self::get(pool, workspace_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    /// Whether the attempt cap has been reached (0 = uncapped).
    pub fn cap_reached(&self) -> bool {
        self.max_attempts > 0 && self.attempts_used >= self.max_attempts
    }

    /// Whether the loop may send an automatic retry: the policy is ON, under
    /// its attempt cap, and the workspace is not archived.
    pub fn retries_allowed(&self) -> bool {
        self.enabled && !self.cap_reached() && !self.workspace_archived
    }

    /// Record one automatic re-prompt send, delivered or not; returns the new count.
    pub async fn increment_attempts<'e>(
        db: impl sqlx::SqliteExecutor<'e>,
        workspace_id: Uuid,
    ) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(
            "INSERT INTO loop_automations
                 (workspace_id, enabled, retry_interval_secs, continuation_prompt,
                  max_attempts, attempts_used)
             VALUES (?1, 1, ?2, ?3, ?4, 1)
             ON CONFLICT(workspace_id) DO UPDATE SET
                 attempts_used = loop_automations.attempts_used + 1,
                 updated_at = datetime('now', 'subsec')
             RETURNING attempts_used",
        )
        .bind(workspace_id)
        .bind(Self::DEFAULT_RETRY_INTERVAL_SECS)
        .bind(Self::DEFAULT_CONTINUATION)
        .bind(Self::DEFAULT_MAX_ATTEMPTS)
        .fetch_one(db)
        .await
    }
}

/// The provider stop an automatic retry answers: the stamp of the agent's
/// `StopFailure` report, its conversation and the report's raw reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeupStop {
    pub seq: i64,
    pub session_id: String,
    pub reason: String,
}

/// A pending or delivered re-prompt for a workspace's CLI agent.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ScheduledWakeup {
    pub id: Uuid,
    pub workspace_id: Uuid,
    #[ts(type = "string")]
    pub fire_at: DateTime<Utc>,
    pub kind: WakeupKind,
    pub prompt: Option<String>,
    pub attempt: i64,
    #[ts(type = "string | null")]
    pub fired_at: Option<DateTime<Utc>>,
    #[ts(type = "string")]
    pub created_at: DateTime<Utc>,
}

impl ScheduledWakeup {
    /// A wake-up that answers no stop. The supervisor never sends such a row
    /// as an automatic retry.
    pub async fn create(
        pool: &SqlitePool,
        workspace_id: Uuid,
        fire_at: DateTime<Utc>,
        kind: WakeupKind,
        prompt: Option<&str>,
        attempt: i64,
    ) -> Result<Self, sqlx::Error> {
        Self::insert(pool, workspace_id, fire_at, kind, prompt, attempt, None).await
    }

    /// An automatic retry that answers `stop`.
    pub async fn create_retry(
        pool: &SqlitePool,
        workspace_id: Uuid,
        fire_at: DateTime<Utc>,
        kind: WakeupKind,
        attempt: i64,
        stop: &WakeupStop,
    ) -> Result<Self, sqlx::Error> {
        Self::insert(pool, workspace_id, fire_at, kind, None, attempt, Some(stop)).await
    }

    async fn insert(
        pool: &SqlitePool,
        workspace_id: Uuid,
        fire_at: DateTime<Utc>,
        kind: WakeupKind,
        prompt: Option<&str>,
        attempt: i64,
        stop: Option<&WakeupStop>,
    ) -> Result<Self, sqlx::Error> {
        let id = Uuid::new_v4();
        let kind_s = kind.as_str();
        let stop_seq = stop.map(|stop| stop.seq);
        let stop_session_id = stop.map(|stop| stop.session_id.as_str());
        let stop_reason = stop.map(|stop| stop.reason.as_str());
        // RETURNING, not a second read: OFF can delete the row right after insert.
        let r = sqlx::query!(
            r#"INSERT INTO scheduled_wakeups
                 (id, workspace_id, fire_at, kind, prompt, attempt, created_at,
                  stop_seq, stop_session_id, stop_reason)
               VALUES ($1, $2, $3, $4, $5, $6, datetime('now', 'subsec'), $7, $8, $9)
               RETURNING
                 id as "id!: Uuid",
                 workspace_id as "workspace_id!: Uuid",
                 fire_at as "fire_at!: DateTime<Utc>",
                 kind as "kind!: String",
                 prompt as "prompt?: String",
                 attempt as "attempt!: i64",
                 fired_at as "fired_at?: DateTime<Utc>",
                 created_at as "created_at!: DateTime<Utc>""#,
            id,
            workspace_id,
            fire_at,
            kind_s,
            prompt,
            attempt,
            stop_seq,
            stop_session_id,
            stop_reason
        )
        .fetch_one(pool)
        .await?;
        Ok(Self {
            id: r.id,
            workspace_id: r.workspace_id,
            fire_at: r.fire_at,
            kind: WakeupKind::parse(&r.kind),
            prompt: r.prompt,
            attempt: r.attempt,
            fired_at: r.fired_at,
            created_at: r.created_at,
        })
    }

    pub async fn find_by_id(pool: &SqlitePool, id: Uuid) -> Result<Option<Self>, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT
                 id as "id!: Uuid",
                 workspace_id as "workspace_id!: Uuid",
                 fire_at as "fire_at!: DateTime<Utc>",
                 kind,
                 prompt,
                 attempt,
                 fired_at as "fired_at?: DateTime<Utc>",
                 created_at as "created_at!: DateTime<Utc>"
               FROM scheduled_wakeups WHERE id = $1"#,
            id
        )
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|r| Self {
            id: r.id,
            workspace_id: r.workspace_id,
            fire_at: r.fire_at,
            kind: WakeupKind::parse(&r.kind),
            prompt: r.prompt,
            attempt: r.attempt,
            fired_at: r.fired_at,
            created_at: r.created_at,
        }))
    }

    /// The stop an automatic retry answers, if it names one.
    pub async fn stop(pool: &SqlitePool, id: Uuid) -> Result<Option<WakeupStop>, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT stop_seq, stop_session_id, stop_reason
               FROM scheduled_wakeups WHERE id = $1"#,
            id
        )
        .fetch_optional(pool)
        .await?;
        Ok(row.and_then(|r| {
            Some(WakeupStop {
                seq: r.stop_seq?,
                session_id: r.stop_session_id?,
                reason: r.stop_reason?,
            })
        }))
    }

    /// Pending wake-ups whose fire time is at or before `now` (the supervisor's
    /// deliver set), compared to the subsecond.
    pub async fn list_due(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Vec<Self>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT
                 id as "id!: Uuid",
                 workspace_id as "workspace_id!: Uuid",
                 fire_at as "fire_at!: DateTime<Utc>",
                 kind,
                 prompt,
                 attempt,
                 fired_at as "fired_at?: DateTime<Utc>",
                 created_at as "created_at!: DateTime<Utc>"
               FROM scheduled_wakeups
               WHERE fired_at IS NULL AND unixepoch(fire_at, 'subsec') <= unixepoch($1, 'subsec')
               ORDER BY fire_at ASC"#,
            now
        )
        .fetch_all(pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| Self {
                id: r.id,
                workspace_id: r.workspace_id,
                fire_at: r.fire_at,
                kind: WakeupKind::parse(&r.kind),
                prompt: r.prompt,
                attempt: r.attempt,
                fired_at: r.fired_at,
                created_at: r.created_at,
            })
            .collect())
    }

    /// Whether a pending wake-up of this kind already exists (scheduling dedupe).
    pub async fn has_pending(
        pool: &SqlitePool,
        workspace_id: Uuid,
        kind: WakeupKind,
    ) -> Result<bool, sqlx::Error> {
        let kind_s = kind.as_str();
        let row = sqlx::query!(
            r#"SELECT COUNT(*) as "count!: i64"
               FROM scheduled_wakeups
               WHERE workspace_id = $1 AND kind = $2 AND fired_at IS NULL"#,
            workspace_id,
            kind_s
        )
        .fetch_one(pool)
        .await?;
        Ok(row.count > 0)
    }

    /// Wake-ups for a workspace (for the UI / status). Pending first.
    pub async fn list_for_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
        include_fired: bool,
    ) -> Result<Vec<Self>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT
                 id as "id!: Uuid",
                 workspace_id as "workspace_id!: Uuid",
                 fire_at as "fire_at!: DateTime<Utc>",
                 kind,
                 prompt,
                 attempt,
                 fired_at as "fired_at?: DateTime<Utc>",
                 created_at as "created_at!: DateTime<Utc>"
               FROM scheduled_wakeups
               WHERE workspace_id = $1 AND ($2 OR fired_at IS NULL)
               ORDER BY fired_at IS NOT NULL, fire_at ASC"#,
            workspace_id,
            include_fired
        )
        .fetch_all(pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| Self {
                id: r.id,
                workspace_id: r.workspace_id,
                fire_at: r.fire_at,
                kind: WakeupKind::parse(&r.kind),
                prompt: r.prompt,
                attempt: r.attempt,
                fired_at: r.fired_at,
                created_at: r.created_at,
            })
            .collect())
    }

    /// Mark a pending wake-up fired. `false` when it was already fired or
    /// deleted, so a caller that sends only after `true` sends at most once.
    pub async fn mark_fired(pool: &SqlitePool, id: Uuid) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE scheduled_wakeups SET fired_at = datetime('now', 'subsec')
               WHERE id = $1 AND fired_at IS NULL"#,
            id
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Claim a pending automatic retry and count its attempt in one
    /// transaction. `false` when the retry was already fired or deleted.
    pub async fn claim_retry(
        pool: &SqlitePool,
        id: Uuid,
        workspace_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let claimed = sqlx::query!(
            r#"UPDATE scheduled_wakeups SET fired_at = datetime('now', 'subsec')
               WHERE id = $1 AND fired_at IS NULL"#,
            id
        )
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if claimed {
            LoopAutomation::increment_attempts(&mut *tx, workspace_id).await?;
        }
        tx.commit().await?;
        Ok(claimed)
    }

    /// Return a claimed wake-up to pending, for a delivery that could neither
    /// send nor park it.
    pub async fn release(pool: &SqlitePool, id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"UPDATE scheduled_wakeups SET fired_at = NULL
               WHERE id = $1 AND fired_at IS NOT NULL"#,
            id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Delete a wake-up. It waits for an in-flight delivery, so a delivery
    /// never sends or parks a wake-up the user deleted.
    pub async fn delete(pool: &SqlitePool, id: Uuid) -> Result<(), sqlx::Error> {
        let _gate = retry_gate().await;
        sqlx::query!(r#"DELETE FROM scheduled_wakeups WHERE id = $1"#, id)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// Drop all pending wake-ups for a workspace (e.g. when the loop is disabled).
    pub async fn delete_pending_for_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"DELETE FROM scheduled_wakeups WHERE workspace_id = $1 AND fired_at IS NULL"#,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::models::workspace::{CreateWorkspace, Workspace};

    async fn workspace() -> (SqlitePool, Uuid) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::run_migrations_for_tests(&pool).await.unwrap();
        let id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "test".into(),
                name: None,
            },
            id,
        )
        .await
        .unwrap();
        (pool, id)
    }

    #[tokio::test]
    async fn create_returns_a_wakeup_deleted_right_after_insert() {
        let (pool, id) = workspace().await;
        // OFF can delete a new retry before its creator reads it back.
        sqlx::query(
            "CREATE TRIGGER drop_new_wakeup AFTER INSERT ON scheduled_wakeups
             BEGIN DELETE FROM scheduled_wakeups WHERE id = NEW.id; END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let wakeup =
            ScheduledWakeup::create(&pool, id, Utc::now(), WakeupKind::RateLimitRetry, None, 1)
                .await
                .unwrap();

        assert_eq!(wakeup.workspace_id, id);
        assert_eq!(wakeup.kind, WakeupKind::RateLimitRetry);
        assert!(wakeup.fired_at.is_none());
    }

    async fn attempts_used(pool: &SqlitePool, id: Uuid) -> i64 {
        LoopAutomation::get(pool, id)
            .await
            .unwrap()
            .unwrap()
            .attempts_used
    }

    #[tokio::test]
    async fn a_retry_claim_counts_its_attempt_once() {
        let (pool, id) = workspace().await;
        let retry =
            ScheduledWakeup::create(&pool, id, Utc::now(), WakeupKind::RateLimitRetry, None, 1)
                .await
                .unwrap();

        assert!(
            ScheduledWakeup::claim_retry(&pool, retry.id, id)
                .await
                .unwrap()
        );
        assert!(
            !ScheduledWakeup::claim_retry(&pool, retry.id, id)
                .await
                .unwrap()
        );

        assert_eq!(attempts_used(&pool, id).await, 1);
        let claimed = ScheduledWakeup::find_by_id(&pool, retry.id).await.unwrap();
        assert!(claimed.unwrap().fired_at.is_some());
    }

    #[tokio::test]
    async fn a_claim_that_cannot_count_its_attempt_stays_pending() {
        let (pool, id) = workspace().await;
        let retry =
            ScheduledWakeup::create(&pool, id, Utc::now(), WakeupKind::RateLimitRetry, None, 1)
                .await
                .unwrap();
        sqlx::query(
            "CREATE TRIGGER broken_count BEFORE INSERT ON loop_automations
             BEGIN SELECT RAISE(ABORT, 'broken count'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            ScheduledWakeup::claim_retry(&pool, retry.id, id)
                .await
                .is_err()
        );

        let retry = ScheduledWakeup::find_by_id(&pool, retry.id).await.unwrap();
        assert!(retry.unwrap().fired_at.is_none());
    }

    #[tokio::test]
    async fn due_wakeups_follow_the_given_clock() {
        let (pool, id) = workspace().await;
        let fire_at = Utc.with_ymd_and_hms(2026, 1, 1, 0, 5, 0).unwrap();
        ScheduledWakeup::create(&pool, id, fire_at, WakeupKind::Manual, None, 1)
            .await
            .unwrap();

        let before = fire_at - chrono::Duration::seconds(1);
        assert!(
            ScheduledWakeup::list_due(&pool, before)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            ScheduledWakeup::list_due(&pool, fire_at)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_wakeup_due_later_in_the_same_second_is_not_due_yet() {
        let (pool, id) = workspace().await;
        let second = Utc.with_ymd_and_hms(2026, 1, 1, 0, 5, 0).unwrap();
        let fire_at = second + chrono::Duration::milliseconds(900);
        ScheduledWakeup::create(&pool, id, fire_at, WakeupKind::Manual, None, 1)
            .await
            .unwrap();

        let early = second + chrono::Duration::milliseconds(100);
        assert!(
            ScheduledWakeup::list_due(&pool, early)
                .await
                .unwrap()
                .is_empty()
        );
        let late = fire_at + chrono::Duration::milliseconds(1);
        assert_eq!(
            ScheduledWakeup::list_due(&pool, late).await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn unset_loop_policy_is_enabled_until_explicitly_disabled() {
        let (pool, id) = workspace().await;

        let policy = LoopAutomation::get(&pool, id)
            .await
            .unwrap()
            .expect("an unset workspace must have an effective policy");
        assert!(policy.enabled);
        assert_eq!(policy.attempts_used, 0);
        let stored_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM loop_automations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored_rows, 0);

        LoopAutomation::increment_attempts(&pool, id).await.unwrap();
        let policy = LoopAutomation::get(&pool, id).await.unwrap().unwrap();
        assert!(policy.enabled);
        assert_eq!(policy.attempts_used, 1);

        LoopAutomation::upsert(&pool, id, Some(false), 600, "Continue.", 50)
            .await
            .unwrap();
        let policy = LoopAutomation::get(&pool, id).await.unwrap().unwrap();
        assert!(!policy.enabled);
    }

    #[test]
    fn wakeup_kind_parse_roundtrips_known_variants() {
        for kind in [
            WakeupKind::RateLimitRetry,
            WakeupKind::OverloadRetry,
            WakeupKind::UsageLimitWake,
            WakeupKind::Manual,
        ] {
            assert_eq!(WakeupKind::parse(kind.as_str()), kind);
        }
    }

    #[test]
    fn wakeup_kind_parse_maps_unknown_strings_to_unknown_not_manual() {
        // A newer version's kind read back after a rollback must NOT become
        // `Manual` (which delivers unconditionally) — it maps to `Unknown`.
        assert_eq!(WakeupKind::parse("some_future_kind"), WakeupKind::Unknown);
        assert_eq!(WakeupKind::parse(""), WakeupKind::Unknown);
    }
}
