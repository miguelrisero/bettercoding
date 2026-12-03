use std::path::PathBuf;

use serde::Serialize;
use thiserror::Error;

pub mod editor;
mod versions;

pub use editor::EditorOpenError;

pub const DEFAULT_PR_DESCRIPTION_PROMPT: &str = r#"Update the PR that was just created with a better title and description.
The PR number is #{pr_number} and the URL is {pr_url}.

Analyze the changes in this branch and write:
1. A concise, descriptive title that summarizes the changes
2. A detailed description that explains:
   - What changes were made
   - Why they were made (based on the task context)
   - Any important implementation details

Use the appropriate CLI tool to update the PR (gh pr edit for GitHub, az repos pr update for Azure DevOps)."#;

pub const DEFAULT_COMMIT_REMINDER_PROMPT: &str = "There are uncommitted changes. Please stage and commit them now with a descriptive commit message.";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("Validation error: {0}")]
    ValidationError(String),
}

pub type Config = versions::v8::Config;
pub type NotificationConfig = versions::v8::NotificationConfig;
pub type EditorConfig = versions::v8::EditorConfig;
pub type ThemeMode = versions::v8::ThemeMode;
pub type SoundFile = versions::v8::SoundFile;
pub type EditorType = versions::v8::EditorType;
pub type GitHubConfig = versions::v8::GitHubConfig;
pub type UiLanguage = versions::v8::UiLanguage;
pub type ShowcaseState = versions::v8::ShowcaseState;
pub type SendMessageShortcut = versions::v8::SendMessageShortcut;

/// Will always return config, trying old schemas or eventually returning default
pub async fn load_config_from_file(config_path: &PathBuf) -> Config {
    match std::fs::read_to_string(config_path) {
        Ok(raw_config) => Config::from(raw_config),
        Err(_) => {
            tracing::info!("No config file found, creating one");
            Config::default()
        }
    }
}

/// Saves the config to the given path
pub async fn save_config_to_file(
    config: &Config,
    config_path: &PathBuf,
) -> Result<(), ConfigError> {
    #[derive(Serialize)]
    struct DiskConfig<'a> {
        #[serde(flatten)]
        config: &'a Config,
        show_release_notes: bool,
    }

    // Older v8 readers require this key to load the rest of the config.
    let raw_config = serde_json::to_string_pretty(&DiskConfig {
        config,
        show_release_notes: false,
    })?;
    std::fs::write(config_path, raw_config)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saved_config_preserves_settings_for_older_v8_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = Config {
            theme: ThemeMode::Dark,
            workspace_dir: Some("/custom/workspaces".to_string()),
            onboarding_acknowledged: true,
            remote_onboarding_acknowledged: true,
            analytics_enabled: false,
            git_branch_prefix: "keep".to_string(),
            ..Config::default()
        };

        save_config_to_file(&config, &path).await.unwrap();

        let raw = std::fs::read_to_string(path).unwrap();
        let saved: Config = serde_json::from_str(&raw).unwrap();
        assert_eq!(saved.config_version, "v8");
        assert!(matches!(saved.theme, ThemeMode::Dark));
        assert_eq!(saved.workspace_dir.as_deref(), Some("/custom/workspaces"));
        assert!(saved.onboarding_acknowledged);
        assert!(saved.remote_onboarding_acknowledged);
        assert!(!saved.analytics_enabled);
        assert_eq!(saved.git_branch_prefix, "keep");

        let disk: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            disk.get("show_release_notes"),
            Some(&serde_json::Value::Bool(false))
        );
    }
}
