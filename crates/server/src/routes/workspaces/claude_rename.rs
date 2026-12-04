//! Propagate a workspace rename into the running Claude Code session, or,
//! for a Codex workspace, its Codex thread (see `codex_rename`).
//!
//! Claude Code persists a conversation title in two places it reads back:
//! a `custom-title.json` sidecar next to the transcript, and a
//! `"type":"custom-title"` record appended to the transcript itself. Writing
//! both is durable and cannot collide with anything the user has half-typed
//! in the pane. The live TUI header additionally updates when the session
//! processes the `/rename` command, so keystrokes are also injected — but
//! only when the pane demonstrably runs claude and its clients have been
//! input-idle: `send_cli_keys` types into the TUI's input box and submits,
//! so an ungated inject would append to a half-typed draft and submit it as
//! a prompt. Idleness is judged from tmux's `client_activity` (last client
//! input); if it cannot be established, the keystrokes are skipped and the
//! files carry the rename alone.
//!
//! Everything here is best-effort and runs OFF the request path: a rename
//! must succeed even when no Claude session, transcript, or tmux exists.
//!
//! Known ceiling: clearing a workspace's name (rename to empty) stores NULL
//! and skips propagation, and claude has no "untitled" record to write —
//! a previously set session title survives until the next non-empty rename.
//! ponytail: needs a claude-side "clear title" mechanism that does not
//! exist; revisit if one appears.

use std::path::{Path, PathBuf};

use db::models::{
    cli_pane_binding::{CliPaneBinding, is_codex_thread_id},
    session::Session,
};
use local_deployment::pty::{
    CliSendResult, cli_pane_agent_running_at, latest_cli_client_activity, locate_cli_tmux_target,
    now_unix_secs, send_cli_keys_to_live_agent,
};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::codex_rename::propagate_codex_rename;

/// How long the newest tmux client activity on the workspace's CLI socket must
/// be old before `/rename` keystrokes may be injected. The gate is
/// socket-scoped (list-clients has no per-pane filter), so typing in ANY
/// workspace's pane on the shared socket suppresses injection — deliberately
/// over-conservative, never fail-open. Generous on purpose: it must exceed
/// any human pause mid-thought while composing a prompt, because injecting
/// during composition is exactly the corruption this gate exists to prevent.
const RENAME_IDLE_MARGIN_SECS: i64 = 90;

/// Sidecar path claude reads the custom title from:
/// `<transcript_path minus .jsonl>/custom-title.json`.
pub fn custom_title_sidecar_path(transcript_path: &Path) -> Option<PathBuf> {
    let file_name = transcript_path.file_name()?.to_str()?;
    let stem = file_name.strip_suffix(".jsonl")?;
    let dir = transcript_path.parent()?;
    Some(dir.join(stem).join("custom-title.json"))
}

/// Whether `/rename` keystrokes may be injected: the name must survive being
/// typed into a single TUI input line as literal text, and the newest tmux
/// `client_activity` on the socket must be older than the margin. Rejects:
/// control bytes (the paste delivers them raw into the pane's pty, where an
/// Esc can end the bracketed paste and the rest reads as real keystrokes — a
/// name containing one would drive the TUI, not type into it); newlines;
/// empty names. No readable client activity means idleness could not be
/// established — fail closed, skip.
pub fn should_inject_rename_keys(
    name: &str,
    latest_client_activity: Option<i64>,
    now: i64,
) -> bool {
    // Cc covers C0 (incl. Tab/Esc/Ctrl-C/EOT), DEL, and the C1 block (incl. CSI).
    if name.chars().any(char::is_control) || name.is_empty() {
        return false;
    }
    let Some(activity) = latest_client_activity else {
        return false;
    };
    now.saturating_sub(activity) >= RENAME_IDLE_MARGIN_SECS
}

/// Entry point: spawn (never await) after a successful workspace rename.
/// Owns its own error handling; nothing here can fail the rename.
pub fn spawn_rename_propagation(pool: SqlitePool, workspace_id: Uuid, name: String) {
    tokio::spawn(async move {
        if let Err(error) = propagate_rename(&pool, workspace_id, &name).await {
            tracing::warn!(
                %workspace_id,
                error,
                "CLI session rename propagation failed (rename itself succeeded)"
            );
        }
    });
}

