use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool, Type};
use ts_rs::TS;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, TS)]
#[sqlx(type_name = "TEXT", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum SpawnReservationHolder {
    Executor,
    Cli,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, TS)]
pub struct WorkspaceSpawnReservation {
    pub workspace_id: Uuid,
    pub holder: SpawnReservationHolder,
    pub fence: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl WorkspaceSpawnReservation {
    pub const DEFAULT_TTL: Duration = Duration::seconds(15);

    pub async fn acquire(
        pool: &SqlitePool,
        workspace_id: Uuid,
        holder: SpawnReservationHolder,
    ) -> Result<Option<Self>, sqlx::Error> {
        Self::acquire_at(pool, workspace_id, holder, Utc::now(), Self::DEFAULT_TTL).await
    }

    pub async fn acquire_at(
        pool: &SqlitePool,
        workspace_id: Uuid,
        holder: SpawnReservationHolder,
        now: DateTime<Utc>,
        ttl: Duration,
    ) -> Result<Option<Self>, sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query!(
            r#"DELETE FROM workspace_spawn_reservations
               WHERE workspace_id = $1
                 AND julianday(expires_at) <= julianday($2)"#,
            workspace_id,
            now
        )
        .execute(&mut *tx)
        .await?;

        let fence = Uuid::new_v4().to_string();
        let expires_at = now + ttl;
        let inserted = sqlx::query!(
            r#"INSERT OR IGNORE INTO workspace_spawn_reservations
                   (workspace_id, holder, fence, created_at, expires_at)
               VALUES ($1, $2, $3, $4, $5)"#,
            workspace_id,
            holder,
            fence,
            now,
            expires_at
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;

        if inserted == 0 {
            return Ok(None);
        }
        Ok(Some(Self {
            workspace_id,
            holder,
            fence,
            created_at: now,
            expires_at,
        }))
    }

    /// Renew only an executor fence that still owns an unexpired reservation.
    pub async fn renew_executor<'e>(
        &self,
        db: impl sqlx::SqliteExecutor<'e>,
        ttl: std::time::Duration,
    ) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
        let ttl = format!("+{} seconds", ttl.as_secs());
        sqlx::query_scalar(
            "UPDATE workspace_spawn_reservations SET expires_at = datetime('now', 'subsec', ?) \
             WHERE workspace_id = ? AND fence = ? AND holder = 'executor' \
               AND julianday(expires_at) > julianday('now') RETURNING expires_at",
        )
        .bind(ttl)
        .bind(self.workspace_id)
        .bind(&self.fence)
        .fetch_optional(db)
        .await
    }

    pub async fn renew_cli<'e>(
        db: impl sqlx::SqliteExecutor<'e>,
        workspace_id: Uuid,
        fence: &str,
    ) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
        Self::renew_cli_for(db, workspace_id, fence, Self::DEFAULT_TTL).await
    }

    pub async fn renew_cli_for<'e>(
        db: impl sqlx::SqliteExecutor<'e>,
        workspace_id: Uuid,
        fence: &str,
        ttl: Duration,
    ) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
        sqlx::query_scalar(
            "UPDATE workspace_spawn_reservations SET expires_at = datetime('now', 'subsec', ?) \
             WHERE workspace_id = ? AND holder = 'cli' AND fence = ? \
               AND julianday(expires_at) > julianday('now') RETURNING expires_at",
        )
        .bind(format!("+{} seconds", ttl.num_seconds()))
        .bind(workspace_id)
        .bind(fence)
        .fetch_optional(db)
        .await
    }

    pub async fn valid_cli_expiry<'e>(
        db: impl sqlx::SqliteExecutor<'e>,
        workspace_id: Uuid,
        fence: &str,
    ) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT expires_at FROM workspace_spawn_reservations \
             WHERE workspace_id = ? AND holder = 'cli' AND fence = ? \
               AND julianday(expires_at) > julianday('now')",
        )
        .bind(workspace_id)
        .bind(fence)
        .fetch_optional(db)
        .await
    }

    pub async fn release_cli(
        pool: &SqlitePool,
        workspace_id: Uuid,
        fence: &str,
    ) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query("DELETE FROM workspace_spawn_reservations WHERE workspace_id = ? AND holder = 'cli' AND fence = ?")
            .bind(workspace_id)
            .bind(fence)
            .execute(pool)
            .await?
            .rows_affected() == 1)
    }

    pub async fn release(
        pool: &SqlitePool,
        workspace_id: Uuid,
        fence: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"DELETE FROM workspace_spawn_reservations
               WHERE workspace_id = $1 AND fence = $2"#,
            workspace_id,
            fence
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn find(pool: &SqlitePool, workspace_id: Uuid) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            Self,
            r#"SELECT workspace_id AS "workspace_id!: Uuid",
                      holder AS "holder!: SpawnReservationHolder",
                      fence,
                      created_at AS "created_at!: DateTime<Utc>",
                      expires_at AS "expires_at!: DateTime<Utc>"
               FROM workspace_spawn_reservations
               WHERE workspace_id = $1"#,
            workspace_id
        )
        .fetch_optional(pool)
        .await
    }
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::SqlitePoolOptions;

    use super::*;
    use crate::models::workspace::{CreateWorkspace, Workspace};

    #[tokio::test]
    async fn reservation_fence_release_and_ttl_prevent_overlapping_spawns() {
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
                name: Some("reservation fixture".to_string()),
            },
            workspace_id,
        )
        .await
        .unwrap();
        let now = Utc::now();
        let first = WorkspaceSpawnReservation::acquire_at(
            &pool,
            workspace_id,
            SpawnReservationHolder::Executor,
            now,
            Duration::seconds(15),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            WorkspaceSpawnReservation::acquire_at(
                &pool,
                workspace_id,
                SpawnReservationHolder::Cli,
                now + Duration::seconds(14),
                Duration::seconds(15),
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            !WorkspaceSpawnReservation::release(&pool, workspace_id, "wrong-fence")
                .await
                .unwrap()
        );
        assert!(
            WorkspaceSpawnReservation::release(&pool, workspace_id, &first.fence)
                .await
                .unwrap()
        );

        let second = WorkspaceSpawnReservation::acquire_at(
            &pool,
            workspace_id,
            SpawnReservationHolder::Cli,
            now + Duration::seconds(14),
            Duration::seconds(15),
        )
        .await
        .unwrap()
        .expect("matching release must free the reservation");
        assert_ne!(first.fence, second.fence);
        assert_eq!(second.holder, SpawnReservationHolder::Cli);
        assert!(
            !WorkspaceSpawnReservation::release(&pool, workspace_id, &first.fence)
                .await
                .unwrap()
        );

        let third = WorkspaceSpawnReservation::acquire_at(
            &pool,
            workspace_id,
            SpawnReservationHolder::Executor,
            now + Duration::seconds(30),
            Duration::seconds(15),
        )
        .await
        .unwrap()
        .expect("expired reservation must be replaced");
        assert_ne!(second.fence, third.fence);
        assert_eq!(third.holder, SpawnReservationHolder::Executor);
        assert!(
            WorkspaceSpawnReservation::release(&pool, workspace_id, &third.fence)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn cli_renew_keeps_subseconds_and_refuses_expired_fence() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::run_migrations_for_tests(&pool).await.unwrap();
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
        let reservation =
            WorkspaceSpawnReservation::acquire(&pool, workspace, SpawnReservationHolder::Cli)
                .await
                .unwrap()
                .unwrap();
        let fence = &reservation.fence;
        let expires_at = WorkspaceSpawnReservation::renew_cli(&pool, workspace, fence)
            .await
            .unwrap()
            .unwrap();
        let stored: String = sqlx::query_scalar(
            "SELECT expires_at FROM workspace_spawn_reservations WHERE workspace_id = ?",
        )
        .bind(workspace)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            stored,
            expires_at.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
        );
        assert_eq!(
            WorkspaceSpawnReservation::valid_cli_expiry(&pool, workspace, fence)
                .await
                .unwrap(),
            Some(expires_at)
        );

        let expired = Utc::now() - Duration::seconds(1);
        sqlx::query(
            "UPDATE workspace_spawn_reservations SET expires_at = ? WHERE workspace_id = ?",
        )
        .bind(expired)
        .bind(workspace)
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            WorkspaceSpawnReservation::renew_cli(&pool, workspace, fence)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            WorkspaceSpawnReservation::valid_cli_expiry(&pool, workspace, fence)
                .await
                .unwrap()
                .is_none()
        );
        let stored = WorkspaceSpawnReservation::find(&pool, workspace)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.expires_at, expired);
        assert_eq!(&stored.fence, fence);
    }

    #[tokio::test]
    async fn reservation_expiry_compares_mixed_timestamp_formats_chronologically() {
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
                name: Some("timestamp fixture".to_string()),
            },
            workspace_id,
        )
        .await
        .unwrap();
        let now = "2026-07-21T11:00:00Z".parse::<DateTime<Utc>>().unwrap();
        WorkspaceSpawnReservation::acquire_at(
            &pool,
            workspace_id,
            SpawnReservationHolder::Executor,
            now,
            Duration::hours(1),
        )
        .await
        .unwrap()
        .unwrap();
        sqlx::query(
            "UPDATE workspace_spawn_reservations SET expires_at = \
             '2026-07-21 12:00:00' WHERE workspace_id = ?",
        )
        .bind(workspace_id)
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            WorkspaceSpawnReservation::acquire_at(
                &pool,
                workspace_id,
                SpawnReservationHolder::Cli,
                now,
                Duration::minutes(15),
            )
            .await
            .unwrap()
            .is_none(),
            "a future SQL datetime must not be deleted by textual ordering"
        );
    }
}
