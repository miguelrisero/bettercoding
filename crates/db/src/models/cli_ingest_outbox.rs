use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, Sqlite, SqlitePool, Transaction};
use uuid::Uuid;

/// One slice of the superseded-row scan costs tens of milliseconds on a
/// 15M-row outbox, so a slice DELETE holds the write lock only that long.
const PRUNE_SLICE_ROWIDS: i64 = 5_000;

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct CliIngestOutbox {
    pub session_id: Uuid,
    pub seq: i64,
    pub file_id: Uuid,
    pub line_seq: i64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct CliIngestSessionMaximum {
    pub session_id: Uuid,
    pub max_seq: i64,
}

impl CliIngestOutbox {
    pub async fn latest_seq(pool: &SqlitePool, session_id: Uuid) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar!(
            r#"SELECT MAX(
                   COALESCE(
                       (SELECT MAX(seq) FROM cli_ingest_outbox WHERE session_id = $1),
                       0
                   ),
                   COALESCE(
                       (SELECT published_seq FROM cli_ingest_publisher_watermarks
                        WHERE session_id = $1),
                       0
                   )
               ) AS "seq!: i64""#,
            session_id
        )
        .fetch_one(pool)
        .await
    }

    pub async fn next_seq_in_transaction(
        tx: &mut Transaction<'_, Sqlite>,
        session_id: Uuid,
    ) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar!(
            r#"SELECT MAX(
                   COALESCE(
                       (SELECT MAX(seq) FROM cli_ingest_outbox WHERE session_id = $1),
                       0
                   ),
                   COALESCE(
                       (SELECT published_seq FROM cli_ingest_publisher_watermarks
                        WHERE session_id = $1),
                       0
                   )
               ) + 1 AS "seq!: i64""#,
            session_id
        )
        .fetch_one(&mut **tx)
        .await
    }

    pub async fn session_maxima(
        pool: &SqlitePool,
    ) -> Result<Vec<CliIngestSessionMaximum>, sqlx::Error> {
        // The skip-scan visits one (session_id, seq) index entry per session
        // instead of every outbox row.
        sqlx::query_as!(
            CliIngestSessionMaximum,
            r#"WITH RECURSIVE ids(id) AS (
                   SELECT MIN(session_id) FROM cli_ingest_outbox
                   UNION ALL
                   SELECT (SELECT MIN(session_id) FROM cli_ingest_outbox
                           WHERE session_id > ids.id)
                   FROM ids WHERE ids.id IS NOT NULL
               )
               SELECT id AS "session_id!: Uuid", max_seq AS "max_seq!: i64"
               FROM (
                   SELECT ids.id,
                          (SELECT MAX(seq) FROM cli_ingest_outbox
                           WHERE session_id = ids.id) AS max_seq,
                          COALESCE(watermark.published_seq, 0) AS published_seq
                   FROM ids
                   LEFT JOIN cli_ingest_publisher_watermarks watermark
                     ON watermark.session_id = ids.id
                   WHERE ids.id IS NOT NULL
               )
               WHERE max_seq > published_seq"#
        )
        .fetch_all(pool)
        .await
    }

    pub async fn mark_published(
        pool: &SqlitePool,
        session_id: Uuid,
        published_seq: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"INSERT INTO cli_ingest_publisher_watermarks
                   (session_id, published_seq)
               VALUES ($1, $2)
               ON CONFLICT(session_id) DO UPDATE SET
                   published_seq = MAX(published_seq, excluded.published_seq),
                   updated_at = datetime('now', 'subsec')"#,
            session_id,
            published_seq
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn published_seq(pool: &SqlitePool, session_id: Uuid) -> Result<i64, sqlx::Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT published_seq
               FROM cli_ingest_publisher_watermarks WHERE session_id = $1"#,
            session_id
        )
        .fetch_optional(pool)
        .await?
        .unwrap_or(0))
    }

    /// Remove delivery rows that can no longer participate in the current
    /// session projection. Active-generation rows stay as the stable ordering
    /// ledger; the persisted watermark prevents them from being redelivered.
    ///
    /// The prune reads one rowid slice at a time and deletes only from a slice
    /// that holds a superseded row, so it holds the write lock for at most one
    /// slice at a time, and never for a slice it keeps whole.
    pub async fn prune_superseded(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
        Self::prune_superseded_in_slices(pool, PRUNE_SLICE_ROWIDS).await
    }

    async fn prune_superseded_in_slices(
        pool: &SqlitePool,
        slice_rowids: i64,
    ) -> Result<u64, sqlx::Error> {
        // Rows inserted after this read are new; the next prune covers them.
        let Some(max_rowid) =
            sqlx::query_scalar!(r#"SELECT MAX(rowid) AS "max_rowid?: i64" FROM cli_ingest_outbox"#)
                .fetch_one(pool)
                .await?
        else {
            return Ok(0);
        };

        let mut pruned = 0;
        let mut start = 0;
        while start < max_rowid {
            let end = start.saturating_add(slice_rowids).min(max_rowid);
            let has_superseded = sqlx::query_scalar!(
                r#"SELECT EXISTS (
                       SELECT 1 FROM cli_ingest_outbox
                       WHERE rowid > $1 AND rowid <= $2
                         AND NOT EXISTS (
                             SELECT 1
                             FROM cli_native_records record
                             JOIN cli_native_files file ON file.id = record.file_id
                             JOIN claude_session_links link
                               ON link.claude_session_id = record.claude_session_id
                             WHERE record.file_id = cli_ingest_outbox.file_id
                               AND record.line_seq = cli_ingest_outbox.line_seq
                               AND link.session_id = cli_ingest_outbox.session_id
                               AND file.generation = (
                                   SELECT MAX(newer.generation)
                                   FROM cli_native_files newer
                                   WHERE newer.dir_path = file.dir_path
                                     AND newer.file_name = file.file_name
                               )
                         )
                   ) AS "has_superseded!: bool""#,
                start,
                end
            )
            .fetch_one(pool)
            .await?;
            if has_superseded {
                // The DELETE re-checks the condition, so a change between the
                // two statements cannot remove a row that became current.
                pruned += sqlx::query!(
                    r#"DELETE FROM cli_ingest_outbox
                       WHERE rowid > $1 AND rowid <= $2
                         AND NOT EXISTS (
                             SELECT 1
                             FROM cli_native_records record
                             JOIN cli_native_files file ON file.id = record.file_id
                             JOIN claude_session_links link
                               ON link.claude_session_id = record.claude_session_id
                             WHERE record.file_id = cli_ingest_outbox.file_id
                               AND record.line_seq = cli_ingest_outbox.line_seq
                               AND link.session_id = cli_ingest_outbox.session_id
                               AND file.generation = (
                                   SELECT MAX(newer.generation)
                                   FROM cli_native_files newer
                                   WHERE newer.dir_path = file.dir_path
                                     AND newer.file_name = file.file_name
                               )
                         )"#,
                    start,
                    end
                )
                .execute(pool)
                .await?
                .rows_affected();
            }
            start = end;
        }
        Ok(pruned)
    }

    pub async fn find_after(
        pool: &SqlitePool,
        session_id: Uuid,
        seq: i64,
        limit: i64,
    ) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as!(
            CliIngestOutbox,
            r#"SELECT session_id AS "session_id!: Uuid",
                      seq,
                      file_id AS "file_id!: Uuid",
                      line_seq,
                      created_at AS "created_at!: DateTime<Utc>"
               FROM cli_ingest_outbox
               WHERE session_id = $1 AND seq > $2
               ORDER BY seq ASC
               LIMIT $3"#,
            session_id,
            seq,
            limit
        )
        .fetch_all(pool)
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

    use super::*;

    /// Session X'A1' owns transcript 'sid'. b.jsonl has one generation;
    /// a.jsonl has an old generation X'F0' and the latest generation X'F1'.
    const SEED: &str = "
        INSERT INTO claude_session_links
            (claude_session_id, session_id, workspace_id, cwd, bound_via)
        VALUES ('sid', X'A1', X'00', '/w', 'manual');
        INSERT INTO cli_native_files
            (id, claude_session_id, dir_path, file_name, dev, inode, generation)
        VALUES (X'F0', 'sid', '/p', 'a.jsonl', 1, 1, 0),
               (X'F1', 'sid', '/p', 'a.jsonl', 1, 2, 1),
               (X'B0', 'sid', '/p', 'b.jsonl', 1, 3, 0);
        INSERT INTO cli_native_records (file_id, line_seq, claude_session_id, kind, raw)
        VALUES (X'F0', 0, 'sid', 'user', '{}'),
               (X'F0', 1, 'sid', 'user', '{}'),
               (X'F1', 0, 'sid', 'user', '{}'),
               (X'F1', 1, 'sid', 'user', '{}'),
               (X'B0', 0, 'sid', 'user', '{}'),
               (X'B0', 1, 'sid', 'user', '{}');
    ";

    async fn seeded_pool(dir: &tempfile::TempDir, outbox: &str) -> SqlitePool {
        let options = crate::tune(
            SqliteConnectOptions::new()
                .filename(dir.path().join("outbox.sqlite"))
                .create_if_missing(true),
            SqliteJournalMode::Wal,
        )
        // A writer that meets a held lock fails fast instead of after 30 s.
        .busy_timeout(Duration::from_millis(200))
        // The prune condition never reads sessions or workspaces.
        .foreign_keys(false);
        let migration = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        crate::run_migrations_for_tests(&migration).await.unwrap();
        // Some migrations turn foreign keys back on for their connection.
        migration.close().await;
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::raw_sql(SEED).execute(&pool).await.unwrap();
        sqlx::raw_sql(outbox).execute(&pool).await.unwrap();
        pool
    }

    async fn remaining_seqs(pool: &SqlitePool) -> Vec<i64> {
        sqlx::query_scalar::<_, i64>("SELECT seq FROM cli_ingest_outbox ORDER BY rowid")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn prune_with_nothing_to_delete_never_waits_for_the_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let pool = seeded_pool(
            &dir,
            "INSERT INTO cli_ingest_outbox (session_id, seq, file_id, line_seq)
             VALUES (X'A1', 1, X'F1', 0), (X'A1', 2, X'F1', 1), (X'A1', 3, X'B0', 0);",
        )
        .await;

        let writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();

        let pruned = CliIngestOutbox::prune_superseded(&pool).await;
        writer.rollback().await.unwrap();

        assert_eq!(
            pruned.expect("a prune that keeps every row must not need the write lock"),
            0
        );
        assert_eq!(remaining_seqs(&pool).await, vec![1, 2, 3]);
        pool.close().await;
    }

    #[tokio::test]
    async fn prune_deletes_exactly_the_superseded_rows_in_every_slice() {
        let dir = tempfile::tempdir().unwrap();
        // Rowids follow insert order. With two rowids per slice, (0,2] keeps
        // both rows, and each later slice holds one kind of superseded row
        // beside kept rows only: (2,4] an older generation, (4,6] another
        // session, and the partial (6,7] a missing record.
        let pool = seeded_pool(
            &dir,
            "INSERT INTO cli_ingest_outbox (session_id, seq, file_id, line_seq)
             VALUES (X'A1', 1, X'F1', 0),
                    (X'A1', 2, X'F1', 1),
                    (X'A1', 3, X'F0', 0), -- older generation
                    (X'A1', 4, X'B0', 0),
                    (X'A2', 5, X'F1', 0), -- 'sid' links to another session
                    (X'A1', 6, X'B0', 1),
                    (X'A1', 7, X'B0', 9); -- no record",
        )
        .await;

        assert_eq!(
            CliIngestOutbox::prune_superseded_in_slices(&pool, 2)
                .await
                .unwrap(),
            3
        );
        assert_eq!(remaining_seqs(&pool).await, vec![1, 2, 4, 6]);
        pool.close().await;
    }

    #[tokio::test]
    async fn session_maxima_returns_only_sessions_above_their_watermark() {
        let dir = tempfile::tempdir().unwrap();
        // Session ids are 16-byte blobs so they decode as Uuids.
        let pool = seeded_pool(
            &dir,
            "INSERT INTO cli_ingest_outbox (session_id, seq, file_id, line_seq)
             VALUES (X'01000000000000000000000000000000', 1, X'F1', 0), -- at watermark
                    (X'01000000000000000000000000000000', 2, X'F1', 1),
                    (X'02000000000000000000000000000000', 1, X'F1', 0), -- below watermark
                    (X'03000000000000000000000000000000', 1, X'F1', 0), -- above watermark
                    (X'03000000000000000000000000000000', 4, X'F1', 1),
                    (X'04000000000000000000000000000000', 2, X'F1', 0); -- no watermark
             INSERT INTO cli_ingest_publisher_watermarks (session_id, published_seq)
             VALUES (X'01000000000000000000000000000000', 2),
                    (X'02000000000000000000000000000000', 5),
                    (X'03000000000000000000000000000000', 1),
                    (X'05000000000000000000000000000000', 7); -- no outbox rows",
        )
        .await;
        let id = |first: u8| {
            let mut bytes = [0; 16];
            bytes[0] = first;
            Uuid::from_bytes(bytes)
        };

        let mut maxima = CliIngestOutbox::session_maxima(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|maximum| (maximum.session_id, maximum.max_seq))
            .collect::<Vec<_>>();
        maxima.sort();

        assert_eq!(maxima, vec![(id(3), 4), (id(4), 2)]);
        pool.close().await;
    }
}
