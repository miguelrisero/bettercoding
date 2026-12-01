use std::{
    collections::HashSet,
    fs,
    path::Path,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use db::{
    DBService,
    models::{
        claude_session_link::{ClaudeSessionBoundVia, ClaudeSessionLink},
        cli_ingest_outbox::CliIngestOutbox,
        cli_native_file::{CliNativeFile, RegisterCliNativeFile},
        cli_native_record::{
            CliNativeRecord, CliNativeRecordDisposition, ImportedCursor, NativeImportContext,
            NewCliNativeRecord,
        },
        cli_pane_binding::{CliPaneBinding, CliPaneBoundVia},
        coding_agent_turn::{CodingAgentTurn, CreateCodingAgentTurn},
        execution_native_link::ExecutionNativeLink,
        execution_process::{CreateExecutionProcess, ExecutionProcess, ExecutionProcessRunReason},
        session::{CreateSession, Session},
        session_queued_message::{
            QueuedMessageSource, QueuedMessageState, SessionQueuedMessage, StoreQueuedMessageResult,
        },
        workspace::{CreateWorkspace, Workspace},
    },
};
use executors::{
    actions::{
        ExecutorAction, ExecutorActionType, coding_agent_initial::CodingAgentInitialRequest,
    },
    executors::BaseCodingAgent,
    profile::ExecutorConfig,
};
use sqlx::sqlite::SqlitePoolOptions;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    ClaudeTranscriptIngest, ClaudeTranscriptIngestError, CliSessionKind, DirectoryContext,
    NativeFeedChange, NativeFeedOrigin, NativeFeedUpdate, claude_project_slug,
    read_session_preview,
};
use crate::services::cli_collab::{CliWriterProbe, ProbeReport, SidEvidence};

#[derive(Clone)]
struct StaticWriterProbe(ProbeReport);

#[async_trait]
impl CliWriterProbe for StaticWriterProbe {
    async fn probe(
        &self,
        _workspace_id: Uuid,
        _effective_dir: &Path,
        _expected_sid: Option<&str>,
        _binding: Option<&CliPaneBinding>,
        _check_cwd_uniqueness: bool,
    ) -> ProbeReport {
        self.0.clone()
    }
}

#[derive(Clone)]
struct RecordingWriterProbe {
    report: ProbeReport,
    uniqueness_checks: Arc<Mutex<Vec<bool>>>,
}

#[async_trait]
impl CliWriterProbe for RecordingWriterProbe {
    async fn probe(
        &self,
        _workspace_id: Uuid,
        _effective_dir: &Path,
        _expected_sid: Option<&str>,
        _binding: Option<&CliPaneBinding>,
        check_cwd_uniqueness: bool,
    ) -> ProbeReport {
        self.uniqueness_checks
            .lock()
            .unwrap()
            .push(check_cwd_uniqueness);
        self.report.clone()
    }
}

fn effective_cwd(workspace: &Workspace, session: &Session) -> Option<std::path::PathBuf> {
    workspace
        .container_ref
        .as_deref()
        .and_then(|container_ref| session.effective_working_dir(Path::new(container_ref)))
}

const FIXTURE_SID: &str = "06a7eacd-664b-4d9c-83f3-d4774a6216a8";

async fn test_db() -> DBService {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    db::run_migrations_for_tests(&pool).await.unwrap();
    DBService { pool }
}

#[tokio::test]
async fn nonexistent_workspace_is_not_reported_as_a_missing_path() {
    let db = test_db().await;
    let service = ClaudeTranscriptIngest::new(db, std::env::temp_dir());

    assert!(matches!(
        service.list_unassigned(Uuid::new_v4()).await,
        Err(ClaudeTranscriptIngestError::Workspace(
            db::models::workspace::WorkspaceError::WorkspaceNotFound
        ))
    ));
}

async fn create_workspace_and_session(
    db: &DBService,
    workspace_root: &Path,
) -> (Workspace, Session) {
    let workspace_id = Uuid::new_v4();
    Workspace::create(
        &db.pool,
        &CreateWorkspace {
            branch: "main".to_string(),
            name: Some("ingest test".to_string()),
        },
        workspace_id,
    )
    .await
    .unwrap();
    Workspace::update_container_ref(&db.pool, workspace_id, &workspace_root.to_string_lossy())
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
    (workspace, session)
}

async fn create_session(db: &DBService, workspace_id: Uuid) -> Session {
    Session::create(
        &db.pool,
        &CreateSession {
            executor: Some("CLAUDE_CODE".to_string()),
            name: None,
        },
        Uuid::new_v4(),
        workspace_id,
    )
    .await
    .unwrap()
}

async fn create_coding_turn(db: &DBService, session_id: Uuid, prompt: &str) -> Uuid {
    let process_id = Uuid::new_v4();
    let action = ExecutorAction::new(
        ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
            prompt: prompt.to_string(),
            executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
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
        process_id,
        &[],
    )
    .await
    .unwrap();
    CodingAgentTurn::create(
        &db.pool,
        &CreateCodingAgentTurn {
            execution_process_id: process_id,
            prompt: Some(prompt.to_string()),
        },
        Uuid::new_v4(),
    )
    .await
    .unwrap();
    process_id
}

fn fixture_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "../../docs/superpowers/specs/evidence/2026-07-20-cli-ui-seam/evidence-transcript.redacted.jsonl",
    )
}

fn store_dir(projects_dir: &Path, cwd: &Path) -> std::path::PathBuf {
    projects_dir.join(claude_project_slug(cwd))
}

fn native_user_record(sid: &str, uuid: &str, text: &str, timestamp: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({
            "type": "user",
            "sessionId": sid,
            "uuid": uuid,
            "timestamp": timestamp,
            "message": { "role": "user", "content": text }
        })
    )
}

async fn register_native_file(db: &DBService, workspace_id: Uuid, sid: &str) -> CliNativeFile {
    CliNativeFile::register(
        &db.pool,
        &RegisterCliNativeFile {
            claude_session_id: sid,
            dir_path: "/tmp/native-import-test",
            file_name: &format!("{sid}.jsonl"),
            discovered_workspace_id: Some(workspace_id),
            dev: 1,
            inode: sid.bytes().map(i64::from).sum(),
            observed_size: 1,
            observed_mtime_ms: None,
        },
    )
    .await
    .unwrap()
}

async fn pasted_slot(
    db: &DBService,
    session_id: Uuid,
    sid: &str,
    prompt: &str,
) -> SessionQueuedMessage {
    let config = serde_json::to_string(&ExecutorConfig::new(BaseCodingAgent::ClaudeCode)).unwrap();
    let row = match SessionQueuedMessage::store(
        &db.pool,
        session_id,
        prompt,
        Some(&config),
        QueuedMessageSource::Ui,
        false,
    )
    .await
    .unwrap()
    {
        StoreQueuedMessageResult::Stored(row) => row,
        StoreQueuedMessageResult::Conflict(_) => panic!("fixture slot must be empty"),
    };
    SessionQueuedMessage::claim_for_paste(&db.pool, row.id, Some(sid), "test-paste-owner")
        .await
        .unwrap()
        .unwrap();
    SessionQueuedMessage::mark_pasted(&db.pool, row.id, "test-paste-owner")
        .await
        .unwrap();
    SessionQueuedMessage::find_by_id(&db.pool, row.id)
        .await
        .unwrap()
        .unwrap()
}

fn import_record(
    sid: &str,
    line_seq: i64,
    uuid: &str,
    prompt: &str,
    at: chrono::DateTime<Utc>,
) -> NewCliNativeRecord {
    NewCliNativeRecord {
        line_seq,
        claude_session_id: sid.to_string(),
        uuid: Some(uuid.to_string()),
        parent_uuid: None,
        kind: "user".to_string(),
        ts: Some(at.to_rfc3339()),
        raw: native_user_record(sid, uuid, prompt, &at.to_rfc3339())
            .trim()
            .to_string(),
        disposition: CliNativeRecordDisposition::Renderable,
        user_prompt: Some(prompt.to_string()),
        paste_ack_prompt: None,
        recorded_at: Some(at),
    }
}

fn cursor(next_line_seq: i64) -> ImportedCursor<'static> {
    ImportedCursor {
        cursor_offset: next_line_seq + 1,
        next_line_seq,
        last_line_offset: next_line_seq,
        last_line_hash: None,
        observed_size: next_line_seq + 1,
        observed_mtime_ms: None,
    }
}

fn writer_report(
    pane_session_exists: bool,
    agent_running: Option<bool>,
    sid_evidence: SidEvidence,
    only_active_claude_in_cwd: Option<bool>,
) -> ProbeReport {
    ProbeReport {
        pane_session_exists,
        agent_running,
        agent_program: (agent_running == Some(true)).then(|| "claude".to_string()),
        sid_evidence,
        probe_failed: false,
        only_active_claude_in_cwd,
    }
}

async fn import_foreign_writer_case(report: ProbeReport, executor_running: bool) -> (bool, bool) {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "45454545-4545-4545-8545-454545454545";
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();
    if executor_running {
        create_coding_turn(&db, session.id, "unrelated running prompt").await;
    }
    fs::write(
        native_dir.join(format!("{sid}.jsonl")),
        native_user_record(
            sid,
            "foreign-user",
            "written elsewhere",
            "2026-07-21T12:00:00Z",
        ),
    )
    .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new_with_probe(
        db.clone(),
        projects_dir,
        Arc::new(StaticWriterProbe(report)),
    ));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    let rows = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].linked_execution_process_id, None);
    assert_eq!(rows[0].bound_turn_execution_process_id, None);
    assert_eq!(rows[0].bound_queued_message_id, None);
    let link = ClaudeSessionLink::find(&db.pool, sid)
        .await
        .unwrap()
        .unwrap();
    let health = service.snapshot(session.id).await.unwrap().health;
    (
        link.foreign_writer_seen_at.is_some(),
        health.foreign_writer_seen_at.is_some(),
    )
}

async fn import_cli_fresh_case(
    release_binding: bool,
    report: ProbeReport,
) -> (Option<ClaudeSessionLink>, CliPaneBinding, u64, Vec<bool>) {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "46464646-4646-4646-8646-464646464646";
    let binding = CliPaneBinding::record_launch(
        &db.pool,
        workspace.id,
        session.id,
        None,
        CliPaneBoundVia::CliFresh,
    )
    .await
    .unwrap();
    if release_binding {
        assert!(CliPaneBinding::release(&db.pool, binding.id).await.unwrap());
    }
    fs::write(
        native_dir.join(format!("{sid}.jsonl")),
        native_user_record(
            sid,
            "cli-fresh-user",
            "new CLI conversation",
            "2026-07-21T12:00:00Z",
        ),
    )
    .unwrap();

    let uniqueness_checks = Arc::new(Mutex::new(Vec::new()));
    let service = Arc::new(ClaudeTranscriptIngest::new_with_probe(
        db.clone(),
        projects_dir,
        Arc::new(RecordingWriterProbe {
            report,
            uniqueness_checks: uniqueness_checks.clone(),
        }),
    ));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    let link = ClaudeSessionLink::find(&db.pool, sid).await.unwrap();
    let binding = CliPaneBinding::find_by_id(&db.pool, binding.id)
        .await
        .unwrap()
        .unwrap();
    let quarantined_files = service
        .snapshot(session.id)
        .await
        .unwrap()
        .health
        .quarantined_files;
    let uniqueness_checks = uniqueness_checks.lock().unwrap().clone();
    (link, binding, quarantined_files, uniqueness_checks)
}

#[tokio::test]
async fn foreign_writer_is_recorded_and_surfaced_when_no_app_writer_is_live() {
    let observed = import_foreign_writer_case(
        writer_report(false, Some(false), SidEvidence::Unknown, Some(false)),
        false,
    )
    .await;
    assert_eq!(observed, (true, true));
}

#[tokio::test]
async fn foreign_writer_classifier_fails_safe_for_executor_pane_and_probe_failure() {
    let executor_running = import_foreign_writer_case(
        writer_report(false, Some(false), SidEvidence::Unknown, Some(false)),
        true,
    )
    .await;
    assert_eq!(executor_running, (false, false));

    let live_pane = import_foreign_writer_case(
        writer_report(true, Some(true), SidEvidence::Unknown, Some(true)),
        false,
    )
    .await;
    assert_eq!(live_pane, (false, false));

    let probe_failure = import_foreign_writer_case(ProbeReport::failed(), false).await;
    assert_eq!(probe_failure, (false, false));
}

