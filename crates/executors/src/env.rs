use std::{collections::HashMap, path::PathBuf};

use git::GitService;
use tokio::{process::Command, sync::watch};
use workspace_utils::command_ext::GroupSpawnNoWindowExt;

use crate::{command::CmdOverrides, executors::ExecutorError};

/// Repository context for executor operations
#[derive(Debug, Clone, Default)]
pub struct RepoContext {
    pub workspace_root: PathBuf,
    /// Names of repositories in the workspace (subdirectory names)
    pub repo_names: Vec<String>,
}

impl RepoContext {
    pub fn new(workspace_root: PathBuf, repo_names: Vec<String>) -> Self {
        Self {
            workspace_root,
            repo_names,
        }
    }

    pub fn repo_paths(&self) -> Vec<PathBuf> {
        self.repo_names
            .iter()
            .map(|name| self.workspace_root.join(name))
            .collect()
    }

    /// Check all repos for uncommitted changes.
    /// Returns a formatted string describing any uncommitted changes found,
    /// or an empty string if all repos are clean.
    pub async fn check_uncommitted_changes(&self) -> String {
        let repo_paths = self.repo_paths();
        if repo_paths.is_empty() {
            return String::new();
        }

        tokio::task::spawn_blocking(move || {
            let git = GitService::new();
            let mut all_status = String::new();

            for repo_path in &repo_paths {
                // Skip if not a git repository
                if !repo_path.join(".git").exists() {
                    continue;
                }

                match git.get_worktree_status(repo_path) {
                    Ok(status) if !status.entries.is_empty() => {
                        let mut status_output = String::new();
                        for entry in &status.entries {
                            status_output.push(entry.staged);
                            status_output.push(entry.unstaged);
                            status_output.push(' ');
                            status_output.push_str(&String::from_utf8_lossy(&entry.path));
                            status_output.push('\n');
                        }
                        all_status.push_str(&format!(
                            "\n{}:\n{}",
                            repo_path.display(),
                            status_output
                        ));
                    }
                    _ => {}
                }
            }

            all_status
        })
        .await
        .unwrap_or_default()
    }
}

/// Environment variables to inject into executor processes
#[derive(Debug, Clone)]
pub struct ExecutionEnv {
    pub vars: HashMap<String, String>,
    short_tmp: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    pub(crate) claude_resume_budget: Option<std::time::Duration>,
    #[cfg(target_os = "linux")]
    pub(crate) claude_inventory_hint: Option<PathBuf>,
    pub(crate) start_cancel: Option<crate::executors::CancellationToken>,
    spawn_notice: Option<(uuid::Uuid, watch::Sender<Option<uuid::Uuid>>)>,
    launch_attempted: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) stall_claude_launch: bool,
    pub repo_context: RepoContext,
    pub commit_reminder: bool,
    pub commit_reminder_prompt: String,
}

impl ExecutionEnv {
    pub fn new(
        repo_context: RepoContext,
        commit_reminder: bool,
        commit_reminder_prompt: String,
    ) -> Self {
        Self {
            vars: HashMap::new(),
            short_tmp: None,
            #[cfg(target_os = "linux")]
            claude_resume_budget: None,
            #[cfg(target_os = "linux")]
            claude_inventory_hint: None,
            start_cancel: None,
            spawn_notice: None,
            launch_attempted: None,
            #[cfg(all(test, target_os = "linux"))]
            stall_claude_launch: false,
            repo_context,
            commit_reminder,
            commit_reminder_prompt,
        }
    }

    pub(crate) fn check_start_cancel(&self) -> Result<(), crate::executors::ExecutorError> {
        if self
            .start_cancel
            .as_ref()
            .is_some_and(crate::executors::CancellationToken::is_cancelled)
        {
            return Err(crate::executors::ExecutorError::StartCancelled);
        }
        Ok(())
    }

    pub fn set_spawn_notice(&mut self, id: uuid::Uuid, notice: watch::Sender<Option<uuid::Uuid>>) {
        self.spawn_notice = Some((id, notice));
    }

    pub(crate) fn track_launch_attempt(&mut self) {
        self.launch_attempted = Some(Default::default());
    }

    pub(crate) fn startup_error(&self, error: ExecutorError) -> ExecutorError {
        if self
            .launch_attempted
            .as_ref()
            .is_some_and(|attempted| !attempted.load(std::sync::atomic::Ordering::Relaxed))
        {
            ExecutorError::FailedBeforeLaunch(Box::new(error))
        } else {
            error
        }
    }

