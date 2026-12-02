use async_trait::async_trait;
use db::models::cli_pane_binding::CliPaneBinding;
use services::services::cli_collab::{
    CliPasteTransport, GuardedPane, INTERRUPTED_RESUME_REASON, QueuedResumeState,
};
use uuid::Uuid;

use crate::pty;

#[derive(Clone)]
pub struct LocalCliPasteTransport(pub(crate) pty::PtyService);

#[async_trait]
impl CliPasteTransport for LocalCliPasteTransport {
    async fn paste_and_submit(
        &self,
        workspace_id: Uuid,
        program: &str,
        native_id: Option<&str>,
        guarded_pane: Option<&str>,
        text: &str,
    ) -> bool {
        // Close the lease-to-paste TOCTOU window with a fresh pane-subtree
        // check under the send lock, immediately before the irreversible
        // keystroke injection. Only the agent the lease was derived for may
        // receive the text, and the send path picks that agent's delivery
        // (Claude's chunked paste stream, Codex's single bracketed paste).
        if !pty::CLI_AGENT_PROGRAMS.contains(&program) {
            return false;
        }
        let Some(target) = pty::locate_cli_tmux_target(workspace_id).await else {
            return false;
        };
        pty::send_collaboration_keys(&target, &self.0, program, native_id, guarded_pane, text).await
    }

    async fn guarded_pane(
        &self,
        workspace_id: Uuid,
        native_id: Option<&str>,
    ) -> Option<GuardedPane> {
        let target = pty::locate_cli_tmux_target(workspace_id).await?;
        Some(
            match pty::workspace_claude_resume(&target, native_id, &self.0).await? {
                pty::ClaudePaneResume::Unguarded => GuardedPane::Unguarded,
                pty::ClaudePaneResume::Pending => GuardedPane::Blocked,
                pty::ClaudePaneResume::EarlierBuild => GuardedPane::EarlierBuild,
                pty::ClaudePaneResume::Confirmed => {
                    pty::confirmed_claude_pane(&target, native_id?, &self.0)
                        .await
                        .map_or(GuardedPane::Blocked, GuardedPane::Confirmed)
                }
            },
        )
    }

    async fn resume_waiter_ready(&self, workspace_id: Uuid) -> anyhow::Result<bool> {
        // An unreadable tmux session cannot prove that no waiter exists.
        let target = pty::locate_cli_tmux_target(workspace_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("could not read the CLI tmux session"))?;
        Ok(pty::ready_resume_waiter(&target).await?.is_some())
    }

    async fn pane_alive(&self, workspace_id: Uuid) -> anyhow::Result<bool> {
        Ok(pty::cli_tmux_session_exists_checked(workspace_id).await?)
    }

    async fn agent_running(&self, workspace_id: Uuid) -> Option<bool> {
        let target = pty::locate_cli_tmux_target(workspace_id).await?;
        pty::cli_pane_agent_program_at(&target, pty::CLI_AGENT_PROGRAMS)
            .await
            .map(|program| program.is_some())
    }

    async fn signal_resume_ready(
        &self,
        workspace_id: Uuid,
        sid: &str,
        attempt: Uuid,
    ) -> anyhow::Result<()> {
        let target = pty::locate_cli_tmux_target(workspace_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("CLI pane disappeared"))?;
        let waiter = pty::ready_resume_waiter(&target)
            .await?
            .ok_or_else(|| anyhow::anyhow!("CLI resume waiter disappeared"))?;
        Ok(pty::write_cli_resume_ready_file(
            workspace_id,
            sid,
            attempt,
            waiter,
        )?)
    }

    async fn resume_state(
        &self,
        binding: &CliPaneBinding,
    ) -> anyhow::Result<Option<QueuedResumeState>> {
        let path = pty::cli_resume_ready_file_path(binding.workspace_id);
        let directory = pty::queued_resume_directory(&path, binding.id);
        let blocked = directory.join("blocked");
        match std::fs::read_to_string(&blocked) {
            Ok(reason) => {
                return Ok(Some(if reason.trim_end() == INTERRUPTED_RESUME_REASON {
                    QueuedResumeState::Interrupted
                } else {
                    QueuedResumeState::Blocked
                }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(if directory.join("confirmed").try_exists()? {
            Some(QueuedResumeState::Confirmed)
        } else if directory.join("expired").try_exists()? {
            Some(QueuedResumeState::Expired)
        } else if directory.join("gate").try_exists()? {
            let expired = directory
                .join("gate")
                .metadata()?
                .modified()?
                .elapsed()
                .is_ok_and(|age| age.as_secs() > pty::RESUME_READY_TTL_SECS);
            let consumed = directory.join("consumed").try_exists()?;
            #[cfg(target_os = "linux")]
            if consumed {
                let interrupted = if directory.join("consumer").try_exists()? {
                    let target = pty::locate_cli_tmux_target(binding.workspace_id)
                        .await
                        .ok_or_else(|| {
                            anyhow::anyhow!("could not locate the CLI resume consumer")
                        })?;
                    !pty::queued_resume_consumer_alive(&target, &directory).await?
                } else {
                    // Older consumed signals have no identity receipt.
                    expired
                };
                if interrupted && !directory.join("confirmed").try_exists()? {
                    use std::io::Write;
                    match std::fs::File::create_new(&blocked) {
                        Ok(mut file) => {
                            writeln!(file, "{INTERRUPTED_RESUME_REASON}")?;
                            return Ok(Some(QueuedResumeState::Interrupted));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                            return Ok(Some(QueuedResumeState::Blocked));
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            if expired && !consumed {
                // The pane also checks the signal timestamp before consuming it.
                std::fs::File::create(directory.join("expired"))?;
                return Ok(Some(QueuedResumeState::Expired));
            }
            Some(QueuedResumeState::Pending)
        } else {
            None
        })
    }
}
