use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct SessionHandover {
    pub operation_id: Uuid,
    pub workspace_id: Uuid,
    pub request_id: String,
    pub request_json: String,
    pub predecessor_session_id: Uuid,
    pub successor_session_id: Uuid,
    pub predecessor_binding_id: Uuid,
    pub binding_id: Uuid,
    pub successor_native_session_id: String,
    pub fallback_session_id: String,
    pub capability: String,
    pub phase: String,
    pub deadline_at: DateTime<Utc>,
    pub confirmed_at: Option<DateTime<Utc>>,
    pub failure: Option<String>,
    pub rollback_started: bool,
    pub fallback_started_at: Option<DateTime<Utc>>,
    pub fallback_ready_at: Option<DateTime<Utc>>,
    pub fallback_pid: Option<i64>,
    pub fallback_start_time: Option<String>,
    pub launch_json: String,
}

impl SessionHandover {
    pub async fn find(pool: &SqlitePool, id: Uuid) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as("SELECT * FROM session_handovers WHERE operation_id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
    }

    pub async fn find_request(
        pool: &SqlitePool,
        workspace_id: Uuid,
        request_id: &str,
    ) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as("SELECT * FROM session_handovers WHERE workspace_id = ? AND request_id = ?")
            .bind(workspace_id)
            .bind(request_id)
            .fetch_optional(pool)
            .await
    }

    pub async fn unfinished(pool: &SqlitePool) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as(
            "SELECT * FROM session_handovers WHERE phase IN ('starting', 'awaiting_confirmation')",
        )
        .fetch_all(pool)
        .await
    }

    pub async fn consume_fallback_permit(
        connection: &mut sqlx::SqliteConnection,
        workspace_id: Uuid,
        attempt: Uuid,
        binding: Uuid,
        native_id: &str,
        granted_at: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("UPDATE session_handovers SET fallback_started_at = ? WHERE workspace_id = ? AND binding_id = ? AND fallback_session_id = ? AND json_extract(launch_json, '$.fallback_attempt.id') = ? AND json_type(launch_json, '$.fallback_attempt.helper') = 'object' AND json_extract(launch_json, '$.fallback_attempt.cleanup') IS NULL AND rollback_started = 1 AND fallback_started_at IS NULL AND phase IN ('starting', 'awaiting_confirmation') AND EXISTS (SELECT 1 FROM cli_pane_bindings b WHERE b.id = session_handovers.binding_id AND b.released_at IS NULL)")
            .bind(granted_at).bind(workspace_id).bind(binding).bind(native_id).bind(attempt.to_string())
            .execute(connection).await?;
        Ok(result.rows_affected() == 1)
    }

    /// Fence an unused grant against the helper's spawn transaction.
    pub async fn expire_unused_permit(
        &self,
        pool: &SqlitePool,
        attempt: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("UPDATE session_handovers SET launch_json = json_set(launch_json, '$.fallback_attempt.cleanup', 'unused_permit') WHERE operation_id = ? AND json_extract(launch_json, '$.fallback_attempt.id') = ? AND fallback_started_at IS NULL AND phase IN ('starting', 'awaiting_confirmation')")
            .bind(self.operation_id).bind(attempt.to_string()).execute(pool).await?;
        Ok(result.rows_affected() == 1)
    }

    /// Journal cleanup of the exact consumed attempt before signalling its helper.
    pub async fn expire_consumed_permit(
        &self,
        pool: &SqlitePool,
        attempt: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("UPDATE session_handovers SET launch_json = json_set(launch_json, '$.fallback_attempt.cleanup', 'recovery_timeout') WHERE operation_id = ? AND launch_json = ? AND json_extract(launch_json, '$.fallback_attempt.id') = ? AND json_extract(launch_json, '$.fallback_attempt.cleanup') IS NULL AND fallback_started_at IS NOT NULL AND fallback_pid IS ? AND fallback_start_time IS ? AND phase IN ('starting', 'awaiting_confirmation')")
            .bind(self.operation_id).bind(&self.launch_json).bind(attempt.to_string()).bind(self.fallback_pid).bind(&self.fallback_start_time).execute(pool).await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn cancel_consumed_cleanup(
        &self,
        db: &mut sqlx::SqliteConnection,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE session_handovers SET launch_json = json_remove(launch_json, '$.fallback_attempt.cleanup') WHERE operation_id = ? AND launch_json = ? AND json_extract(launch_json, '$.fallback_attempt.cleanup') = 'recovery_timeout' AND phase IN ('starting', 'awaiting_confirmation')")
            .bind(self.operation_id).bind(&self.launch_json).execute(db).await?;
        Ok(())
    }

    pub async fn pin_fallback_permit(
        &self,
        pool: &SqlitePool,
        attempt: Uuid,
        launch_json: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("UPDATE session_handovers SET launch_json = ? WHERE operation_id = ? AND json_extract(launch_json, '$.fallback_attempt.id') = ? AND json_type(launch_json, '$.fallback_attempt.helper') = 'null' AND fallback_started_at IS NULL AND rollback_started = 1 AND phase IN ('starting', 'awaiting_confirmation') AND EXISTS (SELECT 1 FROM cli_pane_bindings b WHERE b.id = session_handovers.binding_id AND b.released_at IS NULL)")
            .bind(launch_json).bind(self.operation_id).bind(attempt.to_string()).execute(pool).await?;
        Ok(result.rows_affected() == 1)
    }

    /// SessionStart is the CLI initialization receipt; the active generation fences delayed hooks.
    pub async fn record_fallback_ready(
        pool: &SqlitePool,
        workspace_id: Uuid,
        native_id: &str,
        capability: &str,
        pid: u32,
        start_time: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE session_handovers SET fallback_ready_at = ?, fallback_pid = ?, fallback_start_time = ? WHERE workspace_id = ? AND fallback_session_id = ? AND capability || '-fallback' = ? AND rollback_started = 1 AND fallback_started_at IS NOT NULL AND phase IN ('starting', 'awaiting_confirmation') AND EXISTS (SELECT 1 FROM cli_pane_bindings b WHERE b.id = session_handovers.binding_id AND b.released_at IS NULL) AND fallback_ready_at IS NULL")
            .bind(Utc::now()).bind(i64::from(pid)).bind(start_time).bind(workspace_id).bind(native_id).bind(capability).execute(pool).await?;
        Ok(())
    }

    /// Persist the recovery record and the successor binding before touching tmux.
    pub async fn insert(&self, pool: &SqlitePool) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let released = sqlx::query("UPDATE cli_pane_bindings SET released_at = datetime('now', 'subsec') WHERE id = ? AND workspace_id = ? AND released_at IS NULL")
            .bind(self.predecessor_binding_id).bind(self.workspace_id).execute(&mut *tx).await?.rows_affected();
        if released != 1 {
            return Err(sqlx::Error::RowNotFound);
        }
        sqlx::query("INSERT INTO cli_pane_bindings (id, workspace_id, session_id, claude_session_id, bound_via) VALUES (?, ?, ?, ?, 'cli-fresh')")
            .bind(self.binding_id).bind(self.workspace_id).bind(self.successor_session_id).bind(&self.successor_native_session_id).execute(&mut *tx).await?;
        let launch: serde_json::Value = serde_json::from_str(&self.launch_json)
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
        let cwd = launch["cwd"]
            .as_str()
            .ok_or_else(|| sqlx::Error::Protocol("Handover launch cwd missing".into()))?;
        sqlx::query("INSERT INTO claude_session_links (claude_session_id, session_id, workspace_id, cwd, bound_via) VALUES (?, ?, ?, ?, 'cli-fresh')")
            .bind(&self.successor_native_session_id).bind(self.successor_session_id).bind(self.workspace_id).bind(cwd).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO session_handovers (operation_id, workspace_id, request_id, request_json, predecessor_session_id, successor_session_id, predecessor_binding_id, binding_id, successor_native_session_id, fallback_session_id, capability, phase, deadline_at, launch_json) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'starting', ?, ?)")
            .bind(self.operation_id).bind(self.workspace_id).bind(&self.request_id).bind(&self.request_json)
            .bind(self.predecessor_session_id).bind(self.successor_session_id).bind(self.predecessor_binding_id).bind(self.binding_id)
            .bind(&self.successor_native_session_id).bind(&self.fallback_session_id).bind(&self.capability).bind(self.deadline_at).bind(&self.launch_json)
            .execute(&mut *tx).await?;
        tx.commit().await
    }

    pub async fn set_phase(
        &self,
        pool: &SqlitePool,
        phase: &str,
        failure: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE session_handovers SET phase = ?, failure = ? WHERE operation_id = ? AND phase IN ('starting', 'awaiting_confirmation')")
            .bind(phase).bind(failure).bind(self.operation_id).execute(pool).await?;
        Ok(())
    }
}
