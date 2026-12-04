use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use db::models::{
    cli_pane_binding::{CliPaneBinding, CliPaneBoundVia},
    workspace_spawn_reservation::WorkspaceSpawnReservation,
};
use executors::executors::cli::{
    CliContinue, CliLaunchPermit, CliLaunchSpec, CliPromptArg, CliResume, MAX_PROMPT_ARG_BYTES,
    prompt_flag_fits,
};
use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use thiserror::Error;
use tokio::sync::mpsc;
use utils::{env::PARENT_CLAUDE_SESSION_ENV, shell::get_interactive_shell};
use uuid::Uuid;

/// What to run on the PTY.
// `TmuxCli` carries the resolved launch spec and is the common case (CLI mode is
// the default pane); the size gap vs. the unit `Shell` variant is expected and
// boxing the hot path would only add an allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum PtyCommand {
    /// The user's interactive shell (default side-terminal behavior).
    Shell,
    /// Attach-or-create (`tmux new-session -A`) a namespaced `bc_` tmux
    /// session running the CLI bootstrap. It survives WebSocket disconnects
    /// and server restarts, so reconnects reattach instead of respawning.
    TmuxCli {
        /// The workspace this pane belongs to; the tmux session name and the
        /// staged prompt-file path are both derived from it
        /// ([`cli_tmux_session_name`], [`write_cli_prompt_file`]).
        workspace_id: Uuid,
        /// An existing-pane attach must never create a replacement without a reservation.
        attach_only: bool,
        /// claude's own session UUID to resume (the workspace's selected uix
        /// chat). When set, the bootstrap runs `claude --resume <id>` so CLI
        /// mode joins the *exact* conversation the chat UI is showing, and
        /// follow-ups from either side share one transcript.
        resume_session_id: Option<String>,
        claude_resume: Option<ClaudeResumeAttempt>,
        /// The matching headless executor still owns the conversation. A new
        /// pane shows a durable busy notice and waits for the server-owned
        /// resume-ready file instead of launching `--continue` or a fresh TUI.
        busy_wait_for_resume: bool,
        /// The workspace's initial prompt (CLI-first creation): handed to the
        /// interactive agent as its argument so the run happens visibly in
        /// the terminal instead of a headless executor. Ignored when
        /// `resume_session_id` is set.
        initial_prompt: Option<String>,
        /// A paste delivery will follow this launch (oversized or
        /// launch-arg-less prompt). The bootstrap must start a FRESH TUI
        /// instead of the `--continue || fresh` fallback: the doomed
        /// `--continue` first leg of a brand-new workspace lives just long
        /// enough to swallow the paste and exit, silently discarding it.
        deferred_prompt_pending: bool,
        /// Browser visibility captured in the WebSocket URL. When supported,
        /// the tmux client starts with `ignore-size` before it can affect the
        /// shared grid; later presence messages keep the flag synchronized.
        connect_hidden: bool,
        /// How to launch the selected agent's interactive CLI — binary, flags
        /// (model/effort/sandbox/approval pre-resolved from the session's
        /// ExecutorConfig), and the resume/prompt/continue forms. Claude is the
        /// default; codex and the other agents fill in their own spec.
        spec: CliLaunchSpec,
    },
}

/// Build the initial window command for a new CLI tmux session. Runs the
/// selected agent's interactive TUI when installed (`spec.program`), then drops
/// to a shell instead of ending the session (so a crashed/exited agent leaves a
/// usable pane). Ignored by `-A` attaches (only runs on first creation).
///
/// The launch form is chosen from the agent-supplied [`CliLaunchSpec`]:
/// - resume by id (`resume_session_id`, a validated UUID) joins the agent's
///   exact session — the same transcript the headless executor created/uses —
///   so the chat UI and CLI hand off the conversation. The shape is per-agent:
///   a flag (`claude --resume <id>`) or a subcommand (`codex resume <id>`).
/// - with an `initial_prompt` (CLI-first creation) the workspace prompt is
///   delivered as a positional arg or a flag value, per the spec.
/// - otherwise the agent's continue-fallback runs (claude `--continue`, codex
///   `resume --last`, or a fresh TUI), so a workspace whose tmux session died
///   rejoins its conversation where possible.
///
/// Agent flags (model / effort / sandbox / approval / autonomy) are pre-resolved
/// into `spec.base_args` from the session's selected `ExecutorConfig`, so CLI
/// mode honors the same selection as the headless executor. Per-folder trust /
/// onboarding dialogs the agent can't suppress are pre-accepted separately in
/// [`maybe_seed_cli_trust`] before this bootstrap runs.
#[cfg(test)]
fn cli_bootstrap(
    spec: &CliLaunchSpec,
    resume_session_id: Option<&str>,
    prompt_file: Option<&Path>,
    deferred_prompt_pending: bool,
    busy_resume_file: Option<&Path>,
) -> String {
    cli_bootstrap_with_exit(
        spec,
        resume_session_id,
        prompt_file,
        deferred_prompt_pending,
        busy_resume_file.map(|path| (path, None, None)),
        "",
        None,
    )
}

fn cli_bootstrap_with_exit(
    spec: &CliLaunchSpec,
    resume_session_id: Option<&str>,
    prompt_file: Option<&Path>,
    deferred_prompt_pending: bool,
    busy_resume: Option<(&Path, Option<&str>, Option<Uuid>)>,
    on_exit: &str,
    claude_resume: Option<&ClaudeResumeAttempt>,
) -> String {
    if let CliContinue::Shell { notice } = &spec.continue_fallback {
        return format!(
            r#"{}printf '\n%s\n\n' {}; exec "${{SHELL:-/bin/sh}}""#,
            cli_bootstrap_environment(spec),
            shell_single_quote(notice)
        );
    }
    if spec.program == executors::executors::antigravity::PROGRAM {
        return agy_cli_bootstrap(spec, prompt_file);
    }
    let prog = shell_single_quote(spec.executable.as_deref().unwrap_or(&spec.program));
    let label = shell_single_quote(&spec.program);
    // The program plus the flags every launch form carries (resume included).
    let head: String = std::iter::once(prog.clone())
        .chain(spec.session_args.iter().map(|arg| shell_single_quote(arg)))
        .collect::<Vec<_>>()
        .join(" ");

    // Agent flags (model/effort/sandbox/approval/autonomy) applied to every
    // launch form except resume-by-subcommand, shell-quoted so a value can
    // never break out of the command.
    let flags: String = spec
        .base_args
        .iter()
        .map(|arg| format!(" {}", shell_single_quote(arg)))
        .collect();
    let base = format!("{head}{flags}");

    // Nothing explicit to run (a CLI-first workspace whose tmux session died):
    // continue the most recent conversation in this cwd if the agent can,
    // otherwise a fresh TUI.
    let continue_launch = || match &spec.continue_fallback {
        CliContinue::Flag(flag) => format!("{base} {flag} || {base}"),
        CliContinue::ResumeLast { subcommand } => {
            format!("{head} {subcommand} --last || {head}")
        }
        CliContinue::Fresh => base.clone(),
        CliContinue::Shell { .. } => unreachable!("shell recovery bypasses agent launch"),
    };

    let queued_claude = busy_resume.is_some_and(|(_, helper, _)| helper.is_some());
    let launch = if let Some((file, helper, waiter)) = busy_resume {
        let qfile = shell_single_quote(&file.to_string_lossy());
        let resume = match &spec.resume {
            CliResume::Flag(flag) => format!("exec {base} {flag} \"$bc_sid\""),
            CliResume::Subcommand(sub) => format!("exec {head} {sub} \"$bc_sid\""),
            CliResume::Unsupported => format!("exec {base}"),
        };
        let resume = helper.map_or_else(
            || format!("printf '\\n' > \"$bc_result_dir/confirmed\"; {resume}"),
            str::to_owned,
        );
        let announce = waiter.map_or_else(String::new, |id| format!(
            r#"(umask 077; printf '%s %s %s\n' '{id}' "${{TMUX_PANE:-}}" "$$" > {qfile}.waiter-{id});"#,
        ));
        let accept = waiter.map_or_else(String::new, |id| {
            format!(r#" && [ "$bc_waiter" = '{id}' ]"#)
        });
        let consume = waiter.map_or_else(
            || format!("rm -f -- {qfile}"),
            |id| {
                format!("mv -- {qfile}.waiter-{id} \"$bc_result_dir/consumer\" && mv -- {qfile} \"$bc_result_dir/consumed\"")
            },
        );
        format!(
            "{announce} printf '\\nagent busy in UI — this pane will resume the conversation when it finishes\\n\\n'; \
             while :; do \
               if [ -f {qfile} ]; then \
                 bc_ready=0; bc_sid=''; bc_attempt=''; bc_waiter=''; IFS=' ' read -r bc_ready bc_sid bc_attempt bc_waiter < {qfile} || true; \
                 bc_now=$(date +%s); \
                 case \"$bc_ready\" in ''|*[!0-9]*) bc_ready=0;; esac; \
                 case \"$bc_attempt\" in ''|*[!0-9a-f-]*) bc_attempt='';; esac; \
                 if [ \"$bc_ready\" -gt 0 ] && [ \"$bc_now\" -ge \"$bc_ready\" ] \
                    && [ -n \"$bc_sid\" ] && [ -n \"$bc_attempt\" ]{accept}; then \
                   bc_result_dir={qfile}.\"$bc_attempt\"; \
                   if [ $((bc_now-bc_ready)) -gt {RESUME_READY_TTL_SECS} ] || [ -f \"$bc_result_dir/expired\" ]; then \
                     printf '%s\\n' 'CLI resume signal expired. Use Restart to retry.' >&2; break; \
                   fi; \
                   if {consume}; then \
                     if [ ! -f \"$bc_result_dir/expired\" ]; then {resume}; fi; \
                     break; \
                   fi; \
                 fi; \
               fi; \
               sleep 1; \
             done"
        )
    } else if let Some(attempt) = claude_resume {
        attempt.command(spec)
    } else if let Some(id) = active_resume_id(resume_session_id) {
        match &spec.resume {
            // `<base> --resume <id>` — flags still apply (claude).
            CliResume::Flag(flag) => format!("{base} {flag} {id}"),
            // `<program> resume <id>` — a resume subcommand restores the
            // session's own settings, so the base flags are NOT replayed (codex).
            CliResume::Subcommand(sub) => format!("{head} {sub} {id}"),
            CliResume::Unsupported => continue_launch(),
        }
    } else if let Some(file) = prompt_file {
        // CLI-first creation: the workspace prompt lives in a private file
        // ([`write_cli_prompt_file`]) and is read into the launch at pane-shell
        // time. This keeps the tmux `new-session` command O(1) in prompt size
        // (tmux rejects commands past ~16KB) and means the prompt never re-enters
        // shell quoting — the file PATH is single-quoted, and the content only
        // ever expands inside double quotes, so it can't be word-split or parsed
        // as shell. The file self-deletes (`rm`) once consumed.
        let qfile = shell_single_quote(&file.to_string_lossy());
        // Shared read-and-delete stage for the argv-passing arms: consume the
        // file into `bc_p`, then delete it (the delete doubles as the delivery
        // acknowledgement — see [`cli_prompt_file_exists`]).
        let read_rm = format!(r#"bc_p="$(cat {qfile})"; rm -f -- {qfile};"#);
        match &spec.prompt_arg {
            // Trailing positional arg. The leading-dash guard and any trailing
            // whitespace handling are baked into the file's contents
            // ([`cli_prompt_file_content`]); command substitution strips a
            // trailing newline, which is harmless.
            CliPromptArg::Positional => {
                format!(r#"{read_rm} {base} "$bc_p""#)
            }
            CliPromptArg::Flag(flag) => {
                let flag = shell_single_quote(flag);
                format!(r#"{read_rm} {base} {flag}="$bc_p""#)
            }
            // No CLI way to seed the prompt — start the TUI and rely on a
            // post-launch keystroke delivery (loop automation / send-keys).
            CliPromptArg::Unsupported => continue_launch(),
        }
    } else if deferred_prompt_pending {
        // A paste delivery follows: start a FRESH TUI. The usual
        // `--continue || fresh` fallback would run a doomed `--continue`
        // first leg on a brand-new workspace — alive just long enough to
        // pass the readiness gate, swallow the pasted prompt, and exit.
        base.clone()
    } else {
        continue_launch()
    };

    // When the agent's binary isn't installed/on PATH, don't silently drop into
    // a bare shell (the user picked an agent and would see no reason why) — print
    // a clear, actionable notice first, then keep the pane usable as a shell so
    // they can install it right there or switch agents.
    let missing = match cli_install_hint(&spec.program) {
        Some(hint) => format!(
            "printf '\\n  [!] %s is not installed or not on PATH.\\n      Install: %s\\n      then reopen this terminal, or pick another agent.\\n\\n' {label} {}",
            shell_single_quote(hint)
        ),
        None => format!("printf '\\n  [!] %s is not installed or not on PATH.\\n\\n' {label}"),
    };

    let env = cli_bootstrap_environment(spec);
    if queued_claude || claude_resume.is_some() && busy_resume.is_none() {
        return format!(r#"{env}{launch}; exec "${{SHELL:-/bin/sh}}""#);
    }

    let exit = if on_exit.is_empty() {
        String::new()
    } else {
        format!(" {on_exit}")
    };
    format!(
        r#"{env}if command -v {prog} >/dev/null 2>&1; then {launch}; else {missing}; fi;{exit} exec "${{SHELL:-/bin/sh}}""#
    )
}

fn agy_cli_bootstrap(spec: &CliLaunchSpec, prompt_file: Option<&Path>) -> String {
    let command = (|| {
        let helper = std::env::current_exe().ok()?;
        let permit = serde_json::to_string(spec.launch_permit.as_ref()?).ok()?;
        let args = [helper.to_str()?, AGY_LAUNCH_COMMAND, spec.executable.as_deref()?, spec.base_args.get(1)?, &permit, prompt_file.map_or(Some(""), Path::to_str)?];
        Some(args.into_iter().map(shell_single_quote).collect::<Vec<_>>().join(" "))
    })().unwrap_or_else(|| "printf '%s\\n' 'Cannot prepare Antigravity. Exit the shell and reopen the terminal to retry.' >&2".into());
    let env = cli_bootstrap_environment(spec);
    format!(r#"{env}{command}; exec "${{SHELL:-/bin/sh}}""#)
}

fn cli_bootstrap_environment(spec: &CliLaunchSpec) -> String {
    let mut env = clear_parent_claude_session_env();
    env.extend(
        cli_launch_env(&spec.program)
            .iter()
            .map(|(key, value)| format!("export {key}={}; ", shell_single_quote(value))),
    );
    if let Some(path) = &spec.short_tmp {
        env.push_str(&format!(
            "export BC_SHORT_TMP={}; ",
            shell_single_quote(&path.to_string_lossy())
        ));
    } else {
        env.push_str("unset BC_SHORT_TMP; ");
    }
    env
}

const CLAUDE_RESUME_COMMAND: &str = "claude-resume";
const AGY_LAUNCH_COMMAND: &str = "launch-agy-pane";
const AGY_LAUNCH_UNKNOWN: &str = "Antigravity launch could not be confirmed. Check the terminal before retrying. Any parked prompt remains saved.";

#[derive(serde::Serialize, serde::Deserialize)]
enum AgyPaneReceipt {
    Started,
    Rejected(String),
    Uncertain,
}

/// The receipt confirms whether the native executable received its arguments.
pub async fn wait_for_agy_pane_receipt(path: &Path) -> Result<(), PtyError> {
    tokio::time::timeout(std::time::Duration::from_secs(22), async {
        loop {
            let bytes = tokio::fs::read(path)
                .await
                .map_err(|_| PtyError::AgyLaunchUncertain)?;
            if let Ok(receipt) = serde_json::from_slice(&bytes) {
                return match receipt {
                    AgyPaneReceipt::Started => Ok(()),
                    AgyPaneReceipt::Rejected(message) => Err(PtyError::AgyLaunchRejected(message)),
                    AgyPaneReceipt::Uncertain => Err(PtyError::AgyLaunchUncertain),
                };
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or(Err(PtyError::AgyLaunchUncertain))
}
const CLAUDE_RESUME_BLOCKED: i32 = 125;
#[cfg(target_os = "linux")]
const CLAUDE_CONFIRMATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(target_os = "linux")]
const CONFIRMED_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
#[cfg(target_os = "linux")]
const RESUME_TERM_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(target_os = "linux")]
#[derive(Debug, Error)]
#[error("Claude identity lost after confirmation")]
struct ClaudeIdentityLost;

/// The server's absolute `zstd` for the resume helper, or an empty path that refuses a restore.
/// The lookup reads the server `PATH` only; a found path is cached for the process.
pub async fn claude_resume_decoder() -> PathBuf {
    static DECODER: OnceLock<PathBuf> = OnceLock::new();
    if let Some(decoder) = DECODER.get() {
        return decoder.clone();
    }
    match which::which("zstd") {
        Ok(decoder) if decoder.is_absolute() => DECODER.get_or_init(|| decoder).clone(),
        _ => PathBuf::new(),
    }
}

/// The helper build that panes run, opened once so an in-place upgrade cannot change it.
#[derive(Debug)]
struct ResumeExecutable {
    path: PathBuf,
    image: std::fs::File,
}

impl ResumeExecutable {
    fn open(path: PathBuf, image: &Path) -> std::io::Result<Self> {
        let image = std::fs::File::open(image)?;
        Ok(Self { path, image })
    }

    /// The installed path while it still holds this build, else the held descriptor.
    fn launch_path(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
            let identity = |info: std::fs::Metadata| (info.dev(), info.ino());
            let installed = std::fs::metadata(&self.path).map(identity).ok();
            if installed.is_none() || installed != self.image.metadata().map(identity).ok() {
                // shortcut: the descriptor path lives only as long as this server; a queued pane that outlives it blocks.
                let fd = self.image.as_raw_fd();
                return PathBuf::from(format!("/proc/{}/fd/{fd}", std::process::id()));
            }
        }
        self.path.clone()
    }

    #[cfg(target_os = "linux")]
    fn runs_in(&self, pid: u32) -> bool {
        use std::os::unix::fs::MetadataExt;
        let identity = |info: std::fs::Metadata| (info.dev(), info.ino());
        self.image.metadata().is_ok_and(|image| {
            std::fs::metadata(format!("/proc/{pid}/exe"))
                .is_ok_and(|info| identity(info) == identity(image))
        })
    }
}

/// The running server binary, captured before an upgrade can replace its file.
fn server_executable() -> Option<&'static Arc<ResumeExecutable>> {
    static SERVER: OnceLock<Option<Arc<ResumeExecutable>>> = OnceLock::new();
    SERVER
        .get_or_init(|| {
            let path = std::env::current_exe().ok()?;
            let image = if cfg!(target_os = "linux") {
                PathBuf::from("/proc/self/exe")
            } else {
                path.clone()
            };
            ResumeExecutable::open(path, &image).ok().map(Arc::new)
        })
        .as_ref()
}

/// The path that started this server, valid after an in-place upgrade replaces the file.
pub fn server_executable_path() -> Option<PathBuf> {
    server_executable().map(|executable| executable.path.clone())
}

fn queued_claude_resume_command(
    executable: &Path,
    decoder: &Path,
    spec: &CliLaunchSpec,
    workspace_id: Uuid,
) -> String {
    let exe = shell_single_quote(&executable.to_string_lossy());
    let decoder = shell_single_quote(&decoder.to_string_lossy());
    let database = shell_single_quote(
        &utils::assets::asset_dir()
            .join(utils::assets::DB_FILE_NAME)
            .to_string_lossy(),
    );
    let socket = shell_single_quote(cli_tmux_socket());
    let flags = spec
        .session_args
        .iter()
        .chain(&spec.base_args)
        .map(|arg| shell_single_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r#"if [ -x {exe} ]; then
        {exe} claude-resume {database} "$bc_sid" "$bc_result_dir/result" {decoder} {workspace_id} --queued {socket} "${{TMUX_PANE:-}}" {flags}
        bc_status=$?
        if [ ! -f "$bc_result_dir/confirmed" ] && [ ! -f "$bc_result_dir/blocked" ]; then
            bc_error="Claude resume blocked: the helper exited with status $bc_status. Use Restart to retry."
            printf '%s\n' "$bc_error" >&2
            printf '%s\n' "$bc_error" > "$bc_result_dir/blocked"
        fi
    else
        bc_error='Claude resume blocked: BetterCoding helper is unavailable. Use Restart to retry.'
        printf '%s\n' "$bc_error" >&2
        printf '%s\n' "$bc_error" > "$bc_result_dir/blocked"
    fi"#
    )
}

/// An attempt-private receipt pairs preflight with the exact helper and pane.
#[derive(Debug, Clone)]
pub struct ClaudeResumeAttempt(Arc<ClaudeResumeAttemptInner>);

#[derive(Debug)]
struct ClaudeResumeAttemptInner {
    executable: PathBuf,
    image: Arc<ResumeExecutable>,
    database: PathBuf,
    decoder: PathBuf,
    native_id: String,
    directory: PathBuf,
    workspace_id: Uuid,
    fence: String,
    pty_started: AtomicBool,
}

impl Drop for ClaudeResumeAttemptInner {
    fn drop(&mut self) {
        if !self.directory.join("issued").exists() {
            remove_resume_receipts(&self.directory);
        } else {
            let _ = std::fs::File::create(self.directory.join("abandoned"));
            if self.directory.join("finished").exists() {
                remove_resume_receipts(&self.directory);
            }
        }
    }
}

fn remove_resume_receipts(directory: &Path) {
    for name in [
        "gate",
        "issued",
        "result",
        "blocked",
        "confirmed",
        "finished",
        "abandoned",
    ] {
        let _ = std::fs::remove_file(directory.join(name));
    }
    let _ = std::fs::remove_dir(directory);
}

impl ClaudeResumeAttempt {
    pub fn new(
        pty: &PtyService,
        spec: &CliLaunchSpec,
        native_id: Option<&str>,
        database: &Path,
        decoder: Option<PathBuf>,
        reservation: &WorkspaceSpawnReservation,
    ) -> Result<Option<Self>, PtyError> {
        if !cfg!(target_os = "linux") || spec.program != "claude" {
            return Ok(None);
        }
        let Some(native_id) = native_id else {
            return Ok(None);
        };
        Self::create(pty, native_id, database, decoder, reservation)
            .map(Some)
            .map_err(|error| {
                PtyError::ClaudeResumeBlocked(format!(
                    "Claude resume blocked: {error}. Use Restart to retry."
                ))
            })
    }

    fn create(
        pty: &PtyService,
        native_id: &str,
        database: &Path,
        decoder: Option<PathBuf>,
        reservation: &WorkspaceSpawnReservation,
    ) -> std::io::Result<Self> {
        let image = pty
            .resume_executable()
            .ok_or_else(|| std::io::Error::other("BetterCoding helper is unavailable"))?;
        let executable = image.launch_path();
        let database = std::path::absolute(database)?;
        let decoder = decoder.unwrap_or_default();
        let directory = database.with_file_name(format!("claude-resume-{}", Uuid::new_v4()));
        if [&executable, &database, &decoder, &directory]
            .iter()
            .any(|path| path.to_str().is_none())
        {
            return Err(std::io::Error::other("resume requires UTF-8 paths"));
        }
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory)?;
        let attempt = Self(Arc::new(ClaudeResumeAttemptInner {
            executable,
            image,
            database,
            decoder,
            native_id: native_id.into(),
            directory,
            workspace_id: reservation.workspace_id,
            fence: reservation.fence.clone(),
            pty_started: AtomicBool::new(false),
        }));
        std::fs::File::create_new(attempt.0.directory.join("gate"))?;
        Ok(attempt)
    }

    #[cfg(target_os = "linux")]
    pub fn handover_bootstrap(
        &self,
        spec: &CliLaunchSpec,
        exit: &Path,
        socket: &Path,
        attempt: Uuid,
        binding: Uuid,
        capability: &str,
    ) -> String {
        let permit = [
            "--launch-permit-socket".to_owned(),
            socket.to_string_lossy().into_owned(),
            attempt.to_string(),
            binding.to_string(),
        ];
        let env = cli_bootstrap_environment(spec);
        let command = self.command_with_options(spec, &permit);
        let cap = shell_single_quote(capability);
        let exit = shell_single_quote(&exit.to_string_lossy());
        format!(
            "{env}export BC_HANDOVER_CAPABILITY={cap} BC_HANDOVER_OPERATION_ID=''; {command}; printf 'exited\\n' > {exit}; exec \"${{SHELL:-/bin/sh}}\""
        )
    }

    #[cfg(target_os = "linux")]
    pub fn handover_receipts(&self) -> &Path {
        &self.0.directory
    }

    #[cfg(target_os = "linux")]
    pub async fn handover_agent_running(&self, pane: &str, helper: u32) -> bool {
        self.agent_running(
            cli_tmux_socket(),
            &cli_tmux_session_name(self.0.workspace_id),
            pane,
            helper,
        )
        .await
    }

    #[cfg(target_os = "linux")]
    pub fn pin_handover_helper(
        &self,
        pid: u32,
        start: &str,
    ) -> std::io::Result<std::os::fd::OwnedFd> {
        let fd = pin_handover_helper(pid, start, &self.0.directory.join("result"))?;
        if !self.helper_matches(pid) {
            return Err(std::io::Error::other("handover helper executable mismatch"));
        }
        Ok(fd)
    }

    pub fn pty_started(&self) -> bool {
        self.0.pty_started.load(Ordering::Acquire)
    }

    pub fn discard_unlaunched(&self) {
        remove_resume_receipts(&self.0.directory);
    }

    fn command(&self, spec: &CliLaunchSpec) -> String {
        self.command_with_options(spec, &[])
    }

    fn command_with_options(&self, spec: &CliLaunchSpec, options: &[String]) -> String {
        let inner = &self.0;
        let result = inner.directory.join("result");
        let exe = inner.executable.to_str().unwrap();
        let workspace_id = inner.workspace_id.to_string();
        let _ = std::fs::File::create_new(inner.directory.join("issued"));
        let args = [
            exe,
            CLAUDE_RESUME_COMMAND,
            inner.database.to_str().unwrap(),
            &inner.native_id,
            result.to_str().unwrap(),
            inner.decoder.to_str().unwrap(),
            workspace_id.as_str(),
            &inner.fence,
        ];
        let command = args
            .into_iter()
            .chain([cli_tmux_socket()])
            .map(shell_single_quote)
            .chain([r#""${TMUX_PANE:-}""#.into()])
            .chain(
                options
                    .iter()
                    .chain(&spec.session_args)
                    .chain(&spec.base_args)
                    .map(|arg| shell_single_quote(arg)),
            )
            .collect::<Vec<_>>()
            .join(" ");
        let missing =
            "Claude resume blocked: BetterCoding helper is unavailable. Use Restart to retry.";
        let missing = shell_single_quote(missing);
        let blocked = shell_single_quote(inner.directory.join("blocked").to_str().unwrap());
        format!(
            "if [ -x {} ]; then {command}; else printf '%s\\n' {missing} >&2; printf '%s\\n' {missing} > {blocked}; fi",
            shell_single_quote(exe)
        )
    }

    pub async fn wait(
        &self,
        workspace_id: Uuid,
        pane_id: Option<String>,
    ) -> Result<ConfirmedClaudePane, PtyError> {
        #[cfg(target_os = "linux")]
        let socket = cli_tmux_socket();
        #[cfg(target_os = "linux")]
        let session = cli_tmux_session_name(workspace_id);
        #[cfg(target_os = "linux")]
        let deadline = tokio::time::Instant::now() + CLAUDE_CONFIRMATION_TIMEOUT;
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (workspace_id, pane_id);
            Err(PtyError::ClaudeResumeBlocked(
                "Claude resume requires Linux".into(),
            ))
        }
        #[cfg(target_os = "linux")]
        {
            confirm_before(deadline, async {
            let mut pane_id = pane_id;
            loop {
                let failure =
                    std::fs::read_to_string(self.0.directory.join("blocked")).unwrap_or_default();
                if let Some(reason) = failure.strip_suffix('\n') {
                    return Err(PtyError::ClaudeResumeBlocked(reason.into()));
                }
                let receipt =
                    std::fs::read_to_string(self.0.directory.join("confirmed")).unwrap_or_default();
                if let Some(helper_pid) =
                    receipt.strip_suffix('\n').and_then(|pid| pid.parse().ok())
                {
                    #[cfg(target_os = "linux")]
                    if let Some(start) = process_start(helper_pid) {
                        if pane_id.is_none() {
                            pane_id = process_argv(helper_pid).and_then(|argv| argv.get(9).cloned());
                        }
                        if let Some(id) = &pane_id
                            && self.agent_running(socket, &session, id, helper_pid).await
                            && process_start(helper_pid).as_deref() == Some(&start)
                        {
                            return Ok(ConfirmedClaudePane {
                                pane: id.clone(),
                                helper_pid,
                                start,
                                native_id: self.0.native_id.clone(),
                            });
                        }
                    }
                    #[cfg(target_os = "linux")]
                    if !Path::new(&format!("/proc/{helper_pid}/exe")).exists() {
                        // The helper may have published a specific error just before exiting.
                        let blocked = std::fs::read_to_string(self.0.directory.join("blocked"));
                        let reason = blocked.ok().unwrap_or_else(|| {
                            "Claude resume blocked: the helper exited before confirming Claude in the pane. Use Restart to retry.".into()
                        });
                        return Err(PtyError::ClaudeResumeBlocked(reason.trim_end().into()));
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        }
    }

    #[cfg(target_os = "linux")]
    fn helper_matches(&self, pid: u32) -> bool {
        let result = self.0.directory.join("result");
        process_argv(pid).is_some_and(|argv| {
            argv.get(1).is_some_and(|arg| arg == CLAUDE_RESUME_COMMAND)
                && argv.get(3) == Some(&self.0.native_id)
                && argv.get(4).is_some_and(|arg| Path::new(arg) == result)
                && argv.get(7) == Some(&self.0.fence)
        }) && self.0.image.runs_in(pid)
    }

    #[cfg(target_os = "linux")]
    async fn agent_running(
        &self,
        socket: &str,
        session: &str,
        pane_id: &str,
        helper_pid: u32,
    ) -> bool {
        let Some(pane_pid) = exact_cli_pane_pid(socket, session, pane_id).await else {
            return false;
        };
        let Some(listing) = process_listing().await else {
            return false;
        };
        let live_parent = |pid| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| parse_proc_stat(&stat))
                .filter(|(_, comm)| !comm.ends_with(" <defunct>"))
                .map(|(parent, _)| parent)
        };
        let ancestor = |descendant, ancestor| {
            let mut visited = HashSet::new();
            let mut next = Some(descendant);
            while let Some(pid) = next.filter(|pid| *pid > 0 && visited.insert(*pid)) {
                if pid == ancestor {
                    return true;
                }
                next = live_parent(pid);
            }
            false
        };
        let Some(helper_session) = process_session(helper_pid) else {
            return false;
        };
        if !ancestor(helper_pid, pane_pid) || !self.helper_matches(helper_pid) {
            return false;
        }
        let pinned = helper_pinned_pids(helper_pid);
        pane_subtree_program_pids(&listing, helper_pid, "claude")
            .into_iter()
            .any(|child| {
                child != helper_pid
                    && ancestor(child, helper_pid)
                    && pinned.contains(&child)
                    && process_session(child) == Some(helper_session)
                    && is_native_claude(child, &self.0.native_id)
            })
    }
}

/// Bound a server-side wait for the helper's confirmation.
#[cfg(target_os = "linux")]
async fn confirm_before<T>(
    deadline: tokio::time::Instant,
    confirmation: impl std::future::Future<Output = Result<T, PtyError>>,
) -> Result<T, PtyError> {
    let pending = || {
        Err(PtyError::ClaudeResumeBusy(
            "Claude resume pending: the launch has yet to confirm. Reopen the terminal to check its status.".into(),
        ))
    };
    match tokio::time::timeout_at(deadline, confirmation).await {
        // A confirmation that completes after the deadline does not count.
        Ok(Ok(_)) if tokio::time::Instant::now() >= deadline => pending(),
        Ok(result) => result,
        Err(_) => pending(),
    }
}

#[cfg(target_os = "linux")]
fn helper_pinned_pids(helper_pid: u32) -> HashSet<u32> {
    std::fs::read_dir(format!("/proc/{helper_pid}/fdinfo"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            std::fs::read_to_string(entry.path())
                .ok()?
                .lines()
                .find_map(|line| line.strip_prefix("Pid:\t")?.parse().ok())
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub struct ConfirmedClaudePane {
    pane: String,
    helper_pid: u32,
    start: String,
    native_id: String,
}

#[derive(PartialEq, Eq)]
pub enum ClaudePaneResume {
    Unguarded,
    Pending,
    Confirmed,
    /// A helper from an earlier BetterCoding build runs in the pane without a confirmed Claude.
    EarlierBuild,
}

/// Find the live helper in its own pane even when another pane has focus.
/// An unreadable session cannot prove a fresh pane.
pub async fn workspace_claude_resume(
    target: &CliTmuxTarget,
    native_id: Option<&str>,
    pty: &PtyService,
) -> Option<ClaudePaneResume> {
    #[cfg(target_os = "linux")]
    {
        let output = run_cli_tmux(&[
            "-L",
            &target.socket,
            "list-panes",
            "-s",
            "-t",
            &target.session_name,
            "-F",
            "#{session_name}\t#{pane_id}\t#{pane_pid}",
        ])
        .await
        .ok()?;
        let output = String::from_utf8_lossy(&output.stdout);
        let mut rows = output.lines().peekable();
        rows.peek()?;
        let mut state = ClaudePaneResume::Unguarded;
        for row in rows {
            let (pane_state, _) = read_claude_pane(target, row, native_id, pty)?;
            if pane_state != ClaudePaneResume::Unguarded {
                if state != ClaudePaneResume::Unguarded {
                    return Some(ClaudePaneResume::Pending);
                }
                state = pane_state;
            }
        }
        Some(state)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (target, native_id, pty);
        Some(ClaudePaneResume::Unguarded)
    }
}

/// Verify the pinned Claude in the pane that receives terminal input.
pub async fn confirmed_claude_pane(
    target: &CliTmuxTarget,
    native_id: &str,
    pty: &PtyService,
) -> Option<String> {
    selected_confirmed_claude_pane(target, native_id, pty)
        .await
        .map(|confirmed| confirmed.pane)
}

pub async fn selected_confirmed_claude_pane(
    target: &CliTmuxTarget,
    native_id: &str,
    pty: &PtyService,
) -> Option<ConfirmedClaudePane> {
    #[cfg(target_os = "linux")]
    {
        let (pane, root) = selected_cli_pane(target).await?;
        read_claude_pane(
            target,
            &format!("{}\t{pane}\t{root}", target.session_name),
            Some(native_id),
            pty,
        )?
        .1
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (target, native_id, pty);
        None
    }
}

#[cfg(target_os = "linux")]
fn read_claude_pane(
    target: &CliTmuxTarget,
    row: &str,
    native_id: Option<&str>,
    pty: &PtyService,
) -> Option<(ClaudePaneResume, Option<ConfirmedClaudePane>)> {
    use std::os::unix::fs::MetadataExt;
    let mut fields = row.split('\t');
    if fields.next()? != target.session_name {
        return None;
    }
    let pane = fields.next()?;
    pane.strip_prefix('%')?.parse::<u32>().ok()?;
    let root = fields.next()?.parse().ok()?;
    let executable = pty.resume_executable()?.image.metadata().ok()?;
    let workspace_id = target.workspace_id.to_string();
    let mut state = ClaudePaneResume::Unguarded;
    let mut confirmed = None;
    for pid in std::iter::once(root).chain(descendant_pids(root)) {
        let Some(argv) = process_argv(pid) else {
            continue;
        };
        if argv.get(1).is_none_or(|arg| arg != CLAUDE_RESUME_COMMAND) {
            continue;
        }
        let info = std::fs::metadata(format!("/proc/{pid}/exe")).ok()?;
        let current_executable = (info.dev(), info.ino()) == (executable.dev(), executable.ino());
        let matching_pane = argv.get(6) == Some(&workspace_id)
            && argv.get(8) == Some(&target.socket)
            && argv.get(9).is_some_and(|arg| arg == pane);
        if !current_executable && !matching_pane {
            continue;
        }
        if !matching_pane || state != ClaudePaneResume::Unguarded {
            return Some((ClaudePaneResume::Pending, None));
        }
        // A helper from before a restart onto a new build blocks until it proves its Claude.
        state = if current_executable {
            ClaudePaneResume::Pending
        } else {
            ClaudePaneResume::EarlierBuild
        };
        if let Some(native_id) = native_id
            && argv.get(3).is_some_and(|arg| arg == native_id)
            && let Some(start) = process_start(pid)
            && let Some(session) = process_session(pid)
        {
            let descendants = descendant_pids(pid);
            if helper_pinned_pids(pid).into_iter().any(|child| {
                descendants.contains(&child)
                    && process_session(child) == Some(session)
                    && is_native_claude(child, native_id)
            }) {
                state = ClaudePaneResume::Confirmed;
                confirmed = Some(ConfirmedClaudePane {
                    pane: pane.to_owned(),
                    helper_pid: pid,
                    start,
                    native_id: native_id.to_owned(),
                });
            }
        }
    }
    Some((state, confirmed))
}

impl crate::LocalDeployment {
    /// Validate and start Antigravity with the pane's working directory and environment.
    pub fn dispatch_agy_pane_launch() {
        let mut args = std::env::args_os().skip(1);
        if args.next().as_deref() != Some(std::ffi::OsStr::new(AGY_LAUNCH_COMMAND)) {
            return;
        }
        let mut receipt = None;
        let mut launch_possible = false;
        let result = (|| -> anyhow::Result<()> {
            let (Some(program), Some(model), Some(permit), Some(prompt_file), None) = (
                args.next(),
                args.next(),
                args.next(),
                args.next(),
                args.next(),
            ) else {
                anyhow::bail!("Missing Antigravity launch parameters");
            };
            let permit: CliLaunchPermit = serde_json::from_str(
                permit
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("Invalid launch permit"))?,
            )?;
            receipt = Some(
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&permit.receipt)?,
            );
            let prompt_file = (!prompt_file.is_empty()).then(|| PathBuf::from(prompt_file));
            let model = model
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("Invalid Antigravity model"))?;
            #[cfg(unix)]
            let mut signals = None;
            let mut child = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(start_agy_pane(
                    Path::new(&program),
                    model,
                    &permit,
                    prompt_file.as_deref(),
                    &mut launch_possible,
                    async |command: &mut std::process::Command| {
                        #[cfg(unix)]
                        {
                            let relay = PaneChildSignals::install(false)?;
                            relay.configure(command);
                            signals = Some(relay);
                        }
                        command.spawn()
                    },
                ))?;
            if let Some(file) = receipt.take() {
                let _ = serde_json::to_writer(file, &AgyPaneReceipt::Started);
            }
            #[cfg(unix)]
            signals
                .expect("a successful pane spawn installs the signal relay")
                .wait(&mut child)?;
            #[cfg(not(unix))]
            child.wait()?;
            Ok(())
        })();
        if let Err(error) = result {
            let message = format!(
                "Antigravity launch failed: {error}. Check the terminal before retrying. Any parked prompt remains saved."
            );
            eprintln!("{message}");
            if let Some(file) = receipt {
                let status = if launch_possible {
                    AgyPaneReceipt::Uncertain
                } else {
                    AgyPaneReceipt::Rejected(message)
                };
                let _ = serde_json::to_writer(file, &status);
            }
            std::process::exit(1);
        }
        std::process::exit(0);
    }

    /// Dispatch before initializing the server, Tauri, or a multithreaded runtime.
    pub fn dispatch_claude_resume(init_warnings: impl FnOnce()) {
        dispatch_claude_resume(init_warnings);
    }
}

async fn start_agy_pane(
    program: &Path,
    model: &str,
    permit: &CliLaunchPermit,
    prompt_file: Option<&Path>,
    launch_possible: &mut bool,
    spawn: impl AsyncFnOnce(&mut std::process::Command) -> std::io::Result<std::process::Child>,
) -> anyhow::Result<std::process::Child> {
    use db::models::{
        execution_process::{AntigravityContinuation, ExecutionProcess},
        session::Session,
    };
    use executors::executors::antigravity::{self, CLI_PROMPT_FLAG};
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    anyhow::ensure!(
        program.is_absolute() && permit.database.is_absolute(),
        "Invalid Antigravity launch paths"
    );
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&permit.database)
                .busy_timeout(std::time::Duration::from_secs(2)),
        )
        .await?;
    anyhow::ensure!(
        WorkspaceSpawnReservation::valid_cli_expiry(&pool, permit.workspace_id, &permit.fence)
            .await?
            .is_some(),
        "The Antigravity launch reservation expired"
    );
    antigravity::validate_launch(program, model, &std::env::current_dir()?, |_| {}).await?;
    let mut command = std::process::Command::new(program);
    command.args(["--model", model]);
    if let Some(id) = &permit.resume_id {
        anyhow::ensure!(
            prompt_file.is_none(),
            "A parked prompt needs manual delivery after resume"
        );
        command.args(["--conversation", id]);
    }
    let prompt = prompt_file.map(std::fs::read_to_string).transpose()?;
    if let Some(prompt) = &prompt {
        antigravity::validate_cli_prompt(prompt)?;
        command.arg(format!("{CLI_PROMPT_FLAG}={}", prompt.trim()));
    }

    // The writer lock keeps the continuation reads and binding write consistent.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    anyhow::ensure!(
        Session::find_by_id(&pool, permit.session_id)
            .await?
            .is_some_and(|session| {
                session.workspace_id == permit.workspace_id
                    && session.executor.as_deref() == Some("ANTIGRAVITY")
            }),
        "The Antigravity session changed"
    );
    anyhow::ensure!(
        !ExecutionProcess::has_running_coding_agent_for_session(&pool, permit.session_id).await?,
        "A managed run still owns the conversation"
    );
    let bound_via = match (
        ExecutionProcess::antigravity_continuation(&pool, permit.session_id).await?,
        &permit.resume_id,
    ) {
        (
            AntigravityContinuation::Verified {
                id,
                model: verified_model,
            },
            Some(expected),
        ) if &id == expected && verified_model == model => CliPaneBoundVia::CliResume,
        (AntigravityContinuation::FirstTurn, None) if prompt.is_none() => CliPaneBoundVia::CliFresh,
        (AntigravityContinuation::PendingCliFirstTurn, None) if prompt.is_some() => {
            let parked = Session::peek_pending_cli_prompt(&pool, permit.session_id).await?;
            anyhow::ensure!(
                parked.as_deref().map(str::trim) == prompt.as_deref().map(str::trim),
                "The parked prompt changed"
            );
            CliPaneBoundVia::CliFresh
        }
        _ => anyhow::bail!("{}", antigravity::UNVERIFIED_CONVERSATION),
    };
    anyhow::ensure!(
        WorkspaceSpawnReservation::renew_cli(&mut *tx, permit.workspace_id, &permit.fence)
            .await?
            .is_some(),
        "The Antigravity launch reservation expired"
    );
    // Record uncertainty before spawn. A lost helper receipt cannot erase this evidence.
    CliPaneBinding::record_launch_in(
        &mut tx,
        permit.workspace_id,
        permit.session_id,
        None,
        bound_via,
    )
    .await?;
    *launch_possible = true;
    tx.commit().await?;
    let child = spawn(&mut command).await?;
    if let Some(path) = prompt_file {
        let _ = std::fs::remove_file(path);
    }
    Ok(child)
}

fn dispatch_claude_resume(init_warnings: impl FnOnce()) {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(CLAUDE_RESUME_COMMAND)) {
        return;
    }
    init_warnings();
    #[cfg(target_os = "linux")]
    {
        let args = args.collect::<Vec<_>>();
        let result = args.get(2).map(Path::new);
        match run_claude_resume(&args) {
            Ok(status) => std::process::exit(status),
            Err(error) => {
                if error.is::<ClaudeIdentityLost>() {
                    // The confirmed attempt may already be cleaned up. Do not write another receipt.
                    eprintln!("{error}. Use Restart to retry.");
                    std::process::exit(CLAUDE_RESUME_BLOCKED);
                }
                let message = format!("Claude resume blocked: {error}. Use Restart to retry.");
                eprintln!("{message}");
                if let Some(result) =
                    result.filter(|path| path.file_name().is_some_and(|name| name == "result"))
                    && let Ok(mut file) = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(result.with_file_name("blocked"))
                {
                    let _ = writeln!(file, "{message}");
                    if let Some(directory) = result.parent() {
                        finish_resume_receipts(directory);
                    }
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    eprintln!("Claude resume blocked: the helper requires Linux. Use Restart to retry.");
    std::process::exit(CLAUDE_RESUME_BLOCKED);
}

pub fn handover_permit_request(attempt: Uuid, binding: Uuid) -> String {
    format!("{attempt} {binding}\n")
}

#[cfg(target_os = "linux")]
fn wait_for_handover_permit(
    path: &Path,
    attempt: Uuid,
    binding: Uuid,
) -> anyhow::Result<(
    std::os::unix::net::UnixStream,
    chrono::DateTime<chrono::Utc>,
)> {
    use std::os::unix::net::UnixStream;

    use anyhow::Context;

    let exchange = || -> std::io::Result<_> {
        let mut stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
        let request = handover_permit_request(attempt, binding);
        stream.write_all(request.as_bytes())?;
        let mut reply = vec![0; request.len()];
        stream.read_exact(&mut reply)?;
        let mut timestamp = [0; 8];
        stream.read_exact(&mut timestamp)?;
        stream.set_nonblocking(true)?;
        Ok((
            stream,
            reply == request.as_bytes(),
            i64::from_be_bytes(timestamp),
        ))
    };
    let (stream, matched, timestamp) =
        exchange().context("handover launch permit closed or unavailable")?;
    anyhow::ensure!(
        matched,
        "handover launch permit names a different attempt or binding"
    );
    let granted_at = chrono::DateTime::from_timestamp_millis(timestamp)
        .ok_or_else(|| anyhow::anyhow!("invalid handover launch permit timestamp"))?;
    Ok((stream, granted_at))
}

#[cfg(target_os = "linux")]
fn run_claude_resume(args: &[std::ffi::OsString]) -> anyhow::Result<i32> {
    use std::os::unix::process::ExitStatusExt;

    use utils::claude_transcript_restore::{ConversationLock, RestoreError};

    let [
        database,
        native_id,
        result,
        decoder,
        workspace_id,
        fence,
        socket,
        pane,
        flags @ ..,
    ] = args
    else {
        anyhow::bail!("missing helper arguments, including the tmux socket or --diagnostic");
    };
    let (permit, flags) = match flags {
        [option, path, attempt, binding, flags @ ..] if option == "--launch-permit-socket" => {
            let uuid = |value: &std::ffi::OsString| {
                value
                    .to_str()
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .ok_or_else(|| anyhow::anyhow!("invalid handover permit identity"))
            };
            (
                Some((Path::new(path), uuid(attempt)?, uuid(binding)?)),
                flags,
            )
        }
        [option, ..] if option == "--launch-permit-socket" => {
            anyhow::bail!("missing handover permit arguments");
        }
        _ => (None, flags),
    };
    let socket = socket
        .to_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing tmux socket"))?;
    let pane = pane
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("invalid tmux pane"))?;
    let diagnostic = socket == "--diagnostic" && pane.is_empty();
    anyhow::ensure!(
        diagnostic
            || (socket != "--diagnostic"
                && pane
                    .strip_prefix('%')
                    .is_some_and(|id| id.parse::<u32>().is_ok())),
        "missing exact tmux pane"
    );
    let native_id = native_id
        .to_str()
        .filter(|value| Uuid::parse_str(value).is_ok_and(|id| id.to_string() == *value))
        .ok_or_else(|| anyhow::anyhow!("conversation ID must be a canonical lowercase UUID"))?;
    let database = Path::new(database);
    let workspace = workspace_id
        .to_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| anyhow::anyhow!("invalid workspace reservation ID"))?;
    let fence = fence
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("invalid workspace reservation fence"))?;
    anyhow::ensure!(
        permit.is_none() || (!diagnostic && fence != "--queued"),
        "handover requires its own pane reservation"
    );
    let queued_attempt = if fence == "--queued" {
        anyhow::ensure!(!diagnostic, "queued resume requires a pane");
        helper_in_pane(socket, pane, workspace)?;
        let attempt = Path::new(result)
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .and_then(|name| name.rsplit_once('.'))
            .and_then(|(_, id)| Uuid::parse_str(id).ok())
            .ok_or_else(|| anyhow::anyhow!("missing queued resume attempt ID"))?;
        let ready = database
            .with_file_name("cli-resume-ready")
            .join(queued_resume_ready_name(workspace));
        let directory = queued_resume_directory(&ready, attempt);
        anyhow::ensure!(
            Path::new(result) == directory.join("result"),
            "invalid queued resume receipt path"
        );
        let consumed = std::fs::read_to_string(directory.join("consumed"))?;
        let receipt: Vec<_> = consumed.split_whitespace().collect();
        anyhow::ensure!(
            matches!(receipt.as_slice(), [_, id, binding, waiter]
            if *id == native_id && Uuid::parse_str(binding).ok() == Some(attempt) && Uuid::parse_str(waiter).is_ok())
                && !directory.join("expired").try_exists()?,
            "queued resume signal expired or did not match this attempt"
        );
        let consumer = std::fs::read_to_string(directory.join("consumer"))?;
        let mut fields = consumer.split_whitespace();
        anyhow::ensure!(
            fields.next() == receipt.get(3).copied() && fields.next() == Some(pane),
            "queued resume signal names a different pane"
        );
        let helper = std::process::id();
        let start = process_start(helper)
            .ok_or_else(|| anyhow::anyhow!("could not identify the queued resume helper"))?;
        write_private_file(
            &directory.join("helper.tmp"),
            format!("{helper} {start}\n").as_bytes(),
        )?;
        std::fs::rename(directory.join("helper.tmp"), directory.join("helper"))?;
        Some(attempt)
    } else {
        None
    };
    let queued_reservation;
    let fence = if let Some(attempt) = queued_attempt {
        use db::models::{
            cli_pane_binding::CliPaneBinding, execution_process::ExecutionProcess,
            workspace_spawn_reservation::SpawnReservationHolder,
        };

        queued_reservation = read_resume_database(database, false, |pool| async move {
            let reservation =
                WorkspaceSpawnReservation::acquire(&pool, workspace, SpawnReservationHolder::Cli)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("another writer is starting"))?;
            let check = async {
                let binding = CliPaneBinding::find_active_for_workspace(&pool, workspace)
                    .await?
                    .filter(|binding| {
                        binding.id == attempt
                            && binding.claude_session_id.as_deref() == Some(native_id)
                    })
                    .ok_or_else(|| anyhow::anyhow!("queued resume binding is no longer active"))?;
                anyhow::ensure!(
                    !ExecutionProcess::has_running_coding_agent_for_session(
                        &pool,
                        binding.session_id
                    )
                    .await?,
                    "an executor still owns the conversation"
                );
                Ok::<(), anyhow::Error>(())
            }
            .await;
            if let Err(error) = check {
                WorkspaceSpawnReservation::release(&pool, workspace, &reservation.fence).await?;
                return Err(error);
            }
            Ok(reservation)
        })?;
        queued_reservation.fence.as_str()
    } else {
        fence
    };
    let release = || {
        read_resume_database(database, false, |pool| async move {
            let released = WorkspaceSpawnReservation::release_cli(&pool, workspace, fence).await?;
            anyhow::ensure!(released, "CLI writer reservation expired or changed owner");
            Ok(())
        })
    };
    let done = &AtomicBool::new(false);
    let lost = &AtomicBool::new(false);
    let mut confirmed = false;
    let run = thread::scope(|scope| {
        let renew = scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                let result = read_resume_database(database, false, |pool| async move {
                    let renewed =
                        WorkspaceSpawnReservation::renew_cli(&pool, workspace, fence).await?;
                    anyhow::ensure!(
                        renewed.is_some(),
                        "CLI writer reservation expired or changed owner"
                    );
                    Ok(())
                });
                if let Err(error) = result {
                    if !done.load(Ordering::Acquire) {
                        lost.store(true, Ordering::Release);
                        tracing::warn!(%error, "Claude helper lost its writer reservation");
                    }
                    break;
                }
                thread::park_timeout(std::time::Duration::from_secs(5));
            }
        });
        let launch = (|| {
            let home = std::env::var_os("HOME")
                .filter(|path| !path.is_empty())
                .ok_or_else(|| anyhow::anyhow!("HOME is missing"))?;
            let config = std::env::var_os("CLAUDE_CONFIG_DIR");
            let cwd = std::env::current_dir()?;
            let attempt_dir = Path::new(result)
                .parent()
                .ok_or_else(|| anyhow::anyhow!("missing attempt directory"))?;
            read_resume_database(database, true, |pool| async move {
                let mut connection = pool.acquire().await?;
                valid_resume_reservation(&mut connection, workspace, fence).await
            })?;
            if !diagnostic {
                helper_in_pane(socket, pane, workspace)?;
            }
            let lock = ConversationLock::acquire(
                Path::new(&home),
                config.as_deref().map(Path::new),
                &cwd,
                native_id,
                unsafe { libc::geteuid() },
            );
            let lock = match lock {
                Ok(lock) => Some(lock),
                Err(RestoreError::NoStore) => None,
                Err(error) => return Err(error.into()),
            };
            let activity = (|| {
                use std::{cell::RefCell, io::Read};

                let grant = RefCell::new(None::<std::os::unix::net::UnixStream>);
                let check_permit = |ready, spawned| -> anyhow::Result<bool> {
                    let mut grant = grant.borrow_mut();
                    let Some(stream) = grant.as_mut() else {
                        return Ok(true);
                    };
                    let mut byte = 0;
                    let result = match stream.read(std::slice::from_mut(&mut byte)) {
                        // After durable consumption and spawn, a disconnected server leaves
                        // the verified child for reconciliation. Only an explicit revocation kills it.
                        Ok(0) if spawned => {
                            grant.take();
                            return Ok(ready);
                        }
                        Ok(1) if ready && byte == b'+' => true,
                        Ok(1) => anyhow::bail!("handover launch permit revoked"),
                        Ok(_) => {
                            anyhow::bail!("handover launch permit closed before Claude started")
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
                        Err(error) => return Err(error.into()),
                    };
                    if result {
                        grant.take();
                    }
                    Ok(result)
                };
                let hint = read_resume_database(database, true, |pool| async move {
                    let rows = db::models::cli_native_file::CliNativeFile::list_latest_by_sid(
                        &pool, native_id,
                    )
                    .await?;
                    match rows.as_slice() {
                        [] => Ok(None),
                        [row] => Ok(Some(Path::new(&row.dir_path).join(&row.file_name))),
                        _ => anyhow::bail!("multiple inventory paths for the conversation"),
                    }
                })?;
                // Adopt children that outlive a decoder or launcher, including detached children.
                if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                if let Some(lock) = &lock {
                    // The server resolved the decoder. The pane PATH never chooses it.
                    lock.prepare(hint.as_deref(), Path::new(decoder))?;
                } else if hint.is_some() {
                    anyhow::bail!("inventory conflicts with the absent Claude projects store");
                }

                supervise_claude_child(
                    flags,
                    native_id,
                    !diagnostic,
                    permit.is_some(),
                    |command| {
                        // The read-only check keeps the helper out of the writer queue for a lost fence.
                        read_resume_database(database, true, |pool| async move {
                            let mut connection = pool.acquire().await?;
                            valid_resume_reservation(&mut connection, workspace, fence).await
                        })?;
                        let mut receipt = std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(result)?;
                        writeln!(receipt, "{}", std::process::id())?;
                        drop(receipt);
                        let granted_at = if let Some((path, attempt, binding)) = permit {
                            let (stream, granted_at) =
                                wait_for_handover_permit(path, attempt, binding)?;
                            grant.replace(Some(stream));
                            check_permit(false, false)?;
                            Some(granted_at)
                        } else {
                            None
                        };
                        let _gate = resume_start_gate(attempt_dir, 0)?;
                        if !diagnostic {
                            helper_in_pane(socket, pane, workspace)?;
                        }
                        read_resume_database(database, false, |pool| async move {
                            // Release and takeover also write this database. Keep the writer lock
                            // from the final check until the child has crossed exec.
                            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
                            let expiry =
                                valid_resume_reservation(&mut tx, workspace, fence).await?;
                            if let (Some((_, attempt, binding)), Some(granted_at)) =
                                (permit, granted_at)
                            {
                                let current = db::models::session_handover::SessionHandover::consume_fallback_permit(
                                    &mut tx, workspace, attempt, binding, native_id, granted_at,
                                ).await?;
                                anyhow::ensure!(
                                    current,
                                    "handover launch permit no longer matches the binding"
                                );
                                check_permit(false, false)?;
                            }
                            if let Some(attempt) = queued_attempt {
                                let current = sqlx::query_scalar::<_, bool>(
                                    "SELECT EXISTS (SELECT 1 FROM cli_pane_bindings WHERE id = ? AND workspace_id = ? AND claude_session_id = ? AND released_at IS NULL)",
                                )
                                .bind(attempt).bind(workspace).bind(native_id)
                                .fetch_one(&mut *tx).await?;
                                anyhow::ensure!(
                                    current,
                                    "queued resume binding is no longer active"
                                );
                            }
                            anyhow::ensure!(
                                !lost.load(Ordering::Acquire),
                                "CLI writer reservation expired or changed owner"
                            );
                            anyhow::ensure!(
                                chrono::Utc::now() < expiry,
                                "CLI writer reservation expired before Claude could start"
                            );
                            let child = command.spawn()?;
                            if let Err(error) = tx.commit().await {
                                if permit.is_some() {
                                    return Err(error.into());
                                }
                                tracing::warn!(%error, "could not close the Claude spawn transaction cleanly");
                            }
                            Ok(child)
                        })
                    },
                    |ready| {
                        anyhow::ensure!(
                            !lost.load(Ordering::Acquire),
                            "CLI writer reservation expired or changed owner"
                        );
                        Ok(check_permit(ready, true)?
                            && ready
                            && !diagnostic
                            && helper_in_pane(socket, pane, workspace)?)
                    },
                    || {
                        done.store(true, Ordering::Release);
                        renew.thread().unpark();
                        if permit.is_none() {
                            release()?;
                        }
                        writeln!(
                            std::fs::File::create_new(attempt_dir.join("confirmed"))?,
                            "{}",
                            std::process::id()
                        )?;
                        confirmed = true;
                        if permit.is_none() {
                            finish_resume_receipts(attempt_dir);
                        }
                        Ok(())
                    },
                )
            })();
            if activity.is_err() || !confirmed {
                reap_failed_resume();
            }
            drop(lock);
            activity
        })();
        done.store(true, Ordering::Release);
        renew.thread().unpark();
        launch
    });
    if !confirmed && let Err(error) = release() {
        tracing::warn!(%error, "could not release the Claude helper reservation");
    }
    // Handover writes `finished` at exit, including when a confirmed Claude loses its identity.
    if confirmed
        && permit.is_some()
        && (run.is_ok()
            || run
                .as_ref()
                .is_err_and(|error| error.is::<ClaudeIdentityLost>()))
    {
        let attempt_dir = Path::new(result)
            .parent()
            .expect("validated attempt directory");
        finish_resume_receipts(attempt_dir);
    }
    let status = run?;
    anyhow::ensure!(
        confirmed || diagnostic,
        "the helper exited before confirming Claude in the pane"
    );
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

#[cfg(target_os = "linux")]
fn helper_in_pane(socket: &str, pane: &str, workspace: Uuid) -> anyhow::Result<bool> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let output = runtime
        .block_on(run_cli_tmux(&[
            "-L",
            socket,
            "display-message",
            "-p",
            "-t",
            pane,
            "#{session_name}\t#{pane_id}\t#{pane_pid}",
        ]))
        .map_err(|_| anyhow::anyhow!("could not verify the Claude helper pane"))?;
    let output = String::from_utf8_lossy(&output.stdout);
    let mut fields = output.trim_end().split('\t');
    let session = cli_tmux_session_name(workspace);
    anyhow::ensure!(
        fields.next() == Some(session.as_str()) && fields.next() == Some(pane),
        "Claude helper is outside the attempt pane"
    );
    let root = fields
        .next()
        .and_then(|word| word.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("could not read the attempt pane process"))?;
    let helper = std::process::id();
    anyhow::ensure!(
        root == helper || descendant_pids(root).contains(&helper),
        "Claude helper is outside the attempt pane"
    );
    Ok(true)
}

#[cfg(target_os = "linux")]
fn finish_resume_receipts(directory: &Path) {
    let _ = std::fs::File::create(directory.join("finished"));
    if directory.join("abandoned").exists() {
        remove_resume_receipts(directory);
    }
}

#[cfg(target_os = "linux")]
async fn valid_resume_reservation(
    connection: &mut sqlx::SqliteConnection,
    workspace_id: Uuid,
    fence: &str,
) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
    WorkspaceSpawnReservation::valid_cli_expiry(connection, workspace_id, fence)
        .await?
        .ok_or_else(|| anyhow::anyhow!("CLI writer reservation expired or changed owner"))
}

#[cfg(target_os = "linux")]
fn read_resume_database<T, F: std::future::Future<Output = anyhow::Result<T>>>(
    database: &Path,
    read_only: bool,
    read: impl FnOnce(sqlx::SqlitePool) -> F,
) -> anyhow::Result<T> {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        anyhow::ensure!(
            database.is_absolute(),
            "inventory database path must be absolute"
        );
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(database)
                    .busy_timeout(std::time::Duration::from_secs(30))
                    .read_only(read_only),
            )
            .await?;
        let result = read(pool.clone()).await;
        pool.close().await;
        result
    })
}

