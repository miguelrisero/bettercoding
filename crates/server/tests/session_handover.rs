#![cfg(target_os = "linux")]

use std::{fs, os::unix::fs::PermissionsExt, process::Command};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use chrono::{Duration, Utc};
use db::models::{
    cli_pane_binding::{CliPaneBinding, CliPaneBoundVia},
    session::{CreateSession, Session},
    workspace::{CreateWorkspace, Workspace},
};
use deployment::Deployment;
use local_deployment::LocalDeployment;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

type App = axum::Router;

async fn request(
    app: &App,
    method: &str,
    path: &str,
    body: Value,
    capability: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = capability {
        builder = builder.header("x-bc-handover-capability", token);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    (
        status,
        if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
    )
}

struct Socket(String);
impl Drop for Socket {
    fn drop(&mut self) {
        let Ok(mut child) = Command::new("/usr/bin/tmux")
            .args(["-L", &self.0, "kill-server"])
            .spawn()
        else {
            return;
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while matches!(child.try_wait(), Ok(None)) {
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(20));
        }
    }
}

fn fixture_processes(root: &std::path::Path) -> Vec<(u32, String)> {
    let marker = format!("BC_HANDOVER_TEST_ROOT={}", root.display());
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
            let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
            let start = stat
                .rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(19)?
                .to_owned();
            let env = fs::read(entry.path().join("environ")).ok()?;
            env.split(|byte| *byte == 0)
                .any(|field| field == marker.as_bytes())
                .then_some((pid, start))
        })
        .collect()
}

fn stop_fixture_processes(root: &std::path::Path) {
    let processes = fixture_processes(root);
    for signal in ["-TERM", "-KILL"] {
        let live = fixture_processes(root);
        for (pid, start) in &processes {
            if live.contains(&(*pid, start.clone())) {
                let _ = Command::new("/bin/kill")
                    .args([signal, &pid.to_string()])
                    .status();
            }
        }
        if signal == "-TERM" && !live.is_empty() {
            std::thread::park_timeout(std::time::Duration::from_secs(2));
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let live = fixture_processes(root);
        if live.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "fixture processes survived: {live:?}"
        );
        std::thread::park_timeout(std::time::Duration::from_millis(20));
    }
}

#[test]
fn durable_handover_success_retries_crash_deadline_restart_and_binding_fences() {
    handover_fixture(false);
}

#[test]
fn guarded_handover_restore_permit_and_legacy_recovery() {
    if std::env::var_os("BC_HANDOVER_RECONCILE_CHILD").is_some() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let deployment = LocalDeployment::new(CancellationToken::new())
                    .await
                    .unwrap();
                deployment
                    .pty()
                    .set_resume_executable(env!("CARGO_BIN_EXE_server").into())
                    .unwrap();
                let now = if std::env::var_os("BC_HANDOVER_STALLED_LAUNCHER").is_some() {
                    Utc::now()
                } else {
                    Utc::now() + Duration::hours(1)
                };
                server::routes::session_handover::reconcile(&deployment, now)
                    .await
                    .unwrap();
            });
        return;
    }
    handover_fixture(true);
}

fn handover_fixture(guarded: bool) {
    const FIXTURE: &str = "BC_HANDOVER_TEST_ROOT";
    if let Some(root) = std::env::var_os(FIXTURE) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(handover_cases(std::path::Path::new(&root), guarded));
        return;
    }
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap();
    let temp = tempfile::tempdir_in(scratch).unwrap();
    let root = temp.path();
    for dir in ["home", "data", "worktrees", "bin", "tmp", "config"] {
        fs::create_dir(root.join(dir)).unwrap();
    }
    let socket = Socket(format!("bc-handover-{}", Uuid::new_v4().simple()));
    let mut child = Command::new(std::env::current_exe().unwrap());
    if guarded {
        child.env("DISABLE_CLI_TRANSCRIPT_INGEST", "1");
    } else {
        child.env_remove("DISABLE_CLI_TRANSCRIPT_INGEST");
    }
    let mut child = child
        .args([
            "--exact",
            if guarded {
                "guarded_handover_restore_permit_and_legacy_recovery"
            } else {
                "durable_handover_success_retries_crash_deadline_restart_and_binding_fences"
            },
            "--nocapture",
        ])
        .env(FIXTURE, root)
        .env("BC_CLI_TMUX_SOCKET", &socket.0)
        .env("HOME", root.join("home"))
        .env("CLAUDE_CONFIG_DIR", root.join("config"))
        .env("TMPDIR", root.join("tmp"))
        .env("SHELL", "/bin/sh")
        .env("ENABLE_CLI_HANDOVER", "1")
        .env("DISABLE_CLI_SESSION_REAP", "1")
        .env_remove("DISABLE_CLI_COLLAB_ROUTING")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .env("BC_SHARED_API_BASE", "http://127.0.0.1:0")
        .env("BC_SHARED_RELAY_API_BASE", "http://127.0.0.1:0")
        .env("BC_DATA_DIR", root.join("data"))
        .env("BC_WORKTREE_BASE", root.join("worktrees"))
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("bin").display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .spawn()
        .unwrap();
    let mut scenario = "setup".to_owned();
    let mut deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if let Ok(current) = fs::read_to_string(root.join("scenario"))
            && current != scenario
        {
            scenario = current;
            deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            child.wait().unwrap();
            drop(socket);
            stop_fixture_processes(root);
            panic!("handover scenario {scenario} exceeded its watchdog");
        }
        std::thread::park_timeout(std::time::Duration::from_millis(20));
    };
    drop(socket);
    stop_fixture_processes(root);
    assert!(status.success());
}

#[derive(Default)]
struct WorkspaceDirs(std::cell::RefCell<Vec<Uuid>>);

impl WorkspaceDirs {
    fn track(&self, id: Uuid) {
        assert!(!utils::workspace_tmp::path(id).exists());
        self.0.borrow_mut().push(id);
    }
}

impl Drop for WorkspaceDirs {
    fn drop(&mut self) {
        for id in self.0.get_mut() {
            let _ = utils::workspace_tmp::remove(*id);
        }
    }
}

