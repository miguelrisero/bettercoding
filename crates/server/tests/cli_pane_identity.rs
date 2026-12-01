#![cfg(target_os = "linux")]

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use db::models::{
    cli_pane_binding::{CliPaneBinding, CliPaneBoundVia},
    session::{CreateSession, Session},
    workspace::{CreateWorkspace, Workspace},
    workspace_spawn_reservation::{SpawnReservationHolder, WorkspaceSpawnReservation},
};
use deployment::Deployment;
use local_deployment::LocalDeployment;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

struct ScratchSocket(String);

impl Drop for ScratchSocket {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.0, "kill-server"])
            .status();
    }
}

#[test]
fn pane_identity_survives_side_tasks_respawn_recreation_and_explicit_switch() {
    const FIXTURE: &str = "BC_PANE_IDENTITY_TEST_FIXTURE";
    if let Some(root) = std::env::var_os(FIXTURE) {
        let root = Path::new(&root);
        if std::env::var_os("BC_PANE_IDENTITY_TEST_INNER").is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .arg("--nocapture")
                .env("BC_PANE_IDENTITY_TEST_INNER", "1")
                .env("CODEX_HOME", root.join("codex"))
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        assert_eq!(
            std::env::var_os("CODEX_HOME").as_deref(),
            Some(root.join("codex").as_os_str())
        );
        for endpoint in ["BC_SHARED_API_BASE", "BC_SHARED_RELAY_API_BASE"] {
            assert_eq!(std::env::var(endpoint).as_deref(), Ok("http://127.0.0.1:0"));
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(pane_identity_in_scratch(root));
        return;
    }
    let scratch = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap();
    let temp = tempfile::tempdir_in(scratch).unwrap();
    let root = temp.path();
    for name in [
        "home",
        "codex",
        "outer-codex",
        "worktrees",
        "bin",
        "tmp",
        "data",
    ] {
        fs::create_dir(root.join(name)).unwrap();
    }
    let sentinel = root.join("outer-codex/config.toml");
    fs::write(&sentinel, "# untouched\n").unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pane_identity_survives_side_tasks_respawn_recreation_and_explicit_switch",
            "--nocapture",
        ])
        .env(FIXTURE, root)
        .env("HOME", root.join("home"))
        .env("CLAUDE_CONFIG_DIR", root.join("claude config"))
        .env("CODEX_HOME", root.join("outer-codex"))
        .env("TMPDIR", root.join("tmp"))
        .env("SHELL", "/bin/sh")
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("bin").display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .env("BC_DATA_DIR", root.join("data"))
        .env("BC_WORKTREE_BASE", root.join("worktrees"))
        .env(
            "BC_CLI_TMUX_SOCKET",
            format!("bc-identity-{}", Uuid::new_v4().simple()),
        )
        .env("DISABLE_CLI_TRANSCRIPT_INGEST", "1")
        .env("DISABLE_CLI_SESSION_REAP", "1")
        .env("BC_SHARED_API_BASE", "http://127.0.0.1:0")
        .env("BC_SHARED_RELAY_API_BASE", "http://127.0.0.1:0")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .status()
        .unwrap();
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "# untouched\n");
    assert_eq!(fs::read_dir(root.join("outer-codex")).unwrap().count(), 1);
    assert!(status.success());
}