#[cfg(target_os = "linux")]
fn probe_confirmation_before(
    deadline: Option<Instant>,
    now: impl Fn() -> Instant,
    probe: impl FnOnce() -> anyhow::Result<bool>,
) -> anyhow::Result<bool> {
    let check = || {
        anyhow::ensure!(
            deadline.is_none_or(|deadline| now() < deadline),
            "Claude confirmation deadline expired"
        );
        Ok(())
    };
    check()?;
    let ready = probe()?;
    check()?;
    Ok(ready)
}

// Each pane helper installs these dispositions in its own process.
#[cfg(unix)]
struct PaneChildSignals {
    blocked: libc::sigset_t,
    original: libc::sigset_t,
}

#[cfg(unix)]
impl PaneChildSignals {
    const PANE_SIGNALS: [libc::c_int; 4] =
        [libc::SIGHUP, libc::SIGTERM, libc::SIGINT, libc::SIGQUIT];
    const STOP_SIGNALS: [libc::c_int; 2] = [libc::SIGHUP, libc::SIGTERM];

    extern "C" fn relay(signal: libc::c_int) {
        // The foreground process group already delivers INT and QUIT to the child.
        if matches!(signal, libc::SIGHUP | libc::SIGTERM | libc::SIGUSR1) {
            PANE_CHILD_PENDING_SIGNALS.fetch_or(1 << signal, Ordering::Relaxed);
        }
    }

    fn check(result: libc::c_int) -> std::io::Result<()> {
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn install(handover: bool) -> std::io::Result<Self> {
        // Block delivery across spawn and registration. Caught dispositions reset at exec.
        let mut blocked = unsafe { std::mem::zeroed::<libc::sigset_t>() };
        let mut original = unsafe { std::mem::zeroed::<libc::sigset_t>() };
        Self::check(unsafe { libc::sigemptyset(&mut blocked) })?;
        for signal in Self::PANE_SIGNALS {
            Self::check(unsafe { libc::sigaddset(&mut blocked, signal) })?;
        }
        Self::check(unsafe { libc::sigprocmask(libc::SIG_BLOCK, &blocked, &mut original) })?;
        let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
        action.sa_sigaction = Self::relay as *const () as usize;
        action.sa_flags = libc::SA_RESTART;
        Self::check(unsafe { libc::sigemptyset(&mut action.sa_mask) })?;
        for signal in Self::PANE_SIGNALS
            .into_iter()
            .chain(handover.then_some(libc::SIGUSR1))
        {
            Self::check(unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) })?;
        }
        Ok(Self { blocked, original })
    }

    fn configure(&self, command: &mut std::process::Command) {
        use std::os::unix::process::CommandExt;

        let original = self.original;
        // Inherit the foreground group and terminal descriptors unchanged.
        unsafe {
            command.pre_exec(move || {
                Self::check(libc::sigprocmask(
                    libc::SIG_SETMASK,
                    &original,
                    std::ptr::null_mut(),
                ))
            });
        }
    }

    fn unblock(&self) -> std::io::Result<()> {
        Self::check(unsafe {
            libc::sigprocmask(libc::SIG_UNBLOCK, &self.blocked, std::ptr::null_mut())
        })
    }

    fn take_stop(signal: libc::c_int) -> bool {
        PANE_CHILD_PENDING_SIGNALS.fetch_and(!(1 << signal), Ordering::Relaxed) & (1 << signal) != 0
    }

    fn wait(&self, child: &mut std::process::Child) -> std::io::Result<std::process::ExitStatus> {
        self.unblock()?;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            for signal in Self::STOP_SIGNALS {
                if Self::take_stop(signal) {
                    // The unreaped direct child pins this PID until the next wait.
                    unsafe { libc::kill(child.id() as libc::pid_t, signal) };
                }
            }
            thread::sleep(std::time::Duration::from_millis(25));
        }
    }
}

#[cfg(unix)]
static PANE_CHILD_PENDING_SIGNALS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

#[cfg(target_os = "linux")]
fn supervise_claude_child(
    flags: &[std::ffi::OsString],
    native_id: &str,
    require_confirmation: bool,
    handover: bool,
    spawn: impl FnOnce(&mut std::process::Command) -> anyhow::Result<std::process::Child>,
    mut probe_confirmation: impl FnMut(bool) -> anyhow::Result<bool>,
    mut confirm: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<std::process::ExitStatus> {
    use anyhow::Context;

    let signals = PaneChildSignals::install(handover)?;
    let mut command = std::process::Command::new("claude");
    command.args(flags).args(["--resume", native_id]);
    signals.configure(&mut command);
    let mut child = spawn(&mut command)?;
    let launcher_pid = child.id();
    let confirmation_deadline = Instant::now() + CLAUDE_CONFIRMATION_TIMEOUT;
    let mut confirmed = false;
    // The unreaped launcher pins its PID. Its pidfd wakes the wait when it exits.
    let launcher_fd = signals.unblock().and_then(|()| open_pidfd(launcher_pid));
    let launcher_fd = match launcher_fd {
        Ok(fd) => fd,
        Err(error) => {
            reap_failed_resume();
            return Err(error.into());
        }
    };

    let mut native = HashMap::new();
    let mut native_status = None;
    let mut mismatch_since: Option<Instant> = None;
    let result = (|| loop {
        anyhow::ensure!(
            PANE_CHILD_PENDING_SIGNALS.load(Ordering::Relaxed) & (1 << libc::SIGUSR1) == 0,
            "handover launch permit revoked"
        );
        let launcher_status = child.try_wait()?;
        for pid in descendant_pids(std::process::id()) {
            if let std::collections::hash_map::Entry::Vacant(entry) = native.entry(pid)
                && is_native_claude(pid, native_id)
            {
                let fd = match open_pidfd(pid) {
                    Ok(fd) => fd,
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => continue,
                    Err(error) => return Err(error).context("could not pin native Claude"),
                };
                if pidfd_exited(&fd) || !is_native_claude(pid, native_id) {
                    continue;
                }
                anyhow::ensure!(
                    process_session(pid) == process_session(std::process::id()),
                    "native Claude left the helper session"
                );
                entry.insert(fd);
            }
        }
        for signal in PaneChildSignals::STOP_SIGNALS {
            if !PaneChildSignals::take_stop(signal) {
                continue;
            }
            if launcher_status.is_none() && !native.contains_key(&child.id()) {
                // The unreaped direct child pins this PID.
                unsafe { libc::kill(child.id() as i32, signal) };
            }
            for fd in native.values() {
                pidfd_signal(fd, signal);
            }
        }
        let mut live_native = false;
        let mut live_mismatch = false;
        let mut live_unknown = false;
        // Exited natives that another parent must still collect. Their pidfds stay readable.
        let mut uncollected = HashSet::new();
        let mut wait_error = None;
        let scan_start = Instant::now();
        native.retain(|pid, fd| {
            let identity = read_resume_identity(*pid, native_id);
            // Reject a /proc result if the pinned process exited during the read.
            if !pidfd_exited(fd) {
                match identity {
                    ResumeIdentity::Claude => live_native = true,
                    ResumeIdentity::NotClaude => live_mismatch = true,
                    ResumeIdentity::Unknown => live_unknown = true,
                }
                return true;
            }
            if *pid == launcher_pid {
                return launcher_status.is_none();
            }
            // POLLHUP on a pidfd means the original process has been reaped.
            if pidfd_reaped(fd) {
                return false;
            }
            use std::os::fd::AsRawFd;
            match collect_native_exit(|info| unsafe {
                libc::waitid(
                    libc::P_PIDFD,
                    fd.as_raw_fd() as libc::id_t,
                    info,
                    libc::WEXITED | libc::WNOHANG,
                )
            }) {
                Ok(Some(status)) => {
                    native_status = Some(status);
                    false
                }
                Ok(None) => {
                    uncollected.insert(*pid);
                    true
                }
                Err(error) => {
                    wait_error.get_or_insert(error);
                    true
                }
            }
        });
        // Measure persistence from the end of one scan to the start of a later scan.
        let mismatch = live_mismatch && !live_native;
        if mismatch {
            mismatch_since.get_or_insert_with(Instant::now);
        } else if live_native || !live_unknown {
            mismatch_since = None;
        }
        // A permanent wait error would keep the lock forever. End supervision and reap instead.
        if let Some(error) = wait_error {
            return Err(error).context("could not collect native Claude");
        }
        for pid in direct_children(std::process::id()) {
            if pid != launcher_pid && !native.contains_key(&pid) {
                // Only adopted children are ours to reap here.
                unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
            }
        }
        if !confirmed {
            let ready = probe_confirmation_before(
                require_confirmation.then_some(confirmation_deadline),
                Instant::now,
                || probe_confirmation(live_native),
            )?;
            if ready {
                confirm()?;
                confirmed = true;
            }
        }
        if let Some(status) = launcher_status
            && native.is_empty()
        {
            return Ok(native_status.unwrap_or(status));
        }
        if confirmed
            && launcher_status.is_none()
            && mismatch
            && scan_start >= confirmation_deadline
            && mismatch_since.is_some_and(|since| {
                scan_start.saturating_duration_since(since) >= CONFIRMED_POLL_INTERVAL
            })
        {
            if child.try_wait()?.is_some() {
                continue;
            }
            return Err(ClaudeIdentityLost.into());
        }
        // A signal during ppoll interrupts it. A signal just before ppoll waits at most one tick.
        // A launcher or native exit wakes it at once, so the lock follows Claude's exit.
        let interval = if confirmed {
            CONFIRMED_POLL_INTERVAL
        } else {
            std::time::Duration::from_millis(25)
        };
        let timeout = libc::timespec {
            tv_sec: interval.as_secs() as libc::time_t,
            tv_nsec: interval.subsec_nanos() as _,
        };
        let mut exits = native
            .iter()
            .filter(|(pid, _)| !uncollected.contains(*pid))
            .map(|(_, fd)| fd)
            .chain(launcher_status.is_none().then_some(&launcher_fd))
            .map(|fd| libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(fd),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect::<Vec<_>>();
        unsafe {
            libc::ppoll(
                exits.as_mut_ptr(),
                exits.len() as libc::nfds_t,
                &timeout,
                std::ptr::null(),
            )
        };
    })();
    if result.is_err() {
        reap_failed_resume();
    }
    result
}

/// Collect an exited native Claude. `Ok(None)` leaves it to the parent that owns it.
#[cfg(target_os = "linux")]
fn collect_native_exit(
    wait: impl Fn(&mut libc::siginfo_t) -> libc::c_int,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    use std::os::unix::process::ExitStatusExt;
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    while wait(&mut info) != 0 {
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            // ECHILD can mean the launcher still owns the zombie.
            Some(libc::ECHILD) => return Ok(None),
            _ => return Err(error),
        }
    }
    let status = match info.si_code {
        libc::CLD_EXITED => (unsafe { info.si_status() }) << 8,
        libc::CLD_KILLED => unsafe { info.si_status() },
        libc::CLD_DUMPED => (unsafe { info.si_status() }) | 128,
        _ => return Ok(None),
    };
    Ok(Some(std::process::ExitStatus::from_raw(status)))
}

#[cfg(target_os = "linux")]
fn resume_start_gate(directory: &Path, flags: i32) -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    let file = std::fs::File::open(directory.join("gate"))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | flags) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
pub fn pin_handover_helper(
    pid: u32,
    start: &str,
    result: &Path,
) -> std::io::Result<std::os::fd::OwnedFd> {
    let fd = open_pidfd(pid)?;
    if !pidfd_exited(&fd)
        && process_start(pid).as_deref() == Some(start)
        && process_argv(pid).is_some_and(|argv| {
            argv.get(1).is_some_and(|arg| arg == CLAUDE_RESUME_COMMAND)
                && argv.get(4).is_some_and(|arg| Path::new(arg) == result)
                && argv
                    .get(10)
                    .is_some_and(|arg| arg == "--launch-permit-socket")
        })
    {
        Ok(fd)
    } else {
        Err(std::io::Error::other("handover helper identity mismatch"))
    }
}

#[cfg(target_os = "linux")]
pub fn handover_native_matches(
    helper: u32,
    start: &str,
    native: u32,
    id: &str,
    pinned: bool,
) -> bool {
    process_start(helper).as_deref() == Some(start)
        && process_session(helper).is_some_and(|session| process_session(native) == Some(session))
        && (!pinned || helper_pinned_pids(helper).contains(&native))
        && descendant_pids(helper).contains(&native)
        && is_native_claude(native, id)
}

#[cfg(target_os = "linux")]
fn process_start(pid: u32) -> Option<String> {
    utils::process::process_start_time(pid).ok()
}

#[cfg(target_os = "linux")]
fn process_session(pid: u32) -> Option<i32> {
    let session = unsafe { libc::getsid(pid as i32) };
    (session > 0).then_some(session)
}

#[cfg(target_os = "linux")]
fn descendant_pids(root: u32) -> Vec<u32> {
    let mut pending = vec![root];
    let mut visited = HashSet::new();
    let mut result = Vec::new();
    while let Some(pid) = pending.pop() {
        if !visited.insert(pid) {
            continue;
        }
        if pid != root {
            result.push(pid);
        }
        pending.extend(direct_children(pid));
    }
    result
}

#[cfg(target_os = "linux")]
fn direct_children(pid: u32) -> impl Iterator<Item = u32> {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("children")).ok())
        .flat_map(|text| {
            text.split_whitespace()
                .filter_map(|pid| pid.parse().ok())
                .collect::<Vec<_>>()
        })
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum ResumeIdentity {
    Claude,
    NotClaude,
    Unknown,
}

#[cfg(target_os = "linux")]
fn classify_resume_identity(
    comm: Option<&str>,
    argv: Option<&[String]>,
    native_id: &str,
) -> ResumeIdentity {
    match (comm, argv) {
        (None, _) | (_, None | Some([])) => ResumeIdentity::Unknown,
        (Some(comm), _) if comm != "claude" => ResumeIdentity::NotClaude,
        (_, Some([.., flag, id])) if flag == "--resume" => {
            if id == native_id {
                ResumeIdentity::Claude
            } else {
                ResumeIdentity::NotClaude
            }
        }
        _ => ResumeIdentity::Unknown,
    }
}

#[cfg(target_os = "linux")]
fn resume_comm(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(&stat).map(|(_, comm)| comm)
}

#[cfg(target_os = "linux")]
fn read_resume_identity(pid: u32, native_id: &str) -> ResumeIdentity {
    let Some(comm) = resume_comm(pid) else {
        return ResumeIdentity::Unknown;
    };
    classify_resume_identity(Some(&comm), process_argv(pid).as_deref(), native_id)
}

#[cfg(target_os = "linux")]
fn is_native_claude(pid: u32, native_id: &str) -> bool {
    resume_comm(pid).is_some_and(|comm| {
        comm == "claude"
            && process_argv(pid).is_some_and(|argv| {
                classify_resume_identity(Some(&comm), Some(&argv), native_id)
                    == ResumeIdentity::Claude
            })
    })
}

#[cfg(target_os = "linux")]
fn open_pidfd(pid: u32) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) })
}

#[cfg(target_os = "linux")]
fn pidfd_signal(fd: &std::os::fd::OwnedFd, signal: i32) {
    use std::os::fd::AsRawFd;
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
}

#[cfg(target_os = "linux")]
pub fn stop_handover_helper(fd: &std::os::fd::OwnedFd) {
    pidfd_signal(fd, libc::SIGUSR1);
    pidfd_signal(fd, libc::SIGCONT);
}

#[cfg(target_os = "linux")]
pub fn handover_helper_exited(fd: &std::os::fd::OwnedFd) -> bool {
    pidfd_exited(fd)
}

