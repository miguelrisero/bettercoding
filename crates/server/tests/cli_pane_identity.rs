#![cfg(target_os = "linux")]

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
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
if [ "${3:-}" = has-session ] && [ "${5:-}" = "=$(cat "${0%/*}/create-race" 2>/dev/null || :)" ]; then
    count=$(cat "${0%/*}/create-count" 2>/dev/null || printf 0)
    printf '%s' "$((count+1))" > "${0%/*}/create-count"
    if [ "$count" = 2 ]; then
        /usr/bin/tmux "$1" "$2" new-session -d -s "${5#=}" /bin/sh
    fi
fi
if [ "${3:-}" = has-session ] && [ "${5:-}" = "=$(cat "${0%/*}/race-target" 2>/dev/null || :)" ]; then
    if [ ! -f "${0%/*}/race-second-probe" ] && [ -f "${0%/*}/race-first-probe" ]; then
        /usr/bin/tmux "$1" "$2" new-session -d -s "${5#=}" /bin/sh
        /usr/bin/tmux "$@"
        : > "${0%/*}/race-second-probe"
        IFS= read -r release < "${0%/*}/race-gate"
        exit 0
    fi
    : > "${0%/*}/race-first-probe"
fi
if [ "${3:-}" = list-panes ] && [ "${4:-}" = -s ] && [ "${6:-}" = "$(cat "${0%/*}/paste-race-target" 2>/dev/null || :)" ]; then
    if [ -f "${0%/*}/paste-race-lease" ]; then
        : > "${0%/*}/paste-race-ready"
        IFS= read -r release < "${0%/*}/paste-race-gate"
    fi
    : > "${0%/*}/paste-race-lease"
fi
if [ "${3:-}" = display-message ] && [ -f "${0%/*}/parked-race" ]; then
    {
        IFS= read -r session
        IFS= read -r replace
        IFS= read -r server
        IFS= read -r cwd
    } < "${0%/*}/parked-race"
    if [ "$PPID" = "$server" ] && [ "${5:-}" = -t ] && [ "${6#%}" != "$6" ]; then
        case "$(/usr/bin/tmux "$1" "$2" display-message -p -t "$6" '#{session_name}')" in
            "$session")
                if [ -f "${0%/*}/parked-checked" ]; then
                    rm "${0%/*}/parked-race" "${0%/*}/parked-checked"
                    /usr/bin/tmux "$1" "$2" split-window -P -F '#{pane_id}' -t "$6" -c "$cwd/other" "${0%/*}/claude" > "$cwd/other-pane"
                    if [ "$replace" = 1 ]; then
                        /usr/bin/tmux "$1" "$2" respawn-pane -k -t "$6" -c "$cwd/other" "${0%/*}/claude"
                    fi
                else
                    : > "${0%/*}/parked-checked"
                fi
                ;;
        esac
    fi
fi
if [ "${3:-}" = respawn-pane ] && [ -f "${8:-}/.interrupt-respawn" ]; then
    printf '%s' "$9" > "$8/.interrupted-bootstrap"
    /usr/bin/tmux "$@"
    if [ -s "$8/.interrupt-respawn" ]; then
        exit 1
    fi
    kill -TERM "$$"
fi
if [ "${3:-}" = respawn-pane ] && [ -p "${8:-}/.reject-respawn" ]; then
    printf '%s' "$9" > "$8/.rejected-bootstrap"
    : > "$8/.reject-ready"
    IFS= read -r release < "$8/.reject-respawn"
    printf '%s\n' 'fixture rejected respawn before forwarding' >&2
    exit 1
fi
if [ "${3:-}" = new-session ] || [ "${5:-}" = new-session ]; then
    for last in "$@"; do :; done
    case "$last" in
        *claude-resume*)
            previous=''
            for arg in "$@"; do
                if [ "$previous" = -s ]; then session=$arg; fi
                if [ "$previous" = -c ]; then cwd=$arg; fi
                previous=$arg
            done
            if [ -f "$cwd/.plain-resume" ]; then
                bootstrap="export PATH='$cwd/path' SHELL='$cwd/shell-observer'; $last"
                exec /usr/bin/tmux "$1" "$2" new-session -s "$session" -c "$cwd" "$bootstrap"
            fi
            if [ -d "$cwd/other-window" ]; then
                /usr/bin/tmux "$1" "$2" new-session -d -s "$session" -c "$cwd" "$last"
                /usr/bin/tmux "$1" "$2" new-window -t "$session" -c "$cwd/other-window" "${0%/*}/claude --resume 00000000-0000-4000-8000-000000000000"
            fi
            if [ -f "$cwd/.wrong-parent" ]; then
                bootstrap="(exec \"\${CLAUDE_CONFIG_DIR%/*}/bin/native/claude\" --resume $(cat "$cwd/.wrong-parent")) & $last"
                exec /usr/bin/tmux "$1" "$2" new-session -s "$session" -c "$cwd" "$bootstrap"
            fi
            ;;
    esac
fi
exec /usr/bin/tmux "$@"
"#,
    );
    fs::create_dir(fake_bin.join("native")).unwrap();
    write_executable(
        &fake_bin.join("native/claude"),
        r#"#!/bin/sh
set -eu
if [ -f .supervise-launcher ]; then
    trap 'printf "%s\n" term > .native-term' TERM
fi
for native in "$@"; do :; done
printf '%s\n' "$$" > ".native-$native.tmp"
mv ".native-$native.tmp" ".native-$native.ready"
: > .native-claude-started
if [ -f .wrong-uuid ]; then
    while IFS= read -r line; do printf '%s\n' "$line" >> .native-input; done < /dev/tty
fi
while [ ! -f .native-claude-exit ]; do /bin/sleep 0.05; done
if [ -f .adoption-test ]; then exit 37; fi
"#,
    );
    for program in ["claude", "codex"] {
        let path = fake_bin.join(program);
        fs::write(&path, r#"#!/bin/sh
set -eu
printf '%s\n' "$$ $PPID" >> "$0.starts"
if [ -f .fork-launcher ] || [ -f .wrong-uuid ] || [ -f .wrong-parent ]; then
    if [ -z "${BC_TEST_FORK_LAUNCHER:-}" ]; then
        export BC_TEST_FORK_LAUNCHER=1
        exec /bin/sh "$0" "$@"
    fi
    IFS= read -r comm < /proc/$$/comm
    [ "$comm" = sh ]
    trap 'exit 41' TERM
    printf '%s\n' "$$ $PPID" > .launcher-ready.tmp
    mv .launcher-ready.tmp .launcher-ready
    if [ -f .wrong-uuid ] || [ -f .wrong-parent ]; then
        set -- --resume 00000000-0000-4000-8000-000000000000
    fi
    if [ -f .delay-native ]; then
        until [ -f .allow-native ]; do /bin/sleep 0.05; done
    fi
    if [ -f .supervise-launcher ]; then
        /bin/sh -c '/bin/sh -c '\''printf "%s\n" "$$" > .adopted-worker.tmp; mv .adopted-worker.tmp .adopted-worker; while [ ! -f .exit-worker ]; do /bin/sleep 0.05; done'\'' &'
    fi
    if [ -f .adoption-test ]; then
        exec python3 -I -c 'import os, sys
if os.fork() == 0:
    os.execv(sys.argv[1], sys.argv[1:])
with open(".release-launcher") as gate:
    gate.readline()
os._exit(41)' "${0%/*}/native/claude" "$@"
    fi
    if [ -f .escape-session ]; then
        /bin/sh -c 'printf "%s\n" "$$" > .escaped-pid; exec setsid "$@"' sh "${0%/*}/native/claude" "$@" &
    else
        "${0%/*}/native/claude" "$@" &
    fi
    wait "$!"
    exit
fi
trap 'printf "%s\n" int > "$0.int"' INT
trap 'printf "%s\n" term > "$0.term"; exit 42' TERM
for arg in "$@"; do native=$arg; done
if [ -f "$0.require-transcript" ]; then
    [ "$(cat "$CLAUDE_CONFIG_DIR/projects/pane/$native.jsonl")" = 'fixture transcript' ]
    [ ! -e "$CLAUDE_CONFIG_DIR/projects/pane/$native.jsonl.zst" ]
    printf 'fixture-ready\n'
fi
printf '%s\n' "$@" > "$0.args.tmp"
mv "$0.args.tmp" "$0.args"
if [ -f "$0.test-signals" ]; then : > "$0.signal-ready"; fi
if [ -f .read-parked-prompt ]; then
    printf '%s\n' "$$" > .parked-reader.tmp
    mv .parked-reader.tmp .parked-reader
    while IFS= read -r line; do printf '%s\n' "$line" >> .parked-input; done < /dev/tty
fi
while [ "${BC_TEST_EXIT_IMMEDIATELY:-}" != 1 ] && [ ! -f "$0.exit" ]; do /bin/sleep 0.05 || :; done
if [ -f "$0.detach" ]; then
    setsid /bin/sh -c 'printf "%s\n" "$$" > "$1"; exec /bin/sleep 60' sh "$0.grandchild" </dev/null >/dev/null 2>&1 &
fi
"#).unwrap();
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
    deployment
        .pty()
        .set_resume_executable(env!("CARGO_BIN_EXE_server").into())
        .unwrap();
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
    let transcript = archive_fixture(&config, &native_id, false);
    fs::write(fake_bin.join("claude.require-transcript"), "").unwrap();
    let detached = DetachedGrandchild(fake_bin.join("claude.grandchild"));
    passive_launch_and_resume(
        &app,
        &prefix,
        &fake_bin,
        workspace.id,
        &native_id,
        &detached,
    )
    .await;
    assert_eq!(fs::read(&transcript).unwrap(), b"fixture transcript\n");
    let detached_pid = detached.live_pid().unwrap();
    let detached_args = fs::read(format!("/proc/{detached_pid}/cmdline")).unwrap();
    assert!(
        !detached_args
            .split(|byte| *byte == 0)
            .any(|arg| arg == native_id.as_bytes())
    );
    drop(detached);
    let reservation =
        WorkspaceSpawnReservation::acquire(pool, workspace.id, SpawnReservationHolder::Cli)
            .await
            .unwrap()
            .unwrap();
    resume_signals_keep_lock_and_reach_claude(
        &data,
        &fake_bin,
        &pane_dir,
        &config,
        &reservation,
        pool,
    )
    .await;
    WorkspaceSpawnReservation::release(pool, workspace.id, &reservation.fence)
        .await
        .unwrap();
    fs::remove_file(fake_bin.join("claude.require-transcript")).unwrap();
    expired_helper_exits_125(&data, &pane_dir, &config, pool, workspace.id).await;
    helper_refuses_missing_pane(&data, &pane_dir, &config, pool, workspace.id).await;
    earlier_build_helper_resumes_or_parks(&app, &deployment, &socket.0, root, &dirs).await;
    attach_race_cannot_create_pane(&app, pool, &socket.0, root, &dirs).await;
    discarded_guarded_bootstrap_releases_fence(&app, pool, root, &dirs).await;
    interrupted_restart_keeps_helper_fence(&app, pool, root, &dirs, "interrupted-restart", "")
        .await;
    // tmux exits 1 after it ran the respawn.
    interrupted_restart_keeps_helper_fence(&app, pool, root, &dirs, "exit1-restart", "exit1").await;
    concurrent_launches_start_one_helper(&app, pool, root, &dirs).await;
    plain_pane_resume_skips_decoder_lookup(&app, pool, root, &dirs).await;
    pane_path_cannot_choose_the_decoder(&app, pool, root, &dirs).await;
    restore_wait_applies_latest_pty_size_without_early_input(&app, pool, root, &dirs, &socket.0)
        .await;
    adopted_native_exit_sets_helper_status(pool, root, &dirs).await;
    guarded_restore_rejects_wrong_processes(&app, pool, root, &dirs).await;
    rejected_restart_releases_fence_and_receipts(&app, pool, root, &dirs, &socket.0).await;
    restart_refuses_claude_in_another_pane(&app, pool, root, &dirs, &socket.0).await;
    guarded_parked_prompt_uses_confirmed_pane(&app, pool, root, &dirs, &socket.0).await;
    corrupt_resume_keeps_prompt(&app, pool, &socket.0, root, &dirs).await;
    fence_loss_and_renewal_cleanup(&app, pool, &socket.0, root, &dirs).await;
    launcher_exit_keeps_native_lock(&app, pool, root, &dirs).await;
    escaped_native_is_reaped(&app, pool, root, &dirs).await;
    helper_owns_pending_launches(&app, &deployment, &socket.0, root, &dirs).await;
    helper_exit_cleans_group(root).await;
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
    codex_registration_failure_closes_pane(&app, pool, root, &dirs).await;
    rename_preserves_transcript_and_pane_delivery(&app, pool, root, &dirs, &socket.0).await;
    #[cfg(debug_assertions)]
    {
        queued_resume_preserves_control(&app, &deployment, root, &dirs, &socket.0).await;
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

#[cfg(debug_assertions)]
async fn queued_resume_preserves_control(
    app: &axum::Router,
    deployment: &LocalDeployment,
    root: &Path,
    dirs: &WorkspaceDirs,
    socket: &str,
) {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    use db::models::{
        execution_process::{
            CreateExecutionProcess, ExecutionProcess, ExecutionProcessRunReason,
            ExecutionProcessStatus,
        },
        session_queued_message::{QueuedMessageSource, SessionQueuedMessage},
    };
    use executors::{
        actions::{ExecutorAction, ExecutorActionType},
        executors::{
            BaseCodingAgent,
            cli::{CliContinue, CliLaunchSpec, CliPromptArg, CliResume},
        },
        profile::ExecutorConfig,
    };
    use local_deployment::pty::{
        PtyCommand, PtyService, cli_resume_ready_file_path, cli_tmux_session_name,
    };
    use utils::claude_transcript_restore::{ConversationLock, RestoreError};

    let pool = &deployment.db().pool;
    let config = root.join("claude config");
    let starts_path = root.join("bin/claude.starts");
    for (name, corrupt, missing_helper) in [
        ("queued-clean", false, false),
        ("queued-corrupt", true, false),
        ("queued-missing", false, true),
        ("queued-interrupted", false, false),
        ("queued-busy-attach", false, false),
        #[cfg(debug_assertions)]
        ("queued-recipient-closed", false, false),
    ] {
        #[cfg(debug_assertions)]
        let close_recipient = name == "queued-recipient-closed";
        let interrupted = name == "queued-interrupted";
        let busy_attach = name == "queued-busy-attach";
        let (workspace, cwd, native) = resume_workspace(pool, root, name, dirs).await;
        let transcript = archive_fixture(&config, &native, corrupt);
        let restore_gate = cwd.join(".restore-gate");
        if corrupt || interrupted {
            fifo(&restore_gate);
        }
        let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
            .await
            .unwrap()
            .unwrap();
        let ready = cli_resume_ready_file_path(workspace);
        let legacy = ready.with_file_name(format!("{}.ready", workspace.simple()));
        let receipts = ready.with_file_name(format!(
            "{}.resume-v2.ready.{}",
            workspace.simple(),
            binding.id
        ));
        let session_name = cli_tmux_session_name(workspace);
        let executor_config =
            serde_json::to_string(&ExecutorConfig::new(BaseCodingAgent::ClaudeCode)).unwrap();
        SessionQueuedMessage::store(
            pool,
            binding.session_id,
            "keep queued",
            Some(&executor_config),
            QueuedMessageSource::Ui,
            false,
        )
        .await
        .unwrap();
        let before = fs::read(&starts_path).unwrap();
        let pty = PtyService::new();
        let helper = if missing_helper {
            // The server opens its helper; the pane check `[ -x ]` refuses this one.
            let helper = root.join("missing-helper");
            fs::write(&helper, b"").unwrap();
            helper
        } else {
            PathBuf::from(env!("CARGO_BIN_EXE_server"))
        };
        pty.set_resume_executable(helper).unwrap();
        let uid = fs::metadata(&config).unwrap().uid();
        let lock =
            || ConversationLock::acquire(&root.join("home"), Some(&config), &cwd, &native, uid);
        db::models::claude_session_link::ClaudeSessionLink::assign_manual(
            pool,
            &native,
            binding.session_id,
            cwd.to_str().unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
        use executors::actions::coding_agent_follow_up::CodingAgentFollowUpRequest;
        use services::services::container::ContainerService;
        let container = deployment.container();
        let workspace_row = Workspace::find_by_id(pool, workspace)
            .await
            .unwrap()
            .unwrap();
        let guard_native = if corrupt || interrupted {
            Uuid::new_v4().to_string()
        } else {
            native.clone()
        };
        let action = ExecutorAction::new(
            ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
                prompt: "executor before handoff".into(),
                executor_config: ExecutorConfig {
                    variant: Some("FIXTURE_HEADLESS".into()),
                    ..ExecutorConfig::new(BaseCodingAgent::ClaudeCode)
                },
                session_id: guard_native.clone(),
                reset_to_message_id: Some("fixture-reset".into()),
                working_dir: Some("headless".into()),
            }),
            None,
        );
        let executor = ExecutionProcess::create(
            pool,
            &CreateExecutionProcess {
                session_id: binding.session_id,
                run_reason: ExecutionProcessRunReason::CodingAgent,
                executor_action: action.clone(),
            },
            Uuid::new_v4(),
            &[],
        )
        .await
        .unwrap();
        container.msg_stores().write().await.insert(
            executor.id,
            std::sync::Arc::new(utils::msg_store::MsgStore::new()),
        );
        let headless_cwd = cwd.join("headless");
        fs::create_dir(&headless_cwd).unwrap();
        let gate = headless_cwd.join(".headless-gate");
        fifo(&gate);
        let headless_child = FixtureHeadlessChild {
            gate,
            cwd: headless_cwd.clone(),
        };
        container
            .start_execution_inner(&workspace_row, &executor, &action)
            .await
            .unwrap();
        wait_for_file(&headless_cwd.join(".headless-ready")).await;
        let args = fs::read_to_string(headless_cwd.join(".headless-args")).unwrap();
        let mut args = args.lines();
        let headless_pid: u32 = args.next().unwrap().parse().unwrap();
        assert_eq!(args.next(), root.join("home").to_str());
        assert_eq!(args.next(), config.to_str());
        let args: Vec<_> = args.collect();
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--resume", guard_native.as_str()])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--resume-session-at", "fixture-reset"])
        );
        assert!(
            fs::read_dir(format!("/proc/{headless_pid}/fd"))
                .unwrap()
                .all(|entry| {
                    !fs::read_link(entry.unwrap().path()).is_ok_and(|path| {
                        path.starts_with(config.join("projects/.bettercoding-locks"))
                    })
                })
        );
        let guard_lock = || {
            ConversationLock::acquire(
                &root.join("home"),
                Some(&config),
                &headless_cwd,
                &guard_native,
                uid,
            )
        };
        assert!(matches!(guard_lock(), Err(RestoreError::Busy { .. })));
        if busy_attach {
            use local_deployment::pty::CliPromptDelivery;

            let other = cwd.join("other-window");
            fs::create_dir(&other).unwrap();
            fs::write(other.join(".read-parked-prompt"), "").unwrap();
            let prompt = "keep the busy attach prompt parked ".repeat(4096);
            assert!(prompt.len() > 100_000);
            Session::set_pending_cli_prompt(pool, binding.session_id, &prompt)
                .await
                .unwrap();
            let response = launch_request(app, workspace).await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = to_bytes(response.into_body(), 16384).await.unwrap();
            assert!(String::from_utf8_lossy(&body).contains("waiting for the headless run"));
            let _claim = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Some(claim) = CliPromptDelivery::try_claim(workspace) {
                        break claim;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                Session::peek_pending_cli_prompt(pool, binding.session_id)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(prompt.as_str())
            );
            assert!(!other.join(".parked-input").exists());
            let target = local_deployment::pty::locate_cli_tmux_target(workspace)
                .await
                .unwrap();
            assert_eq!(
                local_deployment::pty::cli_pane_agent_running_at(&target, "claude").await,
                Some(true)
            );
            let (_, agents) =
                local_deployment::pty::cli_pane_agent_processes(workspace, &["claude"])
                    .await
                    .unwrap();
            assert!(!agents.is_empty());
            local_deployment::pty::kill_cli_tmux_session(workspace, "test:busy_attach").await;
            for agent in agents {
                wait_process_exit(agent.pid).await;
            }
            container
                .stop_execution(&executor, ExecutionProcessStatus::Completed)
                .await
                .unwrap();
            assert!(guard_lock().is_ok());
            continue;
        }
        let attach =
            WorkspaceSpawnReservation::acquire(pool, workspace, SpawnReservationHolder::Cli)
                .await
                .unwrap()
                .unwrap();
        let (client, mut output) = pty
            .create_session(
                cwd.clone(),
                100,
                30,
                PtyCommand::TmuxCli {
                    workspace_id: workspace,
                    attach_only: false,
                    resume_session_id: None,
                    claude_resume: None,
                    busy_wait_for_resume: true,
                    initial_prompt: None,
                    deferred_prompt_pending: false,
                    connect_hidden: false,
                    spec: CliLaunchSpec {
                        program: "claude".into(),
                        executable: None,
                        launch_permit: None,
                        session_args: vec![],
                        base_args: vec![],
                        resume: CliResume::Flag("--resume".into()),
                        continue_fallback: CliContinue::Flag("--continue".into()),
                        prompt_arg: CliPromptArg::Positional,
                        short_tmp: None,
                    },
                },
            )
            .await
            .unwrap();
        let mut screen = String::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !screen.contains("agent busy in UI") {
                screen.push_str(&String::from_utf8_lossy(&output.recv().await.unwrap()));
            }
        })
        .await
        .unwrap();
        assert!(!ready.exists());
        assert_eq!(fs::read(&starts_path).unwrap(), before);
        release_gate(&headless_child.gate).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if ExecutionProcess::find_by_id(pool, executor.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status
                    == ExecutionProcessStatus::Completed
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!Path::new(&format!("/proc/{headless_pid}")).exists());
        assert!(guard_lock().is_ok());
        let finish = || {
            deployment.cli_collab().on_executor_finished(
                binding.session_id,
                ExecutionProcessStatus::Completed,
                true,
            )
        };
        assert!(!finish().await.unwrap());
        assert!(
            !ready.exists(),
            "finish must wait for the attach reservation"
        );
        assert!(!receipts.join("gate").exists());
        assert!(
            WorkspaceSpawnReservation::release(pool, workspace, &attach.fence)
                .await
                .unwrap()
        );
        #[cfg(debug_assertions)]
        deployment
            .cli_collab()
            .reconcile_waiting_pane_in_fixture(binding.clone())
            .await;
        #[cfg(not(debug_assertions))]
        assert!(!finish().await.unwrap());
        assert!(!legacy.exists());
        let blocked = receipts.join("blocked");
        let confirmed = receipts.join("confirmed");
        if interrupted {
            wait_for_file(&cwd.join(".restore-ready")).await;
            let helper: u32 = fs::read_to_string(cwd.join(".restore-pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_server_decoder(helper, root);
            let consumer = fs::read_to_string(receipts.join("consumer")).unwrap();
            let pane = consumer.split_whitespace().nth(1).unwrap();
            assert!(receipts.join("consumed").exists());
            let helper_receipt = fs::read_to_string(receipts.join("helper")).unwrap();
            assert_eq!(
                helper_receipt
                    .split_whitespace()
                    .next()
                    .unwrap()
                    .parse::<u32>()
                    .unwrap(),
                helper
            );
            assert!(
                Command::new("tmux")
                    .args(["-L", socket, "new-window", "-t", &session_name, "/bin/sh"])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("/usr/bin/tmux")
                    .args(["-L", socket, "kill-pane", "-t", pane])
                    .status()
                    .unwrap()
                    .success()
            );
            let panes = Command::new("/usr/bin/tmux")
                .args([
                    "-L",
                    socket,
                    "list-panes",
                    "-s",
                    "-t",
                    &session_name,
                    "-F",
                    "#{pane_id}\t#{pane_dead}",
                ])
                .output()
                .unwrap();
            assert!(panes.status.success());
            let panes = String::from_utf8(panes.stdout).unwrap();
            let live_consumer = format!("{pane}\t0");
            assert!(panes.lines().any(|row| row.ends_with("\t0")), "{panes}");
            assert!(!panes.lines().any(|row| row == live_consumer), "{panes}");
            #[cfg(debug_assertions)]
            assert!(
                !deployment
                    .cli_collab()
                    .drain_session_in_fixture(binding.session_id)
                    .await
                    .unwrap()
            );
            #[cfg(not(debug_assertions))]
            assert!(!finish().await.unwrap());
            let reason = "The waiting pane or Claude resume helper exited before confirmation. Use Restart to retry.";
            assert_eq!(fs::read_to_string(&blocked).unwrap().trim(), reason);
            let parked = SessionQueuedMessage::find_active(pool, binding.session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(parked.prompt, "keep queued");
            assert_eq!(
                parked.state,
                db::models::session_queued_message::QueuedMessageState::Queued
            );
            assert_eq!(parked.failure_reason.as_deref(), Some(reason));
            // Pane teardown may close the decoder before it needs the gate.
            let _ = fs::OpenOptions::new()
                .write(true)
                .custom_flags(0o4000)
                .open(&restore_gate)
                .and_then(|mut gate| std::io::Write::write_all(&mut gate, b"go\n"));
            wait_process_exit(helper).await;
            assert_eq!(fs::read(&starts_path).unwrap(), before);
            local_deployment::pty::kill_cli_tmux_session(workspace, "test:queued_interrupted")
                .await;
            pty.close_session(client).await.unwrap();
            continue;
        }
        if corrupt || missing_helper {
            let blocked_helper_pid = if corrupt {
                wait_for_file(&cwd.join(".restore-ready")).await;
                let pid = fs::read_to_string(cwd.join(".restore-pid"))
                    .unwrap()
                    .trim()
                    .parse::<u32>()
                    .unwrap();
                release_gate(&restore_gate).await;
                Some(pid)
            } else {
                None
            };
            wait_for_file(&blocked).await;
            let reason = fs::read_to_string(&blocked).unwrap();
            assert!(reason.starts_with("Claude resume blocked:"), "{reason}");
            assert!(reason.contains("Use Restart"), "{reason}");
            assert!(!confirmed.exists());
            assert_eq!(fs::read(&starts_path).unwrap(), before);
            let shell_proof = cwd.join("interactive");
            assert!(
                Command::new("tmux")
                    .args(["-L", socket, "send-keys", "-t", &session_name])
                    .arg(format!("printf shell > '{}'", shell_proof.display()))
                    .arg("Enter")
                    .status()
                    .unwrap()
                    .success()
            );
            wait_for_file(&shell_proof).await;
            if let Some(pid) = blocked_helper_pid {
                wait_process_exit(pid).await;
            }
            // Prove the blocked receipt alone holds a fresh service's drain.
            fs::remove_file(receipts.join("gate")).unwrap();
            #[cfg(debug_assertions)]
            assert!(
                !deployment
                    .cli_collab()
                    .drain_session_in_fixture(binding.session_id)
                    .await
                    .unwrap()
            );
            assert!(!finish().await.unwrap());
            assert!(!ready.exists());
            let active = SessionQueuedMessage::find_active(pool, binding.session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(active.prompt, "keep queued");
            assert!(
                active.failure_reason.is_none(),
                "the blocked receipt must prevent a dispatch attempt"
            );
            assert_eq!(fs::read(&starts_path).unwrap(), before);
            if corrupt {
                fs::remove_file(transcript.with_extension("jsonl.zst")).unwrap();
                fs::remove_file(transcript.with_extension("jsonl.zst.meta")).unwrap();
                fs::write(&transcript, "fixture transcript\n").unwrap();
                fs::set_permissions(&transcript, fs::Permissions::from_mode(0o600)).unwrap();
            }
            let response = app
                .clone()
                .oneshot(
                    Request::post(format!("/api/workspaces/{workspace}/cli/restart"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let current = CliPaneBinding::find_active_for_workspace(pool, workspace)
                .await
                .unwrap()
                .unwrap();
            assert_ne!(current.id, binding.id);
            assert!(
                CliPaneBinding::find_by_id(pool, binding.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .released_at
                    .is_some()
            );
        } else {
            wait_for_file(&confirmed).await;
            assert!(transcript.exists());
        }
        assert_guarded_child(workspace, &native).await;
        let helper_and_claude = fs::read_to_string(&starts_path).unwrap();
        let pids: Vec<u32> = helper_and_claude
            .lines()
            .last()
            .unwrap()
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        assert!(matches!(lock(), Err(RestoreError::Busy { .. })));
        assert!(!legacy.exists());
        #[cfg(debug_assertions)]
        if !corrupt && !missing_helper {
            let bin = root.join("bin");
            for file in ["paste-race-lease", "paste-race-ready", "paste-race-gate"] {
                let path = bin.join(file);
                if path.exists() {
                    fs::remove_file(path).unwrap();
                }
            }
            fs::write(bin.join("paste-race-target"), &session_name).unwrap();
            fifo(&bin.join("paste-race-gate"));
            let other = cwd.join("replacement-window");
            fs::create_dir(&other).unwrap();
            fs::write(other.join(".read-parked-prompt"), "").unwrap();
            let original = local_deployment::pty::cli_workspace_pane_id(workspace)
                .await
                .unwrap();
            let collab = deployment.cli_collab().clone();
            let session_id = binding.session_id;
            let drain =
                tokio::spawn(
                    async move { collab.drain_session_in_fixture(session_id).await.unwrap() },
                );
            wait_for_file(&bin.join("paste-race-ready")).await;
            let claimed = SessionQueuedMessage::find_active(pool, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                claimed.state,
                db::models::session_queued_message::QueuedMessageState::Pasting
            );
            let other_native = Uuid::new_v4().to_string();
            let replacement = Command::new("/usr/bin/tmux")
                .args([
                    "-L",
                    socket,
                    "new-window",
                    "-d",
                    "-P",
                    "-F",
                    "#{window_id}\t#{pane_id}",
                    "-t",
                    &session_name,
                    "-c",
                ])
                .arg(&other)
                .arg(bin.join("claude"))
                .args(["--resume", &other_native])
                .output()
                .unwrap();
            assert!(replacement.status.success());
            let replacement = String::from_utf8(replacement.stdout).unwrap();
            let (window, pane) = replacement.trim_end().split_once('\t').unwrap();
            assert_ne!(pane, original);
            assert!(
                Command::new("/usr/bin/tmux")
                    .args(["-L", socket, "select-window", "-t", window])
                    .status()
                    .unwrap()
                    .success()
            );
            // Match the send path's active-pane query, not Restart's first-pane locator.
            let selected = Command::new("/usr/bin/tmux")
                .args([
                    "-L",
                    socket,
                    "display-message",
                    "-p",
                    "-t",
                    &session_name,
                    "#{pane_id}",
                ])
                .output()
                .unwrap();
            assert!(selected.status.success());
            assert_eq!(String::from_utf8(selected.stdout).unwrap().trim_end(), pane);
            wait_for_file(&other.join(".parked-reader")).await;
            let agent: u32 = fs::read_to_string(other.join(".parked-reader"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            if close_recipient {
                assert!(
                    Command::new("/usr/bin/tmux")
                        .args(["-L", socket, "kill-pane", "-t", &original])
                        .status()
                        .unwrap()
                        .success()
                );
                let panes = Command::new("/usr/bin/tmux")
                    .args([
                        "-L",
                        socket,
                        "list-panes",
                        "-s",
                        "-t",
                        &session_name,
                        "-F",
                        "#{pane_id}",
                    ])
                    .output()
                    .unwrap();
                assert!(panes.status.success());
                assert_eq!(String::from_utf8(panes.stdout).unwrap().trim_end(), pane);
            }
            fs::remove_file(bin.join("paste-race-target")).unwrap();
            release_gate(&bin.join("paste-race-gate")).await;
            assert!(!drain.await.unwrap());
            let parked = SessionQueuedMessage::find_active(pool, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(parked.prompt, "keep queued");
            assert_eq!(
                parked.state,
                db::models::session_queued_message::QueuedMessageState::Queued
            );
            assert_eq!(
                parked.failure_reason.as_deref(),
                Some("CLI paste failed; queued for retry")
            );
            assert!(!other.join(".parked-input").exists());
            if close_recipient {
                local_deployment::pty::kill_cli_tmux_session(workspace, "test:recipient_closed")
                    .await;
                pty.close_session(client).await.unwrap();
                for pid in pids.into_iter().chain([agent]) {
                    wait_process_exit(pid).await;
                }
                continue;
            }
            assert!(
                Command::new("/usr/bin/tmux")
                    .args(["-L", socket, "kill-window", "-t", window])
                    .status()
                    .unwrap()
                    .success()
            );
            wait_process_exit(agent).await;
            assert!(matches!(
                SessionQueuedMessage::store(
                    pool,
                    session_id,
                    "keep queued",
                    Some(&executor_config),
                    QueuedMessageSource::Ui,
                    true
                )
                .await
                .unwrap(),
                db::models::session_queued_message::StoreQueuedMessageResult::Stored(_)
            ));

            // A shell in the selected window must not hide the unregistered helper.
            assert!(CliPaneBinding::release(pool, binding.id).await.unwrap());
            assert!(
                Command::new("tmux")
                    .args(["-L", socket, "new-window", "-t", &session_name, "/bin/sh"])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                !deployment
                    .cli_collab()
                    .drain_session_in_fixture(binding.session_id)
                    .await
                    .unwrap()
            );
            let row = SessionQueuedMessage::find_active(pool, binding.session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.prompt, "keep queued");
            assert!(row.failure_reason.is_none());
        }
        local_deployment::pty::kill_cli_tmux_session(workspace, "test:queued_resume").await;
        pty.close_session(client).await.unwrap();
        for pid in pids {
            wait_process_exit(pid).await;
        }
    }

    #[cfg(debug_assertions)]
    {
        use db::models::session_queued_message::QueuedMessageState;

        let (workspace, cwd, native) = resume_workspace(pool, root, "queued-no-waiter", dirs).await;
        let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
            .await
            .unwrap()
            .unwrap();
        let session_name = cli_tmux_session_name(workspace);
        assert!(
            Command::new("tmux")
                .args(["-L", socket, "new-session", "-d", "-s", &session_name, "-c"])
                .arg(cwd)
                .arg("/bin/sh")
                .status()
                .unwrap()
                .success()
        );
        let finish = || {
            deployment.cli_collab().on_executor_finished(
                binding.session_id,
                db::models::execution_process::ExecutionProcessStatus::Completed,
                true,
            )
        };
        assert!(!finish().await.unwrap());
        let signal = cli_resume_ready_file_path(workspace);
        assert!(
            !signal.exists(),
            "an ordinary shell must not receive a resume signal"
        );

        let receipts = signal.with_extension(format!("ready.{}", binding.id));
        fs::create_dir_all(&receipts).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
        fs::File::create(receipts.join("gate"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let timestamp = old.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        fs::write(
            &signal,
            format!("{timestamp} {native} {} {}\n", binding.id, Uuid::new_v4()),
        )
        .unwrap();
        let config =
            serde_json::to_string(&ExecutorConfig::new(BaseCodingAgent::ClaudeCode)).unwrap();
        SessionQueuedMessage::store(
            pool,
            binding.session_id,
            "park expired",
            Some(&config),
            QueuedMessageSource::Ui,
            false,
        )
        .await
        .unwrap();
        assert!(
            !deployment
                .cli_collab()
                .drain_session_in_fixture(binding.session_id)
                .await
                .unwrap()
        );
        let parked = SessionQueuedMessage::find_active(pool, binding.session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(parked.state, QueuedMessageState::Queued);
        assert_eq!(parked.prompt, "park expired");
        assert_eq!(
            parked.failure_reason.as_deref(),
            Some(
                "The waiting pane did not consume the Claude resume signal. Use Restart to retry."
            )
        );
        assert!(receipts.join("expired").exists());
        assert!(!receipts.join("consumed").exists());
        local_deployment::pty::kill_cli_tmux_session(workspace, "test:queued_expired").await;
    }
}

struct DetachedGrandchild(PathBuf);

impl DetachedGrandchild {
    fn live_pid(&self) -> Option<u32> {
        let pid = fs::read_to_string(&self.0)
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()?;
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields = stat
            .rsplit_once(')')?
            .1
            .split_whitespace()
            .collect::<Vec<_>>();
        let environment = fs::read(format!("/proc/{pid}/environ")).ok()?;
        let config = format!(
            "CLAUDE_CONFIG_DIR={}",
            std::env::var("CLAUDE_CONFIG_DIR").ok()?
        );
        (fields.first() != Some(&"Z")
            && fields.get(3)?.parse::<u32>().ok()? == pid
            && environment
                .split(|byte| *byte == 0)
                .any(|var| var == config.as_bytes()))
        .then_some(pid)
    }
}

impl Drop for DetachedGrandchild {
    fn drop(&mut self) {
        if let Some(pid) = self.live_pid() {
            let _ = Command::new("/bin/kill")
                .args(["-TERM", &pid.to_string()])
                .status();
        }
    }
}

struct HelperChild(std::process::Child, Option<String>);

fn group_identity(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    (fields.get(2)?.parse::<u32>().ok()? == pid).then(|| fields[19].to_owned())
}

impl HelperChild {
    fn spawn(command: &mut Command) -> Self {
        let child = command.spawn().unwrap();
        let identity = group_identity(child.id());
        Self(child, identity)
    }
}

impl HelperChild {
    fn clean_group(&mut self) {
        // The direct child stays unreaped until after both signals, which pins its group ID.
        if let Some(identity) = self.1.take() {
            let pid = self.0.id();
            let group = format!("-{pid}");
            let signal = |flag| {
                if group_identity(pid).as_ref() == Some(&identity) {
                    let _ = Command::new("/bin/kill")
                        .args([flag, "--", &group])
                        .status();
                }
            };
            signal("-TERM");
            std::thread::sleep(std::time::Duration::from_secs(2));
            signal("-KILL");
        }
    }
}

impl Drop for HelperChild {
    fn drop(&mut self) {
        self.clean_group();
        let _ = self.0.wait();
    }
}

fn helper(
    data: &Path,
    cwd: &Path,
    native: &str,
    reservation: &WorkspaceSpawnReservation,
) -> (Command, tempfile::TempDir) {
    helper_with_pane(data, cwd, native, reservation, "--diagnostic", "")
}

fn helper_with_pane(
    data: &Path,
    cwd: &Path,
    native: &str,
    reservation: &WorkspaceSpawnReservation,
    socket: &str,
    pane: &str,
) -> (Command, tempfile::TempDir) {
    use std::os::unix::process::CommandExt;
    let attempt = tempfile::tempdir_in(data).unwrap();
    fs::File::create_new(attempt.path().join("gate")).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_server"));
    command
        .arg("claude-resume")
        .arg(data.join("db.v2.sqlite"))
        .arg(native)
        .arg(attempt.path().join("result"))
        .arg(data.join("../bin/real-zstd"))
        .arg(reservation.workspace_id.to_string())
        .arg(&reservation.fence)
        .arg(socket)
        .arg(pane)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .process_group(0);
    (command, attempt)
}

async fn helper_status(child: &mut HelperChild) -> ExitStatus {
    let stat = format!("/proc/{}/stat", child.0.id());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let line = fs::read_to_string(&stat).unwrap();
            if line.rsplit_once(')').unwrap().1.split_whitespace().next() == Some("Z") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    child.clean_group();
    child.0.wait().unwrap()
}

async fn resume_signals_keep_lock_and_reach_claude(
    data: &Path,
    bin: &Path,
    cwd: &Path,
    config: &Path,
    reservation: &WorkspaceSpawnReservation,
    pool: &sqlx::SqlitePool,
) {
    use std::os::unix::fs::MetadataExt;

    use utils::claude_transcript_restore::{ConversationLock, RestoreError};
    let native = Uuid::new_v4().to_string();
    let transcript = archive_fixture(config, &native, false);
    fs::write(bin.join("claude.test-signals"), "").unwrap();
    let (mut command, _attempt) = helper(data, cwd, &native, reservation);
    let mut child = HelperChild::spawn(&mut command);
    let pid = child.0.id();
    let uid = fs::metadata(config).unwrap().uid();
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let lock = || ConversationLock::acquire(&home, Some(config), cwd, &native, uid);
    let stat_path = format!("/proc/{pid}/stat");
    let identity = || {
        let stat = fs::read_to_string(&stat_path).unwrap();
        let fields = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .collect::<Vec<_>>();
        assert_eq!(fields[2], pid.to_string());
        fields[19].to_owned()
    };
    let start_identity = identity();
    // Fake Claude installs its trap before the restored transcript can reach its arguments file.
    let trap_ready = bin.join("claude.signal-ready");
    wait_for_file(&trap_ready).await;
    assert!(transcript.exists());
    assert_eq!(identity(), start_identity);
    assert!(
        Command::new("/bin/kill")
            .args(["-INT", "--", &format!("-{pid}")])
            .status()
            .unwrap()
            .success()
    );
    wait_for_file(&bin.join("claude.int")).await;
    assert!(
        matches!(lock(), Err(RestoreError::Busy { holder_pids }) if holder_pids.contains(&pid))
    );
    assert_eq!(identity(), start_identity);
    assert!(
        Command::new("/bin/kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(helper_status(&mut child).await.code(), Some(42));
    assert!(bin.join("claude.term").exists());
    assert!(lock().is_ok());

    // A lone recovery file produces a real restore warning on stderr.
    let orphan = transcript.with_extension("jsonl.zst.meta");
    fs::write(&orphan, "orphan").unwrap();
    fs::set_permissions(&orphan, fs::Permissions::from_mode(0o600)).unwrap();
    let reservation = WorkspaceSpawnReservation::acquire(
        pool,
        reservation.workspace_id,
        SpawnReservationHolder::Cli,
    )
    .await
    .unwrap()
    .unwrap();
    let (mut command, _attempt) = helper(data, cwd, &native, &reservation);
    let log = tempfile::tempfile_in(data).unwrap();
    let mut reader = log.try_clone().unwrap();
    let mut child = HelperChild::spawn(command.env("BC_TEST_EXIT_IMMEDIATELY", "1").stderr(log));
    assert_eq!(helper_status(&mut child).await.code(), Some(0));
    use std::io::{Read, Seek};
    reader.rewind().unwrap();
    let mut output = String::new();
    reader.read_to_string(&mut output).unwrap();
    assert!(output.contains("lone transcript recovery file beside the transcript"));
    assert_eq!(fs::read(&orphan).unwrap(), b"orphan");
}

async fn helper_refuses_missing_pane(
    data: &Path,
    cwd: &Path,
    config: &Path,
    pool: &sqlx::SqlitePool,
    workspace: Uuid,
) {
    let native = Uuid::new_v4().to_string();
    let transcript = archive_fixture(config, &native, false);
    let reservation =
        WorkspaceSpawnReservation::acquire(pool, workspace, SpawnReservationHolder::Cli)
            .await
            .unwrap()
            .unwrap();
    let starts_path = data.join("../bin/claude.starts");
    let starts = fs::read(&starts_path).unwrap();
    let socket = format!("bc-missing-{}", Uuid::new_v4().simple());
    let (mut command, attempt) = helper_with_pane(data, cwd, &native, &reservation, &socket, "%1");
    let mut child = HelperChild::spawn(
        command
            .env("BC_TEST_EXIT_IMMEDIATELY", "1")
            .stderr(Stdio::null()),
    );
    assert_eq!(helper_status(&mut child).await.code(), Some(125));
    assert_eq!(
        fs::read(starts_path).unwrap(),
        starts,
        "Claude started outside the pane"
    );
    assert!(
        !transcript.exists(),
        "Restored a transcript outside the pane"
    );
    let error = fs::read_to_string(attempt.path().join("blocked")).unwrap();
    assert!(
        error.contains("could not verify the Claude helper pane"),
        "{error}"
    );
    assert!(
        WorkspaceSpawnReservation::find(pool, workspace)
            .await
            .unwrap()
            .is_none()
    );
}

async fn expired_helper_exits_125(
    data: &Path,
    cwd: &Path,
    config: &Path,
    pool: &sqlx::SqlitePool,
    workspace: Uuid,
) {
    let native = Uuid::new_v4().to_string();
    archive_fixture(config, &native, false);
    let reservation = WorkspaceSpawnReservation::acquire_at(
        pool,
        workspace,
        SpawnReservationHolder::Cli,
        chrono::Utc::now() - chrono::Duration::seconds(16),
        WorkspaceSpawnReservation::DEFAULT_TTL,
    )
    .await
    .unwrap()
    .unwrap();
    let starts = fs::read(data.join("../bin/claude.starts")).unwrap();
    let (mut command, attempt) = helper(data, cwd, &native, &reservation);
    let mut child = HelperChild::spawn(command.stderr(Stdio::null()));
    assert_eq!(helper_status(&mut child).await.code(), Some(125));
    let error = fs::read_to_string(attempt.path().join("blocked")).unwrap();
    assert!(
        error.contains("CLI writer reservation expired or changed owner"),
        "{error}"
    );
    assert_eq!(fs::read(data.join("../bin/claude.starts")).unwrap(), starts);
    assert!(
        WorkspaceSpawnReservation::find(pool, workspace)
            .await
            .unwrap()
            .is_none()
    );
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

async fn earlier_build_helper_resumes_or_parks(
    app: &axum::Router,
    deployment: &LocalDeployment,
    socket: &str,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    use std::os::unix::fs::MetadataExt;

    use local_deployment::pty::cli_tmux_session_name;

    let pool = &deployment.db().pool;
    let (workspace, cwd, native) = resume_workspace(pool, root, "old-helper", dirs).await;
    let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
        .await
        .unwrap()
        .unwrap();
    CliPaneBinding::release(pool, binding.id).await.unwrap();
    let reservation =
        WorkspaceSpawnReservation::acquire(pool, workspace, SpawnReservationHolder::Cli)
            .await
            .unwrap()
            .unwrap();
    let data = root.join("data");
    let attempt = tempfile::tempdir_in(&data).unwrap();
    fs::File::create_new(attempt.path().join("gate")).unwrap();
    let server = env!("CARGO_BIN_EXE_server");
    let old_helper = attempt.path().join("old-server");
    fs::copy(server, &old_helper).unwrap();
    archive_fixture(&root.join("claude config"), &native, false);
    fs::write(cwd.join(".read-parked-prompt"), "").unwrap();
    let launch = Command::new("tmux")
        .args([
            "-L",
            socket,
            "new-session",
            "-d",
            "-s",
            &cli_tmux_session_name(workspace),
            "-c",
        ])
        .arg(&cwd)
        .args(["/bin/sh", "-c", r#"exec "$@" "$TMUX_PANE""#, "sh"])
        .arg(&old_helper)
        .arg("claude-resume")
        .arg(data.join("db.v2.sqlite"))
        .arg(&native)
        .arg(attempt.path().join("result"))
        .args([
            data.join("../bin/real-zstd").to_str().unwrap(),
            &workspace.to_string(),
            &reservation.fence,
            socket,
        ])
        .output()
        .unwrap();
    assert!(
        launch.status.success(),
        "{}",
        String::from_utf8_lossy(&launch.stderr)
    );
    let confirmed = attempt.path().join("confirmed");
    wait_for_file(&confirmed).await;
    let helper_pid: u32 = fs::read_to_string(confirmed)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let identity = |info: fs::Metadata| (info.dev(), info.ino());
    let live = identity(fs::metadata(format!("/proc/{helper_pid}/exe")).unwrap());
    assert_eq!(live, identity(fs::metadata(&old_helper).unwrap()));
    assert_ne!(live, identity(fs::metadata(server).unwrap()));

    // The exact argv, pane, start time and pinned Claude confirm an earlier build's helper.
    let prompt = "delivered to the earlier build's Claude";
    Session::set_pending_cli_prompt(pool, binding.session_id, prompt)
        .await
        .unwrap();
    let response = launch_request(app, workspace).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(body["data"]["launched"], false);
    let recovered = CliPaneBinding::find_active_for_workspace(pool, workspace)
        .await
        .unwrap()
        .expect("Reattach must accept the earlier build's confirmed pane");
    assert_eq!(recovered.session_id, binding.session_id);
    assert_eq!(
        recovered.claude_session_id.as_deref(),
        Some(native.as_str())
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while Session::peek_pending_cli_prompt(pool, binding.session_id)
            .await
            .unwrap()
            .is_some()
            || !fs::read_to_string(cwd.join(".parked-input"))
                .is_ok_and(|input| input.contains(prompt))
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("The parked prompt must reach the earlier build's Claude");
    #[cfg(debug_assertions)]
    {
        use db::models::session_queued_message::{
            QueuedMessageSource, QueuedMessageState, SessionQueuedMessage,
        };
        use executors::{executors::BaseCodingAgent, profile::ExecutorConfig};

        // The earlier build's helper cannot prove Claude for another conversation.
        let other = Uuid::new_v4().to_string();
        db::models::claude_session_link::ClaudeSessionLink::assign_manual(
            pool,
            &other,
            binding.session_id,
            cwd.to_str().unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
        let queued = "parked behind the earlier build's helper";
        let config =
            serde_json::to_string(&ExecutorConfig::new(BaseCodingAgent::ClaudeCode)).unwrap();
        SessionQueuedMessage::store(
            pool,
            binding.session_id,
            queued,
            Some(&config),
            QueuedMessageSource::Ui,
            false,
        )
        .await
        .unwrap();
        assert!(
            !deployment
                .cli_collab()
                .drain_session_in_fixture(binding.session_id)
                .await
                .unwrap()
        );
        let row = SessionQueuedMessage::find_active(pool, binding.session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.prompt, queued);
        assert_eq!(row.state, QueuedMessageState::Queued);
        assert_eq!(
            row.failure_reason.as_deref(),
            Some(services::services::cli_collab::EARLIER_BUILD_RESUME_REASON)
        );
        assert!(
            !fs::read_to_string(cwd.join(".parked-input"))
                .unwrap()
                .contains(queued)
        );
    }
    let (_, children) = local_deployment::pty::cli_pane_agent_processes(workspace, &["claude"])
        .await
        .unwrap();
    assert!(!children.is_empty());
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:old-helper").await;
    for pid in children
        .into_iter()
        .map(|child| child.pid)
        .chain([helper_pid])
    {
        wait_process_exit(pid).await;
    }
}

async fn codex_registration_failure_closes_pane(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    let workspace = Workspace::create(
        pool,
        &CreateWorkspace {
            branch: "codex-registration-error".into(),
            name: None,
        },
        dirs.allocate(),
    )
    .await
    .unwrap();
    Workspace::update_container_ref(pool, workspace.id, root.to_str().unwrap())
        .await
        .unwrap();
    Session::create(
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
    sqlx::query(&format!("CREATE TRIGGER fixture_codex_binding_error BEFORE INSERT ON cli_pane_bindings WHEN new.workspace_id = X'{}' BEGIN SELECT RAISE(FAIL, 'fixture Codex binding error'); END", workspace.id.simple())).execute(pool).await.unwrap();
    let response = launch_request(app, workspace.id).await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("fixture Codex binding error"));
    sqlx::query("DROP TRIGGER fixture_codex_binding_error")
        .execute(pool)
        .await
        .unwrap();
    assert!(
        !local_deployment::pty::cli_tmux_session_exists_checked(workspace.id)
            .await
            .unwrap(),
        "Codex pane survived registration failure"
    );
}

async fn attach_race_cannot_create_pane(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    socket: &str,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    let (workspace, _, _) = resume_workspace(pool, root, "attach-race", dirs).await;
    let bin = root.join("bin");
    let target = local_deployment::pty::cli_tmux_session_name(workspace);
    fs::write(bin.join("race-target"), &target).unwrap();
    fifo(&bin.join("race-gate"));
    let starts = fs::read(bin.join("claude.starts")).unwrap();
    let (release, connection) = delay_existing_attach(app.clone(), workspace, Uuid::new_v4()).await;
    release.send(()).unwrap();
    let _connection = connection.await.unwrap();
    wait_for_file(&bin.join("race-second-probe")).await;
    assert!(
        Command::new("/usr/bin/tmux")
            .args(["-L", socket, "kill-session", "-t", &format!("={target}")])
            .status()
            .unwrap()
            .success()
    );
    release_gate(&bin.join("race-gate")).await;
    // The upgrade connection used above is closed after the headers. The
    // lifecycle lock is released only after the attach attempt returns.
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/api/workspaces/{workspace}/cli/agent-status"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(body["data"]["session_present"], false);
    assert_eq!(fs::read(bin.join("claude.starts")).unwrap(), starts);
}

async fn discarded_guarded_bootstrap_releases_fence(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    let (workspace, _, _) = resume_workspace(pool, root, "discarded-bootstrap", dirs).await;
    let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
        .await
        .unwrap()
        .unwrap();
    let prompt = "parked while another pane appears";
    Session::set_pending_cli_prompt(pool, binding.session_id, prompt)
        .await
        .unwrap();
    let attempts = || {
        fs::read_dir(root.join("data"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().starts_with("claude-resume-"))
            .collect::<std::collections::HashSet<_>>()
    };
    let before = attempts();
    let marker = root.join("bin/create-race");
    fs::write(
        &marker,
        local_deployment::pty::cli_tmux_session_name(workspace),
    )
    .unwrap();
    let response = launch_request(app, workspace).await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    assert!(
        String::from_utf8_lossy(&body).contains("A CLI session appeared before the guarded launch")
    );
    fs::remove_file(marker).unwrap();
    assert_eq!(
        attempts(),
        before,
        "the discarded attempt must not retain receipts"
    );
    assert!(
        WorkspaceSpawnReservation::find(pool, workspace)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        Session::peek_pending_cli_prompt(pool, binding.session_id)
            .await
            .unwrap()
            .as_deref(),
        Some(prompt)
    );
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:discarded_bootstrap").await;
}

async fn interrupted_restart_keeps_helper_fence(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
    name: &str,
    mode: &str,
) {
    let (workspace, cwd, native) = resume_workspace(pool, root, name, dirs).await;
    archive_fixture(&root.join("claude config"), &native, false);
    let gate = cwd.join(".restore-gate");
    fifo(&gate);
    fs::write(cwd.join(".interrupt-respawn"), mode).unwrap();
    assert!(
        Command::new("tmux")
            .args([
                "-L",
                &std::env::var("BC_CLI_TMUX_SOCKET").unwrap(),
                "new-session",
                "-d",
                "-s",
                &local_deployment::pty::cli_tmux_session_name(workspace),
                "/bin/sleep 60"
            ])
            .status()
            .unwrap()
            .success()
    );
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("/api/workspaces/{workspace}/cli/restart"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    wait_for_file(&cwd.join(".restore-ready")).await;
    let bootstrap = fs::read_to_string(cwd.join(".interrupted-bootstrap")).unwrap();
    let fence = WorkspaceSpawnReservation::find(pool, workspace)
        .await
        .unwrap()
        .unwrap();
    assert!(bootstrap.contains(&fence.fence));
    assert!(
        fs::read_dir(root.join("data")).unwrap().flatten().any(|e| e
            .path()
            .join("issued")
            .is_file()
            && bootstrap.contains(&format!("{}/result", e.path().display())))
    );
    let helper: u32 = fs::read_to_string(cwd.join(".restore-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_server_decoder(helper, root);
    release_gate(&gate).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while WorkspaceSpawnReservation::find(pool, workspace)
            .await
            .unwrap()
            .is_some()
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_guarded_child(workspace, &native).await;
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:interrupted_restart").await;
}

async fn concurrent_launches_start_one_helper(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    let (workspace, cwd, native) = resume_workspace(pool, root, "double-launch", dirs).await;
    archive_fixture(&root.join("claude config"), &native, false);
    let gate = cwd.join(".restore-gate");
    fifo(&gate);
    let first = launch_request(app, workspace);
    let second = launch_request(app, workspace);
    wait_for_file(&cwd.join(".restore-ready")).await;
    // Give a second helper time to appear while the first one restores.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(workspace_helpers(workspace), 1);
    release_gate(&gate).await;
    let mut launched = 0;
    for request in [first, second] {
        let response = request.await.unwrap();
        if response.status() == StatusCode::OK {
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap())
                    .unwrap();
            launched += usize::from(body["data"]["launched"] == true);
        } else {
            assert_eq!(response.status(), StatusCode::CONFLICT);
        }
    }
    assert_eq!(launched, 1);
    assert_eq!(workspace_helpers(workspace), 1);
    assert_guarded_child(workspace, &native).await;
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:double_launch").await;
}

/// Live resume helpers for a workspace. A zombie has an empty command line and no lock.
fn workspace_helpers(workspace: Uuid) -> usize {
    let workspace = workspace.to_string();
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter(|entry| {
            fs::read(entry.path().join("cmdline")).is_ok_and(|argv| {
                let argv = argv.split(|byte| *byte == 0).collect::<Vec<_>>();
                argv.get(1) == Some(&&b"claude-resume"[..])
                    && argv.get(6) == Some(&workspace.as_bytes())
            })
        })
        .count()
}

async fn plain_pane_resume_skips_decoder_lookup(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    let (workspace, cwd, native) = resume_workspace(pool, root, "plain-decoder", dirs).await;
    let projects = root.join("claude config/projects/pane");
    fs::create_dir_all(&projects).unwrap();
    let transcript = projects.join(format!("{native}.jsonl"));
    fs::write(&transcript, b"fixture transcript\n").unwrap();
    fs::set_permissions(&transcript, fs::Permissions::from_mode(0o600)).unwrap();
    fs::create_dir(cwd.join("path")).unwrap();
    for program in ["claude", "tmux"] {
        symlink(
            root.join("bin").join(program),
            cwd.join("path").join(program),
        )
        .unwrap();
    }
    symlink("/bin/mv", cwd.join("path/mv")).unwrap();
    symlink("/bin/cat", cwd.join("path/cat")).unwrap();
    write_executable(
        &cwd.join("shell-observer"),
        "#!/bin/sh\nif [ \"${1:-}\" = -c ]; then : > .decoder-lookup; fi\nexec /bin/sh \"$@\"\n",
    );
    fs::write(cwd.join(".plain-resume"), b"").unwrap();
    let response = launch_request(app, workspace).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!cwd.join(".decoder-lookup").exists());
    assert_guarded_child(workspace, &native).await;
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:plain_decoder").await;
}

/// The helper decodes with the server's absolute `zstd`, here the fixture wrapper.
fn assert_server_decoder(helper: u32, root: &Path) {
    let argv = fs::read(format!("/proc/{helper}/cmdline")).unwrap();
    let decoder = root.join("bin/zstd");
    assert_eq!(
        argv.split(|byte| *byte == 0).nth(5),
        Some(decoder.as_os_str().as_encoded_bytes())
    );
}

/// A different `zstd` first on the pane PATH must not decode the archive.
async fn pane_path_cannot_choose_the_decoder(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    let (workspace, cwd, native) = resume_workspace(pool, root, "pane-decoder", dirs).await;
    let transcript = archive_fixture(&root.join("claude config"), &native, false);
    fs::create_dir(cwd.join("path")).unwrap();
    for program in ["claude", "tmux"] {
        symlink(
            root.join("bin").join(program),
            cwd.join("path").join(program),
        )
        .unwrap();
    }
    symlink("/bin/mv", cwd.join("path/mv")).unwrap();
    symlink("/bin/cat", cwd.join("path/cat")).unwrap();
    let pane_decoder = cwd.join(".pane-decoder");
    write_executable(
        &cwd.join("path/zstd"),
        &format!("#!/bin/sh\n: > '{}'\nexit 1\n", pane_decoder.display()),
    );
    write_executable(
        &cwd.join("shell-observer"),
        "#!/bin/sh\nexec /bin/sh \"$@\"\n",
    );
    fs::write(cwd.join(".plain-resume"), b"").unwrap();
    let response = launch_request(app, workspace).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(!pane_decoder.exists(), "the pane PATH chose the decoder");
    assert_eq!(fs::read(&transcript).unwrap(), b"fixture transcript\n");
    assert_guarded_child(workspace, &native).await;
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:pane_decoder").await;
}

async fn restore_wait_applies_latest_pty_size_without_early_input(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
    socket: &str,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let (workspace, cwd, native) = resume_workspace(pool, root, "restore-frames", dirs).await;
    archive_fixture(&root.join("claude config"), &native, false);
    let gate = cwd.join(".restore-gate");
    fifo(&gate);
    fs::write(cwd.join(".read-parked-prompt"), b"").unwrap();
    let (address, task) = listen_for_terminal(app.clone()).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{address}/api/terminal/ws?workspace_id={workspace}&mode=cli"
    ))
    .await
    .unwrap();
    wait_for_file(&cwd.join(".restore-ready")).await;
    for frame in [
        r#"{"type":"resize","cols":81,"rows":25}"#,
        r#"{"type":"input","data":"ZWFybHkK"}"#,
        r#"{"type":"resize","cols":101,"rows":31}"#,
    ] {
        ws.send(Message::Text(frame.into())).await.unwrap();
    }
    ws.send(Message::Ping(vec![1].into())).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !matches!(ws.next().await.unwrap().unwrap(), Message::Pong(_)) {}
    })
    .await
    .unwrap();
    release_gate(&gate).await;
    wait_for_file(&cwd.join(".parked-reader")).await;
    let name = local_deployment::pty::cli_tmux_session_name(workspace);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let output = Command::new("tmux")
                .args([
                    "-L",
                    socket,
                    "list-clients",
                    "-t",
                    &name,
                    "-F",
                    "#{client_width} #{client_height}",
                ])
                .output()
                .unwrap();
            if output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line == "101 31")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the PTY must receive the latest resize after confirmation");
    ws.send(Message::Text(
        r#"{"type":"input","data":"bGF0ZXIK"}"#.into(),
    ))
    .await
    .unwrap();
    let input = cwd.join(".parked-input");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !fs::read_to_string(&input).is_ok_and(|s| s.contains("later\n")) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(input).unwrap(), "later\n");
    drop(ws);
    task.abort();
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:restore_frames").await;
}

async fn guarded_parked_prompt_uses_confirmed_pane(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
    socket: &str,
) {
    use local_deployment::pty::{CliPromptDelivery, cli_tmux_session_name};

    for replace in [false, true] {
        let name = if replace {
            "parked-replace"
        } else {
            "parked-focus"
        };
        let (workspace, cwd, native) = resume_workspace(pool, root, name, dirs).await;
        archive_fixture(&root.join("claude config"), &native, false);
        fs::write(cwd.join(".read-parked-prompt"), b"").unwrap();
        let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
            .await
            .unwrap()
            .unwrap();
        let prompt = "deliver to the guarded pane";
        Session::set_pending_cli_prompt(pool, binding.session_id, prompt)
            .await
            .unwrap();
        let bin = root.join("bin");
        fs::create_dir(cwd.join("other")).unwrap();
        fs::write(cwd.join("other/.read-parked-prompt"), b"").unwrap();
        fs::write(
            bin.join("parked-race"),
            format!(
                "{}\n{}\n{}\n{}\n",
                cli_tmux_session_name(workspace),
                u8::from(replace),
                std::process::id(),
                cwd.display()
            ),
        )
        .unwrap();
        let response = launch_request(app, workspace).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _claim = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(claim) = CliPromptDelivery::try_claim(workspace) {
                    break claim;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(!bin.join("parked-race").exists());
        wait_for_file(&cwd.join("other/.parked-reader")).await;
        if !replace {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while !fs::read_to_string(cwd.join(".parked-input"))
                    .is_ok_and(|text| text.contains(prompt))
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the confirmed pane must read the parked prompt");
        }
        let other = fs::read_to_string(cwd.join("other-pane")).unwrap();
        assert!(
            Command::new("/usr/bin/tmux")
                .args([
                    "-L",
                    socket,
                    "send-keys",
                    "-t",
                    other.trim(),
                    "fixture-barrier",
                    "Enter"
                ])
                .status()
                .unwrap()
                .success()
        );
        let other_input = cwd.join("other/.parked-input");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !fs::read_to_string(&other_input)
                .is_ok_and(|text| text.contains("fixture-barrier\n"))
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            fs::read_to_string(other_input).unwrap(),
            "fixture-barrier\n"
        );
        let parked = Session::peek_pending_cli_prompt(pool, binding.session_id)
            .await
            .unwrap();
        if replace {
            assert_eq!(parked.as_deref(), Some(prompt));
            assert!(!cwd.join(".parked-input").exists());
        } else {
            assert_eq!(parked, None);
            assert!(
                fs::read_to_string(cwd.join(".parked-input"))
                    .unwrap()
                    .contains(prompt)
            );
        }
        assert!(
            Command::new("/usr/bin/tmux")
                .args([
                    "-L",
                    socket,
                    "kill-session",
                    "-t",
                    &cli_tmux_session_name(workspace)
                ])
                .status()
                .unwrap()
                .success()
        );
    }
}

async fn rejected_restart_releases_fence_and_receipts(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
    socket: &str,
) {
    use local_deployment::pty::cli_tmux_session_name;

    let (workspace, cwd, _) = resume_workspace(pool, root, "reject-restart", dirs).await;
    let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
        .await
        .unwrap()
        .unwrap();
    let prompt = "keep this parked after respawn rejection";
    Session::set_pending_cli_prompt(pool, binding.session_id, prompt)
        .await
        .unwrap();
    let name = cli_tmux_session_name(workspace);
    assert!(
        Command::new("/usr/bin/tmux")
            .args([
                "-L",
                socket,
                "new-session",
                "-d",
                "-s",
                &name,
                "/bin/sleep 60"
            ])
            .status()
            .unwrap()
            .success()
    );
    let gate = cwd.join(".reject-respawn");
    fifo(&gate);
    let app = app.clone();
    let restart = tokio::spawn(async move {
        app.oneshot(
            Request::post(format!("/api/workspaces/{workspace}/cli/restart"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    });
    wait_for_file(&cwd.join(".reject-ready")).await;
    let bootstrap = fs::read_to_string(cwd.join(".rejected-bootstrap")).unwrap();
    let fence = WorkspaceSpawnReservation::find(pool, workspace)
        .await
        .unwrap()
        .unwrap();
    assert!(bootstrap.contains(&fence.fence));
    let attempt = fs::read_dir(root.join("data"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.is_dir()
                && bootstrap.contains(&format!("{}/result", path.display()))
                && path.join("issued").is_file()
        })
        .unwrap();
    release_gate(&gate).await;
    let response = restart.await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("fixture rejected respawn before forwarding"));
    assert!(!attempt.exists());
    assert!(
        WorkspaceSpawnReservation::find(pool, workspace)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        Session::peek_pending_cli_prompt(pool, binding.session_id)
            .await
            .unwrap()
            .as_deref(),
        Some(prompt)
    );
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:reject_restart").await;
}

async fn restart_refuses_claude_in_another_pane(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
    socket: &str,
) {
    use local_deployment::pty::cli_tmux_session_name;

    let (workspace, cwd, _) = resume_workspace(pool, root, "other-pane-restart", dirs).await;
    let name = cli_tmux_session_name(workspace);
    // The replaced pane holds no Claude. A second pane runs a process named claude.
    assert!(
        Command::new("/usr/bin/tmux")
            .args([
                "-L",
                socket,
                "new-session",
                "-d",
                "-s",
                &name,
                "/bin/sleep 60"
            ])
            .status()
            .unwrap()
            .success()
    );
    let claude = cwd.join("claude");
    std::os::unix::fs::symlink("/bin/sleep", &claude).unwrap();
    let split = Command::new("/usr/bin/tmux")
        .args([
            "-L",
            socket,
            "split-window",
            "-d",
            "-P",
            "-F",
            "#{pane_pid}",
            "-t",
            &name,
        ])
        .arg(format!("exec '{}' 60", claude.display()))
        .output()
        .unwrap();
    assert!(
        split.status.success(),
        "{}",
        String::from_utf8_lossy(&split.stderr)
    );
    let other: u32 = String::from_utf8(split.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while fs::read_to_string(format!("/proc/{other}/comm"))
            .ok()
            .as_deref()
            != Some("claude\n")
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the second pane must run claude");
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("/api/workspaces/{workspace}/cli/restart"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("already running"));
    assert!(fs::read_to_string(format!("/proc/{other}/comm")).is_ok_and(|comm| comm == "claude\n"));
    assert!(
        WorkspaceSpawnReservation::find(pool, workspace)
            .await
            .unwrap()
            .is_none()
    );
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:other_pane_restart").await;
}

async fn guarded_restore_rejects_wrong_processes(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    for mode in ["fork-launcher", "wrong-uuid", "wrong-parent", "lost-fence"] {
        let (workspace, cwd, native) = resume_workspace(pool, root, mode, dirs).await;
        let config = root.join("claude config");
        let transcript = archive_fixture(&config, &native, false);
        let gate = cwd.join(".restore-gate");
        fifo(&gate);
        fs::write(cwd.join(format!(".{mode}")), &native).unwrap();
        let data = root.join("data");
        let before: std::collections::HashSet<_> = fs::read_dir(&data)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let starts = fs::read(root.join("bin/claude.starts")).unwrap();
        let mut request = launch_request(app, workspace);
        wait_for_file(&cwd.join(".restore-ready")).await;
        assert!(!request.is_finished());
        assert!(!transcript.exists());
        let receipts = if mode == "wrong-uuid" {
            let attempt = fs::read_dir(&data)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| !before.contains(path) && path.join("issued").is_file())
                .unwrap();
            // Keep the receipts from the helper's own cleanup. The route's drop still removes
            // them when `finished` already exists.
            symlink("fixture-missing/marker", attempt.join("abandoned")).unwrap();
            Some(attempt)
        } else {
            None
        };
        if mode == "fork-launcher" {
            let initial = WorkspaceSpawnReservation::find(pool, workspace)
                .await
                .unwrap()
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(16)).await;
            assert!(!request.is_finished());
            assert!(chrono::Utc::now() > initial.expires_at);
            assert!(
                WorkspaceSpawnReservation::acquire(
                    pool,
                    workspace,
                    SpawnReservationHolder::Executor
                )
                .await
                .unwrap()
                .is_none()
            );
        }
        if mode == "lost-fence" {
            sqlx::query("UPDATE workspace_spawn_reservations SET holder = 'executor', fence = 'fixture-executor' WHERE workspace_id = ?").bind(workspace).execute(pool).await.unwrap();
        }
        release_gate(&gate).await;
        if mode == "fork-launcher" {
            let response = (&mut request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap())
                    .unwrap();
            assert_eq!(body["data"]["launched"], true);
            wait_for_file(&cwd.join(".native-claude-started")).await;
        } else {
            let mut launcher_seen = None;
            if mode != "lost-fence" {
                wait_for_file(&cwd.join(".native-00000000-0000-4000-8000-000000000000.ready"))
                    .await;
                if mode == "wrong-uuid" {
                    launcher_seen = Some(tokio::time::Instant::now());
                }
                if mode == "wrong-parent" {
                    wait_for_file(&cwd.join(format!(".native-{native}.ready"))).await;
                }
                let (_, processes) =
                    local_deployment::pty::cli_pane_agent_processes(workspace, &["claude"])
                        .await
                        .unwrap();
                assert!(
                    processes
                        .iter()
                        .any(|process| process.argv.as_ref().is_some_and(|argv| argv
                            .last()
                            .is_some_and(|arg| arg == "00000000-0000-4000-8000-000000000000")))
                );
                if mode == "wrong-parent" {
                    assert!(processes.iter().any(|process| {
                        process
                            .argv
                            .as_ref()
                            .is_some_and(|argv| argv.last() == Some(&native))
                    }));
                }
                assert!(!request.is_finished());
            }
            let response = (&mut request).await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = to_bytes(response.into_body(), 16384).await.unwrap();
            let body = String::from_utf8_lossy(&body);
            if mode == "lost-fence" {
                assert!(
                    body.contains("CLI writer reservation expired or changed owner"),
                    "{body}"
                );
                assert_eq!(fs::read(root.join("bin/claude.starts")).unwrap(), starts);
                assert!(
                    WorkspaceSpawnReservation::release(pool, workspace, "fixture-executor")
                        .await
                        .unwrap()
                );
            } else if mode == "wrong-uuid" {
                // The server wait and the helper have independent deadlines.
                assert!(
                    body.contains("Claude resume pending")
                        || body.contains("confirmation deadline expired"),
                    "{body}"
                );
                wait_for_file(&cwd.join(".launcher-ready")).await;
                let launcher = fs::read_to_string(cwd.join(".launcher-ready")).unwrap();
                let native = fs::read_to_string(
                    cwd.join(".native-00000000-0000-4000-8000-000000000000.ready"),
                )
                .unwrap();
                // `.launcher-ready` holds the launcher and its parent, the helper.
                let mut pids = launcher.split_whitespace();
                let launcher = pids.next().unwrap();
                let helper = pids.next().unwrap();
                let native = native.trim();
                eprintln!(
                    "wrong-uuid: 409 body: {body}; launcher PID: {launcher}; helper PID: {helper}; native PID: {native}"
                );
                let receipts = receipts.as_ref().unwrap();
                let listing = || {
                    fs::read_dir(receipts).map(|entries| {
                        entries
                            .flatten()
                            .map(|entry| entry.file_name())
                            .collect::<Vec<_>>()
                    })
                };
                // Mirrors CLAUDE_CONFIRMATION_TIMEOUT in local-deployment/src/pty.rs.
                const CONFIRMATION_TIMEOUT: u64 = 30;
                // Mirrors RESUME_TERM_GRACE in local-deployment/src/pty.rs.
                const TERM_GRACE: u64 = 2;
                // Mirrors CONFIRMED_POLL_INTERVAL in local-deployment/src/pty.rs.
                // Allow one interval for persistence and one poll to observe it.
                const CONFIRMED_TICK: u64 = 1 + 1;
                // Also covers the SQLite commit between launcher spawn and the clock in pty.rs.
                const MARGIN: u64 = 15;
                let helper_deadline = launcher_seen.unwrap()
                    + std::time::Duration::from_secs(
                        CONFIRMATION_TIMEOUT + TERM_GRACE + CONFIRMED_TICK + MARGIN,
                    );
                tokio::time::timeout_at(helper_deadline, async {
                    while receipts.exists() && !receipts.join("finished").is_file() {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "wrong-uuid: helper did not publish its completion receipt; body: {body}; receipts: {:?}",
                        listing()
                    )
                });
                match listing() {
                    Ok(names) => eprintln!("wrong-uuid: receipts at completion: {names:?}"),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        eprintln!("wrong-uuid: receipt directory gone");
                    }
                    Err(error) => panic!("wrong-uuid: could not list receipts: {error}"),
                }
                for pid in [launcher, helper, native] {
                    wait_process_exit_for(
                        pid.parse().unwrap(),
                        helper_deadline.saturating_duration_since(tokio::time::Instant::now()),
                    )
                    .await;
                }
                let reason = "Claude resume blocked: Claude confirmation deadline expired. Use Restart to retry.";
                if receipts.exists() {
                    if receipts.join("confirmed").is_file() {
                        assert!(
                            !receipts.join("blocked").exists(),
                            "receipts: {:?}",
                            listing()
                        );
                    } else {
                        assert_eq!(
                            fs::read_to_string(receipts.join("blocked")).unwrap().trim(),
                            reason,
                            "receipts: {:?}",
                            listing()
                        );
                    }
                    fs::remove_dir_all(receipts).unwrap();
                } else {
                    // The route read `blocked` (or its own deadline ended), then removed the receipts.
                    assert!(
                        body.contains(reason) || body.contains("Claude resume pending"),
                        "{body}"
                    );
                }
                assert!(
                    WorkspaceSpawnReservation::find(pool, workspace)
                        .await
                        .unwrap()
                        .is_none()
                );
            } else {
                assert!(
                    body.contains("Claude resume pending")
                        || body.contains("confirmation deadline expired"),
                    "{body}"
                );
            }
        }
        assert_eq!(fs::read(transcript).unwrap(), b"fixture transcript\n");
        if mode == "wrong-uuid" {
            let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
                .await
                .unwrap()
                .unwrap();
            CliPaneBinding::release(pool, binding.id).await.unwrap();
            let prompt = "keep this prompt for the matching conversation";
            Session::set_pending_cli_prompt(pool, binding.session_id, prompt)
                .await
                .unwrap();
            let response = launch_request(app, workspace).await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = to_bytes(response.into_body(), 16384).await.unwrap();
            assert!(
                String::from_utf8_lossy(&body)
                    .contains("Claude resume has not confirmed an agent in the pane")
            );
            assert!(!cwd.join(".native-input").exists());
            assert_eq!(
                Session::peek_pending_cli_prompt(pool, binding.session_id)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(prompt)
            );
            assert!(
                CliPaneBinding::find_active_for_workspace(pool, workspace)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        local_deployment::pty::kill_cli_tmux_session(workspace, "test:guarded_restore").await;
    }
}

async fn fence_loss_and_renewal_cleanup(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    socket: &str,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    use futures_util::StreamExt;
    for mode in ["fence-attach", "fence-restart"] {
        let (workspace, cwd, native) = resume_workspace(pool, root, mode, dirs).await;
        archive_fixture(&root.join("claude config"), &native, false);
        let gate = cwd.join(".restore-gate");
        fifo(&gate);
        let starts_file = root.join("bin/claude.starts");
        let starts = fs::read(&starts_file).unwrap();
        let mut request = None;
        let mut ws = None;
        let mut listener = None;
        if mode == "fence-restart" {
            let name = local_deployment::pty::cli_tmux_session_name(workspace);
            assert!(
                Command::new("tmux")
                    .args(["-L", socket, "new-session", "-d", "-s", &name])
                    .status()
                    .unwrap()
                    .success()
            );
            let restart = || {
                Request::post(format!("/api/workspaces/{workspace}/cli/restart"))
                    .body(Body::empty())
                    .unwrap()
            };
            let executor = WorkspaceSpawnReservation::acquire(
                pool,
                workspace,
                SpawnReservationHolder::Executor,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                app.clone().oneshot(restart()).await.unwrap().status(),
                StatusCode::CONFLICT
            );
            assert_eq!(fs::read(&starts_file).unwrap(), starts);
            assert!(
                WorkspaceSpawnReservation::release(pool, workspace, &executor.fence)
                    .await
                    .unwrap()
            );
            let app = app.clone();
            let req = restart();
            request = Some(tokio::spawn(async move { app.oneshot(req).await.unwrap() }));
        } else {
            let (address, task) = listen_for_terminal(app.clone()).await;
            listener = Some(task);
            let url = format!("ws://{address}/api/terminal/ws?workspace_id={workspace}&mode=cli");
            ws = Some(tokio_tungstenite::connect_async(url).await.unwrap().0);
        }
        wait_for_file(&cwd.join(".restore-ready")).await;
        let helper_pid: u32 = fs::read_to_string(cwd.join(".restore-pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        {
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            sqlx::query("DELETE FROM workspace_spawn_reservations WHERE workspace_id = ?")
                .bind(workspace)
                .execute(&mut *tx)
                .await
                .unwrap();
            release_gate(&gate).await;
            tokio::time::timeout(std::time::Duration::from_secs(4), async {
                loop {
                    if fs::read_dir(root.join("data"))
                        .unwrap()
                        .flatten()
                        .any(|entry| {
                            entry
                                .file_name()
                                .to_string_lossy()
                                .starts_with("claude-resume-")
                                && entry.path().join("result").exists()
                        })
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(400), async {
                    while fs::read(&starts_file).unwrap() == starts {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .is_err(),
                "Claude started while the reservation write was in flight"
            );
            tx.commit().await.unwrap();
        }
        if let Some(request) = request {
            let response = tokio::time::timeout(std::time::Duration::from_secs(8), request)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap())
                    .unwrap();
            assert_eq!(body["error_data"]["type"], "ClaudeTranscriptRestore");
            assert!(body["message"].as_str().unwrap().starts_with(
                "Claude resume blocked: CLI writer reservation expired or changed owner"
            ));
        } else if let Some(mut ws) = ws {
            let error = tokio::time::timeout(std::time::Duration::from_secs(8), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let value: Value = serde_json::from_str(error.to_text().unwrap()).unwrap();
            assert_eq!(value["type"], "error");
            assert_eq!(value["error_data"]["type"], "ClaudeTranscriptRestore");
            assert!(value["message"].as_str().unwrap().starts_with(
                "Claude resume blocked: CLI writer reservation expired or changed owner"
            ));
        }
        wait_process_exit(helper_pid).await;
        assert_eq!(fs::read(&starts_file).unwrap(), starts);
        local_deployment::pty::kill_cli_tmux_session(workspace, "test:review_fence").await;
        if let Some(task) = listener {
            task.abort();
        }
    }
}

async fn adopted_native_exit_sets_helper_status(
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    let (workspace, cwd, native) = resume_workspace(pool, root, "native-adoption", dirs).await;
    fs::write(cwd.join(".fork-launcher"), b"").unwrap();
    fs::write(cwd.join(".adoption-test"), b"").unwrap();
    let gate = cwd.join(".release-launcher");
    fifo(&gate);
    let reservation =
        WorkspaceSpawnReservation::acquire(pool, workspace, SpawnReservationHolder::Cli)
            .await
            .unwrap()
            .unwrap();
    let (mut command, _receipts) = helper(&root.join("data"), &cwd, &native, &reservation);
    let mut child = HelperChild::spawn(&mut command);
    let ready = cwd.join(format!(".native-{native}.ready"));
    wait_for_file(&ready).await;
    let pid: u32 = fs::read_to_string(ready).unwrap().trim().parse().unwrap();
    let helper_pid = child.0.id();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let pinned = fs::read_dir(format!("/proc/{helper_pid}/fdinfo"))
                .unwrap()
                .flatten()
                .any(|fd| {
                    fs::read_to_string(fd.path())
                        .is_ok_and(|text| text.lines().any(|line| line == format!("Pid:\t{pid}")))
                });
            if pinned {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    fs::write(cwd.join(".native-claude-exit"), b"").unwrap();
    wait_process_exit(pid).await;
    let stat = fs::read(format!("/proc/{pid}/stat")).unwrap();
    let fields = stat.rsplit(|byte| *byte == b')').next().unwrap();
    let fields = std::str::from_utf8(fields).unwrap();
    let launcher = fs::read_to_string(cwd.join(".launcher-ready")).unwrap();
    assert_eq!(
        fields.split_whitespace().nth(1),
        launcher.split_whitespace().next()
    );
    // Let the helper observe ECHILD before the launcher exits.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    release_gate(&gate).await;
    assert_eq!(helper_status(&mut child).await.code(), Some(37));
}

async fn launcher_exit_keeps_native_lock(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    use std::os::unix::fs::MetadataExt;

    use utils::claude_transcript_restore::{ConversationLock, RestoreError};
    let (workspace, cwd, native) = resume_workspace(pool, root, "supervise-launcher", dirs).await;
    let config = root.join("claude config");
    archive_fixture(&config, &native, false);
    fs::write(cwd.join(".fork-launcher"), "").unwrap();
    fs::write(cwd.join(".supervise-launcher"), "").unwrap();
    let result = launch_request(app, workspace).await.unwrap();
    assert_eq!(result.status(), StatusCode::OK);
    let native_ready = cwd.join(format!(".native-{native}.ready"));
    wait_for_file(&native_ready).await;
    let native_pid: u32 = fs::read_to_string(native_ready)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let info = fs::read_to_string(cwd.join(".launcher-ready")).unwrap();
    let mut pids = info
        .split_whitespace()
        .map(|pid| pid.parse::<u32>().unwrap());
    let launcher = pids.next().unwrap();
    let helper = pids.next().unwrap();
    let lock = || {
        ConversationLock::acquire(
            &root.join("home"),
            Some(&config),
            &cwd,
            &native,
            fs::metadata(&config).unwrap().uid(),
        )
    };
    let mut writer = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        pool.begin_with("BEGIN IMMEDIATE"),
    )
    .await
    .unwrap()
    .unwrap();
    sqlx::query("UPDATE workspaces SET name = 'writer probe' WHERE id = ?")
        .bind(workspace)
        .execute(&mut *writer)
        .await
        .unwrap();
    writer.commit().await.unwrap();
    let stat = fs::read_to_string(format!("/proc/{native_pid}/stat")).unwrap();
    assert_eq!(
        stat.rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(1)
            .unwrap(),
        launcher.to_string()
    );
    let args = fs::read(format!("/proc/{helper}/cmdline")).unwrap();
    assert!(
        args.split(|byte| *byte == 0)
            .any(|arg| arg == native.as_bytes())
    );
    assert!(
        Command::new("/bin/kill")
            .args(["-TERM", &helper.to_string()])
            .status()
            .unwrap()
            .success()
    );
    wait_for_file(&cwd.join(".native-term")).await;
    wait_process_exit(launcher).await;
    wait_for_file(&cwd.join(".adopted-worker")).await;
    let worker: u32 = fs::read_to_string(cwd.join(".adopted-worker"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    fs::write(cwd.join(".exit-worker"), "").unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while Path::new(&format!("/proc/{worker}")).exists() {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the helper must reap the adopted worker");
    assert!(Path::new(&format!("/proc/{native_pid}/exe")).exists());
    assert!(
        matches!(lock(), Err(RestoreError::Busy { holder_pids }) if holder_pids.contains(&helper))
    );
    fs::write(cwd.join(".native-claude-exit"), "").unwrap();
    wait_process_exit(native_pid).await;
    wait_process_exit(helper).await;
    assert!(lock().is_ok());
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:launcher_exit").await;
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

#[track_caller]
fn wait_process_exit(pid: u32) -> impl Future<Output = ()> {
    wait_process_exit_for(pid, std::time::Duration::from_secs(5))
}

#[track_caller]
fn wait_process_exit_for(pid: u32, timeout: std::time::Duration) -> impl Future<Output = ()> {
    let caller = std::panic::Location::caller();
    async move {
        let path = format!("/proc/{pid}/stat");
        let start = tokio::time::Instant::now();
        let mut last_state = None;
        tokio::time::timeout(timeout, async {
            loop {
                let Ok(stat) = fs::read_to_string(&path) else {
                    return;
                };
                let state = stat.rsplit_once(')').unwrap().1.split_whitespace().next();
                if state == Some("Z") {
                    return;
                }
                last_state = state.and_then(|state| state.chars().next());
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            let state = last_state.unwrap_or('?');
            panic!(
                "{caller}: PID {pid} did not exit after {:?}; last /proc state: {state}",
                start.elapsed()
            );
        });
    }
}

async fn escaped_native_is_reaped(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    let (workspace, cwd, native) = resume_workspace(pool, root, "escaped-native", dirs).await;
    archive_fixture(&root.join("claude config"), &native, false);
    fs::write(cwd.join(".fork-launcher"), "").unwrap();
    fs::write(cwd.join(".escape-session"), "").unwrap();
    let response = launch_request(app, workspace).await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("native Claude left the helper session"));
    let pid = fs::read_to_string(cwd.join(".escaped-pid")).unwrap();
    assert!(!Path::new(&format!("/proc/{}", pid.trim())).exists());
    assert!(
        WorkspaceSpawnReservation::find(pool, workspace)
            .await
            .unwrap()
            .is_none()
    );
    local_deployment::pty::kill_cli_tmux_session(workspace, "test:escaped_native").await;
}

async fn helper_owns_pending_launches(
    app: &axum::Router,
    deployment: &LocalDeployment,
    socket: &str,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    use db::models::{
        execution_process::ExecutionProcess,
        session_queued_message::{QueuedMessageSource, QueuedMessageState, SessionQueuedMessage},
    };
    use executors::{executors::BaseCodingAgent, profile::ExecutorConfig};
    use futures_util::SinkExt;
    use services::services::cli_collab::DispatchOutcome;
    let pool = &deployment.db().pool;
    for mode in [
        "drop-attach",
        "drop-restart",
        "dead-helper",
        "registration-error",
    ] {
        let (workspace, cwd, native) = resume_workspace(pool, root, mode, dirs).await;
        let binding = CliPaneBinding::find_active_for_workspace(pool, workspace)
            .await
            .unwrap()
            .unwrap();
        let session = Session::find_by_id(pool, binding.session_id)
            .await
            .unwrap()
            .unwrap();
        CliPaneBinding::release(pool, binding.id).await.unwrap();
        archive_fixture(&root.join("claude config"), &native, false);
        let gate = cwd.join(".restore-gate");
        fifo(&gate);
        let starts_path = root.join("bin/claude.starts");
        let starts = fs::read_to_string(&starts_path).unwrap().lines().count();
        let mut restart = None;
        let mut attach = None;
        let mut listener = None;
        let clients = tmux_client_count(socket);
        if mode == "drop-attach" {
            let (address, task) = listen_for_terminal(app.clone()).await;
            listener = Some(task);
            attach = Some(
                tokio_tungstenite::connect_async(format!(
                    "ws://{address}/api/terminal/ws?workspace_id={workspace}&mode=cli"
                ))
                .await
                .unwrap()
                .0,
            );
        } else if mode == "drop-restart" {
            let name = local_deployment::pty::cli_tmux_session_name(workspace);
            assert!(
                Command::new("tmux")
                    .args(["-L", socket, "new-session", "-d", "-s", &name])
                    .status()
                    .unwrap()
                    .success()
            );
            let app = app.clone();
            restart = Some(tokio::spawn(async move {
                app.oneshot(
                    Request::post(format!("/api/workspaces/{workspace}/cli/restart"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
            }));
        } else {
            restart = Some(launch_request(app, workspace));
        }
        wait_for_file(&cwd.join(".restore-ready")).await;
        let pid: u32 = fs::read_to_string(cwd.join(".restore-pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let proc = PathBuf::from(format!("/proc/{pid}"));
        let args = fs::read(proc.join("cmdline")).unwrap();
        let args = args.split(|byte| *byte == 0).collect::<Vec<_>>();
        assert_eq!(args[3], native.as_bytes());
        assert_eq!(args[8], socket.as_bytes());
        assert!(!args.contains(&b"--diagnostic".as_slice()));
        assert_eq!(fs::read_link(proc.join("cwd")).unwrap(), cwd);
        let initial = WorkspaceSpawnReservation::find(pool, workspace)
            .await
            .unwrap()
            .unwrap();
        if mode == "registration-error" {
            sqlx::query(&format!("CREATE TRIGGER fixture_binding_error BEFORE INSERT ON cli_pane_bindings WHEN new.workspace_id = X'{}' BEGIN SELECT RAISE(FAIL, 'fixture binding error'); END", workspace.simple())).execute(pool).await.unwrap();
        } else if let Some(request) = restart.take() {
            request.abort();
            assert!(request.await.unwrap_err().is_cancelled());
        }
        if let Some(mut ws) = attach.take() {
            assert_eq!(tmux_client_count(socket), clients + 1);
            ws.send(tokio_tungstenite::tungstenite::Message::Close(None))
                .await
                .unwrap();
            drop(ws);
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while tmux_client_count(socket) != clients {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        if mode == "dead-helper" {
            assert!(
                Command::new("/bin/kill")
                    .args(["-KILL", &pid.to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
            wait_process_exit(pid).await;
            release_gate(&gate).await;
            let remaining = WorkspaceSpawnReservation::find(pool, workspace)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(remaining.fence, initial.fence);
            assert!(
                WorkspaceSpawnReservation::acquire(
                    pool,
                    workspace,
                    SpawnReservationHolder::Executor
                )
                .await
                .unwrap()
                .is_none()
            );
            let next = tokio::time::timeout(std::time::Duration::from_secs(17), async {
                loop {
                    if let Some(next) = WorkspaceSpawnReservation::acquire(
                        pool,
                        workspace,
                        SpawnReservationHolder::Executor,
                    )
                    .await
                    .unwrap()
                    {
                        break next;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
            assert_ne!(remaining.fence, next.fence);
            assert_eq!(
                fs::read_to_string(&starts_path).unwrap().lines().count(),
                starts
            );
            WorkspaceSpawnReservation::release(pool, workspace, &next.fence)
                .await
                .unwrap();
        } else {
            if mode != "registration-error" {
                tokio::time::timeout(std::time::Duration::from_secs(17), async {
                    while chrono::Utc::now() <= initial.expires_at {
                        assert!(
                            WorkspaceSpawnReservation::acquire(
                                pool,
                                workspace,
                                SpawnReservationHolder::Executor
                            )
                            .await
                            .unwrap()
                            .is_none()
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                })
                .await
                .unwrap();
                let renewed = WorkspaceSpawnReservation::find(pool, workspace)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(renewed.fence, initial.fence);
                assert!(renewed.expires_at > chrono::Utc::now());
                assert!(
                    WorkspaceSpawnReservation::acquire(
                        pool,
                        workspace,
                        SpawnReservationHolder::Executor
                    )
                    .await
                    .unwrap()
                    .is_none()
                );
            }
            release_gate(&gate).await;
            if let Some(request) = restart {
                let response = request.await.unwrap();
                assert_eq!(response.status(), StatusCode::CONFLICT);
                let body = to_bytes(response.into_body(), 16384).await.unwrap();
                assert!(String::from_utf8_lossy(&body).contains("fixture binding error"));
                sqlx::query("DROP TRIGGER fixture_binding_error")
                    .execute(pool)
                    .await
                    .unwrap();
            }
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while WorkspaceSpawnReservation::find(pool, workspace)
                    .await
                    .unwrap()
                    .is_some()
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                fs::read_to_string(&starts_path).unwrap().lines().count(),
                starts + 1
            );
            assert_guarded_child(workspace, &native).await;
            assert!(
                CliPaneBinding::find_active_for_workspace(pool, workspace)
                    .await
                    .unwrap()
                    .is_none()
            );
            let dispatch = deployment
                .cli_collab()
                .dispatch_gate(
                    &session,
                    "keep queued".into(),
                    ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
                    QueuedMessageSource::Ui,
                    false,
                )
                .await
                .unwrap();
            assert!(matches!(dispatch, DispatchOutcome::Queued { .. }));
            assert!(
                !ExecutionProcess::has_running_coding_agent_for_session(pool, session.id)
                    .await
                    .unwrap()
            );
            assert_eq!(
                SessionQueuedMessage::find_active(pool, session.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                QueuedMessageState::Queued
            );
            if mode == "registration-error" {
                let original = std::str::from_utf8(args[9]).unwrap();
                let split = Command::new("tmux")
                    .args([
                        "-L",
                        socket,
                        "split-window",
                        "-P",
                        "-F",
                        "#{pane_id}",
                        "-t",
                        original,
                        "/bin/sh",
                    ])
                    .output()
                    .unwrap();
                assert!(
                    split.status.success(),
                    "{}",
                    String::from_utf8_lossy(&split.stderr)
                );
                let shell = String::from_utf8(split.stdout).unwrap();
                let name = local_deployment::pty::cli_tmux_session_name(workspace);
                let active = Command::new("tmux")
                    .args([
                        "-L",
                        socket,
                        "display-message",
                        "-p",
                        "-t",
                        &name,
                        "#{pane_id}",
                    ])
                    .output()
                    .unwrap();
                assert!(active.status.success());
                assert_eq!(
                    String::from_utf8(active.stdout).unwrap().trim(),
                    shell.trim()
                );
                assert_ne!(shell.trim(), original);
            }
            let response = launch_request(app, workspace).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap())
                    .unwrap();
            assert_eq!(body["data"]["launched"], false);
            let recovered = CliPaneBinding::find_active_for_workspace(pool, workspace)
                .await
                .unwrap()
                .expect("Reattach must recover the guarded pane binding");
            assert_eq!(recovered.session_id, session.id);
            assert_eq!(
                recovered.claude_session_id.as_deref(),
                Some(native.as_str())
            );
            let link = db::models::claude_session_link::ClaudeSessionLink::find_latest_for_session(
                pool, session.id,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(link.workspace_id, workspace);
            assert_eq!(link.claude_session_id, native);
            assert_guarded_child(workspace, &native).await;
            assert_eq!(
                SessionQueuedMessage::find_active(pool, session.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                QueuedMessageState::Queued
            );
        }
        if let Some(task) = listener {
            task.abort();
        }
        local_deployment::pty::kill_cli_tmux_session(workspace, "test:helper_ownership").await;
    }
}

async fn helper_exit_cleans_group(root: &Path) {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "trap 'exit 43' TERM; /bin/sleep 60 & echo \"$!\" > fake-pid; wait",
        ])
        .current_dir(root)
        .process_group(0);
    let mut helper = HelperChild::spawn(&mut command);
    let pid_file = root.join("fake-pid");
    wait_for_file(&pid_file).await;
    let pid: u32 = fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        Command::new("/bin/kill")
            .args(["-TERM", &helper.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(helper_status(&mut helper).await.code(), Some(43));
    wait_process_exit(pid).await;
}

async fn corrupt_resume_keeps_prompt(
    app: &axum::Router,
    pool: &sqlx::SqlitePool,
    socket: &str,
    root: &Path,
    dirs: &WorkspaceDirs,
) {
    use futures_util::StreamExt;
    let workspace = Workspace::create(
        pool,
        &CreateWorkspace {
            branch: "corrupt-fixture".into(),
            name: None,
        },
        dirs.allocate(),
    )
    .await
    .unwrap();
    let cwd = root.join("worktrees/corrupt");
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
    Session::set_pending_cli_prompt(pool, session.id, "keep this prompt")
        .await
        .unwrap();
    let transcript = archive_fixture(&root.join("claude config"), &native, true);
    let starts_path = root.join("bin/claude.starts");
    let starts = fs::read(&starts_path).unwrap();
    let prefix = format!("/api/workspaces/{}/cli", workspace.id);
    for operation in ["launch", "restart"] {
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("{prefix}/{operation}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap()).unwrap();
        assert_eq!(body["error_data"]["type"], "ClaudeTranscriptRestore");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .starts_with("Claude resume blocked: decoder archive test failed")
        );
    }
    let pane = local_deployment::pty::cli_workspace_pane_id(workspace.id)
        .await
        .unwrap();
    let screen = Command::new("tmux")
        .args(["-L", socket, "capture-pane", "-p", "-t", &pane])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&screen.stdout)
            .contains("Claude resume blocked: decoder archive test failed")
    );
    local_deployment::pty::kill_cli_tmux_session(workspace.id, "test:corrupt_ws").await;
    let (address, task) = listen_for_terminal(app.clone()).await;
    let url = format!(
        "ws://{address}/api/terminal/ws?workspace_id={}&mode=cli",
        workspace.id
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let error: Value = serde_json::from_str(error.to_text().unwrap()).unwrap();
    assert_eq!(error["type"], "error");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("Claude resume blocked: decoder archive test failed")
    );
    drop(ws);
    task.abort();
    let reservation =
        WorkspaceSpawnReservation::acquire(pool, workspace.id, SpawnReservationHolder::Cli)
            .await
            .unwrap()
            .unwrap();
    let (mut command, _attempt) = helper(&root.join("data"), &cwd, &native, &reservation);
    let mut child = HelperChild::spawn(command.stderr(Stdio::null()));
    assert_eq!(helper_status(&mut child).await.code(), Some(125));
    WorkspaceSpawnReservation::release(pool, workspace.id, &reservation.fence)
        .await
        .unwrap();
    assert_eq!(fs::read(&starts_path).unwrap(), starts);
    assert!(!transcript.exists());
    assert_eq!(
        fs::read(transcript.with_extension("jsonl.zst")).unwrap(),
        b"bad archive"
    );
    assert_eq!(
        Session::peek_pending_cli_prompt(pool, session.id)
            .await
            .unwrap()
            .as_deref(),
        Some("keep this prompt")
    );
    local_deployment::pty::kill_cli_tmux_session(workspace.id, "test:corrupt_cleanup").await;
}

async fn listen_for_terminal(
    app: axum::Router,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (address, task)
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
    detached: &DetachedGrandchild,
) {
    use std::time::Duration;

    let args_file = bin.join("claude.args");
    let starts = bin.join("claude.starts");
    let mut stopped = None;
    for operation in ["attach", "restart", "launch"] {
        if operation == "restart" {
            let (pid, parent) = fs::read_to_string(&starts)
                .unwrap()
                .lines()
                .last()
                .unwrap()
                .split_once(' ')
                .map(|(pid, parent)| (pid.parse().unwrap(), parent.parse().unwrap()))
                .unwrap();
            let helper = StoppedResumeHelper::pause(pid, parent).await;
            fs::write(bin.join("claude.detach"), "").unwrap();
            fs::write(bin.join("claude.exit"), "exit").unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while StoppedResumeHelper::identity(pid).unwrap().0 != "Z" {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            wait_for_file(&detached.0).await;
            assert!(detached.live_pid().is_some());
            fs::remove_file(bin.join("claude.exit")).unwrap();
            fs::remove_file(bin.join("claude.detach")).unwrap();
            fs::remove_file(&args_file).unwrap();

            let before = fs::read(&starts).unwrap();
            let pane_before = fixture_pane_pid(workspace);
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
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap())
                    .unwrap();
            assert_eq!(body["error_data"]["type"], "ClaudeTranscriptBusy");
            assert!(body["message"].as_str().unwrap().contains(&format!(
                "conversation lock is busy (holder PIDs: {parent})"
            )));
            assert_eq!(fixture_pane_pid(workspace), pane_before);
            assert_eq!(fs::read(&starts).unwrap(), before);
            stopped = Some(helper);
        } else if operation == "launch" {
            local_deployment::pty::kill_cli_tmux_session(workspace, "test:background_restore")
                .await;
            // The Restart helper holds the conversation lock until it exits.
            tokio::time::timeout(Duration::from_secs(5), async {
                while workspace_helpers(workspace) > 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            fs::remove_file(&args_file).unwrap();
        }
        let config = PathBuf::from(std::env::var_os("CLAUDE_CONFIG_DIR").unwrap());
        let transcript = config.join(format!("projects/pane/{native}.jsonl"));
        if operation != "attach" {
            fs::remove_file(&transcript).unwrap();
            archive_fixture(&config, native, false);
        }
        if operation == "attach" {
            use futures_util::StreamExt;
            let (address, listener) = listen_for_terminal(app.clone()).await;
            let url = format!("ws://{address}/api/terminal/ws?workspace_id={workspace}&mode=cli");
            let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut output = Vec::new();
                loop {
                    let frame = ws.next().await.unwrap().unwrap();
                    if let Ok(text) = frame.to_text() {
                        let frame: Value = serde_json::from_str(text).unwrap();
                        assert_ne!(frame["type"], "error", "{frame}");
                        if let Some(data) = frame["data"].as_str() {
                            use base64::Engine;
                            output.extend(
                                base64::engine::general_purpose::STANDARD
                                    .decode(data)
                                    .unwrap(),
                            );
                            if String::from_utf8_lossy(&output).contains("fixture-ready") {
                                break;
                            }
                        }
                    }
                }
            })
            .await
            .unwrap();
            drop(ws);
            listener.abort();
        } else {
            let request = app.clone().oneshot(
                Request::post(format!("{prefix}/{operation}"))
                    .body(Body::empty())
                    .unwrap(),
            );
            let response = if let Some(helper) = stopped.take() {
                let restart = tokio::spawn(request);
                // Observe the pidfd in this test server before allowing the old helper to exit.
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !helper.waiter_pinned() {
                        assert!(
                            !restart.is_finished(),
                            "Restart finished without waiting for the old helper"
                        );
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                let pane = local_deployment::pty::cli_workspace_pane_id(workspace)
                    .await
                    .unwrap();
                let socket = std::env::var("BC_CLI_TMUX_SOCKET").unwrap();
                let sleeper = bin.parent().unwrap().join("claude");
                let spare = Command::new("/usr/bin/tmux")
                    .args([
                        "-L",
                        &socket,
                        "split-window",
                        "-d",
                        "-P",
                        "-F",
                        "#{pane_id}",
                        "-t",
                        &pane,
                    ])
                    .arg(format!("exec '{}' 60", sleeper.display()))
                    .output()
                    .unwrap();
                assert!(spare.status.success());
                let spare = String::from_utf8(spare.stdout).unwrap();
                let spare = spare.trim();
                assert!(
                    Command::new("/usr/bin/tmux")
                        .args(["-L", &socket, "break-pane", "-d", "-s", &pane])
                        .status()
                        .unwrap()
                        .success()
                );
                assert_eq!(
                    local_deployment::pty::cli_workspace_pane_id(workspace)
                        .await
                        .unwrap(),
                    spare
                );
                let pane_pid = |target: &str| {
                    let output = Command::new("/usr/bin/tmux")
                        .args([
                            "-L",
                            &socket,
                            "display-message",
                            "-p",
                            "-t",
                            target,
                            "#{pane_pid}",
                        ])
                        .output()
                        .unwrap();
                    assert!(output.status.success());
                    output.stdout
                };
                let spare_pid = pane_pid(spare);
                drop(helper);
                let response = restart.await.unwrap();
                assert_eq!(
                    pane_pid(spare),
                    spare_pid,
                    "Restart replaced the unchecked pane"
                );
                assert!(
                    Command::new("/usr/bin/tmux")
                        .args(["-L", &socket, "kill-pane", "-t", spare])
                        .status()
                        .unwrap()
                        .success()
                );
                assert!(detached.live_pid().is_some());
                response
            } else {
                request.await
            }
            .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 16384).await.unwrap();
            assert_eq!(
                status,
                StatusCode::OK,
                "{operation}: {}",
                String::from_utf8_lossy(&body)
            );
            let response: Value = serde_json::from_slice(&body).unwrap();
            let field = if operation == "restart" {
                "restarted"
            } else {
                "launched"
            };
            assert_eq!(response["data"][field], true);
            // The success response must have a matching live child before any fixture wait.
            assert_guarded_child(workspace, native).await;
        }
        wait_for_file(&args_file).await;
        assert_guarded_child(workspace, native).await;
    }
}

struct StoppedResumeHelper {
    pid: u32,
    start: String,
}

impl StoppedResumeHelper {
    fn identity(pid: u32) -> Option<(String, String)> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
        Some((fields.next()?.into(), fields.nth(18)?.into()))
    }

    async fn pause(claude: u32, pid: u32) -> Self {
        use std::os::unix::fs::MetadataExt;

        let (_, start) = Self::identity(pid).unwrap();
        let stat = fs::read_to_string(format!("/proc/{claude}/stat")).unwrap();
        assert_eq!(
            stat.rsplit_once(')')
                .unwrap()
                .1
                .split_whitespace()
                .nth(1)
                .unwrap(),
            pid.to_string()
        );
        let exe = fs::metadata(env!("CARGO_BIN_EXE_server")).unwrap();
        let helper = fs::metadata(format!("/proc/{pid}/exe")).unwrap();
        assert_eq!((helper.dev(), helper.ino()), (exe.dev(), exe.ino()));
        let helper = Self { pid, start };
        helper.signal("-STOP");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while Self::identity(pid).unwrap().0 != "T" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        helper
    }

    fn signal(&self, signal: &str) {
        if Self::identity(self.pid).is_some_and(|(_, start)| start == self.start) {
            assert!(
                Command::new("/bin/kill")
                    .args([signal, &self.pid.to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }

    fn waiter_pinned(&self) -> bool {
        let needle = format!("Pid:\t{}", self.pid);
        fs::read_dir("/proc/self/fdinfo")
            .unwrap()
            .flatten()
            .any(|entry| {
                fs::read_to_string(entry.path())
                    .is_ok_and(|info| info.lines().any(|line| line == needle))
            })
    }
}

impl Drop for StoppedResumeHelper {
    fn drop(&mut self) {
        self.signal("-CONT");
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

async fn assert_guarded_child(workspace: Uuid, native: &str) {
    use std::os::unix::fs::MetadataExt;
    let (_, children) = local_deployment::pty::cli_pane_agent_processes(workspace, &["claude"])
        .await
        .unwrap();
    let exe = fs::metadata(env!("CARGO_BIN_EXE_server")).unwrap();
    assert!(
        children.iter().any(|child| {
            let argv_matches = child
                .argv
                .as_ref()
                .is_some_and(|args| args.ends_with(&["--resume".into(), native.into()]));
            let stat = fs::read_to_string(format!("/proc/{}/stat", child.pid)).unwrap();
            let parent = stat
                .rsplit_once(')')
                .unwrap()
                .1
                .split_whitespace()
                .nth(1)
                .unwrap();
            let info = fs::metadata(format!("/proc/{parent}/exe")).unwrap();
            argv_matches && (info.dev(), info.ino()) == (exe.dev(), exe.ino())
        }),
        "Expected a matching Claude child of the server helper in the workspace pane"
    );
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