fn write_executable(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[derive(Default)]
struct WorkspaceDirs(std::cell::RefCell<Vec<Uuid>>);

impl WorkspaceDirs {
    fn allocate(&self) -> Uuid {
        let id = Uuid::new_v4();
        assert!(!utils::workspace_tmp::path(id).exists());
        self.0.borrow_mut().push(id);
        id
    }
}

impl Drop for WorkspaceDirs {
    fn drop(&mut self) {
        for id in self.0.get_mut() {
            if let Err(error) = utils::workspace_tmp::remove(*id) {
                if std::thread::panicking() {
                    eprintln!("could not clean fixture workspace {id}: {error}");
                } else {
                    panic!("could not clean fixture workspace {id}: {error}");
                }
            }
        }
    }
}

async fn pane_identity_in_scratch(root: &Path) {
    let dirs = WorkspaceDirs::default();
    // Exercise the same destructor during unwinding, without leaving a second fixture behind.
    let unwind_dir = std::panic::catch_unwind(|| {
        let unwound = WorkspaceDirs::default();
        let id = unwound.allocate();
        utils::workspace_tmp::ensure(id).unwrap();
        std::panic::panic_any(id);
    })
    .unwrap_err()
    .downcast::<Uuid>()
    .unwrap();
    assert!(!utils::workspace_tmp::path(*unwind_dir).exists());
    let neighbor = root.join("neighbor");
    fs::create_dir(&neighbor).unwrap();
    fs::write(neighbor.join("keep"), "another test's workspace").unwrap();
    let socket = ScratchSocket(std::env::var("BC_CLI_TMUX_SOCKET").unwrap());
    let claude = root.join("claude");
    symlink("/bin/sleep", &claude).unwrap();
    let data = root.join("data");
    let pane_dir = root.join("worktrees/pane");
    let config = root.join("claude config");
    let fake_bin = root.join("bin");
    symlink(
        which::which("zstd").expect("zstd on PATH"),
        fake_bin.join("real-zstd"),
    )
    .unwrap();
    write_executable(
        &fake_bin.join("zstd"),
        r#"#!/bin/sh
set -eu
if [ -f "${0%/*}/observe-rename-decoder" ]; then
    : > "${0%/*}/rename-decoder-called"
fi
if [ "$2" = -t ] && [ -f "${0%/*}/headless-decoder-cwd" ]; then
    IFS= read -r cwd < "${0%/*}/headless-decoder-cwd"
    cd "$cwd"
fi
if [ "$2" = -t ] && [ -p .restore-gate ]; then
    printf '%s\n' "$PPID" > .restore-pid
    printf '%s\n' "$$" > .decoder-pid
    if [ -f .stall-decoder-group ]; then
        /bin/sh -c 'trap "" TERM; IFS= read -r stat < /proc/$$/stat; printf "%s\n" "$stat" > .decoder-child; : > .restore-ready; exec /bin/sleep 75' &
        wait "$!"
    else
        : > .restore-ready
        IFS= read -r release < .restore-gate
    fi
fi
exec "${0%/*}/real-zstd" "$@"
"#,
    );
    write_executable(
        &fake_bin.join("tmux"),
        r#"#!/bin/sh
set -eu
if [ "${3:-}" = list-clients ] && [ "${5:-}" = '#{client_activity}' ] && [ -f "${0%/*}/rename-idle-client" ]; then
    printf '1\n'
    exit 0
fi
exec /usr/bin/tmux "$@"
"#,
    );
    for program in ["claude", "codex"] {
        let path = fake_bin.join(program);
        fs::write(
            &path,
            r#"#!/bin/sh
set -eu
trap 'printf "%s\n" int > "$0.int"' INT
trap 'printf "%s\n" term > "$0.term"; exit 42' TERM
printf '%s\n' "$$" >> "$0.starts"
printf '%s\n' "$@" > "$0.args.tmp"
mv "$0.args.tmp" "$0.args"
if [ -f .read-parked-prompt ]; then
    printf '%s\n' "$$" > .parked-reader.tmp
    mv .parked-reader.tmp .parked-reader
    while IFS= read -r line; do printf '%s\n' "$line" >> .parked-input; done < /dev/tty
fi
while [ "${BC_TEST_EXIT_IMMEDIATELY:-}" != 1 ] && [ ! -f "$0.exit" ]; do /bin/sleep 0.05 || :; done
"#,
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let headless = fake_bin.join("claude-headless");
    write_executable(
        &headless,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$$" "$HOME" "${CLAUDE_CONFIG_DIR-(unset)}" "$@" > .headless-args
if [ -f .with-descendant ]; then
    /bin/sh -c 'trap "" TERM; IFS= read -r stat < /proc/$$/stat; printf "%s\n" "$stat" > .headless-descendant; exec /bin/sleep 60' &
elif [ -f .headless-descendant ]; then
    IFS=' ' read -r prior rest < .headless-descendant
    if [ -r "/proc/$prior/stat" ]; then
        IFS= read -r stat < "/proc/$prior/stat" || stat=
        case "${stat##*) }" in
            Z\ *|X\ *|'') ;;
            *) : > .headless-overlap; exit 1 ;;
        esac
    fi
fi
printf '%s\n' "$$" > .headless-ready
IFS= read -r release < .headless-gate
"#,
    );
    let retry_home = root.join("retry home");
    fs::create_dir(&retry_home).unwrap();
    symlink(&config, retry_home.join(".claude")).unwrap();
    let profile_arg = |path: &Path| {
        shlex::try_quote(path.to_str().unwrap())
            .unwrap()
            .into_owned()
    };
    let profiles = utils::assets::profiles_path();
    assert_eq!(profiles.parent(), Some(data.as_path()));
    fs::write(
        profiles,
        serde_json::to_vec(&serde_json::json!({
            "executors": {"CLAUDE_CODE": {
                "FIXTURE_HEADLESS": {"CLAUDE_CODE": {
                    "base_command_override": headless,
                    "env": {"HOME": root.join("home"), "CLAUDE_CONFIG_DIR": config},
                }},
                "FIXTURE_RETRY_STORE": {"CLAUDE_CODE": {
                    "base_command_override": headless,
                    "env": {"CLAUDE_CONFIG_DIR": root.join("retry mutable config")},
                }},
                "FIXTURE_RETRY_PIN": {"CLAUDE_CODE": {
                    "base_command_override": format!(
                        "/usr/bin/env CLAUDE_CONFIG_DIR=ignored /usr/bin/env -u CLAUDE_CONFIG_DIR HOME={} {}",
                        profile_arg(&root.join("retry home")),
                        profile_arg(&headless),
                    ),
                    "env": {"CLAUDE_CONFIG_DIR": root.join("ignored profile config")},
                }},
                "FIXTURE_RETRY_LINK": {"CLAUDE_CODE": {
                    "base_command_override": headless,
                    "env": {"CLAUDE_CONFIG_DIR": retry_home.join(".claude")},
                }},
                "FIXTURE_RETRY_CONTINUE": {"CLAUDE_CODE": {
                    "base_command_override": headless,
                    "additional_params": ["--continue"],
                }},
            }},
        }))
        .unwrap(),
    )
    .unwrap();
    let shutdown = CancellationToken::new();
    let deployment = LocalDeployment::new(shutdown.child_token()).await.unwrap();
    #[cfg(debug_assertions)]
    {
        use services::services::container::ContainerService;
        deployment.container().observe_fixture_spawn(|pid| {
            let proc = PathBuf::from(format!("/proc/{pid}"));
            if let (Ok(cwd), Ok(stat)) = (
                fs::read_link(proc.join("cwd")),
                fs::read_to_string(proc.join("stat")),
            ) {
                FIXTURE_HEADLESS_SPAWNS
                    .lock()
                    .unwrap()
                    .entry(cwd)
                    .or_default()
                    .push(stat);
            }
        });
    }
    let pool = &deployment.db().pool;
    let workspace = Workspace::create(
        pool,
        &CreateWorkspace {
            branch: "identity-test".into(),
            name: None,
        },
        dirs.allocate(),
    )
    .await
    .unwrap();
    Workspace::update_container_ref(pool, workspace.id, pane_dir.to_str().unwrap())
        .await
        .unwrap();
    fs::create_dir(&pane_dir).unwrap();
    deployment
        .workspace_manager()
        .cleanup_orphan_workspaces()
        .await;
    assert!(pane_dir.is_dir());
    assert_eq!(
        fs::read_to_string(neighbor.join("keep")).unwrap(),
        "another test's workspace"
    );
    let session = Session::create(
        pool,
        &CreateSession {
            executor: Some("CLAUDE_CODE".into()),
            name: None,
        },
        Uuid::new_v4(),
        workspace.id,
    )
    .await
    .unwrap();
    let native_id = Uuid::new_v4().to_string();
    CliPaneBinding::record_launch(
        pool,
        workspace.id,
        session.id,
        Some(&native_id),
        CliPaneBoundVia::CliResume,
    )
    .await
    .unwrap();
    let side_task = Session::create(
        pool,
        &CreateSession {
            executor: Some("CODEX".into()),
            name: None,
        },
        Uuid::new_v4(),
        workspace.id,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE sessions SET created_at = '2099-01-01 00:00:00' WHERE id = ?")
        .bind(side_task.id)
        .execute(pool)
        .await
        .unwrap();
    let session_name = local_deployment::pty::cli_tmux_session_name(workspace.id);
    assert!(
        Command::new("tmux")
            .args(["-L", &socket.0, "new-session", "-d", "-s", &session_name])
            .arg(&claude)
            .arg("600")
            .status()
            .unwrap()
            .success()
    );
    let app = server::routes::router(deployment.clone())
        .oneshot(())
        .await
        .unwrap();
    let prefix = format!("/api/workspaces/{}/cli", workspace.id);
    existing_pane_reattaches_while_executor_holds_reservation(&app, pool, workspace.id, &prefix)
        .await;
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("{prefix}/agent-status"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(body["data"]["program"], "claude");
    assert_eq!(body["data"]["agent_alive"], true);
    assert_eq!(body["data"]["restartable"], false);
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("{prefix}/restart"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let switch_url = format!("{prefix}/session/{}", side_task.id);
    let response = app
        .clone()
        .oneshot(Request::post(&switch_url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert!(response.status().is_client_error());
    for (acknowledged, binding, expected) in [
        (
            false,
            CliPaneBinding::find_active_for_workspace(pool, workspace.id)
                .await
                .unwrap()
                .unwrap()
                .id,
            StatusCode::BAD_REQUEST,
        ),
        (true, Uuid::new_v4(), StatusCode::CONFLICT),
    ] {
        let response = app.clone().oneshot(Request::post(&switch_url).header("content-type", "application/json")
            .body(Body::from(serde_json::json!({"acknowledge_agent_shutdown": acknowledged, "expected_binding_id": binding}).to_string())).unwrap()).await.unwrap();
        assert_eq!(response.status(), expected);
        assert_eq!(
            local_deployment::cli_activity::probe_workspace_agent(workspace.id, "claude").await,
            local_deployment::cli_activity::AgentPresence::Alive
        );
    }
    local_deployment::pty::kill_cli_tmux_session(workspace.id, "test:replace_sleep_fixture").await;

    // A live interpreted launcher owns the pane before native Claude exists.
    let node = fake_bin.join("node");
    symlink("/bin/sh", &node).unwrap();
    let script = fake_bin.join("claude-launcher");
    let ready = fake_bin.join("node-ready");
    let hold = fake_bin.join("node-hold");
    fifo(&ready);
    fifo(&hold);
    let mut reader = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(&ready)
        .unwrap();
    let _hold = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_sender(&hold)
        .unwrap();
    fs::write(
        &script,
        "printf 'ready\\n' > \"$1\"\nread -r release < \"$2\"\n",
    )
    .unwrap();
    let launcher_session = local_deployment::pty::cli_tmux_session_name(workspace.id);
    let output = Command::new("/usr/bin/tmux")
        .args([
            "-L",
            &socket.0,
            "new-session",
            "-d",
            "-s",
            &launcher_session,
        ])
        .arg(format!(
            "exec '{}' '{}' '{}' '{}'",
            node.display(),
            script.display(),
            ready.display(),
            hold.display()
        ))
        .output()
        .unwrap();
    assert!(output.status.success());
    use tokio::io::AsyncReadExt;
    let mut line = [0; 6];
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        reader.read_exact(&mut line),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&line, b"ready\n");
    let pid = fixture_pane_pid(workspace.id);
    assert_eq!(
        fs::read_to_string(format!("/proc/{}/comm", pid.trim()))
            .unwrap()
            .trim(),
        "node"
    );
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("{prefix}/restart"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(fixture_pane_pid(workspace.id), pid);
    local_deployment::pty::kill_cli_tmux_session(workspace.id, "test:launcher_preserved").await;

    // Recreate and respawn the incident pane without any handover request.
    let stale_ack = acknowledge(pool, workspace.id).await;
    passive_launch_and_resume(&app, &prefix, &fake_bin, workspace.id, &native_id).await;
    let response = app
        .clone()
        .oneshot(
            Request::post(&switch_url)
                .header("content-type", "application/json")
                .body(Body::from(stale_ack))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        local_deployment::cli_activity::probe_workspace_agent(workspace.id, "claude").await,
        local_deployment::cli_activity::AgentPresence::Alive
    );
    local_deployment::pty::kill_cli_tmux_session(workspace.id, "test:passive_cleanup").await;

    for (executor, program, native) in [
        ("CLAUDE_CODE", "claude", native_id.clone()),
        (
            "CODEX",
            "codex",
            "019a2171-5b00-7000-8000-000000000001".into(),
        ),
    ] {
        let chosen = if executor == "CLAUDE_CODE" {
            session.clone()
        } else {
            let chosen = Session::create(
                pool,
                &CreateSession {
                    executor: Some(executor.into()),
                    name: None,
                },
                Uuid::new_v4(),
                workspace.id,
            )
            .await
            .unwrap();
            db::models::claude_session_link::ClaudeSessionLink::assign_cli(
                pool,
                &native,
                chosen.id,
                workspace.id,
                pane_dir.to_str().unwrap(),
                db::models::claude_session_link::ClaudeSessionBoundVia::CliResume,
            )
            .await
            .unwrap();
            assert_eq!(
                Session::find_for_cli(pool, workspace.id, Some(chosen.id))
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
                session.id
            );
            chosen
        };
        let delayed = if program == "codex" {
            fs::remove_file(fake_bin.join("claude.args")).unwrap();
            Some(delay_existing_attach(app.clone(), workspace.id, session.id).await)
        } else {
            None
        };
        let url = format!("{prefix}/session/{}", chosen.id);
        let acknowledgement = acknowledge(pool, workspace.id).await;
        let response = app
            .clone()
            .oneshot(
                Request::post(url)
                    .header("content-type", "application/json")
                    .body(Body::from(acknowledgement))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            !local_deployment::pty::cli_tmux_session_exists_checked(workspace.id)
                .await
                .unwrap()
        );
        assert_eq!(
            Session::find_for_cli(pool, workspace.id, Some(side_task.id))
                .await
                .unwrap()
                .unwrap()
                .id,
            chosen.id
        );
        if let Some((release, listener_task)) = delayed {
            release.send(()).unwrap();
            let _connection = listener_task.await.unwrap();
            wait_for_file(&fake_bin.join("codex.args")).await;
            assert!(
                !fake_bin.join("claude.args").exists(),
                "stale attach relaunched Claude across the Codex handover"
            );
            let args = fs::read_to_string(fake_bin.join("codex.args")).unwrap();
            assert!(
                args.lines()
                    .collect::<Vec<_>>()
                    .windows(2)
                    .any(|pair| pair == ["resume", native.as_str()]),
                "{args}"
            );
        }
        let args_file = fake_bin.join(format!("{program}.args"));
        let exit_file = fake_bin.join(format!("{program}.exit"));
        for operation in ["launch", "restart", "launch"] {
            if operation == "restart" {
                fs::write(&exit_file, "exit").unwrap();
                for _ in 0..100 {
                    if local_deployment::cli_activity::probe_workspace_agent(workspace.id, program)
                        .await
                        == local_deployment::cli_activity::AgentPresence::Absent
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                fs::remove_file(&exit_file).unwrap();
                fs::remove_file(&args_file).unwrap();
            } else if args_file.exists() {
                local_deployment::pty::kill_cli_tmux_session(
                    workspace.id,
                    "test:session_recreation",
                )
                .await;
                fs::remove_file(&args_file).unwrap();
            }
            let response = app
                .clone()
                .oneshot(
                    Request::post(format!("{prefix}/{operation}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            if status != StatusCode::OK {
                let body = axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap();
                panic!(
                    "{program} {operation}: {status}: {}",
                    String::from_utf8_lossy(&body)
                );
            }
            wait_for_file(&args_file).await;
            let args = fs::read_to_string(&args_file).unwrap();
            let args: Vec<_> = args.lines().collect();
            let expected = if program == "claude" {
                "--resume"
            } else {
                "resume"
            };
            assert!(
                args.windows(2)
                    .any(|pair| pair == [expected, native.as_str()]),
                "{operation}: {args:?}"
            );
            let plugin_dir = data.join("bundled-plugins/bettercoding");
            assert_eq!(
                args.windows(2)
                    .any(|pair| pair == ["--plugin-dir", plugin_dir.to_str().unwrap()]),
                program == "claude",
                "{operation}: {args:?}"
            );
            if program == "claude" {
                assert_eq!(
                    fs::read_to_string(plugin_dir.join("skills/operate/SKILL.md")).unwrap(),
                    executors::bettercoding_skill::SKILL
                );
            }
        }
        if program == "codex" {
            local_deployment::pty::kill_cli_tmux_session(workspace.id, "test:case_cleanup").await;
        }
    }
    let foreign_workspace = Workspace::create(
        pool,
        &CreateWorkspace {
            branch: "foreign".into(),
            name: None,
        },
        dirs.allocate(),
    )
    .await
    .unwrap();
    let foreign_session = Session::create(
        pool,
        &CreateSession {
            executor: Some("CODEX".into()),
            name: None,
        },
        Uuid::new_v4(),
        foreign_workspace.id,
    )
    .await
    .unwrap();
    let before = Session::find_for_cli(pool, workspace.id, None)
        .await
        .unwrap()
        .unwrap()
        .id;
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("{prefix}/session/{}", foreign_session.id))
                .header("content-type", "application/json")
                .body(Body::from(acknowledge(pool, workspace.id).await))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        Session::find_for_cli(pool, workspace.id, None)
            .await
            .unwrap()
            .unwrap()
            .id,
        before
    );
    let fresh = Session::create(
        pool,
        &CreateSession {
            executor: Some("CLAUDE_CODE".into()),
            name: None,
        },
        Uuid::new_v4(),
        workspace.id,
    )
    .await
    .unwrap();
    let _ = fs::remove_file(fake_bin.join("claude.args"));
    fs::write(pane_dir.join(".read-parked-prompt"), "").unwrap();
    let acknowledgement = acknowledge(pool, workspace.id).await;
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("{prefix}/session/{}", fresh.id))
                .header("content-type", "application/json")
                .body(Body::from(acknowledgement))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("{prefix}/launch"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    wait_for_file(&fake_bin.join("claude.args")).await;
    let args = fs::read_to_string(fake_bin.join("claude.args")).unwrap();
    assert!(
        !args
            .lines()
            .any(|arg| matches!(arg, "--continue" | "--resume")),
        "{args}"
    );
    let prompt = "parked for the fresh pane";
    Session::set_pending_cli_prompt(pool, fresh.id, prompt)
        .await
        .unwrap();
    let response = launch_request(&app, workspace.id).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(body["data"]["launched"], false);
    let input = pane_dir.join(".parked-input");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if fs::read_to_string(&input).is_ok_and(|text| text.contains(prompt))
                && Session::peek_pending_cli_prompt(pool, fresh.id)
                    .await
                    .unwrap()
                    .is_none()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Fresh Claude did not receive and clear its parked prompt");
    fs::remove_file(pane_dir.join(".read-parked-prompt")).unwrap();
    local_deployment::pty::kill_cli_tmux_session(workspace.id, "test:fresh_cleanup").await;
    spawn_retries_executor_reservation_contention(&app, pool, workspace.id, &prefix).await;
    local_deployment::pty::kill_cli_tmux_session(workspace.id, "test:retry_cleanup").await;
    reservation_release_failure_closes_spawned_tmux_client(
        &app,
        pool,
        workspace.id,
        &prefix,
        &socket.0,
    )
    .await;
    rename_preserves_transcript_and_pane_delivery(&app, pool, root, &dirs, &socket.0).await;
    archived_pane_resume_refuses_and_keeps_files(&app, pool, root, &dirs, &socket.0).await;
    #[cfg(debug_assertions)]
    {
        headless_finish_dispatches_same_conversation(&deployment, root, &dirs).await;
        tracking_failure_reaps_headless_child(&deployment, root, &dirs).await;
        #[cfg(not(feature = "qa-mode"))]
        for mode in [
            "corrupt",
            "valid",
            "fresh",
            "expired",
            "expiry-at-claim",
            "stalled-decoder",
            "unreserved",
            "missing-profile",
            "store-route",
            "pinned-store",
            "linked-store",
            "removed-worktree",
            "fresh-continue",
            "serialized-reset",
            "claim-error",
        ] {
            retry_preflight_preserves_reset_order(&app, &deployment, root, &dirs, mode).await;
        }
    }
    for mode in [
        "corrupt",
        "stop",
        "early-stop",
        "drop-launch",
        #[cfg(debug_assertions)]
        "drop-initial",
    ] {
        corrupt_headless_resume_preserves_queue(&app, &deployment, root, &dirs, mode).await;
    }
    shutdown.cancel();
    let paths = dirs
        .0
        .borrow()
        .iter()
        .copied()
        .map(utils::workspace_tmp::path)
        .collect::<Vec<_>>();
    drop(socket);
    drop(dirs);
    assert!(paths.iter().all(|path| !path.exists()));
}

#[cfg(debug_assertions)]
async fn headless_finish_dispatches_same_conversation(
    deployment: &LocalDeployment,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    use std::time::Duration;

    use db::models::{
        coding_agent_turn::CodingAgentTurn,
        execution_process::{ExecutionProcess, ExecutionProcessRunReason},
        repo::Repo,
        session_queued_message::{QueuedMessageSource, SessionQueuedMessage},
        workspace_repo::{CreateWorkspaceRepo, WorkspaceRepo},
    };
    use executors::{
        actions::{
            ExecutorAction, ExecutorActionType, coding_agent_follow_up::CodingAgentFollowUpRequest,
        },
        executors::BaseCodingAgent,
        profile::ExecutorConfig,
    };
    use services::services::container::ContainerService;

    let pool = &deployment.db().pool;
    let (workspace, cwd, native) = resume_workspace(pool, root, "headless-finish", dirs).await;
    let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
        .await
        .unwrap()
        .unwrap();
    CliPaneBinding::release(pool, binding.id).await.unwrap();
    git::GitService::new()
        .initialize_repo_with_main_branch(&cwd)
        .unwrap();
    let repo = Repo::find_or_create(pool, &cwd, "Fixture repository")
        .await
        .unwrap();
    WorkspaceRepo::create_many(
        pool,
        workspace,
        &[CreateWorkspaceRepo {
            repo_id: repo.id,
            target_branch: "main".into(),
        }],
    )
    .await
    .unwrap();
    let workspace = Workspace::find_by_id(pool, workspace)
        .await
        .unwrap()
        .unwrap();
    let session = Session::find_by_id(pool, binding.session_id)
        .await
        .unwrap()
        .unwrap();
    archive_fixture(&root.join("claude config"), &native, false);
    let config = ExecutorConfig {
        variant: Some("FIXTURE_HEADLESS".into()),
        ..ExecutorConfig::new(BaseCodingAgent::ClaudeCode)
    };
    let action = ExecutorAction::new(
        ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
            prompt: "first prompt".into(),
            session_id: native.clone(),
            reset_to_message_id: None,
            executor_config: config.clone(),
            working_dir: None,
        }),
        None,
    );
    let gate = cwd.join(".headless-gate");
    fifo(&gate);
    let guard = FixtureHeadlessChild {
        gate,
        cwd: cwd.clone(),
    };
    fs::write(cwd.join(".with-descendant"), "").unwrap();
    let container = deployment.container();
    let first = container
        .start_execution(
            &workspace,
            &session,
            &action,
            &ExecutionProcessRunReason::CodingAgent,
        )
        .await
        .unwrap();
    CodingAgentTurn::update_agent_session_id(pool, first.id, &native)
        .await
        .unwrap();
    wait_for_file(&cwd.join(".headless-ready")).await;
    let first_pid = fs::read_to_string(cwd.join(".headless-ready")).unwrap();
    wait_for_file(&cwd.join(".headless-descendant")).await;
    let descendant_stat = fs::read_to_string(cwd.join(".headless-descendant")).unwrap();
    let (descendant, group, _) = fixture_identity(&descendant_stat).unwrap();
    assert_eq!(group, first_pid.trim().parse::<u32>().unwrap());
    fs::remove_file(cwd.join(".with-descendant")).unwrap();
    SessionQueuedMessage::store(
        pool,
        session.id,
        "second prompt",
        Some(&serde_json::to_string(&config).unwrap()),
        QueuedMessageSource::Ui,
        false,
    )
    .await
    .unwrap();
    deployment
        .cli_collab()
        .drain_on_executor_finish_in_fixture(session.id)
        .await;
    release_gate(&guard.gate).await;
    wait_process_exit(group).await;
    assert!(fixture_process_live(descendant));
    let config_dir = root.join("claude config");
    let acquire = || {
        utils::claude_transcript_restore::ConversationLock::acquire(
            &root.join("home"),
            Some(&config_dir),
            &cwd,
            &native,
            std::os::unix::fs::MetadataExt::uid(&fs::metadata(&cwd).unwrap()),
        )
    };
    assert!(matches!(
        acquire(),
        Err(utils::claude_transcript_restore::RestoreError::Busy { .. })
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if fs::read_to_string(cwd.join(".headless-ready"))
                .is_ok_and(|pid| !pid.is_empty() && pid != first_pid)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("finish hook did not start the follow-up on its first attempt");
    assert!(!Path::new(&format!("/proc/{}", first_pid.trim())).exists());
    assert!(!fixture_process_live(descendant));
    assert!(!cwd.join(".headless-overlap").exists());
    let args = fs::read_to_string(cwd.join(".headless-args")).unwrap();
    assert!(args.contains(&format!("--resume\n{native}\n")));
    release_gate(&guard.gate).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !ExecutionProcess::has_running_coding_agent_for_session(pool, session.id)
                .await
                .unwrap()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

async fn corrupt_headless_resume_preserves_queue(
    app: &axum::Router,
    deployment: &LocalDeployment,
    root: &Path,
    dirs: &WorkspaceDirs,
    mode: &str,
) {
    let cancelled = mode != "corrupt";
    let initial = mode == "drop-initial";
    use db::models::{
        coding_agent_turn::{CodingAgentTurn, CreateCodingAgentTurn},
        execution_process::{
            CreateExecutionProcess, ExecutionProcess, ExecutionProcessRunReason,
            ExecutionProcessStatus,
        },
        repo::Repo,
        session_queued_message::SessionQueuedMessage,
        workspace_repo::{CreateWorkspaceRepo, WorkspaceRepo},
    };
    use executors::{
        actions::{
            ExecutorAction, ExecutorActionType, coding_agent_follow_up::CodingAgentFollowUpRequest,
        },
        executors::BaseCodingAgent,
        profile::ExecutorConfig,
    };

    let pool = &deployment.db().pool;
    let name = format!("{mode}-headless");
    let (workspace, cwd, native) = resume_workspace(pool, root, &name, dirs).await;
    let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
        .await
        .unwrap()
        .unwrap();
    CliPaneBinding::release(pool, binding.id).await.unwrap();
    git::GitService::new()
        .initialize_repo_with_main_branch(&cwd)
        .unwrap();
    let repo = Repo::find_or_create(pool, &cwd, "Fixture repository")
        .await
        .unwrap();
    WorkspaceRepo::create_many(
        pool,
        workspace,
        &[CreateWorkspaceRepo {
            repo_id: repo.id,
            target_branch: "main".into(),
        }],
    )
    .await
    .unwrap();
    let transcript = archive_fixture(&root.join("claude config"), &native, !cancelled);
    let executor_config = ExecutorConfig {
        variant: Some("FIXTURE_HEADLESS".into()),
        ..ExecutorConfig::new(BaseCodingAgent::ClaudeCode)
    };
    let previous = ExecutionProcess::create(
        pool,
        &CreateExecutionProcess {
            session_id: binding.session_id,
            run_reason: ExecutionProcessRunReason::CodingAgent,
            executor_action: ExecutorAction::new(
                ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
                    prompt: "prior turn".into(),
                    session_id: native.clone(),
                    reset_to_message_id: None,
                    executor_config: executor_config.clone(),
                    working_dir: None,
                }),
                None,
            ),
        },
        Uuid::new_v4(),
        &[],
    )
    .await
    .unwrap();
    CodingAgentTurn::create(
        pool,
        &CreateCodingAgentTurn {
            execution_process_id: previous.id,
            prompt: Some("prior turn".into()),
        },
        Uuid::new_v4(),
    )
    .await
    .unwrap();
    if !initial {
        CodingAgentTurn::update_agent_session_id(pool, previous.id, &native)
            .await
            .unwrap();
    }
    ExecutionProcess::update_completion(
        pool,
        previous.id,
        ExecutionProcessStatus::Completed,
        Some(0),
    )
    .await
    .unwrap();
    let claimed = if mode == "drop-launch" || initial {
        use db::models::session_queued_message::QueuedMessageSource;

        SessionQueuedMessage::store(
            pool,
            binding.session_id,
            "keep this prompt",
            Some(&serde_json::to_string(&executor_config).unwrap()),
            QueuedMessageSource::Ui,
            false,
        )
        .await
        .unwrap();
        Some(
            SessionQueuedMessage::find_active(pool, binding.session_id)
                .await
                .unwrap()
                .unwrap()
                .id,
        )
    } else {
        None
    };
    let request = Request::post(format!("/api/sessions/{}/follow-up", binding.session_id))
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({"prompt": "keep this prompt", "executor_config": executor_config, "replace": claimed.is_some()})
                .to_string(),
        ))
        .unwrap();
    let archive = transcript.with_extension("jsonl.zst");
    let record = transcript.with_extension("jsonl.zst.meta");
    let before = (fs::read(&archive).unwrap(), fs::read(&record).unwrap());
    use services::services::container::ContainerService;
    let container = deployment.container();
    let early_gate = if mode == "early-stop" || initial {
        Some(container.msg_stores().write().await)
    } else {
        None
    };
    #[cfg(debug_assertions)]
    let _initial_cleanup = initial.then(|| {
        let gate = cwd.join(".headless-gate");
        fifo(&gate);
        FixtureHeadlessChild {
            gate,
            cwd: cwd.clone(),
        }
    });
    if cancelled && !initial {
        fifo(&cwd.join(".restore-gate"));
        fs::write(
            root.join("bin/headless-decoder-cwd"),
            format!("{}\n", cwd.display()),
        )
        .unwrap();
    }
    let response = tokio::spawn(app.clone().oneshot(request));
    if cancelled {
        let decoder = if early_gate.is_none() {
            wait_for_file(&cwd.join(".restore-ready")).await;
            Some(
                fs::read_to_string(cwd.join(".decoder-pid"))
                    .unwrap()
                    .trim()
                    .parse::<u32>()
                    .unwrap(),
            )
        } else {
            None
        };
        let current = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(process) =
                    ExecutionProcess::find_by_session_id(pool, binding.session_id, false)
                        .await
                        .unwrap()
                        .into_iter()
                        .find(|process| process.id != previous.id)
                {
                    break process;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(current.status, ExecutionProcessStatus::Running);
        if let Some(id) = claimed {
            use db::models::session_queued_message::{
                ABNORMAL_EXECUTOR_QUEUE_HOLD, QueuedMessageState,
            };

            let row = SessionQueuedMessage::find_by_id(pool, id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.state, QueuedMessageState::Pasting);
            response.abort();
            assert!(response.await.unwrap_err().is_cancelled());
            drop(early_gate);
            let row = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let row = SessionQueuedMessage::find_by_id(pool, id)
                        .await
                        .unwrap()
                        .unwrap();
                    if row.state == QueuedMessageState::Queued {
                        break row;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the dropped request must settle its own claim");
            assert_eq!(row.prompt, "keep this prompt");
            assert_eq!(
                row.failure_reason.as_deref(),
                Some(ABNORMAL_EXECUTOR_QUEUE_HOLD)
            );
            if initial {
                assert!(matches!(
                    current.executor_action().unwrap().typ(),
                    ExecutorActionType::CodingAgentInitialRequest(_)
                ));
                #[cfg(debug_assertions)]
                assert!(!FIXTURE_HEADLESS_SPAWNS.lock().unwrap().contains_key(&cwd));
                assert!(!cwd.join(".headless-args").exists());
                assert!(!cwd.join(".restore-ready").exists());
                assert_eq!(
                    ExecutionProcess::find_by_id(pool, current.id)
                        .await
                        .unwrap()
                        .unwrap()
                        .status,
                    ExecutionProcessStatus::Killed
                );
                return;
            }
            container
                .stop_execution(&current, ExecutionProcessStatus::Killed)
                .await
                .unwrap();
            let decoder = decoder.unwrap();
            assert!(!Path::new(&format!("/proc/{decoder}/stat")).exists());
            assert!(!cwd.join(".headless-args").exists());
            assert_eq!(
                (fs::read(&archive).unwrap(), fs::read(&record).unwrap()),
                before
            );
            assert!(!transcript.exists());
            let _lock = utils::claude_transcript_restore::ConversationLock::acquire(
                &root.join("home"),
                Some(&root.join("claude config")),
                &cwd,
                &native,
                std::os::unix::fs::MetadataExt::uid(&fs::metadata(&cwd).unwrap()),
            )
            .unwrap();
            assert_eq!(
                ExecutionProcess::find_by_id(pool, current.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                ExecutionProcessStatus::Killed
            );
            return;
        }
        let stop = container.stop_execution(&current, ExecutionProcessStatus::Killed);
        if let Some(gate) = early_gate {
            let mut stop = std::pin::pin!(stop);
            assert!(
                futures_util::poll!(&mut stop).is_pending(),
                "Stop must find the pending start before restore"
            );
            drop(gate);
            tokio::time::timeout(std::time::Duration::from_secs(5), stop)
                .await
                .unwrap()
                .unwrap();
            assert!(!cwd.join(".restore-ready").exists());
        } else {
            stop.await.unwrap();
            let decoder = decoder.unwrap();
            assert!(!Path::new(&format!("/proc/{decoder}/stat")).exists());
        }
        assert_eq!(
            ExecutionProcess::find_by_id(pool, current.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            ExecutionProcessStatus::Killed
        );
    }
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), response)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 16_384).await.unwrap();
    let body = String::from_utf8_lossy(&body);
    if cancelled {
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            ExecutionProcess::find_by_session_id(pool, binding.session_id, false)
                .await
                .unwrap()
                .into_iter()
                .find(|process| process.id != previous.id)
                .unwrap()
                .status,
            ExecutionProcessStatus::Killed
        );
        assert_eq!(
            (fs::read(&archive).unwrap(), fs::read(&record).unwrap()),
            before
        );
        assert!(!transcript.exists());
    } else {
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("decoder archive test failed"), "{body}");
    }
    assert!(!cwd.join(".headless-args").exists());
    let queued = SessionQueuedMessage::find_active(pool, binding.session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(queued.prompt, "keep this prompt");
    let _lock = utils::claude_transcript_restore::ConversationLock::acquire(
        &root.join("home"),
        Some(&root.join("claude config")),
        &cwd,
        &native,
        std::os::unix::fs::MetadataExt::uid(&fs::metadata(&cwd).unwrap()),
    )
    .unwrap();
}

#[cfg(all(debug_assertions, not(feature = "qa-mode")))]
async fn retry_preflight_preserves_reset_order(
    app: &axum::Router,
    deployment: &LocalDeployment,
    root: &Path,
    dirs: &WorkspaceDirs,
    mode: &str,
) {
    use std::os::unix::fs::MetadataExt;

    use db::models::{
        coding_agent_turn::{CodingAgentTurn, CreateCodingAgentTurn},
        execution_process::{
            CreateExecutionProcess, ExecutionProcess, ExecutionProcessRunReason,
            ExecutionProcessStatus,
        },
        execution_process_repo_state::CreateExecutionProcessRepoState,
        repo::Repo,
        scratch::{CreateScratch, DraftFollowUpData, Scratch, ScratchPayload, ScratchType},
        session_queued_message::{QueuedMessageSource, QueuedMessageState, SessionQueuedMessage},
        workspace_repo::{CreateWorkspaceRepo, WorkspaceRepo},
    };
    use executors::{
        actions::{
            ExecutorAction, ExecutorActionType, coding_agent_initial::CodingAgentInitialRequest,
        },
        executors::BaseCodingAgent,
        profile::ExecutorConfig,
    };
    use services::services::container::ContainerService;
    use utils::claude_transcript_restore::{ConversationLock, RestoreError};

    let pool = &deployment.db().pool;
    let name = format!("retry-{mode}");
    let (workspace_id, cwd, surviving_id) = resume_workspace(pool, root, &name, dirs).await;
    let binding = CliPaneBinding::find_active_for_workspace(pool, workspace_id)
        .await
        .unwrap()
        .unwrap();
    CliPaneBinding::release(pool, binding.id).await.unwrap();
    let session_id = binding.session_id;
    let workspace = Workspace::find_by_id(pool, workspace_id)
        .await
        .unwrap()
        .unwrap();
    let source = root.join(format!("repo-{name}"));
    let git = git::GitService::new();
    git.initialize_repo_with_main_branch(&source).unwrap();
    fs::write(source.join("tracked"), b"base\n").unwrap();
    assert!(git.commit(&source, "fixture base").unwrap());
    let base_head = git.get_head_info(&source).unwrap().oid;
    fs::write(source.join("tracked"), b"later commit\n").unwrap();
    assert!(git.commit(&source, "fixture later commit").unwrap());
    let repo = Repo::find_or_create(pool, &source, "Retry fixture")
        .await
        .unwrap();
    WorkspaceRepo::create_many(
        pool,
        workspace_id,
        &[CreateWorkspaceRepo {
            repo_id: repo.id,
            target_branch: "main".into(),
        }],
    )
    .await
    .unwrap();
    deployment
        .container()
        .ensure_container_exists(&workspace)
        .await
        .unwrap();
    let worktree = cwd.join(&repo.name);
    let git_cli = |args: &[&str]| {
        let out = Command::new("/usr/bin/git")
            .current_dir(&worktree)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let index = worktree.join(git_cli(&["rev-parse", "--git-path", "index"]));
    fs::write(worktree.join("tracked"), b"staged\n").unwrap();
    git_cli(&["add", "tracked"]);
    fs::write(worktree.join("tracked"), b"dirty\n").unwrap();
    fs::write(worktree.join("untracked"), b"untracked\n").unwrap();
    let index_before = fs::read(&index).unwrap();
    let head_before = git.get_head_info(&worktree).unwrap().oid;
    assert_ne!(head_before, base_head);

    let executor_config = ExecutorConfig {
        variant: Some("FIXTURE_HEADLESS".into()),
        ..ExecutorConfig::new(BaseCodingAgent::ClaudeCode)
    };
    let dropped_id = Uuid::new_v4().to_string();
    let surviving_message = Uuid::new_v4().to_string();
    let dropped_message = Uuid::new_v4().to_string();
    let mut history = Vec::new();
    for (native, message, created_at) in [
        (&surviving_id, &surviving_message, "2020-01-01T00:00:00Z"),
        (&dropped_id, &dropped_message, "2020-01-02T00:00:00Z"),
    ] {
        if matches!(mode, "fresh" | "fresh-continue") && native == &surviving_id {
            continue;
        }
        let process = ExecutionProcess::create(
            pool,
            &CreateExecutionProcess {
                session_id,
                run_reason: ExecutionProcessRunReason::CodingAgent,
                executor_action: ExecutorAction::new(
                    ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                        prompt: "prior turn".into(),
                        executor_config: executor_config.clone(),
                        working_dir: None,
                    }),
                    None,
                ),
            },
            Uuid::new_v4(),
            &[CreateExecutionProcessRepoState {
                repo_id: repo.id,
                before_head_commit: Some(base_head.clone()),
                after_head_commit: None,
                merge_commit: None,
            }],
        )
        .await
        .unwrap();
        sqlx::query("UPDATE execution_processes SET created_at = ? WHERE id = ?")
            .bind(created_at)
            .bind(process.id)
            .execute(pool)
            .await
            .unwrap();
        CodingAgentTurn::create(
            pool,
            &CreateCodingAgentTurn {
                execution_process_id: process.id,
                prompt: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        CodingAgentTurn::update_agent_session_id(pool, process.id, native)
            .await
            .unwrap();
        CodingAgentTurn::update_agent_message_id(pool, process.id, message)
            .await
            .unwrap();
        ExecutionProcess::update_completion(
            pool,
            process.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        history.push(process.id);
    }
    let boundary = *history.last().unwrap();
    let history_before = serde_json::to_vec(
        &ExecutionProcess::find_by_session_id(pool, session_id, true)
            .await
            .unwrap(),
    )
    .unwrap();
    SessionQueuedMessage::store(
        pool,
        session_id,
        "keep this queued prompt\n",
        Some(&serde_json::to_string(&executor_config).unwrap()),
        QueuedMessageSource::Ui,
        false,
    )
    .await
    .unwrap();
    let queued = SessionQueuedMessage::find_active(pool, session_id)
        .await
        .unwrap()
        .unwrap();
    let queued_before = serde_json::to_vec(&queued).unwrap();
    let draft = Scratch::create(
        pool,
        session_id,
        &CreateScratch {
            payload: ScratchPayload::DraftFollowUp(DraftFollowUpData {
                message: "keep this draft\n".into(),
                executor_config: executor_config.clone(),
            }),
        },
    )
    .await
    .unwrap();
    let draft_before = serde_json::to_vec(&draft).unwrap();
    let config_dir = root.join("claude config");
    let transcript = archive_fixture(&config_dir, &surviving_id, mode == "corrupt");
    let archive = transcript.with_extension("jsonl.zst");
    let record = transcript.with_extension("jsonl.zst.meta");
    let recovery_before = (fs::read(&archive).unwrap(), fs::read(&record).unwrap());
    let dropped_transcript = archive_fixture(&config_dir, &dropped_id, true);
    let dropped_archive = dropped_transcript.with_extension("jsonl.zst");
    let acquire = |native: &str| {
        ConversationLock::acquire(
            &root.join("home"),
            Some(&config_dir),
            &cwd,
            native,
            fs::metadata(&cwd).unwrap().uid(),
        )
    };
    let lock_path = |native: &str| {
        config_dir
            .join("projects/.bettercoding-locks")
            .join(format!("{native}.lock"))
    };
    let gate = cwd.join(".headless-gate");
    fifo(&gate);
    let child = FixtureHeadlessChild {
        gate,
        cwd: cwd.clone(),
    };
    let reset_marker = cwd.join(".retry-lock-during-reset");
    if mode == "valid" {
        let hook_dir = cwd.join("retry-hooks");
        fs::create_dir(&hook_dir).unwrap();
        let hook = hook_dir.join("post-index-change");
        let lock = lock_path(&surviving_id);
        write_executable(
            &hook,
            &format!(
                "#!/bin/sh\nif [ -f '{}' ] && [ -f '{}' ]; then\n    /usr/bin/flock -n -- '{}' /bin/true\n    printf '%s\\n' \"$?\" >> '{}'\nelse\n    printf '%s\\n' missing >> '{}'\nfi\n",
                transcript.display(),
                lock.display(),
                lock.display(),
                reset_marker.display(),
                reset_marker.display()
            ),
        );
        git_cli(&["config", "core.hooksPath", hook_dir.to_str().unwrap()]);
    }
    let held_reservation = if mode == "unreserved" {
        Some(
            WorkspaceSpawnReservation::acquire(pool, workspace_id, SpawnReservationHolder::Cli)
                .await
                .unwrap()
                .unwrap(),
        )
    } else {
        None
    };
    let decoder_gate = cwd.join(".restore-gate");
    let decoder_cwd = root.join("bin/headless-decoder-cwd");
    let gated = matches!(
        mode,
        "expired" | "expiry-at-claim" | "serialized-reset" | "stalled-decoder"
    );
    if gated {
        fifo(&decoder_gate);
        fs::write(&decoder_cwd, format!("{}\n", cwd.display())).unwrap();
    }
    if mode == "stalled-decoder" {
        fs::write(cwd.join(".stall-decoder-group"), b"").unwrap();
    }
    let variant = match mode {
        "missing-profile" => "MISSING_RETRY_FIXTURE",
        "fresh-continue" => "FIXTURE_RETRY_CONTINUE",
        "pinned-store" => "FIXTURE_RETRY_PIN",
        "linked-store" => "FIXTURE_RETRY_LINK",
        "store-route" => {
            let outside = root.join("retry mutable config");
            fs::create_dir(&outside).unwrap();
            let link = worktree.join("transcript-projects");
            symlink(config_dir.join("projects"), &link).unwrap();
            symlink(&link, outside.join("projects")).unwrap();
            assert_eq!(
                outside.join("projects").canonicalize().unwrap(),
                config_dir.join("projects").canonicalize().unwrap()
            );
            "FIXTURE_RETRY_STORE"
        }
        _ => "FIXTURE_HEADLESS",
    };
    if mode == "claim-error" {
        sqlx::query(&format!(
            "CREATE TRIGGER fixture_retry_claim_error BEFORE UPDATE ON session_queued_messages
             WHEN NEW.id = X'{}' AND NEW.state = 'pasting'
             BEGIN SELECT RAISE(ABORT, 'fixture executor claim failure'); END",
            queued.id.simple(),
        ))
        .execute(pool)
        .await
        .unwrap();
    }
    let session = Session::find_by_id(pool, session_id)
        .await
        .unwrap()
        .unwrap();
    let reset = server::routes::sessions::reset_process(
        axum::Extension(session),
        axum::extract::State(deployment.clone()),
        axum::Json(server::routes::sessions::ResetProcessRequest {
            process_id: history[0],
            perform_git_reset: Some(false),
            force_when_dirty: Some(true),
        }),
    );
    let mut reset = std::pin::pin!(reset);
    let session_lock = deployment.cli_collab().session_lock(session_id).await;
    let mut lock_after_reset = std::pin::pin!(session_lock.lock());
    if mode == "removed-worktree" {
        fs::remove_dir_all(&worktree).unwrap();
        Workspace::mark_worktree_deleted(pool, workspace_id)
            .await
            .unwrap();
    }
    let request = Request::post(format!("/api/sessions/{session_id}/follow-up"))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::json!({
            "prompt": "retry prompt", "executor_config": ExecutorConfig { variant: Some(variant.into()), ..executor_config },
            "retry_process_id": boundary, "force_when_dirty": true, "replace": true,
        }).to_string())).unwrap();
    let response = tokio::spawn(app.clone().oneshot(request));
    let mut stalled_decoder = None;
    if gated {
        wait_for_file(&cwd.join(".restore-ready")).await;
        assert!(matches!(
            acquire(&surviving_id),
            Err(RestoreError::Busy { .. })
        ));
        if mode == "serialized-reset" {
            assert!(futures_util::poll!(reset.as_mut()).is_pending());
            assert!(futures_util::poll!(lock_after_reset.as_mut()).is_pending());
            assert!(
                !ExecutionProcess::find_by_id(pool, history[0])
                    .await
                    .unwrap()
                    .unwrap()
                    .dropped
            );
        } else if mode == "stalled-decoder" {
            let pid: u32 = fs::read_to_string(cwd.join(".decoder-pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let stat = PathBuf::from(format!("/proc/{pid}/stat"));
            assert!(stat.exists());
            let child = fs::read_to_string(cwd.join(".decoder-child")).unwrap();
            let (child_pid, group, start) = fixture_identity(&child).unwrap();
            assert_eq!(group, pid);
            assert_ne!(child_pid, pid);
            stalled_decoder = Some((stat, child_pid, start.to_owned()));
        } else if mode == "expiry-at-claim" {
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            release_gate(&decoder_gate).await;
            wait_for_file(&transcript).await;
            let live = WorkspaceSpawnReservation::find(pool, workspace_id)
                .await
                .unwrap()
                .unwrap();
            assert!(live.expires_at > chrono::Utc::now());
            assert_eq!(sqlx::query("UPDATE workspace_spawn_reservations SET expires_at = '2000-01-01T00:00:00Z' WHERE workspace_id = ? AND fence = ?")
                .bind(workspace_id).bind(live.fence).execute(&mut *tx).await.unwrap().rows_affected(), 1);
            tx.commit().await.unwrap();
        } else {
            assert_eq!(sqlx::query("UPDATE workspace_spawn_reservations SET expires_at = '2000-01-01T00:00:00Z' WHERE workspace_id = ?")
                .bind(workspace_id).execute(pool).await.unwrap().rows_affected(), 1);
        }
        if !matches!(mode, "expiry-at-claim" | "stalled-decoder") {
            release_gate(&decoder_gate).await;
        }
    }
    let response_budget = std::time::Duration::from_secs(8)
        + if stalled_decoder.is_some() {
            executors::executors::claude::RETRY_RESTORE_TIMEOUT
        } else {
            std::time::Duration::ZERO
        };
    let response = tokio::time::timeout(response_budget, response)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap()).unwrap();
    if let Some(reservation) = held_reservation {
        WorkspaceSpawnReservation::release(pool, workspace_id, &reservation.fence)
            .await
            .unwrap();
    }
    if gated {
        fs::remove_file(decoder_cwd).unwrap();
    }
    assert!(!lock_path(&dropped_id).exists());
    assert_eq!(fs::read(dropped_archive).unwrap(), b"bad archive");
    if matches!(
        mode,
        "valid"
            | "fresh"
            | "pinned-store"
            | "linked-store"
            | "removed-worktree"
            | "serialized-reset"
    ) {
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["outcome"], "started");
        wait_for_file(&cwd.join(".headless-ready")).await;
        let args = fs::read_to_string(cwd.join(".headless-args")).unwrap();
        let args: Vec<_> = args.lines().collect();
        if mode != "fresh" {
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["--resume", &surviving_id])
            );
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["--resume-session-at", &surviving_message])
            );
            if mode == "valid" {
                let probes = fs::read_to_string(reset_marker).unwrap();
                assert!(
                    !probes.is_empty() && probes.lines().all(|line| line == "1"),
                    "{probes}"
                );
            }
            // The retry leaves CLAUDE_CONFIG_DIR as given: unset stays unset, a symlink path stays.
            if mode == "pinned-store" {
                assert_eq!(args[1], root.join("retry home").to_str().unwrap());
                assert_eq!(args[2], "(unset)");
            }
            if mode == "linked-store" {
                assert_eq!(args[2], root.join("retry home/.claude").to_str().unwrap());
            }
            // The worktree came back before the preflight; the reset below checks its HEAD.
            if mode == "removed-worktree" {
                assert!(
                    !Workspace::find_by_id(pool, workspace_id)
                        .await
                        .unwrap()
                        .unwrap()
                        .worktree_deleted
                );
            }
            if mode == "serialized-reset" {
                // The polled route must own the first waiter ahead of this probe.
                assert!(futures_util::poll!(lock_after_reset.as_mut()).is_pending());
            }
            assert!(matches!(
                acquire(&surviving_id),
                Err(RestoreError::Busy { .. })
            ));
            assert_eq!(fs::read(&transcript).unwrap(), b"fixture transcript\n");
            assert!(
                !ExecutionProcess::find_by_id(pool, history[0])
                    .await
                    .unwrap()
                    .unwrap()
                    .dropped
            );
        } else {
            assert!(
                !args
                    .iter()
                    .any(|arg| matches!(*arg, "--resume" | "--resume-session-at" | "--continue"))
            );
            assert!(!lock_path(&surviving_id).exists());
            assert!(transcript.with_extension("jsonl.zst").exists());
        }
        assert_eq!(git.get_head_info(&worktree).unwrap().oid, base_head);
        assert_eq!(fs::read(worktree.join("tracked")).unwrap(), b"base\n");
        assert!(!worktree.join("untracked").exists());
        assert!(
            ExecutionProcess::find_by_id(pool, boundary)
                .await
                .unwrap()
                .unwrap()
                .dropped
        );
        assert_eq!(
            SessionQueuedMessage::find_by_id(pool, queued.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            QueuedMessageState::Consumed
        );
        assert!(
            Scratch::find_by_id(pool, session_id, &ScratchType::DraftFollowUp)
                .await
                .unwrap()
                .is_none()
        );
        release_gate(&child.gate).await;
        let execution_id =
            Uuid::parse_str(body["data"]["execution_process"]["id"].as_str().unwrap()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if ExecutionProcess::find_by_id(pool, execution_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status
                    != ExecutionProcessStatus::Running
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        if mode != "fresh" {
            assert!(acquire(&surviving_id).is_ok());
        }
        if mode == "serialized-reset" {
            let _response = tokio::time::timeout(std::time::Duration::from_secs(5), reset)
                .await
                .unwrap()
                .unwrap();
            assert!(
                ExecutionProcess::find_by_id(pool, history[0])
                    .await
                    .unwrap()
                    .unwrap()
                    .dropped
            );
        }
    } else {
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        match mode {
            "corrupt" => {
                assert!(
                    body.to_string().contains("decoder archive test failed"),
                    "{body}"
                );
                assert_eq!(body["error_data"]["type"], "ClaudeTranscriptRestore");
            }
            "expired" | "expiry-at-claim" => assert!(
                body.to_string().contains("executor reservation expired"),
                "{body}"
            ),
            "stalled-decoder" => {
                assert!(
                    body.to_string()
                        .contains("transcript restore deadline expired"),
                    "{body}"
                );
                let (decoder, child, start) = stalled_decoder.unwrap();
                assert!(!decoder.exists(), "retry must reap its decoder");
                let stat = PathBuf::from(format!("/proc/{child}/stat"));
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while fs::read_to_string(&stat).is_ok_and(|stat| {
                        fixture_identity(&stat).is_some_and(|(_, _, current)| current == start)
                            && stat.rsplit_once(')').is_some_and(|(_, fields)| {
                                !matches!(fields.split_whitespace().next(), Some("Z" | "X"))
                            })
                    }) {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the retry decoder child survived group shutdown");
                assert!(
                    WorkspaceSpawnReservation::find(pool, workspace_id)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            "missing-profile" => {
                assert!(body.to_string().contains("MISSING_RETRY_FIXTURE"), "{body}")
            }
            "unreserved" => assert_eq!(body["error_data"]["outcome"], "conflict"),
            "store-route" => assert!(
                body.to_string()
                    .contains("Claude store path crosses the worktree"),
                "{body}"
            ),
            "fresh-continue" => assert!(body.to_string().contains("--continue"), "{body}"),
            "claim-error" => {
                assert!(
                    body.to_string()
                        .contains("Writer state could not be verified"),
                    "{body}"
                );
                let reclaimed = WorkspaceSpawnReservation::acquire(
                    pool,
                    workspace_id,
                    SpawnReservationHolder::Executor,
                )
                .await
                .unwrap()
                .expect("a failed claim must release the reservation");
                WorkspaceSpawnReservation::release(pool, workspace_id, &reclaimed.fence)
                    .await
                    .unwrap();
                sqlx::query("DROP TRIGGER fixture_retry_claim_error")
                    .execute(pool)
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert!(!FIXTURE_HEADLESS_SPAWNS.lock().unwrap().contains_key(&cwd));
        assert!(!cwd.join(".headless-args").exists());
        assert_eq!(fs::read(&index).unwrap(), index_before);
        assert_eq!(git.get_head_info(&worktree).unwrap().oid, head_before);
        assert_eq!(fs::read(worktree.join("tracked")).unwrap(), b"dirty\n");
        assert_eq!(
            fs::read(worktree.join("untracked")).unwrap(),
            b"untracked\n"
        );
        assert_eq!(
            serde_json::to_vec(
                &ExecutionProcess::find_by_session_id(pool, session_id, true)
                    .await
                    .unwrap()
            )
            .unwrap(),
            history_before
        );
        assert_eq!(
            serde_json::to_vec(
                &SessionQueuedMessage::find_active(pool, session_id)
                    .await
                    .unwrap()
                    .unwrap()
            )
            .unwrap(),
            queued_before
        );
        let draft = Scratch::find_by_id(pool, session_id, &ScratchType::DraftFollowUp)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(serde_json::to_vec(&draft).unwrap(), draft_before);
        if matches!(mode, "expired" | "expiry-at-claim" | "claim-error") {
            assert_eq!(fs::read(&transcript).unwrap(), b"fixture transcript\n");
            assert!(acquire(&surviving_id).is_ok());
        } else {
            assert!(!transcript.exists());
            assert_eq!(
                (fs::read(&archive).unwrap(), fs::read(&record).unwrap()),
                recovery_before
            );
            if matches!(mode, "corrupt" | "stalled-decoder") {
                assert!(acquire(&surviving_id).is_ok());
            } else {
                assert!(!lock_path(&surviving_id).exists());
            }
        }
    }
}

#[cfg(debug_assertions)]
async fn tracking_failure_reaps_headless_child(
    deployment: &LocalDeployment,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    use db::models::execution_process::{
        CreateExecutionProcess, ExecutionProcess, ExecutionProcessRunReason,
    };
    use executors::{
        actions::{
            ExecutorAction, ExecutorActionType, coding_agent_follow_up::CodingAgentFollowUpRequest,
        },
        executors::BaseCodingAgent,
        profile::ExecutorConfig,
    };
    use services::services::container::ContainerService;
    let pool = &deployment.db().pool;
    let (workspace, cwd, native) = resume_workspace(pool, root, "tracking-failure", dirs).await;
    let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
        .await
        .unwrap()
        .unwrap();
    let workspace = Workspace::find_by_id(pool, workspace)
        .await
        .unwrap()
        .unwrap();
    let config = root.join("claude config");
    let action = ExecutorAction::new(
        ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
            prompt: "tracking fixture".into(),
            session_id: native.clone(),
            reset_to_message_id: None,
            executor_config: ExecutorConfig {
                variant: Some("FIXTURE_HEADLESS".into()),
                ..ExecutorConfig::new(BaseCodingAgent::ClaudeCode)
            },
            working_dir: None,
        }),
        None,
    );
    let process = ExecutionProcess::create(
        pool,
        &CreateExecutionProcess {
            session_id: binding.session_id,
            executor_action: action.clone(),
            run_reason: ExecutionProcessRunReason::CodingAgent,
        },
        Uuid::new_v4(),
        &[],
    )
    .await
    .unwrap();
    let gate = cwd.join(".headless-gate");
    fifo(&gate);
    let _cleanup = FixtureHeadlessChild {
        gate,
        cwd: cwd.clone(),
    };
    let container = deployment.container();
    // Hold the read in track_child_msgs_in_store, then let it observe the missing store.
    let stores = container.msg_stores().write().await;
    let start = container.start_execution_inner(&workspace, &process, &action);
    let observe = async {
        wait_for_file(&cwd.join(".headless-ready")).await;
        let pid = fs::read_to_string(cwd.join(".headless-ready")).unwrap();
        let acquire = || {
            utils::claude_transcript_restore::ConversationLock::acquire(
                &root.join("home"),
                Some(&config),
                &cwd,
                &native,
                std::os::unix::fs::MetadataExt::uid(&fs::metadata(&cwd).unwrap()),
            )
        };
        assert!(matches!(
            acquire(),
            Err(utils::claude_transcript_restore::RestoreError::Busy { .. })
        ));
        drop(stores);
        pid
    };
    let (result, pid) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(start, observe)
    })
    .await
    .unwrap();
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("MsgStore not found")
    );
    assert!(!Path::new(&format!("/proc/{}", pid.trim())).exists());
    let _lock = utils::claude_transcript_restore::ConversationLock::acquire(
        &root.join("home"),
        Some(&config),
        &cwd,
        &native,
        std::os::unix::fs::MetadataExt::uid(&fs::metadata(&cwd).unwrap()),
    )
    .unwrap();
}

#[cfg(debug_assertions)]
static FIXTURE_HEADLESS_SPAWNS: std::sync::Mutex<std::collections::BTreeMap<PathBuf, Vec<String>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(debug_assertions)]
struct FixtureHeadlessChild {
    gate: PathBuf,
    cwd: PathBuf,
}

#[cfg(debug_assertions)]
fn fixture_identity(stat: &str) -> Option<(u32, u32, &str)> {
    let (name, tail) = stat.rsplit_once(')')?;
    let pid = name.split_whitespace().next()?.parse().ok()?;
    let mut fields = tail.split_whitespace();
    let group = fields.nth(2)?.parse().ok()?;
    Some((pid, group, fields.nth(16)?))
}

#[cfg(debug_assertions)]
impl Drop for FixtureHeadlessChild {
    fn drop(&mut self) {
        let mut records = FIXTURE_HEADLESS_SPAWNS
            .lock()
            .unwrap()
            .remove(&self.cwd)
            .unwrap_or_default();
        records.push(fs::read_to_string(self.cwd.join(".headless-descendant")).unwrap_or_default());
        let groups: Vec<_> = records
            .iter()
            .filter_map(|record| fixture_identity(record))
            .filter_map(|(pid, group, _)| (pid == group).then_some(group))
            .collect();
        let owned = |pid, group, start| {
            fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                fixture_identity(&stat) == Some((pid, group, start))
                    && stat.rsplit_once(')').is_some_and(|(_, fields)| {
                        !matches!(fields.split_whitespace().next(), Some("Z" | "X"))
                    })
            })
        };
        for signal in ["-TERM", "-KILL"] {
            let mut sent = false;
            for record in &records {
                if let Some((pid, member, start)) = fixture_identity(record)
                    && groups.contains(&member)
                    && owned(pid, member, start)
                {
                    sent = true;
                    let _ = Command::new("/bin/kill")
                        .args([signal, &pid.to_string()])
                        .status();
                }
            }
            if sent && signal == "-TERM" {
                std::thread::park_timeout(std::time::Duration::from_secs(2));
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        for record in &records {
            if let Some((pid, member, start)) = fixture_identity(record)
                && groups.contains(&member)
            {
                while owned(pid, member, start) && std::time::Instant::now() < deadline {
                    std::thread::park_timeout(std::time::Duration::from_millis(10));
                }
                if !std::thread::panicking() {
                    assert!(
                        !owned(pid, member, start),
                        "fixture process {pid} survived teardown"
                    );
                }
            }
        }
    }
}

fn fifo(path: &Path) {
    assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
}

async fn release_gate(path: &Path) {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let start = tokio::time::Instant::now();
    let mut writer = loop {
        // O_NONBLOCK keeps a failed fixture from hanging teardown.
        match fs::OpenOptions::new()
            .write(true)
            .custom_flags(0o4000)
            .open(path)
        {
            Ok(file) => break file,
            Err(error) if error.raw_os_error() == Some(6) && start.elapsed().as_secs() < 5 => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(error) => panic!("could not release {}: {error}", path.display()),
        }
    };
    writer.write_all(b"go\n").unwrap();
}

async fn resume_workspace(
    pool: &sqlx::SqlitePool,
    root: &Path,
    name: &str,
    dirs: &WorkspaceDirs,
) -> (Uuid, PathBuf, String) {
    let workspace = Workspace::create(
        pool,
        &CreateWorkspace {
            branch: name.into(),
            name: None,
        },
        dirs.allocate(),
    )
    .await
    .unwrap();
    let cwd = root.join("worktrees").join(name);
    fs::create_dir(&cwd).unwrap();
    Workspace::update_container_ref(pool, workspace.id, cwd.to_str().unwrap())
        .await
        .unwrap();
    let session = Session::create(
        pool,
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
    CliPaneBinding::record_launch(
        pool,
        workspace.id,
        session.id,
        Some(&native),
        CliPaneBoundVia::CliResume,
    )
    .await
    .unwrap();
    (workspace.id, cwd, native)
}

async fn rename_preserves_transcript_and_pane_delivery(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
    socket: &str,
) {
    use tokio::io::AsyncReadExt;
    use utils::claude_transcript_restore::{ConversationLock, RestoreError};

    let bin = root.join("bin");
    let config = root.join("claude config");
    let idle = bin.join("rename-idle-client");
    let observe = bin.join("observe-rename-decoder");
    fs::File::create_new(&idle).unwrap();
    fs::File::create_new(&observe).unwrap();
    for mode in ["busy", "normal", "archived", "missing", "sidecar-refused"] {
        let title = format!("rename-{mode}");
        let (workspace, cwd, native) = resume_workspace(pool, root, &title, dirs).await;
        let project = config.join("projects").join(&title);
        let transcript = project.join(format!("{native}.jsonl"));
        let archive = transcript.with_extension("jsonl.zst");
        let record = transcript.with_extension("jsonl.zst.meta");
        let recovery = if mode == "missing" {
            fs::create_dir(&project).unwrap();
            None
        } else {
            archive_fixture_in_project(&project, &native, false);
            if mode == "normal" {
                fs::write(&record, b"invalid recovery record\n").unwrap();
            }
            Some((fs::read(&archive).unwrap(), fs::read(&record).unwrap()))
        };
        let original = b"fixture transcript\n";
        if matches!(mode, "busy" | "normal" | "sidecar-refused") {
            fs::write(&transcript, original).unwrap();
            fs::set_permissions(&transcript, fs::Permissions::from_mode(0o600)).unwrap();
        }
        if mode == "sidecar-refused" {
            let sidecar_dir = project.join(&native);
            fs::create_dir(&sidecar_dir).unwrap();
            fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o770)).unwrap();
        }
        let lock_path = config
            .join("projects/.bettercoding-locks")
            .join(format!("{native}.lock"));
        let acquire = || {
            ConversationLock::try_acquire_for_current_user(
                &root.join("home"),
                Some(&config),
                &cwd,
                &native,
            )
        };
        let mut holder = if mode == "busy" {
            drop(acquire().unwrap());
            let mut child = tokio::process::Command::new("/usr/bin/flock")
                .args(["-n", "-F"])
                .arg(&lock_path)
                .args(["/bin/sh", "-c", "printf R; read -r release"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut ready = [0];
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                child.stdout.as_mut().unwrap().read_exact(&mut ready),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(&ready, b"R");
            assert!(matches!(acquire(), Err(RestoreError::Busy { .. })));
            Some(child)
        } else {
            None
        };
        fs::write(cwd.join(".read-parked-prompt"), b"").unwrap();
        let pane = local_deployment::pty::cli_tmux_session_name(workspace);
        assert!(
            Command::new("/usr/bin/tmux")
                .args(["-L", socket, "new-session", "-d", "-s", &pane, "-c"])
                .arg(&cwd)
                .arg(bin.join("claude"))
                .args(["--resume", &native])
                .status()
                .unwrap()
                .success()
        );
        wait_for_file(&cwd.join(".parked-reader")).await;
        let response = app
            .clone()
            .oneshot(
                Request::put(format!("/api/workspaces/{workspace}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::json!({"name": title}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let expected_keys = format!("/rename {title}");
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !fs::read_to_string(cwd.join(".parked-input"))
                .is_ok_and(|input| input.contains(&expected_keys))
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("rename must reach the idle pane");

        let sidecar =
            server::routes::workspaces::claude_rename::custom_title_sidecar_path(&transcript)
                .unwrap();
        if matches!(mode, "missing" | "sidecar-refused") {
            assert!(!sidecar.exists());
            if mode == "missing" {
                assert!(!lock_path.exists());
            }
        } else {
            let sidecar: Value = serde_json::from_slice(&fs::read(sidecar).unwrap()).unwrap();
            assert_eq!(sidecar["customTitle"], title);
        }
        match mode {
            "busy" => assert_eq!(fs::read(&transcript).unwrap(), original),
            "archived" | "missing" => assert!(!transcript.exists()),
            "normal" | "sidecar-refused" => {
                let bytes = fs::read(&transcript).unwrap();
                let appended = bytes.strip_prefix(original).unwrap();
                let appended: Value = serde_json::from_slice(appended).unwrap();
                assert_eq!(
                    appended,
                    serde_json::json!({"type": "custom-title", "customTitle": title, "sessionId": native})
                );
                assert!(lock_path.is_file());
            }
            _ => unreachable!(),
        }
        if let Some(recovery) = recovery {
            assert_eq!(
                (fs::read(archive).unwrap(), fs::read(record).unwrap()),
                recovery
            );
        }
        assert!(!bin.join("rename-decoder-called").exists());
        if let Some(child) = holder.as_mut() {
            assert!(matches!(acquire(), Err(RestoreError::Busy { .. })));
            use tokio::io::AsyncWriteExt;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"release\n")
                .await
                .unwrap();
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(2), child.wait())
                    .await
                    .unwrap()
                    .unwrap()
                    .success()
            );
        }
        assert!(acquire().is_ok());
        local_deployment::pty::kill_cli_tmux_session(workspace, "test:rename_cleanup").await;
    }
    fs::remove_file(idle).unwrap();
    fs::remove_file(observe).unwrap();
}

async fn archived_pane_resume_refuses_and_keeps_files(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
    socket: &str,
) {
    async fn assert_restore_refusal(response: axum::response::Response) {
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap()).unwrap();
        assert_eq!(
            body["error_data"]["type"], "ClaudeTranscriptRestore",
            "{body}"
        );
    }

    let (workspace, cwd, native) = resume_workspace(pool, root, "archived-pane", dirs).await;
    let session = CliPaneBinding::find_active_for_workspace(pool, workspace)
        .await
        .unwrap()
        .unwrap()
        .session_id;
    let bin = root.join("bin");
    let project = root.join("claude config/projects/archived-pane");
    fs::create_dir_all(&project).unwrap();
    let transcript = project.join(format!("{native}.jsonl"));
    let archive = transcript.with_extension("jsonl.zst");
    let record = transcript.with_extension("jsonl.zst.meta");
    fs::write(&archive, b"archive").unwrap();
    fs::write(&record, b"record").unwrap();
    let prompt = "parked behind an archived transcript";
    Session::set_pending_cli_prompt(pool, session, prompt)
        .await
        .unwrap();
    let starts =
        || fs::read_to_string(bin.join("claude.starts")).map_or(0, |text| text.lines().count());
    let before = starts();
    for case in ["archived", "busy", "record only"] {
        let archived = case != "record only";
        if !archived {
            fs::remove_file(&archive).unwrap();
        }
        // A running executor makes the pane busy; the busy pane resumes the same ID later.
        let busy = if case == "busy" {
            use db::models::execution_process::{
                CreateExecutionProcess, ExecutionProcess, ExecutionProcessRunReason,
            };
            use executors::{
                actions::{
                    ExecutorAction, ExecutorActionType,
                    coding_agent_follow_up::CodingAgentFollowUpRequest,
                },
                executors::BaseCodingAgent,
                profile::ExecutorConfig,
            };
            let action = ExecutorAction::new(
                ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
                    prompt: "busy writer".into(),
                    session_id: native.clone(),
                    reset_to_message_id: None,
                    executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
                    working_dir: None,
                }),
                None,
            );
            let process = CreateExecutionProcess {
                session_id: session,
                run_reason: ExecutionProcessRunReason::CodingAgent,
                executor_action: action,
            };
            let process = ExecutionProcess::create(pool, &process, Uuid::new_v4(), &[])
                .await
                .unwrap();
            // The run is newer than the pane binding, so the launch finds the ID through its turn.
            use db::models::coding_agent_turn::{CodingAgentTurn, CreateCodingAgentTurn};
            CodingAgentTurn::create(
                pool,
                &CreateCodingAgentTurn {
                    execution_process_id: process.id,
                    prompt: Some("busy writer".into()),
                },
                Uuid::new_v4(),
            )
            .await
            .unwrap();
            CodingAgentTurn::update_agent_session_id(pool, process.id, &native)
                .await
                .unwrap();
            Some(process)
        } else {
            None
        };
        assert_restore_refusal(launch_request(app, workspace).await.unwrap()).await;
        if let Some(process) = busy {
            use db::models::execution_process::{ExecutionProcess, ExecutionProcessStatus};
            ExecutionProcess::update_completion(
                pool,
                process.id,
                ExecutionProcessStatus::Completed,
                Some(0),
            )
            .await
            .unwrap();
        }
        assert!(
            !local_deployment::pty::cli_tmux_session_exists_checked(workspace)
                .await
                .unwrap()
        );
        assert_eq!(starts(), before);
        if archived {
            assert_eq!(fs::read(&archive).unwrap(), b"archive");
        }
        assert_eq!(fs::read(&record).unwrap(), b"record");
        assert!(!transcript.exists());
        assert_eq!(
            Session::peek_pending_cli_prompt(pool, session)
                .await
                .unwrap()
                .as_deref(),
            Some(prompt)
        );
    }

    // A plain shell pane reads as a dead agent, so only the refusal keeps restart from respawning it.
    let pane = local_deployment::pty::cli_tmux_session_name(workspace);
    assert!(
        Command::new("/usr/bin/tmux")
            .args(["-L", socket, "new-session", "-d", "-s", &pane, "-c"])
            .arg(&cwd)
            .status()
            .unwrap()
            .success()
    );
    let pid = fixture_pane_pid(workspace);
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("/api/workspaces/{workspace}/cli/restart"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_restore_refusal(response).await;
    assert_eq!(fixture_pane_pid(workspace), pid);
    // A conversation switch refuses the archived conversation before it closes the live pane.
    let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
        .await
        .unwrap()
        .map(|binding| binding.id);
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("/api/workspaces/{workspace}/cli/session/{session}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "acknowledge_agent_shutdown": true,
                        "expected_binding_id": binding,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_restore_refusal(response).await;
    assert_eq!(fixture_pane_pid(workspace), pid);
    assert_eq!(starts(), before);
    assert_eq!(fs::read(&record).unwrap(), b"record");
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:archived_restart_cleanup").await;

    fs::remove_file(&record).unwrap();
    fs::write(&transcript, b"plain transcript\n").unwrap();
    assert!(
        Session::clear_pending_cli_prompt(pool, session, prompt)
            .await
            .unwrap()
    );
    let _ = fs::remove_file(bin.join("claude.args"));
    let response = launch_request(app, workspace).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    wait_for_file(&bin.join("claude.args")).await;
    let args = fs::read_to_string(bin.join("claude.args")).unwrap();
    assert!(args.ends_with(&format!("--resume\n{native}\n")), "{args}");
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:archived_control_cleanup").await;
}

fn launch_request(
    app: &axum::Router,
    workspace: Uuid,
) -> tokio::task::JoinHandle<axum::response::Response> {
    let app = app.clone();
    tokio::spawn(async move {
        app.oneshot(
            Request::post(format!("/api/workspaces/{workspace}/cli/launch"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    })
}

#[cfg(debug_assertions)]
fn fixture_process_live(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .is_some_and(|stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, tail)| !matches!(tail.split_whitespace().next(), Some("Z" | "X")))
        })
}

async fn wait_process_exit(pid: u32) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat"));
            if stat.is_err()
                || stat
                    .unwrap()
                    .rsplit_once(')')
                    .unwrap()
                    .1
                    .split_whitespace()
                    .next()
                    == Some("Z")
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

fn archive_fixture(config: &Path, native_id: &str, corrupt: bool) -> PathBuf {
    archive_fixture_in_project(&config.join("projects/pane"), native_id, corrupt)
}

fn archive_fixture_in_project(project: &Path, native_id: &str, corrupt: bool) -> PathBuf {
    fs::create_dir_all(project).unwrap();
    for dir in [project, project.parent().unwrap()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let transcript = project.join(format!("{native_id}.jsonl"));
    let archive = transcript.with_extension("jsonl.zst");
    let source = project.join("fixture-source");
    fs::write(&source, b"fixture transcript\n").unwrap();
    let owner = fs::metadata(&source).unwrap();
    use std::os::unix::fs::MetadataExt;
    if corrupt {
        fs::write(&archive, b"bad archive").unwrap();
    } else {
        assert!(
            Command::new(
                Path::new(&std::env::var_os("BC_PANE_IDENTITY_TEST_FIXTURE").unwrap())
                    .join("bin/real-zstd")
            )
            .args(["-q", "-o"])
            .arg(&archive)
            .arg(&source)
            .status()
            .unwrap()
            .success()
        );
    }
    fs::set_permissions(archive, fs::Permissions::from_mode(0o600)).unwrap();
    let record = transcript.with_extension("jsonl.zst.meta");
    fs::write(&record, format!(
        "version=1\nnative_id={native_id}\nsha256=a4efb28c1727da06107bee9c9eaedbe5dd7815d34263b8659b1692246b50a9ae\nbytes=19\nuid={}\ngid={}\nmode=0600\nmtime_ns=1000000000\n",
        owner.uid(), owner.gid()
    )).unwrap();
    fs::set_permissions(record, fs::Permissions::from_mode(0o600)).unwrap();
    transcript
}

async fn wait_for_file(path: &Path) {
    for _ in 0..100 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let socket = std::env::var("BC_CLI_TMUX_SOCKET").unwrap();
    let panes = Command::new("tmux")
        .args(["-L", &socket, "list-panes", "-a", "-F", "#{pane_id}"])
        .output()
        .unwrap();
    let screens = String::from_utf8_lossy(&panes.stdout)
        .lines()
        .map(|id| {
            let capture = Command::new("tmux")
                .args(["-L", &socket, "capture-pane", "-p", "-t", id])
                .output()
                .unwrap();
            String::from_utf8_lossy(&capture.stdout).trim().to_owned()
        })
        .collect::<Vec<_>>();
    panic!("fake agent did not create {}: {screens:?}", path.display());
}

async fn acknowledge(pool: &sqlx::SqlitePool, workspace_id: Uuid) -> String {
    serde_json::json!({"acknowledge_agent_shutdown": true,
        "expected_binding_id": CliPaneBinding::find_active_for_workspace(pool, workspace_id).await.unwrap().map(|b| b.id)}).to_string()
}

async fn passive_launch_and_resume(
    app: &axum::Router,
    prefix: &str,
    bin: &Path,
    workspace: Uuid,
    native: &str,
) {
    let args_file = bin.join("claude.args");
    for operation in ["launch", "restart"] {
        if operation == "restart" {
            fs::write(bin.join("claude.exit"), "exit").unwrap();
            for _ in 0..100 {
                if local_deployment::cli_activity::probe_workspace_agent(workspace, "claude").await
                    == local_deployment::cli_activity::AgentPresence::Absent
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            fs::remove_file(bin.join("claude.exit")).unwrap();
            fs::remove_file(&args_file).unwrap();
        }
        if operation == "launch" {
            let (release, attached) =
                delay_existing_attach(app.clone(), workspace, Uuid::new_v4()).await;
            release.send(()).unwrap();
            attached.await.unwrap();
        } else {
            let response = app
                .clone()
                .oneshot(
                    Request::post(format!("{prefix}/{operation}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        wait_for_file(&args_file).await;
        let args = fs::read_to_string(&args_file).unwrap();
        assert!(
            args.lines()
                .collect::<Vec<_>>()
                .windows(2)
                .any(|pair| pair == ["--resume", native]),
            "{args}"
        );
    }
}

fn fixture_pane_pid(workspace: Uuid) -> String {
    let output = Command::new("/usr/bin/tmux")
        .args([
            "-L",
            &std::env::var("BC_CLI_TMUX_SOCKET").unwrap(),
            "display-message",
            "-p",
            "-t",
            &local_deployment::pty::cli_tmux_session_name(workspace),
            "#{pane_pid}",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

async fn delay_existing_attach(
    app: axum::Router,
    workspace: Uuid,
    stale_session: Uuid,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<tokio::net::TcpStream>,
) {
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };

    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
    struct HeldHandshake {
        stream: tokio::net::TcpStream,
        ready: Option<tokio::sync::oneshot::Sender<()>>,
        release: tokio::sync::oneshot::Receiver<()>,
        released: bool,
    }
    impl AsyncRead for HeldHandshake {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.stream).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for HeldHandshake {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if !self.released {
                if let Some(ready) = self.ready.take() {
                    let _ = ready.send(());
                }
                if Pin::new(&mut self.release).poll(cx).is_pending() {
                    return Poll::Pending;
                }
                self.released = true;
            }
            Pin::new(&mut self.stream).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.stream).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.stream).poll_shutdown(cx)
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let service = hyper_util::service::TowerToHyperService::new(app);
        let stream = HeldHandshake {
            stream,
            ready: Some(ready_tx),
            release: release_rx,
            released: false,
        };
        hyper::server::conn::http1::Builder::new()
            .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
            .with_upgrades()
            .await
            .unwrap();
    });
    let mut tcp = tokio::net::TcpStream::connect(address).await.unwrap();
    tcp.write_all(format!("GET /api/terminal/ws?workspace_id={workspace}&session_id={stale_session}&mode=cli&cols=100&rows=30 HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").as_bytes()).await.unwrap();
    ready_rx.await.unwrap();
    let keeper = tokio::spawn(async move {
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\n") {
            response.push(tcp.read_u8().await.unwrap());
        }
        assert!(String::from_utf8_lossy(&response).contains("101 Switching Protocols"));
        task.await.unwrap();
        // Keep the transport open until the caller observes the pane outcome.
        tcp
    });
    (release_tx, keeper)
}

async fn existing_pane_reattaches_while_executor_holds_reservation(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    workspace: Uuid,
    prefix: &str,
) {
    use db::models::workspace_spawn_reservation::{
        SpawnReservationHolder, WorkspaceSpawnReservation,
    };
    let reservation =
        WorkspaceSpawnReservation::acquire(pool, workspace, SpawnReservationHolder::Executor)
            .await
            .unwrap()
            .unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("{prefix}/launch"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "an existing pane must remain attachable while an executor owns the spawn reservation"
    );
    assert_eq!(
        WorkspaceSpawnReservation::find(pool, workspace)
            .await
            .unwrap()
            .unwrap()
            .fence,
        reservation.fence
    );
    WorkspaceSpawnReservation::release(pool, workspace, &reservation.fence)
        .await
        .unwrap();
}

async fn reservation_release_failure_closes_spawned_tmux_client(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    workspace: Uuid,
    prefix: &str,
    socket: &str,
) {
    let before = tmux_client_count(socket);
    sqlx::query("CREATE TRIGGER fail_cli_reservation_release BEFORE DELETE ON workspace_spawn_reservations BEGIN SELECT RAISE(FAIL, 'injected reservation release failure'); END")
        .execute(pool).await.unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("{prefix}/launch"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_server_error());
    for _ in 0..100 {
        if tmux_client_count(socket) == before {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        tmux_client_count(socket),
        before,
        "failed release must close the PTY's tmux client"
    );
    sqlx::query("DROP TRIGGER fail_cli_reservation_release")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM workspace_spawn_reservations WHERE workspace_id = ?")
        .bind(workspace)
        .execute(pool)
        .await
        .unwrap();
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:release_failure_cleanup").await;
}

fn tmux_client_count(socket: &str) -> usize {
    let output = Command::new("tmux")
        .args(["-L", socket, "list-clients", "-F", "#{client_pid}"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).lines().count()
}

async fn spawn_retries_executor_reservation_contention(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    workspace: Uuid,
    prefix: &str,
) {
    use db::models::workspace_spawn_reservation::{
        SpawnReservationHolder, WorkspaceSpawnReservation,
    };
    let reservation =
        WorkspaceSpawnReservation::acquire(pool, workspace, SpawnReservationHolder::Executor)
            .await
            .unwrap()
            .unwrap();
    let app = app.clone();
    let url = format!("{prefix}/launch");
    let mut request = tokio::spawn(async move {
        app.oneshot(Request::post(url).body(Body::empty()).unwrap())
            .await
            .unwrap()
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut request)
            .await
            .is_err(),
        "reservation contention must wait for the next acquisition attempt"
    );
    WorkspaceSpawnReservation::release(pool, workspace, &reservation.fence)
        .await
        .unwrap();
    assert_eq!(request.await.unwrap().status(), StatusCode::OK);
}