#[cfg(target_os = "linux")]
pub fn handover_process_exited(pid: u32, start: &str) -> std::io::Result<bool> {
    match open_pidfd(pid) {
        Ok(fd) => Ok(pidfd_exited(&fd) || process_start(pid).is_some_and(|actual| actual != start)),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(true),
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
fn pidfd_exited(fd: &std::os::fd::OwnedFd) -> bool {
    pidfd_events(fd) & libc::POLLIN != 0
}

#[cfg(target_os = "linux")]
fn pidfd_reaped(fd: &std::os::fd::OwnedFd) -> bool {
    use std::os::fd::AsRawFd;

    pidfd_events(fd) & libc::POLLHUP != 0
        || std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))
            .is_ok_and(|info| info.lines().any(|line| line == "Pid:\t-1"))
}

#[cfg(target_os = "linux")]
fn pidfd_events(fd: &std::os::fd::OwnedFd) -> libc::c_short {
    use std::os::fd::AsRawFd;
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut poll, 1, 0) } > 0 {
        poll.revents
    } else {
        0
    }
}

#[cfg(target_os = "linux")]
fn signal_resume_descendants(root: u32, signal: i32) {
    for pid in descendant_pids(root).into_iter().rev() {
        let Some(start) = process_start(pid) else {
            continue;
        };
        if let Ok(fd) = open_pidfd(pid)
            && process_start(pid).as_deref() == Some(&start)
            && descendant_pids(root).contains(&pid)
        {
            pidfd_signal(&fd, signal);
        }
    }
}

#[cfg(target_os = "linux")]
fn reap_failed_resume() {
    // Kill from the leaves up. The subreaper catches children that fork or detach.
    let grace = Instant::now() + RESUME_TERM_GRACE;
    loop {
        signal_resume_descendants(
            std::process::id(),
            if Instant::now() < grace {
                libc::SIGTERM
            } else {
                libc::SIGKILL
            },
        );
        loop {
            let waited = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
            if waited > 0 {
                continue;
            }
            if waited < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
                return;
            }
            break;
        }
        thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Shell prefix that unsets a parent Claude Code session's variables
/// ([`PARENT_CLAUDE_SESSION_ENV`]) in the pane. The pane inherits the tmux
/// server's environment, which is the BetterCoding server's own when it
/// started tmux, and that server may itself run inside a Claude Code session.
fn clear_parent_claude_session_env() -> String {
    format!("unset {}; ", PARENT_CLAUDE_SESSION_ENV.join(" "))
}

/// Largest prompt (bytes) baked into the launch command via the temp-file
/// `$(cat)` transport for argv-passing agents. Positional agents hand the
/// prompt to the pane shell as a single argv entry, bounded by Linux
/// `MAX_ARG_STRLEN` (~131072 bytes); a conservative cap keeps clear of `E2BIG`
/// (and of macOS's smaller shared `ARG_MAX`). Larger prompts are delivered
/// post-launch by paste instead (see [`cli_prompt_fits_inline`]).
const MAX_INLINE_PROMPT_BYTES: usize = MAX_PROMPT_ARG_BYTES - 1;

/// The resume id that will actually drive a resume launch: only a strict UUID
/// may ever be interpolated into the bootstrap shell string (agent session ids
/// are UUIDs, so this both validates intent and forecloses shell injection via
/// the id). The prompt-staging gate uses the SAME predicate, so a file is
/// staged exactly when the bootstrap will consume it — the two can't drift.
fn active_resume_id(resume_session_id: Option<&str>) -> Option<&str> {
    resume_session_id.filter(|id| is_uuid(id))
}

/// Whether an initial prompt of `byte_len` bytes can be baked into the launch
/// command for an agent with this `prompt_arg`, or must be delivered after the
/// TUI is up (via [`send_cli_keys`]). `Positional` passes the prompt as one
/// argv entry and is capped; `Unsupported` has no launch-time transport at all.
fn cli_prompt_fits_inline(prompt_arg: &CliPromptArg, byte_len: usize) -> bool {
    match prompt_arg {
        CliPromptArg::Positional => byte_len <= MAX_INLINE_PROMPT_BYTES,
        CliPromptArg::Flag(flag) => prompt_flag_fits(flag, byte_len),
        CliPromptArg::Unsupported => false,
    }
}

/// How a workspace's parked initial prompt should be delivered to the freshly
/// launched CLI agent — decided from the raw prompt and the agent's
/// `prompt_arg`.
#[derive(Debug, PartialEq, Eq)]
pub enum CliPromptRouting {
    /// Nothing to deliver: no prompt was carried, or it was blank after trim.
    None,
    /// Small enough to bake into the launch command's temp-file transport.
    Baked(String),
    /// Too large to pass as one argv entry, or an agent with no launch-time
    /// prompt arg: deliver by paste ([`send_cli_keys`]) after the pane is
    /// confirmed up.
    Deferred(String),
}

/// Decide how to deliver a CLI-first workspace's initial prompt. Pure so the
/// baked-vs-deferred routing that gates the deferred-clear recovery path is unit
/// testable without a live tmux/socket. Blank prompts route to `None` (the
/// caller carries no prompt and clears nothing); anything that fits inline is
/// `Baked`, everything else `Deferred`. Both variants carry the trimmed text
/// (the downstream [`cli_prompt_file_content`] trim is then a no-op).
pub fn route_initial_prompt(
    initial_prompt: Option<String>,
    prompt_arg: &CliPromptArg,
) -> CliPromptRouting {
    let Some(prompt) = initial_prompt else {
        return CliPromptRouting::None;
    };
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        CliPromptRouting::None
    } else if cli_prompt_fits_inline(prompt_arg, trimmed.len()) {
        CliPromptRouting::Baked(trimmed.to_string())
    } else {
        CliPromptRouting::Deferred(trimmed.to_string())
    }
}

/// Route a parked prompt that must arrive as a FOLLOW-UP — the tmux session
/// already exists (an earlier delivery went unconfirmed, or a loop wake-up
/// was re-parked) or a resume launch wins the boot: never baked, always
/// pasted into the running agent. Blank prompts route to `None`. Pure for the
/// same reason as [`route_initial_prompt`].
pub fn route_followup_prompt(prompt: &str) -> CliPromptRouting {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        CliPromptRouting::None
    } else {
        CliPromptRouting::Deferred(trimmed.to_string())
    }
}

/// The exact bytes to write to a workspace's CLI prompt file for `prompt_arg`,
/// or `None` when the (trimmed) prompt is blank — mirroring the old in-command
/// quoting semantics so small prompts behave identically: the leading-dash
/// guard for `Positional` (so a prompt like `-rf` can't parse as a flag) is a
/// literal leading space in the file. The content is stored verbatim (never
/// shell-escaped) — the bootstrap reads it back inside double quotes.
fn cli_prompt_file_content(prompt_arg: &CliPromptArg, prompt: &str) -> Option<String> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return None;
    }
    Some(match prompt_arg {
        CliPromptArg::Positional => {
            if prompt.starts_with('-') {
                format!(" {prompt}")
            } else {
                prompt.to_string()
            }
        }
        CliPromptArg::Flag(_) => prompt.to_string(),
        CliPromptArg::Unsupported => return None,
    })
}

fn stageable_cli_prompt_content(
    resume_session_id: Option<&str>,
    initial_prompt: Option<&str>,
    prompt_arg: &CliPromptArg,
) -> Option<String> {
    if active_resume_id(resume_session_id).is_some() {
        None
    } else {
        initial_prompt.and_then(|prompt| cli_prompt_file_content(prompt_arg, prompt))
    }
}

/// Path of a workspace's transient CLI initial-prompt file. Kept next to the
/// other backend assets (same trust domain as the SQLite DB) under a dedicated
/// `cli-prompts/` subdir; named by the workspace id so racing first-attaches
/// write the same path idempotently.
fn cli_prompt_file_path(workspace_id: Uuid) -> PathBuf {
    utils::assets::asset_dir()
        .join("cli-prompts")
        .join(format!("{}.txt", workspace_id.simple()))
}

pub(crate) const RESUME_READY_TTL_SECS: u64 = 60;

/// A busy pane's resume hand-off file. It lives beside other backend-owned
/// transient assets, never in the Claude native store.
pub fn cli_resume_ready_file_path(workspace_id: Uuid) -> PathBuf {
    utils::assets::asset_dir()
        .join("cli-resume-ready")
        .join(queued_resume_ready_name(workspace_id))
}

fn queued_resume_ready_name(workspace_id: Uuid) -> String {
    format!("{}.resume-v2.ready", workspace_id.simple())
}

fn write_private_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        // `.mode()` only applies when the file is created. Force the mode on
        // every write so a pre-existing, same-user file cannot stay broader.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(content)?;
    }
    #[cfg(not(unix))]
    std::fs::write(path, content)?;
    Ok(())
}

fn resume_waiter_path(path: &Path, waiter: Uuid) -> PathBuf {
    path.with_extension(format!("ready.waiter-{waiter}"))
}

pub(crate) async fn ready_resume_waiter(target: &CliTmuxTarget) -> anyhow::Result<Option<Uuid>> {
    let path = cli_resume_ready_file_path(target.workspace_id);
    let Some(directory) = path.parent() else {
        return Ok(None);
    };
    let files = match std::fs::read_dir(directory) {
        Ok(files) => files,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let ready_name = queued_resume_ready_name(target.workspace_id);
    let prefix = format!("{ready_name}.waiter-");
    let mut waiter = None;
    for file in files {
        let file = file?;
        let name = file.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix))
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            continue;
        };
        let record = match std::fs::read_to_string(file.path()) {
            Ok(record) => record,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let mut fields = record.split_whitespace();
        if fields.next() != Some(id.to_string().as_str()) {
            continue;
        }
        let (Some(pane), Some(pid)) = (
            fields.next(),
            fields.next().and_then(|pid| pid.parse::<u32>().ok()),
        ) else {
            continue;
        };
        if pane
            .strip_prefix('%')
            .is_none_or(|id| id.parse::<u32>().is_err())
        {
            continue;
        }
        let observed = probe_exact_cli_pane_pid(&target.socket, &target.session_name, pane).await;
        if !waiter_pane_matches(observed, pid)? {
            continue;
        }
        #[cfg(target_os = "linux")]
        if !process_argv(pid).is_some_and(|args| {
            args.iter()
                .any(|arg| arg.contains(&ready_name) && arg.contains(&format!(".waiter-{id}")))
        }) {
            continue;
        }
        anyhow::ensure!(
            waiter.replace(id).is_none(),
            "multiple CLI resume waiters in the workspace"
        );
    }
    Ok(waiter)
}

/// Whether tmux shows the waiter's pane with its recorded root process.
fn waiter_pane_matches(observed: Option<Option<u32>>, pid: u32) -> anyhow::Result<bool> {
    let root =
        observed.ok_or_else(|| anyhow::anyhow!("could not read the CLI resume waiter pane"))?;
    Ok(root == Some(pid))
}

#[cfg(target_os = "linux")]
pub(crate) async fn queued_resume_consumer_alive(
    target: &CliTmuxTarget,
    directory: &Path,
) -> anyhow::Result<bool> {
    let consumer = std::fs::read_to_string(directory.join("consumer"))?;
    let mut fields = consumer.split_whitespace();
    let waiter: Uuid = fields
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing resume consumer attempt"))?
        .parse()?;
    let pane = fields
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing resume consumer pane"))?;
    let root: u32 = fields
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing resume consumer PID"))?
        .parse()?;
    let rows = run_cli_tmux(&[
        "-L",
        &target.socket,
        "list-panes",
        "-s",
        "-t",
        &target.session_name,
        "-F",
        "#{session_name}\t#{pane_id}\t#{pane_pid}\t#{pane_dead}",
    ])
    .await
    .map_err(anyhow::Error::msg)?;
    let expected = format!("{}\t{pane}\t{root}\t0", target.session_name);
    if !String::from_utf8_lossy(&rows.stdout)
        .lines()
        .any(|row| row == expected)
    {
        return Ok(false);
    }
    let identity = match std::fs::read_to_string(directory.join("helper")) {
        Ok(identity) => identity,
        // Before the helper starts, the pane must still be the exact bootstrap.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(process_argv(root).is_some_and(|args| {
                let marker = format!(".waiter-{waiter}");
                args.iter().any(|arg| arg.contains(&marker))
            }));
        }
        Err(error) => return Err(error.into()),
    };
    let (pid, start) = identity
        .trim_end()
        .split_once(' ')
        .ok_or_else(|| anyhow::anyhow!("missing queued helper identity"))?;
    let pid: u32 = pid.parse()?;
    Ok(process_start(pid).as_deref() == Some(start) && descendant_pids(root).contains(&pid))
}

pub(crate) fn queued_resume_directory(path: &Path, attempt: Uuid) -> PathBuf {
    let mut directory = path.as_os_str().to_owned();
    directory.push(format!(".{attempt}"));
    directory.into()
}

fn write_cli_resume_ready_file_at(
    path: &Path,
    sid: &str,
    attempt: Uuid,
    now: SystemTime,
    waiter: Option<Uuid>,
) -> std::io::Result<()> {
    let _ = Uuid::parse_str(sid)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    let timestamp = now
        .duration_since(UNIX_EPOCH)
        .map_err(std::io::Error::other)?
        .as_secs();
    let directory = queued_resume_directory(path, attempt);
    let gate = directory.join("gate");
    if gate.try_exists()? {
        return Ok(());
    }
    let staging = directory.join("signal");
    let waiter = waiter.map(|id| format!(" {id}")).unwrap_or_default();
    write_private_file(
        &staging,
        format!("{timestamp} {sid} {attempt}{waiter}\n").as_bytes(),
    )?;
    std::fs::File::create_new(&gate)?;
    if let Err(error) = std::fs::rename(&staging, path) {
        let _ = std::fs::remove_file(gate);
        return Err(error);
    }
    Ok(())
}

pub(crate) fn write_cli_resume_ready_file(
    workspace_id: Uuid,
    sid: &str,
    attempt: Uuid,
    waiter: Uuid,
) -> std::io::Result<()> {
    write_cli_resume_ready_file_at(
        &cli_resume_ready_file_path(workspace_id),
        sid,
        attempt,
        SystemTime::now(),
        Some(waiter),
    )
}

pub fn remove_cli_resume_ready_file(workspace_id: Uuid) {
    let _ = std::fs::remove_file(cli_resume_ready_file_path(workspace_id));
}

/// Write a workspace's CLI initial prompt to its private (0600) file for the
/// bootstrap to read. Returns the path on success. The file self-deletes once
/// the bootstrap consumes it; [`remove_cli_prompt_file`] and
/// [`kill_cli_tmux_session`] clean up the never-consumed case.
fn write_cli_prompt_file(workspace_id: Uuid, content: &str) -> std::io::Result<PathBuf> {
    let path = cli_prompt_file_path(workspace_id);
    write_private_file(&path, content.as_bytes())?;
    Ok(path)
}

/// Best-effort delete of a workspace's transient CLI prompt file. Called when a
/// session that never consumed it is torn down (spawn failure recovery, kill,
/// reaper) so a prompt is never left readable on disk after it's no longer
/// needed.
pub fn remove_cli_prompt_file(workspace_id: Uuid) {
    let _ = std::fs::remove_file(cli_prompt_file_path(workspace_id));
}

/// Whether a workspace's staged CLI prompt file is still on disk. The bootstrap
/// `rm`s the file the moment it consumes it, so "file gone" is the delivery
/// acknowledgement the terminal route polls before clearing the parked DB copy.
/// A launch that never consumed the prompt (agent binary missing → the
/// `command -v` guard skips the whole launch arm) leaves the file — and
/// therefore the DB copy — in place for the next fresh session.
pub fn cli_prompt_file_exists(workspace_id: Uuid) -> bool {
    cli_prompt_file_path(workspace_id).exists()
}

/// Workspaces with a CLI prompt delivery currently in flight. See
/// [`CliPromptDelivery`].
static CLI_PROMPT_DELIVERIES: OnceLock<Mutex<HashSet<Uuid>>> = OnceLock::new();

/// In-process claim that exactly ONE terminal attach delivers a workspace's
/// parked CLI prompt at a time. Two racing first-attaches can both pass the
/// "no tmux session yet" gate before either spawns; without the claim both
/// would stage the same prompt file (the loser's `truncate` can tear the
/// winner's in-flight `cat`) or, for an oversized prompt, both would paste it
/// (double delivery). The loser simply attaches without carrying the prompt —
/// `new-session -A` ignores its bootstrap anyway. Dropping the claim releases
/// it; delivery holders keep it until the parked prompt is cleared or
/// explicitly left parked.
#[derive(Debug)]
pub struct CliPromptDelivery(Uuid);

impl CliPromptDelivery {
    /// Claim the workspace's prompt delivery, or `None` if another attach in
    /// this process already holds it.
    pub fn try_claim(workspace_id: Uuid) -> Option<Self> {
        let set = CLI_PROMPT_DELIVERIES.get_or_init(Default::default);
        // Recover from poisoning rather than propagating it: the set is a
        // plain HashSet with no invariants a panicked holder could have
        // broken, and treating poison as "already claimed" would silently
        // disable prompt delivery for EVERY workspace until restart.
        //
        // Release the registry guard BEFORE constructing the claim: an eagerly
        // built `Self` on the not-inserted path (`then_some`) would be dropped
        // while the guard is still alive, and `Drop` re-locks the same
        // (non-reentrant) mutex — a self-deadlock.
        let inserted = set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(workspace_id);
        inserted.then(|| Self(workspace_id))
    }
}

impl Drop for CliPromptDelivery {
    fn drop(&mut self) {
        if let Some(set) = CLI_PROMPT_DELIVERIES.get() {
            set.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.0);
        }
    }
}

/// Build the bootstrap for a RESTART of an existing session's agent.
///
/// Deliberately narrower than the launch bootstrap: no prompt file, no
/// deferred-paste flag, no busy-resume wait. A restart rejoins the existing
/// conversation (by resume id when known, otherwise the agent's
/// continue-fallback) and never delivers a prompt.
///
/// That omission is load-bearing. [`CliPromptDelivery`] reasons that a losing
/// racer may attach without the prompt because "`new-session -A` ignores its
/// bootstrap anyway" — true only while bootstraps never run against existing
/// sessions. Respawn breaks that premise, so a restart bootstrap that could
/// carry a prompt would be able to re-deliver or double-deliver a parked one.
/// Keeping the prompt out by construction is what makes respawn safe here.
pub fn cli_restart_bootstrap(
    spec: &CliLaunchSpec,
    resume_session_id: Option<&str>,
    attempt: Option<&ClaudeResumeAttempt>,
) -> String {
    cli_bootstrap_with_exit(spec, resume_session_id, None, false, None, "", attempt)
}

/// Uses the CLI prompt transport and records process exit across server restarts.
pub fn cli_handover_bootstrap(
    workspace_id: Uuid,
    spec: &CliLaunchSpec,
    resume_session_id: Option<&str>,
    initial_prompt: Option<&str>,
    exit_file: &Path,
    environment: &[(&str, &str)],
) -> std::io::Result<String> {
    let content = initial_prompt
        .map(|prompt| {
            cli_prompt_fits_inline(&spec.prompt_arg, prompt.len())
                .then(|| cli_prompt_file_content(&spec.prompt_arg, prompt))
                .flatten()
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "Handover prompt exceeds CLI inline transport bound",
                    )
                })
        })
        .transpose()?;
    let prompt_file = content
        .as_deref()
        .map(|content| write_cli_prompt_file(workspace_id, content))
        .transpose()?;
    let on_exit = format!(
        "printf 'exited\\n' > {};",
        shell_single_quote(&exit_file.to_string_lossy())
    );
    let env = environment
        .iter()
        .map(|(key, value)| {
            // Keys are fixed by the server; only values enter shell quoting.
            format!("export {key}={}; ", shell_single_quote(value))
        })
        .collect::<String>();
    Ok(format!(
        "{env}{}",
        cli_bootstrap_with_exit(
            spec,
            resume_session_id,
            prompt_file.as_deref(),
            false,
            None,
            &on_exit,
            None,
        )
    ))
}

/// Workspaces with a pane respawn currently in flight. See [`CliRespawnClaim`].
static CLI_RESPAWNS: OnceLock<Mutex<HashSet<Uuid>>> = OnceLock::new();

/// In-process claim that exactly ONE respawn runs for a workspace at a time.
///
/// Two browser tabs that both notice a dead agent will both POST the restart.
/// Without the claim each would run `respawn-pane -k`, and the second would
/// kill the agent the first had just started — an endless restart loop for as
/// long as both tabs are open. Modeled on [`CliPromptDelivery`], including its
/// poison and guard-drop handling.
#[derive(Debug)]
pub struct CliRespawnClaim(Uuid);

impl CliRespawnClaim {
    /// Claim the workspace's respawn, or `None` if one is already running.
    pub fn try_claim(workspace_id: Uuid) -> Option<Self> {
        let set = CLI_RESPAWNS.get_or_init(Default::default);
        // Release the registry guard BEFORE constructing the claim: `Drop`
        // re-locks this same non-reentrant mutex, so building `Self` while the
        // guard is alive would self-deadlock on the not-inserted path.
        let inserted = set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(workspace_id);
        inserted.then(|| Self(workspace_id))
    }
}

impl Drop for CliRespawnClaim {
    fn drop(&mut self) {
        if let Some(set) = CLI_RESPAWNS.get() {
            set.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.0);
        }
    }
}

/// Relaunch the agent inside a workspace's EXISTING CLI tmux session.
///
/// `new-session -A` cannot do this: on an existing session it attaches and
/// silently discards the bootstrap, which is why a session whose agent died
/// hands the user a dead fallback shell no matter how many times they reload.
/// `respawn-pane -k` replaces the pane's process with the bootstrap instead,
/// and allocates a FRESH pty in the process — which also clears the stuck
/// raw-mode termios left behind by an agent killed mid-TUI.
///
/// Pre-accepts the agent's folder-trust / first-run dialogs for `working_dir`
/// first, exactly as the attach path does.
///
/// The caller must hold a [`CliRespawnClaim`], and the bootstrap must NOT carry
/// a parked prompt: see [`CliPromptDelivery`], whose "the loser's bootstrap is
/// discarded anyway" reasoning stops holding the moment bootstraps run against
/// existing sessions. A restart resumes the conversation; it never re-delivers.
pub async fn respawn_cli_tmux_pane(
    workspace_id: Uuid,
    _claim: &CliRespawnClaim,
    program: &str,
    working_dir: &Path,
    bootstrap: &str,
) -> Result<String, PtyError> {
    if !tmux_available() {
        tracing::warn!(%workspace_id, caller = "restart_agent", success = false, error = "tmux unavailable", "CLI pane respawn failed");
        return Err(PtyError::CreateFailed("tmux is not available".to_string()));
    }
    // A restart launches the agent exactly like a fresh attach does, so it
    // needs the same pre-accepted trust / first-run state. Without this the
    // dialog the attach path suppressed comes back on the first restart.
    maybe_seed_cli_trust(program, working_dir);
    let session_name = cli_tmux_session_name(workspace_id);
    respawn_cli_tmux_pane_on(cli_tmux_socket(), &session_name, working_dir, bootstrap).await
}

#[cfg(target_os = "linux")]
pub async fn respawn_checked_claude_pane(
    workspace_id: Uuid,
    _claim: &CliRespawnClaim,
    pane: &str,
    working_dir: &Path,
    bootstrap: &str,
) -> Result<String, PtyError> {
    let socket = cli_tmux_socket();
    let session = cli_tmux_session_name(workspace_id);
    maybe_seed_cli_trust("claude", working_dir);
    let root = exact_cli_pane_pid(socket, &session, pane).await;
    let absent = match root {
        Some(root) => probe_restart_pane(root)
            .await
            .map_err(|error| PtyError::CliRespawnRejected(error.to_string()))?,
        None => None,
    };
    match absent {
        Some(false) => {}
        // A Claude that started after the holder check owns the pane.
        Some(true) => return Err(PtyError::AgentRunning),
        None => {
            return Err(PtyError::CliRespawnRejected(
                "The checked restart pane changed or could not be read".into(),
            ));
        }
    }
    respawn_exact_pane(
        socket,
        &session,
        pane.to_owned(),
        root,
        working_dir,
        bootstrap,
    )
    .await
}

/// [`respawn_cli_tmux_pane`] against an explicit socket and session, so the
/// whole resolve-then-respawn sequence can be driven against a scratch tmux
/// server in tests. The original defect lived in exactly this wiring — what
/// gets passed to `-t` — so testing the pieces in isolation could not catch it.
async fn respawn_cli_tmux_pane_on(
    socket: &str,
    session_name: &str,
    working_dir: &Path,
    bootstrap: &str,
) -> Result<String, PtyError> {
    let workspace_id = workspace_id_from_cli_session_name(session_name);
    tracing::info!(
        ?workspace_id,
        session_name,
        socket,
        caller = "restart_agent",
        reason = "agent_absent",
        "respawning CLI agent pane"
    );
    let (pane_id, root) = resolve_cli_pane_id_on(socket, session_name).await.map_err(|error| {
        tracing::warn!(?workspace_id, session_name, socket, caller = "restart_agent", success = false, %error, "CLI pane resolution failed");
        error
    })?;
    respawn_exact_pane(socket, session_name, pane_id, root, working_dir, bootstrap).await
}

/// `before` is the pane root PID the caller read before the respawn.
async fn respawn_exact_pane(
    socket: &str,
    session_name: &str,
    pane_id: String,
    before: Option<u32>,
    working_dir: &Path,
    bootstrap: &str,
) -> Result<String, PtyError> {
    let workspace_id = workspace_id_from_cli_session_name(session_name);
    let args = cli_respawn_argv_on(socket, &pane_id, working_dir, bootstrap);
    let client = tokio::process::Command::new("tmux")
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            tracing::warn!(?workspace_id, session_name, socket, caller = "restart_agent", success = false, %error, "CLI pane respawn command failed");
            PtyError::CliRespawnRejected(format!("Could not start tmux: {error}"))
        })?;
    let output = tokio::time::timeout(CLI_TMUX_COMMAND_TIMEOUT, client.wait_with_output())
        .await
        .map_err(|_| {
            PtyError::CreateFailed(format!(
                "tmux command timed out after {CLI_TMUX_COMMAND_TIMEOUT:?}"
            ))
        })?
        .map_err(|error| PtyError::CreateFailed(error.to_string()))?;
    tracing::info!(
        ?workspace_id,
        session_name,
        pane_id,
        socket,
        caller = "restart_agent",
        reason = "agent_absent",
        success = output.status.success(),
        "respawned CLI agent pane"
    );
    if output.status.success() {
        return Ok(pane_id);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let detail = format!(
        "tmux respawn-pane failed for {session_name} (pane {pane_id}): {}: {stderr}",
        output.status
    );
    if output.status.code() == Some(1) {
        // tmux also exits 1 when the client fails after the respawn ran.
        let after = probe_exact_cli_pane_pid(socket, session_name, &pane_id).await;
        let unchanged = matches!((before, after), (Some(old), Some(Some(new))) if old == new);
        if after == Some(None) || unchanged {
            return Err(PtyError::CliRespawnRejected(detail));
        }
    }
    Err(PtyError::CreateFailed(detail))
}

#[cfg(target_os = "linux")]
async fn probe_restart_pane(root: u32) -> Result<Option<bool>, PtyError> {
    tokio::task::spawn_blocking(move || crate::cli_activity::probe_live_pane_agent(root, "claude"))
        .await
        .map_err(|error| PtyError::CreateFailed(error.to_string()))
}

/// Inspect every pane of the session for a live Claude, then wait for the replaced pane's old helper.
#[cfg(target_os = "linux")]
pub async fn wait_for_claude_restart_holder(
    workspace_id: Uuid,
    native_id: &str,
) -> Result<Option<String>, PtyError> {
    let socket = cli_tmux_socket();
    let session = cli_tmux_session_name(workspace_id);
    let (pane, _) = resolve_cli_pane_id_on(socket, &session).await?;
    let root = exact_cli_pane_pid(socket, &session, &pane)
        .await
        .ok_or_else(|| PtyError::CreateFailed("Could not verify the restart pane".into()))?;
    let unreadable = || PtyError::CreateFailed("Could not read restart pane processes".into());
    match probe_restart_pane(root).await? {
        Some(true) => return Ok(None),
        Some(false) => (),
        None => return Err(unreadable()),
    }
    // Restart replaces one pane, so a live Claude in another pane still owns the session.
    let listing = run_cli_tmux(&[
        "-L",
        socket,
        "list-panes",
        "-a",
        "-F",
        "#{session_name}\t#{pane_id}\t#{pane_pid}",
    ])
    .await
    .map_err(PtyError::CreateFailed)?;
    for row in String::from_utf8_lossy(&listing.stdout).lines() {
        let mut fields = row.split('\t');
        if fields.next() != Some(session.as_str()) || fields.next() == Some(pane.as_str()) {
            continue;
        }
        let other = fields
            .next()
            .and_then(|pid| pid.trim().parse().ok())
            .ok_or_else(unreadable)?;
        match probe_restart_pane(other).await? {
            Some(false) => (),
            Some(true) => return Ok(None),
            // A pane whose process has exited holds no agent, as in `probe_workspace_agent`.
            None if !Path::new(&format!("/proc/{other}")).exists() => (),
            None => return Err(unreadable()),
        }
    }
    let workspace = workspace_id.to_string();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    for pid in std::iter::once(root).chain(descendant_pids(root)) {
        let Some(start) = process_start(pid) else {
            continue;
        };
        if !process_argv(pid).is_some_and(|argv| {
            argv.get(1).is_some_and(|arg| arg == CLAUDE_RESUME_COMMAND)
                && argv.get(3).is_some_and(|arg| arg == native_id)
                && argv.get(6) == Some(&workspace)
                && argv.get(8).is_some_and(|arg| arg == socket)
                && argv.get(9) == Some(&pane)
        }) {
            continue;
        }
        let fd = match open_pidfd(pid) {
            Ok(fd) => fd,
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => continue,
            Err(error) => return Err(PtyError::CreateFailed(error.to_string())),
        };
        if process_start(pid).as_deref() != Some(&start) || pidfd_exited(&fd) {
            continue;
        }
        let fd = tokio::io::unix::AsyncFd::new(fd)
            .map_err(|error| PtyError::CreateFailed(error.to_string()))?;
        // Claude can exit before its parent reaps it and drops the conversation lock.
        let _ = tokio::time::timeout_at(deadline, fd.readable()).await
            .map_err(|_| PtyError::ClaudeResumeBusy(format!("Claude resume blocked: conversation lock is busy (holder PIDs: {pid}). Use Restart to retry.")))?
            .map_err(|error| PtyError::CreateFailed(error.to_string()))?;
    }
    Ok(Some(pane))
}

/// Read the exact pane identity without changing the terminal.
pub async fn cli_workspace_pane_id(workspace_id: Uuid) -> Result<String, PtyError> {
    resolve_cli_pane_id_on(cli_tmux_socket(), &cli_tmux_session_name(workspace_id))
        .await
        .map(|(pane, _)| pane)
}

/// Resolve the pane to respawn for an EXACT session name.
///
/// `respawn-pane` takes a target-pane, and neither obvious session-shaped
/// target is safe there:
/// - `=<session>` is session-target syntax and is rejected outright
///   ("can't find pane"), which is how every restart failed at first.
/// - a bare `<session>:` is PREFIX-matched, so `bc_aaaa:` happily resolves to
///   session `bc_aaaa1111` — it would respawn a DIFFERENT workspace's pane.
/// - `list-panes -t "=<session>"` does not save it either: `-t` is a window
///   target there, and `=bc_aaaa` still matched `bc_aaaa1111` in testing.
///
/// So the session name is matched in userspace against `list-panes -a` output
/// and the respawn targets a pane id, which is a unique exact token. This is
/// the same approach `observe_tmux_socket_on` already uses to attribute panes
/// to workspaces, rather than trusting tmux target matching.
///
/// The FIRST pane of the session is chosen: that is where the bootstrap ran,
/// so a pane a user split off themselves is never the one replaced. The pane
/// root PID comes from the same listing.
async fn resolve_cli_pane_id_on(
    socket: &str,
    session_name: &str,
) -> Result<(String, Option<u32>), PtyError> {
    let output = run_cli_tmux_output(&[
        "-L",
        socket,
        "list-panes",
        "-a",
        "-F",
        "#{session_name}\t#{pane_id}\t#{pane_pid}",
    ])
    .await
    .map_err(PtyError::CreateFailed)?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(PtyError::CreateFailed(format!(
            "tmux list-panes failed on socket {socket}: {stderr}"
        )));
    }

    first_pane_id_for_session(&String::from_utf8_lossy(&output.stdout), session_name).ok_or_else(
        || PtyError::CreateFailed(format!("no tmux pane found for session {session_name}")),
    )
}

/// Pick the first pane id belonging to `session_name`, matching the name in
/// full. Pure over the listing so the exactness guarantee is unit testable.
fn first_pane_id_for_session(listing: &str, session_name: &str) -> Option<(String, Option<u32>)> {
    listing.lines().find_map(|line| {
        let mut fields = line.split('\t');
        if fields.next()? != session_name {
            return None;
        }
        let pane_id = fields.next()?.trim().to_string();
        Some((
            pane_id,
            fields.next().and_then(|pid| pid.trim().parse().ok()),
        ))
    })
}

/// Build the `respawn-pane` argv. Split out so the exact flags are unit
/// testable without a tmux server: `-k` kills the pane's current process (the
/// dead agent, or the fallback shell it left behind), `-t` takes a resolved
/// PANE id (see [`resolve_cli_pane_id_on`]), and `-c` re-roots the new process
/// in the workspace dir.
fn cli_respawn_argv_on(
    socket: &str,
    pane_id: &str,
    working_dir: &Path,
    bootstrap: &str,
) -> Vec<std::ffi::OsString> {
    vec![
        "-L".into(),
        socket.into(),
        "respawn-pane".into(),
        "-k".into(),
        "-t".into(),
        pane_id.into(),
        "-c".into(),
        working_dir.as_os_str().to_owned(),
        bootstrap.into(),
    ]
}

/// How to install each interactive-CLI agent, shown in the pane when its binary
/// isn't on PATH. Kept here (next to the bootstrap that prints it) rather than on
/// the spec so the message stays a deployment concern.
fn cli_install_hint(program: &str) -> Option<&'static str> {
    Some(match program {
        "claude" => "npm i -g @anthropic-ai/claude-code",
        "codex" => "npm i -g @openai/codex",
        _ => return None,
    })
}

/// Environment the pane exports before it launches the selected agent. Kept
/// here (next to the bootstrap that emits it) rather than on the spec, for the
/// same reason as [`cli_install_hint`]: it is local-environment friction, not
/// part of the agent's launch contract.
///
/// `CLAUDE_CODE_SANDBOXED` is claude's own "this directory is already trusted"
/// short-circuit: it suppresses the folder-trust dialog and the gated
/// project-grant prompt, and is read nowhere else. It backstops
/// [`ensure_claude_folder_trusted`], which has been observed to lose its key:
/// `~/.claude.json` is one global file that every running claude rewrites in
/// full, so a seeded workspace can still meet the dialog. Env cannot be raced.
///
/// This grants no capability the pane did not already have — CLI mode launches
/// claude with `--dangerously-skip-permissions`.
fn cli_launch_env(program: &str) -> &'static [(&'static str, &'static str)] {
    match program {
        "claude" => &[("CLAUDE_CODE_SANDBOXED", "1")],
        _ => &[],
    }
}

/// Pre-accept per-folder trust / first-run dialogs the selected agent's CLI
/// would otherwise block on, for this app-created (trusted) worktree. Keyed by
/// the launch program so each agent's local-environment friction is handled in
/// one place. Best-effort: any failure just means the dialog shows as before.
fn maybe_seed_cli_trust(program: &str, dir: &Path) {
    match program {
        "claude" => ensure_claude_folder_trusted(dir),
        "codex" => {
            ensure_codex_folder_trusted(dir);
            ensure_codex_update_nag_dismissed();
        }
        _ => {}
    }
}

/// POSIX single-quote escaping: the only character that needs handling
/// inside single quotes is the single quote itself.
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Pre-accept claude's per-directory folder-trust dialog for an app-created
/// workspace, so CLI mode never blocks the user on it.
///
/// claude records trust per directory in the global `~/.claude.json` — the
/// `--dangerously-skip-permissions` flag only covers per-tool approval.
/// BetterCoding created this worktree, so the user implicitly trusts it; we
/// pre-seed the very key claude writes on "Yes".
///
/// Deliberately NOT memoized. Seeded keys have been observed missing again at
/// launch time — `~/.claude.json` is one global file that every running claude
/// rewrites in full — and a per-process "already seeded" set would make that
/// loss permanent for the lifetime of the server. Re-checking on each attach
/// makes the seed self-healing instead; [`seed_claude_trust`] skips the write
/// when the key is already there, so the steady-state cost is one read.
///
/// Best-effort: a failure here just means the dialog shows as before, and
/// [`cli_launch_env`] still backstops it.
fn ensure_claude_folder_trusted(dir: &Path) {
    if let Err(e) = seed_claude_trust(dir) {
        tracing::debug!(
            "Could not pre-trust {} in ~/.claude.json (folder-trust dialog may show): {e}",
            dir.display()
        );
    }
}

/// Read `~/.claude.json`, mark `dir` trusted, and write it back atomically.
/// Serialized against itself so concurrent CLI attaches don't clobber each
/// other's additions. Bails (never clobbers) if the file exists but isn't valid
/// JSON. NOTE: this rewrites the whole file, so a claude instance writing it in
/// the same instant could lose that write — a narrow, single-user-tool trade we
/// accept; writes only happen once per worktree per process.
fn seed_claude_trust(dir: &Path) -> std::io::Result<()> {
    static WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());

    let Some(config_path) = dirs::home_dir().map(|home| home.join(".claude.json")) else {
        return Ok(());
    };

    let mut root: serde_json::Value = match std::fs::read_to_string(&config_path) {
        Ok(contents) => serde_json::from_str(&contents)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(e),
    };

    // claude keys trust by the cwd it resolves (getcwd resolves symlinks), so
    // seed both the given path and its canonical form to be safe.
    let mut keys = vec![dir.to_string_lossy().into_owned()];
    if let Ok(canonical) = dir.canonicalize() {
        let canonical = canonical.to_string_lossy().into_owned();
        if !keys.contains(&canonical) {
            keys.push(canonical);
        }
    }

    if !apply_trust_to_config(&mut root, &keys) {
        return Ok(());
    }

    // Atomic replace: write a sibling temp file then rename over the original.
    let serialized = serde_json::to_vec_pretty(&root)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp_path = config_path.with_extension("json.bc-trust-tmp");
    std::fs::write(&tmp_path, &serialized)?;
    std::fs::rename(&tmp_path, &config_path)?;
    Ok(())
}

