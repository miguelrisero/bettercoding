use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use futures::{StreamExt, stream::BoxStream};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use ts_rs::TS;
use uuid::Uuid;
use workspace_utils::{log_msg::LogMsg, msg_store::MsgStore};

use super::{
    AvailabilityInfo, BaseCodingAgent, ExecutorError, SpawnedChild, StandardCodingAgentExecutor,
    cli::{CliLaunchSpec, CliPromptArg, CliResume, MAX_PROMPT_ARG_BYTES, prompt_flag_fits},
};
use crate::{
    command::CommandParts,
    env::ExecutionEnv,
    executor_discovery::ExecutorDiscoveredOptions,
    logs::{
        NormalizedEntry, NormalizedEntryType,
        stderr_processor::normalize_stderr_logs,
        utils::{ConversationPatch, EntryIndexProvider, patch},
    },
    model_selector::{ModelInfo, ModelSelectorConfig, PermissionPolicy},
    profile::ExecutorConfig,
};

pub const PROGRAM: &str = "agy";
pub const UNVERIFIED_CONVERSATION: &str = "BetterCoding cannot verify the Antigravity conversation and model. Resume in agy or start a new BetterCoding session.";
const DEFAULT_MODEL: &str = "gemini-4-neon-xhigh";
const SESSION_FLAG: &str = "--conversation";
const MANAGED_PROMPT_FLAG: &str = "--print";
pub const CLI_PROMPT_FLAG: &str = "--prompt-interactive";

fn validate_flag_prompt(flag: &str, prompt: &str) -> Result<(), ExecutorError> {
    if !prompt_flag_fits(flag, prompt.len()) || prompt.contains('\0') {
        return Err(ExecutorError::InvalidPrompt(format!(
            "Shorten the Antigravity prompt to {} bytes or fewer. Remove any NUL characters.",
            MAX_PROMPT_ARG_BYTES - flag.len() - 2,
        )));
    }
    Ok(())
}

pub fn validate_prompt(prompt: &str) -> Result<(), ExecutorError> {
    validate_flag_prompt(MANAGED_PROMPT_FLAG, prompt)
}