#[tokio::test]
async fn cli_fresh_file_auto_binds_to_the_only_live_unreleased_pane() {
    let (link, binding, quarantined_files, _) = import_cli_fresh_case(
        false,
        writer_report(true, Some(true), SidEvidence::NoResumeArg, Some(true)),
    )
    .await;
    let link = link.unwrap();
    assert_eq!(link.session_id, binding.session_id);
    assert_eq!(link.bound_via, ClaudeSessionBoundVia::CliFresh);
    assert_eq!(
        binding.claude_session_id.as_deref(),
        Some(link.claude_session_id.as_str())
    );
    assert!(binding.released_at.is_none());
    assert_eq!(quarantined_files, 0);
}

#[tokio::test]
async fn cwd_uniqueness_is_requested_only_for_cli_fresh_auto_binding() {
    let (_, _, _, uniqueness_checks) = import_cli_fresh_case(
        false,
        writer_report(true, Some(true), SidEvidence::NoResumeArg, Some(true)),
    )
    .await;

    assert_eq!(uniqueness_checks, vec![true, false]);
}

#[tokio::test]
async fn cli_fresh_file_quarantines_for_released_dead_or_nonexclusive_panes() {
    let healthy_report = || writer_report(true, Some(true), SidEvidence::NoResumeArg, Some(true));
    let cases = [
        (true, healthy_report()),
        (
            false,
            writer_report(false, Some(false), SidEvidence::NoResumeArg, Some(true)),
        ),
        (
            false,
            writer_report(true, Some(true), SidEvidence::NoResumeArg, Some(false)),
        ),
        // A fresh Codex pane never claims a Claude transcript.
        (
            false,
            ProbeReport {
                agent_program: Some("codex".to_string()),
                ..healthy_report()
            },
        ),
    ];

    for (release_binding, report) in cases {
        let (link, binding, quarantined_files, _) =
            import_cli_fresh_case(release_binding, report).await;
        assert!(link.is_none());
        assert!(binding.claude_session_id.is_none());
        assert_eq!(quarantined_files, 1);
    }
}

#[tokio::test]
async fn paste_ack_binding_and_slot_import_are_atomic_and_project_as_app_origin() {
    let temp = TempDir::new().unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, temp.path()).await;
    let sid = "41414141-4141-4141-8141-414141414141";
    let cwd = effective_cwd(&workspace, &session).unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();
    let native_file = register_native_file(&db, workspace.id, sid).await;
    let slot = pasted_slot(&db, session.id, sid, "deliver through CLI").await;
    let recorded_at = slot.pasted_at.unwrap() + ChronoDuration::seconds(1);
    let record = import_record(
        sid,
        0,
        "delivery-bound-user",
        "deliver through CLI",
        recorded_at,
    );

    sqlx::query(
        "CREATE TRIGGER fail_native_cursor BEFORE UPDATE ON cli_native_files \
         BEGIN SELECT RAISE(ABORT, 'cursor failure'); END",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert!(
        CliNativeRecord::import_batch_with_context(
            &db.pool,
            native_file.id,
            std::slice::from_ref(&record),
            &cursor(1),
            NativeImportContext::default(),
        )
        .await
        .is_err()
    );
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, native_file.id)
            .await
            .unwrap(),
        0
    );
    let rolled_back_slot = SessionQueuedMessage::find_by_id(&db.pool, slot.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rolled_back_slot.state, QueuedMessageState::Pasted);
    assert!(rolled_back_slot.acked_at.is_none());

    sqlx::query("DROP TRIGGER fail_native_cursor")
        .execute(&db.pool)
        .await
        .unwrap();
    CliNativeRecord::import_batch_with_context(
        &db.pool,
        native_file.id,
        &[record],
        &cursor(1),
        NativeImportContext::default(),
    )
    .await
    .unwrap();

    let rows = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].bound_queued_message_id, Some(slot.id));
    let imported_slot = SessionQueuedMessage::find_by_id(&db.pool, slot.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(imported_slot.state, QueuedMessageState::Imported);
    assert!(imported_slot.acked_at.is_some());
    assert_eq!(imported_slot.prompt, "deliver through CLI");

    let service = ClaudeTranscriptIngest::new(db, temp.path().join("projects"));
    let entry = service
        .snapshot(session.id)
        .await
        .unwrap()
        .entries
        .into_iter()
        .find(|entry| entry.uuid.as_deref() == Some("delivery-bound-user"))
        .unwrap();
    assert_eq!(entry.origin, NativeFeedOrigin::App);
}

#[tokio::test]
async fn late_paste_ack_imports_requeued_slot_and_blocks_duplicate_claim() {
    let temp = TempDir::new().unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, temp.path()).await;
    let sid = "45454545-4545-4545-8545-454545454545";
    let cwd = effective_cwd(&workspace, &session).unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();
    let native_file = register_native_file(&db, workspace.id, sid).await;
    let slot = pasted_slot(&db, session.id, sid, "late CLI submission").await;
    let pasted_at = slot.pasted_at.unwrap();

    assert!(
        SessionQueuedMessage::requeue_pasted(&db.pool, slot.id)
            .await
            .unwrap()
    );
    let requeued = SessionQueuedMessage::find_by_id(&db.pool, slot.id)
        .await
        .unwrap()
        .unwrap();
    assert!(requeued.was_requeued_from_pasted());
    assert_eq!(requeued.pasted_at, Some(pasted_at));

    CliNativeRecord::import_batch(
        &db.pool,
        native_file.id,
        &[import_record(
            sid,
            0,
            "late-delivery-bound-user",
            "late CLI submission",
            pasted_at + ChronoDuration::seconds(31),
        )],
        &cursor(1),
    )
    .await
    .unwrap();

    let rows = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap();
    assert_eq!(rows[0].bound_queued_message_id, Some(slot.id));
    let imported = SessionQueuedMessage::find_by_id(&db.pool, slot.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(imported.state, QueuedMessageState::Imported);
    assert!(imported.acked_at.is_some());
    assert!(
        SessionQueuedMessage::claim_for_executor(&db.pool, slot.id, "test-owner")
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

#[tokio::test]
async fn paste_ack_matcher_enforces_paste_window_bounds() {
    let temp = TempDir::new().unwrap();
    let db = test_db().await;
    let (workspace, early_session) = create_workspace_and_session(&db, temp.path()).await;
    let cwd = effective_cwd(&workspace, &early_session).unwrap();

    let early_sid = "42424242-4242-4242-8242-424242424242";
    ClaudeSessionLink::assign_manual(
        &db.pool,
        early_sid,
        early_session.id,
        &cwd.to_string_lossy(),
    )
    .await
    .unwrap()
    .unwrap();
    let early_file = register_native_file(&db, workspace.id, early_sid).await;
    let early_slot = pasted_slot(&db, early_session.id, early_sid, "same prompt").await;
    let before_skew = early_slot.pasted_at.unwrap() - ChronoDuration::seconds(6);
    CliNativeRecord::import_batch(
        &db.pool,
        early_file.id,
        &[import_record(
            early_sid,
            0,
            "before-paste-skew",
            "same prompt",
            before_skew,
        )],
        &cursor(1),
    )
    .await
    .unwrap();
    let early_rows = CliNativeRecord::list_for_session(&db.pool, early_session.id)
        .await
        .unwrap();
    assert_eq!(early_rows[0].bound_queued_message_id, None);
    assert_eq!(
        SessionQueuedMessage::find_by_id(&db.pool, early_slot.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        QueuedMessageState::Pasted
    );

    let stale_session = create_session(&db, workspace.id).await;
    let stale_sid = "43434343-4343-4343-8343-434343434343";
    ClaudeSessionLink::assign_manual(
        &db.pool,
        stale_sid,
        stale_session.id,
        &cwd.to_string_lossy(),
    )
    .await
    .unwrap()
    .unwrap();
    let stale_file = register_native_file(&db, workspace.id, stale_sid).await;
    let stale_slot = pasted_slot(&db, stale_session.id, stale_sid, "same prompt").await;
    let after_timeout =
        stale_slot.pasted_at.unwrap() + ChronoDuration::minutes(15) + ChronoDuration::seconds(1);
    CliNativeRecord::import_batch(
        &db.pool,
        stale_file.id,
        &[import_record(
            stale_sid,
            0,
            "after-paste-window",
            "same prompt",
            after_timeout,
        )],
        &cursor(1),
    )
    .await
    .unwrap();
    let stale_rows = CliNativeRecord::list_for_session(&db.pool, stale_session.id)
        .await
        .unwrap();
    assert_eq!(stale_rows[0].bound_queued_message_id, None);
    assert_eq!(
        SessionQueuedMessage::find_by_id(&db.pool, stale_slot.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        QueuedMessageState::Pasted
    );
}

#[tokio::test]
async fn paste_ack_matcher_excludes_executor_linked_native_records() {
    let temp = TempDir::new().unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, temp.path()).await;
    let sid = "44444444-4444-4444-8444-444444444444";
    let cwd = effective_cwd(&workspace, &session).unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();
    let native_file = register_native_file(&db, workspace.id, sid).await;
    let slot = pasted_slot(&db, session.id, sid, "linked prompt").await;
    let process_id = create_coding_turn(&db, session.id, "linked prompt").await;
    ExecutionNativeLink::insert(&db.pool, process_id, "executor-linked-user")
        .await
        .unwrap();
    let recorded_at = slot.pasted_at.unwrap() + ChronoDuration::seconds(1);

    CliNativeRecord::import_batch(
        &db.pool,
        native_file.id,
        &[import_record(
            sid,
            0,
            "executor-linked-user",
            "linked prompt",
            recorded_at,
        )],
        &cursor(1),
    )
    .await
    .unwrap();

    let rows = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].linked_execution_process_id, Some(process_id));
    assert_eq!(rows[0].bound_queued_message_id, None);
    let unacked_slot = SessionQueuedMessage::find_by_id(&db.pool, slot.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unacked_slot.state, QueuedMessageState::Pasted);
    assert!(unacked_slot.acked_at.is_none());
}

#[test]
fn cli_session_kind_classification_fails_open_to_main() {
    assert_eq!(
        CliSessionKind::from_entrypoint(Some("cli")),
        CliSessionKind::Main
    );
    assert_eq!(CliSessionKind::from_entrypoint(None), CliSessionKind::Main);
    assert_eq!(
        CliSessionKind::from_entrypoint(Some("totally-new-thing")),
        CliSessionKind::Main
    );
    assert_eq!(
        CliSessionKind::from_entrypoint(Some("sdk-cli")),
        CliSessionKind::Subagent
    );
    assert_eq!(
        CliSessionKind::from_entrypoint(Some("sdk-py")),
        CliSessionKind::Subagent
    );
}

#[test]
fn session_preview_skips_malformed_lines_within_its_scan_bound() {
    let temp = TempDir::new().unwrap();
    let sid = "91919191-9191-4919-8919-919191919191";
    let path = temp.path().join(format!("{sid}.jsonl"));
    fs::write(
        &path,
        format!(
            "not-json\n{}",
            native_user_record(
                sid,
                "preview-user",
                "usable preview",
                "2026-07-20T20:00:00Z"
            )
        ),
    )
    .unwrap();

    let preview = read_session_preview(&path, sid);
    assert_eq!(
        preview.first_prompt_snippet.as_deref(),
        Some("usable preview")
    );
    assert_eq!(preview.kind, CliSessionKind::Main);
}

#[test]
fn session_preview_reads_entrypoint_from_bookkeeping_before_prompt() {
    let temp = TempDir::new().unwrap();
    let sid = "92929292-9292-4929-8929-929292929292";
    let path = temp.path().join(format!("{sid}.jsonl"));
    let attachment = serde_json::json!({
        "type": "attachment",
        "sessionId": sid,
        "entrypoint": "sdk-py"
    });
    fs::write(
        &path,
        format!(
            "{attachment}\n{}",
            native_user_record(
                sid,
                "preview-user",
                "usable preview",
                "2026-07-20T20:00:00Z"
            )
        ),
    )
    .unwrap();

    let preview = read_session_preview(&path, sid);
    assert_eq!(preview.kind, CliSessionKind::Subagent);
    assert_eq!(
        preview.first_prompt_snippet.as_deref(),
        Some("usable preview")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn read_only_fixture_backfill_is_complete_and_idempotent() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    fs::create_dir_all(&projects_dir).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let native_file = native_dir.join(format!("{FIXTURE_SID}.jsonl"));
    fs::copy(fixture_path(), &native_file).unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, FIXTURE_SID, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();

    fs::set_permissions(&native_file, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&native_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let dir_mtime = fs::metadata(&native_dir).unwrap().modified().unwrap();
    let file_mtime = fs::metadata(&native_file).unwrap().modified().unwrap();
    let names_before = fs::read_dir(&native_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<HashSet<_>>();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    let files = CliNativeFile::list_latest_by_sid(&db.pool, FIXTURE_SID)
        .await
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, files[0].id)
            .await
            .unwrap(),
        94
    );
    assert_eq!(
        CliIngestOutbox::latest_seq(&db.pool, session.id)
            .await
            .unwrap(),
        94
    );

    // The same full discovery/backfill path is idempotent.
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, files[0].id)
            .await
            .unwrap(),
        94
    );
    assert_eq!(
        CliIngestOutbox::latest_seq(&db.pool, session.id)
            .await
            .unwrap(),
        94
    );
    let snapshot = service.snapshot(session.id).await.unwrap();
    assert_eq!(snapshot.forks.len(), 1);
    assert!(snapshot.entries.iter().any(|entry| {
        matches!(entry.origin, NativeFeedOrigin::Cli)
            && matches!(
                entry.normalized_entry.entry_type,
                executors::logs::NormalizedEntryType::UserMessage
            )
    }));

    let names_after = fs::read_dir(&native_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<HashSet<_>>();
    assert_eq!(names_after, names_before);
    assert_eq!(
        fs::metadata(&native_dir).unwrap().modified().unwrap(),
        dir_mtime
    );
    assert_eq!(
        fs::metadata(&native_file).unwrap().modified().unwrap(),
        file_mtime
    );

    // Restore permissions only after all zero-write assertions so TempDir can
    // clean itself up on platforms that require directory write permission.
    fs::set_permissions(&native_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&native_file, fs::Permissions::from_mode(0o644)).unwrap();
}

#[tokio::test]
async fn large_backfill_imports_across_bounded_line_batches() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "10101010-1010-4010-8010-101010101010";
    let content = (0..300)
        .map(|index| {
            native_user_record(
                sid,
                &format!("batched-{index}"),
                &format!("line {index}"),
                "2026-07-20T20:00:00Z",
            )
        })
        .collect::<String>();
    fs::write(native_dir.join(format!("{sid}.jsonl")), content).unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(
        db.clone(),
        projects_dir.clone(),
    ));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    let file = CliNativeFile::list_latest_by_sid(&db.pool, sid)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, file.id)
            .await
            .unwrap(),
        300
    );
    assert_eq!(
        CliIngestOutbox::latest_seq(&db.pool, session.id)
            .await
            .unwrap(),
        300
    );

    let mut updates = service.subscribe();
    let shutdown = CancellationToken::new();
    let publisher = tokio::spawn(service.clone().run_publisher(shutdown.child_token()));
    match tokio::time::timeout(Duration::from_secs(5), updates.recv())
        .await
        .expect("publisher did not drain batched backfill")
        .unwrap()
    {
        NativeFeedUpdate::RecordsAppended {
            session_id,
            seq,
            revision,
        } => {
            assert_eq!(session_id, session.id);
            assert_eq!(seq, 300);
            assert_eq!(revision, 0);
        }
        NativeFeedUpdate::RevisionInvalidated { .. } => {
            panic!("ordinary backfill should not invalidate its revision")
        }
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), updates.recv())
            .await
            .is_err(),
        "one drain cycle must publish one coalesced append"
    );
    shutdown.cancel();
    publisher.await.unwrap();
    assert_eq!(
        CliIngestOutbox::published_seq(&db.pool, session.id)
            .await
            .unwrap(),
        300
    );

    let restarted = Arc::new(ClaudeTranscriptIngest::new(db, projects_dir));
    let mut restarted_updates = restarted.subscribe();
    let restarted_shutdown = CancellationToken::new();
    let restarted_publisher = tokio::spawn(
        restarted
            .clone()
            .run_publisher(restarted_shutdown.child_token()),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), restarted_updates.recv())
            .await
            .is_err(),
        "persisted publisher watermark must suppress restart history drain"
    );
    restarted_shutdown.cancel();
    restarted_publisher.await.unwrap();
}