/// Pure merge: set the trust + onboarding keys for each project path, preserving
/// everything else. Returns whether anything changed. Split out so the merge is
/// unit-testable without touching the real `~/.claude.json`.
fn apply_trust_to_config(root: &mut serde_json::Value, project_keys: &[String]) -> bool {
    let Some(obj) = root.as_object_mut() else {
        return false;
    };
    let projects = obj
        .entry("projects")
        .or_insert_with(|| serde_json::json!({}));
    let Some(projects) = projects.as_object_mut() else {
        return false;
    };

    let mut changed = false;
    for key in project_keys {
        let entry = projects
            .entry(key.clone())
            .or_insert_with(|| serde_json::json!({}));
        let Some(entry) = entry.as_object_mut() else {
            continue;
        };
        for (field, value) in [
            ("hasTrustDialogAccepted", serde_json::Value::Bool(true)),
            (
                "hasCompletedProjectOnboarding",
                serde_json::Value::Bool(true),
            ),
        ] {
            if entry.get(field) != Some(&value) {
                entry.insert(field.to_string(), value);
                changed = true;
            }
        }
        let seen = entry
            .get("projectOnboardingSeenCount")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if seen < 1 {
            entry.insert(
                "projectOnboardingSeenCount".to_string(),
                serde_json::json!(1),
            );
            changed = true;
        }
    }
    changed
}

/// `$CODEX_HOME/config.toml`, else `~/.codex/config.toml` — where codex records
/// per-project trust.
fn codex_config_path() -> Option<PathBuf> {
    match std::env::var("CODEX_HOME") {
        Ok(home) if !home.trim().is_empty() => Some(PathBuf::from(home).join("config.toml")),
        _ => dirs::home_dir().map(|home| home.join(".codex").join("config.toml")),
    }
}

/// Pre-accept codex's per-directory trust prompt for this app-created worktree
/// by marking it `trusted` in `~/.codex/config.toml`, so the interactive launch
/// never blocks on "Do you want to allow Codex to work in this folder?".
/// Per-process memoized; best-effort (a failure just means the prompt shows).
fn ensure_codex_folder_trusted(dir: &Path) {
    static SEEDED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let seeded = SEEDED.get_or_init(|| Mutex::new(HashSet::new()));

    if seeded
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains(dir)
    {
        return;
    }

    match seed_codex_trust(dir) {
        Ok(()) => {
            seeded
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(dir.to_path_buf());
        }
        Err(e) => {
            tracing::debug!(
                "Could not pre-trust {} in codex config.toml (trust prompt may show): {e}",
                dir.display()
            );
        }
    }
}

/// Append `[projects."<dir>"] trust_level = "trusted"` blocks for `dir` (and its
/// canonical form) to codex's `config.toml`, but only when absent. Non-destructive
/// by design: it never rewrites the user's existing settings — it appends — and
/// bails without writing if either the existing file or the result wouldn't parse
/// as TOML, so a malformed merge can never corrupt the user's codex config.
fn seed_codex_trust(dir: &Path) -> std::io::Result<()> {
    static WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());

    let Some(config_path) = codex_config_path() else {
        return Ok(());
    };

    let existing = match std::fs::read_to_string(&config_path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };

    // Never touch a config we can't parse — preserve the user's settings.
    if !existing.trim().is_empty() && toml::from_str::<toml::Table>(&existing).is_err() {
        return Ok(());
    }

    let additions = codex_trust_additions(&existing, dir);
    if additions.is_empty() {
        return Ok(());
    }

    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&additions);

    // Final guard: only write if the merged document is valid TOML, so a stray
    // duplicate table (e.g. codex stored the path in a different quoting) can
    // never corrupt the config — worst case the trust prompt shows once.
    if toml::from_str::<toml::Table>(&updated).is_err() {
        return Ok(());
    }

    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = config_path.with_extension("toml.bc-trust-tmp");
    std::fs::write(&tmp_path, updated.as_bytes())?;
    std::fs::rename(&tmp_path, &config_path)?;
    Ok(())
}

/// Pure helper: the `[projects."<key>"]` blocks to append for `dir` (and its
/// canonical form) that aren't already present in `existing`. Split out so the
/// "only add when absent" logic is unit-testable without touching real files.
fn codex_trust_additions(existing: &str, dir: &Path) -> String {
    let mut keys = vec![dir.to_string_lossy().into_owned()];
    if let Ok(canonical) = dir.canonicalize() {
        let canonical = canonical.to_string_lossy().into_owned();
        if !keys.contains(&canonical) {
            keys.push(canonical);
        }
    }

    let mut additions = String::new();
    for key in keys {
        // codex writes the table as `[projects."<path>"]`; only append when that
        // exact header is absent so we never create a duplicate table.
        let header = format!("[projects.\"{key}\"]");
        if !existing.contains(&header) {
            additions.push_str(&format!(
                "\n[projects.\"{key}\"]\ntrust_level = \"trusted\"\n"
            ));
        }
    }
    additions
}

/// Far-future sentinel written to codex's `version.json` `last_checked_at`, so
/// codex's throttled update check treats the cached result as fresh and never
/// re-checks (a re-check would re-surface the blocking "Update available" modal
/// with a newer version).
const CODEX_UPDATE_CHECK_FROZEN_AT: &str = "2099-01-01T00:00:00Z";

/// `$CODEX_HOME/version.json`, else `~/.codex/version.json` — codex's cached
/// update-check state.
fn codex_version_json_path() -> Option<PathBuf> {
    match std::env::var("CODEX_HOME") {
        Ok(home) if !home.trim().is_empty() => Some(PathBuf::from(home).join("version.json")),
        _ => dirs::home_dir().map(|home| home.join(".codex").join("version.json")),
    }
}

/// Defuse codex's blocking "Update available — 1. Update now / 2. Skip / 3. Skip
/// until next version · Press enter to continue" startup modal, which otherwise
/// stalls an unattended launch whenever the user's codex is behind latest
/// (verified live). We replicate codex's own "skip until next version" state in
/// `version.json`: mark the cached latest as dismissed and freeze the check
/// timestamp so codex won't re-check and re-prompt. Codex still shows a passive
/// one-line banner, but the TUI proceeds straight to the prompt. Per-process
/// memoized; best-effort (a failure just means the modal may show).
fn ensure_codex_update_nag_dismissed() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        if let Err(e) = seed_codex_update_dismissal() {
            tracing::debug!("Could not pre-dismiss codex update modal: {e}");
        }
    });
}

fn seed_codex_update_dismissal() -> std::io::Result<()> {
    let Some(path) = codex_version_json_path() else {
        return Ok(());
    };
    let contents = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        // Nothing cached yet (codex never ran) — nothing to pre-dismiss.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&contents) else {
        return Ok(());
    };
    let Some(obj) = value.as_object_mut() else {
        return Ok(());
    };
    // No known latest -> there's no modal to pre-dismiss.
    let Some(latest) = obj
        .get("latest_version")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
    else {
        return Ok(());
    };

    let already_dismissed = obj.get("dismissed_version").and_then(|v| v.as_str()) == Some(&latest);
    let already_frozen =
        obj.get("last_checked_at").and_then(|v| v.as_str()) == Some(CODEX_UPDATE_CHECK_FROZEN_AT);
    if already_dismissed && already_frozen {
        return Ok(());
    }

    obj.insert(
        "dismissed_version".to_string(),
        serde_json::Value::String(latest),
    );
    obj.insert(
        "last_checked_at".to_string(),
        serde_json::Value::String(CODEX_UPDATE_CHECK_FROZEN_AT.to_string()),
    );

    let serialized = serde_json::to_vec(&value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp_path = path.with_extension("json.bc-upd-tmp");
    std::fs::write(&tmp_path, &serialized)?;
    std::fs::rename(&tmp_path, &path)?;
    Ok(())
}

/// Configuration for the embedded tmux server, written next to the app's
/// other runtime assets and passed via `-f` so a fresh server never loads the
/// user's personal `~/.tmux.conf` (prefix remaps, status styling — and most
/// importantly `mouse` surprises) into the web terminal.
///
/// The choices reconcile "Windows-style" copying with wheel scrolling:
/// - `mouse on`: the wheel scrolls pane history via tmux copy-mode, and a
///   plain drag selects text tmux-side.
/// - `set-clipboard on` + the `clipboard` terminal feature: releasing a drag
///   copies the selection and emits OSC 52, which the web terminal's
///   clipboard addon forwards to the system clipboard — select-to-copy with
///   no keystroke.
/// - right-click is unbound from tmux's context menu so the web terminal can
///   use it for paste.
/// - `window-size smallest` (tmux >= 3.2 only): when several browser clients
///   share a workspace, the pane grid fits every client that participates in
///   sizing. Older tmux versions lack the client flags needed to exclude a
///   hidden/stale client, so they keep tmux's default sizing behavior.
/// - `default-shell /bin/sh`: window command strings (our launch bootstrap)
///   are run via `default-shell -c`, and the bootstrap is POSIX sh
///   (`bc_p="$(cat …)"`, `{ …; } | …`) — a fish/csh login shell would fail on
///   it outright. The pane still ends in the USER'S shell: the bootstrap's
///   final `exec "${SHELL:-/bin/sh}"` honors `$SHELL`.
const CLI_TMUX_CONF: &str = "\
# BetterCoding embedded terminal tmux server (socket: bettercoding).
# Written by the backend before each CLI terminal attach - edits are overwritten.
set -g mouse on
set -s set-clipboard on
set -as terminal-features ',xterm*:clipboard'
set -g default-shell /bin/sh
unbind-key -n MouseDown3Pane
";

fn cli_tmux_conf(client_flags_supported: bool) -> String {
    let mut conf = CLI_TMUX_CONF.to_string();
    // New windows and splits inherit the server's global environment, which
    // the bootstrap's `unset` never reaches.
    for name in PARENT_CLAUDE_SESSION_ENV {
        conf.push_str(&format!("set-environment -gu {name}\n"));
    }
    if client_flags_supported {
        conf.push_str("set -g window-size smallest\n");
    }
    conf
}

/// Write the embedded server config (idempotent) and return its path.
fn cli_tmux_conf_path() -> Option<PathBuf> {
    let dir = utils::assets::asset_dir();
    let path = dir.join("cli-tmux.conf");
    let desired = cli_tmux_conf(tmux_client_flags_supported());
    let current = std::fs::read_to_string(&path).ok();
    if current.as_deref() != Some(desired.as_str()) {
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::write(&path, desired).ok()?;
    }
    Some(path)
}

/// Apply the embedded-server options to an ALREADY-RUNNING tmux server (the
/// `-f` config only applies to fresh server starts). Probes `set-clipboard`
/// first so the append-style options aren't re-applied on every attach.
/// Best-effort: no server running is the common case and simply a no-op.
fn ensure_cli_tmux_server_options_on(socket: &str, client_flags_supported: bool) {
    let tmux = |args: &[&str]| {
        std::process::Command::new("tmux")
            .args(["-L", socket])
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
    };

    // A server started before the strip keeps the parent session's variables
    // in its global environment; drop them so new windows start clean.
    let mut unset = Vec::new();
    for name in PARENT_CLAUDE_SESSION_ENV {
        if !unset.is_empty() {
            unset.push(";");
        }
        unset.extend(["set-environment", "-gu", name]);
    }
    let _ = tmux(&unset);

    // default-shell governs how each NEW window command string (our POSIX-sh
    // launch bootstrap) is parsed; apply unconditionally (idempotent, no-op
    // without a running server) so servers started before this option joined
    // the conf don't hand the bootstrap to a fish/csh login shell.
    let migration = if client_flags_supported {
        // This migration MUST stay above the clipboard probe: a production
        // server commonly already has `set-clipboard on`, which makes the
        // probe return early, but may have started before window-size joined
        // the config.
        tmux(&[
            "set-option",
            "-g",
            "default-shell",
            "/bin/sh",
            ";",
            "set-option",
            "-g",
            "window-size",
            "smallest",
        ])
    } else {
        // A server can outlive this backend process. Actively release a
        // `smallest` clamp left by an earlier supported build/probe result.
        tmux(&[
            "set-option",
            "-g",
            "default-shell",
            "/bin/sh",
            ";",
            "set-option",
            "-gu",
            "window-size",
        ])
    };
    match migration {
        Ok(output) if output.status.success() => {}
        Ok(output) => tracing::debug!(
            socket,
            status = %output.status,
            "CLI tmux server option migration exited unsuccessfully"
        ),
        Err(error) => tracing::debug!(
            socket,
            error = %error,
            "Failed to spawn CLI tmux server option migration"
        ),
    }

    let Ok(probe) = tmux(&["show-options", "-s", "set-clipboard"]) else {
        return;
    };
    if !probe.status.success()
        || String::from_utf8_lossy(&probe.stdout).contains("set-clipboard on")
    {
        return;
    }

    let _ = tmux(&["set-option", "-g", "mouse", "on"]);
    let _ = tmux(&["set-option", "-s", "set-clipboard", "on"]);
    let _ = tmux(&[
        "set-option",
        "-as",
        "terminal-features",
        ",xterm*:clipboard",
    ]);
    let _ = tmux(&["unbind-key", "-n", "MouseDown3Pane"]);
}

/// Strict UUID check (8-4-4-4-12 hex). Used to vet a session id before it is
/// interpolated into the bootstrap shell command.
fn is_uuid(s: &str) -> bool {
    Uuid::parse_str(s).is_ok()
}

/// Bound on queued PTY output (chunks of up to 4KB). Full-screen TUI redraws
/// are chatty; if the WebSocket consumer stalls (throttled background tab),
/// the blocking send pauses the PTY reader instead of growing memory —
/// natural terminal backpressure with a ~1MB worst case per session.
const OUTPUT_CHANNEL_CAPACITY: usize = 256;

/// Dedicated BetterCoding tmux socket. Isolation keeps app-owned sessions out
/// of the user's default tmux server and gives them an unambiguous owner.
const DEFAULT_CLI_TMUX_SOCKET: &str = "bettercoding";
/// Dedicated socket for CLI sessions. `BC_CLI_TMUX_SOCKET` overrides it, which
/// keeps test/dev stacks away from production; it is read once.
pub(crate) fn cli_tmux_socket() -> &'static str {
    static SOCKET: OnceLock<String> = OnceLock::new();
    SOCKET
        .get_or_init(|| {
            std::env::var("BC_CLI_TMUX_SOCKET")
                .unwrap_or_else(|_| DEFAULT_CLI_TMUX_SOCKET.to_string())
        })
        .as_str()
}

/// Bound CLI tmux control commands so a wedged server cannot retain a request
/// task indefinitely.
const CLI_TMUX_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

const CLI_TMUX_SESSION_PREFIX: &str = "bc_";

/// tmux session name for a workspace's CLI-mode terminal. `simple()` (32 hex
/// chars, no hyphens) avoids tmux-special characters.
pub fn cli_tmux_session_name(workspace_id: Uuid) -> String {
    format!("{CLI_TMUX_SESSION_PREFIX}{}", workspace_id.simple())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliTmuxSessionProbe {
    Present,
    Absent,
    Unknown,
}

/// A workspace's tmux session pinned to one immutable delivery target, so a
/// multi-step prompt delivery always addresses the same socket and session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliTmuxTarget {
    workspace_id: Uuid,
    socket: String,
    session_name: String,
}

fn owned_cli_tmux_target_on(workspace_id: Uuid, socket: &str) -> CliTmuxTarget {
    CliTmuxTarget {
        workspace_id,
        socket: socket.to_string(),
        session_name: cli_tmux_session_name(workspace_id),
    }
}

/// Build the attach-or-create tmux client argv, with the app config, working
/// directory and bootstrap for a session that does not exist yet.
struct CliTmuxArgv<'a> {
    workspace_id: Uuid,
    attach_only: bool,
    socket: &'a str,
    conf: Option<&'a Path>,
    connect_hidden: bool,
    working_dir: &'a Path,
    bootstrap: &'a str,
}

fn cli_tmux_argv_on(input: CliTmuxArgv<'_>) -> Vec<std::ffi::OsString> {
    let CliTmuxArgv {
        workspace_id,
        attach_only,
        socket,
        conf,
        connect_hidden,
        working_dir,
        bootstrap,
    } = input;
    let mut args = vec!["-L".into(), socket.into()];
    if let Some(conf) = conf {
        args.push("-f".into());
        args.push(conf.as_os_str().to_owned());
    }
    if attach_only {
        args.push("attach-session".into());
        if connect_hidden {
            args.extend(["-f".into(), "ignore-size".into()]);
        }
        args.extend([
            "-t".into(),
            format!("={}", cli_tmux_session_name(workspace_id)).into(),
        ]);
        return args;
    }
    args.push("new-session".into());
    if connect_hidden {
        args.push("-f".into());
        args.push("ignore-size".into());
    }
    args.extend([
        "-A".into(),
        "-s".into(),
        cli_tmux_session_name(workspace_id).into(),
        "-c".into(),
        working_dir.as_os_str().to_owned(),
        bootstrap.into(),
    ]);
    args
}

/// Classify `tmux has-session` without mistaking arbitrary client failures for absence.
///
/// Live testing against a real tmux 3.4 binary exposed wording that unit-only
/// coverage had missed: a socket that has never had a server reports `No such
/// file or directory`. For an existence check, that is semantically equivalent
/// to `no server running`: a never-created socket behaves like one whose server
/// exited cleanly, and neither can contain a session. Other connection errors
/// remain unknown so callers fail closed.
fn classify_cli_tmux_session_probe(success: bool, stderr: &str) -> CliTmuxSessionProbe {
    if success {
        CliTmuxSessionProbe::Present
    } else if stderr.contains("can't find session")
        || stderr.contains("no server running on")
        || stderr
            .to_ascii_lowercase()
            .contains("no such file or directory")
    {
        CliTmuxSessionProbe::Absent
    } else {
        CliTmuxSessionProbe::Unknown
    }
}

async fn probe_tmux_session_on(socket: &str, session_name: &str) -> CliTmuxSessionProbe {
    match run_cli_tmux_output(&[
        "-L",
        socket,
        "has-session",
        "-t",
        &format!("={session_name}"),
    ])
    .await
    {
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let probe = classify_cli_tmux_session_probe(output.status.success(), &stderr);
            if probe == CliTmuxSessionProbe::Unknown {
                tracing::warn!(
                    socket,
                    session_name,
                    status = %output.status,
                    stderr = %stderr,
                    "CLI tmux session probe returned an unrecognized error; session state is unknown"
                );
            }
            probe
        }
        Err(error) => {
            tracing::warn!(
                socket,
                session_name,
                error,
                "CLI tmux session probe failed; session state is unknown"
            );
            CliTmuxSessionProbe::Unknown
        }
    }
}

/// Whether the workspace's session exists on `socket`. An unreadable socket is
/// an error, never mistaken for an empty one.
async fn locate_cli_tmux_session_on(workspace_id: Uuid, socket: &str) -> Result<bool, PtyError> {
    match probe_tmux_session_on(socket, &cli_tmux_session_name(workspace_id)).await {
        CliTmuxSessionProbe::Present => Ok(true),
        CliTmuxSessionProbe::Absent => Ok(false),
        CliTmuxSessionProbe::Unknown => Err(PtyError::CliTmuxStateUnknown(workspace_id)),
    }
}

async fn locate_cli_tmux_session(workspace_id: Uuid) -> Result<bool, PtyError> {
    if !tmux_available() {
        return Ok(false);
    }
    locate_cli_tmux_session_on(workspace_id, cli_tmux_socket()).await
}

/// Pin a workspace's tmux target for a multi-step operation. `None` means tmux
/// is unavailable or its state is unreadable.
pub async fn locate_cli_tmux_target(workspace_id: Uuid) -> Option<CliTmuxTarget> {
    if !tmux_available() {
        return None;
    }
    locate_cli_tmux_session(workspace_id).await.ok()?;
    Some(owned_cli_tmux_target_on(workspace_id, cli_tmux_socket()))
}

/// Whether the exact pinned tmux target still exists. Timeout and command
/// errors are treated as session-not-found.
pub async fn cli_tmux_target_exists(target: &CliTmuxTarget) -> bool {
    probe_tmux_session_on(&target.socket, &target.session_name).await
        == CliTmuxSessionProbe::Present
}

#[cfg(test)]
async fn cli_tmux_session_exists_on(workspace_id: Uuid, socket: &str) -> bool {
    locate_cli_tmux_session_on(workspace_id, socket)
        .await
        // This bool only gates prompt parking. The create-time locator repeats
        // the probe and fails closed instead of creating on an unknown state.
        .unwrap_or(false)
}

/// Whether a workspace's CLI tmux session already exists. Lets the terminal
/// route consume the parked initial prompt ONLY on the genuine first attach:
/// reattaches (switch away/back) and post-tmux-death reconnects see no parked
/// prompt and the bootstrap's `--continue` fallback takes over instead of
/// replaying the prompt. `=` forces exact-name matching.
pub async fn cli_tmux_session_exists(workspace_id: Uuid) -> bool {
    cli_tmux_session_exists_checked(workspace_id)
        .await
        .unwrap_or(false)
}

/// Fallible counterpart used by writer-lease and spawn decisions. Unlike the
/// bool helper, an unreadable socket is never collapsed into absence.
pub async fn cli_tmux_session_exists_checked(workspace_id: Uuid) -> Result<bool, PtyError> {
    if !tmux_available() {
        return Ok(false);
    }
    locate_cli_tmux_session(workspace_id).await
}

/// Whether CLI mode can actually run claude in a tmux session (vs. degrading
/// to an ephemeral shell). The terminal route uses this to decide whether to
/// deliver+clear a parked CLI-first prompt: with tmux down the bootstrap
/// can't hand the prompt to claude, so the prompt must stay parked rather
/// than be cleared into the void. Because the result is process-cached, a
/// `true` here guarantees `create_session` also takes the tmux branch.
pub fn cli_tmux_available() -> bool {
    tmux_available()
}

/// Whether THE EXPECTED AGENT (`program`, the spec's binary name) currently
/// runs anywhere in a workspace's CLI pane process tree. `None` when the pane
/// itself can't be read (session gone).
///
/// tmux runs our bootstrap string via `default-shell -c`, and every launch
/// stage shares that shell's process group — so `#{pane_current_command}`
/// reports the outer shell for the pane's whole life (verified empirically)
/// and can't distinguish "agent running" from "fallback shell". Instead this
/// walks the pane's process SUBTREE (from `#{pane_pid}` down) looking for a
/// process whose comm IS the expected agent.
///
/// The whole subtree, not just the pane root and its direct children, because
/// node-wrapped agents run the native binary as a GRANDCHILD: `codex` ships as
/// a `#!/usr/bin/env node` launcher that `spawn`s the native `codex` binary, so
/// the pane tree is `sh → node → codex`. A shebang exec sets comm to the
/// interpreter (`node`), NOT the script basename (verified on a scratch
/// socket), and we deliberately do NOT accept the intermediate `node` as an
/// agent — so a direct-children-only probe would never confirm a node-wrapped
/// agent's delivery, stranding its parked prompt for replay on the next fresh
/// launch. Matching the EXACT program name (not "any non-shell") still keeps a
/// user's vim/npm inside the missing-binary fallback shell from satisfying the
/// paste gate.
///
/// Takes an already-located target so a multi-step caller never re-runs the
/// dual-home locator; the tmux pane probe is bounded like the locator probes.
pub async fn cli_pane_agent_running_at(target: &CliTmuxTarget, program: &str) -> Option<bool> {
    let (pane_pid, listing) = pane_process_listing(target).await?;
    Some(pane_subtree_has_program(&listing, pane_pid, program))
}

/// Binary names of the agents CLI mode can launch (`CliLaunchSpec::program`
/// of every shipped `interactive_cli_spec`).
pub const CLI_AGENT_PROGRAMS: &[&str] = &["claude", "codex", "agy"];

/// Which of `programs` owns the pane, from ONE process snapshot. When several
/// run (an agent can run another as a tool: claude shelling out to
/// `codex exec`), the one closest to the pane root wins, since that is the
/// TUI reading the pane's input; list order breaks ties. `None` when the pane
/// can't be read.
pub async fn cli_pane_agent_program_at<'a>(
    target: &CliTmuxTarget,
    programs: &[&'a str],
) -> Option<Option<&'a str>> {
    let (pane_pid, listing) = pane_process_listing(target).await?;
    Some(first_program_in_pane_subtree(&listing, pane_pid, programs))
}

/// Ownership is decided among every shipped agent, including agents the caller excludes.
fn owner_among<'a>(ps_listing: &str, root_pid: u32, programs: &[&'a str]) -> Option<&'a str> {
    let order: Vec<&str> = programs
        .iter()
        .copied()
        .chain(
            CLI_AGENT_PROGRAMS
                .iter()
                .copied()
                .filter(|agent| !programs.contains(agent)),
        )
        .collect();
    let owner = first_program_in_pane_subtree(ps_listing, root_pid, &order)?;
    programs.iter().copied().find(|program| *program == owner)
}

fn first_program_in_pane_subtree<'a>(
    ps_listing: &str,
    root_pid: u32,
    programs: &[&'a str],
) -> Option<&'a str> {
    let (comm_by_pid, children) = parse_ps_tree(ps_listing);
    // Breadth-first from the pane root, one depth level at a time.
    let mut level = vec![root_pid];
    let mut visited = HashSet::new();
    while !level.is_empty() {
        level.retain(|pid| visited.insert(*pid));
        let found = programs.iter().copied().find(|program| {
            level.iter().any(|pid| {
                comm_by_pid
                    .get(pid)
                    .is_some_and(|comm| comm_matches_program(comm, program))
            })
        });
        if found.is_some() {
            return found;
        }
        level = level
            .iter()
            .filter_map(|pid| children.get(pid))
            .flatten()
            .copied()
            .collect();
    }
    None
}

async fn selected_cli_pane(target: &CliTmuxTarget) -> Option<(String, u32)> {
    let output = run_cli_tmux(&[
        "-L",
        &target.socket,
        "display-message",
        "-p",
        "-t",
        &target.session_name,
        "#{session_name}\t#{pane_id}\t#{pane_pid}",
    ])
    .await
    .ok()?;
    let row = std::str::from_utf8(&output.stdout).ok()?;
    let mut fields = row.trim_end().split('\t');
    if fields.next()? != target.session_name {
        return None;
    }
    let pane = fields.next()?;
    pane.strip_prefix('%')?.parse::<u32>().ok()?;
    Some((pane.to_owned(), fields.next()?.parse().ok()?))
}

#[cfg(target_os = "linux")]
async fn exact_cli_pane_pid(socket: &str, session: &str, pane: &str) -> Option<u32> {
    probe_exact_cli_pane_pid(socket, session, pane)
        .await
        .flatten()
}

async fn probe_exact_cli_pane_pid(socket: &str, session: &str, pane: &str) -> Option<Option<u32>> {
    let output = run_cli_tmux_output(&[
        "-L",
        socket,
        "display-message",
        "-p",
        "-t",
        pane,
        "#{session_name}\t#{pane_id}\t#{pane_pid}",
    ])
    .await
    .ok()?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        return (output.status.code() == Some(1)
            && (error.trim() == format!("can't find pane: {pane}")
                || cli_tmux_list_exit_is_definitively_empty(&error)))
        .then_some(None);
    }
    let row = std::str::from_utf8(&output.stdout)
        .ok()?
        .trim_end_matches('\n');
    if row.is_empty() {
        return Some(None);
    }
    let mut fields = row.split('\t');
    let (found_session, found_pane, pid) =
        (fields.next()?, fields.next()?, fields.next()?.parse().ok()?);
    Some((found_session == session && found_pane == pane).then_some(pid))
}

#[cfg(target_os = "linux")]
pub async fn claude_processes_in_exact_pane(workspace_id: Uuid, pane: &str) -> Option<Vec<u32>> {
    let Some(root) = probe_exact_cli_pane_pid(
        cli_tmux_socket(),
        &cli_tmux_session_name(workspace_id),
        pane,
    )
    .await?
    else {
        return Some(Vec::new());
    };
    let listing = process_listing().await?;
    // A partial /proc snapshot cannot establish absence if it missed the pane root.
    let (processes, _) = parse_ps_tree(&listing);
    processes
        .contains_key(&root)
        .then(|| pane_subtree_program_pids(&listing, root, "claude"))
}

async fn pane_process_listing(target: &CliTmuxTarget) -> Option<(u32, String)> {
    let output = run_cli_tmux(&[
        "-L",
        &target.socket,
        "list-panes",
        "-t",
        &target.session_name,
        "-F",
        "#{pane_pid}",
    ])
    .await
    .ok()?;
    let pane_pid = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()?
        .trim()
        .parse::<u32>()
        .ok()?;

    // One process snapshot, walked in-process: a single snapshot instead of an
    // unbounded fan-out of `pgrep -P` calls, and a consistent view of the tree.
    Some((pane_pid, process_listing().await?))
}

/// The `pid ppid comm` lines of `ps -eo pid=,ppid=,comm=`, read from `/proc`
/// so frequent pane probes do not each spawn a `ps` that scans every process.
#[cfg(target_os = "linux")]
async fn process_listing() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        let mut listing = String::new();
        for entry in std::fs::read_dir("/proc").ok()?.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            // The process may have exited since the directory read.
            let Ok(stat) = std::fs::read(format!("/proc/{pid}/stat")) else {
                continue;
            };
            // The kernel cuts comm at 15 bytes, even inside a UTF-8 character.
            if let Some((ppid, comm)) = parse_proc_stat(&String::from_utf8_lossy(&stat)) {
                listing.push_str(&format!("{pid} {ppid} {comm}\n"));
            }
        }
        Some(listing)
    })
    .await
    .ok()?
}

#[cfg(not(target_os = "linux"))]
async fn process_listing() -> Option<String> {
    let snapshot = tokio::process::Command::new("ps")
        .args(["-eo", "pid=,ppid=,comm="])
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    snapshot
        .status
        .success()
        .then(|| String::from_utf8_lossy(&snapshot.stdout).into_owned())
}

/// `(ppid, comm)` from a `/proc/<pid>/stat` line. `comm` sits in the outermost
/// parentheses and may itself hold spaces or `)`; control characters become
/// `?` as in `ps`, so one process stays on one listing line. A zombie gets the
/// ` <defunct>` suffix `ps` adds, so an unreaped agent never matches a program.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_stat(stat: &str) -> Option<(u32, String)> {
    let (head, rest) = stat.rsplit_once(')')?;
    let comm = printable(head.split_once('(')?.1);
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    let ppid = fields.next()?.parse().ok()?;
    Some((
        ppid,
        if state == "Z" {
            format!("{comm} <defunct>")
        } else {
            comm
        },
    ))
}

fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// One matching process from the live pane subtree. The PID is exposed so the
/// authoritative writer probe can compare `/proc/<pid>/cwd` without taking a
/// second, potentially different process-tree snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliPaneAgentProcess {
    pub pid: u32,
    pub cmdline: String,
    /// Exact argument vector (`/proc/<pid>/cmdline` on Linux). `None` where
    /// it cannot be read: `cmdline` joins arguments with spaces, so it cannot
    /// tell a prompt from the arguments around it.
    pub argv: Option<Vec<String>>,
}

/// The agent that owns the pane (of `programs`, chosen as in
/// [`cli_pane_agent_program_at`]) and every process of that agent in the pane
/// subtree, all from one process snapshot. `(None, [])` means no listed agent
/// runs. `None` means tmux, the pane PID, the process snapshot, or a command
/// line was unreadable and callers must fail closed.
pub async fn cli_pane_agent_processes<'a>(
    workspace_id: Uuid,
    programs: &[&'a str],
) -> Option<(Option<&'a str>, Vec<CliPaneAgentProcess>)> {
    let target = locate_cli_tmux_target(workspace_id).await?;
    cli_pane_agent_processes_at(&target, programs).await
}

async fn cli_pane_agent_processes_at<'a>(
    target: &CliTmuxTarget,
    programs: &[&'a str],
) -> Option<(Option<&'a str>, Vec<CliPaneAgentProcess>)> {
    let (pane_pid, listing) = pane_process_listing(target).await?;
    let Some(program) = first_program_in_pane_subtree(&listing, pane_pid, programs) else {
        return Some((None, Vec::new()));
    };
    let mut processes = Vec::new();
    for pid in pane_subtree_program_pids(&listing, pane_pid, program) {
        let argv = process_argv(pid);
        let cmdline = match &argv {
            // `ps -o args=` text, without spawning `ps`.
            Some(argv) => printable(&argv.join(" ")).trim().to_string(),
            // No readable argument vector (exited, zombie, or not Linux): ask
            // `ps`, which fails or reports `[comm]` as before.
            None => {
                let output = tokio::process::Command::new("ps")
                    .args(["-p", &pid.to_string(), "-o", "args="])
                    .stderr(std::process::Stdio::null())
                    .output()
                    .await
                    .ok()?;
                if !output.status.success() {
                    return None;
                }
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            }
        };
        processes.push(CliPaneAgentProcess { pid, cmdline, argv });
    }
    Some((Some(program), processes))
}

#[cfg(target_os = "linux")]
fn process_argv(pid: u32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let raw = raw.strip_suffix(&[0]).unwrap_or(&raw);
    (!raw.is_empty()).then(|| {
        raw.split(|byte| *byte == 0)
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect()
    })
}

#[cfg(not(target_os = "linux"))]
fn process_argv(_pid: u32) -> Option<Vec<String>> {
    None
}

/// Whether `program` runs anywhere in the process subtree rooted at `root_pid`
/// (inclusive), given a `ps -eo pid=,ppid=,comm=` snapshot. Pure so the tree
/// walk — the part that decides whether a node-wrapped agent grandchild counts
/// — is unit testable without a live process tree.
fn pane_subtree_has_program(ps_listing: &str, root_pid: u32, program: &str) -> bool {
    !pane_subtree_program_pids(ps_listing, root_pid, program).is_empty()
}

/// `ps -eo pid=,ppid=,comm=` snapshot as (comm by pid, children by ppid).
fn parse_ps_tree(ps_listing: &str) -> (HashMap<u32, &str>, HashMap<u32, Vec<u32>>) {
    let mut comm_by_pid: HashMap<u32, &str> = HashMap::new();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for line in ps_listing.lines() {
        // `ps` right-justifies pid/ppid; split off exactly those two fields and
        // keep the WHOLE remainder as comm — a comm can contain spaces (macOS
        // `comm=` reports a full path, e.g. `/Applications/My App/codex`), and
        // splitting it at the first space would strand a space-containing agent
        // path (normalize_comm reduces it to the basename for the match).
        let rest = line.trim_start();
        let Some((pid, rest)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        let Some((ppid, comm)) = rest.trim_start().split_once(char::is_whitespace) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else {
            continue;
        };
        comm_by_pid.insert(pid, comm.trim());
        children.entry(ppid).or_default().push(pid);
    }
    (comm_by_pid, children)
}

fn pane_subtree_program_pids(ps_listing: &str, root_pid: u32, program: &str) -> Vec<u32> {
    let (comm_by_pid, children) = parse_ps_tree(ps_listing);
    // Depth-first from the pane root, inclusive. `visited` guards against a
    // malformed snapshot: a real ppid graph is a forest and can't cycle, but a
    // torn read must not spin.
    let mut stack = vec![root_pid];
    let mut visited = HashSet::new();
    let mut matches = Vec::new();
    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        if comm_by_pid
            .get(&pid)
            .is_some_and(|comm| comm_matches_program(comm, program))
        {
            matches.push(pid);
        }
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids);
        }
    }
    matches
}

/// Whether a `ps`/`pgrep` process name is the expected agent binary. The
/// kernel truncates comm to 15 bytes (`TASK_COMM_LEN` - 1), so long program
/// names match on their truncated prefix; comparison happens on the
/// normalized basename so `/usr/local/bin/claude` and `claude` agree.
fn comm_matches_program(comm: &str, program: &str) -> bool {
    let comm = normalize_comm(comm);
    let program = normalize_comm(program);
    comm == program
        || (program.len() > 15 && program.get(..15).is_some_and(|prefix| comm == prefix))
}

/// Normalize a `ps` process name for comparison: login shells report as
/// `-zsh`, and macOS `ps -o comm=` can report a full path.
fn normalize_comm(comm: &str) -> &str {
    let comm = comm.trim().trim_start_matches('-');
    comm.rsplit('/').next().unwrap_or(comm)
}

/// Recover the workspace id from a `bc_` session name. Other namespaces and
/// malformed UUIDs are rejected.
pub(crate) fn workspace_id_from_cli_session_name(name: &str) -> Option<Uuid> {
    let hex = name.strip_prefix(CLI_TMUX_SESSION_PREFIX)?;
    if hex.len() != 32 {
        return None;
    }
    Uuid::parse_str(hex).ok()
}

async fn kill_cli_tmux_sessions_on(workspace_id: Uuid, socket: &str, reason: &str) -> bool {
    tracing::info!(%workspace_id, socket, reason, "killing CLI tmux session");
    let session_name = cli_tmux_session_name(workspace_id);
    match run_cli_tmux_output(&[
        "-L",
        socket,
        "kill-session",
        "-t",
        &format!("={session_name}"),
    ])
    .await
    {
        Ok(output) => {
            let status = output.status;
            tracing::info!(%workspace_id, socket, reason, success = status.success(), "CLI tmux session kill completed");
            status.success()
        }
        Err(error) => {
            tracing::warn!(%workspace_id, socket, reason, %error, "CLI tmux session kill failed");
            false
        }
    }
}

/// Best-effort kill of a workspace's CLI tmux session so it cannot outlive
/// its worktree. `=` forces exact-name matching; tmux `-t` is otherwise a
/// prefix match.
pub async fn kill_cli_tmux_session(workspace_id: Uuid, reason: &str) {
    if tmux_available() {
        kill_cli_tmux_sessions_on(workspace_id, cli_tmux_socket(), reason).await;
    }
    // Drop any transient prompt file AFTER the session is dead (covers the
    // never-attached case where the bootstrap never ran to self-delete it).
    // Order matters: removing the file first could yank it from under a
    // bootstrap that is between `command -v` and `cat` — launching the agent
    // with an empty prompt while a concurrent delivery confirmation reads
    // "file gone + agent up" as delivered and clears the parked DB copy.
    remove_cli_prompt_file(workspace_id);
}