pub fn validate_cli_prompt(prompt: &str) -> Result<(), ExecutorError> {
    validate_flag_prompt(CLI_PROMPT_FLAG, prompt.trim())
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
pub struct Antigravity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl Antigravity {
    fn model(&self) -> &str {
        self.model.as_deref().unwrap_or(DEFAULT_MODEL)
    }

    fn args(&self) -> Vec<String> {
        vec!["--model".into(), self.model().into()]
    }

    fn managed_args(&self, prompt: &str, session_id: Option<Uuid>) -> Vec<String> {
        let mut args = self.args();
        if let Some(id) = session_id {
            args.extend([SESSION_FLAG.into(), id.to_string()]);
        }
        args.extend([
            "--output-format".into(),
            "stream-json".into(),
            format!("{MANAGED_PROMPT_FLAG}={prompt}"),
        ]);
        args
    }

    async fn run(
        &self,
        cwd: &Path,
        prompt: &str,
        session: Option<Uuid>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        validate_prompt(prompt)?;
        let (program, args) = CommandParts::new(PROGRAM.into(), self.managed_args(prompt, session))
            .into_resolved()
            .await?;
        let configure = |cmd: &mut Command| env.apply_to_command(cmd);
        validate_launch(&program, self.model(), cwd, configure).await?;
        let mut cmd = agent_command(&program, cwd, configure);
        cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        env.spawn_group(&mut cmd).map(Into::into)
    }
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Init {
        conversation_id: Uuid,
    },
    Result {
        result: TurnResult,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct TurnResult {
    status: String,
    #[serde(default)]
    response: String,
}

fn models(stdout: &str) -> Vec<ModelInfo> {
    stdout
        .lines()
        .filter_map(|line| {
            let (id, name) = line.split_once('\t')?;
            let (id, name) = (id.trim(), name.trim());
            if id.is_empty() || name.is_empty() {
                return None;
            }
            Some(ModelInfo {
                id: id.into(),
                name: name.into(),
                provider_id: None,
                reasoning_options: vec![],
            })
        })
        .collect()
}

fn agent_command(program: &Path, cwd: &Path, configure: impl FnOnce(&mut Command)) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(Stdio::null());
    configure(&mut command);
    command
}

async fn cli_output(
    program: &Path,
    cwd: &Path,
    configure: impl FnOnce(&mut Command),
    arg: &str,
) -> Result<String, ExecutorError> {
    let output = tokio::time::timeout(
        Duration::from_secs(8),
        agent_command(program, cwd, configure).arg(arg).output(),
    )
    .await
    .map_err(|_| ExecutorError::Io(std::io::Error::other(format!("agy {arg} timed out"))))?
    .map_err(ExecutorError::Io)?;
    if !output.status.success() {
        return Err(ExecutorError::Io(std::io::Error::other(format!(
            "agy {arg} failed; check the CLI installation and sign-in"
        ))));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn catalog(
    program: &Path,
    cwd: &Path,
    configure: impl FnOnce(&mut Command),
) -> Result<Vec<ModelInfo>, ExecutorError> {
    Ok(models(
        &cli_output(program, cwd, configure, "models").await?,
    ))
}

fn supported_version(version: &str) -> bool {
    let mut parts = version.trim().split('.');
    let mut number = || parts.next()?.parse::<u32>().ok();
    match (number(), number(), number()) {
        (Some(a), Some(b), Some(c)) => parts.next().is_none() && (a, b, c) >= (1, 5, 20),
        _ => false,
    }
}

pub async fn validate_launch(
    program: &Path,
    model: &str,
    cwd: &Path,
    configure: impl Fn(&mut Command),
) -> Result<(), ExecutorError> {
    let version = cli_output(program, cwd, &configure, "--version").await?;
    // These releases fail on an unknown conversation rather than opening a new one.
    if !supported_version(&version) {
        return Err(ExecutorError::Io(std::io::Error::other(
            "Antigravity CLI 1.5.20 or newer is required to resume safely",
        )));
    }
    if !catalog(program, cwd, configure)
        .await?
        .iter()
        .any(|entry| entry.id == model)
    {
        return Err(ExecutorError::Io(std::io::Error::other(format!(
            "Antigravity model {model} is unavailable. Select an available model."
        ))));
    }
    Ok(())
}

#[async_trait]
impl StandardCodingAgentExecutor for Antigravity {
    fn apply_overrides(&mut self, config: &ExecutorConfig) {
        if let Some(model) = &config.model_id {
            self.model = Some(model.clone());
        }
    }

    fn interactive_cli_spec(&self, _: &Path) -> Option<CliLaunchSpec> {
        Some(
            CliLaunchSpec::new(PROGRAM, self.args())
                .with_resume(CliResume::Flag(SESSION_FLAG.into()))
                .with_prompt_arg(CliPromptArg::Flag(CLI_PROMPT_FLAG.into())),
        )
    }

    async fn spawn(
        &self,
        cwd: &Path,
        prompt: &str,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        self.run(cwd, prompt, None, env).await
    }

    async fn spawn_follow_up(
        &self,
        cwd: &Path,
        prompt: &str,
        session_id: &str,
        reset_to_message_id: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        if reset_to_message_id.is_some() {
            return Err(ExecutorError::FollowUpNotSupported(
                "Antigravity cannot rewind a conversation".into(),
            ));
        }
        let id = Uuid::parse_str(session_id).map_err(|_| {
            ExecutorError::FollowUpNotSupported("Invalid Antigravity conversation ID".into())
        })?;
        self.run(cwd, prompt, Some(id), env).await
    }

    fn normalize_logs(&self, store: Arc<MsgStore>, _: &Path) -> Vec<tokio::task::JoinHandle<()>> {
        normalize_managed_logs(store, None)
    }

    fn default_mcp_config_path(&self) -> Option<PathBuf> {
        None
    }

    fn get_availability_info(&self) -> AvailabilityInfo {
        if workspace_utils::shell::resolve_executable_path_blocking(PROGRAM).is_some() {
            AvailabilityInfo::InstallationFound
        } else {
            AvailabilityInfo::NotFound
        }
    }

    async fn discover_options(
        &self,
        workdir: Option<&Path>,
        repo_path: Option<&Path>,
    ) -> Result<BoxStream<'static, json_patch::Patch>, ExecutorError> {
        let cwd = workdir.or(repo_path).unwrap_or(Path::new(".")).to_owned();
        let model = self.model().to_string();
        Ok(Box::pin(futures::stream::once(async move {
            let available = async {
                let (program, _) = CommandParts::new(PROGRAM.into(), vec![])
                    .into_resolved()
                    .await?;
                catalog(&program, &cwd, |_| {}).await
            }
            .await
            .unwrap_or_default();
            let found = available.iter().any(|entry| entry.id == model);
            let error = if available.is_empty() {
                Some(
                    "Could not load Antigravity models. Check that agy is installed and signed in."
                        .into(),
                )
            } else if !found {
                Some(format!(
                    "Antigravity model {model} is unavailable. Select an available model."
                ))
            } else {
                None
            };
            patch::executor_discovered_options(ExecutorDiscoveredOptions {
                model_selector: ModelSelectorConfig {
                    models: available,
                    default_model: found.then_some(model),
                    permissions: vec![PermissionPolicy::Auto],
                    ..Default::default()
                },
                error,
                ..Default::default()
            })
        })))
    }

    fn get_preset_options(&self) -> ExecutorConfig {
        ExecutorConfig {
            model_id: Some(self.model().into()),
            permission_policy: Some(PermissionPolicy::Auto),
            ..ExecutorConfig::new(BaseCodingAgent::Antigravity)
        }
    }
}

pub fn normalize_managed_logs(
    store: Arc<MsgStore>,
    expected: Option<String>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let index = EntryIndexProvider::start_from(&store);
    let stderr = normalize_stderr_logs(store.clone(), index.clone());
    let stdout = tokio::spawn(async move {
        let mut lines = store.stdout_lines_stream();
        let mut saw_init = false;
        let expected_id = expected.as_deref().and_then(|id| Uuid::parse_str(id).ok());
        while let Some(Ok(line)) = lines.next().await {
            match serde_json::from_str::<Event>(&line) {
                Ok(Event::Init { conversation_id }) if !saw_init => {
                    saw_init = true;
                    if expected.is_none() || expected_id == Some(conversation_id) {
                        store.push_session_id(conversation_id.to_string());
                    } else {
                        store.push(LogMsg::Stderr("Antigravity reported a different conversation. BetterCoding could not verify this turn.".into()));
                    }
                }
                Ok(Event::Result { result }) => {
                    let (entry_type, content) = if result.status == "SUCCESS" {
                        (NormalizedEntryType::AssistantMessage, result.response)
                    } else {
                        (
                            NormalizedEntryType::ErrorMessage {
                                error_type: crate::logs::NormalizedEntryError::Other,
                            },
                            format!(
                                "Antigravity ended with status {}. {}",
                                result.status, result.response
                            ),
                        )
                    };
                    if !content.trim().is_empty() {
                        store.push_patch(ConversationPatch::add_normalized_entry(
                            index.next(),
                            NormalizedEntry {
                                timestamp: None,
                                entry_type,
                                content,
                                metadata: None,
                            },
                        ));
                    }
                }
                _ => {}
            }
        }
    });
    vec![stdout, stderr]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn followup_uses_the_selected_model_and_exact_conversation() {
        let mut executor = Antigravity::default();
        executor.apply_overrides(&ExecutorConfig {
            model_id: Some("gemini-4-carbon-high".into()),
            ..ExecutorConfig::new(BaseCodingAgent::Antigravity)
        });
        let id = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        assert_eq!(
            executor.managed_args("--continue", Some(id)),
            [
                "--model",
                "gemini-4-carbon-high",
                "--conversation",
                "11111111-1111-4111-8111-111111111111",
                "--output-format",
                "stream-json",
                "--print=--continue"
            ]
        );
    }

    #[tokio::test]
    async fn stream_records_session_and_assistant_reply() {
        let store = Arc::new(MsgStore::new());
        let tasks = Antigravity::default().normalize_logs(store.clone(), Path::new("."));
        store.push_stdout("{\"event\":\"init\",\"conversation_id\":\"11111111-1111-4111-8111-111111111111\"}\n{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"Hello\"}}\n");
        store.push_finished();
        for task in tasks {
            task.await.unwrap();
        }
        assert!(store.get_history().iter().any(|msg| matches!(msg, workspace_utils::log_msg::LogMsg::SessionId(id) if id == "11111111-1111-4111-8111-111111111111")));
        assert!(store.get_history().iter().any(|msg| matches!(msg, workspace_utils::log_msg::LogMsg::JsonPatch(p) if patch::extract_normalized_entry_from_patch(p).is_some_and(|(_, e)| e.content == "Hello"))));
    }

    #[test]
    fn antigravity_prompt_checks_bytes_and_nul() {
        for (flag, validate) in [
            (
                MANAGED_PROMPT_FLAG,
                validate_prompt as fn(&str) -> Result<(), ExecutorError>,
            ),
            (CLI_PROMPT_FLAG, validate_cli_prompt),
        ] {
            let limit = MAX_PROMPT_ARG_BYTES - flag.len() - 2;
            let prompt = "é".repeat(limit / 2) + &"x".repeat(limit % 2);
            let prompt_arg = format!("{flag}={prompt}");
            assert_eq!(prompt_arg.len() + 1, MAX_PROMPT_ARG_BYTES);
            assert!(validate(&prompt).is_ok());
            assert!(validate(&format!("{prompt}x")).is_err());
            assert!(validate("a\0b").is_err());
            let padded = format!(" {prompt}\n");
            assert_eq!(validate(&padded).is_ok(), flag == CLI_PROMPT_FLAG);
        }
    }

    #[tokio::test]
    async fn antigravity_resume_requires_the_expected_init_receipt() {
        let expected = "11111111-1111-4111-8111-111111111111";
        let other = "22222222-2222-4222-8222-222222222222";
        for (reported, verified) in [(Some(expected), true), (Some(other), false), (None, false)] {
            let store = Arc::new(MsgStore::new());
            let tasks = normalize_managed_logs(store.clone(), Some(expected.into()));
            if let Some(id) = reported {
                store.push_stdout(format!(
                    "{{\"event\":\"init\",\"conversation_id\":\"{id}\"}}\n"
                ));
            }
            store.push_finished();
            for task in tasks {
                task.await.unwrap();
            }
            assert_eq!(
                store
                    .get_history()
                    .iter()
                    .any(|msg| matches!(msg, LogMsg::SessionId(id) if id == expected)),
                verified
            );
            assert!(
                !store
                    .get_history()
                    .iter()
                    .any(|msg| matches!(msg, LogMsg::SessionId(id) if id == other))
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn antigravity_probes_use_launch_cwd_and_environment() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("fixture-marker"), "fixture-model").unwrap();
        let executable = dir.path().join("agy");
        fs::write(&executable, "#!/bin/sh\n[ -f fixture-marker ] && [ \"$BC_AGY_FIXTURE\" = fixture ] || exit 1\ncase \"$1\" in\n--version) printf '1.5.23\\n';;\nmodels) printf 'fixture-model\\tFixture\\n';;\n*) exit 1;;\nesac\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let mut env = ExecutionEnv::new(Default::default(), false, String::new());
        env.insert("BC_AGY_FIXTURE", "fixture");
        validate_launch(&executable, "fixture-model", dir.path(), |cmd| {
            env.apply_to_command(cmd)
        })
        .await
        .unwrap();
        assert!(
            validate_launch(&executable, "fixture-model", dir.path(), |cmd| {
                cmd.env_remove("BC_AGY_FIXTURE");
            })
            .await
            .is_err()
        );
    }

    #[test]
    fn only_cli_versions_with_safe_resume_are_accepted() {
        assert!(!supported_version("1.5.19"));
        assert!(supported_version("1.5.20\n"));
        assert!(supported_version("1.6.1"));
        assert!(!supported_version("unknown"));
    }

    #[test]
    fn model_catalog_keeps_provider_ids() {
        let result = models(
            "Fetching available models...\ngemini-4-neon-xhigh\tGemini 4 Neon (XHigh)\n\tinvalid\n",
        );
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "gemini-4-neon-xhigh");
        assert_eq!(result[0].name, "Gemini 4 Neon (XHigh)");
    }
}