#[tokio::test]
async fn prune_removes_outbox_rows_for_a_previous_session_owner() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, previous_session) = create_workspace_and_session(&db, &workspace_root).await;
    let current_session = create_session(&db, workspace.id).await;
    let cwd = effective_cwd(&workspace, &previous_session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "14141414-1414-4414-8414-141414141414";
    fs::write(
        native_dir.join(format!("{sid}.jsonl")),
        native_user_record(sid, "owner-change", "move me", "2026-07-20T20:00:00Z"),
    )
    .unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, previous_session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();
    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    ClaudeSessionLink::assign_manual(&db.pool, sid, current_session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        CliIngestOutbox::prune_superseded(&db.pool).await.unwrap(),
        1
    );

    let previous_count =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM cli_ingest_outbox WHERE session_id = ?")
            .bind(previous_session.id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let current_count =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM cli_ingest_outbox WHERE session_id = ?")
            .bind(current_session.id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(previous_count, 0);
    assert_eq!(current_count, 1);
}

#[tokio::test]
async fn event_arriving_during_import_triggers_immediate_path_rescan() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "11101010-1010-4010-8010-101010101010";
    let native_file = native_dir.join(format!("{sid}.jsonl"));
    let first = native_user_record(sid, "before-pending", "before", "2026-07-20T20:00:00Z");
    fs::write(&native_file, &first).unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    let context = DirectoryContext {
        workspace_id: workspace.id,
        cwd,
    };
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    *service.path_import_barrier.lock().await = Some(barrier.clone());
    let import_service = service.clone();
    let import_path = native_file.clone();
    let import_context = context.clone();
    let first_import = tokio::spawn(async move {
        import_service
            .process_native_path(&import_path, &import_context, false)
            .await
    });

    // The first pass has completed its database transaction but still owns
    // the path. Append and deliver another event in that exact window.
    barrier.wait().await;
    let second = native_user_record(sid, "after-pending", "after", "2026-07-20T20:00:01Z");
    fs::write(&native_file, format!("{first}{second}")).unwrap();
    service
        .process_native_path(&native_file, &context, false)
        .await
        .unwrap();
    barrier.wait().await;
    first_import.await.unwrap().unwrap();

    let file = CliNativeFile::list_latest_by_sid(&db.pool, sid)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, file.id)
            .await
            .unwrap(),
        2
    );
    let snapshot = service.snapshot(session.id).await.unwrap();
    assert!(
        snapshot
            .entries
            .iter()
            .any(|entry| entry.uuid.as_deref() == Some("after-pending"))
    );
}

#[tokio::test]
async fn unmatched_sid_is_imported_raw_before_manual_assignment() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "11111111-1111-4111-8111-111111111111";
    let native_file = native_dir.join(format!("{sid}.jsonl"));
    fs::write(
        &native_file,
        format!(
            "{{\"type\":\"user\",\"sessionId\":\"{sid}\",\"uuid\":\"cli-user\",\"timestamp\":\"2026-07-20T20:00:00Z\",\"message\":{{\"role\":\"user\",\"content\":\"from cli\"}}}}\n"
        ),
    )
    .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    assert!(
        ClaudeSessionLink::find(&db.pool, sid)
            .await
            .unwrap()
            .is_none()
    );
    let files = CliNativeFile::list_latest_by_sid(&db.pool, sid)
        .await
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, files[0].id)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        CliIngestOutbox::latest_seq(&db.pool, session.id)
            .await
            .unwrap(),
        0
    );
    assert!(
        service
            .snapshot(session.id)
            .await
            .unwrap()
            .entries
            .is_empty()
    );
    let unassigned = service.list_unassigned(workspace.id).await.unwrap();
    assert_eq!(unassigned.len(), 1);
    assert_eq!(unassigned[0].claude_session_id, sid);
    assert_eq!(
        unassigned[0].first_prompt_snippet.as_deref(),
        Some("from cli")
    );

    service.assign_manual(sid, session.id).await.unwrap();
    let link = ClaudeSessionLink::find(&db.pool, sid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(link.bound_via, ClaudeSessionBoundVia::Manual);
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, files[0].id)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        CliIngestOutbox::latest_seq(&db.pool, session.id)
            .await
            .unwrap(),
        1
    );
    assert_eq!(service.snapshot(session.id).await.unwrap().entries.len(), 1);
}

#[tokio::test]
async fn sidechain_line_in_tracked_file_is_persisted_but_not_rendered() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "13131313-1313-4313-8313-131313131313";
    let raw = format!(
        "{}\n",
        serde_json::json!({
            "type": "user",
            "sessionId": sid,
            "uuid": "sidechain-user",
            "isSidechain": true,
            "timestamp": "2026-07-20T20:00:00Z",
            "message": { "role": "user", "content": "hidden agent work" }
        })
    );
    fs::write(native_dir.join(format!("{sid}.jsonl")), &raw).unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    let rows = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].disposition,
        CliNativeRecordDisposition::Sidechain.as_str()
    );
    assert_eq!(rows[0].raw, raw.trim_end());
    assert!(
        service
            .snapshot(session.id)
            .await
            .unwrap()
            .entries
            .is_empty()
    );
}

#[tokio::test]
async fn manual_assignment_republishes_raw_history_after_session_cascade() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, deleted_session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &deleted_session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "12121212-1212-4212-8212-121212121212";
    let native_file = native_dir.join(format!("{sid}.jsonl"));
    fs::write(
        &native_file,
        native_user_record(sid, "surviving-record", "survives", "2026-07-20T20:00:00Z"),
    )
    .unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, deleted_session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    let file = CliNativeFile::list_latest_by_sid(&db.pool, sid)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, file.id)
            .await
            .unwrap(),
        1
    );

    sqlx::query("DELETE FROM sessions WHERE id = ?")
        .bind(deleted_session.id)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(
        ClaudeSessionLink::find(&db.pool, sid)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, file.id)
            .await
            .unwrap(),
        1
    );

    let replacement_session = create_session(&db, workspace.id).await;
    service
        .assign_manual(sid, replacement_session.id)
        .await
        .unwrap();

    let snapshot = service.snapshot(replacement_session.id).await.unwrap();
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(
        snapshot.entries[0].uuid.as_deref(),
        Some("surviving-record")
    );
    assert_eq!(
        CliIngestOutbox::latest_seq(&db.pool, replacement_session.id)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn executor_precedence_repoints_history_and_invalidates_both_feeds() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, original_session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &original_session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "13131313-1313-4313-8313-131313131313";
    fs::write(
        native_dir.join(format!("{sid}.jsonl")),
        native_user_record(sid, "repointed-record", "move me", "2026-07-20T20:00:00Z"),
    )
    .unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, original_session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        service
            .snapshot(original_session.id)
            .await
            .unwrap()
            .entries
            .len(),
        1
    );

    let executor_session = create_session(&db, workspace.id).await;
    let process_id = create_coding_turn(&db, executor_session.id, "move me").await;
    CodingAgentTurn::update_agent_session_id(&db.pool, process_id, sid)
        .await
        .unwrap();
    let mut updates = service.subscribe();

    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    let mut invalidated = HashSet::new();
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(5), updates.recv())
            .await
            .expect("both feeds should be invalidated")
            .unwrap()
        {
            NativeFeedUpdate::RevisionInvalidated { session_id, .. } => {
                invalidated.insert(session_id);
            }
            NativeFeedUpdate::RecordsAppended { .. } => {
                panic!("publisher is not running in this test")
            }
        }
    }
    assert_eq!(
        invalidated,
        HashSet::from([original_session.id, executor_session.id])
    );
    assert!(
        service
            .snapshot(original_session.id)
            .await
            .unwrap()
            .entries
            .is_empty()
    );
    let moved = service.snapshot(executor_session.id).await.unwrap();
    assert_eq!(moved.entries.len(), 1);
    assert_eq!(moved.entries[0].uuid.as_deref(), Some("repointed-record"));
}

