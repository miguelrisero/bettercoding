use anyhow::Error;
use executors::{executors::BaseCodingAgent, profile::ExecutorProfileId};
use serde::{Deserialize, Serialize};
use ts_rs::TS;
pub use v7::{
    EditorConfig, EditorType, GitHubConfig, NotificationConfig, ShowcaseState, SoundFile,
    ThemeMode, UiLanguage,
};

use crate::services::config::versions::v7;

fn default_git_branch_prefix() -> String {
    "bc".to_string()
}

fn default_pr_auto_description_enabled() -> bool {
    true
}

fn default_commit_reminder_enabled() -> bool {
    true
}

fn default_relay_enabled() -> bool {
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, TS, PartialEq, Eq)]
pub enum SendMessageShortcut {
    #[default]
    ModifierEnter,
    Enter,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
pub struct Config {
    pub config_version: String,
    pub theme: ThemeMode,
    #[serde(deserialize_with = "executors::profile::deserialize_or_default")]
    pub executor_profile: ExecutorProfileId,
    pub disclaimer_acknowledged: bool,
    pub onboarding_acknowledged: bool,
    #[serde(default)]
    pub remote_onboarding_acknowledged: bool,
    pub notifications: NotificationConfig,
    pub editor: EditorConfig,
    pub github: GitHubConfig,
    pub analytics_enabled: bool,
    pub workspace_dir: Option<String>,
    #[serde(default)]
    pub language: UiLanguage,
    #[serde(default = "default_git_branch_prefix")]
    pub git_branch_prefix: String,
    #[serde(default)]
    pub showcases: ShowcaseState,
    #[serde(default = "default_pr_auto_description_enabled")]
    pub pr_auto_description_enabled: bool,
    #[serde(default)]
    pub pr_auto_description_prompt: Option<String>,
    #[serde(default = "default_commit_reminder_enabled")]
    pub commit_reminder_enabled: bool,
    #[serde(default)]
    pub commit_reminder_prompt: Option<String>,
    #[serde(default)]
    pub send_message_shortcut: SendMessageShortcut,
    #[serde(default = "default_relay_enabled")]
    pub relay_enabled: bool,
    #[serde(default)]
    pub host_nickname: Option<String>,
    /// Whether a workspace is automatically archived once its work is merged
    /// (PR merged or a direct local merge). Defaults to false so merged
    /// workspaces stay in the active list unless the user opts in.
    #[serde(default)]
    pub auto_archive_on_merge: bool,
}

impl Config {
    fn from_v7_config(old_config: v7::Config) -> Self {
        // Convert Option<bool> to bool: None or Some(true) become true, Some(false) stays false
        let analytics_enabled = old_config.analytics_enabled.unwrap_or(true);

        Self {
            config_version: "v8".to_string(),
            theme: old_config.theme,
            executor_profile: old_config.executor_profile,
            disclaimer_acknowledged: old_config.disclaimer_acknowledged,
            onboarding_acknowledged: old_config.onboarding_acknowledged,
            remote_onboarding_acknowledged: false,
            notifications: old_config.notifications,
            editor: old_config.editor,
            github: old_config.github,
            analytics_enabled,
            workspace_dir: old_config.workspace_dir,
            language: old_config.language,
            git_branch_prefix: old_config.git_branch_prefix,
            showcases: old_config.showcases,
            pr_auto_description_enabled: true,
            pr_auto_description_prompt: None,
            commit_reminder_enabled: true,
            commit_reminder_prompt: None,
            send_message_shortcut: SendMessageShortcut::default(),
            relay_enabled: true,
            host_nickname: None,
            auto_archive_on_merge: false,
        }
    }