async fn handover_cases(root: &std::path::Path, guarded: bool) {
    let short_dirs = WorkspaceDirs::default();
    let socket = Socket(std::env::var("BC_CLI_TMUX_SOCKET").unwrap());
    let fake = root.join("bin/claude");
    fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$PWD/args\"\nprintf '%s' \"$BC_HANDOVER_CAPABILITY\" > \"$PWD/token\"\nprintf '%s' \"$$\" > \"$PWD/agent-pid\"\nwhile :; do /bin/sleep 1; done\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let original_fake = fs::read(&fake).unwrap();
    let shutdown = CancellationToken::new();
    let deployment = LocalDeployment::new(shutdown.child_token()).await.unwrap();
    deployment
        .pty()
        .set_resume_executable(env!("CARGO_BIN_EXE_server").into())
        .unwrap();
    let pool = &deployment.db().pool;
    let app = server::routes::router(deployment.clone())
        .oneshot(())
        .await
        .unwrap();
    let _initial_listener = if guarded {
        let dir = root.join("tmp/bettercoding");
        fs::create_dir(&dir).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        fs::write(
            dir.join("bettercoding.port"),
            listener.local_addr().unwrap().port().to_string(),
        )
        .unwrap();
        Some(listener)
    } else {
        adoption_contract(&deployment, &app, root, &socket.0).await;
        None
    };
    let legacy_and_permit = [
        "legacy_rebuilt",
        "legacy_refused",
        "legacy_missing_allowlist",
        "legacy_all",
        "legacy_mismatch",
        "legacy_wrong_cwd",
        "legacy_stale_mcp",
        "legacy_restart_mcp",
        "legacy_restricted_restart_mcp",
        "slow_restore",
        "expired_restore",
        "stale_permit",
        "permit_replay",
        "permit_wrong_echo",
        "permit_restart",
        "confirmation_cleanup",
        "cleanup_write_failure",
        "server_exit_before_claude",
        "server_exit_after_claude",
        "server_exit_with_stalled_launcher",
        "moved_live_fallback",
    ];
    if guarded {
        let tmux = root.join("bin/tmux");
        fs::write(
            &tmux,
            r#"#!/bin/sh
set -eu
if [ "${3:-}" = display-message ] && [ "${6:-}" = "$(cat "${0%/*}/unreadable-pane" 2>/dev/null || :)" ]; then
    printf '%s\n' 'fixture probe unavailable' >&2
    exit 1
fi
if [ "${3:-}" = display-message ] && [ -p before-start.gate ]; then
    if [ -f helper-queried ]; then
        printf 'ready\n' > server-exit.ready
        IFS= read -r go < before-start.gate
    else
        : > helper-queried
    fi
fi
if [ "${3:-}" = display-message ] && [ -n "${BC_HANDOVER_AFTER_START_GATE:-}" ] && [ "${6:-}" = "$BC_HANDOVER_AFTER_START_PANE" ]; then
    printf 'ready\n' > "$BC_HANDOVER_AFTER_START_GATE.ready"
    IFS= read -r go < "$BC_HANDOVER_AFTER_START_GATE"
fi
if [ "${3:-}" = display-message ] && [ -p confirmation.gate ]; then
    if [ -f spawn-queried ]; then
        printf 'ready\n' > confirmation.ready
        IFS= read -r go < confirmation.gate
    elif [ -f preflight-queried ]; then
        : > spawn-queried
    else
        : > preflight-queried
    fi
fi
exec /usr/bin/tmux "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&tmux, fs::Permissions::from_mode(0o755)).unwrap();
        let decoder = root.join("bin/zstd");
        std::os::unix::fs::symlink(
            which::which("zstd").expect("zstd on PATH"),
            root.join("bin/real-zstd"),
        )
        .unwrap();
        fs::write(&decoder, "#!/bin/sh\nif [ \"$2\" = -d ] && [ -p decoder.gate ]; then\n  printf '%s\\n' \"$$\" > decoder.pid\n  printf 'ready\\n' > decoder.ready\n  read -r go < decoder.gate\nfi\nexec \"${0%/*}/real-zstd\" \"$@\"\n").unwrap();
        fs::set_permissions(&decoder, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let existing = [
        "success",
        "crash",
        "deadline",
        "restart",
        "fallback_intent_restart",
        "fallback_launch_restart",
        "newer",
        "fallback_deadline",
        "stale_fallback_identity",
        "late_fallback_receipt",
        "delayed_fallback_failure",
        "fallback_failure",
        "expired_successor_fence",
    ];
    for scenario in if guarded {
        legacy_and_permit.as_slice()
    } else {
        existing.as_slice()
    }
    .iter()
    .copied()
    {
        fs::write(root.join("scenario.next"), scenario).unwrap();
        fs::rename(root.join("scenario.next"), root.join("scenario")).unwrap();
        fs::write(&fake, &original_fake).unwrap();
        let workspace = Workspace::create(
            pool,
            &CreateWorkspace {
                branch: scenario.into(),
                name: Some("Named lifecycle workspace".into()),
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        short_dirs.track(workspace.id);
        let restricted_mcp = if scenario == "legacy_restricted_restart_mcp" {
            let port = utils::port_file::read_port_file("bettercoding")
                .await
                .unwrap();
            let entry = json!({
                "type": "stdio", "command": "/bin/false", "args": ["mcp"],
                "env": {"BC_BACKEND_URL": format!("http://127.0.0.1:{port}")},
            });
            fs::write(
                root.join("home/.claude.json"),
                json!({"mcpServers": {
                    "bettercoding": entry,
                    "approved": {"type": "stdio", "command": "/bin/false", "args": []},
                }})
                .to_string(),
            )
            .unwrap();
            Some(entry)
        } else {
            None
        };
        if scenario.starts_with("legacy_") && scenario != "legacy_all" {
            let policies = root.join("data/cli-mcp");
            fs::create_dir_all(&policies).unwrap();
            let policy = if restricted_mcp.is_some() {
                r#"{"allowlist":["bettercoding","approved"],"legacy":true}"#
            } else {
                r#"{"allowlist":["approved"]}"#
            };
            fs::write(
                policies.join(format!("{}.servers.json", workspace.id)),
                policy,
            )
            .unwrap();
        }
        let cwd = root.join("worktrees").join(scenario);
        {
            // Keep the startup orphan sweep out until the path is published.
            let _guard = workspace_manager::WorkspaceManager::materialization_guard().await;
            fs::create_dir(&cwd).unwrap();
            Workspace::update_container_ref(pool, workspace.id, cwd.to_str().unwrap())
                .await
                .unwrap();
        }
        if matches!(scenario, "success" | "crash") {
            let repo_path = root.join(format!("fixture-repo-{scenario}"));
            fs::create_dir(&repo_path).unwrap();
            assert!(
                Command::new("git")
                    .args(["-C"])
                    .arg(&repo_path)
                    .args(["init", "-b", "main"])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&repo_path)
                    .args([
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                        "commit",
                        "--allow-empty",
                        "-m",
                        "fixture"
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
            let repo = db::models::repo::Repo::find_or_create(pool, &repo_path, "fixture")
                .await
                .unwrap();
            db::models::workspace_repo::WorkspaceRepo::create_many(
                pool,
                workspace.id,
                &[db::models::workspace_repo::CreateWorkspaceRepo {
                    repo_id: repo.id,
                    target_branch: "main".into(),
                }],
            )
            .await
            .unwrap();
        }
        let mut sessions = Vec::new();
        for _ in 0..3 {
            sessions.push(
                Session::create(
                    pool,
                    &CreateSession {
                        executor: Some("CLAUDE_CODE".into()),
                        name: None,
                    },
                    Uuid::new_v4(),
                    workspace.id,
                )
                .await
                .unwrap(),
            );
        }
        let native = Uuid::new_v4().to_string();
        let binding = CliPaneBinding::record_launch(
            pool,
            workspace.id,
            sessions[0].id,
            Some(&native),
            CliPaneBoundVia::CliResume,
        )
        .await
        .unwrap();
        let name = local_deployment::pty::cli_tmux_session_name(workspace.id);
        assert!(
            Command::new("tmux")
                .args(["-L", &socket.0, "new-session", "-d", "-s", &name, "-c"])
                .arg(&cwd)
                .arg("sleep 600")
                .status()
                .unwrap()
                .success()
        );
        let payload = json!({ "workspace_id": workspace.id, "expected_binding_id": binding.id, "successor_session_id": sessions[1].id,
            "fallback_session_id": native, "initial_prompt": "/goal Read context.txt", "request_id": scenario, "confirm_deadline_secs": 900 });
        if scenario == "expired_successor_fence" {
            // The successor execs first. A short window remains while the fake still runs as `claude`.
            let stall = "#!/bin/sh\ncase \" $* \" in *\" --session-id \"*) exec /bin/sh -c ': > successor-stalled; while [ ! -f successor-exit ]; do /bin/sleep 0.05; done; exit 23';; esac\n";
            fs::write(
                &fake,
                [stall.as_bytes(), &original_fake[b"#!/bin/sh\n".len()..]].concat(),
            )
            .unwrap();
            let handover = tokio::spawn({
                let (app, payload) = (app.clone(), payload.clone());
                async move { request(&app, "POST", "/api/handovers", payload, None).await }
            });
            let wait_for = |path: std::path::PathBuf| async move {
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while !path.exists() {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
                .await
                .unwrap();
            };
            wait_for(cwd.join("successor-stalled")).await;
            // The original fence expires while the request waits for the successor.
            sqlx::query("UPDATE workspace_spawn_reservations SET expires_at = datetime('now', '-1 seconds') WHERE workspace_id = ?")
                .bind(workspace.id)
                .execute(pool)
                .await
                .unwrap();
            fs::write(cwd.join("successor-exit"), "").unwrap();
            let (status, response) = handover.await.unwrap();
            assert_eq!(status, StatusCode::OK, "{response}");
            assert_eq!(response["data"]["phase"], "starting", "{response}");
            assert!(
                response["data"]["failure"]
                    .as_str()
                    .is_some_and(|failure| failure.starts_with("Successor launch failed:")),
                "{response}"
            );
            let operation_id =
                Uuid::parse_str(response["data"]["operation_id"].as_str().unwrap()).unwrap();
            wait_for(cwd.join("agent-pid")).await;
            let token = fs::read_to_string(cwd.join("token")).unwrap();
            let (status, _) = request(
                &app,
                "POST",
                &format!("/api/workspaces/{}/cli-activity", workspace.id),
                json!({"hook_event_name":"SessionStart","session_id":native}),
                Some(&token),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            server::routes::session_handover::reconcile(&deployment, Utc::now())
                .await
                .unwrap();
            let saved = db::models::session_handover::SessionHandover::find(pool, operation_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(saved.phase, "rolled_back", "{:?}", saved.failure);
            let args = fs::read_to_string(cwd.join("args")).unwrap();
            assert!(args.contains(&format!("--resume\n{native}\n")), "{args}");
            let active = CliPaneBinding::find_active_for_workspace(pool, workspace.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(active.session_id, sessions[0].id);
            continue;
        }
        let mut stale = payload.clone();
        stale["expected_binding_id"] = json!(Uuid::new_v4());
        let (status, _) = request(&app, "POST", "/api/handovers", stale, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            CliPaneBinding::find_active_for_workspace(pool, workspace.id)
                .await
                .unwrap()
                .unwrap()
                .id,
            binding.id
        );
        let (status, response) =
            request(&app, "POST", "/api/handovers", payload.clone(), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let op = &response["data"];
        assert_eq!(op["phase"], "awaiting_confirmation", "{response}");
        let id = op["operation_id"].as_str().unwrap();
        let operation_id = Uuid::parse_str(id).unwrap();
        let successor_binding = op["binding_id"].clone();
        let args = fs::read_to_string(cwd.join("args")).unwrap();
        assert!(args.contains("--session-id\n"));
        assert!(args.contains(op["successor_native_session_id"].as_str().unwrap()));
        assert!(args.contains("/goal Read context.txt"));
        let token = fs::read_to_string(cwd.join("token")).unwrap();
        assert!(!token.is_empty());
        let (_, duplicate) = request(&app, "POST", "/api/handovers", payload.clone(), None).await;
        assert_eq!(duplicate["data"]["operation_id"], op["operation_id"]);
        assert_eq!(duplicate["data"]["binding_id"], successor_binding);
        let mut different = payload;
        different["initial_prompt"] = json!("different");
        assert_eq!(
            request(&app, "POST", "/api/handovers", different, None)
                .await
                .0,
            StatusCode::CONFLICT
        );
        let confirm_url = format!("/api/handovers/{id}/confirm");
        assert_eq!(
            request(&app, "POST", &confirm_url, json!({}), Some("wrong-session"))
                .await
                .0,
            StatusCode::CONFLICT
        );
        if scenario == "success" {
            let (status, delivered) = request(
                &app,
                "POST",
                &format!("/api/sessions/{}/follow-up", sessions[1].id),
                json!({"prompt":"dashboard message", "executor_config":{"executor":"CLAUDE_CODE"}}),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{delivered}");
            assert_eq!(delivered["data"]["outcome"], "routed_to_cli", "{delivered}");
            let (status, confirmed) =
                request(&app, "POST", &confirm_url, json!({}), Some(&token)).await;
            assert_eq!(status, StatusCode::OK, "{confirmed}");
            assert_eq!(confirmed["data"]["phase"], "confirmed");
            let (_, repeated) = request(&app, "POST", &confirm_url, json!({}), Some(&token)).await;
            assert_eq!(
                repeated["data"]["confirmed_at"],
                confirmed["data"]["confirmed_at"]
            );
            server::routes::session_handover::reconcile(
                &deployment,
                Utc::now() + Duration::hours(1),
            )
            .await
            .unwrap();
            assert_eq!(
                db::models::session_handover::SessionHandover::find(pool, operation_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .phase,
                "confirmed"
            );
            let (status, deleted) = request(
                &app,
                "DELETE",
                &format!("/api/workspaces/{}", workspace.id),
                json!({}),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{deleted}");
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while Workspace::find_by_id(pool, workspace.id)
                    .await
                    .unwrap()
                    .is_some()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(
                db::models::session_handover::SessionHandover::find(pool, operation_id)
                    .await
                    .unwrap()
                    .is_none()
            );
            continue;
        }
        let mut newer_id = None;
        if scenario == "newer" {
            let before_pid = fs::read_to_string(cwd.join("agent-pid")).unwrap();
            let target = local_deployment::pty::locate_cli_tmux_target(workspace.id)
                .await
                .unwrap();
            let newer_pid = tokio::process::Command::new("tmux")
                .args([
                    "-L",
                    &socket.0,
                    "respawn-pane",
                    "-k",
                    "-t",
                    &local_deployment::pty::cli_workspace_pane_id(workspace.id)
                        .await
                        .unwrap(),
                    "-c",
                ])
                .arg(&cwd)
                .arg("exec claude --resume newer-pane")
                .status()
                .await
                .unwrap();
            assert!(newer_pid.success());
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while fs::read_to_string(cwd.join("agent-pid")).ok().as_deref()
                    == Some(before_pid.as_str())
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(local_deployment::pty::cli_tmux_target_exists(&target).await);
            newer_id = Some(
                CliPaneBinding::record_launch(
                    pool,
                    workspace.id,
                    sessions[2].id,
                    Some(&Uuid::new_v4().to_string()),
                    CliPaneBoundVia::CliResume,
                )
                .await
                .unwrap()
                .id,
            );
            fs::write(cwd.join("args"), "newer-pane-marker").unwrap();
        }
        if scenario == "restart" {
            let restarted_deployment = LocalDeployment::new(shutdown.child_token()).await.unwrap();
            restarted_deployment
                .pty()
                .set_resume_executable(env!("CARGO_BIN_EXE_server").into())
                .unwrap();
            server::routes::session_handover::reconcile(
                &restarted_deployment,
                Utc::now() + Duration::hours(1),
            )
            .await
            .unwrap();
            let restarted = server::routes::router(restarted_deployment)
                .oneshot(())
                .await
                .unwrap();
            assert_eq!(
                request(
                    &restarted,
                    "GET",
                    &format!("/api/handovers/{id}"),
                    json!({}),
                    None
                )
                .await
                .1["data"]["binding_id"],
                successor_binding
            );
        }
        if scenario == "crash" {
            let saved = db::models::session_handover::SessionHandover::find(pool, operation_id)
                .await
                .unwrap()
                .unwrap();
            let launch: Value = serde_json::from_str(&saved.launch_json).unwrap();
            let pid = fs::read_to_string(cwd.join("agent-pid")).unwrap();
            assert!(
                Command::new("kill")
                    .args(["-KILL", &pid])
                    .status()
                    .unwrap()
                    .success()
            );
            let exit = std::path::Path::new(launch["successor_exit"].as_str().unwrap());
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while !exit.exists() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        if scenario == "fallback_failure" {
            fs::write(&fake, "#!/bin/sh\nexit 23\n").unwrap();
        }
        if scenario == "delayed_fallback_failure" {
            fs::write(&fake, "#!/bin/sh\nprintf '%s' \"$$\" > \"$PWD/agent-pid\"\nwhile :; do /bin/sleep 1; done\n").unwrap();
        }
        if scenario == "deadline" {
            sqlx::query("UPDATE session_handovers SET deadline_at = ? WHERE operation_id = ?")
                .bind(Utc::now() - Duration::seconds(1))
                .bind(operation_id)
                .execute(pool)
                .await
                .unwrap();
            assert_eq!(
                request(&app, "POST", &confirm_url, json!({}), Some(&token))
                    .await
                    .0,
                StatusCode::CONFLICT
            );
        }
        if scenario == "fallback_intent_restart" {
            sqlx::query("UPDATE session_handovers SET rollback_started = 1, fallback_started_at = ? WHERE operation_id = ?").bind(Utc::now()).bind(operation_id).execute(pool).await.unwrap();
        }
        if matches!(
            scenario,
            "legacy_rebuilt"
                | "legacy_refused"
                | "legacy_missing_allowlist"
                | "legacy_all"
                | "legacy_mismatch"
                | "legacy_wrong_cwd"
                | "legacy_stale_mcp"
                | "legacy_restart_mcp"
                | "legacy_restricted_restart_mcp"
        ) {
            let saved = db::models::session_handover::SessionHandover::find(pool, operation_id)
                .await
                .unwrap()
                .unwrap();
            let mut launch: Value = serde_json::from_str(&saved.launch_json).unwrap();
            let args = fs::read_to_string(cwd.join("args")).unwrap();
            let args: Vec<_> = args.lines().collect();
            let selector = args.iter().position(|arg| *arg == "--session-id").unwrap();
            let last_flag = args
                .iter()
                .position(|arg| arg.starts_with("/goal"))
                .unwrap();
            let flags = args[selector + 2..last_flag]
                .iter()
                .map(|arg| (*arg).into())
                .collect();
            let mut spec = executors::executors::cli::CliLaunchSpec::new("claude", flags)
                .with_resume(executors::executors::cli::CliResume::Flag(
                    "--resume".into(),
                ));
            spec.short_tmp = Some(utils::workspace_tmp::path(workspace.id));
            spec.session_args = args[..selector].iter().map(|arg| (*arg).into()).collect();
            if scenario == "legacy_wrong_cwd" {
                launch["cwd"] = json!(root.join("worktrees"));
            }
            if let Some(entry) = restricted_mcp {
                spec.base_args
                    .retain(|arg| arg != "--dangerously-skip-permissions");
                let config = spec
                    .base_args
                    .windows(2)
                    .find(|args| args[0] == "--mcp-config")
                    .unwrap();
                let mut mcp: Value =
                    serde_json::from_slice(&fs::read(&config[1]).unwrap()).unwrap();
                mcp["mcpServers"]["bettercoding"] = entry;
                fs::write(&config[1], mcp.to_string()).unwrap();
                let settings = spec
                    .base_args
                    .windows(2)
                    .find(|args| args[0] == "--settings")
                    .unwrap();
                let mut restricted: Value =
                    serde_json::from_slice(&fs::read(&settings[1]).unwrap()).unwrap();
                restricted["deniedMcpServers"] = json!([{"serverName": "bettercoding"}]);
                fs::write(&settings[1], restricted.to_string()).unwrap();
            }
            if matches!(scenario, "legacy_stale_mcp" | "legacy_restart_mcp") {
                let config = spec
                    .base_args
                    .windows(2)
                    .find(|args| args[0] == "--mcp-config")
                    .unwrap();
                fs::write(
                    &config[1],
                    json!({"mcpServers":{"bettercoding":{
                        "type":"stdio", "command":"/bin/false", "args":["mcp"],
                        "env":{"BC_BACKEND_URL":"http://127.0.0.1:0"}
                    }}})
                    .to_string(),
                )
                .unwrap();
            }
            let mut legacy = local_deployment::pty::cli_handover_bootstrap(
                workspace.id,
                &spec,
                Some(&native),
                None,
                std::path::Path::new(launch["fallback_exit"].as_str().unwrap()),
                &[
                    ("BC_HANDOVER_CAPABILITY", &format!("{token}-fallback")),
                    ("BC_HANDOVER_OPERATION_ID", ""),
                ],
            )
            .unwrap();
            if scenario == "legacy_refused" {
                legacy.push_str("; echo unexpected > legacy-executed");
            }
            if matches!(scenario, "legacy_missing_allowlist" | "legacy_mismatch") {
                let settings = spec
                    .base_args
                    .windows(2)
                    .find(|args| args[0] == "--settings")
                    .unwrap();
                let replacement = if scenario == "legacy_mismatch" {
                    r#"{"allowedMcpServers":[{"serverName":"different"}]}"#
                } else {
                    "{}"
                };
                fs::write(&settings[1], replacement).unwrap();
            }
            launch.as_object_mut().unwrap().remove("fallback");
            launch["fallback_bootstrap"] = json!(legacy);
            sqlx::query("UPDATE session_handovers SET launch_json = ? WHERE operation_id = ?")
                .bind(launch.to_string())
                .bind(operation_id)
                .execute(pool)
                .await
                .unwrap();
        }
        if matches!(
            scenario,
            "slow_restore"
                | "expired_restore"
                | "stale_permit"
                | "permit_replay"
                | "permit_wrong_echo"
                | "permit_restart"
                | "confirmation_cleanup"
                | "cleanup_write_failure"
                | "legacy_restart_mcp"
                | "legacy_restricted_restart_mcp"
                | "server_exit_before_claude"
                | "server_exit_after_claude"
                | "server_exit_with_stalled_launcher"
                | "moved_live_fallback"
        ) {
            exercise_permit(
                &deployment,
                &app,
                &cwd,
                operation_id,
                workspace.id,
                &native,
                &token,
                scenario,
            )
            .await;
            continue;
        }
        let now = if matches!(scenario, "crash" | "restart") {
            Utc::now()
        } else {
            Utc::now() + Duration::hours(1)
        };
        server::routes::session_handover::reconcile(&deployment, now)
            .await
            .unwrap();
        if matches!(
            scenario,
            "legacy_refused"
                | "legacy_missing_allowlist"
                | "legacy_all"
                | "legacy_mismatch"
                | "legacy_wrong_cwd"
        ) {
            let refused = db::models::session_handover::SessionHandover::find(pool, operation_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(refused.phase, "failed");
            assert!(refused.failure.unwrap().contains("Legacy fallback refused"));
            assert!(refused.fallback_started_at.is_none());
            assert!(!cwd.join("legacy-executed").exists());
            continue;
        }
        if scenario == "legacy_stale_mcp" {
            let args = fs::read_to_string(cwd.join("args")).unwrap();
            let args: Vec<_> = args.lines().collect();
            let config = args
                .windows(2)
                .find(|args| args[0] == "--mcp-config")
                .unwrap();
            let config: Value = serde_json::from_slice(&fs::read(config[1]).unwrap()).unwrap();
            let supplement = &config["mcpServers"]["bettercoding"];
            assert_eq!(
                supplement["command"],
                json!(std::env::current_exe().unwrap())
            );
            let port = utils::port_file::read_port_file("bettercoding")
                .await
                .unwrap();
            assert_eq!(
                supplement["env"]["BC_BACKEND_URL"],
                json!(format!("http://127.0.0.1:{port}"))
            );
        }
        if !matches!(scenario, "success" | "newer" | "fallback_failure") {
            let pending = db::models::session_handover::SessionHandover::find(pool, operation_id)
                .await
                .unwrap()
                .unwrap();
            assert_ne!(pending.phase, "rolled_back");
            if matches!(
                scenario,
                "fallback_intent_restart" | "fallback_launch_restart"
            ) {
                if scenario == "fallback_launch_restart" {
                    sqlx::query("UPDATE cli_pane_bindings SET session_id = ?, claude_session_id = ?, bound_via = 'cli-fresh' WHERE id = ?")
                        .bind(sessions[1].id).bind(&pending.successor_native_session_id).bind(pending.binding_id).execute(pool).await.unwrap();
                    sqlx::query("UPDATE session_handovers SET fallback_pid = NULL, fallback_start_time = NULL WHERE operation_id = ?").bind(operation_id).execute(pool).await.unwrap();
                }
                let pid = fs::read_to_string(cwd.join("agent-pid")).unwrap();
                let recovered = LocalDeployment::new(shutdown.child_token()).await.unwrap();
                server::routes::session_handover::reconcile(&recovered, Utc::now())
                    .await
                    .unwrap();
                assert_eq!(fs::read_to_string(cwd.join("agent-pid")).unwrap(), pid);
            }

            if scenario == "delayed_fallback_failure" {
                let pid = fs::read_to_string(cwd.join("agent-pid")).unwrap();
                assert!(
                    Command::new("kill")
                        .args(["-KILL", &pid])
                        .status()
                        .unwrap()
                        .success()
                );
                let launch: Value = serde_json::from_str(&pending.launch_json).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    while !std::path::Path::new(
                        launch["fallback_attempt"]["exit"].as_str().unwrap(),
                    )
                    .exists()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            } else if scenario == "fallback_deadline" {
                let pid = fs::read_to_string(cwd.join("agent-pid")).unwrap();
                server::routes::session_handover::reconcile(
                    &deployment,
                    pending.fallback_started_at.unwrap() + Duration::seconds(901),
                )
                .await
                .unwrap();
                assert!(std::path::Path::new(&format!("/proc/{}", pid.trim())).exists());
            } else {
                let (status, _) = request(
                    &app,
                    "POST",
                    &format!("/api/workspaces/{}/cli-activity", workspace.id),
                    json!({"hook_event_name":"SessionStart","session_id":native}),
                    Some("stale-operation"),
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT);
                assert!(
                    db::models::session_handover::SessionHandover::find(pool, operation_id)
                        .await
                        .unwrap()
                        .unwrap()
                        .fallback_ready_at
                        .is_none()
                );
                let (status, _) = request(
                    &app,
                    "POST",
                    &format!("/api/workspaces/{}/cli-activity", workspace.id),
                    json!({"hook_event_name":"SessionStart", "session_id":native}),
                    Some(&format!("{token}-fallback")),
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT);
            }
            if scenario == "late_fallback_receipt" {
                sqlx::query("UPDATE session_handovers SET fallback_started_at = ?, fallback_ready_at = ? WHERE operation_id = ?")
                    .bind(Utc::now()-Duration::seconds(901)).bind(Utc::now()).bind(operation_id).execute(pool).await.unwrap();
            }
            if scenario == "stale_fallback_identity" {
                sqlx::query("UPDATE session_handovers SET fallback_start_time = 'stale-process' WHERE operation_id = ?").bind(operation_id).execute(pool).await.unwrap();
                server::routes::session_handover::reconcile(&deployment, Utc::now())
                    .await
                    .unwrap();
                assert_ne!(
                    db::models::session_handover::SessionHandover::find(pool, operation_id)
                        .await
                        .unwrap()
                        .unwrap()
                        .phase,
                    "rolled_back"
                );
                server::routes::session_handover::reconcile(
                    &deployment,
                    pending.fallback_started_at.unwrap() + Duration::seconds(901),
                )
                .await
                .unwrap();
            } else {
                server::routes::session_handover::reconcile(&deployment, Utc::now())
                    .await
                    .unwrap();
            }
        }
        let saved = db::models::session_handover::SessionHandover::find(pool, operation_id)
            .await
            .unwrap()
            .unwrap();
        if scenario == "newer" {
            assert_eq!(saved.phase, "failed");
            assert_eq!(
                CliPaneBinding::find_active_for_workspace(pool, workspace.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
                newer_id.unwrap()
            );
            assert_eq!(
                fs::read_to_string(cwd.join("args")).unwrap(),
                "newer-pane-marker"
            );
        } else if matches!(
            scenario,
            "fallback_deadline" | "stale_fallback_identity" | "late_fallback_receipt"
        ) {
            assert_eq!(saved.phase, "failed");
            assert!(saved.failure.unwrap().contains("needs recovery"));
        } else if matches!(scenario, "fallback_failure" | "delayed_fallback_failure") {
            assert_eq!(saved.phase, "failed");
            assert!(
                saved
                    .failure
                    .unwrap()
                    .to_lowercase()
                    .contains("fallback failed")
            );
        } else {
            assert_eq!(saved.phase, "rolled_back", "{:?}", saved.failure);
            let args = fs::read_to_string(cwd.join("args")).unwrap();
            if scenario != "delayed_fallback_failure" {
                assert!(args.contains(&format!("--resume\n{native}\n")), "{args}");
            }
            let active = CliPaneBinding::find_active_for_workspace(pool, workspace.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(active.session_id, sessions[0].id);
            assert_eq!(active.claude_session_id.as_deref(), Some(native.as_str()));
            if scenario == "crash" {
                let (status,delivered)=request(&app,"POST",&format!("/api/sessions/{}/follow-up",sessions[0].id),json!({"prompt":"named fallback dashboard message","executor_config":{"executor":"CLAUDE_CODE"}}),None).await;
                assert_eq!(status, StatusCode::OK, "{delivered}");
                assert_eq!(delivered["data"]["outcome"], "routed_to_cli", "{delivered}");
            }
        }
        assert_eq!(
            request(&app, "POST", &confirm_url, json!({}), Some(&token))
                .await
                .0,
            StatusCode::CONFLICT
        );
        fs::write(&fake, &original_fake).unwrap();
    }
    shutdown.cancel();
}

#[allow(clippy::too_many_arguments)]
async fn exercise_permit(
    deployment: &LocalDeployment,
    app: &App,
    cwd: &std::path::Path,
    operation_id: Uuid,
    workspace_id: Uuid,
    native: &str,
    token: &str,
    scenario: &str,
) {
    use std::{os::unix::fs::MetadataExt, time::Duration as Wait};

    use db::models::session_handover::SessionHandover;
    use server::routes::session_handover::{HandoverWindows, reconcile_with_windows};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let config = std::path::PathBuf::from(std::env::var_os("CLAUDE_CONFIG_DIR").unwrap());
    let project = config.join("projects/handover");
    fs::create_dir_all(&project).unwrap();
    for dir in [project.as_path(), project.parent().unwrap()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let transcript = project.join(format!("{native}.jsonl"));
    let archive = transcript.with_extension("jsonl.zst");
    let source = cwd.join("fixture-source");
    fs::write(&source, b"fixture transcript\n").unwrap();
    let owner = fs::metadata(&source).unwrap();
    assert!(
        Command::new(cwd.join("../../bin/real-zstd"))
            .args(["-q", "-o"])
            .arg(&archive)
            .arg(&source)
            .status()
            .unwrap()
            .success()
    );
    let record = transcript.with_extension("jsonl.zst.meta");
    fs::write(&record, format!(
        "version=1\nnative_id={native}\nsha256=a4efb28c1727da06107bee9c9eaedbe5dd7815d34263b8659b1692246b50a9ae\nbytes=19\nuid={}\ngid={}\nmode=0600\nmtime_ns=1000000000\n", owner.uid(), owner.gid(),
    )).unwrap();
    for file in [&archive, &record] {
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let gate = cwd.join("decoder.gate");
    let readiness = cwd.join("decoder.ready");
    assert!(
        Command::new("mkfifo")
            .args([&gate, &readiness])
            .status()
            .unwrap()
            .success()
    );
    let mut gate = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_sender(&gate)
        .unwrap();
    let mut readiness = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(readiness)
        .unwrap();
    let pool = &deployment.db().pool;
    let read = || async {
        SessionHandover::find(pool, operation_id)
            .await
            .unwrap()
            .unwrap()
    };
    let before = fs::read_to_string(cwd.join("agent-pid")).unwrap();
    static SLOW_RESTORE_STARTED: std::sync::OnceLock<tokio::time::Instant> =
        std::sync::OnceLock::new();
    let windows = HandoverWindows {
        restore: Some(Wait::from_secs(2)),
        native: Some(Wait::from_secs(2)),
        restore_started: (scenario == "slow_restore").then_some(&SLOW_RESTORE_STARTED),
    };
    let confirmation_gate = if matches!(scenario, "confirmation_cleanup" | "cleanup_write_failure")
    {
        let gate = cwd.join("confirmation.gate");
        let ready = cwd.join("confirmation.ready");
        assert!(
            Command::new("mkfifo")
                .args([&gate, &ready])
                .status()
                .unwrap()
                .success()
        );
        let mut options = tokio::net::unix::pipe::OpenOptions::new();
        options.read_write(true);
        Some((
            options.open_sender(gate).unwrap(),
            options.open_receiver(ready).unwrap(),
        ))
    } else {
        None
    };
    let restart_mcp = matches!(
        scenario,
        "legacy_restart_mcp" | "legacy_restricted_restart_mcp"
    );
    let before_start = scenario == "server_exit_before_claude" || restart_mcp;
    let stalled = scenario == "server_exit_with_stalled_launcher";
    let separate = before_start || stalled || scenario == "server_exit_after_claude";
    if stalled {
        // Keep the consumed permit's launcher alive without a native Claude identity.
        fs::write(
            std::path::Path::new(&std::env::var_os("BC_HANDOVER_TEST_ROOT").unwrap())
                .join("bin/claude"),
            "#!/bin/sh\ntrap '' TERM\nprintf '%s' \"$$\" > agent-pid\nexec /bin/sleep 60\n",
        )
        .unwrap();
    }
    let mut server = if separate {
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "guarded_handover_restore_permit_and_legacy_recovery",
                "--nocapture",
            ])
            .env("BC_HANDOVER_RECONCILE_CHILD", "1")
            .kill_on_drop(true);
        if stalled {
            command.env("BC_HANDOVER_STALLED_LAUNCHER", "1");
            sqlx::query("UPDATE session_handovers SET deadline_at = ? WHERE operation_id = ?")
                .bind(Utc::now() - Duration::seconds(1))
                .bind(operation_id)
                .execute(pool)
                .await
                .unwrap();
        }
        if before_start {
            assert!(
                Command::new("mkfifo")
                    .args([cwd.join("before-start.gate"), cwd.join("server-exit.ready")])
                    .status()
                    .unwrap()
                    .success()
            );
        } else {
            let gate = cwd.join("after-start.gate");
            assert!(
                Command::new("mkfifo")
                    .args([&gate, &gate.with_extension("gate.ready")])
                    .status()
                    .unwrap()
                    .success()
            );
            command.env("BC_HANDOVER_AFTER_START_GATE", gate).env(
                "BC_HANDOVER_AFTER_START_PANE",
                local_deployment::pty::cli_workspace_pane_id(workspace_id)
                    .await
                    .unwrap(),
            );
        }
        Some(command.spawn().unwrap())
    } else {
        None
    };
    let reconcile_deployment = deployment.clone();
    let task = (!separate).then(|| {
        tokio::spawn(async move {
            reconcile_with_windows(
                &reconcile_deployment,
                Utc::now() + Duration::hours(1),
                windows,
            )
            .await
            .unwrap();
        })
    });
    let mut ready = [0; 6];
    if tokio::time::timeout(Wait::from_secs(4), readiness.read_exact(&mut ready))
        .await
        .is_err()
    {
        let pending = read().await;
        panic!(
            "{scenario}: decoder did not report readiness; phase={}, failure={:?}",
            pending.phase, pending.failure
        );
    }
    assert_eq!(&ready, b"ready\n");
    let decoder: u32 = fs::read_to_string(cwd.join("decoder.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let pending = read().await;
    assert!(pending.fallback_started_at.is_none());
    let launch: Value = serde_json::from_str(&pending.launch_json).unwrap();
    let attempt = &launch["fallback_attempt"];
    let socket_dir = utils::workspace_tmp::path(workspace_id);
    let permit = fs::read_dir(socket_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path().join("permit"))
        .find(|path| path.exists())
        .unwrap();
    if scenario == "permit_wrong_echo" {
        let task = task.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!permit.exists());
        fs::create_dir(permit.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&permit).unwrap();
        gate.write_all(b"go\n").await.unwrap();
        let (mut stream, _) = tokio::time::timeout(Wait::from_secs(4), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let expected = format!(
            "{} {}\n",
            attempt["id"].as_str().unwrap(),
            pending.binding_id
        );
        let mut request = vec![0; expected.len()];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(request, expected.as_bytes());
        let wrong = format!("{} {}\n", Uuid::new_v4(), pending.binding_id);
        stream.write_all(wrong.as_bytes()).await.unwrap();
        stream
            .write_all(&Utc::now().timestamp_millis().to_be_bytes())
            .await
            .unwrap();
        let exit = std::path::Path::new(attempt["exit"].as_str().unwrap());
        bounded_until(scenario, "helper exit after wrong echo", || exit.exists()).await;
        assert!(read().await.fallback_started_at.is_none());
        assert_eq!(fs::read_to_string(cwd.join("agent-pid")).unwrap(), before);
        let name = local_deployment::pty::cli_tmux_session_name(workspace_id);
        let screen = Command::new("tmux")
            .args([
                "-L",
                &std::env::var("BC_CLI_TMUX_SOCKET").unwrap(),
                "capture-pane",
                "-J",
                "-p",
                "-t",
                &name,
            ])
            .output()
            .unwrap();
        assert!(screen.status.success());
        assert!(
            String::from_utf8_lossy(&screen.stdout)
                .contains("handover launch permit names a different attempt or binding")
        );
        sqlx::query("UPDATE session_handovers SET phase = 'failed' WHERE operation_id = ?")
            .bind(operation_id)
            .execute(pool)
            .await
            .unwrap();
        return;
    }
    if let Some(mut server) = server.take() {
        let before_gate = cwd.join("before-start.gate");
        let after_gate = cwd.join("after-start.gate");
        let mut reader = tokio::net::unix::pipe::OpenOptions::new()
            .read_write(true)
            .open_receiver(if before_start {
                cwd.join("server-exit.ready")
            } else {
                after_gate.with_extension("gate.ready")
            })
            .unwrap();
        let mut writer = tokio::net::unix::pipe::OpenOptions::new()
            .read_write(true)
            .open_sender(if before_start {
                &before_gate
            } else {
                &after_gate
            })
            .unwrap();
        gate.write_all(b"go\n").await.unwrap();
        tokio::time::timeout(Wait::from_secs(4), reader.read_exact(&mut ready))
            .await
            .unwrap()
            .unwrap();
        if before_start {
            assert!(read().await.fallback_started_at.is_none());
        } else {
            bounded_until(scenario, "replacement Claude PID", || {
                fs::read_to_string(cwd.join("agent-pid"))
                    .is_ok_and(|pid| pid.parse::<u32>().is_ok() && pid != before)
            })
            .await;
            tokio::time::timeout(Wait::from_secs(2), async {
                while read().await.fallback_started_at.is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        server.kill().await.unwrap();
        if stalled {
            use db::models::workspace_spawn_reservation::WorkspaceSpawnReservation;
            let consumed = read().await;
            let journal: Value = serde_json::from_str(&consumed.launch_json).unwrap();
            let attempt = &journal["fallback_attempt"];
            let helper = &attempt["helper"];
            let pid = helper["pid"].as_u64().unwrap() as u32;
            let start = helper["start"].as_str().unwrap();
            let launcher = fs::read_to_string(cwd.join("agent-pid"))
                .unwrap()
                .parse()
                .unwrap();
            bounded_until(scenario, "stalled launcher exec", || {
                fs::read_to_string(format!("/proc/{launcher}/comm"))
                    .is_ok_and(|name| name.trim_end() == "sleep")
            })
            .await;
            let launcher_start = utils::process::process_start_time(launcher).unwrap();
            let deadline = serde_json::from_value::<chrono::DateTime<Utc>>(
                attempt["recovery_deadline"].clone(),
            )
            .unwrap();
            let fence = attempt["fence"].as_str().unwrap();
            let restarted = LocalDeployment::new(CancellationToken::new())
                .await
                .unwrap();
            let running: SessionHandover = sqlx::query_as(
                "SELECT * FROM session_handovers WHERE request_id = 'server_exit_after_claude'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            let running_journal: Value = serde_json::from_str(&running.launch_json).unwrap();
            let running_helper = &running_journal["fallback_attempt"]["helper"];
            let running_pid = running_helper["pid"].as_u64().unwrap() as u32;
            let running_start = running_helper["start"].as_str().unwrap();
            let running_native = fs::read_to_string(
                cwd.with_file_name("server_exit_after_claude")
                    .join("agent-pid"),
            )
            .unwrap()
            .parse()
            .unwrap();
            assert!(local_deployment::pty::handover_native_matches(
                running_pid,
                running_start,
                running_native,
                &running.fallback_session_id,
                true
            ));
            let still_holds_fence = || async {
                assert_eq!(
                    WorkspaceSpawnReservation::find(pool, workspace_id)
                        .await
                        .unwrap()
                        .unwrap()
                        .fence,
                    fence
                );
            };
            let exited = |pid, start: &str| {
                local_deployment::pty::handover_process_exited(pid, start).unwrap()
            };
            assert!(attempt["cleanup"].is_null());
            let pane = helper["pane"].as_str().unwrap();
            let running_pane = running_helper["pane"].as_str().unwrap();
            assert!(
                Command::new("tmux")
                    .args([
                        "-L",
                        &std::env::var("BC_CLI_TMUX_SOCKET").unwrap(),
                        "join-pane",
                        "-d",
                        "-s",
                        running_pane,
                        "-t",
                        pane
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
            // Keep the control pane in the same tmux session without opening a second operation.
            running.set_phase(pool, "rolled_back", None).await.unwrap();
            let unreadable = cwd.join("../../bin/unreadable-pane");
            fs::write(&unreadable, pane).unwrap();
            reconcile_with_windows(&restarted, deadline, windows)
                .await
                .unwrap();
            assert_eq!(read().await.launch_json, consumed.launch_json);
            assert!(!exited(pid, start));
            still_holds_fence().await;
            fs::remove_file(unreadable).unwrap();
            reconcile_with_windows(&restarted, deadline - Duration::milliseconds(1), windows)
                .await
                .unwrap();
            assert_eq!(read().await.launch_json, consumed.launch_json);
            still_holds_fence().await;
            sqlx::query("CREATE TRIGGER reject_consumed_cleanup BEFORE UPDATE OF launch_json ON session_handovers WHEN json_extract(NEW.launch_json, '$.fallback_attempt.cleanup') = 'recovery_timeout' BEGIN SELECT RAISE(ABORT, 'fixture rejects cleanup'); END")
                .execute(pool).await.unwrap();
            assert!(
                reconcile_with_windows(&restarted, deadline, windows)
                    .await
                    .is_err()
            );
            assert_eq!(read().await.launch_json, consumed.launch_json);
            assert!(!exited(pid, start));
            assert!(!exited(launcher, &launcher_start));
            still_holds_fence().await;
            sqlx::query("DROP TRIGGER reject_consumed_cleanup")
                .execute(pool)
                .await
                .unwrap();
            // Simulate the durable SessionStart write at the journal-to-signal boundary.
            sqlx::query("CREATE TRIGGER fixture_ready_after_journal AFTER UPDATE OF launch_json ON session_handovers WHEN json_extract(NEW.launch_json, '$.fallback_attempt.cleanup') = 'recovery_timeout' BEGIN UPDATE session_handovers SET fallback_ready_at = datetime('now','subsec'), fallback_pid = (SELECT fallback_pid FROM session_handovers WHERE request_id = 'server_exit_after_claude'), fallback_start_time = (SELECT fallback_start_time FROM session_handovers WHERE request_id = 'server_exit_after_claude') WHERE operation_id = NEW.operation_id; END").execute(pool).await.unwrap();
            sqlx::query("UPDATE session_handovers SET fallback_pid = ?, fallback_start_time = ? WHERE operation_id = ?")
                .bind(i64::from(running_native)).bind(utils::process::process_start_time(running_native).unwrap()).bind(running.operation_id).execute(pool).await.unwrap();
            reconcile_with_windows(&restarted, deadline, windows)
                .await
                .unwrap();
            let ready = read().await;
            assert_eq!(ready.fallback_pid, Some(i64::from(running_native)));
            let journal: Value = serde_json::from_str(&ready.launch_json).unwrap();
            assert!(journal["fallback_attempt"]["cleanup"].is_null());
            assert!(!exited(pid, start));
            assert!(!exited(launcher, &launcher_start));
            still_holds_fence().await;
            sqlx::query("DROP TRIGGER fixture_ready_after_journal")
                .execute(pool)
                .await
                .unwrap();
            sqlx::query("UPDATE session_handovers SET fallback_ready_at = NULL, fallback_pid = NULL, fallback_start_time = NULL WHERE operation_id = ?")
                .bind(operation_id).execute(pool).await.unwrap();
            reconcile_with_windows(&restarted, deadline, windows)
                .await
                .unwrap();
            let journal: Value = serde_json::from_str(&read().await.launch_json).unwrap();
            assert_eq!(journal["fallback_attempt"]["cleanup"], "recovery_timeout");
            assert_eq!(journal["fallback_attempt"]["id"], attempt["id"]);
            writer.write_all(b"go\n").await.unwrap();
            bounded_until(scenario, "stalled helper and launcher exit", || {
                exited(pid, start) && exited(launcher, &launcher_start)
            })
            .await;
            reconcile_with_windows(&restarted, deadline, windows)
                .await
                .unwrap();
            assert!(
                WorkspaceSpawnReservation::find(pool, workspace_id)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(read().await.phase, "failed");
            assert_eq!(
                SessionHandover::find(pool, running.operation_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .launch_json,
                running.launch_json
            );
            assert!(local_deployment::pty::handover_native_matches(
                running_pid,
                running_start,
                running_native,
                &running.fallback_session_id,
                true
            ));
            return;
        }
        if before_start {
            let pinned = read().await;
            let journal: Value = serde_json::from_str(&pinned.launch_json).unwrap();
            let helper = journal["fallback_attempt"]["helper"]["pid"]
                .as_u64()
                .unwrap();
            assert!(std::path::Path::new(&format!("/proc/{helper}/exe")).exists());
            reconcile_with_windows(deployment, Utc::now() + Duration::seconds(10), windows)
                .await
                .unwrap();
            let expired = read().await;
            let journal: Value = serde_json::from_str(&expired.launch_json).unwrap();
            assert_eq!(journal["fallback_attempt"]["cleanup"], "unused_permit");
            assert!(expired.fallback_started_at.is_none());
            assert_eq!(fs::read_to_string(cwd.join("agent-pid")).unwrap(), before);
        }
        writer.write_all(b"go\n").await.unwrap();
        if before_start {
            bounded_until(scenario, "attempt exit receipt after server exit", || {
                std::path::Path::new(attempt["exit"].as_str().unwrap()).exists()
            })
            .await;
            assert_eq!(fs::read_to_string(cwd.join("agent-pid")).unwrap(), before);
            fs::remove_file(before_gate).unwrap();
        }
        let retry_listener = if restart_mcp {
            let previous_port = utils::port_file::read_port_file("bettercoding")
                .await
                .unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            assert_ne!(port, previous_port);
            fs::write(
                std::env::temp_dir().join("bettercoding/bettercoding.port"),
                port.to_string(),
            )
            .unwrap();
            Some(listener)
        } else {
            None
        };
        let old = fs::read_to_string(cwd.join("agent-pid")).unwrap();
        reconcile_with_windows(deployment, Utc::now(), windows)
            .await
            .unwrap();
        let current = fs::read_to_string(cwd.join("agent-pid")).unwrap();
        assert_eq!(current == old, !before_start);
        if let Some(listener) = retry_listener {
            let args = fs::read_to_string(cwd.join("args")).unwrap();
            let args: Vec<_> = args.lines().collect();
            let path = args
                .windows(2)
                .find(|args| args[0] == "--mcp-config")
                .unwrap()[1];
            let config: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            if scenario == "legacy_restricted_restart_mcp" {
                assert!(!args.contains(&"--dangerously-skip-permissions"));
                assert!(args.contains(&"--strict-mcp-config"));
                let path = args
                    .windows(2)
                    .find(|args| args[0] == "--settings")
                    .unwrap()[1];
                let settings: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                assert_eq!(
                    settings["deniedMcpServers"],
                    json!([{"serverName": "bettercoding"}])
                );
                let servers = config["mcpServers"].as_object().unwrap();
                assert!(!servers.contains_key("bettercoding"));
                assert_eq!(
                    servers.get("approved"),
                    Some(&json!({"type": "stdio", "command": "/bin/false", "args": []}))
                );
            } else {
                let entry = &config["mcpServers"]["bettercoding"];
                let retry_port = listener.local_addr().unwrap().port();
                assert_eq!(
                    entry["env"]["BC_BACKEND_URL"],
                    json!(format!("http://127.0.0.1:{retry_port}"))
                );
                assert_eq!(entry["command"], json!(std::env::current_exe().unwrap()));
            }
        }
        return;
    }
    let task = task.unwrap();
    if let Some((mut writer, mut reader)) = confirmation_gate {
        gate.write_all(b"go\n").await.unwrap();
        tokio::time::timeout(Wait::from_secs(4), reader.read_exact(&mut ready))
            .await
            .unwrap()
            .unwrap();
        let running = read().await;
        let journal: Value = serde_json::from_str(&running.launch_json).unwrap();
        let helper = &journal["fallback_attempt"]["helper"];
        let pid = helper["pid"].as_u64().unwrap() as u32;
        let start = helper["start"].as_str().unwrap();
        let child: u32 = fs::read_to_string(cwd.join("agent-pid"))
            .unwrap()
            .parse()
            .unwrap();
        let reject_cleanup = scenario == "cleanup_write_failure";
        if reject_cleanup {
            sqlx::query("CREATE TRIGGER fixture_reject_cleanup BEFORE UPDATE OF launch_json ON session_handovers WHEN json_extract(NEW.launch_json, '$.fallback_attempt.cleanup') = 'launch_timeout' BEGIN SELECT RAISE(ABORT, 'fixture rejects cleanup'); END")
                .execute(pool).await.unwrap();
            let (status, _) = request(
                app,
                "POST",
                &format!("/api/workspaces/{workspace_id}/cli-activity"),
                json!({"hook_event_name":"SessionStart", "session_id":native}),
                Some(&format!("{token}-fallback")),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert!(read().await.fallback_ready_at.is_some());
        }
        tokio::time::timeout(Wait::from_secs(4), task)
            .await
            .unwrap()
            .unwrap();
        let pending = read().await;
        assert_eq!(pending.phase, "awaiting_confirmation");
        assert!(!local_deployment::pty::handover_process_exited(pid, start).unwrap());
        assert!(std::path::Path::new(&format!("/proc/{child}/exe")).exists());
        let journal: Value = serde_json::from_str(&pending.launch_json).unwrap();
        if reject_cleanup {
            assert!(journal["fallback_attempt"]["cleanup"].is_null());
            sqlx::query("DROP TRIGGER fixture_reject_cleanup")
                .execute(pool)
                .await
                .unwrap();
            writer.write_all(b"go\n").await.unwrap();
            let result = std::path::Path::new(helper["result"].as_str().unwrap());
            bounded_until(
                scenario,
                "helper confirmation, finished receipt, or exit",
                || {
                    result.with_file_name("confirmed").exists()
                        || result.with_file_name("finished").exists()
                        || local_deployment::pty::handover_process_exited(pid, start).unwrap()
                },
            )
            .await;
            assert!(!local_deployment::pty::handover_process_exited(pid, start).unwrap());
            assert_eq!(
                fs::read_to_string(result.with_file_name("confirmed"))
                    .unwrap()
                    .trim()
                    .parse::<u32>()
                    .unwrap(),
                pid
            );
            assert_eq!(read().await.phase, "awaiting_confirmation");
            let (status, _) = request(
                app,
                "POST",
                &format!("/api/workspaces/{workspace_id}/cli-activity"),
                json!({"hook_event_name":"SessionStart", "session_id":native}),
                Some(&format!("{token}-fallback")),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            reconcile_with_windows(deployment, Utc::now(), windows)
                .await
                .unwrap();
            let recovered = read().await;
            assert_eq!(recovered.phase, "rolled_back");
            assert_eq!(recovered.fallback_pid, Some(i64::from(child)));
            assert!(!local_deployment::pty::handover_process_exited(pid, start).unwrap());
            assert!(std::path::Path::new(&format!("/proc/{child}/exe")).exists());
            return;
        }
        assert_eq!(journal["fallback_attempt"]["cleanup"], "launch_timeout");
        writer.write_all(b"go\n").await.unwrap();
        bounded_until(scenario, "helper exit after launch timeout", || {
            local_deployment::pty::handover_process_exited(pid, start).unwrap()
        })
        .await;
        reconcile_with_windows(deployment, Utc::now(), windows)
            .await
            .unwrap();
        assert_eq!(read().await.phase, "failed");
        assert!(!std::path::Path::new(&format!("/proc/{child}/exe")).exists());
        return;
    }
    if scenario == "expired_restore" {
        tokio::time::timeout(Wait::from_secs(4), task)
            .await
            .unwrap()
            .unwrap();
        assert!(read().await.failure.unwrap().contains("restore deadline"));
        assert!(!permit.exists());
        gate.write_all(b"go\n").await.unwrap();
        bounded_until(
            scenario,
            "attempt exit receipt after restore deadline",
            || std::path::Path::new(attempt["exit"].as_str().unwrap()).exists(),
        )
        .await;
        assert_eq!(fs::read_to_string(cwd.join("agent-pid")).unwrap(), before);
        assert!(!std::path::Path::new(&format!("/proc/{decoder}")).exists());
        return;
    }
    if scenario == "stale_permit" {
        let old = CliPaneBinding::find_active_for_workspace(pool, workspace_id)
            .await
            .unwrap()
            .unwrap();
        CliPaneBinding::record_launch(
            pool,
            workspace_id,
            old.session_id,
            Some(&pending.successor_native_session_id),
            CliPaneBoundVia::CliFresh,
        )
        .await
        .unwrap();
    }
    if scenario == "permit_replay" {
        let mut replay = tokio::net::UnixStream::connect(&permit).await.unwrap();
        replay
            .write_all(
                format!(
                    "{} {}\n",
                    attempt["id"].as_str().unwrap(),
                    pending.binding_id
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }
    if scenario == "permit_restart" {
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        gate.write_all(b"go\n").await.unwrap();
        bounded_until(
            scenario,
            "attempt exit receipt after permit cancellation",
            || std::path::Path::new(attempt["exit"].as_str().unwrap()).exists(),
        )
        .await;
        assert_eq!(fs::read_to_string(cwd.join("agent-pid")).unwrap(), before);
        let recovered = LocalDeployment::new(CancellationToken::new())
            .await
            .unwrap();
        recovered
            .pty()
            .set_resume_executable(env!("CARGO_BIN_EXE_server").into())
            .unwrap();
        reconcile_with_windows(&recovered, Utc::now(), windows)
            .await
            .unwrap();
        let resulting: Value = serde_json::from_str(&read().await.launch_json).unwrap();
        assert_ne!(resulting["fallback_attempt"]["id"], attempt["id"]);
    } else {
        if scenario == "slow_restore" {
            // Let a clock event elapse while the decoder remains pinned at the FIFO.
            assert!(
                tokio::time::timeout(Wait::from_millis(600), std::future::pending::<()>())
                    .await
                    .is_err()
            );
            assert!(read().await.fallback_started_at.is_none());
        }
        gate.write_all(b"go\n").await.unwrap();
        tokio::time::timeout(Wait::from_secs(4), task)
            .await
            .unwrap()
            .unwrap();
    }
    let after = read().await;
    assert_eq!(fs::read(&transcript).unwrap(), b"fixture transcript\n");
    if scenario == "stale_permit" {
        assert_eq!(after.phase, "failed");
        assert!(after.fallback_started_at.is_none());
        assert_eq!(fs::read_to_string(cwd.join("agent-pid")).unwrap(), before);
        return;
    }
    assert!(after.fallback_started_at.is_some(), "{:?}", after.failure);
    assert!(!permit.exists());
    assert_ne!(fs::read_to_string(cwd.join("agent-pid")).unwrap(), before);
    if scenario == "slow_restore" {
        let restore_started = *SLOW_RESTORE_STARTED.get().unwrap();
        let combined_deadline = restore_started + windows.native.unwrap();
        tokio::time::sleep_until(combined_deadline).await;
        assert!(tokio::time::Instant::now() >= combined_deadline);
        assert!(read().await.fallback_ready_at.is_none());
    }
    let (status, _) = request(
        app,
        "POST",
        &format!("/api/workspaces/{workspace_id}/cli-activity"),
        json!({"hook_event_name":"SessionStart", "session_id":native}),
        Some(&format!("{token}-fallback")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let ready = read().await;
    assert!(
        ready.fallback_ready_at.unwrap()
            < after.fallback_started_at.unwrap() + Duration::seconds(2)
    );
    if scenario == "moved_live_fallback" {
        // The running fallback moves to another tmux session before reconciliation.
        let journal: Value = serde_json::from_str(&ready.launch_json).unwrap();
        let pane = journal["fallback_attempt"]["helper"]["pane"]
            .as_str()
            .unwrap();
        let socket = std::env::var("BC_CLI_TMUX_SOCKET").unwrap();
        let elsewhere = format!("elsewhere-{}", workspace_id.simple());
        let elsewhere = elsewhere.as_str();
        for args in [
            &["new-session", "-d", "-s", elsewhere, "/bin/sleep 60"][..],
            &["join-pane", "-d", "-s", pane, "-t", elsewhere][..],
        ] {
            assert!(
                Command::new("/usr/bin/tmux")
                    .args(["-L", &socket])
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        reconcile_with_windows(deployment, Utc::now(), windows)
            .await
            .unwrap();
        let moved = read().await;
        assert_eq!(moved.phase, "failed", "{:?}", moved.failure);
        assert!(moved.failure.unwrap().contains("left the workspace pane"));
        let pid = u32::try_from(ready.fallback_pid.unwrap()).unwrap();
        let start = ready.fallback_start_time.as_deref().unwrap();
        assert!(!local_deployment::pty::handover_process_exited(pid, start).unwrap());
        return;
    }
    // Reconciliation uses the persisted deadline from the permit, even after restart.
    let restarted = LocalDeployment::new(CancellationToken::new())
        .await
        .unwrap();
    reconcile_with_windows(&restarted, Utc::now(), windows)
        .await
        .unwrap();
    assert_eq!(read().await.phase, "rolled_back");
}

async fn bounded_until(scenario: &str, event: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        while !condition() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{scenario}: timed out waiting for {event}"));
}

async fn adoption_contract(
    deployment: &LocalDeployment,
    app: &App,
    root: &std::path::Path,
    socket: &str,
) {
    use std::os::unix::fs::MetadataExt;

    use db::models::{
        claude_session_link::{ClaudeSessionBoundVia, ClaudeSessionLink},
        cli_native_file::{CliNativeFile, RegisterCliNativeFile},
    };
    let pool = &deployment.db().pool;
    let workspace = Workspace::create(
        pool,
        &CreateWorkspace {
            branch: "adoption".into(),
            name: None,
        },
        Uuid::new_v4(),
    )
    .await
    .unwrap();
    // Synthetic adoption evidence lives outside the managed orphan-sweep root.
    let cwd = root.join("adoption");
    fs::create_dir(&cwd).unwrap();
    Workspace::update_container_ref(pool, workspace.id, cwd.to_str().unwrap())
        .await
        .unwrap();
    let mut sessions = Vec::new();
    for executor in ["CODEX", "CLAUDE_CODE", "CLAUDE_CODE"] {
        sessions.push(
            Session::create(
                pool,
                &CreateSession {
                    executor: Some(executor.into()),
                    name: None,
                },
                Uuid::new_v4(),
                workspace.id,
            )
            .await
            .unwrap(),
        );
    }
    let native = Uuid::new_v4().to_string();
    let old_native = Uuid::new_v4().to_string();
    let transcript_dir = root.join("home/.claude/projects/adoption");
    fs::create_dir_all(&transcript_dir).unwrap();
    let transcript = transcript_dir.join(format!("{native}.jsonl"));
    fs::write(&transcript, "{}").unwrap();
    let metadata = fs::metadata(&transcript).unwrap();
    CliNativeFile::register(
        pool,
        &RegisterCliNativeFile {
            claude_session_id: &native,
            dir_path: transcript_dir.to_str().unwrap(),
            file_name: transcript.file_name().unwrap().to_str().unwrap(),
            discovered_workspace_id: Some(workspace.id),
            dev: metadata.dev() as i64,
            inode: metadata.ino() as i64,
            observed_size: 2,
            observed_mtime_ms: None,
        },
    )
    .await
    .unwrap();
    let task_dir = root.join("home/.claude/tasks").join(&native);
    fs::create_dir_all(&task_dir).unwrap();
    let binding = CliPaneBinding::record_launch(
        pool,
        workspace.id,
        sessions[0].id,
        Some(&old_native),
        CliPaneBoundVia::CliFresh,
    )
    .await
    .unwrap();
    let name = local_deployment::pty::cli_tmux_session_name(workspace.id);
    let launch_stderr = root.join("adoption-launch.stderr");
    let command = format!(
        "exec 2>'{}'; exec 9<'{}'; exec claude --dangerously-skip-permissions",
        launch_stderr.display(),
        task_dir.display()
    );
    assert!(
        Command::new("tmux")
            .args(["-L", socket, "new-session", "-d", "-s", &name, "-c"])
            .arg(&cwd)
            .arg(command)
            .status()
            .unwrap()
            .success()
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !cwd.join("agent-pid").exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|error| {
        let fake = root.join("bin/claude");
        let stderr = fs::read_to_string(&launch_stderr)
            .map(|output| output.chars().take(4096).collect::<String>());
        panic!(
            "adoption launch timed out: {error}; cwd_exists={}; task_dir_exists={}; \
             fake_exists={}; fake_mode={:?}; args_exists={}; token_exists={}; \
             agent_pid_exists={}; fixture_stderr={stderr:?}",
            cwd.exists(),
            task_dir.exists(),
            fake.exists(),
            fs::metadata(&fake).map(|metadata| metadata.permissions().mode() & 0o7777),
            cwd.join("args").exists(),
            cwd.join("token").exists(),
            cwd.join("agent-pid").exists(),
        );
    });
    let pid: u32 = fs::read_to_string(cwd.join("agent-pid"))
        .unwrap()
        .parse()
        .unwrap();
    let start = || {
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap()
            .rsplit_once(") ")
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    let start_time = start();
    let pane = local_deployment::pty::cli_workspace_pane_id(workspace.id)
        .await
        .unwrap();
    let payload = json!({ "workspace_id": workspace.id, "expected_binding_id": binding.id, "expected_session_id": sessions[0].id, "expected_native_session_id": old_native, "session_id": sessions[1].id, "native_session_id": native, "expected_pane_id": pane, "expected_pid": pid, "expected_start_time": start_time });
    for (field, value) in [
        ("expected_binding_id", json!(Uuid::new_v4())),
        ("expected_session_id", json!(Uuid::new_v4())),
        ("expected_native_session_id", json!(Uuid::new_v4())),
        ("expected_pane_id", json!("%999999")),
        ("expected_start_time", json!(start_time + 1)),
    ] {
        let mut invalid = payload.clone();
        invalid[field] = value;
        assert_eq!(
            request(app, "POST", "/api/sessions/adopt", invalid, None)
                .await
                .0,
            StatusCode::CONFLICT,
            "{field}"
        );
        assert_eq!(start(), start_time);
        assert_eq!(
            CliPaneBinding::find_active_for_workspace(pool, workspace.id)
                .await
                .unwrap()
                .unwrap()
                .session_id,
            sessions[0].id
        );
        assert!(
            ClaudeSessionLink::find(pool, &native)
                .await
                .unwrap()
                .is_none()
        );
    }
    let foreign = Workspace::create(
        pool,
        &CreateWorkspace {
            branch: "foreign".into(),
            name: None,
        },
        Uuid::new_v4(),
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE cli_native_files SET discovered_workspace_id = ? WHERE claude_session_id = ?",
    )
    .bind(foreign.id)
    .bind(&native)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        request(app, "POST", "/api/sessions/adopt", payload.clone(), None)
            .await
            .0,
        StatusCode::CONFLICT
    );
    sqlx::query(
        "UPDATE cli_native_files SET discovered_workspace_id = ? WHERE claude_session_id = ?",
    )
    .bind(workspace.id)
    .bind(&native)
    .execute(pool)
    .await
    .unwrap();
    ClaudeSessionLink::assign_cli(
        pool,
        &native,
        sessions[2].id,
        workspace.id,
        cwd.to_str().unwrap(),
        ClaudeSessionBoundVia::CliFresh,
    )
    .await
    .unwrap();
    assert_eq!(
        request(app, "POST", "/api/sessions/adopt", payload.clone(), None)
            .await
            .0,
        StatusCode::CONFLICT
    );
    sqlx::query("DELETE FROM claude_session_links WHERE claude_session_id = ?")
        .bind(&native)
        .execute(pool)
        .await
        .unwrap();
    let (status, result) = request(app, "POST", "/api/sessions/adopt", payload, None).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(start(), start_time);
    assert_eq!(
        local_deployment::pty::cli_workspace_pane_id(workspace.id)
            .await
            .unwrap(),
        pane
    );
    let active = CliPaneBinding::find_active_for_workspace(pool, workspace.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.session_id, sessions[1].id);
    assert_ne!(active.id, binding.id);
    let released = CliPaneBinding::find_by_id(pool, binding.id)
        .await
        .unwrap()
        .unwrap();
    assert!(released.released_at.is_some());
    assert_eq!(released.session_id, sessions[0].id);
    assert_eq!(
        released.claude_session_id.as_deref(),
        Some(old_native.as_str())
    );
    assert_eq!(active.claude_session_id.as_deref(), Some(native.as_str()));
    assert_eq!(
        ClaudeSessionLink::find(pool, &native)
            .await
            .unwrap()
            .unwrap()
            .session_id,
        sessions[1].id
    );
}