    pub(crate) fn spawn_group(
        &self,
        command: &mut Command,
    ) -> Result<command_group::AsyncGroupChild, ExecutorError> {
        self.check_start_cancel()?;
        // A group spawn can fail after the OS creates the process.
        if let Some(attempted) = &self.launch_attempted {
            attempted.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let child = command.group_spawn_no_window()?;
        if let Some((id, notice)) = &self.spawn_notice {
            notice.send_replace(Some(*id));
        }
        Ok(child)
    }

    /// Insert an environment variable
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.vars.insert(key.into(), value.into());
    }

    /// Merge additional vars into this env. Incoming keys overwrite existing ones.
    pub fn merge(&mut self, other: &HashMap<String, String>) {
        self.vars
            .extend(other.iter().map(|(k, v)| (k.clone(), v.clone())));
    }

    /// Return a new env with overrides applied. Overrides take precedence.
    pub fn with_overrides(mut self, overrides: &HashMap<String, String>) -> Self {
        self.merge(overrides);
        self
    }

    /// Return a new env with profile env from CmdOverrides merged in.
    pub fn with_profile(self, cmd: &CmdOverrides) -> Self {
        if let Some(ref profile_env) = cmd.env {
            self.with_overrides(profile_env)
        } else {
            self
        }
    }

    /// Set the validated workspace resource independently of profile overrides.
    pub fn set_short_tmp(&mut self, path: Option<&std::path::Path>) {
        self.short_tmp = path.map(std::path::Path::to_path_buf);
    }

    /// Clear a parent Claude Code session's variables, apply ordinary
    /// variables, then enforce the workspace resource.
    pub fn apply_to_command(&self, command: &mut Command) {
        self.apply_to_command_with(command, std::env::vars_os().map(|(name, _)| name));
    }

    /// [`Self::apply_to_command`] with `inherited` standing in for the
    /// server's environment.
    fn apply_to_command_with(
        &self,
        command: &mut Command,
        inherited: impl IntoIterator<Item = std::ffi::OsString>,
    ) {
        strip_parent_claude_session_env(command, inherited);
        for (key, value) in &self.vars {
            command.env(key, value);
        }
        if let Some(path) = &self.short_tmp {
            command.env("BC_SHORT_TMP", path);
        } else {
            command.env_remove("BC_SHORT_TMP");
        }
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.vars.contains_key(key)
    }

    pub fn get(&self, key: &str) -> Option<&String> {
        self.vars.get(key)
    }
}