#[tokio::test]
async fn executor_sid_links_and_origins_use_durable_identity() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;

    let process_id = Uuid::new_v4();
    let action = ExecutorAction::new(
        ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
            prompt: "app prompt".to_string(),
            executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
            working_dir: None,
        }),
        None,
    );
    ExecutionProcess::create(
        &db.pool,
        &CreateExecutionProcess {
            session_id: session.id,
            executor_action: action,
            run_reason: ExecutionProcessRunReason::CodingAgent,
        },
        process_id,
        &[],
    )
    .await
    .unwrap();
    CodingAgentTurn::create(
        &db.pool,
        &CreateCodingAgentTurn {
            execution_process_id: process_id,
            prompt: Some("app prompt".to_string()),
        },
        Uuid::new_v4(),
    )
    .await
    .unwrap();
    let sid = "22222222-2222-4222-8222-222222222222";
    CodingAgentTurn::update_agent_session_id(&db.pool, process_id, sid)
        .await
        .unwrap();
    ExecutionNativeLink::insert(&db.pool, process_id, "executor-assistant")
        .await
        .unwrap();

    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let native_file = native_dir.join(format!("{sid}.jsonl"));
    let recorded_at =
        (Utc::now() + ChronoDuration::seconds(1)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let user = serde_json::json!({
        "type": "user",
        "sessionId": sid,
        "uuid": "app-user",
        "timestamp": recorded_at,
        "message": { "role": "user", "content": "app prompt" }
    });
    let assistant = serde_json::json!({
        "type": "assistant",
        "sessionId": sid,
        "uuid": "executor-assistant",
        "parentUuid": "app-user",
        "timestamp": (Utc::now() + ChronoDuration::seconds(2))
            .to_rfc3339_opts(SecondsFormat::Millis, true),
        "message": { "role": "assistant", "content": [{"type": "text", "text": "done"}] }
    });
    fs::write(&native_file, format!("{user}\n{assistant}\n")).unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    let link = ClaudeSessionLink::find(&db.pool, sid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(link.bound_via, ClaudeSessionBoundVia::Executor);
    assert_eq!(link.session_id, session.id);

    let rows = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap();
    let user_row = rows
        .iter()
        .find(|row| row.uuid.as_deref() == Some("app-user"))
        .unwrap();
    assert!(user_row.bound_turn_execution_process_id.is_some());
    let assistant_row = rows
        .iter()
        .find(|row| row.uuid.as_deref() == Some("executor-assistant"))
        .unwrap();
    assert_eq!(assistant_row.linked_execution_process_id, Some(process_id));

    let snapshot = service.snapshot(session.id).await.unwrap();
    assert!(snapshot.entries.iter().any(|entry| {
        entry.uuid.as_deref() == Some("app-user") && entry.origin == NativeFeedOrigin::App
    }));
    assert!(snapshot.entries.iter().any(|entry| {
        entry.uuid.as_deref() == Some("executor-assistant")
            && entry.origin == NativeFeedOrigin::Executor
            && entry.linked_execution_process_id == Some(process_id)
    }));
}

#[tokio::test]
async fn same_prompt_hours_after_dispatch_remains_cli_origin() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let sid = "23232323-2323-4323-8323-232323232323";
    let process_id = create_coding_turn(&db, session.id, "continue").await;
    CodingAgentTurn::update_agent_session_id(&db.pool, process_id, sid)
        .await
        .unwrap();
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let much_later =
        (Utc::now() + ChronoDuration::hours(2)).to_rfc3339_opts(SecondsFormat::Millis, true);
    fs::write(
        native_dir.join(format!("{sid}.jsonl")),
        native_user_record(sid, "later-cli", "continue", &much_later),
    )
    .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db, projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    let entry = service
        .snapshot(session.id)
        .await
        .unwrap()
        .entries
        .into_iter()
        .find(|entry| entry.uuid.as_deref() == Some("later-cli"))
        .unwrap();
    assert_eq!(entry.origin, NativeFeedOrigin::Cli);
}

#[tokio::test]
async fn native_link_after_import_reclassifies_origin_and_invalidates_feed() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "28282828-2828-4828-8828-282828282828";
    let assistant = serde_json::json!({
        "type": "assistant",
        "sessionId": sid,
        "uuid": "linked-after-import",
        "timestamp": "2026-07-20T20:00:00Z",
        "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": "late identity"}]
        }
    });
    fs::write(
        native_dir.join(format!("{sid}.jsonl")),
        format!("{assistant}\n"),
    )
    .unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();
    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        service.snapshot(session.id).await.unwrap().entries[0].origin,
        NativeFeedOrigin::Cli
    );

    let native_link_updates = super::native_link_events().subscribe();
    let shutdown = CancellationToken::new();
    let listener = tokio::spawn(
        service
            .clone()
            .run_native_link_invalidation(native_link_updates, shutdown.child_token()),
    );
    let mut feed_updates = service.subscribe();
    let process_id = create_coding_turn(&db, session.id, "executor output").await;
    assert!(
        crate::services::execution_process::persist_native_link_with_retry(
            &db,
            process_id,
            "linked-after-import",
        )
        .await
    );

    match tokio::time::timeout(Duration::from_secs(5), feed_updates.recv())
        .await
        .expect("late link did not invalidate the feed")
        .unwrap()
    {
        NativeFeedUpdate::RevisionInvalidated { session_id, .. } => {
            assert_eq!(session_id, session.id);
        }
        NativeFeedUpdate::RecordsAppended { .. } => panic!("publisher is not running"),
    }
    let snapshot = service.snapshot(session.id).await.unwrap();
    assert_eq!(snapshot.entries[0].origin, NativeFeedOrigin::Executor);
    assert_eq!(
        snapshot.entries[0].linked_execution_process_id,
        Some(process_id)
    );

    shutdown.cancel();
    listener.await.unwrap();
}

#[tokio::test]
async fn recent_app_dispatch_prefers_the_newest_matching_turn() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let sid = "24242424-2424-4424-8424-242424242424";
    let older_process = create_coding_turn(&db, session.id, "same prompt").await;
    let newer_process = create_coding_turn(&db, session.id, "same prompt").await;
    CodingAgentTurn::update_agent_session_id(&db.pool, newer_process, sid)
        .await
        .unwrap();
    let reference = Utc::now();
    sqlx::query("UPDATE coding_agent_turns SET created_at = ? WHERE execution_process_id = ?")
        .bind(reference - ChronoDuration::minutes(5))
        .bind(older_process)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE coding_agent_turns SET created_at = ? WHERE execution_process_id = ?")
        .bind(reference - ChronoDuration::minutes(1))
        .bind(newer_process)
        .execute(&db.pool)
        .await
        .unwrap();
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    fs::write(
        native_dir.join(format!("{sid}.jsonl")),
        native_user_record(
            sid,
            "recent-app-user",
            "same prompt",
            &reference.to_rfc3339_opts(SecondsFormat::Millis, true),
        ),
    )
    .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    let row = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.uuid.as_deref() == Some("recent-app-user"))
        .unwrap();
    assert_eq!(row.bound_turn_execution_process_id, Some(newer_process));
    assert_eq!(
        service.snapshot(session.id).await.unwrap().entries[0].origin,
        NativeFeedOrigin::App
    );
}

#[tokio::test]
async fn prompt_fallback_skips_turn_with_uuid_linked_native_record() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let sid = "24545454-2454-4454-8454-245454545454";
    let older_process = create_coding_turn(&db, session.id, "same prompt").await;
    let newer_process = create_coding_turn(&db, session.id, "same prompt").await;
    CodingAgentTurn::update_agent_session_id(&db.pool, newer_process, sid)
        .await
        .unwrap();
    let reference = Utc::now();
    sqlx::query("UPDATE coding_agent_turns SET created_at = ? WHERE execution_process_id = ?")
        .bind(reference - ChronoDuration::minutes(5))
        .bind(older_process)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE coding_agent_turns SET created_at = ? WHERE execution_process_id = ?")
        .bind(reference - ChronoDuration::minutes(1))
        .bind(newer_process)
        .execute(&db.pool)
        .await
        .unwrap();
    ExecutionNativeLink::insert(&db.pool, newer_process, "newer-executor-native")
        .await
        .unwrap();

    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let assistant = serde_json::json!({
        "type": "assistant",
        "sessionId": sid,
        "uuid": "newer-executor-native",
        "timestamp": reference.to_rfc3339_opts(SecondsFormat::Millis, true),
        "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": "executor evidence"}]
        }
    });
    let user = native_user_record(
        sid,
        "fallback-user",
        "same prompt",
        &reference.to_rfc3339_opts(SecondsFormat::Millis, true),
    );
    fs::write(
        native_dir.join(format!("{sid}.jsonl")),
        format!("{assistant}\n{user}"),
    )
    .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    let user_row = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.uuid.as_deref() == Some("fallback-user"))
        .unwrap();
    assert_eq!(
        user_row.bound_turn_execution_process_id,
        Some(older_process)
    );
}

#[tokio::test]
async fn timestampless_user_record_uses_import_clock_for_prompt_binding() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let sid = "25252525-2525-4525-8525-252525252525";
    let process_id = create_coding_turn(&db, session.id, "no timestamp").await;
    CodingAgentTurn::update_agent_session_id(&db.pool, process_id, sid)
        .await
        .unwrap();
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let record = serde_json::json!({
        "type": "user",
        "sessionId": sid,
        "uuid": "timestampless-user",
        "message": { "role": "user", "content": "no timestamp" }
    });
    fs::write(
        native_dir.join(format!("{sid}.jsonl")),
        format!("{record}\n"),
    )
    .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db, projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    let entry = service
        .snapshot(session.id)
        .await
        .unwrap()
        .entries
        .into_iter()
        .find(|entry| entry.uuid.as_deref() == Some("timestampless-user"))
        .unwrap();
    assert_eq!(entry.origin, NativeFeedOrigin::App);
}

#[tokio::test]
async fn ordinary_outbox_constraint_failure_rolls_back_for_scan_retry() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let first_sid = "26262626-2626-4626-8626-262626262626";
    fs::write(
        native_dir.join(format!("{first_sid}.jsonl")),
        native_user_record(first_sid, "first", "first", "2026-07-20T20:00:00Z"),
    )
    .unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, first_sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();
    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    // This secondary constraint models any unexpected outbox invariant. A
    // strict append must abort the raw-record/cursor transaction rather than
    // silently accepting a partially published import.
    sqlx::query(
        "CREATE UNIQUE INDEX test_outbox_line_seq ON cli_ingest_outbox(session_id, line_seq)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let retry_sid = "27272727-2727-4727-8727-272727272727";
    fs::write(
        native_dir.join(format!("{retry_sid}.jsonl")),
        native_user_record(retry_sid, "retry", "retry", "2026-07-20T20:00:01Z"),
    )
    .unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, retry_sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    let retry_file = CliNativeFile::list_latest_by_sid(&db.pool, retry_sid)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, retry_file.id)
            .await
            .unwrap(),
        0
    );
    assert_eq!(retry_file.cursor_offset, 0);

    sqlx::query("DROP INDEX test_outbox_line_seq")
        .execute(&db.pool)
        .await
        .unwrap();
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, retry_file.id)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        CliIngestOutbox::latest_seq(&db.pool, session.id)
            .await
            .unwrap(),
        2
    );
}

#[cfg(target_os = "linux")]
struct RestoreIngestFixture {
    _root: TempDir,
    service: Arc<ClaudeTranscriptIngest>,
    session_id: Uuid,
    sid: String,
    transcript: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
impl RestoreIngestFixture {
    async fn import_and_restore(replacement_prompt: &str, link_original_user: bool) -> Self {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        use db::models::execution_process::ExecutionProcessStatus;
        use utils::claude_transcript_restore::ConversationLock;

        let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let root = tempfile::tempdir_in(scratch).unwrap();
        let home = root.path().join("home");
        let config = home.join(".claude");
        let projects = config.join("projects");
        let cwd = root.path().join("worktree").to_path_buf();
        fs::create_dir(&cwd).unwrap();
        let project = store_dir(&projects, &cwd);
        fs::create_dir_all(&project).unwrap();
        for dir in [&projects, &project] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }

        let db = test_db().await;
        let (_, session) = create_workspace_and_session(&db, &cwd).await;
        let sid = Uuid::new_v4().to_string();
        let transcript = project.join(format!("{sid}.jsonl"));
        let user = native_user_record(&sid, "original-user", "pane prompt", "2026-07-20T20:00:00Z");
        let assistant = serde_json::json!({
            "type": "assistant",
            "sessionId": sid,
            "uuid": "original-assistant",
            "parentUuid": "original-user",
            "timestamp": "2026-07-20T20:00:01Z",
            "message": { "role": "assistant", "content": [{ "type": "text", "text": "done" }] }
        });
        let bytes = format!("{user}{assistant}\n");
        fs::write(&transcript, &bytes).unwrap();
        fs::set_permissions(&transcript, fs::Permissions::from_mode(0o600)).unwrap();
        ClaudeSessionLink::assign_manual(&db.pool, &sid, session.id, &cwd.to_string_lossy())
            .await
            .unwrap()
            .unwrap();
        let prompt = if link_original_user {
            "pane prompt"
        } else {
            "unrelated running prompt"
        };
        let process = create_coding_turn(&db, session.id, prompt).await;
        if link_original_user {
            ExecutionNativeLink::insert(&db.pool, process, "original-user")
                .await
                .unwrap();
        }
        let service = Arc::new(ClaudeTranscriptIngest::new_with_probe(
            db.clone(),
            projects,
            Arc::new(StaticWriterProbe(writer_report(
                false,
                Some(false),
                SidEvidence::Unknown,
                Some(false),
            ))),
        ));
        let fixture = Self {
            _root: root,
            service,
            session_id: session.id,
            sid,
            transcript,
        };
        assert_eq!(fixture.reconcile().await, 2);
        assert_eq!(fixture.foreign_writer_seen_at().await, None);
        if link_original_user {
            let rows = CliNativeRecord::list_for_session(&db.pool, session.id)
                .await
                .unwrap();
            assert_eq!(rows[0].linked_execution_process_id, Some(process));
        }
        ExecutionProcess::update_completion(
            &db.pool,
            process,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();

        let decoder = utils::shell::resolve_executable_path("zstd")
            .await
            .expect("zstd on PATH");
        let archive = fixture.transcript.with_extension("jsonl.zst");
        let record = fixture.transcript.with_extension("jsonl.zst.meta");
        let lock = ConversationLock::try_acquire_for_current_user(
            &home,
            Some(&config),
            &cwd,
            &fixture.sid,
        )
        .unwrap();
        let user = native_user_record(
            &fixture.sid,
            "original-user",
            replacement_prompt,
            "2026-07-20T20:00:00Z",
        );
        let bytes = format!("{user}{assistant}\n");
        fs::write(&fixture.transcript, &bytes).unwrap();
        let output = std::process::Command::new(&decoder)
            .args(["-q", "-o"])
            .arg(&archive)
            .arg(&fixture.transcript)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // Hold the old inode open until restore publishes the replacement.
        let original = fs::File::open(&fixture.transcript).unwrap();
        let info = original.metadata().unwrap();
        let digest = super::hash_bytes(bytes.as_bytes());
        let mtime_ns = i128::from(info.mtime()) * 1_000_000_000 + i128::from(info.mtime_nsec());
        fs::write(&record, format!(
            "version=1\nnative_id={}\nsha256={digest}\nbytes={}\nuid={}\ngid={}\nmode=0600\nmtime_ns={mtime_ns}\n",
            fixture.sid, bytes.len(), info.uid(), info.gid(),
        )).unwrap();
        for path in [&archive, &record] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        fs::remove_file(&fixture.transcript).unwrap();
        lock.prepare_before(
            None,
            &decoder,
            &CancellationToken::new(),
            Some(std::time::Instant::now() + Duration::from_secs(5)),
        )
        .unwrap();
        assert_ne!(fs::metadata(&fixture.transcript).unwrap().ino(), info.ino());
        assert_eq!(fs::read(&fixture.transcript).unwrap(), bytes.as_bytes());
        assert!(!archive.exists() && !record.exists());
        fixture
    }

