use std::{
    path::{Path as FsPath, PathBuf},
    time::Duration as Wait,
};

use api_types::handover::{
    ConfirmHandoverResponse, HandoverPhase, HandoverResponse, HandoverWorkspaceSessionRequest,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::HeaderMap,
    routing::{get, post},
};
use chrono::{DateTime, Duration, Utc};
use db::models::{
    cli_pane_binding::CliPaneBinding,
    execution_process::ExecutionProcess,
    session::Session,
    session_handover::SessionHandover,
    workspace_spawn_reservation::{SpawnReservationHolder, WorkspaceSpawnReservation},
};
use deployment::Deployment;
use executors::executors::cli::{CliLaunchSpec, CliResume};
use local_deployment::{
    cli_activity::{AgentPresence, probe_workspace_agent},
    pty::{
        CliRespawnClaim, cli_handover_bootstrap, cli_pane_agent_processes,
        cli_tmux_session_exists_checked, respawn_cli_tmux_pane,
    },
};
use serde::{Deserialize, Serialize};
use utils::response::ApiResponse;
use uuid::Uuid;

use super::{
    cli_agent::{cli_context, cli_lifecycle_lock},
    terminal,
};
use crate::{DeploymentImpl, error::ApiError};

#[derive(Serialize, Deserialize)]
struct Launch {
    cwd: PathBuf,
    successor_bootstrap: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback_bootstrap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback: Option<Fallback>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback_attempt: Option<FallbackAttempt>,
    successor_exit: PathBuf,
    fallback_exit: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Fallback {
    native_id: String,
    session_args: Vec<String>,
    base_args: Vec<String>,
    short_tmp: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct FallbackAttempt {
    id: Uuid,
    helper: Option<HelperIdentity>,
    native_window_ms: i64,
    exit: PathBuf,
    fence: String,
    #[serde(default)]
    recovery_deadline: Option<DateTime<Utc>>,
    #[serde(default)]
    cleanup: Option<FallbackCleanup>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FallbackCleanup {
    LaunchTimeout,
    RecoveryTimeout,
    UnusedPermit,
}

impl Launch {
    fn fallback_exit(&self) -> &FsPath {
        self.fallback_attempt
            .as_ref()
            .map_or(&self.fallback_exit, |attempt| &attempt.exit)
    }
}

#[derive(Serialize, Deserialize)]
struct HelperIdentity {
    pid: u32,
    start: String,
    pane: String,
    result: PathBuf,
}

impl Fallback {
    fn spec(&self) -> CliLaunchSpec {
        let mut spec = CliLaunchSpec::new("claude", self.base_args.clone())
            .with_resume(CliResume::Flag("--resume".into()));
        spec.session_args.clone_from(&self.session_args);
        spec.short_tmp = Some(self.short_tmp.clone());
        spec
    }
}

fn json_error(error: serde_json::Error) -> ApiError {
    ApiError::BadGateway(format!("Invalid durable handover data: {error}"))
}

fn receipt(op: &SessionHandover) -> Result<HandoverResponse, serde_json::Error> {
    Ok(HandoverResponse {
        operation_id: op.operation_id,
        workspace_id: op.workspace_id,
        predecessor_session_id: op.predecessor_session_id,
        successor_session_id: op.successor_session_id,
        successor_native_session_id: op.successor_native_session_id.clone(),
        phase: serde_json::from_value(serde_json::Value::String(op.phase.clone()))?,
        deadline_at: op.deadline_at,
        binding_id: op.binding_id,
        fallback_session_id: op.fallback_session_id.clone(),
        confirmed_at: op.confirmed_at,
        failure: op.failure.clone(),
    })
}

async fn load(deployment: &DeploymentImpl, id: Uuid) -> Result<SessionHandover, ApiError> {
    SessionHandover::find(&deployment.db().pool, id)
        .await?
        .ok_or_else(|| ApiError::BadRequest("Handover operation not found".into()))
}

async fn get_operation(
    State(deployment): State<DeploymentImpl>,
    Path(id): Path<Uuid>,
) -> Result<Json<ApiResponse<HandoverResponse>>, ApiError> {
    Ok(Json(ApiResponse::success(
        receipt(&load(&deployment, id).await?).map_err(json_error)?,
    )))
}

async fn begin(
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<HandoverWorkspaceSessionRequest>,
) -> Result<Json<ApiResponse<HandoverResponse>>, ApiError> {
    let _guard = cli_lifecycle_lock(request.workspace_id).lock_owned().await;
    let pool = &deployment.db().pool;
    let request_json = serde_json::to_string(&request).map_err(json_error)?;
    if let Some(op) =
        SessionHandover::find_request(pool, request.workspace_id, &request.request_id).await?
    {
        if op.request_json != request_json {
            return Err(ApiError::Conflict(
                "request_id already names a different handover".into(),
            ));
        }
        return Ok(Json(ApiResponse::success(
            receipt(&op).map_err(json_error)?,
        )));
    }
    let mut reservation =
        WorkspaceSpawnReservation::acquire(pool, request.workspace_id, SpawnReservationHolder::Cli)
            .await?
            .ok_or_else(|| {
                ApiError::Conflict("Another writer is starting for this workspace".into())
            })?;
    let mut cleanup_pending = false;
    let result = async {
    if request.request_id.is_empty()
        || request.initial_prompt.trim().is_empty()
        || request.confirm_deadline_secs == 0
    {
        return Err(ApiError::BadRequest(
            "request_id, initial_prompt and a positive confirmation deadline are required".into(),
        ));
    }
    Uuid::parse_str(&request.fallback_session_id).map_err(|_| {
        ApiError::BadRequest("fallback_session_id must be a native Claude UUID".into())
    })?;
    if SessionHandover::unfinished(pool)
        .await?
        .iter()
        .any(|op| op.workspace_id == request.workspace_id)
    {
        return Err(ApiError::Conflict(
            "A handover is already awaiting confirmation".into(),
        ));
    }
    let binding = CliPaneBinding::find_active_for_workspace(pool, request.workspace_id)
        .await?
        .filter(|b| {
            b.id == request.expected_binding_id
                && b.claude_session_id.as_deref() == Some(&request.fallback_session_id)
        })
        .ok_or_else(|| {
            ApiError::Conflict("The expected predecessor binding and fallback do not match".into())
        })?;
    let successor = Session::find_by_id(pool, request.successor_session_id)
        .await?
        .filter(|s| {
            s.workspace_id == request.workspace_id
                && s.id != binding.session_id
                && s.executor.as_deref() == Some("CLAUDE_CODE")
        })
        .ok_or_else(|| {
            ApiError::BadRequest(
                "Successor must be a separate Claude session in this workspace".into(),
            )
        })?;
    for session_id in [binding.session_id, successor.id] {
        if ExecutionProcess::has_running_coding_agent_for_session(pool, session_id).await? {
            return Err(ApiError::Conflict(
                "A headless run owns a handover session".into(),
            ));
        }
    }
    if CliPaneBinding::resume_session_id(pool, successor.id)
        .await?
        .is_some()
    {
        return Err(ApiError::Conflict(
            "Successor must have no existing native conversation".into(),
        ));
    }
    let context = cli_context(&deployment, request.workspace_id).await?;
    if context.program != "claude" || !cli_tmux_session_exists_checked(request.workspace_id).await?
    {
        return Err(ApiError::Conflict(
            "Handover requires an existing Claude CLI pane".into(),
        ));
    }
    let workspace = db::models::workspace::Workspace::find_by_id(pool, request.workspace_id)
        .await?
        .ok_or_else(|| ApiError::BadRequest("Workspace not found".into()))?;
    let base_dir = PathBuf::from(
        workspace
            .container_ref
            .ok_or_else(|| ApiError::BadRequest("Workspace has no directory".into()))?,
    );
    let successor_dir = successor
        .effective_working_dir(&base_dir)
        .ok_or_else(|| ApiError::BadRequest("Successor directory unavailable".into()))?;
    if successor_dir != context.working_dir {
        return Err(ApiError::BadRequest(
            "Handover sessions must use the same working directory".into(),
        ));
    }
    let operation_id = Uuid::new_v4();
    let native_id = Uuid::new_v4().to_string();
    let capability = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let dir = utils::assets::asset_dir().join("handovers");
    std::fs::create_dir_all(&dir)?;
    let successor_exit = dir.join(format!("{operation_id}.successor-exit"));
    let fallback_exit = dir.join(format!("{operation_id}.fallback-exit"));
    let launch_spec = terminal::prepare_cli_launch_spec(
        &deployment.db().pool,
        context.spec.clone(),
        request.workspace_id,
        context.workspace_name.as_deref(),
    )
    .await?;
    let mut spec = launch_spec.clone();
    spec.session_args
        .extend(["--session-id".into(), native_id.clone()]);
    let prompt = format!(
        "{}\n\nBetterCoding handover operation_id={operation_id}, successor_session_id={}, successor_native_session_id={native_id}. Read get_handover, then confirm_handover before accepting CoC ownership or cleanup.",
        request.initial_prompt, successor.id
    );
    let successor_bootstrap = cli_handover_bootstrap(
        request.workspace_id,
        &spec,
        None,
        Some(&prompt),
        &successor_exit,
        &[
            ("BC_HANDOVER_CAPABILITY", &capability),
            ("BC_HANDOVER_OPERATION_ID", &operation_id.to_string()),
        ],
    )?;
    let fallback = Fallback {
        native_id: request.fallback_session_id.clone(),
        session_args: launch_spec.session_args,
        base_args: launch_spec.base_args,
        short_tmp: launch_spec.short_tmp.unwrap_or_default(),
    };
    let launch = Launch {
        cwd: context.working_dir,
        successor_bootstrap,
        fallback_bootstrap: None,
        fallback: Some(fallback),
        fallback_attempt: None,
        successor_exit,
        fallback_exit,
    };
    let op = SessionHandover {
        operation_id,
        workspace_id: request.workspace_id,
        request_id: request.request_id.clone(),
        request_json,
        predecessor_session_id: binding.session_id,
        successor_session_id: successor.id,
        predecessor_binding_id: binding.id,
        binding_id: Uuid::new_v4(),
        successor_native_session_id: native_id,
        fallback_session_id: request.fallback_session_id.clone(),
        capability,
        phase: "starting".into(),
        deadline_at: Utc::now() + Duration::seconds(i64::from(request.confirm_deadline_secs)),
        confirmed_at: None,
        failure: None,
        rollback_started: false,
        fallback_started_at: None,
        fallback_ready_at: None,
        fallback_pid: None,
        fallback_start_time: None,
        launch_json: serde_json::to_string(&launch).map_err(json_error)?,
    };
        op.insert(pool).await?;
        match respawn(
            &deployment,
            &op,
            &launch.successor_bootstrap,
            &launch.cwd,
            &launch.successor_exit,
        )
        .await
        {
            Ok(()) => op.set_phase(pool, "awaiting_confirmation", None).await?,
            Err(error) => {
                cleanup_pending = rollback(
                    &deployment,
                    &op,
                    &format!("Successor launch failed: {error}"),
                    &mut reservation,
                    HandoverWindows::default(),
                )
                .await?
            }
        }
        Ok(Json(ApiResponse::success(
            receipt(&load(&deployment, operation_id).await?).map_err(json_error)?,
        )))
    }
    .await;
    if !cleanup_pending {
        WorkspaceSpawnReservation::release(pool, request.workspace_id, &reservation.fence).await?;
    }
    result
}

async fn native_agent_alive(workspace_id: Uuid, flag: &str, native_id: &str) -> bool {
    cli_pane_agent_processes(workspace_id, &["claude"])
        .await
        .is_some_and(|(_, processes)| {
            processes.iter().any(|process| {
                process.argv.as_ref().is_some_and(|argv| {
                    argv.windows(2)
                        .any(|pair| pair[0] == flag && pair[1] == native_id)
                })
            })
        })
}

async fn respawn(
    deployment: &DeploymentImpl,
    op: &SessionHandover,
    bootstrap: &str,
    cwd: &std::path::Path,
    exit_file: &std::path::Path,
) -> Result<(), ApiError> {
    let claim = CliRespawnClaim::try_claim(op.workspace_id)
        .ok_or_else(|| ApiError::Conflict("A CLI respawn is in progress".into()))?;
    respawn_cli_tmux_pane(op.workspace_id, &claim, "claude", cwd, bootstrap)
        .await
        .map_err(|e| ApiError::BadGateway(e.to_string()))?;
    let (flag, native_id) = ("--session-id", op.successor_native_session_id.as_str());
    let mut ready = false;
    for _ in 0..30 {
        if exit_file.exists() {
            break;
        }
        if native_agent_alive(op.workspace_id, flag, native_id).await {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    if !ready {
        return Err(ApiError::BadGateway(
            "Claude failed to start in the handover pane".into(),
        ));
    }
    terminal::forget_ended_session(&deployment.db().pool, op.workspace_id).await;
    Ok(())
}

#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct HandoverWindows {
    pub restore: Option<Wait>,
    pub native: Option<Wait>,
    pub restore_started: Option<&'static std::sync::OnceLock<tokio::time::Instant>>,
}

const HEADLESS_WRITER_REFUSAL: &str = "Fallback refused: a headless writer owns a handover session";

async fn headless_writer_running(
    pool: &sqlx::SqlitePool,
    op: &SessionHandover,
) -> Result<bool, ApiError> {
    for session_id in [op.predecessor_session_id, op.successor_session_id] {
        if ExecutionProcess::has_running_coding_agent_for_session(pool, session_id).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn rollback(
    deployment: &DeploymentImpl,
    op: &SessionHandover,
    reason: &str,
    reservation: &mut WorkspaceSpawnReservation,
    windows: HandoverWindows,
) -> Result<bool, ApiError> {
    let pool = &deployment.db().pool;
    if CliPaneBinding::find_active_for_workspace(pool, op.workspace_id)
        .await?
        .map(|b| b.id)
        != Some(op.binding_id)
    {
        op.set_phase(
            pool,
            "failed",
            Some("Handover binding was superseded; newer pane preserved"),
        )
        .await?;
        return Ok(false);
    }
    if headless_writer_running(pool, op).await? {
        op.set_phase(pool, "failed", Some(HEADLESS_WRITER_REFUSAL))
            .await?;
        return Ok(false);
    }
    #[cfg(not(target_os = "linux"))]
    let result: Result<bool, ApiError> = {
        let _ = (reservation, windows);
        Err(ApiError::BadGateway(
            "Guarded Claude fallback requires Linux".into(),
        ))
    };
    #[cfg(target_os = "linux")]
    let result = launch_fallback(deployment, op, reason, reservation, windows).await;
    match result {
        Ok(cleanup_pending) => Ok(cleanup_pending),
        Err(error) => {
            op.set_phase(
                pool,
                "failed",
                Some(&format!("{reason}; fallback failed: {error}")),
            )
            .await?;
            Ok(false)
        }
    }
}

#[allow(clippy::result_large_err)]
fn fallback_policy(op: &SessionHandover, launch: &mut Launch) -> Result<(), ApiError> {
    let refused =
        || ApiError::BadGateway("Legacy fallback refused: launch policy cannot be verified".into());
    let short_tmp = utils::workspace_tmp::path(op.workspace_id);
    if launch.fallback.is_none() {
        let legacy = launch.fallback_bootstrap.as_ref().ok_or_else(refused)?;
        let (_, command) = legacy.split_once("then 'claude' ").ok_or_else(refused)?;
        let (arguments, _) = command.split_once("; else printf").ok_or_else(refused)?;
        let mut args = shlex::split(arguments).ok_or_else(refused)?;
        if args.pop().as_deref() != Some(op.fallback_session_id.as_str())
            || args.pop().as_deref() != Some("--resume")
        {
            return Err(refused());
        }
        let mut fallback = Fallback {
            native_id: op.fallback_session_id.clone(),
            session_args: vec![],
            base_args: args,
            short_tmp,
        };
        if fallback
            .base_args
            .first()
            .is_some_and(|arg| arg == "--plugin-dir")
            && fallback.base_args.len() >= 2
        {
            fallback.session_args.extend(fallback.base_args.drain(..2));
        }
        let canonical = cli_handover_bootstrap(
            op.workspace_id,
            &fallback.spec(),
            Some(&fallback.native_id),
            None,
            &launch.fallback_exit,
            &[
                (
                    "BC_HANDOVER_CAPABILITY",
                    &format!("{}-fallback", op.capability),
                ),
                ("BC_HANDOVER_OPERATION_ID", ""),
            ],
        )?;
        if canonical != *legacy || !launch.cwd.is_absolute() || !launch.cwd.is_dir() {
            return Err(refused());
        }
        launch.fallback = Some(fallback);
        launch.fallback_bootstrap = None;
    }
    let fallback = launch.fallback.as_ref().unwrap();
    let legacy = op.launch_json.contains("\"fallback_bootstrap\"");
    let invalid = || {
        if legacy {
            refused()
        } else {
            ApiError::BadGateway("Fallback refused: launch policy is invalid or unavailable".into())
        }
    };
    if fallback.native_id != op.fallback_session_id
        || !launch.cwd.is_absolute()
        || !launch.cwd.is_dir()
    {
        return Err(invalid());
    }
    let mut settings = false;
    let mut mcp = false;
    let mut strict = false;
    let mut flags = std::collections::HashSet::new();
    let mut args = fallback.base_args.iter();
    let assets = utils::assets::asset_dir();
    while let Some(flag) = args.next() {
        if !flags.insert(flag) {
            return Err(invalid());
        }
        match flag.as_str() {
            "--strict-mcp-config" => strict = true,
            "--dangerously-skip-permissions" => (),
            "--model" | "--effort" | "--name" => {
                args.next().ok_or_else(invalid)?;
            }
            "--settings" | "--mcp-config" => {
                let path = FsPath::new(args.next().ok_or_else(invalid)?);
                let folder = if flag == "--settings" {
                    "cli-hooks"
                } else {
                    "cli-mcp"
                };
                if path.parent() != Some(assets.join(folder).as_path())
                    || !path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name.strip_prefix(&format!("{}.", op.workspace_id))
                                .and_then(|suffix| suffix.strip_suffix(".json"))
                                .is_some_and(|id| Uuid::parse_str(id).is_ok())
                        })
                {
                    return Err(invalid());
                }
                let bytes = std::fs::read(path).map_err(|_| invalid())?;
                let policy: serde_json::Value =
                    serde_json::from_slice(&bytes).map_err(|_| invalid())?;
                if flag == "--settings" {
                    settings = policy.is_object();
                } else {
                    mcp = policy["mcpServers"].is_object();
                    if !mcp {
                        return Err(invalid());
                    }
                }
            }
            _ => return Err(invalid()),
        }
    }
    if !settings
        || strict && !mcp
        || (!fallback.session_args.is_empty()
            && fallback.session_args
                != [
                    "--plugin-dir",
                    assets
                        .join("bundled-plugins/bettercoding")
                        .to_string_lossy()
                        .as_ref(),
                ])
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
async fn launch_fallback(
    deployment: &DeploymentImpl,
    op: &SessionHandover,
    reason: &str,
    reservation: &mut WorkspaceSpawnReservation,
    windows: HandoverWindows,
) -> Result<bool, ApiError> {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixListener,
        time::{Instant, timeout_at},
    };

    let pool = &deployment.db().pool;
    let mut launch: Launch = serde_json::from_str(&op.launch_json).map_err(json_error)?;
    let legacy = launch.fallback.is_none();
    if legacy {
        let predecessor = CliPaneBinding::find_by_id(pool, op.predecessor_binding_id).await?;
        let session = Session::find_by_id(pool, op.predecessor_session_id).await?;
        let workspace = db::models::workspace::Workspace::find_by_id(pool, op.workspace_id).await?;
        let configured_dir = workspace
            .and_then(|workspace| workspace.container_ref)
            .zip(session.filter(|session| session.workspace_id == op.workspace_id))
            .and_then(|(base, session)| session.effective_working_dir(FsPath::new(&base)));
        let linked =
            db::models::claude_session_link::ClaudeSessionLink::find(pool, &op.fallback_session_id)
                .await?;
        if !predecessor.is_some_and(|binding| {
            binding.workspace_id == op.workspace_id
                && binding.session_id == op.predecessor_session_id
                && binding.claude_session_id.as_deref() == Some(op.fallback_session_id.as_str())
        }) || configured_dir.as_ref() != Some(&launch.cwd)
            || linked.is_some_and(|link| {
                link.workspace_id != op.workspace_id
                    || link.session_id != op.predecessor_session_id
                    || FsPath::new(&link.cwd) != launch.cwd
            })
        {
            return Err(ApiError::BadGateway(
                "Legacy fallback refused: predecessor working directory cannot be verified".into(),
            ));
        }
    }
    fallback_policy(op, &mut launch)?;
    let mut spec = launch.fallback.as_ref().unwrap().spec();
    terminal::refresh_handover_launch_config(op.workspace_id, &mut spec, legacy).await?;
    if legacy {
        launch
            .fallback
            .as_mut()
            .unwrap()
            .base_args
            .clone_from(&spec.base_args);
    }
    let request: HandoverWorkspaceSessionRequest =
        serde_json::from_str(&op.request_json).map_err(json_error)?;
    let native_window = windows
        .native
        .unwrap_or(Wait::from_secs(request.confirm_deadline_secs.into()));
    let native_window_ms = i64::try_from(native_window.as_millis())
        .map_err(|_| ApiError::BadRequest("Invalid native readiness window".into()))?;
    let root = utils::workspace_tmp::validate(op.workspace_id)?;
    let permit_dir = tempfile::Builder::new().prefix("ho-").tempdir_in(root)?;
    let socket = permit_dir.path().join("permit");
    let listener = UnixListener::bind(&socket)?;
    let attempt_id = Uuid::new_v4();
    // The successor wait can outlast the fence. The caller holds the lifecycle lock.
    if WorkspaceSpawnReservation::renew_cli(pool, op.workspace_id, &reservation.fence)
        .await?
        .is_none()
    {
        *reservation =
            WorkspaceSpawnReservation::acquire(pool, op.workspace_id, SpawnReservationHolder::Cli)
                .await?
                .ok_or_else(|| {
                    ApiError::Conflict(
                        "the writer reservation expired and another writer holds the workspace"
                            .into(),
                    )
                })?;
        // A writer may have started while the old fence was expired.
        if headless_writer_running(pool, op).await? {
            return Err(ApiError::Conflict(HEADLESS_WRITER_REFUSAL.into()));
        }
    }
    let attempt = terminal::claude_resume_attempt(
        deployment,
        &spec,
        Some(&op.fallback_session_id),
        reservation,
    )
    .await?
    .ok_or_else(|| ApiError::BadGateway("Claude fallback helper is unavailable".into()))?;
    let exit = launch
        .fallback_exit
        .with_extension(format!("{attempt_id}.exit"));
    launch.fallback_attempt = Some(FallbackAttempt {
        id: attempt_id,
        helper: None,
        native_window_ms,
        exit,
        fence: reservation.fence.clone(),
        recovery_deadline: None,
        cleanup: None,
    });
    sqlx::query("UPDATE session_handovers SET rollback_started = 1, fallback_started_at = NULL, fallback_ready_at = NULL, fallback_pid = NULL, fallback_start_time = NULL, failure = ?, launch_json = ? WHERE operation_id = ?")
        .bind(reason).bind(serde_json::to_string(&launch).map_err(json_error)?).bind(op.operation_id).execute(pool).await?;
    let claim = CliRespawnClaim::try_claim(op.workspace_id)
        .ok_or_else(|| ApiError::Conflict("A CLI respawn is in progress".into()))?;
    let bootstrap = attempt.handover_bootstrap(
        &spec,
        launch.fallback_exit(),
        &socket,
        attempt_id,
        op.binding_id,
        &format!("{}-fallback", op.capability),
    );
    let pane =
        respawn_cli_tmux_pane(op.workspace_id, &claim, "claude", &launch.cwd, &bootstrap).await?;
    let restore_started = Instant::now();
    if let Some(observer) = windows.restore_started {
        let _ = observer.set(restore_started);
    }
    let restore_deadline = restore_started + windows.restore.unwrap_or(Wait::from_secs(30));
    let request = local_deployment::pty::handover_permit_request(attempt_id, op.binding_id);
    let result = attempt.handover_receipts().join("result");
    let blocked = attempt.handover_receipts().join("blocked");
    let (mut stream, helper, helper_fd) = timeout_at(restore_deadline, async {
        loop {
            let mut stream = tokio::select! {
                accepted = listener.accept() => accepted?.0,
                _ = tokio::time::sleep(Wait::from_millis(25)) => {
                    if let Ok(reason) = std::fs::read_to_string(&blocked) {
                        return Err(ApiError::BadGateway(reason.trim().into()));
                    }
                    if launch.fallback_exit().exists() {
                        return Err(ApiError::BadGateway("Claude fallback helper exited before restore completed".into()));
                    }
                    continue;
                }
            };
            let mut message = vec![0; request.len()];
            let Some(pid) = stream.peer_cred().ok().and_then(|c| c.pid()).and_then(|pid| pid.try_into().ok()) else { continue; };
            if std::fs::read_to_string(&result).ok().and_then(|pid| pid.trim().parse().ok()) != Some(pid) { continue; }
            let Some(start) = process_start_identity(pid) else { continue; };
            let Ok(fd) = attempt.pin_handover_helper(pid, &start) else { continue; };
            if stream.read_exact(&mut message).await.is_ok() && message == request.as_bytes() {
                break Ok::<_, ApiError>((stream, HelperIdentity { pid, start, pane: pane.clone(), result: result.clone() }, fd));
            }
        }
    }).await.map_err(|_| ApiError::BadGateway("Claude fallback restore deadline expired".into()))??;
    drop(listener);
    drop(permit_dir);
    let pid = helper.pid;
    let launch_window = native_window.min(Wait::from_millis(7_500));
    let saved_attempt = launch.fallback_attempt.as_mut().unwrap();
    saved_attempt.helper = Some(helper);
    saved_attempt.recovery_deadline = Some(
        Utc::now()
            + Duration::from_std(launch_window).map_err(|e| ApiError::BadRequest(e.to_string()))?,
    );
    let launch_json = serde_json::to_string(&launch).map_err(json_error)?;
    let granted_at = timeout_at(restore_deadline, async {
        if !op
            .pin_fallback_permit(pool, attempt_id, &launch_json)
            .await?
        {
            return Err(ApiError::Conflict(
                "Claude fallback permit lost its attempt or binding".into(),
            ));
        }
        stream.writable().await?;
        let granted_at = Instant::now();
        if granted_at >= restore_deadline {
            return Err(ApiError::BadGateway(
                "Claude fallback restore deadline expired".into(),
            ));
        }
        let mut grant = request.as_bytes().to_vec();
        grant.extend_from_slice(&Utc::now().timestamp_millis().to_be_bytes());
        if stream.try_write(&grant)? != grant.len() {
            return Err(ApiError::BadGateway(
                "Claude fallback permit was incomplete".into(),
            ));
        }
        Ok::<_, ApiError>(granted_at)
    })
    .await
    .map_err(|_| ApiError::BadGateway("Claude fallback restore deadline expired".into()))??;
    let helper_fd = tokio::io::unix::AsyncFd::new(helper_fd)?;
    let native_deadline = granted_at + launch_window;
    let confirmed = attempt.handover_receipts().join("confirmed");
    let started = timeout_at(native_deadline, async {
        while !attempt.handover_agent_running(&pane, pid).await {
            tokio::select! {
                _ = helper_fd.readable() => return Ok::<_, std::io::Error>(false),
                _ = tokio::time::sleep(Wait::from_millis(25)) => (),
            }
        }
        stream.write_all(b"+").await?;
        loop {
            if std::fs::read_to_string(&confirmed)
                .ok()
                .and_then(|text| text.trim().parse().ok())
                == Some(pid)
            {
                return Ok(true);
            }
            tokio::select! {
                _ = helper_fd.readable() => return Ok(false),
                _ = tokio::time::sleep(Wait::from_millis(25)) => (),
            }
        }
    })
    .await
    .is_ok_and(|result| matches!(result, Ok(true)));
    if !started {
        let reason = "Claude fallback launch check expired or the process exited";
        launch.fallback_attempt.as_mut().unwrap().cleanup = Some(FallbackCleanup::LaunchTimeout);
        let journal = serde_json::to_string(&launch).map_err(json_error)?;
        let saved = sqlx::query("UPDATE session_handovers SET launch_json = ? WHERE operation_id = ? AND json_extract(launch_json, '$.fallback_attempt.id') = ? AND phase IN ('starting', 'awaiting_confirmation')")
            .bind(journal).bind(op.operation_id).bind(attempt_id.to_string()).execute(pool).await;
        match saved {
            Ok(result) if result.rows_affected() == 1 => (),
            other => {
                // EOF preserves a spawned Claude for reconciliation. Revoke only after the cleanup write.
                tracing::warn!(operation_id = %op.operation_id, error = ?other.err(), "could not persist fallback cleanup; leaving the operation pending");
                return Ok(true);
            }
        }
        let _ = stream.try_write(b"!");
        drop(stream);
        local_deployment::pty::stop_handover_helper(helper_fd.get_ref());
        if local_deployment::pty::handover_helper_exited(helper_fd.get_ref()) {
            return Err(ApiError::BadGateway(reason.into()));
        }
        return Ok(true);
    }
    drop(stream);
    terminal::forget_ended_session(pool, op.workspace_id).await;
    Ok(false)
}

async fn finish_fallback(
    deployment: &DeploymentImpl,
    op: &SessionHandover,
    now: DateTime<Utc>,
) -> Result<(), ApiError> {
    let launch: Launch = serde_json::from_str(&op.launch_json).map_err(json_error)?;
    let identity = fallback_process_identity(op, &launch, true).await;
    let request: HandoverWorkspaceSessionRequest =
        serde_json::from_str(&op.request_json).map_err(json_error)?;
    let window = launch.fallback_attempt.as_ref().map_or_else(
        || Duration::seconds(i64::from(request.confirm_deadline_secs)),
        |attempt| Duration::milliseconds(attempt.native_window_ms),
    );
    let deadline = op.fallback_started_at.map(|at| at + window);
    if identity.is_some()
        && op
            .fallback_ready_at
            .zip(deadline)
            .is_some_and(|(ready, deadline)| ready >= deadline)
    {
        op.set_phase(&deployment.db().pool,"failed",Some("Fallback needs recovery: initialization receipt arrived after its deadline; process preserved")).await?;
        return Ok(());
    }
    if launch.fallback_exit().exists() {
        op.set_phase(
            &deployment.db().pool,
            "failed",
            Some("Fallback failed during initialization: process exited"),
        )
        .await?;
    } else if op.fallback_ready_at.is_some()
        && identity.as_ref().is_some_and(|(pid, start)| {
            op.fallback_pid == Some(i64::from(*pid))
                && op.fallback_start_time.as_ref() == Some(start)
        })
    {
        let pool = &deployment.db().pool;
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let can_complete: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM session_handovers WHERE operation_id = ? AND launch_json = ? AND phase IN ('starting', 'awaiting_confirmation') AND json_extract(launch_json, '$.fallback_attempt.cleanup') IS NULL)")
            .bind(op.operation_id).bind(&op.launch_json).fetch_one(&mut *tx).await?;
        if !can_complete {
            return Ok(());
        }
        let owner: Option<Uuid> = sqlx::query_scalar(
            "SELECT session_id FROM claude_session_links WHERE claude_session_id = ?",
        )
        .bind(&op.fallback_session_id)
        .fetch_optional(&mut *tx)
        .await?;
        if owner.is_some_and(|owner| owner != op.predecessor_session_id) {
            drop(tx);
            op.set_phase(
                pool,
                "failed",
                Some("Fallback ownership changed; current transcript owner preserved"),
            )
            .await?;
            return Ok(());
        }
        sqlx::query("INSERT INTO claude_session_links (claude_session_id, session_id, workspace_id, cwd, bound_via) VALUES (?, ?, ?, ?, 'cli-resume') ON CONFLICT(claude_session_id) DO NOTHING")
            .bind(&op.fallback_session_id).bind(op.predecessor_session_id).bind(op.workspace_id).bind(launch.cwd.to_string_lossy().as_ref()).execute(&mut *tx).await?;
        let changed=sqlx::query("UPDATE cli_pane_bindings SET session_id = ?, claude_session_id = ?, bound_via = 'cli-resume' WHERE id = ? AND released_at IS NULL")
            .bind(op.predecessor_session_id).bind(&op.fallback_session_id).bind(op.binding_id).execute(&mut *tx).await?.rows_affected();
        if changed == 1 {
            sqlx::query("UPDATE session_handovers SET phase = 'rolled_back' WHERE operation_id = ? AND phase IN ('starting','awaiting_confirmation')")
                .bind(op.operation_id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
    } else if deadline.is_some_and(|deadline| now >= deadline) {
        let reason = if identity.is_some() {
            "Fallback needs recovery: initialization receipt deadline expired; process preserved"
        } else {
            "Fallback failed: the permitted Claude process could not be verified"
        };
        op.set_phase(&deployment.db().pool, "failed", Some(reason))
            .await?;
    }
    Ok(())
}

async fn fallback_process_identity(
    op: &SessionHandover,
    launch: &Launch,
    pinned: bool,
) -> Option<(u32, String)> {
    #[cfg(target_os = "linux")]
    let helper = launch
        .fallback_attempt
        .as_ref()
        .map(|attempt| attempt.helper.as_ref());
    #[cfg(target_os = "linux")]
    if let Some(helper) = helper {
        let helper = helper?;
        let _fd =
            local_deployment::pty::pin_handover_helper(helper.pid, &helper.start, &helper.result)
                .ok()?;
        let pids =
            local_deployment::pty::claude_processes_in_exact_pane(op.workspace_id, &helper.pane)
                .await?;
        return pids
            .into_iter()
            .find_map(|pid| verified_fallback(op, helper, pid, pinned));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (launch, pinned);
    let (_, processes) = cli_pane_agent_processes(op.workspace_id, &["claude"]).await?;
    processes.into_iter().find_map(|process| {
        let start = process_start_identity(process.pid)?;
        (process
            .argv?
            .ends_with(&["--resume".to_owned(), op.fallback_session_id.clone()])
            && fallback_capability_matches(op, process.pid, &start))
        .then_some((process.pid, start))
    })
}

#[cfg(target_os = "linux")]
fn verified_fallback(
    op: &SessionHandover,
    helper: &HelperIdentity,
    pid: u32,
    pinned: bool,
) -> Option<(u32, String)> {
    let start = process_start_identity(pid)?;
    (local_deployment::pty::handover_native_matches(
        helper.pid,
        &helper.start,
        pid,
        &op.fallback_session_id,
        pinned,
    ) && fallback_capability_matches(op, pid, &start))
    .then_some((pid, start))
}

#[cfg(target_os = "linux")]
fn recorded_fallback_live(op: &SessionHandover) -> bool {
    let Some(pid) = op.fallback_pid.and_then(|pid| u32::try_from(pid).ok()) else {
        return false;
    };
    let Some(start) = &op.fallback_start_time else {
        return false;
    };
    !matches!(
        local_deployment::pty::handover_process_exited(pid, start),
        Ok(true)
    )
}

/// Only a definitive tmux answer proves the live fallback left; an unreadable pane waits.
#[cfg(target_os = "linux")]
async fn fallback_left_pane(op: &SessionHandover, launch: &Launch) -> bool {
    let Some(pid) = op.fallback_pid.and_then(|pid| u32::try_from(pid).ok()) else {
        return false;
    };
    match launch
        .fallback_attempt
        .as_ref()
        .and_then(|attempt| attempt.helper.as_ref())
    {
        Some(helper) => {
            local_deployment::pty::claude_processes_in_exact_pane(op.workspace_id, &helper.pane)
                .await
                .is_some_and(|pids| !pids.contains(&pid))
        }
        None => matches!(
            cli_tmux_session_exists_checked(op.workspace_id).await,
            Ok(false)
        ),
    }
}

#[cfg(target_os = "linux")]
async fn recovery_fallback_present(op: &SessionHandover, helper: &HelperIdentity) -> Option<bool> {
    let pids = local_deployment::pty::claude_processes_in_exact_pane(op.workspace_id, &helper.pane)
        .await?;
    Some(
        pids.into_iter()
            .any(|pid| verified_fallback(op, helper, pid, false).is_some()),
    )
}

#[cfg(target_os = "linux")]
async fn reconcile_consumed_cleanup(
    deployment: &DeploymentImpl,
    op: &SessionHandover,
    attempt: &FallbackAttempt,
    helper: &HelperIdentity,
    fd: &std::os::fd::OwnedFd,
) -> Result<(), ApiError> {
    let present = recovery_fallback_present(op, helper).await;
    // Read the readiness receipt after the probe. A hook can write it while tmux replies.
    let pool = &deployment.db().pool;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let Some(current): Option<SessionHandover> =
        sqlx::query_as("SELECT * FROM session_handovers WHERE operation_id = ?")
            .bind(op.operation_id)
            .fetch_optional(&mut *tx)
            .await?
    else {
        return Ok(());
    };
    let current_launch: Launch = serde_json::from_str(&current.launch_json).map_err(json_error)?;
    if !matches!(current.phase.as_str(), "starting" | "awaiting_confirmation")
        || !current_launch.fallback_attempt.as_ref().is_some_and(|a| {
            a.id == attempt.id && matches!(a.cleanup, Some(FallbackCleanup::RecoveryTimeout))
        })
    {
        return Ok(());
    }
    if recorded_fallback_live(&current) || present == Some(true) {
        current.cancel_consumed_cleanup(&mut tx).await?;
    } else if present == Some(false) {
        // A readiness write cannot commit between the receipt read and this signal.
        local_deployment::pty::stop_handover_helper(fd);
    }
    tx.commit().await?;
    Ok(())
}

fn fallback_capability_matches(op: &SessionHandover, pid: u32, start: &str) -> bool {
    let capability = format!("BC_HANDOVER_CAPABILITY={}-fallback", op.capability);
    std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|environment| {
        environment
            .split(|byte| *byte == 0)
            .any(|entry| entry == capability.as_bytes())
    }) && process_start_identity(pid).as_deref() == Some(start)
}

pub(super) fn process_start_identity(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        utils::process::process_start_time(pid).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

pub(super) async fn fallback_ready(
    deployment: &DeploymentImpl,
    workspace_id: Uuid,
    native_id: &str,
    capability: &str,
) -> Result<(), ApiError> {
    let pool = &deployment.db().pool;
    let Some(op) = SessionHandover::unfinished(pool)
        .await?
        .into_iter()
        .find(|op| {
            op.workspace_id == workspace_id
                && op.fallback_session_id == native_id
                && op.fallback_started_at.is_some()
                && capability == format!("{}-fallback", op.capability)
        })
    else {
        return Ok(());
    };
    let launch: Launch = serde_json::from_str(&op.launch_json).map_err(json_error)?;
    // SessionStart can arrive before the helper observes and pins the native child.
    if let Some((pid, start)) = fallback_process_identity(&op, &launch, false).await {
        SessionHandover::record_fallback_ready(
            pool,
            workspace_id,
            native_id,
            capability,
            pid,
            &start,
        )
        .await?;
    }
    Ok(())
}

async fn confirm(
    State(deployment): State<DeploymentImpl>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<ApiResponse<ConfirmHandoverResponse>>, ApiError> {
    let op = load(&deployment, id).await?;
    let _guard = cli_lifecycle_lock(op.workspace_id).lock_owned().await;
    let op = load(&deployment, id).await?;
    let token = headers
        .get("x-bc-handover-capability")
        .and_then(|s| s.to_str().ok());
    if token != Some(op.capability.as_str()) {
        return Err(ApiError::Conflict(
            "Confirmation requires the launched successor capability".into(),
        ));
    }
    if CliPaneBinding::find_active_for_workspace(&deployment.db().pool, op.workspace_id)
        .await?
        .map(|b| b.id)
        != Some(op.binding_id)
    {
        return Err(ApiError::Conflict(
            "The handover binding has been superseded".into(),
        ));
    }
    if op.phase != "confirmed" {
        let launch: Launch = serde_json::from_str(&op.launch_json).map_err(json_error)?;
        if op.phase != "awaiting_confirmation"
            || op.rollback_started
            || Utc::now() >= op.deadline_at
            || launch.successor_exit.exists()
            || !native_agent_alive(
                op.workspace_id,
                "--session-id",
                &op.successor_native_session_id,
            )
            .await
        {
            return Err(ApiError::Conflict(
                "Handover is not eligible for confirmation".into(),
            ));
        }
        sqlx::query("UPDATE session_handovers SET phase = 'confirmed', confirmed_at = ? WHERE operation_id = ?")
            .bind(Utc::now()).bind(id).execute(&deployment.db().pool).await?;
    }
    let op = load(&deployment, id).await?;
    Ok(Json(ApiResponse::success(ConfirmHandoverResponse {
        operation_id: id,
        phase: HandoverPhase::Confirmed,
        confirmed_at: op
            .confirmed_at
            .ok_or_else(|| ApiError::Conflict("Confirmation timestamp missing".into()))?,
        successor_session_id: op.successor_session_id,
        successor_native_session_id: op.successor_native_session_id,
        binding_id: op.binding_id,
    })))
}

/// The same pass runs on startup and each monitor tick; wall time remains durable across restarts.
pub async fn reconcile(deployment: &DeploymentImpl, now: DateTime<Utc>) -> Result<(), ApiError> {
    reconcile_with_windows(deployment, now, HandoverWindows::default()).await
}

#[doc(hidden)]
pub async fn reconcile_with_windows(
    deployment: &DeploymentImpl,
    now: DateTime<Utc>,
    windows: HandoverWindows,
) -> Result<(), ApiError> {
    let pool = &deployment.db().pool;
    for pending in SessionHandover::unfinished(pool).await? {
        let Ok(_guard) = cli_lifecycle_lock(pending.workspace_id).try_lock_owned() else {
            continue;
        };
        let op = load(deployment, pending.operation_id).await?;
        if !matches!(op.phase.as_str(), "starting" | "awaiting_confirmation") {
            continue;
        }
        let launch: Launch = serde_json::from_str(&op.launch_json).map_err(json_error)?;
        #[cfg(target_os = "linux")]
        if let Some(attempt) = &launch.fallback_attempt
            && let Some(cleanup) = attempt.cleanup
        {
            if let Some(helper) = &attempt.helper
                && !local_deployment::pty::handover_process_exited(helper.pid, &helper.start)?
            {
                if let Ok(fd) = local_deployment::pty::pin_handover_helper(
                    helper.pid,
                    &helper.start,
                    &helper.result,
                ) {
                    if matches!(cleanup, FallbackCleanup::RecoveryTimeout) {
                        reconcile_consumed_cleanup(deployment, &op, attempt, helper, &fd).await?;
                    } else if !recorded_fallback_live(&op) {
                        local_deployment::pty::stop_handover_helper(&fd);
                    }
                }
                continue;
            }
            WorkspaceSpawnReservation::release(pool, op.workspace_id, &attempt.fence).await?;
            if matches!(
                cleanup,
                FallbackCleanup::LaunchTimeout | FallbackCleanup::RecoveryTimeout
            ) {
                op.set_phase(
                    pool,
                    "failed",
                    Some("Fallback failed: launch check expired; helper exited"),
                )
                .await?;
                continue;
            }
        }
        let stale =
            CliPaneBinding::find_active_for_workspace(&deployment.db().pool, op.workspace_id)
                .await?
                .map(|b| b.id)
                != Some(op.binding_id);
        if stale {
            op.set_phase(
                &deployment.db().pool,
                "failed",
                Some("Handover binding was superseded; newer pane preserved"),
            )
            .await?;
            continue;
        }
        if op.rollback_started {
            #[cfg(target_os = "linux")]
            if op.fallback_started_at.is_some() && recorded_fallback_live(&op) {
                if fallback_process_identity(&op, &launch, true)
                    .await
                    .is_some()
                {
                    finish_fallback(deployment, &op, now).await?;
                } else if fallback_left_pane(&op, &launch).await {
                    op.set_phase(
                        pool,
                        "failed",
                        Some("Fallback needs recovery: the running fallback left the workspace pane; process preserved"),
                    )
                    .await?;
                }
                continue;
            }
            if op.fallback_started_at.is_some()
                && (fallback_process_identity(&op, &launch, true)
                    .await
                    .is_some()
                    || launch.fallback_attempt.is_none() && op.fallback_pid.is_some()
                    || launch.fallback_exit().exists())
            {
                finish_fallback(deployment, &op, now).await?;
                continue;
            }
            #[cfg(target_os = "linux")]
            if let Some(attempt) = &launch.fallback_attempt {
                if let Some(helper) = &attempt.helper
                    && let Ok(fd) = local_deployment::pty::pin_handover_helper(
                        helper.pid,
                        &helper.start,
                        &helper.result,
                    )
                {
                    if now >= attempt.recovery_deadline.unwrap_or(op.deadline_at) {
                        if op.fallback_started_at.is_some() {
                            if recovery_fallback_present(&op, helper).await == Some(false)
                                && op.expire_consumed_permit(pool, attempt.id).await?
                            {
                                reconcile_consumed_cleanup(deployment, &op, attempt, helper, &fd)
                                    .await?;
                            }
                        } else if op.expire_unused_permit(pool, attempt.id).await? {
                            local_deployment::pty::stop_handover_helper(&fd);
                        }
                    }
                    continue;
                }
                if let Some(helper) = &attempt.helper
                    && !local_deployment::pty::handover_process_exited(helper.pid, &helper.start)?
                {
                    continue;
                }
                WorkspaceSpawnReservation::release(pool, op.workspace_id, &attempt.fence).await?;
                if op.fallback_started_at.is_some() {
                    finish_fallback(deployment, &op, now).await?;
                    continue;
                }
            }
            if probe_workspace_agent(op.workspace_id, "claude").await == AgentPresence::Unknown {
                continue;
            }
        }
        let dead = matches!(
            probe_workspace_agent(op.workspace_id, "claude").await,
            AgentPresence::Absent | AgentPresence::NoSession
        );
        if op.phase == "starting"
            || op.rollback_started
            || now >= op.deadline_at
            || launch.successor_exit.exists()
            || dead
        {
            let Some(mut reservation) = WorkspaceSpawnReservation::acquire(
                &deployment.db().pool,
                op.workspace_id,
                SpawnReservationHolder::Cli,
            )
            .await?
            else {
                continue;
            };
            let result = rollback(
                deployment,
                &op,
                "Successor exited, launch was interrupted, or confirmation deadline passed",
                &mut reservation,
                windows,
            )
            .await;
            if !matches!(result, Ok(true)) {
                WorkspaceSpawnReservation::release(pool, op.workspace_id, &reservation.fence)
                    .await?;
            }
            result?;
        }
    }
    Ok(())
}

pub fn start_monitor(deployment: DeploymentImpl, shutdown: tokio_util::sync::CancellationToken) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = interval.tick() => if let Err(error) = reconcile(&deployment, Utc::now()).await { tracing::error!(%error, "handover reconciliation failed"); }
            }
        }
    });
}

pub(super) fn router() -> Router<DeploymentImpl> {
    Router::new()
        .route("/handovers", post(begin))
        .route("/handovers/{operation_id}", get(get_operation))
        .route("/handovers/{operation_id}/confirm", post(confirm))
}