/// Capture the visible content of a workspace's CLI tmux pane (best-effort).
/// Returns `None` when tmux is down or the session doesn't exist. The loop
/// supervisor uses this to spot usage/rate-limit banners and to tell whether
/// the agent is idle — CLI pane output is otherwise ephemeral (streamed to the
/// browser, never persisted), so this is the only server-side view of it.
pub async fn capture_cli_pane(workspace_id: Uuid) -> Option<String> {
    // Pane-targeting commands (capture-pane / send-keys) reject the `=exact`
    // session-target syntax; they take a pane target. A full 32-hex `bc_*`
    // name cannot prefix another valid session in its namespace, so the bare
    // name resolves unambiguously to this session's sole pane.
    let target = locate_cli_tmux_target(workspace_id).await?;
    let output = run_cli_tmux(&[
        "-L",
        &target.socket,
        "capture-pane",
        "-p",
        "-t",
        &target.session_name,
    ])
    .await
    .ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Type `text` into a workspace's CLI tmux pane and submit it (Enter), as if the
/// user typed it. This is the only way to re-prompt a LIVE, detached agent: the
/// parked `pending_cli_prompt` path only fires when a fresh tmux session is
/// created, so an already-running pane needs keystroke injection. Every text
/// is staged through a namespaced tmux buffer and bracketed-pasted (for
/// Claude Code, one short paste per line, see [`claude_paste_stream`]), then
/// Enter is sent as a separate key. Typing text as keys (`send-keys -l`) is not
/// used: Codex reads a fast burst of typed characters as a paste and turns
/// the Enter that follows into a newline, leaving the text unsubmitted, and
/// multi-line text typed as keys would submit at its first newline. A paste
/// has no argv size limit either. Sends only when a CLI agent owns the pane,
/// so text never reaches the fallback shell. Best-effort.
pub async fn send_cli_keys(workspace_id: Uuid, text: &str) -> CliSendResult {
    let Some(target) = locate_cli_tmux_target(workspace_id).await else {
        return CliSendResult::NotDelivered;
    };
    send_cli_keys_to_live_agent(&target, CLI_AGENT_PROGRAMS, text)
        .await
        .unwrap_or(CliSendResult::NotDelivered)
}

/// How far a CLI send got. Text that reached the pane but whose Enter failed
/// is distinct from a failed delivery: it sits in the TUI's input box, so a
/// caller must not re-deliver it (that doubles the prompt), and it is not a
/// submitted turn either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliSendResult {
    NotDelivered,
    UnverifiedConversation,
    DeliveredUnsubmitted,
    Submitted,
}

impl CliSendResult {
    /// The text reached the pane (submitted or not).
    pub fn delivered(self) -> bool {
        matches!(self, Self::DeliveredUnsubmitted | Self::Submitted)
    }
}

/// Per-workspace send lock. A send is several tmux commands (paste, then
/// Enter); without this, two concurrent senders (collab router, loop
/// supervisor, rename, deferred prompt, composer) could interleave as
/// paste A, paste B, Enter, Enter and submit one merged prompt. Entries no
/// sender holds are pruned on each lookup, so the map stays as small as the
/// set of in-flight sends.
fn cli_send_lock(workspace_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    locks.entry(workspace_id).or_default().clone()
}

/// Send and submit text to one already-located target without allowing a
/// second locator pass to switch homes midway through the transaction.
pub async fn send_cli_keys_to(target: &CliTmuxTarget, text: &str) -> CliSendResult {
    send_detached(target, None, text)
        .await
        .unwrap_or(CliSendResult::NotDelivered)
}

/// Like [`send_cli_keys_to`], but only when one of `programs` owns the pane,
/// probed under the send lock so a send queued behind another cannot act on a
/// stale check. `None` means no listed agent is live (or the pane is
/// unreadable) and nothing was sent.
pub async fn send_cli_keys_to_live_agent(
    target: &CliTmuxTarget,
    programs: &[&str],
    text: &str,
) -> Option<CliSendResult> {
    send_detached(target, Some(programs), text).await
}

/// Check the conversation under the send lock and address the verified pane by ID.
pub async fn send_cli_keys_to_confirmed_claude(
    target: &CliTmuxTarget,
    confirmed: &ConfirmedClaudePane,
    pty: &PtyService,
    text: &str,
) -> CliSendResult {
    #[cfg(target_os = "linux")]
    {
        let _guard = cli_send_lock(target.workspace_id).lock_owned().await;
        if !confirmed_claude_still_in_pane(target, confirmed, pty).await {
            return CliSendResult::NotDelivered;
        }
        send_cli_keys_locked(target, &confirmed.pane, "claude", text).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (target, confirmed, pty, text);
        CliSendResult::NotDelivered
    }
}

pub async fn confirmed_claude_still_in_pane(
    target: &CliTmuxTarget,
    confirmed: &ConfirmedClaudePane,
    pty: &PtyService,
) -> bool {
    #[cfg(target_os = "linux")]
    {
        let pane = &confirmed.pane;
        let Some(root) = exact_cli_pane_pid(&target.socket, &target.session_name, pane).await
        else {
            return false;
        };
        let row = format!("{}\t{pane}\t{root}", target.session_name);
        read_claude_pane(target, &row, Some(&confirmed.native_id), pty)
            .and_then(|(_, observed)| observed)
            .as_ref()
            == Some(confirmed)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (target, confirmed, pty);
        false
    }
}

pub(crate) async fn send_collaboration_keys(
    target: &CliTmuxTarget,
    pty: &PtyService,
    program: &str,
    native_id: Option<&str>,
    guarded_pane: Option<&str>,
    text: &str,
) -> bool {
    let (target, pty, program, native_id, guarded_pane, text) = (
        target.clone(),
        pty.clone(),
        program.to_owned(),
        native_id.map(str::to_owned),
        guarded_pane.map(str::to_owned),
        text.to_owned(),
    );
    tokio::spawn(async move {
        let _guard = cli_send_lock(target.workspace_id).lock_owned().await;
        let pane = match workspace_claude_resume(&target, native_id.as_deref(), &pty).await {
            Some(ClaudePaneResume::Confirmed) if program == "claude" => {
                let Some(native_id) = native_id.as_deref() else {
                    return false;
                };
                let Some(pane) = confirmed_claude_pane(&target, native_id, &pty).await else {
                    return false;
                };
                if guarded_pane.as_ref() != Some(&pane) {
                    return false;
                }
                pane
            }
            Some(ClaudePaneResume::Unguarded) if guarded_pane.is_none() => {
                // Pin even an unguarded destination before testing its owner.
                let Some((pane, pid)) = selected_cli_pane(&target).await else {
                    return false;
                };
                let Some(listing) = process_listing().await else {
                    return false;
                };
                if owner_among(&listing, pid, &[program.as_str()]).is_none() {
                    return false;
                }
                pane
            }
            _ => return false,
        };
        send_cli_keys_locked(&target, &pane, &program, &text)
            .await
            .delivered()
    })
    .await
    .unwrap_or(false)
}

/// Run lock, optional ownership probe, paste and Enter as one spawned task. A
/// caller whose future is dropped (an HTTP client disconnecting) then cannot
/// release the lock between paste and Enter, which would let the next sender
/// join its text to this one, or skip the staged buffer's cleanup.
async fn send_detached(
    target: &CliTmuxTarget,
    programs: Option<&[&str]>,
    text: &str,
) -> Option<CliSendResult> {
    let target = target.clone();
    let programs: Option<Vec<String>> =
        programs.map(|programs| programs.iter().map(|p| p.to_string()).collect());
    let text = text.to_owned();
    let workspace_id = target.workspace_id;
    tokio::spawn(async move {
        let _guard = cli_send_lock(target.workspace_id).lock_owned().await;
        let (pane, program) = match &programs {
            Some(programs) => {
                let programs: Vec<&str> = programs.iter().map(String::as_str).collect();
                let (pane, pid) = selected_cli_pane(&target).await?;
                let listing = process_listing().await?;
                let program = owner_among(&listing, pid, &programs)?;
                (pane, program)
            }
            None => (target.session_name.clone(), ""),
        };
        Some(send_cli_keys_locked(&target, &pane, program, &text).await)
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%workspace_id, %error, "CLI send task failed");
        Some(CliSendResult::NotDelivered)
    })
}

/// Bracketed-paste end marker. Text holding it would close the paste early
/// and the rest would reach the TUI as key input.
const BRACKETED_PASTE_END: &str = "\x1b[201~";

/// Bracketed-paste start marker.
const BRACKETED_PASTE_START: &str = "\x1b[200~";

/// Longest single paste Claude Code keeps as typed input, in UTF-16 units
/// with each tab counted as four (Claude expands tabs in pastes). Claude Code
/// 2.1.283 turns a paste longer than 800 units, or with more than
/// `min(2, rows - 10)` line breaks, into a `[Pasted text #N]` placeholder and
/// sends it wrapped in `<pasted_content>` tags, which the model reads as
/// quoted material rather than the user's own words. Kept below 800 for
/// margin.
const CLAUDE_INLINE_PASTE_MAX_UNITS: usize = 512;

/// Claude Code input stream for `text`: every line split into bracketed
/// pastes short enough to stay inline, and a bare LF (Ctrl+J, Claude's
/// "insert newline" key) between lines. No paste holds a line break, so the
/// pane height cannot push one over the placeholder threshold, and the
/// submitted turn is the plain text (tabs become four spaces, as in any
/// Claude paste).
fn claude_paste_stream(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 32 + 16);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    for (index, line) in normalized.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let mut units = 0;
        for ch in line.chars() {
            let width = if ch == '\t' { 4 } else { ch.len_utf16() };
            if units == 0 || units + width > CLAUDE_INLINE_PASTE_MAX_UNITS {
                if units > 0 {
                    out.push_str(BRACKETED_PASTE_END);
                }
                out.push_str(BRACKETED_PASTE_START);
                units = 0;
            }
            out.push(ch);
            units += width;
        }
        if units > 0 {
            out.push_str(BRACKETED_PASTE_END);
        }
    }
    out
}