    async fn reconcile(&self) -> u64 {
        let counts = tokio::time::timeout(
            Duration::from_secs(5),
            self.service
                .reconcile_registry(false, CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(counts.failed_files, 0);
        counts.records
    }

    async fn foreign_writer_seen_at(&self) -> Option<chrono::DateTime<Utc>> {
        ClaudeSessionLink::find(&self.service.db.pool, &self.sid)
            .await
            .unwrap()
            .unwrap()
            .foreign_writer_seen_at
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn identical_restore_preserves_ingest_records_and_foreign_writer_marker() {
    let fixture = RestoreIngestFixture::import_and_restore("pane prompt", false).await;
    let pool = &fixture.service.db.pool;
    let session = fixture.session_id;
    let mut updates = fixture.service.subscribe();
    let before = fixture.foreign_writer_seen_at().await;
    let rows = CliNativeRecord::list_for_session(pool, session)
        .await
        .unwrap();
    let logical = |rows: &[db::models::cli_native_record::SessionNativeRecord]| {
        rows.iter()
            .map(|row| (row.line_seq, row.uuid.clone(), row.raw.clone()))
            .collect::<Vec<_>>()
    };
    let outbox = CliIngestOutbox::find_after(pool, session, 0, 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(outbox.len(), rows.len());
    assert_eq!(fixture.reconcile().await, 2);
    assert!(
        matches!(updates.try_recv().unwrap(), NativeFeedUpdate::RevisionInvalidated { session_id, .. } if session_id == session)
    );
    fixture.service.prune_outbox_if_pending().await;

    let restored = CliNativeRecord::list_for_session(pool, session)
        .await
        .unwrap();
    assert_eq!(logical(&restored), logical(&rows));
    let file = CliNativeFile::list_latest_by_sid(pool, &fixture.sid)
        .await
        .unwrap();
    assert_eq!(file.len(), 1);
    let file = &file[0];
    assert_eq!(file.generation, rows[0].generation + 1);
    assert_eq!(
        CliNativeRecord::count_for_file(pool, file.id)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        CliNativeRecord::count_for_file(pool, rows[0].file_id)
            .await
            .unwrap(),
        0
    );
    let restored_outbox = CliIngestOutbox::find_after(pool, session, 0, 10)
        .await
        .unwrap();
    assert_eq!(restored_outbox.len(), outbox.len());
    for (restored, prior) in restored_outbox.iter().zip(outbox) {
        assert_eq!(restored.file_id, file.id);
        assert_eq!(restored.line_seq, prior.line_seq);
        assert!(restored.seq > prior.seq);
    }
    assert_eq!(
        fixture.foreign_writer_seen_at().await,
        before,
        "identical restore marked a foreign writer"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_edited_user_record_in_a_restore_sets_the_ingest_marker() {
    let fixture = RestoreIngestFixture::import_and_restore("pane edit!!", false).await;
    assert_eq!(fixture.foreign_writer_seen_at().await, None);
    assert_eq!(fixture.reconcile().await, 2);
    assert!(fixture.foreign_writer_seen_at().await.is_some());

    let rows = CliNativeRecord::list_for_session(&fixture.service.db.pool, fixture.session_id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].uuid.as_deref(), Some("original-user"));
    let record: serde_json::Value = serde_json::from_str(&rows[0].raw).unwrap();
    assert_eq!(record["message"]["content"], "pane edit!!");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_edited_executor_user_record_with_the_same_uuid_sets_the_ingest_marker() {
    let fixture = RestoreIngestFixture::import_and_restore("pane edit!!", true).await;
    assert_eq!(fixture.foreign_writer_seen_at().await, None);
    assert_eq!(fixture.reconcile().await, 2);
    assert!(fixture.foreign_writer_seen_at().await.is_some());

    let rows = CliNativeRecord::list_for_session(&fixture.service.db.pool, fixture.session_id)
        .await
        .unwrap();
    assert_eq!(rows[0].uuid.as_deref(), Some("original-user"));
    let record: serde_json::Value = serde_json::from_str(&rows[0].raw).unwrap();
    assert_eq!(record["message"]["content"], "pane edit!!");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn executor_turns_appended_before_restore_ingest_keep_their_attribution() {
    use std::io::Write;

    use db::models::execution_process::ExecutionProcessStatus;

    let fixture = RestoreIngestFixture::import_and_restore("pane prompt", false).await;
    assert_eq!(fixture.foreign_writer_seen_at().await, None);
    let db = &fixture.service.db;
    let linked_uuid = "new-executor-linked-user";
    let prompt_uuid = "new-executor-prompt-user";
    let linked_prompt = "linked executor prompt";
    let matched_prompt = "matched executor prompt";
    let linked_process = create_coding_turn(db, fixture.session_id, linked_prompt).await;
    let matched_process = create_coding_turn(db, fixture.session_id, matched_prompt).await;
    ExecutionNativeLink::insert(&db.pool, linked_process, linked_uuid)
        .await
        .unwrap();

    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&fixture.transcript)
        .unwrap();
    let recorded_at = (Utc::now() + ChronoDuration::seconds(1)).to_rfc3339();
    for (uuid, prompt) in [(linked_uuid, linked_prompt), (prompt_uuid, matched_prompt)] {
        file.write_all(native_user_record(&fixture.sid, uuid, prompt, &recorded_at).as_bytes())
            .unwrap();
    }
    drop(file);
    for process in [linked_process, matched_process] {
        ExecutionProcess::update_completion(
            &db.pool,
            process,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
    }

    assert_eq!(fixture.reconcile().await, 4);
    assert_eq!(fixture.foreign_writer_seen_at().await, None);
    let rows = CliNativeRecord::list_for_session(&db.pool, fixture.session_id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[2].uuid.as_deref(), Some(linked_uuid));
    assert_eq!(rows[2].linked_execution_process_id, Some(linked_process));
    assert_eq!(rows[2].bound_turn_execution_process_id, None);
    assert_eq!(rows[3].uuid.as_deref(), Some(prompt_uuid));
    assert_eq!(
        rows[3].bound_turn_execution_process_id,
        Some(matched_process)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_new_foreign_turn_after_restore_sets_the_ingest_marker() {
    use std::io::Write;

    let fixture = RestoreIngestFixture::import_and_restore("pane prompt", false).await;
    assert_eq!(fixture.reconcile().await, 2);
    let before = fixture.foreign_writer_seen_at().await;
    let uuid = "new-foreign-user";
    let turn = native_user_record(
        &fixture.sid,
        uuid,
        "new foreign prompt",
        &Utc::now().to_rfc3339(),
    );
    fs::OpenOptions::new()
        .append(true)
        .open(&fixture.transcript)
        .unwrap()
        .write_all(turn.as_bytes())
        .unwrap();
    assert_eq!(fixture.reconcile().await, 1);
    let seen = fixture.foreign_writer_seen_at().await;
    assert!(
        seen.is_some() && seen > before,
        "new foreign turn must advance the marker"
    );
    let rows = CliNativeRecord::list_for_session(&fixture.service.db.pool, fixture.session_id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows.last().unwrap().uuid.as_deref(), Some(uuid));
    assert_eq!(
        fixture
            .service
            .snapshot(fixture.session_id)
            .await
            .unwrap()
            .health
            .foreign_writer_seen_at,
        seen.map(|time| time.to_rfc3339())
    );
}

#[tokio::test]
async fn staged_truncation_keeps_old_generation_until_replacement_batch_commits() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "33333333-3333-4333-8333-333333333333";
    let native_file = native_dir.join(format!("{sid}.jsonl"));
    fs::write(
        &native_file,
        native_user_record(sid, "before-truncate", "stale", "2026-07-20T20:00:00Z"),
    )
    .unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    let before = service.snapshot(session.id).await.unwrap();
    assert_eq!(before.entries.len(), 1);
    let old_file = CliNativeFile::list_latest_by_sid(&db.pool, sid)
        .await
        .unwrap()
        .pop()
        .unwrap();

    let mut updates = service.subscribe();
    fs::write(&native_file, br#"{"type":"user"#).unwrap();
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    assert!(
        tokio::time::timeout(Duration::from_millis(100), updates.recv())
            .await
            .is_err(),
        "an uncommitted replacement must not invalidate the feed"
    );
    let staged = service.snapshot(session.id).await.unwrap();
    assert_eq!(staged.revision, before.revision);
    assert_eq!(staged.entries.len(), 1);
    assert_eq!(staged.entries[0].uuid.as_deref(), Some("before-truncate"));
    let staged_files = CliNativeFile::list_latest_by_sid(&db.pool, sid)
        .await
        .unwrap();
    assert_eq!(staged_files.len(), 1);
    assert_eq!(staged_files[0].generation, 0);

    fs::write(
        &native_file,
        native_user_record(sid, "after-truncate", "replacement", "2026-07-20T20:01:00Z"),
    )
    .unwrap();
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    let update = tokio::time::timeout(Duration::from_secs(5), updates.recv())
        .await
        .expect("committed replacement did not invalidate the feed")
        .unwrap();
    let invalidated_revision = match update {
        NativeFeedUpdate::RevisionInvalidated {
            session_id,
            revision,
        } => {
            assert_eq!(session_id, session.id);
            revision
        }
        NativeFeedUpdate::RecordsAppended { .. } => {
            panic!("publisher is not running in this test")
        }
    };

    let resnapshot = service.snapshot(session.id).await.unwrap();
    assert_eq!(resnapshot.revision, invalidated_revision);
    assert!(resnapshot.revision > before.revision);
    assert!(resnapshot.seq > before.seq);
    assert_eq!(resnapshot.entries.len(), 1);
    assert_eq!(
        resnapshot.entries[0].uuid.as_deref(),
        Some("after-truncate")
    );
    let files = CliNativeFile::list_latest_by_sid(&db.pool, sid)
        .await
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].generation, 1);
    assert!(
        CliNativeFile::find_by_id(&db.pool, old_file.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        CliNativeRecord::count_for_file(&db.pool, old_file.id)
            .await
            .unwrap(),
        0
    );
}

#[cfg(unix)]
#[tokio::test]
async fn rescan_purge_frees_prompt_binding_for_rewritten_record() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let sid = "34343434-3434-4434-8434-343434343434";
    let process_id = create_coding_turn(&db, session.id, "rewrite prompt").await;
    CodingAgentTurn::update_agent_session_id(&db.pool, process_id, sid)
        .await
        .unwrap();
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let native_file = native_dir.join(format!("{sid}.jsonl"));
    let recorded_at =
        (Utc::now() + ChronoDuration::seconds(1)).to_rfc3339_opts(SecondsFormat::Millis, true);
    fs::write(
        &native_file,
        native_user_record(sid, "before-rewrite", "rewrite prompt", &recorded_at),
    )
    .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    let old_file = CliNativeFile::list_latest_by_sid(&db.pool, sid)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let old_row = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(old_row.bound_turn_execution_process_id, Some(process_id));

    fs::write(
        &native_file,
        native_user_record(sid, "after-rewrite", "rewrite prompt", &recorded_at),
    )
    .unwrap();
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    assert!(
        CliNativeFile::find_by_id(&db.pool, old_file.id)
            .await
            .unwrap()
            .is_none()
    );
    let rows = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].uuid.as_deref(), Some("after-rewrite"));
    assert_eq!(rows[0].bound_turn_execution_process_id, Some(process_id));
    assert_eq!(
        service.snapshot(session.id).await.unwrap().entries[0].origin,
        NativeFeedOrigin::App
    );
}

#[tokio::test]
async fn changed_attachment_with_same_uuid_and_prompt_sets_the_ingest_marker() {
    use db::models::execution_process::ExecutionProcessStatus;

    let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let temp = tempfile::tempdir_in(scratch).unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let sid = "34343434-3434-4434-8434-343434343434";
    let process_id = create_coding_turn(&db, session.id, "rewrite prompt").await;
    CodingAgentTurn::update_agent_session_id(&db.pool, process_id, sid)
        .await
        .unwrap();
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let native_file = native_dir.join(format!("{sid}.jsonl"));
    let recorded_at =
        (Utc::now() + ChronoDuration::seconds(1)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let user_record = |image_data: &str| {
        serde_json::json!({
            "type": "user",
            "sessionId": sid,
            "uuid": "attachment-user",
            "timestamp": recorded_at,
            "message": {
                "role": "user",
                "content": [
                    { "type": "text", "text": "rewrite prompt" },
                    { "type": "image", "source": {
                        "type": "base64", "media_type": "image/png", "data": image_data
                    } }
                ]
            }
        })
        .to_string()
    };
    fs::write(&native_file, format!("{}\n", user_record("AA=="))).unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    let old_row = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(old_row.linked_execution_process_id, None);
    assert_eq!(old_row.bound_turn_execution_process_id, Some(process_id));
    assert_eq!(
        ClaudeSessionLink::find(&db.pool, sid)
            .await
            .unwrap()
            .unwrap()
            .foreign_writer_seen_at,
        None
    );
    ExecutionProcess::update_completion(
        &db.pool,
        process_id,
        ExecutionProcessStatus::Completed,
        Some(0),
    )
    .await
    .unwrap();

    let replacement = user_record("AQ==");
    fs::write(&native_file, format!("{replacement}\n")).unwrap();
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    let rows = CliNativeRecord::list_for_session(&db.pool, session.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_ne!(rows[0].file_id, old_row.file_id);
    assert_eq!(rows[0].uuid, old_row.uuid);
    assert_eq!(rows[0].raw, replacement);
    assert!(
        ClaudeSessionLink::find(&db.pool, sid)
            .await
            .unwrap()
            .unwrap()
            .foreign_writer_seen_at
            .is_some()
    );
    assert_eq!(rows[0].bound_turn_execution_process_id, None);
}

#[tokio::test]
async fn subscribe_during_import_preserves_update_after_snapshot_watermark() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let sid = "44444444-4444-4444-8444-444444444444";
    let native_file = native_dir.join(format!("{sid}.jsonl"));
    let initial = native_user_record(sid, "before-snapshot", "before", "2026-07-20T20:00:00Z");
    fs::write(&native_file, &initial).unwrap();
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, &cwd.to_string_lossy())
        .await
        .unwrap()
        .unwrap();

    let service = Arc::new(ClaudeTranscriptIngest::new(db, projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();

    let mut updates = service.subscribe();
    let shutdown = CancellationToken::new();
    let publisher = tokio::spawn(service.clone().run_publisher(shutdown.child_token()));
    let baseline_update = tokio::time::timeout(Duration::from_secs(5), updates.recv())
        .await
        .expect("publisher did not drain the initial outbox row")
        .unwrap();
    let baseline_seq = match baseline_update {
        NativeFeedUpdate::RecordsAppended {
            session_id,
            seq,
            revision,
        } => {
            assert_eq!(session_id, session.id);
            assert_eq!(revision, 0);
            seq
        }
        NativeFeedUpdate::RevisionInvalidated { .. } => {
            panic!("initial append unexpectedly invalidated the revision")
        }
    };

    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    *service.snapshot_watermark_barrier.lock().await = Some(barrier.clone());
    let snapshot_service = service.clone();
    let snapshot = tokio::spawn(async move { snapshot_service.snapshot(session.id).await });

    // The receiver is already subscribed, and the snapshot has captured its
    // revision/sequence but not read projection rows. Import in that window.
    barrier.wait().await;
    let concurrent = native_user_record(sid, "during-snapshot", "during", "2026-07-20T20:00:01Z");
    fs::write(&native_file, format!("{initial}{concurrent}")).unwrap();
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    barrier.wait().await;

    let snapshot = snapshot.await.unwrap().unwrap();
    *service.snapshot_watermark_barrier.lock().await = None;
    assert_eq!(snapshot.seq, baseline_seq);
    assert!(
        snapshot
            .entries
            .iter()
            .any(|entry| entry.uuid.as_deref() == Some("during-snapshot"))
    );

    let queued_update = tokio::time::timeout(Duration::from_secs(5), updates.recv())
        .await
        .expect("concurrent import was not queued for the subscriber")
        .unwrap();
    match queued_update {
        NativeFeedUpdate::RecordsAppended {
            session_id,
            seq,
            revision,
        } => {
            assert_eq!(session_id, session.id);
            assert_eq!(seq, baseline_seq + 1);
            assert_eq!(revision, snapshot.revision);
            assert!(seq > snapshot.seq);
        }
        NativeFeedUpdate::RevisionInvalidated { .. } => {
            panic!("append unexpectedly invalidated the revision")
        }
    }

    shutdown.cancel();
    publisher.await.unwrap();
}

#[tokio::test]
async fn reconcile_restarts_finished_native_transcript_watcher() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let canonical_dir = fs::canonicalize(&native_dir).unwrap();
    let service = Arc::new(ClaudeTranscriptIngest::new(db, projects_dir));
    let shutdown = CancellationToken::new();

    service
        .reconcile_registry(true, shutdown.child_token())
        .await
        .unwrap();
    let old_task_id = {
        let watchers = service.watchers.lock().await;
        watchers.get(&canonical_dir).unwrap().id()
    };
    {
        let watchers = service.watchers.lock().await;
        watchers.get(&canonical_dir).unwrap().abort();
    }
    for _ in 0..20 {
        if service
            .watchers
            .lock()
            .await
            .get(&canonical_dir)
            .unwrap()
            .is_finished()
        {
            break;
        }
        tokio::task::yield_now().await;
    }

    service
        .reconcile_registry(true, shutdown.child_token())
        .await
        .unwrap();
    let watchers = service.watchers.lock().await;
    let replacement = watchers.get(&canonical_dir).unwrap();
    assert_ne!(replacement.id(), old_task_id);
    assert!(!replacement.is_finished());
    drop(watchers);
    shutdown.cancel();
}

#[tokio::test]
async fn reconcile_removes_watcher_when_workspace_is_archived() {
    let temp = TempDir::new().unwrap();
    let workspace_root = temp.path().join("worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&workspace_root).unwrap();
    let db = test_db().await;
    let (workspace, session) = create_workspace_and_session(&db, &workspace_root).await;
    let cwd = effective_cwd(&workspace, &session).unwrap();
    let native_dir = store_dir(&projects_dir, &cwd);
    fs::create_dir_all(&native_dir).unwrap();
    let canonical_dir = fs::canonicalize(&native_dir).unwrap();
    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir));
    let shutdown = CancellationToken::new();

    service
        .reconcile_registry(true, shutdown.child_token())
        .await
        .unwrap();
    assert!(service.watchers.lock().await.contains_key(&canonical_dir));
    assert!(
        service
            .directories
            .read()
            .await
            .contains_key(&canonical_dir)
    );

    Workspace::set_archived(&db.pool, workspace.id, true)
        .await
        .unwrap();
    service
        .reconcile_registry(true, shutdown.child_token())
        .await
        .unwrap();
    assert!(!service.watchers.lock().await.contains_key(&canonical_dir));
    assert!(
        !service
            .directories
            .read()
            .await
            .contains_key(&canonical_dir)
    );
    assert!(
        !service
            .degraded_watchers
            .read()
            .await
            .contains(&canonical_dir)
    );
    shutdown.cancel();
}

#[tokio::test]
async fn watcher_degradation_is_scoped_to_its_workspace() {
    let temp = TempDir::new().unwrap();
    let first_root = temp.path().join("first-worktree");
    let second_root = temp.path().join("second-worktree");
    let projects_dir = temp.path().join("projects");
    fs::create_dir_all(&first_root).unwrap();
    fs::create_dir_all(&second_root).unwrap();
    let db = test_db().await;
    let (first_workspace, first_session) = create_workspace_and_session(&db, &first_root).await;
    let (second_workspace, second_session) = create_workspace_and_session(&db, &second_root).await;
    let first_dir = store_dir(
        &projects_dir,
        &effective_cwd(&first_workspace, &first_session).unwrap(),
    );
    let second_dir = store_dir(
        &projects_dir,
        &effective_cwd(&second_workspace, &second_session).unwrap(),
    );
    fs::create_dir_all(&first_dir).unwrap();
    fs::create_dir_all(&second_dir).unwrap();
    let second_dir = fs::canonicalize(second_dir).unwrap();
    let service = Arc::new(ClaudeTranscriptIngest::new(db, projects_dir));
    service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    service.degraded_watchers.write().await.insert(second_dir);

    assert!(
        !service
            .snapshot(first_session.id)
            .await
            .unwrap()
            .health
            .watch_degraded
    );
    assert!(
        service
            .snapshot(second_session.id)
            .await
            .unwrap()
            .health
            .watch_degraded
    );
}

fn chained_record(sid: &str, line_seq: i64) -> NewCliNativeRecord {
    let uuid = format!("chain-{line_seq}");
    let parent = (line_seq > 0).then(|| format!("chain-{}", line_seq - 1));
    let raw = serde_json::json!({
        "type": "assistant",
        "sessionId": sid,
        "uuid": uuid,
        "parentUuid": parent,
        "timestamp": "2026-07-20T20:00:00Z",
        "message": {
            "role": "assistant",
            "content": [{
                "type": "text",
                "text": format!("step {line_seq}: {}", "the build is still green ".repeat(8)),
            }],
        },
    })
    .to_string();
    NewCliNativeRecord {
        line_seq,
        claude_session_id: sid.to_string(),
        uuid: Some(uuid),
        parent_uuid: parent,
        kind: "assistant".to_string(),
        ts: Some("2026-07-20T20:00:00Z".to_string()),
        raw,
        disposition: CliNativeRecordDisposition::Renderable,
        user_prompt: None,
        paste_ack_prompt: None,
        recorded_at: None,
    }
}

async fn import_chained(db: &DBService, file_id: Uuid, sid: &str, lines: std::ops::Range<i64>) {
    let records = lines
        .clone()
        .map(|line_seq| chained_record(sid, line_seq))
        .collect::<Vec<_>>();
    for batch in records.chunks(500) {
        CliNativeRecord::import_batch_with_context(
            &db.pool,
            file_id,
            batch,
            &cursor(batch.last().unwrap().line_seq + 1),
            NativeImportContext::default(),
        )
        .await
        .unwrap();
    }
}

fn cached_rows_visited(service: &ClaudeTranscriptIngest, session_id: Uuid) -> u64 {
    let cell = service
        .projections
        .lock()
        .unwrap()
        .sessions
        .get(&session_id)
        .expect("projection is cached")
        .cell
        .clone();
    cell.try_lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .projection
        .rows_visited()
}

struct AppendCost {
    rows_visited: Vec<u64>,
    /// Fastest of several updates: the least scheduler-noise-sensitive
    /// estimate on a shared machine.
    fastest: Duration,
    payload_bytes: Vec<usize>,
    appended_bytes: Vec<usize>,
}

async fn measure_append_cost(history: i64) -> AppendCost {
    let db = test_db().await;
    let temp = TempDir::new().unwrap();
    let (workspace, session) = create_workspace_and_session(&db, temp.path()).await;
    let sid = "61616161-6161-4161-8161-616161616161";
    let file = register_native_file(&db, workspace.id, sid).await;
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, "/tmp/native-import-test")
        .await
        .unwrap()
        .unwrap();
    import_chained(&db, file.id, sid, 0..history).await;

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), temp.path().into()));
    let _subscription = service.subscribe_feed(session.id);
    let (change, mut cursor) = service.feed_since(session.id, None).await.unwrap();
    let NativeFeedChange::Full(snapshot) = change else {
        panic!("the first update is a snapshot");
    };
    assert_eq!(snapshot.entries.len(), history as usize);

    let mut cost = AppendCost {
        rows_visited: Vec::new(),
        fastest: Duration::ZERO,
        payload_bytes: Vec::new(),
        appended_bytes: Vec::new(),
    };
    let mut timings = Vec::new();
    for line_seq in history..history + 7 {
        import_chained(&db, file.id, sid, line_seq..line_seq + 1).await;
        let visited = cached_rows_visited(&service, session.id);
        let started = std::time::Instant::now();
        let (change, next) = service.feed_since(session.id, Some(cursor)).await.unwrap();
        timings.push(started.elapsed());
        cursor = next;
        cost.rows_visited
            .push(cached_rows_visited(&service, session.id) - visited);
        let NativeFeedChange::Delta {
            appended,
            replaced,
            forks,
            health,
            ..
        } = change
        else {
            panic!("an append at an unchanged revision is a delta");
        };
        assert_eq!(appended.len(), 1);
        assert!(replaced.is_empty() && forks.is_none());
        let appended_bytes = serde_json::to_vec(&appended).unwrap().len();
        cost.appended_bytes.push(appended_bytes);
        cost.payload_bytes
            .push(appended_bytes + serde_json::to_vec(&health).unwrap().len());
    }
    cost.fastest = timings.into_iter().min().unwrap();
    cost
}

/// Per-update work in the append case must follow the appended rows, not the
/// transcript length: at 1k and at 10k rows of history, one row is read and
/// adapted per appended line and the payload is the size of that line.
#[tokio::test]
async fn append_update_cost_scales_with_appended_rows_not_history() {
    let small = measure_append_cost(1_000).await;
    let large = measure_append_cost(10_000).await;
    println!(
        "fastest per-update time: 1k rows {:?}, 10k rows {:?}; payload bytes {:?} / {:?}",
        small.fastest, large.fastest, small.payload_bytes, large.payload_bytes
    );

    for cost in [&small, &large] {
        assert!(cost.rows_visited.iter().all(|visited| *visited == 1));
        for (payload, appended) in cost.payload_bytes.iter().zip(&cost.appended_bytes) {
            // Health adds a small constant (one file) on top of the new entry.
            assert!(*payload < appended + 512, "{payload} vs {appended}");
        }
    }
    let small_payload = small.payload_bytes.iter().max().unwrap();
    let large_payload = large.payload_bytes.iter().max().unwrap();
    assert!(*large_payload <= small_payload + 16);
    // Wall-clock time is printed, not asserted: the row-visit counter above is
    // the deterministic form of the same bound.
}

/// A link moved to another session without a revision bump (the CLI resume
/// path does this) removes rows from the canonical set, so the cached
/// projection must rebuild rather than keep them.
#[tokio::test]
async fn cached_projection_rebuilds_when_a_link_moves_away() {
    let db = test_db().await;
    let temp = TempDir::new().unwrap();
    let (workspace, session) = create_workspace_and_session(&db, temp.path()).await;
    let other_session = create_session(&db, workspace.id).await;
    let moving = "62626262-6262-4262-8262-626262626262";
    let staying = "63636363-6363-4363-8363-636363636363";
    for sid in [moving, staying] {
        let file = register_native_file(&db, workspace.id, sid).await;
        ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, "/tmp/native-import-test")
            .await
            .unwrap()
            .unwrap();
        import_chained(&db, file.id, sid, 0..3).await;
    }
    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), temp.path().into()));
    let _subscription = service.subscribe_feed(session.id);
    let (_, cursor) = service.feed_since(session.id, None).await.unwrap();

    ClaudeSessionLink::assign_cli(
        &db.pool,
        moving,
        other_session.id,
        workspace.id,
        "/tmp/native-import-test",
        ClaudeSessionBoundVia::CliResume,
    )
    .await
    .unwrap();
    // The publisher's safety tick tells the connected feed to resnapshot.
    let mut updates = service.subscribe();
    service.invalidate_moved_links().await;
    assert!(matches!(
        updates.try_recv(),
        Ok(NativeFeedUpdate::RevisionInvalidated { session_id, .. }) if session_id == session.id
    ));
    let (change, _) = service.feed_since(session.id, Some(cursor)).await.unwrap();
    let NativeFeedChange::Full(snapshot) = change else {
        panic!("rows left the projection, so the consumer needs a snapshot");
    };
    service.invalidate_moved_links().await;
    assert!(
        updates.try_recv().is_err(),
        "an unchanged link set stays quiet"
    );
    assert_eq!(snapshot.entries.len(), 3);
    assert!(
        snapshot
            .entries
            .iter()
            .all(|entry| entry.claude_session_id == staying)
    );

    // Moving the link back restores outbox rows whose seq is below the cached
    // one; only a rebuild can bring them back.
    let (_, cursor) = service.feed_since(session.id, None).await.unwrap();
    ClaudeSessionLink::assign_cli(
        &db.pool,
        moving,
        session.id,
        workspace.id,
        "/tmp/native-import-test",
        ClaudeSessionBoundVia::CliResume,
    )
    .await
    .unwrap();
    let (change, _) = service.feed_since(session.id, Some(cursor)).await.unwrap();
    let NativeFeedChange::Full(restored) = change else {
        panic!("restored rows predate the cursor, so the consumer needs a snapshot");
    };
    assert_eq!(restored.entries.len(), 6);
    assert_eq!(
        serde_json::to_value(&restored.entries).unwrap(),
        serde_json::to_value(
            &super::NativeProjection::build(
                &CliNativeRecord::list_for_session(&db.pool, session.id)
                    .await
                    .unwrap(),
                restored.revision
            )
            .snapshot(restored.seq, Default::default())
            .entries
        )
        .unwrap()
    );
}