async fn propagate_rename(pool: &SqlitePool, workspace_id: Uuid, name: &str) -> Result<(), String> {
    let Some(session) = Session::find_for_cli(pool, workspace_id, None)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(()); // no session: nothing running to rename
    };

    if session.executor.as_deref() == Some("ANTIGRAVITY") {
        return Ok(());
    }

    // The session a CLI launch would resume (terminal.rs, cli_agent.rs);
    // none is guaranteed to exist.
    let claude_session_id = CliPaneBinding::resume_session_id(pool, session.id)
        .await
        .map_err(|e| e.to_string())?;
    let Some(claude_session_id) = claude_session_id else {
        return Ok(()); // no claude conversation bound: nothing to rename
    };
    if is_codex_thread_id(&claude_session_id) {
        return propagate_codex_rename(workspace_id, &claude_session_id, name).await;
    }

    // The sid comes from agent-reported data, so it is untrusted for path
    // construction: require a plain UUID (claude's own session ids are UUIDs)
    // before it may steer any write below.
    if !is_valid_claude_session_id(&claude_session_id) {
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    if let Err(error) = write_linux_rename_files(pool, &session, &claude_session_id, name).await {
        tracing::warn!(%workspace_id, %error, "Claude title file update failed");
    }
    #[cfg(not(target_os = "linux"))]
    {
        let Some(transcript_path) = find_transcript_path(&claude_session_id) else {
            return Ok(()); // no transcript on disk (headless-only or pruned)
        };
        if !transcript_path.is_file() {
            return Ok(()); // gone or never written: sidecar dir would be orphaned
        }

        write_sidecar(&transcript_path, &claude_session_id, name)?;
        append_transcript_record(&transcript_path, &claude_session_id, name)?;
    }

    // Keystrokes go only to a pane that is demonstrably running claude: a
    // workspace whose live agent is codex (but that has an older claude
    // transcript) would otherwise receive "/rename ..." as a prompt. The
    // target is located once and reused for the send, so a mid-delivery home
    // flip cannot redirect it.
    if let Some(target) = locate_cli_tmux_target(workspace_id).await
        && cli_pane_agent_running_at(&target, "claude").await == Some(true)
        && let Some(latest_activity) = latest_cli_client_activity(&target).await
        && should_inject_rename_keys(name, Some(latest_activity), now_unix_secs())
    {
        let command = format!("/rename {name}");
        if !send_cli_keys_to_live_agent(&target, &["claude"], &command)
            .await
            .is_some_and(CliSendResult::delivered)
        {
            tracing::debug!(
                %workspace_id,
                "Claude /rename keystrokes not delivered; files carry the rename"
            );
        }
    }
    Ok(())
}

/// The sid is agent-reported (DB-sourced) and steers every write below, so
/// only a plain UUID may pass — no separators, no traversal, no suffixes.
fn is_valid_claude_session_id(claude_session_id: &str) -> bool {
    Uuid::parse_str(claude_session_id).is_ok()
}

#[cfg(target_os = "linux")]
async fn write_linux_rename_files(
    pool: &SqlitePool,
    session: &Session,
    native_id: &str,
    name: &str,
) -> Result<(), String> {
    use db::models::workspace::Workspace;

    let Some(home) = dirs::home_dir() else {
        return Ok(());
    };
    let cwd = Workspace::find_by_id(pool, session.workspace_id)
        .await
        .map_err(|e| e.to_string())?
        .and_then(|workspace| workspace.container_ref)
        .and_then(|root| session.effective_working_dir(Path::new(&root)))
        .filter(|path| path.is_absolute());
    let override_dir = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|path| !path.is_empty());
    write_linux_title(
        &home,
        cwd.as_deref(),
        override_dir.as_deref().map(Path::new),
        native_id,
        name,
    )
}

#[cfg(target_os = "linux")]
fn write_linux_title(
    home: &Path,
    cwd: Option<&Path>,
    override_dir: Option<&Path>,
    native_id: &str,
    name: &str,
) -> Result<(), String> {
    use utils::claude_transcript_restore::{ConversationLock, RestoreError, claude_config_dir};

    if cwd.is_none() && override_dir.is_some_and(Path::is_relative) {
        return Ok(());
    }
    let cwd = cwd.unwrap_or(Path::new("/"));
    let config = claude_config_dir(home, override_dir, cwd);
    let Some(transcript) = find_linux_title_location(
        &config,
        native_id,
        #[cfg(test)]
        |_| {},
    )?
    else {
        return Ok(());
    };
    if let Err(error) = write_sidecar(&transcript, native_id, name) {
        tracing::warn!(%native_id, %error, "Claude title sidecar write skipped");
    }

    match ConversationLock::try_acquire_for_current_user(home, Some(&config), cwd, native_id) {
        Ok(lock) => {
            let append = || -> Result<(), String> {
                if let Some(file) = lock
                    .open_for_append(Some(&transcript))
                    .map_err(|e| e.to_string())?
                {
                    write_transcript_record(file, native_id, name)?;
                }
                Ok(())
            };
            if let Err(error) = append() {
                tracing::warn!(%native_id, %error, "Claude title transcript append skipped");
            }
        }
        Err(RestoreError::Busy { .. }) => {
            tracing::debug!(%native_id, "Claude title transcript lock is busy; append skipped");
        }
        Err(error) => {
            tracing::warn!(%native_id, %error, "Claude title transcript append skipped");
        }
    }
    Ok(())
}

