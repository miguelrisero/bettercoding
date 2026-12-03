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
use workspace_utils::msg_store::MsgStore;

use super::{
    AvailabilityInfo, BaseCodingAgent, ExecutorError, SpawnedChild, StandardCodingAgentExecutor,
    cli::{CliLaunchSpec, CliPromptArg, CliResume},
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
            format!("--print={prompt}"),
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
        let (program, args) = CommandParts::new(PROGRAM.into(), self.managed_args(prompt, session))
            .into_resolved()
            .await?;
        validate_launch(&program, self.model()).await?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        env.apply_to_command(&mut cmd);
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

async fn cli_output(program: &Path, arg: &str) -> Result<String, ExecutorError> {
    let output = tokio::time::timeout(
        Duration::from_secs(8),
        Command::new(program).arg(arg).kill_on_drop(true).output(),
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

async fn catalog(program: &Path) -> Result<Vec<ModelInfo>, ExecutorError> {
    Ok(models(&cli_output(program, "models").await?))
}

fn supported_version(version: &str) -> bool {
    let mut parts = version.trim().split('.');
    let mut number = || parts.next()?.parse::<u32>().ok();
    match (number(), number(), number()) {
        (Some(a), Some(b), Some(c)) => parts.next().is_none() && (a, b, c) >= (1, 5, 20),
        _ => false,
    }
}

pub async fn validate_launch(program: &Path, model: &str) -> Result<(), ExecutorError> {
    let version = cli_output(program, "--version").await?;
    // These releases fail on an unknown conversation rather than opening a new one.
    if !supported_version(&version) {
        return Err(ExecutorError::Io(std::io::Error::other(
            "Antigravity CLI 1.5.20 or newer is required to resume safely",
        )));
    }
    if !catalog(program)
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
                .with_prompt_arg(CliPromptArg::Flag("--prompt-interactive".into())),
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
        let index = EntryIndexProvider::start_from(&store);
        let stderr = normalize_stderr_logs(store.clone(), index.clone());
        let stdout = tokio::spawn(async move {
            let mut lines = store.stdout_lines_stream();
            while let Some(Ok(line)) = lines.next().await {
                match serde_json::from_str::<Event>(&line) {
                    Ok(Event::Init { conversation_id }) => {
                        store.push_session_id(conversation_id.to_string())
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
        _: Option<&Path>,
        _: Option<&Path>,
    ) -> Result<BoxStream<'static, json_patch::Patch>, ExecutorError> {
        let model = self.model().to_string();
        Ok(Box::pin(futures::stream::once(async move {
            let available = async {
                let (program, _) = CommandParts::new(PROGRAM.into(), vec![])
                    .into_resolved()
                    .await?;
                catalog(&program).await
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