/// A CLI resume that takes a link from another session invalidates both feeds
/// as it happens, without waiting for the publisher's safety tick.
#[tokio::test]
async fn cli_launch_link_move_invalidates_both_feeds_at_once() {
    let db = test_db().await;
    let temp = TempDir::new().unwrap();
    let (workspace, session) = create_workspace_and_session(&db, temp.path()).await;
    let other_session = create_session(&db, workspace.id).await;
    let moving = "64646464-6464-4464-8464-646464646464";
    let staying = "65656565-6565-4565-8565-656565656565";
    for sid in [moving, staying] {
        let file = register_native_file(&db, workspace.id, sid).await;
        ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, "/tmp/native-import-test")
            .await
            .unwrap()
            .unwrap();
        import_chained(&db, file.id, sid, 0..3).await;
    }
    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), temp.path().into()));
    let _subscription = service.subscribe_feed(session.id);
    let (_, cursor) = service.feed_since(session.id, None).await.unwrap();
    let mut updates = service.subscribe();

    service
        .assign_cli_launch(
            moving,
            other_session.id,
            workspace.id,
            "/tmp/native-import-test",
        )
        .await
        .unwrap();

    let mut invalidated = HashSet::new();
    while let Ok(update) = updates.try_recv() {
        if let NativeFeedUpdate::RevisionInvalidated { session_id, .. } = update {
            invalidated.insert(session_id);
        }
    }
    assert_eq!(
        invalidated,
        HashSet::from([session.id, other_session.id]),
        "both the previous and the new owner resnapshot"
    );
    let (change, _) = service.feed_since(session.id, Some(cursor)).await.unwrap();
    let NativeFeedChange::Full(snapshot) = change else {
        panic!("rows left the projection, so the consumer needs a snapshot");
    };
    assert!(
        snapshot
            .entries
            .iter()
            .all(|entry| entry.claude_session_id == staying)
    );
}

/// The prune walks the whole outbox, so the pruner runs it once at start and
/// then only after rows may be superseded.
#[tokio::test]
async fn outbox_prune_runs_only_when_rows_may_be_superseded() {
    let db = test_db().await;
    let temp = TempDir::new().unwrap();
    let (workspace, session) = create_workspace_and_session(&db, temp.path()).await;
    let other_session = create_session(&db, workspace.id).await;
    let sid = "67676767-6767-4767-8767-676767676767";
    let file = register_native_file(&db, workspace.id, sid).await;
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, "/tmp/native-import-test")
        .await
        .unwrap()
        .unwrap();
    import_chained(&db, file.id, sid, 0..3).await;
    let outbox_rows = |session_id: Uuid| {
        let pool = db.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM cli_ingest_outbox WHERE session_id = ?",
            )
            .bind(session_id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let service = ClaudeTranscriptIngest::new(db.clone(), temp.path().into());
    service.prune_outbox_if_pending().await;
    assert_eq!(outbox_rows(session.id).await, 3);

    // A link moved behind the service's back leaves the flag clear.
    ClaudeSessionLink::assign_cli(
        &db.pool,
        sid,
        other_session.id,
        workspace.id,
        "/tmp/native-import-test",
        ClaudeSessionBoundVia::CliResume,
    )
    .await
    .unwrap();
    service.prune_outbox_if_pending().await;
    assert_eq!(outbox_rows(session.id).await, 3, "no prune without a move");

    // A move through the service sets it.
    service
        .assign_cli_launch(sid, session.id, workspace.id, "/tmp/native-import-test")
        .await
        .unwrap();
    service.prune_outbox_if_pending().await;
    assert_eq!(outbox_rows(other_session.id).await, 0);
    assert_eq!(outbox_rows(session.id).await, 3);
}

/// The prune can take minutes on a large outbox, so the publisher leaves it
/// to the pruner task and keeps delivering feed updates.
#[tokio::test]
async fn publisher_delivers_updates_while_an_outbox_prune_is_pending() {
    let db = test_db().await;
    let temp = TempDir::new().unwrap();
    let (workspace, session) = create_workspace_and_session(&db, temp.path()).await;
    let sid = "68686868-6868-4868-8868-686868686868";
    let file = register_native_file(&db, workspace.id, sid).await;
    ClaudeSessionLink::assign_manual(&db.pool, sid, session.id, "/tmp/native-import-test")
        .await
        .unwrap()
        .unwrap();
    import_chained(&db, file.id, sid, 0..3).await;
    let service = Arc::new(ClaudeTranscriptIngest::new(db, temp.path().into()));
    // Without a pending prune, the final assertion proves nothing.
    assert!(service.outbox_prune_pending.load(Ordering::Relaxed));

    let mut updates = service.subscribe();
    let shutdown = CancellationToken::new();
    let publisher = tokio::spawn(service.clone().run_publisher(shutdown.child_token()));
    match tokio::time::timeout(Duration::from_secs(5), updates.recv())
        .await
        .expect("publisher did not deliver while a prune was pending")
        .unwrap()
    {
        NativeFeedUpdate::RecordsAppended {
            session_id, seq, ..
        } => {
            assert_eq!(session_id, session.id);
            assert_eq!(seq, 3);
        }
        NativeFeedUpdate::RevisionInvalidated { .. } => {
            panic!("append unexpectedly invalidated the revision")
        }
    }
    shutdown.cancel();
    publisher.await.unwrap();
    assert!(
        service.outbox_prune_pending.load(Ordering::Relaxed),
        "the publisher must leave the prune to the pruner task"
    );
}