/// Find the sidecar location even when another process owns the lock or the transcript is archived.
#[cfg(target_os = "linux")]
fn find_linux_title_location(
    config: &Path,
    native_id: &str,
    #[cfg(test)] mut after_transcript_miss: impl FnMut(&Path),
) -> Result<Option<PathBuf>, String> {
    let projects = match config.join("projects").canonicalize() {
        Ok(projects) => projects,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let mut found = None;
    for entry in std::fs::read_dir(projects)
        .map_err(|e| e.to_string())?
        .flatten()
    {
        if entry.file_name() == utils::claude_transcript_restore::LOCK_DIR
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let transcript = entry.path().join(format!("{native_id}.jsonl"));
        let is_file =
            |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|info| info.is_file());
        if !is_file(&transcript) {
            #[cfg(test)]
            after_transcript_miss(&transcript);
            // Restore publishes the transcript before removing the archive.
            if !is_file(&transcript.with_extension("jsonl.zst")) && !is_file(&transcript) {
                continue;
            }
        }
        if found.is_some() {
            return Err("conversation UUID appears in multiple project directories".into());
        }
        found = Some(transcript);
    }
    Ok(found)
}

/// Locate `<projects-dir>/<project-key>/<sid>.jsonl` for a claude session id.
/// The projects root mirrors the transcript ingest service's derivation.
#[cfg(not(target_os = "linux"))]
fn find_transcript_path(claude_session_id: &str) -> Option<PathBuf> {
    let projects_dir = dirs::home_dir()?.join(".claude").join("projects");
    // `flatten` twice: one unreadable directory entry must skip that entry,
    // not abort the scan for every workspace after it.
    let entries = std::fs::read_dir(projects_dir).ok()?;
    for entry in entries.flatten() {
        let candidate = entry.path().join(format!("{claude_session_id}.jsonl"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn write_sidecar(transcript_path: &Path, native_id: &str, name: &str) -> Result<(), String> {
    let payload = serde_json::json!({ "customTitle": name }).to_string();
    utils::claude_transcript_restore::write_title_sidecar(transcript_path, payload.as_bytes())
        .map_err(|error| format!("write sidecar for {native_id}: {error}"))
}

/// Write `{"customTitle":"<name>"}` next to the transcript, atomically
/// (temp file + rename) so a concurrent claude read never sees a torn file.
/// Overwriting is the intended operation: the sidecar holds only the title.
/// Dir and file are created 0700/0600 to match the project's private-file
/// convention (`write_private_file` in local-deployment pty).
#[cfg(not(target_os = "linux"))]
fn write_sidecar(
    transcript_path: &Path,
    claude_session_id: &str,
    name: &str,
) -> Result<(), String> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    let Some(sidecar_path) = custom_title_sidecar_path(transcript_path) else {
        return Err("transcript path has no derivable sidecar".to_string());
    };
    let dir = sidecar_path
        .parent()
        .ok_or_else(|| "sidecar path has no parent".to_string())?;
    #[cfg(unix)]
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("create sidecar dir: {e}"))?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir).map_err(|e| format!("create sidecar dir: {e}"))?;

    let payload = serde_json::json!({ "customTitle": name });
    let temp_path =
        sidecar_path.with_file_name(format!("custom-title.json.{}.tmp", Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&temp_path)
        .map_err(|e| format!("create sidecar temp for {claude_session_id}: {e}"))?;
    let result = (|| {
        #[cfg(unix)]
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("set sidecar temp mode: {e}"))?;
        file.write_all(payload.to_string().as_bytes())
            .map_err(|e| format!("write sidecar temp for {claude_session_id}: {e}"))?;
        drop(file);
        std::fs::rename(&temp_path, &sidecar_path)
            .map_err(|e| format!("rename sidecar into place for {claude_session_id}: {e}"))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

/// Append the transcript record claude re-reads to learn the new title.
/// Append-only, one line, never opened for writing elsewhere: the ingest
/// tailer classifies the `custom-title` kind as bookkeeping (ignorable).
#[cfg(not(target_os = "linux"))]
fn append_transcript_record(
    transcript_path: &Path,
    claude_session_id: &str,
    name: &str,
) -> Result<(), String> {
    let file = std::fs::OpenOptions::new()
        .append(true)
        .open(transcript_path)
        .map_err(|e| format!("open transcript for append: {e}"))?;
    write_transcript_record(file, claude_session_id, name)
}

fn write_transcript_record(
    mut file: std::fs::File,
    claude_session_id: &str,
    name: &str,
) -> Result<(), String> {
    use std::io::Write;
    let record = serde_json::json!({
        "type": "custom-title",
        "customTitle": name,
        "sessionId": claude_session_id,
    });
    writeln!(file, "{record}").map_err(|e| format!("append custom-title record: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn relative_config_rename_uses_restore_lock() {
        use utils::claude_transcript_restore::{ConversationLock, LOCK_DIR};

        let fixture = tempfile::tempdir().unwrap();
        let cwd = fixture.path().canonicalize().unwrap();
        let config = Path::new("config");
        let projects = cwd.join(config).join("projects");
        let project = projects.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let native = Uuid::new_v4().to_string();
        let transcript = project.join(format!("{native}.jsonl"));
        std::fs::write(&transcript, b"fixture\n").unwrap();
        let lock =
            ConversationLock::try_acquire_for_current_user(&cwd, Some(config), &cwd, &native)
                .unwrap();
        assert!(
            projects
                .join(LOCK_DIR)
                .join(format!("{native}.lock"))
                .is_file()
        );
        write_linux_title(&cwd, Some(&cwd), Some(config), &native, "fixture title").unwrap();
        assert_eq!(std::fs::read(&transcript).unwrap(), b"fixture\n");
        assert!(custom_title_sidecar_path(&transcript).unwrap().is_file());
        drop(lock);
        write_linux_title(&cwd, Some(&cwd), Some(config), &native, "fixture title").unwrap();
        assert!(
            std::fs::read_to_string(&transcript)
                .unwrap()
                .contains("\"type\":\"custom-title\"")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn title_lookup_rechecks_transcript_after_archive_disappears() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects/project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::set_permissions(&project, std::fs::Permissions::from_mode(0o700)).unwrap();
        let native_id = Uuid::new_v4().to_string();
        let transcript = project.join(format!("{native_id}.jsonl"));
        let archive = transcript.with_extension("jsonl.zst");
        std::fs::write(&archive, b"fixture archive").unwrap();
        let found = find_linux_title_location(dir.path(), &native_id, |candidate| {
            assert!(!candidate.exists());
            std::fs::write(candidate, b"restored transcript\n").unwrap();
            std::fs::remove_file(&archive).unwrap();
        })
        .unwrap();
        assert_eq!(found, Some(transcript.canonicalize().unwrap()));
        write_sidecar(&found.unwrap(), &native_id, "restored title").unwrap();
        assert_eq!(
            std::fs::read(custom_title_sidecar_path(&transcript).unwrap()).unwrap(),
            br#"{"customTitle":"restored title"}"#
        );
    }

    #[test]
    fn sidecar_path_derivation() {
        let transcript = Path::new("/home/u/.claude/projects/-tmp-x/abc-123/abc-123.jsonl");
        assert_eq!(
            custom_title_sidecar_path(transcript).as_deref(),
            Some(Path::new(
                "/home/u/.claude/projects/-tmp-x/abc-123/abc-123/custom-title.json"
            ))
        );
    }

    #[test]
    fn sidecar_path_rejects_non_jsonl() {
        assert_eq!(custom_title_sidecar_path(Path::new("/a/b/notes.txt")), None);
        assert_eq!(custom_title_sidecar_path(Path::new("/a")), None);
    }

    #[test]
    fn inject_requires_idle_margin() {
        let now = 1_000_000;
        let idle = now - RENAME_IDLE_MARGIN_SECS;
        assert!(should_inject_rename_keys("plan", Some(idle), now));
        assert!(!should_inject_rename_keys("plan", Some(idle + 1), now));
    }

    #[test]
    fn inject_fails_closed_without_activity() {
        assert!(!should_inject_rename_keys("plan", None, 1_000_000));
    }

    #[test]
    fn inject_rejects_multi_line_names() {
        let idle = 1_000_000 - RENAME_IDLE_MARGIN_SECS;
        assert!(!should_inject_rename_keys("a\nb", Some(idle), 1_000_000));
        assert!(!should_inject_rename_keys("a\rb", Some(idle), 1_000_000));
        assert!(!should_inject_rename_keys("", Some(idle), 1_000_000));
    }

    #[test]
    fn inject_rejects_control_bytes() {
        // The paste carries raw bytes; an Esc can end the bracketed paste and
        // the rest reads as keystrokes (Esc opens menus, Ctrl-C interrupts).
        let idle = 1_000_000 - RENAME_IDLE_MARGIN_SECS;
        for name in [
            "a\u{1b}b", // Esc
            "a\u{3}b",  // Ctrl-C
            "a\u{4}b",  // EOT
            "a\tb",     // Tab
            "a\u{7f}b", // DEL
            "a\u{9b}b", // CSI
        ] {
            assert!(
                !should_inject_rename_keys(name, Some(idle), 1_000_000),
                "{name:?}"
            );
        }
    }

    #[test]
    fn sid_must_be_a_plain_uuid() {
        assert!(is_valid_claude_session_id(
            "55be7663-103d-4f5f-bcaf-f30fc8b0249a"
        ));
        // Traversal and malformed ids must never steer a write path.
        assert!(!is_valid_claude_session_id("../../home/u/x"));
        assert!(!is_valid_claude_session_id("abc/def"));
        assert!(!is_valid_claude_session_id(""));
        assert!(!is_valid_claude_session_id(
            "55be7663-103d-4f5f-bcaf-f30fc8b0249a.jsonl"
        ));
    }

    #[test]
    fn inject_allows_tricky_single_line_names() {
        // Leading `-`, quotes, and spaces are safe: send_cli_keys stages the
        // text through a tmux buffer on stdin, never through argv.
        let idle = 1_000_000 - RENAME_IDLE_MARGIN_SECS;
        assert!(should_inject_rename_keys("--force", Some(idle), 1_000_000));
        assert!(should_inject_rename_keys(
            "my \"plan\"",
            Some(idle),
            1_000_000
        ));
        assert!(should_inject_rename_keys(
            "fix: it's broken",
            Some(idle),
            1_000_000
        ));
    }

    #[test]
    fn sidecar_write_and_transcript_append() {
        let dir = std::env::temp_dir().join(format!("bc-rename-{}", std::process::id()));
        let transcript = dir.join("sess.jsonl");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&transcript, "{\"type\":\"user\"}\n").unwrap();

        write_sidecar(&transcript, "sess", "new name").unwrap();
        let sidecar = custom_title_sidecar_path(&transcript).unwrap();
        let raw = std::fs::read_to_string(&sidecar).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["customTitle"], "new name");
        assert_eq!(raw, "{\"customTitle\":\"new name\"}");

        #[cfg(target_os = "linux")]
        {
            let file = std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            write_transcript_record(file, "sess", "new name").unwrap();
        }
        #[cfg(not(target_os = "linux"))]
        append_transcript_record(&transcript, "sess", "new name").unwrap();
        let transcript_text = std::fs::read_to_string(&transcript).unwrap();
        let lines: Vec<&str> = transcript_text.lines().collect();
        assert_eq!(lines.len(), 2);
        let record: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(record["type"], "custom-title");
        assert_eq!(record["customTitle"], "new name");
        assert_eq!(record["sessionId"], "sess");
        // The pre-existing line is untouched.
        assert_eq!(lines[0], "{\"type\":\"user\"}");

        // Private-file convention: sidecar dir 0700, sidecar file 0600. (The
        // test pre-creates the transcript's parent under the temp dir, so the
        // asserted dir is the one write_sidecar itself creates.)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sidecar_dir = sidecar.parent().unwrap();
            let dir_mode = std::fs::metadata(sidecar_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            let file_mode = std::fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sidecar_escaping_is_not_hand_rolled() {
        let dir = std::env::temp_dir().join(format!("bc-rename-esc-{}", std::process::id()));
        let transcript = dir.join("sess.jsonl");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&transcript, "").unwrap();

        write_sidecar(&transcript, "sess", "a\"b\\c\nd").unwrap();
        let raw = std::fs::read_to_string(custom_title_sidecar_path(&transcript).unwrap()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["customTitle"], "a\"b\\c\nd");

        std::fs::remove_dir_all(&dir).ok();
    }
}