/// Remove the parent Claude Code session's variables (see
/// [`PARENT_CLAUDE_SESSION_ENV`]) found in `inherited`, the server's own
/// environment. Variables set on `command` afterwards still apply.
///
/// [`PARENT_CLAUDE_SESSION_ENV`]: workspace_utils::env::PARENT_CLAUDE_SESSION_ENV
pub fn strip_parent_claude_session_env(
    command: &mut Command,
    inherited: impl IntoIterator<Item = std::ffi::OsString>,
) {
    for name in workspace_utils::env::parent_claude_session_vars(inherited) {
        command.env_remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn antigravity_managed_start_cancellation_has_no_spawn_notice() {
        use crate::{
            actions::{
                ExecutorAction, ExecutorActionType, coding_agent_initial::CodingAgentInitialRequest,
            },
            approvals::NoopExecutorApprovalService,
            executors::{BaseCodingAgent, CancellationToken},
            profile::ExecutorConfig,
        };

        let mut env = ExecutionEnv::new(RepoContext::default(), false, String::new());
        let (notice, spawned) = watch::channel(None);
        env.set_spawn_notice(uuid::Uuid::new_v4(), notice);
        let action = ExecutorAction::new(
            ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                executor_config: ExecutorConfig::new(BaseCodingAgent::Antigravity),
                prompt: "fixture prompt".into(),
                working_dir: None,
            }),
            None,
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = action
            .spawn_with_budget(
                std::path::Path::new("."),
                std::sync::Arc::new(NoopExecutorApprovalService),
                &env,
                std::time::Duration::from_secs(30),
                None,
                Some(cancel),
            )
            .await;
        assert!(
            matches!(result, Err(ExecutorError::FailedBeforeLaunch(error)) if matches!(*error, ExecutorError::StartCancelled))
        );
        assert!(spawned.borrow().is_none());
    }

    #[tokio::test]
    async fn cancellation_and_timeout_preserve_only_confirmed_no_start() {
        let mut env = ExecutionEnv::new(RepoContext::default(), false, String::new());
        env.track_launch_attempt();
        let cancel = crate::executors::CancellationToken::new();
        cancel.cancel();
        env.start_cancel = Some(cancel);
        let mut command = Command::new("unused-test-program");
        let Err(error) = env.spawn_group(&mut command) else {
            panic!("cancelled spawn started");
        };
        assert!(
            matches!(env.startup_error(error), ExecutorError::FailedBeforeLaunch(error) if matches!(*error, ExecutorError::StartCancelled))
        );
        assert!(matches!(
            env.startup_error(ExecutorError::LaunchTimeout),
            ExecutorError::FailedBeforeLaunch(_)
        ));
        env.start_cancel = None;
        let mut command = Command::new("\0");
        let Err(error) = env.spawn_group(&mut command) else {
            panic!("invalid executable started");
        };
        assert!(!matches!(
            env.startup_error(error),
            ExecutorError::FailedBeforeLaunch(_)
        ));
    }

    #[test]
    fn short_tmp_export_uses_the_validated_path_after_profile_overrides() {
        let mut env = ExecutionEnv::new(RepoContext::default(), false, String::new());
        env.set_short_tmp(Some(std::path::Path::new("/fixture/private-short")));
        let profile = HashMap::from([
            ("BC_SHORT_TMP".to_string(), "/fixture/unsafe".to_string()),
            ("TMPDIR".to_string(), "/fixture/existing-temp".to_string()),
        ]);
        let mut command = Command::new("unused-test-program");
        env.with_overrides(&profile).apply_to_command(&mut command);
        let values = command.as_std().get_envs().collect::<HashMap<_, _>>();
        assert_eq!(
            values.get(std::ffi::OsStr::new("BC_SHORT_TMP")),
            Some(&Some(std::ffi::OsStr::new("/fixture/private-short")))
        );
        assert_eq!(
            values.get(std::ffi::OsStr::new("TMPDIR")),
            Some(&Some(std::ffi::OsStr::new("/fixture/existing-temp")))
        );
    }

    #[tokio::test]
    async fn spawned_agents_keep_operator_config_but_not_parent_session_state() {
        let inherited = [
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_SESSION_ID", "parent"),
            ("CLAUDE_CODE_SANDBOXED", "parent"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "token"),
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "9000"),
        ];
        // The cleared command stands in for the server: its environment is
        // exactly `inherited`, so the test reads no global state.
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "env"]).env_clear().envs(inherited);
        let mut env = ExecutionEnv::new(RepoContext::default(), false, String::new());
        env.insert("CLAUDE_CODE_SANDBOXED", "1");
        env.apply_to_command_with(
            &mut command,
            inherited.map(|(name, _)| std::ffi::OsString::from(name)),
        );

        let output = command.output().await.unwrap();
        let child_env = String::from_utf8_lossy(&output.stdout);
        for leaked in ["CLAUDECODE=", "CLAUDE_CODE_SESSION_ID=", "=parent"] {
            assert!(
                !child_env.contains(leaked),
                "{leaked} reached the agent: {child_env}"
            );
        }
        for kept in [
            "CLAUDE_CODE_OAUTH_TOKEN=token",
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS=9000",
            "CLAUDE_CODE_SANDBOXED=1",
        ] {
            assert!(child_env.contains(kept), "{kept} missing: {child_env}");
        }
    }

    #[test]
    fn unavailable_short_tmp_removes_inherited_and_profile_values() {
        let mut env = ExecutionEnv::new(RepoContext::default(), false, String::new());
        env.set_short_tmp(None);
        let profile = HashMap::from([
            ("BC_SHORT_TMP".to_string(), "/fixture/unsafe".to_string()),
            ("TMPDIR".to_string(), "/fixture/existing-temp".to_string()),
        ]);
        let mut command = Command::new("unused-test-program");
        command.env("BC_SHORT_TMP", "/fixture/inherited");
        env.with_overrides(&profile).apply_to_command(&mut command);
        let values = command.as_std().get_envs().collect::<HashMap<_, _>>();
        assert_eq!(
            values.get(std::ffi::OsStr::new("BC_SHORT_TMP")),
            Some(&None)
        );
        assert_eq!(
            values.get(std::ffi::OsStr::new("TMPDIR")),
            Some(&Some(std::ffi::OsStr::new("/fixture/existing-temp")))
        );
    }

    #[test]
    fn profile_overrides_runtime_env() {
        let mut base = ExecutionEnv::new(RepoContext::default(), false, String::new());
        base.insert("BC_PROJECT_NAME", "runtime");
        base.insert("FOO", "runtime");

        let mut profile = HashMap::new();
        profile.insert("FOO".to_string(), "profile".to_string());
        profile.insert("BAR".to_string(), "profile".to_string());

        let merged = base.with_overrides(&profile);

        assert_eq!(merged.vars.get("BC_PROJECT_NAME").unwrap(), "runtime");
        assert_eq!(merged.vars.get("FOO").unwrap(), "profile"); // overrides
        assert_eq!(merged.vars.get("BAR").unwrap(), "profile");
    }
}