    pub fn from_previous_version(raw_config: &str) -> Result<Self, Error> {
        let old_config = v7::Config::from(raw_config.to_string());
        Ok(Self::from_v7_config(old_config))
    }
}

impl From<String> for Config {
    fn from(raw_config: String) -> Self {
        if let Ok(config) = serde_json::from_str::<Config>(&raw_config)
            && config.config_version == "v8"
        {
            return config;
        }

        match Self::from_previous_version(&raw_config) {
            Ok(config) => {
                tracing::info!("Config upgraded to v8");
                config
            }
            Err(e) => {
                tracing::warn!("Config migration failed: {}, using default", e);
                Self::default()
            }
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            config_version: "v8".to_string(),
            theme: ThemeMode::System,
            executor_profile: ExecutorProfileId::new(BaseCodingAgent::ClaudeCode),
            disclaimer_acknowledged: false,
            onboarding_acknowledged: false,
            remote_onboarding_acknowledged: false,
            notifications: NotificationConfig::default(),
            editor: EditorConfig::default(),
            github: GitHubConfig::default(),
            analytics_enabled: true,
            workspace_dir: None,
            language: UiLanguage::default(),
            git_branch_prefix: default_git_branch_prefix(),
            showcases: ShowcaseState::default(),
            pr_auto_description_enabled: true,
            pr_auto_description_prompt: None,
            commit_reminder_enabled: true,
            commit_reminder_prompt: None,
            send_message_shortcut: SendMessageShortcut::default(),
            relay_enabled: true,
            host_nickname: None,
            auto_archive_on_merge: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_disables_auto_archive_on_merge() {
        assert!(!Config::default().auto_archive_on_merge);
    }

    #[test]
    fn existing_v8_config_without_field_defaults_to_false() {
        // Simulate a config.json written before the field existed: serialize a
        // default config, strip the key, and ensure it still loads as v8 with
        // the field defaulting to false (no migration reset).
        let mut value = serde_json::to_value(Config::default()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("auto_archive_on_merge");
        let raw = serde_json::to_string(&value).unwrap();

        let config = Config::from(raw);

        assert_eq!(config.config_version, "v8");
        assert!(!config.auto_archive_on_merge);
    }

    #[test]
    fn legacy_release_notes_fields_do_not_survive_config_load() {
        let v7 = serde_json::to_value(v7::Config {
            git_branch_prefix: "keep-v7".to_string(),
            ..v7::Config::default()
        })
        .unwrap();
        let v8 = serde_json::to_value(Config {
            git_branch_prefix: "keep-v8".to_string(),
            remote_onboarding_acknowledged: true,
            ..Config::default()
        })
        .unwrap();

        for (mut value, prefix, remote_onboarding) in
            [(v7, "keep-v7", false), (v8, "keep-v8", true)]
        {
            value["last_app_version"] = serde_json::json!("0.1.43");
            value["show_release_notes"] = serde_json::json!(true);
            value["disclaimer_acknowledged"] = serde_json::json!(true);
            value["onboarding_acknowledged"] = serde_json::json!(true);
            value["analytics_enabled"] = serde_json::json!(false);

            let config = Config::from(value.to_string());

            assert_eq!(config.config_version, "v8");
            assert_eq!(config.git_branch_prefix, prefix);
            assert!(config.disclaimer_acknowledged);
            assert!(config.onboarding_acknowledged);
            assert_eq!(config.remote_onboarding_acknowledged, remote_onboarding);
            assert!(!config.analytics_enabled);

            let saved = serde_json::to_value(config).unwrap();
            assert_eq!(saved.get("show_release_notes"), None);
            assert_eq!(saved.get("last_app_version"), None);
        }
    }

    #[test]
    fn config_naming_a_removed_agent_keeps_other_settings() {
        let mut value = serde_json::to_value(Config {
            git_branch_prefix: "keep".to_string(),
            ..Config::default()
        })
        .unwrap();
        value["executor_profile"] = serde_json::json!({ "executor": "GEMINI", "variant": "FLASH" });

        let config = Config::from(serde_json::to_string(&value).unwrap());

        assert_eq!(config.git_branch_prefix, "keep");
        assert_eq!(
            config.executor_profile,
            ExecutorProfileId::new(BaseCodingAgent::ClaudeCode)
        );
    }
}