#[tokio::test]
async fn pruner_task_removes_superseded_rows_and_stops_on_shutdown() {
    let db = test_db().await;
    let temp = TempDir::new().unwrap();
    let (workspace, previous_session) = create_workspace_and_session(&db, temp.path()).await;
    let current_session = create_session(&db, workspace.id).await;
    let sid = "69696969-6969-4969-8969-696969696969";
    let file = register_native_file(&db, workspace.id, sid).await;
    ClaudeSessionLink::assign_manual(
        &db.pool,
        sid,
        previous_session.id,
        "/tmp/native-import-test",
    )
    .await
    .unwrap()
    .unwrap();
    import_chained(&db, file.id, sid, 0..3).await;
    ClaudeSessionLink::assign_manual(&db.pool, sid, current_session.id, "/tmp/native-import-test")
        .await
        .unwrap()
        .unwrap();
    let outbox_rows = |session_id: Uuid| {
        let pool = db.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM cli_ingest_outbox WHERE session_id = ?",
            )
            .bind(session_id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(outbox_rows(previous_session.id).await, 3);
    assert_eq!(outbox_rows(current_session.id).await, 3);

    // A new service starts with a prune pending.
    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), temp.path().into()));
    let shutdown = CancellationToken::new();
    let pruner = tokio::spawn(service.clone().run_outbox_pruner(shutdown.child_token()));
    tokio::time::timeout(Duration::from_secs(5), async {
        while outbox_rows(previous_session.id).await > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("pruner did not remove the superseded rows");
    assert_eq!(outbox_rows(current_session.id).await, 3);

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), pruner)
        .await
        .expect("pruner did not stop on shutdown")
        .unwrap();
}

#[tokio::test]
async fn projection_cache_is_released_with_its_last_subscriber_and_bounded() {
    let db = test_db().await;
    let temp = TempDir::new().unwrap();
    let (workspace, session) = create_workspace_and_session(&db, temp.path()).await;
    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), temp.path().into()));

    let first = service.subscribe_feed(session.id);
    let second = service.subscribe_feed(session.id);
    service.feed_since(session.id, None).await.unwrap();
    drop(first);
    assert!(
        service
            .projections
            .lock()
            .unwrap()
            .sessions
            .contains_key(&session.id)
    );
    drop(second);
    assert!(
        !service
            .projections
            .lock()
            .unwrap()
            .sessions
            .contains_key(&session.id)
    );

    let _held = service.subscribe_feed(session.id);
    for _ in 0..super::PROJECTION_CACHE_CAPACITY + 5 {
        let unsubscribed = create_session(&db, workspace.id).await;
        service.feed_since(unsubscribed.id, None).await.unwrap();
    }
    {
        let cache = service.projections.lock().unwrap();
        assert_eq!(cache.sessions.len(), super::PROJECTION_CACHE_CAPACITY);
        assert!(
            cache.sessions.contains_key(&session.id),
            "unsubscribed sessions are evicted first"
        );
    }

    // Connected feeds cannot grow the cache past its cap either.
    let mut subscriptions = Vec::new();
    for _ in 0..super::PROJECTION_CACHE_CAPACITY + 5 {
        let subscribed = create_session(&db, workspace.id).await;
        subscriptions.push(service.subscribe_feed(subscribed.id));
        service.feed_since(subscribed.id, None).await.unwrap();
    }
    assert_eq!(
        service.projections.lock().unwrap().sessions.len(),
        super::PROJECTION_CACHE_CAPACITY
    );

    // An evicted session keeps its claims: two sockets on it, one leaves, and
    // the projection rebuilt for the other stays cached.
    let evicted = create_session(&db, workspace.id).await;
    let first_socket = service.subscribe_feed(evicted.id);
    let second_socket = service.subscribe_feed(evicted.id);
    service
        .projections
        .lock()
        .unwrap()
        .sessions
        .remove(&evicted.id);
    service.feed_since(evicted.id, None).await.unwrap();
    drop(first_socket);
    assert!(
        service
            .projections
            .lock()
            .unwrap()
            .sessions
            .contains_key(&evicted.id)
    );
    drop(second_socket);
    assert!(
        !service
            .projections
            .lock()
            .unwrap()
            .sessions
            .contains_key(&evicted.id)
    );
    drop(subscriptions);
}

/// Measures a start-up backfill against a copy of a real database while an
/// API-shaped load runs. Point `CLI_BACKFILL_DB` at a COPY (never a live data
/// directory; the run writes to it) and `CLI_BACKFILL_PROJECTS` at a Claude
/// projects root, which is only read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual measurement against a copied database"]
async fn measure_backfill_on_copied_database() {
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous};

    let db_path = std::env::var("CLI_BACKFILL_DB").expect("CLI_BACKFILL_DB");
    let projects_dir = std::env::var("CLI_BACKFILL_PROJECTS").expect("CLI_BACKFILL_PROJECTS");
    let options = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(false)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(30))
        .synchronous(SqliteSynchronous::Normal);
    let pool = SqlitePoolOptions::new()
        .connect_with(options)
        .await
        .unwrap();
    db::run_migrations_for_tests(&pool).await.unwrap();
    let db = DBService { pool };
    let workspaces = Workspace::fetch_all(&db.pool).await.unwrap();
    let probe_workspace = workspaces[0].id;

    let done = CancellationToken::new();
    let load_db = db.clone();
    let load_done = done.clone();
    let load = tokio::spawn(async move {
        let mut latencies = Vec::new();
        let mut busy = 0u64;
        while !load_done.is_cancelled() {
            let started = std::time::Instant::now();
            let read = sqlx::query("SELECT * FROM workspaces ORDER BY updated_at DESC")
                .fetch_all(&load_db.pool)
                .await
                .map(|_| ());
            let write = sqlx::query("UPDATE workspaces SET updated_at = updated_at WHERE id = ?")
                .bind(probe_workspace)
                .execute(&load_db.pool)
                .await
                .map(|_| ());
            latencies.push(started.elapsed());
            for result in [read, write] {
                if let Err(sqlx::Error::Database(error)) = result
                    && matches!(error.code().as_deref(), Some("5") | Some("517"))
                {
                    busy += 1;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (latencies, busy)
    });

    let service = Arc::new(ClaudeTranscriptIngest::new(db.clone(), projects_dir.into()));
    let started = std::time::Instant::now();
    let counts = service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    let backfill = started.elapsed();
    let second_pass = service
        .reconcile_registry(false, CancellationToken::new())
        .await
        .unwrap();
    done.cancel();
    let (mut latencies, busy) = load.await.unwrap();
    latencies.sort();
    let percentile = |p: usize| latencies[(latencies.len() * p / 100).min(latencies.len() - 1)];
    println!(
        "backfill {backfill:?}: {} directories, {} files ({} failed), {} records; \
         second pass: {} failed, {} records; \
         API-shaped requests {} (p50 {:?}, p95 {:?}, max {:?}); SQLITE_BUSY {busy}",
        counts.directories,
        counts.files,
        counts.failed_files,
        counts.records,
        second_pass.failed_files,
        second_pass.records,
        latencies.len(),
        percentile(50),
        percentile(95),
        latencies.last().unwrap(),
    );

    let (largest, rows): (Uuid, i64) = sqlx::query_as(
        "SELECT session_id, COUNT(*) AS rows FROM cli_ingest_outbox
         GROUP BY session_id ORDER BY rows DESC LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let _subscription = service.subscribe_feed(largest);
    let started = std::time::Instant::now();
    let (change, cursor) = service.feed_since(largest, None).await.unwrap();
    let full = started.elapsed();
    let NativeFeedChange::Full(snapshot) = change else {
        panic!("first update is a snapshot");
    };
    let snapshot_bytes = serde_json::to_vec(&snapshot).unwrap().len();
    let started = std::time::Instant::now();
    service.feed_since(largest, Some(cursor)).await.unwrap();
    let idle = started.elapsed();

    // Replay the session's last ten real rows as appends: fetch the tail as
    // the feed does, fold it into a projection of everything before it, and
    // size the delta a socket would send.
    let all_rows = CliNativeRecord::list_for_session(&db.pool, largest)
        .await
        .unwrap();
    let mut appends = Vec::new();
    for split in all_rows.len() - 10..all_rows.len() {
        let mut projection = super::NativeProjection::build(&all_rows[..split], 0);
        let cursor = projection.cursor();
        let started = std::time::Instant::now();
        let tail =
            CliNativeRecord::list_for_session_after(&db.pool, largest, projection.last_row_seq())
                .await
                .unwrap();
        projection.extend(&tail[..1]);
        let elapsed = started.elapsed();
        let delta = projection.delta_since(cursor).unwrap();
        let bytes = serde_json::to_vec(&delta.appended).unwrap().len()
            + delta
                .replaced
                .iter()
                .map(|(_, entry)| serde_json::to_vec(entry).unwrap().len())
                .sum::<usize>();
        appends.push((
            elapsed,
            all_rows[split].raw.len(),
            bytes,
            delta.forks_changed,
        ));
    }
    println!(
        "largest session: {rows} rows, {} entries, {} forks, {snapshot_bytes} snapshot bytes; \
         full build {full:?}, idle update {idle:?}",
        snapshot.entries.len(),
        snapshot.forks.len(),
    );
    for (elapsed, raw_bytes, delta_bytes, forks_changed) in appends {
        println!(
            "  append: tail query + fold {elapsed:?}, raw line {raw_bytes} B, \
             delta entries {delta_bytes} B, forks changed {forks_changed}"
        );
    }
}

#[derive(Clone)]
struct PausedFreshProbe {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl CliWriterProbe for PausedFreshProbe {
    async fn probe(
        &self,
        _: Uuid,
        _: &Path,
        _: Option<&str>,
        _: Option<&CliPaneBinding>,
        _: bool,
    ) -> ProbeReport {
        self.entered.notify_one();
        self.release.notified().await;
        writer_report(true, Some(true), SidEvidence::NoResumeArg, Some(true))
    }
}

#[tokio::test]
async fn cli_fresh_ingestion_cannot_retake_a_native_session_after_adoption() {
    let temp = TempDir::new().unwrap();
    let db = test_db().await;
    let (workspace, old) = create_workspace_and_session(&db, temp.path()).await;
    let target = Session::create(
        &db.pool,
        &CreateSession {
            executor: Some("CLAUDE_CODE".into()),
            name: None,
        },
        Uuid::new_v4(),
        workspace.id,
    )
    .await
    .unwrap();
    let native = Uuid::new_v4().to_string();
    let binding = CliPaneBinding::record_launch(
        &db.pool,
        workspace.id,
        old.id,
        Some(&native),
        CliPaneBoundVia::CliFresh,
    )
    .await
    .unwrap();
    CliNativeFile::register(
        &db.pool,
        &RegisterCliNativeFile {
            claude_session_id: &native,
            dir_path: temp.path().to_str().unwrap(),
            file_name: &format!("{native}.jsonl"),
            discovered_workspace_id: Some(workspace.id),
            dev: 1,
            inode: 1,
            observed_size: 0,
            observed_mtime_ms: None,
        },
    )
    .await
    .unwrap();
    let probe = PausedFreshProbe {
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    };
    let service = Arc::new(ClaudeTranscriptIngest::new_with_probe(
        db.clone(),
        temp.path().join("projects"),
        Arc::new(probe.clone()),
    ));
    let task = {
        let service = service.clone();
        let native = native.clone();
        let cwd = temp.path().to_path_buf();
        tokio::spawn(async move {
            service
                .try_auto_bind_cli_fresh(
                    &native,
                    &DirectoryContext {
                        workspace_id: workspace.id,
                        cwd,
                    },
                )
                .await
        })
    };
    probe.entered.notified().await;
    assert!(
        CliPaneBinding::adopt_session(
            &db.pool,
            binding.id,
            old.id,
            Some(&native),
            &native,
            target.id,
            workspace.id,
            temp.path().to_str().unwrap()
        )
        .await
        .unwrap()
        .is_some()
    );
    probe.release.notify_one();
    assert!(task.await.unwrap().unwrap().is_none());
    assert_eq!(
        ClaudeSessionLink::find(&db.pool, &native)
            .await
            .unwrap()
            .unwrap()
            .session_id,
        target.id
    );
    assert_eq!(
        CliPaneBinding::find_active_for_workspace(&db.pool, workspace.id)
            .await
            .unwrap()
            .unwrap()
            .session_id,
        target.id
    );
}