/// `program` is the agent the ownership probe found in the pane (empty when
/// the caller skipped the probe).
async fn send_cli_keys_locked(
    target: &CliTmuxTarget,
    pane: &str,
    program: &str,
    text: &str,
) -> CliSendResult {
    if program == executors::executors::antigravity::PROGRAM {
        return CliSendResult::UnverifiedConversation;
    }
    if text.contains(BRACKETED_PASTE_END) {
        tracing::warn!(
            "CLI send to workspace {} refused: text holds the bracketed-paste end marker",
            target.workspace_id
        );
        return CliSendResult::NotDelivered;
    }
    // Bare name (not `=exact`): send-keys/paste-buffer take a pane target, for
    // which the `=` session-target syntax is rejected. Unambiguous given
    // full-hex names.
    let delivered = if program == "claude" {
        // Claude always enables bracketed paste at its prompt, so the stream
        // carries its own markers and goes out verbatim (`-r` keeps each LF a
        // Ctrl+J instead of tmux's default CR, which would submit the line).
        paste_via_tmux_buffer(target, pane, &claude_paste_stream(text), "-r").await
    } else {
        paste_via_tmux_buffer(target, pane, text, "-p").await
    };
    if !delivered {
        return CliSendResult::NotDelivered;
    }

    // The text is already IN the pane; failing the whole send over a flaky
    // Enter would make the caller re-deliver the text on top of the residue
    // (a doubled prompt). Retry the Enter once, then report it delivered but
    // unsubmitted (the user can press Enter themselves).
    for _ in 0..2 {
        if run_cli_tmux(&["-L", &target.socket, "send-keys", "-t", pane, "Enter"])
            .await
            .is_ok()
        {
            return CliSendResult::Submitted;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    tracing::warn!(
        "CLI send to workspace {}: text delivered but Enter failed; \
         left unsubmitted in the pane",
        target.workspace_id
    );
    CliSendResult::DeliveredUnsubmitted
}

/// Stage `text` into a per-workspace tmux buffer via `load-buffer -` (text on
/// stdin, so no argv-length limit) and bracketed-paste it into the pane. The
/// buffer is namespaced (`bc_prompt_<wsid>`) and deleted on paste (`-d`) because
/// tmux buffers are server-global — otherwise concurrent workspaces could
/// cross-deliver. `-p` (bracketed paste) makes the TUI treat multi-line text as
/// one paste so embedded newlines don't submit early.
async fn load_cli_tmux_buffer(target: &CliTmuxTarget, buffer: &str, text: &str) -> bool {
    use tokio::io::AsyncWriteExt;

    tokio::time::timeout(CLI_TMUX_COMMAND_TIMEOUT, async {
        let mut child = match tokio::process::Command::new("tmux")
            .args(["-L", &target.socket, "load-buffer", "-b", buffer, "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(_) => return false,
        };

        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill().await;
            return false;
        };
        if stdin.write_all(text.as_bytes()).await.is_err() {
            drop(stdin);
            let _ = child.kill().await;
            return false;
        }
        let _ = stdin.shutdown().await;
        drop(stdin);

        child.wait().await.map(|s| s.success()).unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

/// `mode` is `-p` (tmux adds the bracketed-paste markers) or `-r` (payload
/// sent verbatim, LF kept as LF).
async fn paste_via_tmux_buffer(target: &CliTmuxTarget, pane: &str, text: &str, mode: &str) -> bool {
    // Per-send sequence number on top of the workspace namespace: two
    // concurrent sends to the SAME workspace (e.g. a loop wake-up racing a
    // deferred initial-prompt delivery) must not overwrite each other's buffer
    // between load and paste.
    static SEND_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEND_SEQ.fetch_add(1, Ordering::Relaxed);
    let buffer = cli_tmux_prompt_buffer_name(target.workspace_id, seq);

    if !load_cli_tmux_buffer(target, &buffer, text).await {
        let _ = run_cli_tmux(&["-L", &target.socket, "delete-buffer", "-b", &buffer]).await;
        return false;
    }

    let pasted = run_cli_tmux(&[
        "-L",
        &target.socket,
        "paste-buffer",
        "-d",
        mode,
        "-b",
        &buffer,
        "-t",
        pane,
    ])
    .await
    .is_ok();
    if !pasted {
        // `-d` only fires on a successful paste; don't leave the staged prompt
        // readable in the server-global buffer list after a failed one.
        let _ = run_cli_tmux(&["-L", &target.socket, "delete-buffer", "-b", &buffer]).await;
    }
    pasted
}

fn cli_tmux_prompt_buffer_name(workspace_id: Uuid, sequence: u64) -> String {
    format!("bc_prompt_{}_{sequence}", workspace_id.simple())
}

/// Seconds since the Unix epoch (best-effort; 0 if the system clock is before
/// the epoch). Used to turn tmux's `session_activity` and `client_activity`
/// epochs into idle ages.
pub fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliTmuxSessionRow {
    session_name: String,
    workspace_id: Uuid,
    attached: bool,
    idle_secs: i64,
}

/// One socket's bounded `list-sessions` outcome. A normal no-server exit is
/// definitively empty; inability to obtain a trustworthy answer is failed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CliTmuxSocketSnapshot {
    Rows(Vec<CliTmuxSessionRow>),
    Empty,
    Failed(String),
}

/// Newest `client_activity` (unix secs) across tmux clients on the target's
/// socket — the same field the CLI activity poller reads. It advances on
/// every keystroke from any attached client (browser terminal or manual
/// attach), so a half-typed prompt always reads as recent. `None` when the
/// command fails or no client reports it: callers gating on "input is
/// definitely old" must treat that as unknown, never idle.
pub async fn latest_cli_client_activity(target: &CliTmuxTarget) -> Option<i64> {
    let output = run_cli_tmux_output(&[
        "-L",
        &target.socket,
        "list-clients",
        "-F",
        "#{client_activity}",
    ])
    .await
    .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<i64>().ok())
        .max()
}

/// List our CLI tmux sessions for the reaper: `(workspace_id, attached,
/// idle_secs)` for every `bc_*` session, merged per workspace with the safest
/// liveness values. An unreadable socket fails the entire snapshot so the
/// reaper cannot act on a partial view. Other namespaces are ignored, so a
/// user-created session is never reaped.
pub async fn list_cli_tmux_sessions() -> Result<Vec<(Uuid, bool, i64)>, String> {
    if !tmux_available() {
        return Ok(Vec::new());
    }
    list_cli_tmux_sessions_on(&[cli_tmux_socket()]).await
}

async fn list_cli_tmux_sessions_on(sockets: &[&str]) -> Result<Vec<(Uuid, bool, i64)>, String> {
    let now = now_unix_secs();
    let mut snapshots = Vec::with_capacity(sockets.len());
    for socket in sockets {
        snapshots.push(list_cli_tmux_socket_on(socket, now).await);
    }
    merge_cli_tmux_socket_snapshots(snapshots)
}

async fn list_cli_tmux_socket_on(socket: &str, now: i64) -> CliTmuxSocketSnapshot {
    let output = match run_cli_tmux_output(&[
        "-L",
        socket,
        "list-sessions",
        "-F",
        "#{session_name}\t#{session_attached}\t#{session_activity}",
    ])
    .await
    {
        Ok(output) => output,
        Err(error) => {
            return CliTmuxSocketSnapshot::Failed(format!("socket {socket}: {error}"));
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if cli_tmux_list_exit_is_definitively_empty(&stderr) {
            return CliTmuxSocketSnapshot::Empty;
        }
        return CliTmuxSocketSnapshot::Failed(format!(
            "socket {socket}: tmux list-sessions exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }

    let rows: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| parse_cli_session_row(line, now))
        .collect();
    if rows.is_empty() {
        CliTmuxSocketSnapshot::Empty
    } else {
        CliTmuxSocketSnapshot::Rows(rows)
    }
}

fn cli_tmux_list_exit_is_definitively_empty(stderr: &str) -> bool {
    stderr.contains("no server running")
        || stderr.contains("No such file or directory")
        || stderr.contains("Connection refused")
}

fn merge_cli_tmux_socket_snapshots(
    snapshots: impl IntoIterator<Item = CliTmuxSocketSnapshot>,
) -> Result<Vec<(Uuid, bool, i64)>, String> {
    let mut sessions = Vec::new();
    let mut failures = Vec::new();
    for snapshot in snapshots {
        match snapshot {
            CliTmuxSocketSnapshot::Rows(rows) => {
                for row in rows {
                    merge_cli_tmux_session_liveness(
                        &mut sessions,
                        (row.workspace_id, row.attached, row.idle_secs),
                    );
                }
            }
            CliTmuxSocketSnapshot::Empty => {}
            CliTmuxSocketSnapshot::Failed(error) => failures.push(error),
        }
    }
    if failures.is_empty() {
        Ok(sessions)
    } else {
        Err(failures.join("; "))
    }
}

fn merge_cli_tmux_session_liveness(
    sessions: &mut Vec<(Uuid, bool, i64)>,
    candidate: (Uuid, bool, i64),
) {
    let (workspace_id, attached, idle_secs) = candidate;
    if let Some((_, existing_attached, existing_idle)) = sessions
        .iter_mut()
        .find(|(existing_id, _, _)| *existing_id == workspace_id)
    {
        // A workspace listed on several sockets is only safe to reap when
        // every copy is detached and old enough; keep the most protective view.
        *existing_attached |= attached;
        *existing_idle = (*existing_idle).min(idle_secs);
    } else {
        sessions.push((workspace_id, attached, idle_secs));
    }
}

/// Parse one `name\tattached\tactivity` tmux row into `(workspace_id, attached,
/// idle_secs)`, accepting `bc_` names only.
#[cfg(test)]
fn parse_cli_session_line(line: &str, now: i64) -> Option<(Uuid, bool, i64)> {
    let row = parse_cli_session_row(line, now)?;
    Some((row.workspace_id, row.attached, row.idle_secs))
}

fn parse_cli_session_row(line: &str, now: i64) -> Option<CliTmuxSessionRow> {
    let mut parts = line.split('\t');
    let session_name = parts.next()?.to_string();
    let workspace_id = workspace_id_from_cli_session_name(&session_name)?;
    let attached = parts.next()?.trim() != "0";
    let activity: i64 = parts.next()?.trim().parse().ok()?;
    Some(CliTmuxSessionRow {
        session_name,
        workspace_id,
        attached,
        idle_secs: (now - activity).max(0),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliTmuxHomeLiveness {
    Present { attached: bool, idle_secs: i64 },
    Absent,
    Unknown,
}

fn cli_tmux_home_liveness(
    snapshot: CliTmuxSocketSnapshot,
    session_name: &str,
) -> CliTmuxHomeLiveness {
    match snapshot {
        CliTmuxSocketSnapshot::Rows(rows) => rows
            .into_iter()
            .find(|row| row.session_name == session_name)
            .map(|row| CliTmuxHomeLiveness::Present {
                attached: row.attached,
                idle_secs: row.idle_secs,
            })
            .unwrap_or(CliTmuxHomeLiveness::Absent),
        CliTmuxSocketSnapshot::Empty => CliTmuxHomeLiveness::Absent,
        CliTmuxSocketSnapshot::Failed(_) => CliTmuxHomeLiveness::Unknown,
    }
}

/// Fresh liveness for one workspace. The reaper calls this immediately before
/// killing as a TOCTOU recheck. A failed listing is `Unknown`, never absent,
/// and is therefore ineligible for a guarded kill.
///
/// Implemented by re-listing rather than `tmux display-message`: display-message
/// resolves formats in a client/pane context and returns EMPTY for the
/// session-scoped `#{session_attached}` / `#{session_activity}` there, which made
/// this recheck always parse to `None` and silently disabled the whole reaper.
/// `list-sessions` (used here) populates those fields correctly.
async fn cli_tmux_session_liveness_on(workspace_id: Uuid, socket: &str) -> CliTmuxHomeLiveness {
    cli_tmux_home_liveness(
        list_cli_tmux_socket_on(socket, now_unix_secs()).await,
        &cli_tmux_session_name(workspace_id),
    )
}

pub(crate) async fn cli_tmux_session_liveness(workspace_id: Uuid) -> CliTmuxHomeLiveness {
    if !tmux_available() {
        return CliTmuxHomeLiveness::Absent;
    }
    cli_tmux_session_liveness_on(workspace_id, cli_tmux_socket()).await
}

/// How idle a CLI tmux home must be before a guarded kill may touch it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReapThresholds {
    /// Minimum idle time for a home with no attached client.
    pub detached_idle_secs: i64,
    /// Minimum idle time for a home that still has a client attached, or
    /// `None` to never reap an attached home.
    ///
    /// Attachment alone is not proof of use. A browser tab left open on a
    /// workspace holds its attach indefinitely, and while it does, the session
    /// — and the worktree behind it — can never be reclaimed. tmux's
    /// `session_activity` is the honest signal: it advances on pane OUTPUT, so
    /// a session with a live agent, or one a person is actually typing in,
    /// keeps refreshing it. A home that has produced nothing for a full day is
    /// dead regardless of who is nominally attached.
    pub attached_idle_secs: Option<i64>,
}

impl ReapThresholds {
    /// Whether a home in this state may be killed.
    fn permits(&self, attached: bool, idle_secs: i64) -> bool {
        let threshold = if attached {
            match self.attached_idle_secs {
                Some(threshold) => threshold,
                None => return false,
            }
        } else {
            self.detached_idle_secs
        };
        idle_secs >= threshold
    }
}

async fn reap_cli_tmux_session_with_liveness_on(
    workspace_id: Uuid,
    thresholds: ReapThresholds,
    socket: &str,
    liveness: CliTmuxHomeLiveness,
) -> usize {
    match liveness {
        CliTmuxHomeLiveness::Present {
            attached,
            idle_secs,
        } if thresholds.permits(attached, idle_secs) => {
            tracing::info!(
                %workspace_id,
                socket,
                attached,
                idle_secs,
                caller = "reap_cli_tmux_session_with_liveness_on",
                reason = "idle_threshold_reached",
                "Reaper: killing an idle CLI tmux session"
            );
            if !kill_cli_tmux_sessions_on(workspace_id, socket, "idle_reaper").await {
                return 0;
            }
            1
        }
        CliTmuxHomeLiveness::Unknown => {
            tracing::warn!(
                workspace_id = %workspace_id,
                "Reaper: CLI tmux session liveness is unknown; leaving it untouched"
            );
            0
        }
        _ => 0,
    }
}

/// Guarded periodic-reaper kill. Unlike explicit workspace cleanup, this makes
/// a fresh decision and never kills a fresh or unknown session. An attached
/// session is spared unless
/// [`ReapThresholds::attached_idle_secs`] says otherwise.
pub(crate) async fn reap_cli_tmux_session_if_inactive(
    workspace_id: Uuid,
    thresholds: ReapThresholds,
) -> usize {
    if !tmux_available() {
        return 0;
    }
    let liveness = cli_tmux_session_liveness(workspace_id).await;
    reap_cli_tmux_session_with_liveness_on(workspace_id, thresholds, cli_tmux_socket(), liveness)
        .await
}

#[derive(Debug, Clone, Copy)]
struct TmuxCapabilities {
    available: bool,
    client_flags: bool,
}

/// Parse tmux's stable `tmux -V` output and recognize the first release with
/// per-client flags. A version gate is preferable to probing `refresh-client`
/// because the latter needs a live client and would perturb it; tmux 3.2 added
/// the `-f` client-flag option used by the sizing feature.
fn tmux_version_supports_client_flags(output: &str) -> bool {
    let Some(version) = output.trim().strip_prefix("tmux ") else {
        return false;
    };
    let version = version.strip_prefix("next-").unwrap_or(version);
    let Some((major, minor_and_suffix)) = version.split_once('.') else {
        return false;
    };
    let minor: String = minor_and_suffix
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>()) else {
        return false;
    };
    (major, minor) >= (3, 2)
}

fn tmux_capabilities() -> &'static TmuxCapabilities {
    static CAPABILITIES: OnceLock<TmuxCapabilities> = OnceLock::new();
    CAPABILITIES.get_or_init(|| {
        let output = std::process::Command::new("tmux")
            .arg("-V")
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success());
        let Some(output) = output else {
            tracing::warn!(
                "tmux not found on PATH; CLI mode terminals will degrade to ephemeral shells"
            );
            return TmuxCapabilities {
                available: false,
                client_flags: false,
            };
        };

        let version = String::from_utf8_lossy(&output.stdout);
        let client_flags = tmux_version_supports_client_flags(&version);
        if !client_flags {
            tracing::warn!(
                version = version.trim(),
                "tmux client-flag support could not be confirmed; shared CLI terminal sizing requires a recognized tmux >= 3.2"
            );
        }
        TmuxCapabilities {
            available: true,
            client_flags,
        }
    })
}

/// Whether tmux is on PATH. Checked once per process; when unavailable
/// (e.g. Windows, minimal containers) CLI mode degrades to a bare shell.
pub(crate) fn tmux_available() -> bool {
    tmux_capabilities().available
}

/// Whether tmux can exclude individual clients from `window-size smallest`.
/// Shares the cached `tmux -V` probe with [`tmux_available`].
pub(crate) fn tmux_client_flags_supported() -> bool {
    tmux_capabilities().client_flags
}

/// Visible notice written into a CLI pane when tmux is unavailable, so the
/// "persistent session" promise is never silently broken.
const TMUX_MISSING_NOTICE: &[u8] =
    b"\x1b[33m\xe2\x9a\xa0 tmux not found \xe2\x80\x94 running an ephemeral shell; this session will NOT survive disconnects.\x1b[0m\r\n";

/// User-facing copy shown (in red, halting the reconnect loop) whenever a CLI
/// attach fails in a way that leaves the parked prompt intact for the next
/// attach. Shared so the "prompt staging failed" and "session never came up"
/// recovery paths speak with one voice.
pub const CLI_PROMPT_PARKED_NOTICE: &str = "Failed to start the agent session — your prompt is saved and will be delivered on the next attach";

#[derive(Debug, Error)]
pub enum PtyError {
    #[error("Failed to create PTY: {0}")]
    CreateFailed(String),
    #[error("{0}")]
    CliRespawnRejected(String),
    #[error("{0}")]
    AgyLaunchRejected(String),
    #[error("{}", AGY_LAUNCH_UNKNOWN)]
    AgyLaunchUncertain,
    /// A live agent owns the pane that a restart would replace.
    #[error("The agent is already running in this workspace")]
    AgentRunning,
    /// The guarded Claude resume refused the launch.
    #[error("{0}")]
    ClaudeResumeBlocked(String),
    /// The conversation lock is held, or the guarded resume has yet to confirm.
    #[error("{0}")]
    ClaudeResumeBusy(String),
    #[error(
        "Could not determine whether the agent session for workspace {0} is already running; no session was created. Please retry"
    )]
    CliTmuxStateUnknown(Uuid),
    /// A parked initial prompt could not be staged for delivery (e.g. the
    /// prompt file write failed on a full/read-only FS). Distinct from
    /// `CreateFailed` so the message reaches the user verbatim — and so we
    /// never silently drop the prompt by falling through to an empty
    /// `continue_launch` TUI. The parked DB copy is left untouched for retry.
    /// A unit variant whose display IS the shared recovery notice, so every
    /// construction site speaks the same user-facing copy by construction.
    #[error("{}", CLI_PROMPT_PARKED_NOTICE)]
    PromptStageFailed,
    #[error("Session not found: {0}")]
    SessionNotFound(Uuid),
    #[error("Failed to write to PTY: {0}")]
    WriteFailed(String),
    #[error("Failed to resize PTY: {0}")]
    ResizeFailed(String),
    #[error("Session already closed")]
    SessionClosed,
}

/// Disarm the pty master's `VEOF` (Ctrl-D / end-of-transmission) control char so
/// that dropping `portable-pty`'s writer does NOT inject a keystroke into the
/// terminal.
///
/// `portable-pty` 0.8.1's `UnixMasterWriter::drop` reads the master's termios
/// and, if `c_cc[VEOF]` is non-zero, writes `[b'\n', VEOF]` — LF + Ctrl-D — into
/// the pty. That is the crate's documented "dropping the writer sends EOF to the
/// slave" behavior (registry source `unix.rs:351-363`), and nothing in this
/// crate's own source reveals it — hence this comment. It bites us because our
/// pty master drives a *tmux client's* tty: on teardown the tmux server reads
/// those 2 bytes as client keyboard input and forwards them to the active pane.
/// In the Claude TUI composer the LF inserts a stray newline (never submits) and
/// the Ctrl-D is a no-op; in a bare shell the Enter+Ctrl-D EXITS the shell and
/// kills the persistent `bc_` session. Reproduced live 4-6/6
/// teardowns.
///
/// This is a TEARDOWN-ONLY fix: a live shell-mode terminal legitimately needs
/// Ctrl-D/VEOF, so we clear it only right before the writer drops. The writer
/// holds a `dup(2)` of the master fd (`take_writer` → `self.fd.try_clone()`) and
/// termios is a property of the pty device shared across dup'd fds, so clearing
/// `VEOF` here — on the master fd — is seen by the writer's own `tcgetattr`,
/// making its `if eot != 0` guard skip the write.
#[cfg(unix)]
fn disarm_master_eof(master: &dyn portable_pty::MasterPty) {
    let Some(fd) = master.as_raw_fd() else {
        // Runs inside Drop, so never panic — but with no fd there is no
        // disarm, and the writer's Drop may inject; leave a trace so the
        // attach-window tripwire (server side) can be correlated.
        tracing::debug!("pty master has no raw fd; VEOF disarm skipped");
        return;
    };
    unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut termios) == 0 {
            termios.c_cc[libc::VEOF] = 0;
            if libc::tcsetattr(fd, libc::TCSANOW, &termios) != 0 {
                tracing::debug!(
                    "tcsetattr failed disarming pty VEOF; writer teardown may \
                     inject \\n+EOT"
                );
            }
        } else {
            tracing::debug!(
                "tcgetattr failed disarming pty VEOF; writer teardown may \
                 inject \\n+EOT"
            );
        }
    }
}

#[cfg(not(unix))]
fn disarm_master_eof(_master: &dyn portable_pty::MasterPty) {}

struct PtySession {
    /// Per-session writer behind its own lock so a blocking PTY write never
    /// holds up the global session registry (see `write`).
    ///
    /// Drop safety lives on `Drop for PtySession` below; the
    /// `writer`-before-`master` declaration order here is only
    /// defense-in-depth, not the load-bearing guarantee.
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    /// Kills the PTY child (tmux client / shell) on teardown. Required because
    /// dropping the master does not close the reader thread's *cloned* reader,
    /// so without an explicit kill the reader blocks on `read()` forever and
    /// the child is never reaped on disconnect. For CLI mode this detaches the
    /// tmux client (the session persists on the server); for a bare shell it
    /// ends the ephemeral shell.
    child_killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    /// Set by the reader thread once it has reaped the child via `wait()`.
    /// `Drop` checks this before signalling so it never targets a PID that
    /// was already reaped (and possibly recycled) on the natural-exit path.
    child_reaped: Arc<AtomicBool>,
    /// Per-client tmux sizing state. Shell sessions (including CLI fallback
    /// when tmux is absent) have none; PID and presence always exist together.
    tmux_client: Option<CliTmuxClient>,
    _output_handle: thread::JoinHandle<()>,
}

struct CliTmuxClient {
    /// PID of the `tmux new-session/attach` client process. This is the stable
    /// bridge from a web PTY session to tmux's per-client `ignore-size` flag.
    pid: u32,
    /// Kept beside the session so teardown removes the presence record
    /// atomically with the PTY client it describes.
    presence: CliClientPresence,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CliClientPresence {
    pub(crate) visible: bool,
    pub(crate) last_visible_at: Instant,
    /// When `visible` last changed value. Same-value heartbeats must not move
    /// this timestamp: the sizing sweep compares it with tmux's last input to
    /// decide whether input happened after a delayed hidden transition.
    pub(crate) last_changed_at: Instant,
}

impl CliClientPresence {
    fn new(visible: bool) -> Self {
        let now = Instant::now();
        Self {
            visible,
            last_visible_at: now,
            last_changed_at: now,
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // Disarm the master's VEOF BEFORE any field is dropped: a custom
        // `Drop::drop` runs ahead of field drops, and the disarm writes
        // persistent pty-device state, so every later writer Drop — the field
        // drop here or an outliving `Arc` clone — reads `VEOF == 0` and skips
        // its `\n` + Ctrl-D injection. See `disarm_master_eof` for why the
        // injection happens at all.
        disarm_master_eof(self.master.as_ref());
        // Kill the PTY child so a read-parked reader thread sees EOF, exits,
        // and reaps it. Without this the reader blocks on its cloned reader
        // forever (dropping `master` doesn't close that clone), leaking a
        // thread + an unreaped child per disconnect. For CLI mode this
        // detaches the tmux CLIENT — the persistent `bc_` server session
        // survives. The `child_reaped` gate skips the signal
        // once the reader has reaped on the natural-exit path; the residual
        // load-then-kill window (reader completes `wait()` between our load
        // and the kill) is a few instructions wide and was accepted in the original
        // close_session design — signaling requires the OS to recycle the
        // PID inside that window.
        //
        // The session is constructed inside `create_session`'s blocking task,
        // so this Drop is the single teardown point EVERY path funnels
        // through: `close_session` (map remove), service shutdown (the
        // sessions `HashMap` dropping), creation failures after spawn, and
        // the caller's future being cancelled at the `.await` (the runtime
        // drops the returned session).
        if !self.child_reaped.load(Ordering::Acquire) {
            let _ = self.child_killer.kill();
        }
    }
}

#[derive(Clone)]
pub struct PtyService {
    sessions: Arc<Mutex<HashMap<Uuid, PtySession>>>,
    resume_executable: Arc<OnceLock<Arc<ResumeExecutable>>>,
}

impl PtyService {
    pub fn new() -> Self {
        // Pin the running build at startup, before an upgrade can replace its file.
        server_executable();
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            resume_executable: Arc::new(OnceLock::new()),
        }
    }

    /// An embedded server harness can supply the executable that implements the helper.
    #[doc(hidden)]
    pub fn set_resume_executable(&self, executable: PathBuf) -> Result<(), PathBuf> {
        if !executable.is_absolute() {
            return Err(executable);
        }
        let Ok(image) = ResumeExecutable::open(executable.clone(), &executable) else {
            return Err(executable);
        };
        self.resume_executable
            .set(Arc::new(image))
            .map_err(|_| executable)
    }

    fn resume_executable(&self) -> Option<Arc<ResumeExecutable>> {
        self.resume_executable
            .get()
            .or_else(|| server_executable())
            .cloned()
    }

    pub async fn create_session(
        &self,
        working_dir: PathBuf,
        cols: u16,
        rows: u16,
        command: PtyCommand,
    ) -> Result<(Uuid, mpsc::Receiver<Vec<u8>>), PtyError> {
        let tmux_socket = cli_tmux_socket().to_string();
        let tmux_probe_result = match &command {
            PtyCommand::TmuxCli { workspace_id, .. } if tmux_available() => {
                Some(locate_cli_tmux_session_on(*workspace_id, &tmux_socket).await)
            }
            _ => None,
        };
        self.create_session_with_probe_result(
            working_dir,
            cols,
            rows,
            command,
            tmux_socket,
            tmux_probe_result,
        )
        .await
    }

    /// Test seam for the create-time locator outcome. Production always passes
    /// the real bounded probes; tests can inject `Unknown` and verify that no
    /// tmux client is ever spawned on the supplied scratch sockets.
    async fn create_session_with_probe_result(
        &self,
        working_dir: PathBuf,
        cols: u16,
        rows: u16,
        command: PtyCommand,
        tmux_socket: String,
        tmux_probe_result: Option<Result<bool, PtyError>>,
    ) -> Result<(Uuid, mpsc::Receiver<Vec<u8>>), PtyError> {
        // An unreadable tmux state fails closed before any client is spawned.
        let present_at_create = tmux_probe_result.transpose()?.unwrap_or(false);
        if present_at_create
            && matches!(
                &command,
                PtyCommand::TmuxCli {
                    claude_resume: Some(_),
                    ..
                }
            )
        {
            // An attach would discard this guarded bootstrap. Leave delivery to a new attach.
            return Err(PtyError::CreateFailed(
                "A CLI session appeared before the guarded launch; reopen the terminal".into(),
            ));
        }
        let attach_only = present_at_create
            || matches!(
                &command,
                PtyCommand::TmuxCli {
                    attach_only: true,
                    ..
                }
            );
        if cfg!(target_os = "linux")
            && !attach_only
            && tmux_available()
            && matches!(&command, PtyCommand::TmuxCli {
                resume_session_id: Some(_), claude_resume: None, busy_wait_for_resume: false, spec, ..
            } if spec.program == "claude")
        {
            return Err(PtyError::ClaudeResumeBlocked(
                "Claude resume blocked: the pane has no guarded attempt. Use Restart to retry."
                    .into(),
            ));
        }
        let session_id = Uuid::new_v4();
        let (output_tx, output_rx) = mpsc::channel(OUTPUT_CHANNEL_CAPACITY);
        let shell = get_interactive_shell().await;
        let queued_decoder = if matches!(&command, PtyCommand::TmuxCli {
            busy_wait_for_resume: true, spec, ..
        } if spec.program == "claude")
        {
            claude_resume_decoder().await
        } else {
            PathBuf::new()
        };

        let resume_executable = self
            .resume_executable()
            .map(|executable| executable.launch_path())
            .unwrap_or_default();
        let result = tokio::task::spawn_blocking(move || {
            let pty_system = NativePtySystem::default();

            let pty_pair = pty_system
                .openpty(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|e| PtyError::CreateFailed(e.to_string()))?;

            // CLI mode rides tmux when present; otherwise (and for the
            // default side terminal) spawn the user's shell directly.
            type CliTmuxCommandParts = (
                Option<Uuid>,
                Option<String>,
                Option<String>,
                bool,
                bool,
                bool,
                Option<CliLaunchSpec>,
            );
            let (
                tmux_workspace,
                tmux_resume_id,
                tmux_initial_prompt,
                tmux_deferred,
                tmux_busy_wait,
                tmux_connect_hidden,
                tmux_spec,
            ): CliTmuxCommandParts = match &command {
                PtyCommand::TmuxCli {
                    workspace_id,
                    resume_session_id,
                    busy_wait_for_resume,
                    initial_prompt,
                    deferred_prompt_pending,
                    connect_hidden,
                    spec,
                    ..
                } if tmux_available() => (
                    Some(*workspace_id),
                    resume_session_id.clone(),
                    initial_prompt.clone(),
                    *deferred_prompt_pending,
                    *busy_wait_for_resume,
                    *connect_hidden,
                    Some(spec.clone()),
                ),
                _ => (None, None, None, false, false, false, None),
            };
            // Client flags are the release valve that makes smallest sizing
            // safe. The cached client-flags capability gates the entire
            // feature; without it smallest sizing would clamp with no release
            // valve.
            let tmux_connect_hidden = tmux_connect_hidden && tmux_client_flags_supported();

            // Never silently break the persistence promise: if CLI mode was
            // requested but tmux is absent, say so in the pane itself.
            if matches!(&command, PtyCommand::TmuxCli { .. }) {
                match tmux_workspace {
                    Some(workspace_id) => {
                        let session_name = cli_tmux_session_name(workspace_id);
                        tracing::info!(
                            "CLI terminal attaching tmux session {session_name} at {cols}x{rows} in {}",
                            working_dir.display()
                        );
                    }
                    None => {
                        let _ = output_tx.blocking_send(TMUX_MISSING_NOTICE.to_vec());
                    }
                }
            }

            let (mut cmd, shell_name) = if let (Some(workspace_id), Some(spec)) =
                (tmux_workspace, &tmux_spec)
            {
                let socket = tmux_socket.as_str();
                let session_name = cli_tmux_session_name(workspace_id);
                // Bring an already-running server in line with our config
                // (options are server-wide; `-f` below only affects a fresh
                // server start).
                ensure_cli_tmux_server_options_on(socket, tmux_client_flags_supported());

                // Our own config instead of the user's ~/.tmux.conf — the
                // embedded terminal needs deterministic mouse / clipboard
                // behavior (see `cli_tmux_conf`).
                let conf = cli_tmux_conf_path();

                // Pre-accept the agent's per-directory folder-trust /
                // first-run dialog before a new pane can launch.
                maybe_seed_cli_trust(&spec.program, &working_dir);

                // Materialize the initial prompt to a private file so the
                // bootstrap reads it instead of carrying it inline.
                let prompt_file: Option<PathBuf> = match stageable_cli_prompt_content(
                    tmux_resume_id.as_deref(),
                    tmux_initial_prompt.as_deref(),
                    &spec.prompt_arg,
                ) {
                    Some(content) => Some(write_cli_prompt_file(workspace_id, &content).map_err(
                        |e| {
                            tracing::error!(
                                "Failed to write CLI prompt file for {session_name}: \
                                 {e}; leaving prompt parked"
                            );
                            remove_cli_prompt_file(workspace_id);
                            PtyError::PromptStageFailed
                        },
                    )?),
                    None => None,
                };
                let claude_resume = match &command {
                    PtyCommand::TmuxCli { claude_resume, .. } => claude_resume.as_ref(),
                    PtyCommand::Shell => None,
                };
                let ready = tmux_busy_wait.then(|| cli_resume_ready_file_path(workspace_id));
                let waiter = if !attach_only && let Some(path) = &ready {
                    let id = Uuid::new_v4();
                    // Keep the readiness record private before the pane can write it.
                    write_private_file(&resume_waiter_path(path, id), b"")
                        .map_err(|error| PtyError::CreateFailed(error.to_string()))?;
                    Some(id)
                } else {
                    None
                };
                let queued_helper = ready.as_ref().filter(|_| cfg!(target_os = "linux") && spec.program == "claude").map(|_| {
                    queued_claude_resume_command(&resume_executable, &queued_decoder, spec, workspace_id)
                });
                let bootstrap = cli_bootstrap_with_exit(
                    spec,
                    tmux_resume_id.as_deref(),
                    prompt_file.as_deref(),
                    tmux_deferred,
                    ready.as_deref().map(|path| (path, queued_helper.as_deref(), waiter)),
                    "",
                    claude_resume,
                );

                let argv = cli_tmux_argv_on(CliTmuxArgv {
                    workspace_id,
                    attach_only,
                    socket,
                    conf: conf.as_deref(),
                    connect_hidden: tmux_connect_hidden,
                    working_dir: &working_dir,
                    bootstrap: &bootstrap,
                });
                let mut cmd = CommandBuilder::new("tmux");
                for arg in argv {
                    cmd.arg(arg);
                }
                cmd.cwd(&working_dir);
                // No shell-specific prompt configuration for the tmux client.
                (cmd, String::new())
            } else {
                let mut cmd = CommandBuilder::new(&shell);
                cmd.cwd(&working_dir);
                // A `claude` typed here must start even when the server runs
                // inside a Claude Code session.
                for name in utils::env::parent_claude_session_vars(
                    std::env::vars_os().map(|(name, _)| name),
                ) {
                    cmd.env_remove(name);
                }

                // Configure shell-specific options
                let shell_name = shell
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();

                if shell_name == "powershell.exe" || shell_name == "pwsh.exe" {
                    // PowerShell: use -NoLogo for cleaner startup
                    cmd.arg("-NoLogo");
                } else if shell_name == "cmd.exe" {
                    // cmd.exe: no special args needed
                } else {
                    // Unix shells
                    cmd.env("BC_TERMINAL", "1");

                    if shell_name == "bash" {
                        cmd.env("PROMPT_COMMAND", r#"PS1='$ '; unset PROMPT_COMMAND"#);
                    } else if shell_name == "zsh" {
                        // PROMPT is set after spawning
                    } else {
                        cmd.env("PS1", "$ ");
                    }
                }
                (cmd, shell_name)
            };

            cmd.env("TERM", "xterm-256color");
            cmd.env("COLORTERM", "truecolor");

            let child = pty_pair
                .slave
                .spawn_command(cmd)
                .map_err(|e| PtyError::CreateFailed(e.to_string()))?;
            if tmux_workspace.is_some()
                && let PtyCommand::TmuxCli { claude_resume: Some(attempt), .. } = &command
            {
                attempt.0.pty_started.store(true, Ordering::Release);
            }

            // `Child` moves into the reader/reaper thread below, so capture its
            // tmux client PID now. Shell-mode PIDs must never enter the presence
            // registry: they have no tmux client whose size flag can be changed.
            let tmux_client_pid = if tmux_workspace.is_some() {
                child.process_id()
            } else {
                None
            };

            // Independent kill handle so teardown can unblock the reader.
            let mut child_killer = child.clone_killer();
            let child_reaped = Arc::new(AtomicBool::new(false));
            let child_reaped_reader = child_reaped.clone();

            // Reader + reaper thread BEFORE the writer exists: from here on,
            // every failure path can kill the child and rely on this thread to
            // reap it, and no failure can strand a VEOF-armed writer.
            let mut reader = match pty_pair.master.try_clone_reader() {
                Ok(reader) => reader,
                Err(e) => {
                    // No reaper thread yet, but the child is still owned here
                    // and this is a blocking task: kill and reap inline so
                    // repeated create failures can't accumulate zombies.
                    let mut child = child;
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(PtyError::CreateFailed(e.to_string()));
                }
            };

            let output_handle = thread::spawn(move || {
                let mut child = child;
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            // Blocking send: a stalled WebSocket consumer pauses
                            // this reader (PTY backpressure) instead of queueing
                            // unbounded TUI redraw output.
                            if output_tx.blocking_send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                // Reap the child: dropping a Child does NOT wait(), and an
                // unreaped PTY child leaves one zombie per disconnect until
                // the server exits (observed live as a defunct tmux client).
                let _ = child.wait();
                // Mark reaped so teardown won't signal a freed/recycled PID.
                child_reaped_reader.store(true, Ordering::Release);
            });

            let mut writer = match pty_pair.master.take_writer() {
                Ok(writer) => writer,
                Err(e) => {
                    // The reaper thread owns the child; kill so it unblocks
                    // and reaps. No writer exists, so nothing can inject.
                    let _ = child_killer.kill();
                    return Err(PtyError::CreateFailed(e.to_string()));
                }
            };

            if shell_name == "zsh" {
                let _ = writer.write_all(b" PROMPT='$ '; RPROMPT=''\n");
                let _ = writer.flush();
                let _ = writer.write_all(b"\x0c");
                let _ = writer.flush();
            }

            // Construct the session INSIDE the blocking task, with no fallible
            // step between `take_writer` above and this point: the writer is
            // never alive outside a `PtySession`, so every teardown — early
            // return, panic-unwind, cancellation of the caller at the `.await`
            // (the runtime then drops this returned session), or normal
            // close — funnels through `Drop for PtySession`, which disarms
            // VEOF and kills the child.
            Ok::<_, PtyError>(PtySession {
                writer: Arc::new(Mutex::new(writer)),
                master: pty_pair.master,
                child_killer,
                child_reaped,
                tmux_client: tmux_client_pid.map(|pid| CliTmuxClient {
                    pid,
                    presence: CliClientPresence::new(!tmux_connect_hidden),
                }),
                _output_handle: output_handle,
            })
        })
        .await
        .map_err(|e| PtyError::CreateFailed(e.to_string()))??;

        self.sessions
            .lock()
            .map_err(|e| PtyError::CreateFailed(e.to_string()))?
            .insert(session_id, result);

        Ok((session_id, output_rx))
    }

    /// Confirm tmux accepted this attach before its lifecycle reservation is released.
    pub async fn wait_for_cli_attach(&self, session_id: Uuid) -> Result<(), PtyError> {
        let pid = self
            .sessions
            .lock()
            .map_err(|e| PtyError::CreateFailed(e.to_string()))?
            .get(&session_id)
            .and_then(|session| session.tmux_client.as_ref().map(|client| client.pid))
            .ok_or_else(|| PtyError::CreateFailed("CLI tmux client is missing".into()))?;
        tokio::time::timeout(CLI_TMUX_COMMAND_TIMEOUT, async {
            loop {
                if cli_tmux_client_name_on(cli_tmux_socket(), pid)
                    .await
                    .map_err(PtyError::CreateFailed)?
                    .is_some()
                {
                    return Ok(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| PtyError::CreateFailed("CLI tmux attach was not confirmed".into()))?
    }

    pub async fn write(&self, session_id: Uuid, data: &[u8]) -> Result<(), PtyError> {
        // Clone the per-session writer handle under the registry lock, then
        // do the PTY write OUTSIDE it. A PTY whose consumer stalls can block
        // `write_all` indefinitely; holding the global registry lock across
        // that would freeze every other terminal — including new attaches —
        // with no errors anywhere. With the per-session lock, a wedged PTY
        // only ever blocks its own session.
        let writer = {
            let sessions = self
                .sessions
                .lock()
                .map_err(|e| PtyError::WriteFailed(e.to_string()))?;
            let session = sessions
                .get(&session_id)
                .ok_or(PtyError::SessionNotFound(session_id))?;

            session.writer.clone()
        };

        let mut writer = writer
            .lock()
            .map_err(|e| PtyError::WriteFailed(e.to_string()))?;

        writer
            .write_all(data)
            .map_err(|e| PtyError::WriteFailed(e.to_string()))?;

        writer
            .flush()
            .map_err(|e| PtyError::WriteFailed(e.to_string()))?;

        Ok(())
    }

    pub async fn resize(&self, session_id: Uuid, cols: u16, rows: u16) -> Result<(), PtyError> {
        let sessions = self
            .sessions
            .lock()
            .map_err(|e| PtyError::ResizeFailed(e.to_string()))?;
        let session = sessions
            .get(&session_id)
            .ok_or(PtyError::SessionNotFound(session_id))?;

        session
            .master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::ResizeFailed(e.to_string()))?;

        Ok(())
    }

    /// Record browser visibility for a CLI tmux client and schedule an update
    /// to whether it participates in `window-size smallest`. Shell sessions
    /// and same-state heartbeats are synchronous no-ops outside the registry;
    /// transition reconciliation is bounded, fire-and-forget work because the
    /// periodic activity sweep is the repair path.
    pub fn set_cli_presence(&self, session_id: Uuid, visible: bool) {
        if !tmux_client_flags_supported() {
            return;
        }

        let client_pid = {
            let mut sessions = match self.sessions.lock() {
                Ok(sessions) => sessions,
                Err(e) => {
                    tracing::debug!("Failed to lock CLI presence registry: {e}");
                    return;
                }
            };
            let Some(session) = sessions.get_mut(&session_id) else {
                tracing::debug!("CLI presence session {session_id} no longer exists");
                return;
            };
            let Some(tmux_client) = session.tmux_client.as_mut() else {
                return;
            };
            let presence = &mut tmux_client.presence;
            let now = Instant::now();
            if presence.visible == visible {
                if visible {
                    presence.last_visible_at = now;
                }
                return;
            }

            presence.visible = visible;
            presence.last_changed_at = now;
            if visible {
                presence.last_visible_at = now;
            }
            tmux_client.pid
        };

        // Two rapid transitions can finish out of order; the periodic sweep
        // repairs any resulting divergence within one sweep period.
        tokio::spawn(async move {
            let (socket, client_name) = match cli_tmux_client_name(client_pid).await {
                Ok(Some(location)) => location,
                Ok(None) => {
                    tracing::debug!(
                        "tmux client pid {client_pid} not found for CLI presence update"
                    );
                    return;
                }
                Err(e) => {
                    tracing::debug!("Failed to resolve tmux client pid {client_pid}: {e}");
                    return;
                }
            };
            if let Err(e) =
                refresh_cli_tmux_client_ignore_size(socket, &client_name, !visible).await
            {
                tracing::debug!(
                    "Failed to update ignore-size for tmux client {client_name} on {socket} (pid {client_pid}): {e}"
                );
            }
        });
    }

    /// Snapshot web presence by the tmux client PID used in `list-clients`.
    /// A poisoned registry yields an empty view; the sweep then falls back to
    /// tmux activity instead of letting a monitoring failure affect terminals.
    pub(crate) fn cli_presence_snapshot(&self) -> HashMap<u32, CliClientPresence> {
        let sessions = match self.sessions.lock() {
            Ok(sessions) => sessions,
            Err(e) => {
                tracing::debug!("Failed to snapshot CLI presence registry: {e}");
                return HashMap::new();
            }
        };
        sessions
            .values()
            .filter_map(|session| {
                session
                    .tmux_client
                    .as_ref()
                    .map(|client| (client.pid, client.presence))
            })
            .collect()
    }

    pub async fn close_session(&self, session_id: Uuid) -> Result<(), PtyError> {
        self.close_session_now(session_id)
    }

    pub fn close_session_now(&self, session_id: Uuid) -> Result<(), PtyError> {
        // Dropping the removed session runs the full teardown — VEOF disarm
        // then child kill — in `Drop for PtySession`. Bound OUTSIDE the lock
        // scope so the teardown syscalls never run under the global registry
        // lock. (A send-parked reader is additionally released when the
        // caller drops the output receiver after this returns.)
        let session = self
            .sessions
            .lock()
            .map_err(|_| PtyError::SessionClosed)?
            .remove(&session_id);
        drop(session);
        Ok(())
    }
}

async fn cli_tmux_client_name_on(socket: &str, client_pid: u32) -> Result<Option<String>, String> {
    let output = run_cli_tmux(&[
        "-L",
        socket,
        "list-clients",
        "-F",
        "#{client_pid}\t#{client_name}",
    ])
    .await?;

    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            let (pid, name) = line.split_once('\t')?;
            (pid.trim().parse::<u32>().ok()? == client_pid).then(|| name.to_string())
        }))
}

pub(crate) async fn cli_tmux_client_name(
    client_pid: u32,
) -> Result<Option<(&'static str, String)>, String> {
    let sockets = [cli_tmux_socket()];
    let mut errors = Vec::new();
    for &socket in &sockets {
        match cli_tmux_client_name_on(socket, client_pid).await {
            Ok(Some(client_name)) => return Ok(Some((socket, client_name))),
            Ok(None) => {}
            Err(error) => errors.push(format!("{socket}: {error}")),
        }
    }
    if errors.len() == sockets.len() {
        Err(errors.join("; "))
    } else {
        Ok(None)
    }
}

pub(crate) async fn refresh_cli_tmux_client_ignore_size(
    socket: &str,
    client_name: &str,
    ignore_size: bool,
) -> Result<(), String> {
    let flag = if ignore_size {
        "ignore-size"
    } else {
        "!ignore-size"
    };
    run_cli_tmux(&[
        "-L",
        socket,
        "refresh-client",
        "-t",
        client_name,
        "-f",
        flag,
    ])
    .await
    .map(|_| ())
}

/// Run a bounded tmux command and preserve its exit status. Only failures to
/// spawn or finish within the deadline are returned as errors; callers that
/// need to distinguish a normal nonzero exit from an unknown outcome use this
/// lower-level helper.
pub(crate) async fn run_cli_tmux_output(args: &[&str]) -> Result<std::process::Output, String> {
    tokio::time::timeout(
        CLI_TMUX_COMMAND_TIMEOUT,
        tokio::process::Command::new("tmux")
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| format!("tmux command timed out after {CLI_TMUX_COMMAND_TIMEOUT:?}"))?
    .map_err(|e| e.to_string())
}

pub(crate) async fn run_cli_tmux(args: &[&str]) -> Result<std::process::Output, String> {
    let output = run_cli_tmux_output(args).await?;

    if output.status.success() {
        return Ok(output);
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    Err(if stderr.is_empty() {
        format!("tmux command exited with {}", output.status)
    } else {
        format!("tmux command exited with {}: {stderr}", output.status)
    })
}

impl Default for PtyService {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn handover_helper_waits_for_exact_permit() {
        use std::{
            io::{Read, Write},
            os::unix::net::UnixListener,
        };

        let dir = tempfile::tempdir().unwrap();
        let attempt = uuid::Uuid::new_v4();
        let binding = uuid::Uuid::new_v4();
        let path = dir.path().join("permit");
        let request = format!("{attempt} {binding}\n");
        assert!(super::wait_for_handover_permit(&path, attempt, binding).is_err());
        for response in [
            None,
            Some(format!("{} {binding}\n", uuid::Uuid::new_v4())),
            Some(format!("{attempt} {}\n", uuid::Uuid::new_v4())),
            Some(request.clone()),
        ] {
            let listener = UnixListener::bind(&path).unwrap();
            let expected = request.clone();
            let granted = response.as_ref() == Some(&request);
            let wrong_echo = response.is_some() && !granted;
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
                let mut actual = vec![0; expected.len()];
                stream.read_exact(&mut actual).unwrap();
                assert_eq!(actual, expected.as_bytes());
                if let Some(response) = response {
                    stream.write_all(response.as_bytes()).unwrap();
                    stream.write_all(&0_i64.to_be_bytes()).unwrap();
                }
            });
            let result = super::wait_for_handover_permit(&path, attempt, binding);
            assert_eq!(result.is_ok(), granted);
            if wrong_echo {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "handover launch permit names a different attempt or binding"
                );
            }
            server.join().unwrap();
            std::fs::remove_file(&path).unwrap();
        }
    }

    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn confirmation_probe_crossing_deadline_refuses_ready_result() {
        let start = Instant::now();
        let deadline = start + std::time::Duration::from_secs(1);
        let now = std::cell::Cell::new(start);
        let error = probe_confirmation_before(
            Some(deadline),
            || now.get(),
            || {
                now.set(deadline);
                Ok(true)
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Claude confirmation deadline expired");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn confirmation_after_wait_deadline_stays_pending() {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(20);
        let late = confirm_before(deadline, async {
            // The final tmux and /proc checks can finish after the deadline.
            std::thread::sleep(std::time::Duration::from_millis(40));
            Ok(())
        })
        .await;
        // A pending confirmation is busy, never a refusal.
        assert!(matches!(
            late,
            Err(PtyError::ClaudeResumeBusy(message)) if message.starts_with("Claude resume pending")
        ));
    }

    #[test]
    fn unknown_waiter_pane_is_an_error() {
        assert!(waiter_pane_matches(None, 7).is_err());
        assert!(!waiter_pane_matches(Some(None), 7).unwrap());
        assert!(!waiter_pane_matches(Some(Some(8)), 7).unwrap());
        assert!(waiter_pane_matches(Some(Some(7)), 7).unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn server_executable_runs_here_from_the_startup_path() {
        let startup = std::env::current_exe().unwrap();
        assert!(server_executable().unwrap().runs_in(std::process::id()));
        assert_eq!(server_executable_path(), Some(startup));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replaced_executable_keeps_launching_the_pinned_build() {
        use std::{
            os::unix::{fs::MetadataExt, process::CommandExt},
            process::{Command, Stdio},
            time::Duration,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server");
        // A symlink pins a real binary without writing an executable that a fork could hold open.
        std::os::unix::fs::symlink("/bin/cat", &path).unwrap();
        let executable = ResumeExecutable::open(path.clone(), &path).unwrap();
        assert_eq!(executable.launch_path(), path);
        let next = dir.path().join("server.next");
        std::fs::write(&next, "upgraded build").unwrap();
        std::fs::rename(&next, &path).unwrap();
        let launch = executable.launch_path();
        assert_ne!(launch, path);
        let mut command = Command::new(&launch);
        command.arg0("cat").stdin(Stdio::piped());
        // Force the fork path so spawn waits for exec via the CLOEXEC error pipe.
        unsafe { command.pre_exec(|| Ok(())) };
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        let start = process_start(pid);
        let pinned = executable.runs_in(pid);
        let diagnostics = |pid| {
            let proc_exe = format!("/proc/{pid}/exe");
            let identity = |info: std::fs::Metadata| (info.dev(), info.ino());
            let proc_identity = std::fs::metadata(&proc_exe).map(identity);
            let proc_target = std::fs::read_link(&proc_exe);
            let pinned_identity = executable.image.metadata().map(identity);
            let launch_target = std::fs::read_link(&launch);
            format!(
                "{proc_exe}: {proc_identity:?} -> {proc_target:?}; \
                 pinned dev/inode: {pinned_identity:?}; launch: {launch:?} -> {launch_target:?}"
            )
        };
        let mut details = (!pinned).then(|| diagnostics(pid));
        drop(child.stdin.take());
        let mut deadline = Instant::now() + Duration::from_secs(10);
        let mut term = None;
        let mut kill = None;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Ok(status);
            }
            if Instant::now() >= deadline {
                let details = details.get_or_insert_with(|| diagnostics(pid));
                assert!(
                    start.is_some() && process_start(pid) == start,
                    "cannot verify the pinned build child before cleanup; {details}"
                );
                if term.is_some() {
                    kill = Some(child.kill());
                    break child.wait();
                }
                // The unreaped direct child pins this PID until wait completes.
                term = Some(if unsafe { libc::kill(pid as i32, libc::SIGTERM) } == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                });
                deadline = Instant::now() + RESUME_TERM_GRACE;
            }
            thread::sleep(Duration::from_millis(20));
        };
        let details = details.as_deref().unwrap_or_default();
        assert!(
            term.is_none(),
            "the pinned build child did not exit after EOF; wait: {status:?}; \
             TERM error: {term:?}; kill: {kill:?}; {details}"
        );
        assert!(
            pinned,
            "the descriptor path must run the pinned build; wait: {status:?}; {details}"
        );
        status.unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(executable.launch_path(), launch);
    }

    #[cfg(target_os = "linux")]
    const CONFIRMED_FIXTURE_HOLD: std::time::Duration = std::time::Duration::from_secs(
        CLAUDE_CONFIRMATION_TIMEOUT.as_secs() + 2 * CONFIRMED_POLL_INTERVAL.as_secs(),
    );
    #[cfg(target_os = "linux")]
    const NORMAL_EXIT_OBSERVATION_GAP: std::time::Duration = std::time::Duration::from_secs(5);

    #[cfg(target_os = "linux")]
    fn run_supervisor_fixture(name: &str) -> bool {
        use std::{
            io::{Read, Seek},
            os::unix::process::CommandExt,
            process::Command,
            time::Duration,
        };

        const FIXTURE: &str = "BC_SUPERVISOR_FIXTURE";
        if std::env::var(FIXTURE).as_deref() == Ok(name) {
            return false;
        }
        // The supervisor signals and reaps children of its process, so it runs alone.
        let mut output = tempfile::tempfile_in(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--test-threads=1"])
            .env(FIXTURE, name)
            .process_group(0)
            .stdout(output.try_clone().unwrap())
            .stderr(output.try_clone().unwrap())
            .spawn()
            .unwrap();
        let pid = child.id();
        let start = process_start(pid).expect("fixture process start time");
        let cleanup_allowance = RESUME_TERM_GRACE + Duration::from_secs(5);
        // Budget for the normal-exit case, which includes the longest post-confirmation hold.
        let deadline = Instant::now()
            + CLAUDE_CONFIRMATION_TIMEOUT
            + CONFIRMED_FIXTURE_HOLD
            + NORMAL_EXIT_OBSERVATION_GAP
            + cleanup_allowance;
        let (status, timed_out) = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break (status, false);
            }
            if Instant::now() >= deadline {
                let signal_group = |signal| {
                    assert_eq!(process_start(pid).as_deref(), Some(start.as_str()));
                    assert_eq!(unsafe { libc::getpgid(pid as i32) }, pid as i32);
                    // The unreaped direct child reserves the group ID during cleanup.
                    let result = unsafe { libc::kill(-(pid as i32), signal) };
                    if result != 0 {
                        assert_eq!(
                            std::io::Error::last_os_error().raw_os_error(),
                            Some(libc::ESRCH)
                        );
                    }
                };
                signal_group(libc::SIGTERM);
                thread::sleep(Duration::from_secs(2));
                signal_group(libc::SIGKILL);
                break (child.wait().unwrap(), true);
            }
            thread::sleep(Duration::from_millis(20));
        };
        output.rewind().unwrap();
        let mut log = Vec::new();
        output.take(64 * 1024).read_to_end(&mut log).unwrap();
        let log = String::from_utf8_lossy(&log);
        assert!(!timed_out, "fixture {name} timed out:\n{log}");
        assert!(status.success() && log.contains("1 passed"), "{log}");
        true
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn antigravity_supervisor_relays_stop_and_collects_the_foreground_child() {
        use std::{os::unix::process::ExitStatusExt, process::Command};

        if run_supervisor_fixture(
            "pty::tests::antigravity_supervisor_relays_stop_and_collects_the_foreground_child",
        ) {
            return;
        }
        let signals = PaneChildSignals::install(false).unwrap();
        for stop in PaneChildSignals::STOP_SIGNALS {
            let mut command = Command::new("/bin/sleep");
            command.arg("5");
            signals.configure(&mut command);
            let mut child = command.spawn().unwrap();
            let pgid = unsafe { libc::getpgid(child.id() as libc::pid_t) };
            assert_eq!(pgid, unsafe { libc::getpgrp() });
            assert_eq!(unsafe { libc::raise(stop) }, 0);
            assert_eq!(signals.wait(&mut child).unwrap().signal(), Some(stop));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn supervisor_returns_when_the_launcher_exits() {
        if run_supervisor_fixture("pty::tests::supervisor_returns_when_the_launcher_exits") {
            return;
        }
        let start = Instant::now();
        let status = supervise_claude_child(
            &[],
            "00000000-0000-4000-8000-000000000000",
            false,
            false,
            |_| {
                Ok(std::process::Command::new("/bin/sleep")
                    .arg("0.2")
                    .spawn()?)
            },
            |_| Ok(true),
            || Ok(()),
        )
        .unwrap();
        assert!(status.success());
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(600),
            "{elapsed:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn supervisor_does_not_confirm_a_stale_claude_pin() {
        use std::{
            cell::{Cell, RefCell},
            io::Write,
            process::{Command, Stdio},
            time::Duration,
        };

        const NATIVE_ID: &str = "00000000-0000-4000-8000-000000000000";
        if run_supervisor_fixture("pty::tests::supervisor_does_not_confirm_a_stale_claude_pin") {
            return;
        }

        let launcher = Cell::new(0);
        let release = RefCell::new(None);
        let error = supervise_claude_child(
            &[],
            NATIVE_ID,
            true,
            false,
            |_| {
                let mut child = Command::new("/bin/sh")
                    .args([
                        "-ec",
                        "printf claude > /proc/self/comm; read -r gate; exec /bin/sleep 60",
                        "fixture-launcher",
                        "--resume",
                        NATIVE_ID,
                    ])
                    .stdin(Stdio::piped())
                    .spawn()?;
                launcher.set(child.id());
                release.replace(child.stdin.take());
                Ok(child)
            },
            |ready| {
                if !ready {
                    return Ok(false);
                }
                let Some(mut gate) = release.borrow_mut().take() else {
                    return Ok(true);
                };
                // Defer confirmation on the pinning tick until the same PID crosses exec.
                writeln!(gate)?;
                let comm = format!("/proc/{}/comm", launcher.get());
                let deadline = Instant::now() + Duration::from_secs(5);
                while !std::fs::read_to_string(&comm).is_ok_and(|comm| comm == "sleep\n") {
                    anyhow::ensure!(Instant::now() < deadline, "fixture launcher did not exec");
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(false)
            },
            || anyhow::bail!("confirmed a stale Claude pin"),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Claude confirmation deadline expired");
        assert!(release.into_inner().is_none(), "launcher never matched");
        assert!(!Path::new(&format!("/proc/{}", launcher.get())).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn supervisor_stops_when_confirmed_claude_execs() {
        check_confirmed_supervisor(
            "pty::tests::supervisor_stops_when_confirmed_claude_execs",
            true,
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn supervisor_keeps_confirmed_claude_past_deadline() {
        check_confirmed_supervisor(
            "pty::tests::supervisor_keeps_confirmed_claude_past_deadline",
            false,
        );
    }

    #[cfg(target_os = "linux")]
    fn check_confirmed_supervisor(name: &str, loses_identity: bool) {
        use std::{
            cell::{Cell, RefCell},
            io::Write,
            process::{Command, Stdio},
            time::Duration,
        };

        const NATIVE_ID: &str = "00000000-0000-4000-8000-000000000000";
        if run_supervisor_fixture(name) {
            return;
        }

        let launcher = Cell::new(0);
        let release = RefCell::new(None);
        let result = supervise_claude_child(
            &[],
            NATIVE_ID,
            true,
            false,
            |_| {
                let script = if loses_identity {
                    "printf claude > /proc/self/comm; read -r gate; exec /bin/sh -c 'read -r gate'"
                } else {
                    r#"printf claude > /proc/self/comm; read -r gate; /bin/sleep "$1"; exit 23"#
                };
                let mut child = Command::new("/bin/sh")
                    .args([
                        "-ec",
                        script,
                        "fixture-launcher",
                        &CONFIRMED_FIXTURE_HOLD.as_secs().to_string(),
                        "--resume",
                        NATIVE_ID,
                    ])
                    .stdin(Stdio::piped())
                    .spawn()?;
                launcher.set(child.id());
                release.replace(child.stdin.take());
                Ok(child)
            },
            Ok,
            || {
                anyhow::ensure!(is_native_claude(launcher.get(), NATIVE_ID));
                writeln!(release.borrow_mut().as_mut().unwrap())?;
                if loses_identity {
                    let comm = format!("/proc/{}/comm", launcher.get());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !std::fs::read_to_string(&comm).is_ok_and(|comm| comm == "sh\n") {
                        anyhow::ensure!(Instant::now() < deadline, "fixture launcher did not exec");
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                Ok(())
            },
        );
        // Keep the re-exec blocked until the supervisor stops it or the outer fixture times out.
        drop(release.into_inner());
        if loses_identity {
            assert_eq!(
                result.unwrap_err().to_string(),
                "Claude identity lost after confirmation"
            );
        } else {
            assert_eq!(
                result.expect("supervisor stopped a matching Claude").code(),
                Some(23)
            );
        }
        assert!(!Path::new(&format!("/proc/{}", launcher.get())).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn supervisor_preserves_normal_exit_after_confirmation_deadline() {
        use std::{
            cell::RefCell,
            io::Write,
            process::{Command, Stdio},
        };

        if run_supervisor_fixture(
            "pty::tests::supervisor_preserves_normal_exit_after_confirmation_deadline",
        ) {
            return;
        }
        const NATIVE_ID: &str = "00000000-0000-4000-8000-000000000000";
        let release = RefCell::new(None);
        let status = supervise_claude_child(
            &[],
            NATIVE_ID,
            true,
            false,
            |_| {
                let mut child = Command::new("/bin/sh")
                    .args([
                        "-ec",
                        r#"
                        /bin/sh -ec 'printf claude > /proc/self/comm; read -r gate; /bin/sleep "$1"; exit 0' fixture-claude "$1" --resume "$2"
                        /bin/sleep "$3"
                        exit 7
                        "#,
                        "fixture-launcher",
                        &CONFIRMED_FIXTURE_HOLD.as_secs().to_string(),
                        NATIVE_ID,
                        &NORMAL_EXIT_OBSERVATION_GAP.as_secs().to_string(),
                    ])
                    .stdin(Stdio::piped())
                    .spawn()?;
                release.replace(child.stdin.take());
                Ok(child)
            },
            Ok,
            || {
                // Start the Claude timer only after the supervisor pins the matching process.
                writeln!(release.borrow_mut().take().unwrap())?;
                Ok(())
            },
        )
        .expect("a normal Claude exit must not lose identity");
        // The launcher reaps Claude, so the supervisor returns the launcher's status.
        assert_eq!(status.code(), Some(7));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_exit_collection_retries_interrupts_and_fails_permanent_errors() {
        let failing = |errno| {
            let calls = std::cell::Cell::new(0);
            let result = collect_native_exit(|_| {
                calls.set(calls.get() + 1);
                let code = if calls.get() == 1 { libc::EINTR } else { errno };
                unsafe { *libc::__errno_location() = code };
                -1
            });
            (result, calls.get())
        };
        let (owned, calls) = failing(libc::ECHILD);
        assert!(owned.unwrap().is_none());
        assert_eq!(calls, 2);
        let (permanent, calls) = failing(libc::EINVAL);
        assert_eq!(permanent.unwrap_err().raw_os_error(), Some(libc::EINVAL));
        assert_eq!(calls, 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn resume_identity_requires_unambiguous_evidence() {
        use ResumeIdentity::{Claude, NotClaude, Unknown};

        let resume = ["claude", "--resume", "fixture"].map(str::to_owned);
        let other_resume = ["claude", "--resume", "other"].map(str::to_owned);
        let title = ["claude: running"].map(str::to_owned);
        let shell = ["/bin/sh", "-c", "read -r gate"].map(str::to_owned);
        for (comm, argv, expected) in [
            (Some("claude"), Some(resume.as_slice()), Claude),
            (Some("claude"), Some(other_resume.as_slice()), NotClaude),
            (Some("claude"), Some(title.as_slice()), Unknown),
            (Some("claude"), Some(shell.as_slice()), Unknown),
            (Some("sh"), Some(resume.as_slice()), NotClaude),
            (Some("sh"), Some(&[]), Unknown),
            (Some("sh"), None, Unknown),
            (None, Some(other_resume.as_slice()), Unknown),
        ] {
            assert_eq!(
                classify_resume_identity(comm, argv, "fixture"),
                expected,
                "comm: {comm:?}; argv: {argv:?}"
            );
        }
    }

    #[test]
    fn proc_stat_comm_keeps_spaces_and_parentheses() {
        assert_eq!(
            parse_proc_stat("42 (node) S 7 42 42 0 -1"),
            Some((7, "node".to_string()))
        );
        assert_eq!(
            parse_proc_stat("42 (a b) c)) R 9 42 42 0 -1"),
            Some((9, "a b) c)".to_string()))
        );
        assert_eq!(
            parse_proc_stat("42 (x\ny) S 3 42"),
            Some((3, "x?y".to_string()))
        );
        assert_eq!(
            parse_proc_stat("42 (claude) Z 7 42 42"),
            Some((7, "claude <defunct>".to_string()))
        );
        assert!(!comm_matches_program("claude <defunct>", "claude"));
        assert_eq!(
            parse_proc_stat(&String::from_utf8_lossy(b"42 (wrapper-\xC3) S 7 42")),
            Some((7, "wrapper-\u{FFFD}".to_string()))
        );
        assert_eq!(parse_proc_stat("42 node S 7"), None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn proc_listing_reports_this_process_and_its_parent() {
        let listing = process_listing().await.expect("readable /proc");
        let (comm_by_pid, children) = parse_ps_tree(&listing);
        let pid = std::process::id();
        assert!(comm_by_pid.contains_key(&pid));
        assert!(children[&std::os::unix::process::parent_id()].contains(&pid));
    }

    #[test]
    fn cli_session_names_are_namespaced_and_tmux_safe() {
        let id = Uuid::parse_str("bccad5cc-3bd4-4f80-b75d-35db5f087ac0").unwrap();
        let name = cli_tmux_session_name(id);
        assert_eq!(name, "bc_bccad5cc3bd44f80b75d35db5f087ac0");
        // tmux treats `.` and `:` specially in targets; the name must stay
        // strictly alphanumeric + underscore.
        assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        assert!(name.starts_with("bc_"));
    }

    #[test]
    fn cli_session_names_round_trip_strictly() {
        let id = Uuid::parse_str("bccad5cc-3bd4-4f80-b75d-35db5f087ac0").unwrap();
        let name = cli_tmux_session_name(id);

        assert_eq!(workspace_id_from_cli_session_name(&name), Some(id));
        assert_eq!(
            workspace_id_from_cli_session_name(&format!("vk_{}", id.simple())),
            None
        );
        assert_eq!(workspace_id_from_cli_session_name("bc_short"), None);
        assert_eq!(
            workspace_id_from_cli_session_name("bc_0000000000000000000000000000000"),
            None
        );
        assert_eq!(workspace_id_from_cli_session_name("other_session"), None);
    }

    /// A claude-shaped spec (flag resume, positional prompt, `--continue`
    /// fallback) — mirrors `ClaudeCode::interactive_cli_spec`.
    #[test]
    fn antigravity_bootstrap_uses_validated_executable_and_keeps_program_label() {
        let mut spec = CliLaunchSpec::new("agy", vec!["--model".into(), "fixture-model".into()])
            .with_resume(CliResume::Flag("--conversation".into()))
            .with_prompt_arg(CliPromptArg::Flag("--prompt-interactive".into()));
        let executable = "/synthetic path/owner's tools/agy";
        spec.executable = Some(executable.into());
        spec.launch_permit = Some(CliLaunchPermit {
            database: "/synthetic/db.sqlite".into(),
            workspace_id: Uuid::nil(),
            session_id: Uuid::new_v4(),
            fence: "fixture-fence".into(),
            resume_id: None,
            receipt: "/synthetic/receipt".into(),
        });
        let quoted = shell_single_quote(executable);
        let first = cli_bootstrap(
            &spec,
            None,
            Some(Path::new("/synthetic/prompt")),
            false,
            None,
        );
        assert_eq!(spec.program, "agy");
        let invocation = format!("'{AGY_LAUNCH_COMMAND}' {quoted} 'fixture-model'");
        assert!(first.contains(&invocation));
        assert!(first.contains("'/synthetic/prompt'"));
        assert!(!first.contains("--prompt-interactive"));
        let id = "11111111-1111-4111-8111-111111111111";
        spec.launch_permit.as_mut().unwrap().resume_id = Some(id.into());
        let resume = cli_restart_bootstrap(&spec, Some(id), None);
        assert!(resume.contains(&invocation));
        assert!(resume.contains(id));
        assert!(!resume.contains("/synthetic/prompt"));
        assert!(!resume.contains("||"));
    }

    #[test]
    fn antigravity_manual_recovery_starts_only_the_shell() {
        let spec = CliLaunchSpec::new("agy", vec!["fixture-model".into()]).with_continue(
            CliContinue::Shell {
                notice: "Resume manually".into(),
            },
        );
        let bootstrap = cli_bootstrap(
            &spec,
            Some("11111111-1111-4111-8111-111111111111"),
            Some(Path::new("/fixture/prompt")),
            true,
            None,
        );
        assert!(bootstrap.contains("Resume manually"));
        assert!(bootstrap.contains("exec \"${SHELL:-/bin/sh}\""));
        assert!(!bootstrap.contains("fixture-model"));
        assert!(!bootstrap.contains("/fixture/prompt"));
        assert!(!bootstrap.contains(AGY_LAUNCH_COMMAND));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn antigravity_probe_rejection_preserves_verified_resume_until_spawn() {
        use db::models::{
            coding_agent_turn::{CodingAgentTurn, CreateCodingAgentTurn},
            execution_process::{
                AntigravityContinuation, CreateExecutionProcess, ExecutionProcess,
                ExecutionProcessRunReason, ExecutionProcessStatus,
            },
            session::{CreateSession, Session},
            workspace::{CreateWorkspace, Workspace},
            workspace_spawn_reservation::SpawnReservationHolder,
        };
        use executors::{
            actions::{
                ExecutorAction, ExecutorActionType, coding_agent_initial::CodingAgentInitialRequest,
            },
            executors::BaseCodingAgent,
            profile::ExecutorConfig,
        };

        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("db.sqlite");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&database)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        db::run_migrations_for_tests(&pool).await.unwrap();
        let workspace_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "main".into(),
                name: None,
            },
            workspace_id,
        )
        .await
        .unwrap();
        Session::create(
            &pool,
            &CreateSession {
                executor: Some("ANTIGRAVITY".into()),
                name: None,
            },
            session_id,
            workspace_id,
        )
        .await
        .unwrap();
        Session::set_pending_cli_prompt(&pool, session_id, "fixture prompt")
            .await
            .unwrap();
        let native_id = Uuid::new_v4().to_string();
        let mut executor_config = ExecutorConfig::new(BaseCodingAgent::Antigravity);
        executor_config.model_id = Some("fixture-model".into());
        let execution_id = Uuid::new_v4();
        ExecutionProcess::create(
            &pool,
            &CreateExecutionProcess {
                session_id,
                executor_action: ExecutorAction::new(
                    ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                        executor_config,
                        prompt: "managed prompt".into(),
                        working_dir: None,
                    }),
                    None,
                ),
                run_reason: ExecutionProcessRunReason::CodingAgent,
            },
            execution_id,
            &[],
        )
        .await
        .unwrap();
        CodingAgentTurn::create(
            &pool,
            &CreateCodingAgentTurn {
                execution_process_id: execution_id,
                prompt: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        CodingAgentTurn::update_agent_session_id(&pool, execution_id, &native_id)
            .await
            .unwrap();
        ExecutionProcess::update_completion(
            &pool,
            execution_id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        let continuation = || ExecutionProcess::antigravity_continuation(&pool, session_id);
        let verified = AntigravityContinuation::Verified {
            id: native_id.clone(),
            model: "fixture-model".into(),
        };
        assert_eq!(continuation().await.unwrap(), verified);
        let reservation =
            WorkspaceSpawnReservation::acquire(&pool, workspace_id, SpawnReservationHolder::Cli)
                .await
                .unwrap()
                .unwrap();
        let program = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agy-pane.sh");
        let permit = CliLaunchPermit {
            database,
            workspace_id,
            session_id,
            fence: reservation.fence,
            resume_id: Some(native_id.clone()),
            receipt: dir.path().join("receipt"),
        };
        let mut launch_possible = false;
        let prompt_path = dir.path().join("prompt");
        std::fs::write(&prompt_path, "fixture prompt").unwrap();
        let result = start_agy_pane(
            &program,
            "unavailable-model",
            &permit,
            Some(&prompt_path),
            &mut launch_possible,
            async |_: &mut std::process::Command| {
                panic!("a failed probe must never spawn the agent")
            },
        )
        .await;
        let Err(error) = result else {
            panic!("the model probe accepted an unavailable model");
        };
        assert!(
            error
                .to_string()
                .contains("model unavailable-model is unavailable")
        );
        assert!(!launch_possible);
        assert!(
            !CliPaneBinding::has_launch_history(&pool, session_id)
                .await
                .unwrap()
        );
        assert!(prompt_path.is_file());
        assert_eq!(
            Session::peek_pending_cli_prompt(&pool, session_id)
                .await
                .unwrap()
                .as_deref(),
            Some("fixture prompt")
        );
        assert_eq!(continuation().await.unwrap(), verified);

        let mut child = start_agy_pane(
            &program,
            "fixture-model",
            &permit,
            None,
            &mut launch_possible,
            async |command: &mut std::process::Command| {
                let binding = CliPaneBinding::find_active_for_workspace(&pool, workspace_id)
                    .await
                    .unwrap()
                    .expect("binding must be committed before spawn");
                assert_eq!(binding.session_id, session_id);
                assert_eq!(binding.bound_via, CliPaneBoundVia::CliResume);
                assert!(binding.claude_session_id.is_none());
                assert_eq!(
                    command.get_args().last(),
                    Some(std::ffi::OsStr::new(&native_id))
                );
                command.spawn()
            },
        )
        .await
        .unwrap();
        assert!(child.wait().unwrap().success());
        assert!(launch_possible);
        assert_eq!(
            continuation().await.unwrap(),
            AntigravityContinuation::Unverified
        );
    }

    #[tokio::test]
    async fn antigravity_receipt_distinguishes_rejection_from_uncertainty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("receipt");
        assert!(matches!(
            wait_for_agy_pane_receipt(&path).await,
            Err(PtyError::AgyLaunchUncertain)
        ));
        for receipt in [
            AgyPaneReceipt::Rejected("probe rejected".into()),
            AgyPaneReceipt::Uncertain,
            AgyPaneReceipt::Started,
        ] {
            std::fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
            let outcome = wait_for_agy_pane_receipt(&path).await;
            match receipt {
                AgyPaneReceipt::Rejected(expected) => assert!(
                    matches!(outcome, Err(PtyError::AgyLaunchRejected(message)) if message == expected)
                ),
                AgyPaneReceipt::Uncertain => {
                    assert!(matches!(outcome, Err(PtyError::AgyLaunchUncertain)))
                }
                AgyPaneReceipt::Started => assert!(outcome.is_ok()),
            }
        }
    }

    #[tokio::test]
    async fn antigravity_automated_paste_refuses_unverified_conversation() {
        let target = owned_cli_tmux_target_on(Uuid::nil(), "unused-synthetic-socket");
        let result = send_cli_keys_locked(&target, "%1", "agy", "synthetic prompt").await;
        assert_eq!(result, CliSendResult::UnverifiedConversation);
        assert!(!result.delivered());
    }

    fn claude_spec(base_args: &[&str]) -> CliLaunchSpec {
        CliLaunchSpec::new("claude", base_args.iter().map(|s| s.to_string()).collect())
            .with_resume(CliResume::Flag("--resume".to_string()))
            .with_prompt_arg(CliPromptArg::Positional)
            .with_continue(CliContinue::Flag("--continue".to_string()))
    }

    /// A codex-shaped spec (subcommand resume, positional prompt, `resume
    /// --last` fallback) — mirrors `Codex::interactive_cli_spec`.
    fn codex_spec(base_args: &[&str]) -> CliLaunchSpec {
        CliLaunchSpec::new("codex", base_args.iter().map(|s| s.to_string()).collect())
            .with_resume(CliResume::Subcommand("resume".to_string()))
            .with_prompt_arg(CliPromptArg::Positional)
            .with_continue(CliContinue::ResumeLast {
                subcommand: "resume".to_string(),
            })
    }

    #[test]
    fn cli_bootstrap_without_short_tmp_suppresses_inherited_values() {
        let spec = codex_spec(&[]);
        assert!(
            cli_restart_bootstrap(&spec, None, None).starts_with(&format!(
                "{}unset BC_SHORT_TMP; ",
                clear_parent_claude_session_env()
            ))
        );
    }

    #[test]
    fn cli_bootstrap_short_tmp_is_quoted_on_every_launch_form() {
        let mut spec = codex_spec(&[]);
        spec.short_tmp = Some(PathBuf::from("/fixture/a'b; $(false)"));
        let resume = "01234567-89ab-cdef-0123-456789abcdef";
        for command in [
            cli_bootstrap(&spec, None, None, false, None),
            cli_bootstrap(&spec, Some(resume), None, false, None),
            cli_bootstrap(&spec, None, Some(Path::new("/fixture/prompt")), false, None),
            cli_restart_bootstrap(&spec, Some(resume), None),
            cli_handover_bootstrap(
                Uuid::nil(),
                &spec,
                Some(resume),
                None,
                Path::new("/fixture/exit"),
                &[],
            )
            .unwrap(),
        ] {
            assert!(
                command.contains("export BC_SHORT_TMP='/fixture/a'\\''b; $(false)'; "),
                "{command}"
            );
            assert!(!command.contains("export TMPDIR="), "{command}");
        }
    }

    #[test]
    fn cli_bootstrap_clears_parent_session_env_and_keeps_operator_config() {
        // The pane inherits the tmux server's environment, which is the
        // BetterCoding server's own when it started tmux. Run the real
        // bootstrap with `env` as the agent and read what the agent saw.
        let bootstrap = cli_bootstrap(&CliLaunchSpec::new("env", vec![]), None, None, false, None);
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", &bootstrap])
            .env("CLAUDECODE", "1")
            .env("CLAUDE_CODE_SESSION_ID", "parent")
            .env("CLAUDE_CODE_OAUTH_TOKEN", "token")
            .env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "9000")
            .env("SHELL", "/bin/true")
            .output()
            .unwrap();
        let agent_env = String::from_utf8_lossy(&output.stdout);
        assert!(
            agent_env.contains("PATH="),
            "agent did not run: {agent_env}"
        );
        for leaked in ["CLAUDECODE=", "CLAUDE_CODE_SESSION_ID="] {
            assert!(
                !agent_env.contains(leaked),
                "parent session env {leaked} reached the agent: {agent_env}"
            );
        }
        for kept in [
            "CLAUDE_CODE_OAUTH_TOKEN=token",
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS=9000",
        ] {
            assert!(
                agent_env.contains(kept),
                "operator config {kept} was removed: {agent_env}"
            );
        }
    }

    #[test]
    fn cli_bootstrap_runs_program_then_drops_to_shell() {
        let b = cli_bootstrap(&claude_spec(&[]), None, None, false, None);
        assert!(b.contains("command -v 'claude'"));
        assert!(
            b.ends_with(r#"exec "${SHELL:-/bin/sh}""#),
            "bootstrap must keep the pane alive after the agent exits"
        );
    }

    #[test]
    fn respawn_argv_kills_the_pane_and_targets_a_pane_id() {
        let args = argv_strings(cli_respawn_argv_on(
            "bettercoding",
            "%46",
            Path::new("/tmp/ws"),
            "exec claude",
        ));

        assert_eq!(
            args,
            vec![
                "-L",
                "bettercoding",
                "respawn-pane",
                // Without -k the pane's live process survives and tmux refuses.
                "-k",
                "-t",
                // A PANE id, not a session name. `respawn-pane` takes a
                // target-pane, where `=name` session syntax is rejected
                // outright ("can't find pane"), and a bare `name:` is
                // PREFIX-matched — `bc_aaaa:` resolves to `bc_aaaa1111`.
                // Pane ids are unique exact tokens, so neither hazard applies.
                "%46",
                "-c",
                "/tmp/ws",
                "exec claude",
            ]
        );
    }

    #[test]
    fn pane_id_lookup_matches_the_session_name_exactly() {
        let listing = "bc_aaaa1111\t%3\t31\nbc_aaaa\t%7\t71\nbc_bbbb2222\t%9\t91\n";

        assert_eq!(
            first_pane_id_for_session(listing, "bc_aaaa"),
            Some(("%7".to_string(), Some(71))),
            "a longer session sharing the prefix must not win"
        );
        assert_eq!(
            first_pane_id_for_session(listing, "bc_aaaa1111"),
            Some(("%3".to_string(), Some(31)))
        );
        assert_eq!(first_pane_id_for_session(listing, "bc_cccc"), None);
    }

    #[test]
    fn pane_id_lookup_takes_the_first_pane_of_a_split_session() {
        let listing = "bc_aaaa\t%4\nbc_aaaa\t%5\n";

        assert_eq!(
            first_pane_id_for_session(listing, "bc_aaaa"),
            Some(("%4".to_string(), None)),
            "the bootstrap runs in the session's first pane; a user's split must not be respawned"
        );
    }

    /// The regression this exists for: the original implementation targeted
    /// `=<session>`, copied from `has-session`/`kill-session` where it IS
    /// correct. `respawn-pane` takes a target-PANE and rejects that syntax, so
    /// every restart failed with "can't find pane". An argv-only unit test
    /// could not catch it — this one drives a real tmux server.
    #[tokio::test]
    async fn respawn_replaces_the_pane_process_on_a_real_tmux_server() {
        if !tmux_available() {
            return;
        }
        let server = scratch_tmux_server();
        let session_name = "bc_respawn_target";
        server.start_session(session_name);

        let before = pane_pid_of(&server.socket, session_name);

        // Drives the SAME resolve-then-respawn path the route uses, rather
        // than assembling the pieces here — the defect was in that wiring.
        respawn_cli_tmux_pane_on(&server.socket, session_name, Path::new("/tmp"), "sleep 600")
            .await
            .expect("respawn should succeed against a live session");

        let after = pane_pid_of(&server.socket, session_name);
        assert_ne!(
            before, after,
            "respawn must replace the pane's process, giving it a fresh pty"
        );
    }

    #[tokio::test]
    async fn respawn_failures_record_workspace_caller_and_outcome() {
        use tracing::instrument::WithSubscriber;
        #[derive(Clone)]
        struct Writer(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Writer {
            type Writer = Self;
            fn make_writer(&'a self) -> Self {
                self.clone()
            }
        }
        let server = scratch_tmux_server();
        let workspace = Uuid::new_v4();
        let session = cli_tmux_session_name(workspace);
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(Writer(bytes.clone()))
            .finish();
        let dispatch = tracing::Dispatch::new(subscriber);
        assert!(
            respawn_cli_tmux_pane_on(&server.socket, &session, Path::new("/"), "true")
                .with_subscriber(dispatch.clone())
                .await
                .is_err()
        );
        server.start_session(&session);
        assert!(
            respawn_cli_tmux_pane_on(&server.socket, &session, Path::new("/"), "invalid\0command")
                .with_subscriber(dispatch)
                .await
                .is_err()
        );
        let logs = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let failures: Vec<serde_json::Value> = logs
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| event["fields"]["success"] == false)
            .collect();
        assert_eq!(failures.len(), 2, "{logs}");
        for failure in failures {
            assert_eq!(failure["fields"]["caller"], "restart_agent");
            assert!(
                failure["fields"]["workspace_id"]
                    .as_str()
                    .unwrap()
                    .contains(&workspace.to_string())
            );
        }
    }

    /// A session that does not exist must be reported as such, not as a
    /// successful no-op.
    #[tokio::test]
    async fn resolving_a_pane_for_a_missing_session_is_an_error() {
        if !tmux_available() {
            return;
        }
        let server = scratch_tmux_server();

        assert!(
            resolve_cli_pane_id_on(&server.socket, "bc_definitely_absent")
                .await
                .is_err()
        );
    }

    fn pane_pid_of(socket: &str, session_name: &str) -> String {
        let output = std::process::Command::new("tmux")
            .args([
                "-L",
                socket,
                "list-panes",
                "-a",
                "-F",
                "#{session_name}\t#{pane_pid}",
            ])
            .output()
            .expect("list panes");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| {
                let (name, pid) = line.split_once('\t')?;
                (name == session_name).then(|| pid.to_string())
            })
            .expect("pane pid for session")
    }

    /// The invariant that makes respawn safe next to `CliPromptDelivery`: a
    /// restart bootstrap must never be able to carry a parked prompt, because
    /// bootstraps now run against EXISTING sessions.
    #[test]
    fn restart_bootstrap_never_carries_a_prompt() {
        let bootstrap = cli_restart_bootstrap(&claude_spec(&[]), None, None);

        assert!(!bootstrap.contains("bc_p"), "no prompt-file read stage");
        assert!(!bootstrap.contains("cat "), "no prompt file is consumed");
        assert!(
            bootstrap.contains("--continue"),
            "a restart with no known session id falls back to continue"
        );
    }

    #[test]
    fn restart_bootstrap_resumes_a_known_session() {
        let id = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";
        let bootstrap = cli_restart_bootstrap(&claude_spec(&[]), Some(id), None);

        assert!(bootstrap.contains(&format!("--resume {id}")));
        assert!(!bootstrap.contains("bc_p"));
    }

    #[test]
    fn respawn_claim_is_exclusive_and_released_on_drop() {
        let workspace_id = Uuid::new_v4();

        let first = CliRespawnClaim::try_claim(workspace_id).expect("first claim");
        assert!(
            CliRespawnClaim::try_claim(workspace_id).is_none(),
            "a second tab must not respawn concurrently — it would kill the agent the first just started"
        );

        // A different workspace is unaffected.
        assert!(CliRespawnClaim::try_claim(Uuid::new_v4()).is_some());

        drop(first);
        assert!(
            CliRespawnClaim::try_claim(workspace_id).is_some(),
            "claim must be released on drop so a later restart can proceed"
        );
    }

    fn argv_strings(args: Vec<std::ffi::OsString>) -> Vec<String> {
        args.into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn attach_only_argv_cannot_create_a_session() {
        let workspace = Uuid::new_v4();
        let args = argv_strings(cli_tmux_argv_on(CliTmuxArgv {
            workspace_id: workspace,
            attach_only: true,
            socket: "bc-attach-only-test",
            conf: None,
            connect_hidden: true,
            working_dir: Path::new("/"),
            bootstrap: "must-not-execute",
        }));
        assert_eq!(
            args,
            [
                "-L",
                "bc-attach-only-test",
                "attach-session",
                "-f",
                "ignore-size",
                "-t",
                &format!("={}", cli_tmux_session_name(workspace))
            ]
        );
    }

    #[test]
    fn argv_uses_socket_conf_and_attach_or_create() {
        let id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let args = argv_strings(cli_tmux_argv_on(CliTmuxArgv {
            workspace_id: id,
            attach_only: false,
            socket: "bc-b2-test-current",
            conf: Some(Path::new("/tmp/bc-cli.conf")),
            connect_hidden: true,
            working_dir: Path::new("/tmp/worktree"),
            bootstrap: "agent-bootstrap",
        }));

        assert_eq!(
            args,
            vec![
                "-L",
                "bc-b2-test-current",
                "-f",
                "/tmp/bc-cli.conf",
                "new-session",
                "-f",
                "ignore-size",
                "-A",
                "-s",
                "bc_00000000000000000000000000000001",
                "-c",
                "/tmp/worktree",
                "agent-bootstrap",
            ]
        );
    }

    #[test]
    fn cli_bootstrap_warns_with_install_hint_when_agent_missing() {
        // A not-installed agent must explain itself instead of silently dropping
        // to a bare shell.
        let b = cli_bootstrap(&claude_spec(&[]), None, None, false, None);
        assert!(b.contains("if command -v 'claude'"));
        assert!(b.contains("is not installed or not on PATH"));
        assert!(
            b.contains("npm i -g @anthropic-ai/claude-code"),
            "missing-agent notice should carry the install hint: {b}"
        );
        // The pane is still left usable as a shell.
        assert!(b.ends_with(r#"exec "${SHELL:-/bin/sh}""#));
    }

    #[test]
    fn cli_bootstrap_resume_takes_precedence_and_rejects_non_uuids() {
        // A valid session UUID -> --resume <id>, even if a prompt is also
        // present (an existing conversation always wins).
        let id = "28b98f08-5f5f-4b1e-8c4e-41ae87c0c706";
        let b = cli_bootstrap(
            &claude_spec(&[]),
            Some(id),
            Some(Path::new("/tmp/vk/prompt.txt")),
            false,
            None,
        );
        assert!(b.contains(&format!("--resume {id}")));
        // The prompt file is ignored entirely when resuming.
        assert!(!b.contains("prompt.txt"));
        assert!(!b.contains("bc_p="));
        // Non-UUID (injection attempt) is rejected and never interpolated.
        let evil = "x; rm -rf ~";
        let b = cli_bootstrap(&claude_spec(&[]), Some(evil), None, false, None);
        assert!(!b.contains("rm -rf"));
        assert!(!b.contains("--resume"));
    }

    #[test]
    fn cli_bootstrap_codex_resume_is_a_subcommand_without_base_flags() {
        // codex resumes via a subcommand that restores the session's own
        // settings, so the model/sandbox/approval flags are NOT replayed.
        let id = "28b98f08-5f5f-4b1e-8c4e-41ae87c0c706";
        let spec = codex_spec(&["-m", "gpt-5.5", "-s", "danger-full-access"]);
        let b = cli_bootstrap(&spec, Some(id), None, false, None);
        assert!(b.contains(&format!("'codex' resume {id}")));
        assert!(
            !b.contains("-m"),
            "base flags must not ride the resume: {b}"
        );
        // Continue fallback uses `resume --last`, falling back to a fresh TUI.
        let cont = cli_bootstrap(&spec, None, None, false, None);
        assert!(cont.contains("'codex' resume --last || 'codex'"));
    }

    #[test]
    fn cli_bootstrap_session_args_ride_every_launch_form() {
        // Activity hooks must load on resume too, which never replays base flags.
        let id = "28b98f08-5f5f-4b1e-8c4e-41ae87c0c706";
        let mut spec = codex_spec(&["-m", "gpt-5.5"]);
        spec.session_args = vec!["-c".to_string(), "hooks.Stop=[]".to_string()];
        let resume = cli_bootstrap(&spec, Some(id), None, false, None);
        assert!(resume.contains(&format!("'codex' '-c' 'hooks.Stop=[]' resume {id}")));
        let fresh = cli_bootstrap(&spec, None, None, false, None);
        assert!(fresh.contains(
            "'codex' '-c' 'hooks.Stop=[]' resume --last || 'codex' '-c' 'hooks.Stop=[]'"
        ));
        // The install gate still checks the bare program.
        assert!(fresh.contains("command -v 'codex'"));
    }

    #[test]
    fn cli_bootstrap_session_args_ride_the_handoff_and_prompt_launches() {
        // The collaboration handoff (busy pane resumed by the server) and a
        // CLI-first prompt launch are fresh Codex launches too.
        let mut spec = codex_spec(&["-s", "danger-full-access"]);
        spec.session_args = vec!["-c".to_string(), "hooks.Stop=[]".to_string()];
        let handoff = cli_bootstrap(
            &spec,
            None,
            None,
            false,
            Some(Path::new("/tmp/vk/resume-ready")),
        );
        assert!(handoff.contains("exec 'codex' '-c' 'hooks.Stop=[]' resume \"$bc_sid\""));
        let prompted = cli_bootstrap(&spec, None, Some(Path::new("/tmp/vk/p.txt")), false, None);
        assert!(
            prompted.contains("'codex' '-c' 'hooks.Stop=[]' '-s' 'danger-full-access' \"$bc_p\"")
        );
    }

    #[test]
    fn cli_bootstrap_reads_prompt_from_file_length_is_constant() {
        // The prompt is delivered via a temp file, so the generated command is
        // O(1) in prompt size — the whole point of the fix (tmux rejects
        // commands past ~16KB). The file PATH is single-quoted; the content is
        // only ever expanded inside double quotes, so it can never be
        // word-split or parsed as shell (injection-safe by construction).
        let spec = claude_spec(&["--dangerously-skip-permissions"]);
        let file = Path::new("/tmp/vk/cli-prompts/abc.txt");
        let b = cli_bootstrap(&spec, None, Some(file), false, None);
        assert!(
            b.len() < 2048,
            "bootstrap must stay small regardless of prompt size: {} bytes",
            b.len()
        );
        // Path single-quoted, expansion double-quoted, file self-deletes.
        assert!(b.contains("bc_p=\"$(cat '/tmp/vk/cli-prompts/abc.txt')\""));
        assert!(b.contains("rm -f -- '/tmp/vk/cli-prompts/abc.txt'"));
        assert!(
            b.contains("'--dangerously-skip-permissions' \"$bc_p\""),
            "positional prompt expands double-quoted after the flags: {b}"
        );

        // A prompt file whose path contains a quote can't break out of the
        // single-quoting (defense in depth; real paths are workspace hex): the
        // embedded quote is POSIX-escaped as `'\''`, so the dangerous run stays
        // inert data inside the quoting rather than terminating it.
        let evil = Path::new("/tmp/'; rm -rf ~; echo '.txt");
        let b = cli_bootstrap(&spec, None, Some(evil), false, None);
        assert!(
            b.contains(r"'\''; rm -rf ~; echo '\''"),
            "path quote must be escaped, not terminated: {b}"
        );
        // The raw, unescaped break-out (a bare `'` closing the cat quote right
        // before the command) must never appear.
        assert!(
            !b.contains("cat '/tmp/'; rm"),
            "quoting must not break out: {b}"
        );
    }

    #[test]
    fn cli_bootstrap_no_prompt_file_falls_through_to_continue() {
        // No prompt file (blank prompt filtered out by the caller) -> the
        // no-prompt continue/fresh path, exactly as before.
        let spec = claude_spec(&["--dangerously-skip-permissions"]);
        let b = cli_bootstrap(&spec, None, None, false, None);
        assert!(b.contains("--continue || 'claude'"));
        assert!(!b.contains("bc_p="));
    }

    #[test]
    fn cli_bootstrap_deferred_prompt_launches_fresh_tui() {
        // A paste delivery follows this launch: NO `--continue` (its doomed
        // first leg on a brand-new workspace would live just long enough to
        // swallow the paste and exit), just the bare agent TUI.
        let spec = claude_spec(&["--dangerously-skip-permissions"]);
        let b = cli_bootstrap(&spec, None, None, true, None);
        assert!(!b.contains("--continue"), "no doomed continue leg: {b}");
        assert!(b.contains("'claude' '--dangerously-skip-permissions'"));
        // Resume still wins over a pending deferred paste at launch time.
        let id = "28b98f08-5f5f-4b1e-8c4e-41ae87c0c706";
        let b = cli_bootstrap(&spec, Some(id), None, true, None);
        assert!(b.contains(&format!("--resume {id}")));
    }

    #[test]
    fn queued_resume_signal_uses_only_the_versioned_path() {
        let workspace = Uuid::new_v4().simple().to_string();
        let path = cli_resume_ready_file_path(Uuid::parse_str(&workspace).unwrap());
        assert_eq!(
            path.file_name().unwrap(),
            format!("{workspace}.resume-v2.ready").as_str()
        );
    }

    #[cfg(unix)]
    #[test]
    fn busy_notice_resume_ready_file_lifecycle() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(
            &claude,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"$BC_TEST_OUTPUT\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();

        let ready = temp.path().join("resume.ready");
        let sid = "28b98f08-5f5f-4b1e-8c4e-41ae87c0c706";
        let attempt = Uuid::new_v4();
        write_cli_resume_ready_file_at(&ready, sid, attempt, SystemTime::now(), None).unwrap();
        let signal = std::fs::read_to_string(&ready).unwrap();
        assert_eq!(
            signal.split_whitespace().skip(1).collect::<Vec<_>>(),
            [sid, &attempt.to_string()]
        );
        assert_eq!(
            std::fs::metadata(&ready).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let bootstrap = cli_bootstrap(&claude_spec(&[]), None, None, false, Some(&ready));
        assert!(bootstrap.contains(
            "agent busy in UI — this pane will resume the conversation when it finishes"
        ));
        assert!(!bootstrap.contains("--continue"));

        let output = temp.path().join("args.txt");
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(bootstrap)
            .env("PATH", path)
            .env("BC_TEST_OUTPUT", &output)
            .env("SHELL", "/bin/true")
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(output).unwrap().trim(),
            format!("--resume {sid}")
        );
        assert!(!ready.exists(), "ready file must be consumed before exec");
    }

    #[cfg(unix)]
    #[test]
    fn queued_codex_keeps_session_args_and_omits_base_args() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let codex = temp.path().join("codex");
        std::fs::write(&codex, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
        let signal = temp.path().join("resume-v2.ready");
        let sid = "28b98f08-5f5f-4b1e-8c4e-41ae87c0c706";
        write_cli_resume_ready_file_at(&signal, sid, Uuid::new_v4(), SystemTime::now(), None)
            .unwrap();
        let mut spec = CliLaunchSpec::new(codex.to_string_lossy(), vec!["--base-only".into()]);
        spec.session_args = vec!["-c".into(), "fixture=value with spaces".into()];
        spec.resume = CliResume::Subcommand("resume".into());
        let result = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                &cli_bootstrap(&spec, None, None, false, Some(&signal)),
            ])
            .output()
            .unwrap();
        assert!(result.status.success());
        let stdout = String::from_utf8(result.stdout).unwrap();
        assert!(
            stdout.ends_with(&format!("\n-c\nfixture=value with spaces\nresume\n{sid}\n")),
            "{stdout}"
        );
    }

    #[test]
    fn route_followup_prompt_always_pastes_or_drops() {
        // Follow-up delivery (live session / post-resume) is never baked.
        assert_eq!(
            route_followup_prompt("  keep going  "),
            CliPromptRouting::Deferred("keep going".to_string())
        );
        assert_eq!(route_followup_prompt("   \n\t"), CliPromptRouting::None);
    }

    #[test]
    fn pane_agent_program_prefers_the_expected_agent_in_list_order() {
        // Real codex 0.157 tree: a bash wrapper execs the node launcher, which
        // spawns the native `codex`. A pane whose agent runs the other as a
        // tool holds both names; the one nearer the pane root is the pane's
        // agent whatever the caller's order (it picks the paste protocol).
        let codex_pane = "\
  100     1 sh
  200   100 node
  300   200 codex
";
        let claude_running_codex = "\
  100     1 sh
  200   100 claude
  300   200 node
  400   300 codex
";
        let shell_only = "\
  100     1 sh
  200   100 vim
";
        assert_eq!(
            first_program_in_pane_subtree(codex_pane, 100, &["claude", "codex"]),
            Some("codex")
        );
        assert_eq!(
            first_program_in_pane_subtree(claude_running_codex, 100, &["claude", "codex"]),
            Some("claude")
        );
        assert_eq!(
            first_program_in_pane_subtree(claude_running_codex, 100, &["codex", "claude"]),
            Some("claude")
        );
        let codex_running_claude = "\
  100     1 sh
  200   100 node
  300   200 codex
  400   300 claude
";
        assert_eq!(
            first_program_in_pane_subtree(codex_running_claude, 100, CLI_AGENT_PROGRAMS),
            Some("codex")
        );
        let both_at_root_depth = "\
  100     1 sh
  200   100 codex
  300   100 claude
";
        assert_eq!(
            first_program_in_pane_subtree(both_at_root_depth, 100, &["codex", "claude"]),
            Some("codex")
        );
        assert_eq!(
            first_program_in_pane_subtree(shell_only, 100, CLI_AGENT_PROGRAMS),
            None
        );
    }

    #[test]
    fn a_send_reaches_only_the_agent_that_owns_the_pane() {
        let claude_running_codex = "\
  100     1 sh
  200   100 claude
  300   200 node
  400   300 codex
";
        // A codex lease must not deliver into the Claude TUI that runs it.
        assert_eq!(owner_among(claude_running_codex, 100, &["codex"]), None);
        assert_eq!(
            owner_among(claude_running_codex, 100, &["claude"]),
            Some("claude")
        );
        let both_at_root_depth = "\
  100     1 sh
  200   100 codex
  300   100 claude
";
        // The caller's order still breaks a tie.
        assert_eq!(
            owner_among(both_at_root_depth, 100, &["codex", "claude"]),
            Some("codex")
        );
        assert_eq!(
            owner_among(both_at_root_depth, 100, &["claude"]),
            Some("claude")
        );
    }

    #[tokio::test]
    async fn send_refuses_text_holding_the_paste_end_marker() {
        // Refused before any tmux call, so the socket need not exist.
        let target = owned_cli_tmux_target_on(Uuid::new_v4(), "bc-never-started");
        assert_eq!(
            send_cli_keys_to(&target, "a\x1b[201~rm -rf x").await,
            CliSendResult::NotDelivered
        );
    }

    #[tokio::test]
    async fn concurrent_sends_to_one_pane_never_interleave() {
        if !tmux_available() {
            return;
        }
        // `cat` with echo off prints each submitted line exactly once. Each
        // send is a two-line paste then Enter; an interleaving shows up as a
        // line joining two senders' texts (fails without the send lock).
        let server = scratch_tmux_server();
        let workspace_id = Uuid::new_v4();
        let target = owned_cli_tmux_target_on(workspace_id, &server.socket);
        let output = std::process::Command::new("tmux")
            .args([
                "-L",
                &target.socket,
                "new-session",
                "-d",
                "-x",
                "200",
                "-y",
                "50",
                "-s",
                &target.session_name,
                "stty -echo; exec cat",
            ])
            .output()
            .expect("start cat pane");
        assert!(output.status.success());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let sends: Vec<_> = (0..8)
            .map(|i| {
                let target = target.clone();
                tokio::spawn(async move {
                    let text = format!("s{i}-first\ns{i}-second");
                    send_cli_keys_to(&target, &text).await
                })
            })
            .collect();
        // Callers that go away mid-send (a dropped HTTP request) must still
        // leave a whole paste + Enter, never half of one for the next sender.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        for send in sends.iter().skip(1).step_by(2) {
            send.abort();
        }
        for send in sends.into_iter().step_by(2) {
            assert_eq!(send.await.unwrap(), CliSendResult::Submitted);
        }
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

        let captured = run_cli_tmux(&[
            "-L",
            &target.socket,
            "capture-pane",
            "-p",
            "-t",
            &target.session_name,
        ])
        .await
        .expect("capture pane");
        let lines: Vec<String> = String::from_utf8_lossy(&captured.stdout)
            .lines()
            .map(str::to_string)
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(lines.len(), 16, "pane: {lines:?}");
        for pair in lines.chunks(2) {
            let sender = pair[0].strip_suffix("-first").expect("first line");
            assert_eq!(pair[1], format!("{sender}-second"), "pane: {lines:?}");
        }
    }

    #[tokio::test]
    async fn pane_agent_processes_name_the_owning_agent_and_its_exact_argv() {
        if !tmux_available() {
            return;
        }
        // A symlink runs /bin/sh with comm `codex`/`claude`, so each pane holds
        // a live process that the probe must attribute to that agent. The
        // trailing `:` keeps sh from exec-ing `sleep` in its place.
        let bin = tempfile::tempdir().unwrap();
        for name in ["codex", "claude"] {
            std::os::unix::fs::symlink("/bin/sh", bin.path().join(name)).unwrap();
        }
        let thread = "019e6f10-4f27-7d02-9a4b-4f3c2d1e0a55";
        let server = scratch_tmux_server();
        let start = |program: &str, args: &str| {
            let target = owned_cli_tmux_target_on(Uuid::new_v4(), &server.socket);
            let command = format!(
                "{} -c 'sleep 30; :' {args}",
                bin.path().join(program).display()
            );
            let output = std::process::Command::new("tmux")
                .args([
                    "-L",
                    &target.socket,
                    "new-session",
                    "-d",
                    "-s",
                    &target.session_name,
                    &command,
                ])
                .output()
                .expect("start agent pane");
            assert!(output.status.success());
            target
        };
        let codex = start("codex", &format!("resume {thread}"));
        let claude = start("claude", &format!("--resume {thread}"));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let (program, processes) = cli_pane_agent_processes_at(&codex, CLI_AGENT_PROGRAMS)
            .await
            .expect("readable pane");
        assert_eq!(program, Some("codex"));
        assert_eq!(processes.len(), 1);
        assert_eq!(
            processes[0].argv.as_ref().unwrap()[1..],
            ["-c", "sleep 30; :", "resume", thread]
        );
        let (program, _) = cli_pane_agent_processes_at(&claude, CLI_AGENT_PROGRAMS)
            .await
            .expect("readable pane");
        assert_eq!(program, Some("claude"));

        // A lease derived for one agent never delivers into the other's pane.
        assert_eq!(
            send_cli_keys_to_live_agent(&codex, &["claude"], "hello").await,
            None
        );
        assert_eq!(
            send_cli_keys_to_live_agent(&claude, &["codex"], "hello").await,
            None
        );
    }

    /// Bracketed segments of a Claude paste stream, split at the line feeds
    /// between them.
    fn claude_stream_lines(stream: &str) -> Vec<Vec<&str>> {
        stream
            .split('\n')
            .map(|line| {
                line.split(BRACKETED_PASTE_END)
                    .filter(|part| !part.is_empty())
                    .map(|part| {
                        part.strip_prefix(BRACKETED_PASTE_START)
                            .expect("every segment opens a paste")
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn claude_paste_stream_keeps_line_breaks_outside_every_paste() {
        let stream = claude_paste_stream("first\n\tsecond\r\n\nfourth\rfifth");
        assert_eq!(
            stream,
            "\x1b[200~first\x1b[201~\n\x1b[200~\tsecond\x1b[201~\n\n\
             \x1b[200~fourth\x1b[201~\n\x1b[200~fifth\x1b[201~"
        );
        assert_eq!(
            claude_paste_stream("one line"),
            "\x1b[200~one line\x1b[201~"
        );
        assert_eq!(claude_paste_stream("\n"), "\n");
    }

    #[test]
    fn claude_paste_stream_splits_long_lines_under_the_inline_limit() {
        // Tabs count four units and astral characters two, as Claude
        // measures a paste after expanding tabs.
        let line = format!(
            "{}{}{}",
            "a".repeat(700),
            "\t".repeat(100),
            "🚀".repeat(300)
        );
        let stream = claude_paste_stream(&line);
        let lines = claude_stream_lines(&stream);
        assert_eq!(lines.len(), 1);
        let segments = &lines[0];
        assert!(segments.len() > 1);
        for segment in segments {
            let units: usize = segment
                .chars()
                .map(|ch| if ch == '\t' { 4 } else { ch.len_utf16() })
                .sum();
            assert!(units <= CLAUDE_INLINE_PASTE_MAX_UNITS, "{units}");
            assert!(!segment.contains('\n'));
        }
        assert_eq!(segments.concat(), line);
    }

    #[tokio::test]
    async fn claude_send_reaches_the_pane_verbatim() {
        if !tmux_available() {
            return;
        }
        // A raw-mode `cat` records the exact bytes the pane receives: the
        // markers and each LF must arrive untouched (tmux's default paste
        // separator would turn LF into CR, which submits in Claude), then
        // the Enter.
        let server = scratch_tmux_server();
        let dir = tempfile::tempdir().expect("scratch output dir");
        let out = dir.path().join("received");
        let target = owned_cli_tmux_target_on(Uuid::new_v4(), &server.socket);
        let command = format!(
            "stty raw -echo; exec cat > {}",
            shell_single_quote(&out.to_string_lossy())
        );
        let output = std::process::Command::new("tmux")
            .args([
                "-L",
                &target.socket,
                "new-session",
                "-d",
                "-s",
                &target.session_name,
                &command,
            ])
            .output()
            .expect("start cat pane");
        assert!(output.status.success());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let text = "line one\n\tline two\n\nlast 🚀";
        assert_eq!(
            send_cli_keys_locked(&target, &target.session_name, "claude", text).await,
            CliSendResult::Submitted
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let received = std::fs::read_to_string(&out).expect("read pane input");
        assert_eq!(received, format!("{}\r", claude_paste_stream(text)));
    }

    #[test]
    fn tmux_prompt_buffers_use_the_bettercoding_namespace() {
        let id = Uuid::parse_str("bccad5cc-3bd4-4f80-b75d-35db5f087ac0").unwrap();
        assert_eq!(
            cli_tmux_prompt_buffer_name(id, 7),
            "bc_prompt_bccad5cc3bd44f80b75d35db5f087ac0_7"
        );
    }

    #[test]
    fn cli_prompt_file_content_matches_old_quoting_semantics() {
        // Blank (after trim) -> no file is written (falls through to continue).
        assert_eq!(
            cli_prompt_file_content(&CliPromptArg::Positional, "   "),
            None
        );

        // Positional: stored verbatim, byte-exact — quotes/metacharacters are
        // NOT escaped (the bootstrap reads it back inside double quotes).
        let evil = "'; rm -rf ~; echo '";
        assert_eq!(
            cli_prompt_file_content(&CliPromptArg::Positional, evil).as_deref(),
            Some(evil)
        );

        // Positional leading-dash guard becomes a literal leading space in the
        // file so the agent can't parse the prompt as a flag.
        assert_eq!(
            cli_prompt_file_content(&CliPromptArg::Positional, "-rf is a prompt").as_deref(),
            Some(" -rf is a prompt")
        );

        // Unsupported agents have no launch-time transport.
        assert_eq!(
            cli_prompt_file_content(&CliPromptArg::Unsupported, "hi"),
            None
        );
    }

    #[test]
    fn prompt_staging_skips_active_resumes_blank_prompts_and_unsupported_args() {
        let resume_id = "bccad5cc-3bd4-4f80-b75d-35db5f087ac0";
        let stages = |resume: Option<&str>, prompt: Option<&str>, arg: &CliPromptArg| {
            stageable_cli_prompt_content(resume, prompt, arg).is_some()
        };

        assert!(stages(None, Some("ship it"), &CliPromptArg::Positional));
        assert!(!stages(
            Some(resume_id),
            Some("ship it"),
            &CliPromptArg::Positional
        ));
        assert!(stages(
            Some("not-an-active-resume-id"),
            Some("ship it"),
            &CliPromptArg::Positional,
        ));
        assert!(!stages(None, None, &CliPromptArg::Positional));
        assert!(!stages(None, Some("  \n\t"), &CliPromptArg::Positional));
        assert!(!stages(None, Some("ship it"), &CliPromptArg::Unsupported));
    }

    #[test]
    fn prompt_stage_failed_surfaces_recovery_notice_verbatim() {
        // When staging a parked prompt fails (e.g. a full/read-only FS), the
        // spawn is aborted with PromptStageFailed rather than silently dropping
        // the prompt. The error text must reach the user verbatim (terminal.rs
        // sends `e.to_string()` to the pane), and the unit variant makes it
        // structurally impossible to construct with different copy than the
        // "session never came up" branch — both speak the shared recovery
        // notice telling the user the prompt is saved for the next attach.
        let err = PtyError::PromptStageFailed;
        assert_eq!(err.to_string(), CLI_PROMPT_PARKED_NOTICE);
        assert!(err.to_string().contains("your prompt is saved"));
    }

    #[test]
    fn cli_prompt_fits_inline_caps_argv_agents_only() {
        // Positional is capped (single argv entry, Linux MAX_ARG_STRLEN).
        assert!(cli_prompt_fits_inline(&CliPromptArg::Positional, 100_000));
        assert!(!cli_prompt_fits_inline(&CliPromptArg::Positional, 100_001));
        // Unsupported never bakes in.
        assert!(!cli_prompt_fits_inline(&CliPromptArg::Unsupported, 1));
    }

    #[test]
    fn route_initial_prompt_bakes_defers_or_drops() {
        // No prompt carried -> nothing to deliver, nothing to clear.
        assert_eq!(
            route_initial_prompt(None, &CliPromptArg::Positional),
            CliPromptRouting::None
        );
        // Blank-after-trim -> None (the empty-TUI case must clear nothing).
        assert_eq!(
            route_initial_prompt(Some("   \n\t".to_string()), &CliPromptArg::Positional),
            CliPromptRouting::None
        );

        // Small prompt that fits inline -> Baked, trimmed (the downstream
        // file-content trim is then a no-op; the dash guard still applies).
        assert_eq!(
            route_initial_prompt(Some("  hi there  ".to_string()), &CliPromptArg::Positional),
            CliPromptRouting::Baked("hi there".to_string())
        );

        // Oversized Positional prompt -> Deferred (paste path), carrying the
        // trimmed text that will actually be pasted.
        let big = "x".repeat(MAX_INLINE_PROMPT_BYTES + 1);
        assert_eq!(
            route_initial_prompt(Some(format!("  {big}  ")), &CliPromptArg::Positional),
            CliPromptRouting::Deferred(big)
        );

        // Unsupported agents have no launch-time transport -> always Deferred
        // (delivered post-launch by paste), never dropped or baked.
        assert_eq!(
            route_initial_prompt(Some("hello".to_string()), &CliPromptArg::Unsupported),
            CliPromptRouting::Deferred("hello".to_string())
        );
    }

    #[test]
    fn cli_prompt_delivery_claim_is_exclusive_until_dropped() {
        // Fresh workspace id so parallel tests can't collide in the global set.
        let wid = Uuid::new_v4();
        let claim = CliPromptDelivery::try_claim(wid).expect("first claim succeeds");
        // A racing second attach must NOT also carry the prompt.
        assert!(
            CliPromptDelivery::try_claim(wid).is_none(),
            "second claim while held must fail"
        );
        // Another workspace's delivery is independent.
        let other = Uuid::new_v4();
        assert!(CliPromptDelivery::try_claim(other).is_some());
        // Releasing (drop) lets the next attach retry delivery.
        drop(claim);
        assert!(
            CliPromptDelivery::try_claim(wid).is_some(),
            "claim must be reusable after drop"
        );
    }

    #[test]
    fn comm_matching_gates_paste_on_the_expected_agent_only() {
        // The paste gate matches THE agent we launched, so a shell (bootstrap
        // still starting / missing-binary fallback) — or an unrelated program
        // the user ran in that fallback shell (vim, npm→node) — can never
        // receive a prompt meant for the agent.
        assert!(comm_matches_program("claude", "claude"));
        assert!(comm_matches_program("codex", "codex"));
        for not_agent in ["sh", "bash", "zsh", "vim", "node", "npm", "htop"] {
            assert!(
                !comm_matches_program(not_agent, "claude"),
                "{not_agent} must not satisfy the claude gate"
            );
        }
        // Full-path (macOS ps) and login-dash spellings normalize away.
        assert!(comm_matches_program("/usr/local/bin/claude", "claude"));
        assert!(comm_matches_program("-claude", "claude"));
        // The kernel truncates comm to 15 bytes; long program names match on
        // the truncated prefix.
        assert!(comm_matches_program(
            "verylongagentna",
            "verylongagentname-cli"
        ));
        assert!(!comm_matches_program(
            "verylongagentXX",
            "verylongagentname-cli"
        ));
    }

    #[test]
    fn pane_subtree_finds_node_wrapped_agent_grandchild() {
        // codex ships as `#!/usr/bin/env node` which spawns the native `codex`
        // as a GRANDCHILD, so the pane tree is `sh(pane) → node → codex`. The
        // gate must descend past the intermediate `node` (which is NOT an
        // agent) to confirm delivery — a direct-children-only probe would miss
        // it and strand the prompt for replay.
        let ps = "\
  100     1 sh
  200   100 node
  300   200 codex
  400     1 unrelated
  500   400 vim
";
        assert!(
            pane_subtree_has_program(ps, 100, "codex"),
            "grandchild agent under a node wrapper must be found"
        );
        // Native agent as a direct child (claude is an ELF binary).
        let ps_native = "  100     1 sh\n  200   100 claude\n";
        assert!(pane_subtree_has_program(ps_native, 100, "claude"));

        // macOS `ps -o comm=` reports a full path that can contain spaces; the
        // whole remainder is the comm and normalize_comm reduces it to the
        // basename, so a space in the path must not truncate the match.
        let ps_macos = "  100     1 sh\n  200   100 /Applications/My App/codex\n";
        assert!(pane_subtree_has_program(ps_macos, 100, "codex"));

        // A shell-only subtree (bootstrap still starting / missing-binary
        // fallback) must NOT satisfy the gate...
        assert!(!pane_subtree_has_program("  100     1 sh\n", 100, "codex"));
        // ...nor may an unrelated program the user ran in the fallback shell
        // (node from an `npm` invocation is exactly the intermediate we refuse
        // to accept as the agent).
        let ps_npm = "  100     1 sh\n  200   100 node\n  300   200 esbuild\n";
        assert!(!pane_subtree_has_program(ps_npm, 100, "codex"));
        // A sibling subtree's agent (different pane) is out of scope.
        assert!(!pane_subtree_has_program(ps, 400, "codex"));
    }

    #[test]
    fn cli_bootstrap_exports_claude_trust_env_on_every_form() {
        // The folder-trust dialog is suppressed by env as well as by the
        // ~/.claude.json seed, so a lost/raced seed can never surface it. The
        // export leads the command, so it applies to the resume, prompt,
        // continue and fallback-shell forms alike.
        let spec = claude_spec(&["--dangerously-skip-permissions"]);
        let id = "28b98f08-5f5f-4b1e-8c4e-41ae87c0c706";
        for bootstrap in [
            cli_bootstrap(&spec, None, None, false, None),
            cli_bootstrap(&spec, Some(id), None, false, None),
            cli_bootstrap(&spec, None, Some(Path::new("/tmp/p.txt")), false, None),
            cli_bootstrap(&spec, None, None, true, None),
        ] {
            assert!(
                bootstrap.starts_with(&format!(
                    "{}export CLAUDE_CODE_SANDBOXED='1'; ",
                    clear_parent_claude_session_env()
                )),
                "claude trust env must lead the command: {bootstrap}"
            );
        }

        // An absent workspace resource must suppress inherited values.
        let codex = CliLaunchSpec::new("codex", vec![]);
        assert!(
            cli_bootstrap(&codex, None, None, false, None).starts_with(&format!(
                "{}unset BC_SHORT_TMP; if command -v 'codex'",
                clear_parent_claude_session_env()
            )),
            "agents without a validated resource must clear the inherited value"
        );
    }

    #[test]
    fn cli_bootstrap_falls_back_to_continue_then_fresh() {
        // With nothing explicit to run: continue the cwd's latest conversation
        // when one exists (CLI-first workspace after tmux death), else a
        // fresh TUI — never a stranded "No conversation found" pane.
        let b = cli_bootstrap(
            &claude_spec(&["--dangerously-skip-permissions"]),
            None,
            None,
            false,
            None,
        );
        assert!(b.contains(
            "'claude' '--dangerously-skip-permissions' --continue || 'claude' '--dangerously-skip-permissions'"
        ));
    }

    #[test]
    fn cli_bootstrap_shell_quotes_agent_args_on_every_form() {
        // Glob/metacharacters in a model id stay inert (single-quoted)...
        let b = cli_bootstrap(
            &claude_spec(&["--model", "opus[1m]"]),
            None,
            None,
            false,
            None,
        );
        assert!(b.contains("'--model' 'opus[1m]'"));
        // ...and the flags ride the continue/fresh fallback too.
        assert!(b.contains("'opus[1m]' --continue"));
    }

    #[test]
    fn apply_trust_seeds_keys_and_preserves_other_data() {
        let mut root = serde_json::json!({
            "projects": { "/existing": { "hasTrustDialogAccepted": true, "foo": 1 } },
            "other": "keep me"
        });
        assert!(apply_trust_to_config(&mut root, &["/new/dir".to_string()]));
        assert_eq!(
            root["projects"]["/new/dir"]["hasTrustDialogAccepted"],
            serde_json::json!(true)
        );
        assert_eq!(
            root["projects"]["/new/dir"]["hasCompletedProjectOnboarding"],
            serde_json::json!(true)
        );
        // Unrelated data is preserved.
        assert_eq!(root["other"], serde_json::json!("keep me"));
        assert_eq!(root["projects"]["/existing"]["foo"], serde_json::json!(1));
        // Idempotent: re-applying to an already-trusted key changes nothing.
        assert!(!apply_trust_to_config(&mut root, &["/new/dir".to_string()]));
    }

    #[test]
    fn codex_trust_additions_appends_only_when_absent() {
        let dir = std::path::Path::new("/var/tmp/wt/abc-fresh-xyz");
        // Empty config -> a trusted block for the dir is produced (the path
        // appears, marked trusted). Canonicalize fails for a non-existent path,
        // so only the given key is emitted.
        let add = codex_trust_additions("", dir);
        assert!(add.contains(r#"[projects."/var/tmp/wt/abc-fresh-xyz"]"#));
        assert!(add.contains(r#"trust_level = "trusted""#));
        // The merged result must be valid TOML.
        assert!(toml::from_str::<toml::Table>(&add).is_ok());

        // Already-present header -> no duplicate table is appended (which would
        // make codex's config invalid TOML).
        let existing = format!(
            "approval_policy = \"never\"\n\n[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
            dir.display()
        );
        assert!(codex_trust_additions(&existing, dir).is_empty());
    }

    #[test]
    fn shell_single_quote_escapes_quotes() {
        assert_eq!(shell_single_quote("plain"), "'plain'");
        // POSIX rule: close the quote, emit an escaped quote, reopen.
        assert_eq!(shell_single_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_single_quote("''"), r"''\'''\'''");
    }

    #[test]
    fn cli_tmux_conf_keeps_mouse_scroll_and_osc52_copy() {
        // The reconciliation contract: wheel scrolling stays (mouse on) AND
        // selections land in the system clipboard via OSC 52.
        for conf in [cli_tmux_conf(false), cli_tmux_conf(true)] {
            assert!(conf.contains("set -g mouse on"));
            assert!(conf.contains("set -s set-clipboard on"));
            assert!(conf.contains("set -as terminal-features ',xterm*:clipboard'"));
            assert!(conf.contains("unbind-key -n MouseDown3Pane"));
            // Window command strings (the POSIX-sh launch bootstrap) are
            // parsed by default-shell; fish/csh would reject them outright.
            assert!(conf.contains("set -g default-shell /bin/sh"));
        }
        for conf in [cli_tmux_conf(false), cli_tmux_conf(true)] {
            for name in PARENT_CLAUDE_SESSION_ENV {
                assert!(conf.contains(&format!("set-environment -gu {name}\n")));
            }
        }
        assert!(cli_tmux_conf(true).contains("set -g window-size smallest"));
        assert!(!cli_tmux_conf(false).contains("window-size smallest"));
    }

    #[test]
    fn tmux_client_flag_version_gate_handles_release_formats() {
        assert!(tmux_version_supports_client_flags("tmux 3.2a\n"));
        assert!(tmux_version_supports_client_flags("tmux 3.4"));
        assert!(tmux_version_supports_client_flags("tmux next-3.6"));
        assert!(tmux_version_supports_client_flags("tmux 4.0"));
        assert!(!tmux_version_supports_client_flags("tmux 3.1c"));
        assert!(!tmux_version_supports_client_flags("tmux 2.9"));
        assert!(!tmux_version_supports_client_flags("tmux master"));
    }

    #[test]
    fn session_probe_classifies_command_outcomes() {
        assert_eq!(
            classify_cli_tmux_session_probe(true, ""),
            CliTmuxSessionProbe::Present
        );
        assert_eq!(
            classify_cli_tmux_session_probe(false, "can't find session: foo"),
            CliTmuxSessionProbe::Absent
        );
        assert_eq!(
            classify_cli_tmux_session_probe(false, "no server running on /tmp/x"),
            CliTmuxSessionProbe::Absent
        );
        assert_eq!(
            classify_cli_tmux_session_probe(
                false,
                "error connecting to /tmp/tmux-1000/foo (No such file or directory)"
            ),
            CliTmuxSessionProbe::Absent
        );
        assert_eq!(
            classify_cli_tmux_session_probe(false, "No Such File Or Directory"),
            CliTmuxSessionProbe::Absent
        );
        assert_eq!(
            classify_cli_tmux_session_probe(
                false,
                "error connecting to /tmp/x (Permission denied)"
            ),
            CliTmuxSessionProbe::Unknown
        );
        assert_eq!(
            classify_cli_tmux_session_probe(false, ""),
            CliTmuxSessionProbe::Unknown
        );
        assert_eq!(
            classify_cli_tmux_session_probe(false, "some unrecognized message"),
            CliTmuxSessionProbe::Unknown
        );
    }

    #[tokio::test]
    async fn session_probe_reports_absent_for_never_started_scratch_socket() {
        if !tmux_available() {
            return;
        }
        let socket = format!("bc-b2-never-started-{}", Uuid::new_v4().simple());

        assert_eq!(
            probe_tmux_session_on(&socket, "definitely-absent-session").await,
            CliTmuxSessionProbe::Absent
        );
    }

    struct ScratchTmuxServer {
        socket: String,
    }

    impl ScratchTmuxServer {
        fn start_session(&self, session_name: &str) {
            let output = std::process::Command::new("tmux")
                .args(["-L", &self.socket, "new-session", "-d", "-s", session_name])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .output()
                .expect("start scratch tmux session");
            assert!(
                output.status.success(),
                "scratch tmux session failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn scratch_tmux_server() -> ScratchTmuxServer {
        static SOCKET_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
        let server = ScratchTmuxServer {
            socket: format!("bc-b2-test-{}-{seq}", std::process::id()),
        };
        // Keep the fixture server alive with an out-of-namespace session so an
        // absent target exercises tmux's definitive "can't find session"
        // response rather than a version-specific missing-socket diagnostic.
        server.start_session("scratch-fixture-sentinel");
        server
    }

    impl Drop for ScratchTmuxServer {
        fn drop(&mut self) {
            let _ = std::process::Command::new("tmux")
                .args(["-L", &self.socket, "kill-server"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn queued_resume_consumer_probe_reports_live_then_killed_pane() {
        if !tmux_available() {
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let server = ScratchTmuxServer {
            socket: format!("bc-consumer-{}", Uuid::new_v4().simple()),
        };
        let target = owned_cli_tmux_target_on(Uuid::new_v4(), &server.socket);
        let waiter = Uuid::new_v4();
        let marker = format!(".waiter-{waiter}");
        let pane = std::process::Command::new("tmux")
            .args([
                "-L",
                &target.socket,
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-P",
                "-F",
                "#{pane_id} #{pane_pid}",
                "-s",
                &target.session_name,
                "/bin/sh",
                "-c",
                r#"tmux -L "$1" wait-for -S "$0"; read -r line"#,
                &marker,
                &target.socket,
            ])
            .env("HOME", scratch.path())
            .env("CLAUDE_CONFIG_DIR", scratch.path().join("claude"))
            .env("BC_DATA_DIR", scratch.path().join("data"))
            .env("DISABLE_CLI_TRANSCRIPT_INGEST", "1")
            .env("DISABLE_CLI_SESSION_REAP", "1")
            .output()
            .unwrap();
        assert!(
            pane.status.success(),
            "{}",
            String::from_utf8_lossy(&pane.stderr)
        );
        let pane_row = String::from_utf8(pane.stdout).unwrap();
        let (pane, pid) = pane_row.trim_end().split_once(' ').unwrap();
        std::fs::write(
            scratch.path().join("consumer"),
            format!("{waiter} {pane} {pid}\n"),
        )
        .unwrap();

        run_cli_tmux(&["-L", &target.socket, "wait-for", &marker])
            .await
            .unwrap();
        run_cli_tmux(&[
            "-L",
            &target.socket,
            "new-window",
            "-d",
            "-t",
            &target.session_name,
            "/bin/sh",
        ])
        .await
        .unwrap();
        assert!(
            queued_resume_consumer_alive(&target, scratch.path())
                .await
                .unwrap()
        );
        run_cli_tmux(&["-L", &target.socket, "kill-pane", "-t", pane])
            .await
            .unwrap();
        assert!(
            !queued_resume_consumer_alive(&target, scratch.path())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn locator_finds_session_and_pins_its_target_on_scratch_socket() {
        if !tmux_available() {
            return;
        }
        let server = scratch_tmux_server();
        let workspace_id = Uuid::new_v4();
        assert!(
            !locate_cli_tmux_session_on(workspace_id, &server.socket)
                .await
                .expect("an empty scratch probe should be definitive")
        );
        assert!(!cli_tmux_session_exists_on(workspace_id, &server.socket).await);

        server.start_session(&cli_tmux_session_name(workspace_id));

        assert!(
            locate_cli_tmux_session_on(workspace_id, &server.socket)
                .await
                .expect("scratch probe should be definitive")
        );
        assert!(cli_tmux_session_exists_on(workspace_id, &server.socket).await);
        let target = owned_cli_tmux_target_on(workspace_id, &server.socket);
        assert_eq!(target.socket, server.socket);
        assert_eq!(target.session_name, cli_tmux_session_name(workspace_id));
        assert!(cli_tmux_target_exists(&target).await);
    }

    #[tokio::test]
    async fn unknown_probe_makes_create_fail_without_starting_a_scratch_session() {
        if !tmux_available() {
            return;
        }
        let server = scratch_tmux_server();
        let workspace_id = Uuid::new_v4();
        let command = PtyCommand::TmuxCli {
            workspace_id,
            attach_only: false,
            resume_session_id: None,
            claude_resume: None,
            busy_wait_for_resume: false,
            initial_prompt: None,
            deferred_prompt_pending: false,
            connect_hidden: false,
            spec: claude_spec(&[]),
        };
        let working_dir = tempfile::tempdir().expect("scratch working directory");

        let error = PtyService::new()
            .create_session_with_probe_result(
                working_dir.path().to_path_buf(),
                80,
                24,
                command,
                server.socket.clone(),
                Some(Err(PtyError::CliTmuxStateUnknown(workspace_id))),
            )
            .await
            .expect_err("unknown state must fail before spawning tmux");

        assert!(matches!(error, PtyError::CliTmuxStateUnknown(id) if id == workspace_id));
        assert_eq!(
            probe_tmux_session_on(&server.socket, &cli_tmux_session_name(workspace_id)).await,
            CliTmuxSessionProbe::Absent
        );
    }

    #[tokio::test]
    async fn session_list_sweeps_the_scratch_socket() {
        if !tmux_available() {
            return;
        }
        let server = scratch_tmux_server();
        let workspace_id = Uuid::new_v4();
        server.start_session(&cli_tmux_session_name(workspace_id));

        let sessions = list_cli_tmux_sessions_on(&[&server.socket])
            .await
            .expect("the scratch socket snapshot should succeed");
        assert!(sessions.iter().any(|(id, _, _)| *id == workspace_id));
    }

    #[tokio::test]
    async fn failed_socket_snapshot_aborts_reaper_round_before_any_kill() {
        if !tmux_available() {
            return;
        }
        let server = scratch_tmux_server();
        let workspace_id = Uuid::new_v4();
        let session_name = cli_tmux_session_name(workspace_id);
        server.start_session(&session_name);

        // The failed snapshot may be hiding an attached copy. Even though the
        // visible row looks reapable, the periodic round gets no candidates
        // and therefore cannot kill anything.
        let round = merge_cli_tmux_socket_snapshots([
            CliTmuxSocketSnapshot::Failed("injected query failure".to_string()),
            CliTmuxSocketSnapshot::Rows(vec![CliTmuxSessionRow {
                session_name: session_name.clone(),
                workspace_id,
                attached: false,
                idle_secs: 10_000,
            }]),
        ]);
        assert!(round.is_err(), "a partial snapshot must abort the round");

        assert_eq!(
            probe_tmux_session_on(&server.socket, &session_name).await,
            CliTmuxSessionProbe::Present
        );
    }

    /// Thresholds matching the pre-existing behaviour: attached is never
    /// reapable, so tests that predate the attached TTL keep asserting exactly
    /// what they always did.
    fn detached_only(detached_idle_secs: i64) -> ReapThresholds {
        ReapThresholds {
            detached_idle_secs,
            attached_idle_secs: None,
        }
    }

    #[test]
    fn attached_home_is_spared_unless_an_attached_threshold_is_set() {
        let day = 24 * 3600;

        // No attached threshold: attachment is an absolute veto, however stale.
        assert!(!detached_only(60).permits(true, day * 10));

        let with_attached = ReapThresholds {
            detached_idle_secs: 60,
            attached_idle_secs: Some(day),
        };
        // Attached and silent past the TTL — a forgotten browser tab.
        assert!(with_attached.permits(true, day + 1));
        // Attached and recently active — someone is really using it.
        assert!(!with_attached.permits(true, day - 1));
        // The detached threshold is unaffected by the attached one.
        assert!(with_attached.permits(false, 60));
        assert!(!with_attached.permits(false, 59));
    }

    /// The recheck runs against fresh tmux state, so an attached session that
    /// someone just came back to must survive even though the earlier listing
    /// said it was stale.
    #[tokio::test]
    async fn guarded_reaper_spares_an_attached_session_that_went_active_again() {
        if !tmux_available() {
            return;
        }
        let server = scratch_tmux_server();
        let workspace_id = Uuid::new_v4();
        let session_name = cli_tmux_session_name(workspace_id);
        server.start_session(&session_name);

        let killed = reap_cli_tmux_session_with_liveness_on(
            workspace_id,
            ReapThresholds {
                detached_idle_secs: 60,
                attached_idle_secs: Some(24 * 3600),
            },
            &server.socket,
            CliTmuxHomeLiveness::Present {
                attached: true,
                idle_secs: 5,
            },
        )
        .await;

        assert_eq!(killed, 0);
        assert_eq!(
            probe_tmux_session_on(&server.socket, &session_name).await,
            CliTmuxSessionProbe::Present
        );
    }

    #[tokio::test]
    async fn guarded_reaper_kills_an_attached_session_silent_past_the_ttl() {
        if !tmux_available() {
            return;
        }
        let server = scratch_tmux_server();
        let workspace_id = Uuid::new_v4();
        let session_name = cli_tmux_session_name(workspace_id);
        server.start_session(&session_name);

        let killed = reap_cli_tmux_session_with_liveness_on(
            workspace_id,
            ReapThresholds {
                detached_idle_secs: 60,
                attached_idle_secs: Some(24 * 3600),
            },
            &server.socket,
            CliTmuxHomeLiveness::Present {
                attached: true,
                idle_secs: 24 * 3600 + 1,
            },
        )
        .await;

        assert_eq!(killed, 1);
        assert_eq!(
            probe_tmux_session_on(&server.socket, &session_name).await,
            CliTmuxSessionProbe::Absent
        );
    }

    #[tokio::test]
    async fn guarded_reaper_kills_an_idle_session_but_keeps_a_fresh_one() {
        if !tmux_available() {
            return;
        }
        let server = scratch_tmux_server();
        let workspace_id = Uuid::new_v4();
        let session_name = cli_tmux_session_name(workspace_id);
        server.start_session(&session_name);

        let fresh = CliTmuxHomeLiveness::Present {
            attached: false,
            idle_secs: 5,
        };
        let reaped = reap_cli_tmux_session_with_liveness_on(
            workspace_id,
            detached_only(60),
            &server.socket,
            fresh,
        )
        .await;
        assert_eq!(reaped, 0);
        assert_eq!(
            probe_tmux_session_on(&server.socket, &session_name).await,
            CliTmuxSessionProbe::Present
        );

        let idle = CliTmuxHomeLiveness::Present {
            attached: false,
            idle_secs: 120,
        };
        let reaped = reap_cli_tmux_session_with_liveness_on(
            workspace_id,
            detached_only(60),
            &server.socket,
            idle,
        )
        .await;
        assert_eq!(reaped, 1);
        assert_eq!(
            probe_tmux_session_on(&server.socket, &session_name).await,
            CliTmuxSessionProbe::Absent
        );
    }

    #[tokio::test]
    async fn guarded_reaper_never_kills_an_unknown_session() {
        if !tmux_available() {
            return;
        }
        let server = scratch_tmux_server();
        let workspace_id = Uuid::new_v4();
        let session_name = cli_tmux_session_name(workspace_id);
        server.start_session(&session_name);

        let killed = reap_cli_tmux_session_with_liveness_on(
            workspace_id,
            detached_only(0),
            &server.socket,
            CliTmuxHomeLiveness::Unknown,
        )
        .await;

        assert_eq!(killed, 0);
        assert_eq!(
            probe_tmux_session_on(&server.socket, &session_name).await,
            CliTmuxSessionProbe::Present
        );
    }

    #[test]
    fn double_homed_liveness_keeps_attached_and_most_recent_state() {
        let workspace_id = Uuid::new_v4();
        let mut sessions = Vec::new();
        merge_cli_tmux_session_liveness(&mut sessions, (workspace_id, false, 900));
        merge_cli_tmux_session_liveness(&mut sessions, (workspace_id, true, 30));

        assert_eq!(sessions, vec![(workspace_id, true, 30)]);
    }

    #[tokio::test]
    async fn kill_removes_session_on_scratch_socket() {
        if !tmux_available() {
            return;
        }
        let server = scratch_tmux_server();
        let workspace_id = Uuid::new_v4();
        let session_name = cli_tmux_session_name(workspace_id);
        server.start_session(&session_name);
        assert_eq!(
            probe_tmux_session_on(&server.socket, &session_name).await,
            CliTmuxSessionProbe::Present
        );

        kill_cli_tmux_sessions_on(workspace_id, &server.socket, "test_explicit_cleanup").await;

        assert_eq!(
            probe_tmux_session_on(&server.socket, &session_name).await,
            CliTmuxSessionProbe::Absent
        );
    }

    #[test]
    fn ensure_reconciles_window_size_in_both_capability_directions() {
        if !tmux_client_flags_supported() {
            return;
        }

        static SOCKET_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
        let socket = format!("bc-smallest-test-{}-{seq}", std::process::id());
        let server = ScratchTmuxServer {
            socket: socket.clone(),
        };

        let dir = tempfile::tempdir().expect("scratch tmux config dir");
        let conf = dir.path().join("old-cli-tmux.conf");
        std::fs::write(
            &conf,
            "set -s set-clipboard on\nset -g default-shell /bin/bash\n",
        )
        .expect("write old-style tmux config");
        let started = std::process::Command::new("tmux")
            .args(["-L", &socket, "-f"])
            .arg(&conf)
            .args(["new-session", "-d", "-s", "old-server"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("start scratch tmux server");
        assert!(
            started.status.success(),
            "scratch tmux server failed: {}",
            String::from_utf8_lossy(&started.stderr)
        );

        ensure_cli_tmux_server_options_on(&socket, true);

        let shown = std::process::Command::new("tmux")
            .args(["-L", &socket, "show-options", "-gv", "window-size"])
            .output()
            .expect("show scratch window-size");
        assert!(shown.status.success(), "show window-size must succeed");
        assert_eq!(String::from_utf8_lossy(&shown.stdout).trim(), "smallest");

        let shown = std::process::Command::new("tmux")
            .args(["-L", &socket, "show-options", "-gv", "default-shell"])
            .output()
            .expect("show scratch default-shell");
        assert!(shown.status.success(), "show default-shell must succeed");
        assert_eq!(String::from_utf8_lossy(&shown.stdout).trim(), "/bin/sh");

        ensure_cli_tmux_server_options_on(&socket, false);

        let shown = std::process::Command::new("tmux")
            .args(["-L", &socket, "show-options", "-gv", "window-size"])
            .output()
            .expect("show downgraded scratch window-size");
        assert!(shown.status.success(), "show window-size must succeed");
        assert_eq!(String::from_utf8_lossy(&shown.stdout).trim(), "latest");

        drop(server);
    }

    #[test]
    fn parse_cli_session_line_reads_attached_and_idle() {
        {
            let id = "bc_00000000000000000000000000000001";
            // activity 900, now 1000 -> idle 100; attached "0" -> false
            let (_, attached, idle) =
                parse_cli_session_line(&format!("{id}\t0\t900"), 1000).expect("valid line parses");
            assert!(!attached);
            assert_eq!(idle, 100);
            // attached count > 0 -> true
            let (_, attached, _) = parse_cli_session_line(&format!("{id}\t1\t900"), 1000).unwrap();
            assert!(attached);
        }
    }

    #[test]
    fn parse_cli_session_line_rejects_malformed() {
        {
            let id = "bc_00000000000000000000000000000001";
            // Empty fields — the `tmux display-message` failure mode that silently
            // disabled the reaper — must NOT parse to a bogus liveness value.
            assert!(parse_cli_session_line(&format!("{id}\t\t"), 1000).is_none());
            // Missing columns.
            assert!(parse_cli_session_line(id, 1000).is_none());
        }
        // Session names outside the namespace are ignored entirely.
        assert!(parse_cli_session_line("misc\t0\t900", 1000).is_none());
        assert!(
            parse_cli_session_line("vk_00000000000000000000000000000001\t0\t900", 1000).is_none()
        );
    }

    /// Read the master fd's `VEOF` control char, or `None` if it has no fd /
    /// `tcgetattr` fails. Test-only mirror of the read side of
    /// `disarm_master_eof`.
    #[cfg(unix)]
    fn master_veof(master: &dyn portable_pty::MasterPty) -> Option<libc::cc_t> {
        let fd = master.as_raw_fd()?;
        unsafe {
            let mut termios: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut termios) == 0 {
                Some(termios.c_cc[libc::VEOF])
            } else {
                None
            }
        }
    }

    /// Same `openpty` path as `create_session`.
    #[cfg(unix)]
    fn open_test_pty() -> portable_pty::PtyPair {
        NativePtySystem::default()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty")
    }

    /// The core of the stray-newline/EOT fix: after `disarm_master_eof`,
    /// `portable-pty`'s writer-Drop reads `VEOF == 0` and skips its `\n` +
    /// Ctrl-D injection.
    #[cfg(unix)]
    #[test]
    fn disarm_master_eof_zeroes_veof() {
        let pair = open_test_pty();

        // Guard against the helper silently no-oping: a fresh pty must have
        // VEOF armed (Ctrl-D == 4 by default) for the disarm to be meaningful.
        let before = master_veof(pair.master.as_ref()).expect("tcgetattr before");
        assert_ne!(before, 0, "a fresh pty master should have VEOF armed");

        disarm_master_eof(pair.master.as_ref());

        let after = master_veof(pair.master.as_ref()).expect("tcgetattr after");
        assert_eq!(after, 0, "VEOF must be disarmed after disarm_master_eof");
    }

    /// `Drop for PtySession` is the single teardown point every path funnels
    /// through (close_session, shutdown, creation failure, cancelled create):
    /// dropping a session must disarm VEOF on the pty device (so the writer's
    /// own Drop injects nothing) AND kill the child so the reader thread
    /// reaps it.
    #[cfg(unix)]
    #[test]
    fn pty_session_drop_disarms_veof_and_reaps_child() {
        use std::os::fd::{AsRawFd as _, BorrowedFd};

        let portable_pty::PtyPair { master, slave } = open_test_pty();

        // Independent dup of the master so the pty device (and its termios)
        // stays observable after the session — and its master fd — drops.
        let probe = {
            let raw = master.as_raw_fd().expect("master raw fd");
            let borrowed = unsafe { BorrowedFd::borrow_raw(raw) };
            borrowed.try_clone_to_owned().expect("dup master fd")
        };

        let mut cmd = CommandBuilder::new("sleep");
        cmd.arg("30");
        let child = slave.spawn_command(cmd).expect("spawn child");
        // Mirror create_session: the slave fd is not held beyond spawn, so
        // the child's exit closes the last slave and EOFs the reader.
        drop(slave);

        let child_killer = child.clone_killer();
        let child_reaped = Arc::new(AtomicBool::new(false));
        let child_reaped_reader = child_reaped.clone();
        let mut reader = master.try_clone_reader().expect("clone reader");
        let output_handle = thread::spawn(move || {
            let mut child = child;
            let mut buf = [0u8; 256];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            let _ = child.wait();
            child_reaped_reader.store(true, Ordering::Release);
        });
        let writer = master.take_writer().expect("take writer");

        let session = PtySession {
            writer: Arc::new(Mutex::new(writer)),
            master,
            child_killer,
            child_reaped: child_reaped.clone(),
            tmux_client: None,
            _output_handle: output_handle,
        };
        drop(session);

        // VEOF disarmed on the device (visible through the probe dup).
        let veof = unsafe {
            let mut termios: libc::termios = std::mem::zeroed();
            assert_eq!(
                libc::tcgetattr(probe.as_raw_fd(), &mut termios),
                0,
                "probe tcgetattr"
            );
            termios.c_cc[libc::VEOF]
        };
        assert_eq!(veof, 0, "session drop must disarm VEOF");

        // Child killed -> reader EOFs -> thread reaps. Bounded wait; the
        // `sleep 30` bounds a kill failure to a test failure, not a hang.
        for _ in 0..200 {
            if child_reaped.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            child_reaped.load(Ordering::Acquire),
            "session drop must kill the child so the reader thread reaps it"
        );
    }
}
