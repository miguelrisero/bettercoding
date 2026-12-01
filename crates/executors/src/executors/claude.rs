// SDK submodules
pub mod client;
mod model_discovery;
pub mod native;
pub mod protocol;
pub mod slash_commands;
pub mod types;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use futures::StreamExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use ts_rs::TS;
use workspace_utils::{
    approvals::{ApprovalStatus, QuestionStatus},
    diff::create_unified_diff,
    log_msg::LogMsg,
    msg_store::MsgStore,
    path::make_path_relative,
};

use self::{
    client::{AUTO_APPROVE_CALLBACK_ID, ClaudeAgentClient, STOP_GIT_CHECK_CALLBACK_ID},
    protocol::ProtocolPeer,
    types::{ControlRequestType, ControlResponseType, PermissionMode},
};
use crate::{
    approvals::ExecutorApprovalService,
    bettercoding_skill::claude_plugin_args,
    command::{
        CmdOverrides, CommandBuilder, CommandParts, validate_claude_overrides,
        with_parsed_overrides,
    },
    env::ExecutionEnv,
    executors::{
        AppendPrompt, AvailabilityInfo, BaseCodingAgent, ExecutorError, SpawnedChild,
        StandardCodingAgentExecutor,
        cli::{CliContinue, CliLaunchSpec, CliPromptArg, CliResume},
        codex::client::LogWriter,
        utils::reorder_slash_commands,
    },
    logs::{
        ActionType, AnsweredQuestion, AskUserQuestionItem, AskUserQuestionOption, FileChange,
        NormalizedEntry, NormalizedEntryError, NormalizedEntryType, TodoItem, ToolStatus,
        plain_text_processor::PlainTextLogProcessor,
        utils::{
            EntryIndexProvider,
            patch::{self, ConversationPatch},
            shell_command_parsing::CommandCategory,
        },
    },
    model_selector::PermissionPolicy,
    profile::ExecutorConfig,
    stdout_dup::allocate_stdout_pipe,
};

const SUPPRESSED_STDERR_PATTERNS: &[&str] = &[
    "[WARN] Fast mode requires the native binary",
    // The bundled Claude CLI dumps its own control-protocol internals to stderr
    // when its process is torn down while a hook or permission request is still
    // in flight (e.g. the user stops a turn, or a stop races the end-of-turn
    // Stop hook's git check). These are benign teardown races — surfacing them
    // floods the conversation with minified CLI source and a "Stream closed"
    // stack trace the user can do nothing about. Filter the recognizable lines.
    "Error in hook callback",
    "error: Stream closed",
    // Stack frames in the dump reference the bundled CLI runtime path.
    "/$bunfs/",
];

/// Whether a Claude CLI stderr line is known benign noise that should not be
/// surfaced as an error entry. Covers the verbatim [`SUPPRESSED_STDERR_PATTERNS`]
/// plus the minified source frames the CLI prints with a `"<lineno> | "` prefix
/// as part of its control-protocol teardown dump.
fn is_suppressed_stderr_line(line: &str) -> bool {
    if SUPPRESSED_STDERR_PATTERNS
        .iter()
        .any(|pattern| line.contains(pattern))
    {
        return true;
    }
    is_minified_source_frame(line) || is_js_stack_frame(line)
}

/// Recognize a minified-source frame like ``9560 | `)}`` — a leading run of
/// digits followed by `" | "`. The bundled CLI emits these when printing
/// internal source context, never as actionable output. A legitimate error
/// summary line has no such prefix and is preserved.
fn is_minified_source_frame(line: &str) -> bool {
    let trimmed = line.trim_start();
    let digits_end = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    digits_end > 0 && trimmed[digits_end..].starts_with(" | ")
}

/// Recognize a JS/bun stack frame like `at sendRequest (…cli.js:9564:133)` or
/// the fileless `at next (1:11)` that accompany the teardown dump — a trimmed
/// line that starts with `at ` and ends with `)`. The error *summary* line that
/// precedes a stack trace has no such shape, so it is still surfaced.
fn is_js_stack_frame(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("at ") && trimmed.ends_with(')')
}

/// Stateful stderr filter that drops the bundled CLI's teardown dump.
///
/// Per-line matching alone is not enough: the dump's minified frames are a
/// single enormous source line (e.g. `9564 | …`) that arrives across several
/// read chunks. The log buffer splits only on `\n`, so once we drop the matched
/// *partial* (prefix-bearing) fragment, the next chunk's continuation arrives as
/// a new line **without** the `<lineno> | ` prefix and would slip through. We
/// therefore remember when a dropped line had no trailing newline and keep
/// swallowing until the continuation's line completes.
#[derive(Default)]
struct TeardownNoiseFilter {
    /// True while the previous dropped line was an unterminated (no `\n`)
    /// suppressed line whose continuation is still to come.
    mid_suppressed_line: bool,
}

impl TeardownNoiseFilter {
    /// Drop teardown-dump lines (and their cross-chunk continuations) in place.
    fn retain(&mut self, lines: &mut Vec<String>) {
        lines.retain(|line| {
            let suppress = self.mid_suppressed_line || is_suppressed_stderr_line(line);
            if suppress {
                // An unterminated suppressed line continues in a later chunk.
                self.mid_suppressed_line = !line.ends_with('\n');
                false
            } else {
                true
            }
        });
    }
}

/// `@latest` rather than a pinned version, deliberately: a pin goes stale the
/// day it lands, and the one it replaced (2.1.154) had drifted far enough behind
/// that the CLI it selected no longer offered the models people expected.
///
/// What makes this safe to point at is that nothing downstream hardcodes the
/// CLI's capabilities any more — `model_discovery` reads the model aliases back
/// out of whichever bundle npx resolved, so the picker follows the CLI instead
/// of asserting what it should contain. The cost is that builds are no longer
/// reproducible across time and the CLI can change under a running container;
/// pin an exact version here to trade that back.
///
/// The router wrapper stays pinned: it is a third-party shim around the CLI, so
/// its blast radius on an unexpected release is different.
pub(crate) fn base_command(claude_code_router: bool) -> &'static str {
    if claude_code_router {
        "npx -y @musistudio/claude-code-router@1.0.66 code"
    } else {
        "npx -y @anthropic-ai/claude-code@latest"
    }
}

fn normalize_claude_stderr_logs(
    msg_store: Arc<MsgStore>,
    entry_index_provider: EntryIndexProvider,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stderr = msg_store.stderr_chunked_stream();

        let mut processor = PlainTextLogProcessor::builder()
            .normalized_entry_producer(|content: String| NormalizedEntry {
                timestamp: None,
                entry_type: NormalizedEntryType::ErrorMessage {
                    error_type: NormalizedEntryError::Other,
                },
                content: strip_ansi_escapes::strip_str(&content),
                metadata: None,
            })
            .time_gap(Duration::from_secs(2))
            .index_provider(entry_index_provider)
            .transform_lines(Box::new({
                let mut filter = TeardownNoiseFilter::default();
                move |lines: &mut Vec<String>| filter.retain(lines)
            }))
            .build();

        while let Some(Ok(chunk)) = stderr.next().await {
            for patch in processor.process(chunk) {
                msg_store.push_patch(patch);
            }
        }
    })
}

use derivative::Derivative;
use strum_macros::{AsRefStr, EnumString, VariantNames};

#[derive(
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    TS,
    JsonSchema,
    AsRefStr,
    EnumString,
    VariantNames,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum ClaudeEffort {
    Low,
    Medium,
    High,
    XHigh,
    Max,
    // Undocumented accepted `--effort` alias on the interactive CLI (2.1.204):
    // resolves to `xhigh` plus standing dynamic-workflow orchestration for the
    // session. Only the interactive `claude` TUI understands the alias — the
    // pinned headless CLI (2.1.154) hard-rejects unknown values, so the headless
    // path maps it to its underlying `xhigh` tier (see
    // `ClaudeEffort::headless_arg`). Plain `//` (not `///`) keeps the generated
    // JSON schema a flat string enum for the settings agent-config editor.
    Ultracode,
}

impl ClaudeEffort {
    /// Effort value to pass to the pinned headless CLI (`@2.1.154`). The
    /// `ultracode` alias does not exist there (2.1.154 hard-rejects unknown
    /// `--effort` values), and the dynamic-workflow orchestration it enables is
    /// interactive-only, so headless runs use the equivalent `xhigh` tier. Every
    /// other variant maps to the same string strum's `as_ref()` produces; only
    /// `Ultracode` is a deliberate delta (see the `headless_arg` tests).
    fn headless_arg(&self) -> &'static str {
        match self {
            ClaudeEffort::Low => "low",
            ClaudeEffort::Medium => "medium",
            ClaudeEffort::High => "high",
            ClaudeEffort::XHigh => "xhigh",
            ClaudeEffort::Max => "max",
            // 2.1.154 hard-rejects the `ultracode` alias ("argument is invalid.
            // It must be one of: low, medium, high, xhigh, max"), and its
            // dynamic-workflow orchestration is interactive-only, so headless
            // runs use the underlying xhigh tier.
            ClaudeEffort::Ultracode => "xhigh",
        }
    }
}

#[derive(Derivative, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[derivative(Debug, PartialEq)]
pub struct ClaudeCode {
    #[serde(default)]
    pub append_prompt: AppendPrompt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_router: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<ClaudeEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dangerously_skip_permissions: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_api_key: Option<bool>,
    #[serde(flatten)]
    pub cmd: CmdOverrides,

    #[serde(skip)]
    #[ts(skip)]
    #[derivative(Debug = "ignore", PartialEq = "ignore")]
    approvals_service: Option<Arc<dyn ExecutorApprovalService>>,
}

impl ClaudeCode {
    fn build_command_builder(&self) -> Result<CommandBuilder, ExecutorError> {
        let extra = validate_claude_overrides(&self.cmd)?;
        // If base_command_override is provided and claude_code_router is also set, log a warning
        if self.cmd.base_command_override.is_some() && self.claude_code_router.is_some() {
            tracing::warn!(
                "base_command_override is set, this will override the claude_code_router setting"
            );
        }

        let mut builder =
            CommandBuilder::new(base_command(self.claude_code_router.unwrap_or(false)))
                .params(["-p"])
                .extend_params(
                    claude_plugin_args(&workspace_utils::assets::asset_dir())
                        .map_err(ExecutorError::Io)?,
                );

        let plan = self.plan.unwrap_or(false);
        let approvals = self.approvals.unwrap_or(false);
        if plan && approvals {
            tracing::warn!("Both plan and approvals are enabled. Plan will take precedence.");
        }
        if plan || approvals {
            // Enable bypass at startup, otherwise we cannot change to it after exiting plan mode
            builder = builder.extend_params(["--permission-prompt-tool=stdio"]);
            builder = builder.extend_params([format!(
                "--permission-mode={}",
                PermissionMode::BypassPermissions
            )]);
        } else {
            builder = builder.extend_params(["--disallowedTools=AskUserQuestion"]);
        }
        if self.dangerously_skip_permissions.unwrap_or(false) {
            builder = builder.extend_params(["--dangerously-skip-permissions"]);
        }
        if let Some(model) = &self.model {
            let model = normalize_claude_model_id(model);
            builder = builder.extend_params(["--model", model.as_str()]);
        }
        if let Some(effort) = &self.effort {
            builder = builder.extend_params(["--effort", effort.headless_arg()]);
        }
        if let Some(agent) = &self.agent {
            builder = builder.extend_params(["--agent", agent]);
        }
        builder = builder.extend_params([
            "--verbose",
            "--output-format=stream-json",
            "--input-format=stream-json",
            "--include-partial-messages",
            "--replay-user-messages",
        ]);

        Ok(with_parsed_overrides(builder, &self.cmd, extra))
    }

    pub fn permission_mode(&self) -> PermissionMode {
        if self.plan.unwrap_or(false) {
            PermissionMode::Plan
        } else if self.approvals.unwrap_or(false) {
            PermissionMode::Default
        } else {
            PermissionMode::BypassPermissions
        }
    }

    pub fn get_hooks(&self, commit_reminder: bool) -> Option<serde_json::Value> {
        let mut hooks = serde_json::Map::new();

        if commit_reminder {
            hooks.insert(
                "Stop".to_string(),
                serde_json::json!([{
                    "hookCallbackIds": [STOP_GIT_CHECK_CALLBACK_ID]
                }]),
            );
        }

        // Add PreToolUse hooks based on plan/approvals settings
        if self.plan.unwrap_or(false) {
            hooks.insert(
                "PreToolUse".to_string(),
                serde_json::json!([
                    {
                        "matcher": "^(ExitPlanMode|AskUserQuestion)$",
                        "hookCallbackIds": ["tool_approval"],
                    },
                    {
                        "matcher": "^(?!(ExitPlanMode|AskUserQuestion)$).*",
                        "hookCallbackIds": [AUTO_APPROVE_CALLBACK_ID],
                    }
                ]),
            );
        } else if self.approvals.unwrap_or(false) {
            hooks.insert(
                "PreToolUse".to_string(),
                serde_json::json!([
                    {
                        "matcher": "^(?!(Glob|Grep|NotebookRead|Read|Task|TodoWrite)$).*",
                        "hookCallbackIds": ["tool_approval"],
                    }
                ]),
            );
        } else {
            hooks.insert(
                "PreToolUse".to_string(),
                serde_json::json!([
                    {
                        "matcher": "^AskUserQuestion$",
                        "hookCallbackIds": ["tool_approval"],
                    }
                ]),
            );
        }

        Some(serde_json::Value::Object(hooks))
    }

    fn compute_cmd_key(&self) -> String {
        serde_json::to_string(&self.cmd).unwrap_or_default()
    }
}

/// Models whose CLI accepts a reasoning `--effort` flag (Opus / Sonnet / Fable
/// families). Haiku has no effort control. Matched case-insensitively so a
/// free-text / custom id like `Claude-Fable-5` is gated the same in the UI and
/// at launch (otherwise the interactive path would silently drop `--effort`).
/// Keep in sync with `modelSupportsEffort` in
/// `packages/web-core/src/shared/lib/modelSelector.ts`.
pub(crate) fn model_supports_effort(id: &str) -> bool {
    let id = id.to_lowercase();
    id.contains("opus") || id.contains("sonnet") || id.contains("fable")
}

/// Claude model ids use hyphens in the version (e.g. `claude-opus-4-8`), but a
/// user typing a dot (`claude-opus-4.8`) yields a model the CLI rejects as
/// "model may not exist". Normalize dots to hyphens for `claude-*` ids so a
/// near-miss still launches; aliases (`opus`, `sonnet`, `haiku`) and ids without
/// a dot are returned unchanged.
pub(crate) fn normalize_claude_model_id(id: &str) -> String {
    if id.starts_with("claude-") && id.contains('.') {
        id.replace('.', "-")
    } else {
        id.to_string()
    }
}

/// BetterCoding's default model for an interactive CLI start with no explicit
/// selection. `opus` is an alias the claude CLI resolves to the latest Opus
/// (currently Opus 4.8).
pub const CLI_DEFAULT_MODEL: &str = "opus";

/// Default reasoning effort for an interactive CLI start. Max by design — the
/// initial start should run Opus at full strength.
pub const CLI_DEFAULT_EFFORT: &str = "max";

/// Extra flags for launching the INTERACTIVE `claude` TUI (CLI mode) for the
/// selected model/effort, mirroring the `--model`/`--effort` that
/// [`ClaudeCode::build_command_builder`] passes in headless mode so CLI mode
/// honors the same profile selection. An unset model falls back to Opus and an
/// unset effort to max; effort is emitted only for models that support it.
/// Values are returned as discrete argv entries — the caller shell-quotes them.
pub fn interactive_cli_args(model_id: Option<&str>, reasoning_id: Option<&str>) -> Vec<String> {
    let model = model_id
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(CLI_DEFAULT_MODEL);
    let mut args = vec!["--model".to_string(), normalize_claude_model_id(model)];
    if model_supports_effort(model) {
        let effort = reasoning_id
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .unwrap_or(CLI_DEFAULT_EFFORT);
        args.push("--effort".to_string());
        args.push(effort.to_string());
    }
    args
}

#[cfg(test)]
mod cli_launch_tests {
    use super::{
        default_discovered_options, default_effort_options, interactive_cli_args,
        models_from_aliases, normalize_claude_model_id,
    };

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn resume_stdio_failure_returns_the_spawned_child_and_lock() {
        use std::{
            os::unix::fs::{DirBuilderExt, MetadataExt},
            path::Path,
            process::Stdio,
        };

        use workspace_utils::{
            claude_transcript_restore::{ConversationLock, RestoreError},
            command_ext::GroupSpawnNoWindowExt,
        };

        let fixture =
            tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")).unwrap();
        let root = fixture.path();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join("projects"))
            .unwrap();
        let uid = std::fs::metadata(root).unwrap().uid();
        let sid = "11111111-1111-4111-8111-111111111111";
        let acquire = || ConversationLock::acquire(root, Some(root), root, sid, uid);
        let mut lock = Some(acquire().unwrap());
        let (reader, writer) = crate::stdout_dup::allocate_stdout_pipe().unwrap();
        let child = tokio::process::Command::new("/bin/true")
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .group_spawn_no_window()
            .unwrap();
        let pid = child.id().unwrap();
        let result = super::install_resume_stdio(child, (reader, writer), &mut lock);
        let Err(super::ExecutorError::ClaudeStdio { error, mut child }) = result else {
            panic!("missing stdin must return the launched child");
        };
        assert_eq!(error.to_string(), "missing Claude protocol pipe");
        assert_eq!(child.child.id(), Some(pid));
        assert!(matches!(acquire(), Err(RestoreError::Busy { .. })));
        child.child.wait().await.unwrap();
        drop(child);
        assert!(acquire().is_ok());
    }

    #[test]
    fn defaults_to_opus_at_max() {
        assert_eq!(
            interactive_cli_args(None, None),
            v(&["--model", "opus", "--effort", "max"])
        );
    }

    #[test]
    fn respects_explicit_selection() {
        assert_eq!(
            interactive_cli_args(Some("claude-opus-5-5"), Some("high")),
            v(&["--model", "claude-opus-5-5", "--effort", "high"])
        );
    }

    #[test]
    fn omits_effort_for_models_without_support() {
        assert_eq!(
            interactive_cli_args(Some("haiku"), Some("max")),
            v(&["--model", "haiku"])
        );
    }

    #[test]
    fn fable_models_carry_effort() {
        // Regression: model_supports_effort() previously excluded fable, so
        // CLI-mode launches of claude-fable-5 silently dropped --effort.
        assert_eq!(
            interactive_cli_args(Some("claude-fable-5"), Some("xhigh")),
            v(&["--model", "claude-fable-5", "--effort", "xhigh"])
        );
        assert_eq!(
            interactive_cli_args(Some("fable"), Some("ultracode")),
            v(&["--model", "fable", "--effort", "ultracode"])
        );
    }

    #[test]
    fn interactive_passes_ultracode_verbatim() {
        // The interactive CLI (2.1.204) understands the `ultracode` alias, so it
        // must be forwarded unchanged rather than mapped to xhigh.
        assert_eq!(
            interactive_cli_args(Some("opus"), Some("ultracode")),
            v(&["--model", "opus", "--effort", "ultracode"])
        );
    }

    use super::ClaudeEffort;

    #[test]
    fn ultracode_effort_round_trips() {
        let effort: ClaudeEffort = "ultracode".parse().unwrap();
        assert_eq!(effort, ClaudeEffort::Ultracode);
        assert_eq!(effort.as_ref(), "ultracode");
    }

    #[test]
    fn ultracode_maps_to_xhigh_in_headless() {
        // The pinned headless CLI (2.1.154) does not know the `ultracode` alias,
        // and its dynamic-workflow orchestration is interactive-only, so headless
        // runs fall back to the underlying xhigh tier.
        assert_eq!(ClaudeEffort::Ultracode.headless_arg(), "xhigh");
        assert_eq!(ClaudeEffort::XHigh.headless_arg(), "xhigh");
        assert_eq!(ClaudeEffort::Max.headless_arg(), "max");
    }

    #[test]
    fn headless_arg_matches_as_ref_except_ultracode() {
        // Invariant: the headless CLI receives the same value as the interactive
        // path (strum's `as_ref()`) for every tier EXCEPT `ultracode`, which the
        // pinned @2.1.154 headless CLI does not accept and so maps to `xhigh`.
        // If someone customizes a variant's serialized form (e.g. a strum
        // `serialize = "..."`), this pins that both paths keep agreeing.
        for effort in [
            ClaudeEffort::Low,
            ClaudeEffort::Medium,
            ClaudeEffort::High,
            ClaudeEffort::XHigh,
            ClaudeEffort::Max,
        ] {
            assert_eq!(
                effort.headless_arg(),
                effort.as_ref(),
                "{effort:?} must map to its interactive wire value in headless mode"
            );
        }
        // The one deliberate delta.
        assert_eq!(ClaudeEffort::Ultracode.as_ref(), "ultracode");
        assert_eq!(ClaudeEffort::Ultracode.headless_arg(), "xhigh");
    }

    #[test]
    fn effort_wire_strings_are_stable() {
        // ClaudeEffort is serialized into profiles.json and stored
        // ExecutorActions history. Renaming/reordering a variant would corrupt
        // that persisted data, so pin the exact on-the-wire string of every
        // variant. ADD-only: new variants extend this list, never mutate it.
        assert_eq!(ClaudeEffort::Low.as_ref(), "low");
        assert_eq!(ClaudeEffort::Medium.as_ref(), "medium");
        assert_eq!(ClaudeEffort::High.as_ref(), "high");
        assert_eq!(ClaudeEffort::XHigh.as_ref(), "xhigh");
        assert_eq!(ClaudeEffort::Max.as_ref(), "max");
        assert_eq!(ClaudeEffort::Ultracode.as_ref(), "ultracode");

        // The picker's effort list is derived from these VARIANTS (strum
        // VariantNames honoring serialize_all="lowercase"); pin the exact set so
        // a rename or a strum casing change can't silently corrupt the wire ids.
        use strum::VariantNames;
        assert_eq!(
            ClaudeEffort::VARIANTS,
            ["low", "medium", "high", "xhigh", "max", "ultracode"]
        );
    }

    #[test]
    fn model_supports_effort_boundary() {
        use super::model_supports_effort;
        // Effort-capable families (any id form, case-insensitive).
        assert!(model_supports_effort("opus"));
        assert!(model_supports_effort("opus[1m]"));
        assert!(model_supports_effort("sonnet"));
        assert!(model_supports_effort("claude-fable-5"));
        assert!(model_supports_effort("Claude-Fable-5")); // mirrors the TS lowercasing
        // Haiku has no effort control — keep it out.
        assert!(!model_supports_effort("haiku"));
        assert!(!model_supports_effort("claude-haiku-4-5-20251001"));
    }

    #[test]
    fn blank_values_fall_back_to_defaults() {
        assert_eq!(
            interactive_cli_args(Some(" "), Some("")),
            v(&["--model", "opus", "--effort", "max"])
        );
    }

    #[test]
    fn normalizes_dotted_claude_model_ids() {
        assert_eq!(
            normalize_claude_model_id("claude-opus-4.8"),
            "claude-opus-4-8"
        );
        assert_eq!(
            normalize_claude_model_id("claude-haiku-4.5"),
            "claude-haiku-4-5"
        );
        // aliases, already-hyphenated, [1m] variants, and non-claude ids unchanged
        assert_eq!(normalize_claude_model_id("opus"), "opus");
        assert_eq!(
            normalize_claude_model_id("claude-opus-4-8"),
            "claude-opus-4-8"
        );
        assert_eq!(normalize_claude_model_id("opus[1m]"), "opus[1m]");
    }

    #[test]
    fn interactive_cli_args_normalizes_a_dotted_model() {
        assert_eq!(
            interactive_cli_args(Some("claude-opus-4.8"), Some("max")),
            v(&["--model", "claude-opus-4-8", "--effort", "max"])
        );
    }

    use std::path::Path;

    use super::ClaudeCode;
    use crate::executors::{
        StandardCodingAgentExecutor,
        cli::{CliContinue, CliPromptArg, CliResume},
    };

    fn claude_from(json: serde_json::Value) -> ClaudeCode {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn interactive_spec_carries_model_effort_and_skips_permissions() {
        let claude =
            claude_from(serde_json::json!({ "model": "claude-opus-5-5", "effort": "high" }));
        let spec = claude.interactive_cli_spec(Path::new("/tmp")).unwrap();
        assert_eq!(spec.program, "claude");
        assert!(
            spec.base_args
                .windows(2)
                .any(|w| w == ["--model", "claude-opus-5-5"])
        );
        assert!(spec.base_args.windows(2).any(|w| w == ["--effort", "high"]));
        assert!(
            spec.base_args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions")
        );
        assert_eq!(spec.resume, CliResume::Flag("--resume".to_string()));
        assert_eq!(spec.prompt_arg, CliPromptArg::Positional);
        assert_eq!(
            spec.continue_fallback,
            CliContinue::Flag("--continue".to_string())
        );
    }

    #[test]
    fn headless_profiles_reject_selectors_in_either_override() {
        use crate::{command::CommandBuildError, executors::ExecutorError};

        for args in [
            "--resume fixture",
            "'--resume=fixture'",
            "-r fixture",
            "-r=fixture",
            "-rfixture",
            "-prfixture",
            "--continue",
            "--continue=true",
            "-c",
            "-pc",
            "--session-id 22222222-2222-4222-8222-222222222222",
            "--session-id=22222222-2222-4222-8222-222222222222",
            "--from-pr 123",
            "--from-pr=123",
            "--teleport fixture",
            "--teleport=fixture",
            "'exec claude --resume fixture'",
            "'exec claude -prfixture'",
            "'flags=--session-id=22222222-2222-4222-8222-222222222222'",
        ] {
            for profile in [
                serde_json::json!({ "base_command_override": format!("claude {args}") }),
                serde_json::json!({ "additional_params": [args] }),
            ] {
                let result = claude_from(profile).build_command_builder();
                assert!(
                    matches!(
                        result,
                        Err(ExecutorError::CommandBuild(
                            CommandBuildError::ClaudeSessionSelector(_)
                                | CommandBuildError::OpaqueClaudeCommand
                        ))
                    ),
                    "unexpected result for {args}: {result:?}",
                );
            }
        }
    }

    #[test]
    fn headless_profiles_reject_opaque_commands() {
        use crate::{command::CommandBuildError, executors::ExecutorError};

        let assert_opaque = |profile: serde_json::Value| {
            let result = claude_from(profile.clone()).build_command_builder();
            assert!(
                matches!(
                    result,
                    Err(ExecutorError::CommandBuild(
                        CommandBuildError::OpaqueClaudeCommand
                    ))
                ),
                "{profile}: {result:?}",
            );
        };
        for shell in [
            "/bin/sh",
            "bash",
            "/bin/rbash",
            "fish",
            "busybox sh",
            "env bash",
        ] {
            for args in ["", " -c 'exec claude'"] {
                assert_opaque(
                    serde_json::json!({ "base_command_override": format!("{shell}{args}") }),
                );
            }
        }
        for base in [
            "fish -lc'exec claude'",
            "busybox sh -lc 'claude'",
            "env /bin/busybox ash -lc 'claude'",
            "env -i -u sh -C /work -- PATH=/bin /bin/bash -lc 'claude'",
            "env -S 'sh -c claude'",
            "env --sp='claude --continue --add-dir' /tmp",
            "env --split='claude --continue' /tmp",
        ] {
            assert_opaque(serde_json::json!({ "base_command_override": base }));
        }
        assert_opaque(serde_json::json!({
            "base_command_override": "/bin/sh",
            "additional_params": ["-c", "'exec claude'"],
        }));
    }

    #[test]
    fn headless_profiles_accept_wrappers_and_option_values() {
        for profile in [
            serde_json::json!({
                "base_command_override": "/fixture/claude-wrapper --verbose --model '-continue-model' --append-system-prompt 'Examples: --resume and -c'",
            }),
            serde_json::json!({
                "base_command_override": "/fixture/claude-wrapper",
                "additional_params": ["--verbose", "--model=-continue-model", "--append-system-prompt", "'-c is text'", "pre-resume-continued"],
            }),
        ] {
            let result = claude_from(profile).build_command_builder();
            assert!(result.is_ok(), "{result:?}");
        }
    }

    #[test]
    fn headless_profiles_accept_attached_short_option_values() {
        for args in [
            "-n'Examples: --resume'",
            "-pn'Examples: --resume'",
            "-d'Examples: --resume'",
            "-w'Examples: --resume'",
        ] {
            for profile in [
                serde_json::json!({ "base_command_override": format!("claude {args}") }),
                serde_json::json!({ "additional_params": [args] }),
            ] {
                let result = claude_from(profile).build_command_builder();
                assert!(result.is_ok(), "{args}: {result:?}");
            }
        }
    }

    #[test]
    fn headless_profiles_accept_variadic_values_up_to_the_next_flag() {
        for flag in [
            "--add-dir",
            "--allowedTools",
            "--allowed-tools",
            "--betas",
            "--disallowedTools",
            "--disallowed-tools",
            "--file",
            "--mcp-config",
            "--tools",
        ] {
            for args in [
                format!("{flag} /work/code '/work/notes (--resume)'"),
                format!("{flag}=/work/code '/work/notes (--resume)'"),
            ] {
                let claude = claude_from(serde_json::json!({ "additional_params": [args] }));
                assert!(claude.build_command_builder().is_ok(), "{args}");
            }
            let args = format!("{flag} /work/code '/work/notes (--resume)' --continue");
            let claude = claude_from(serde_json::json!({ "additional_params": [args] }));
            assert!(matches!(
                claude.build_command_builder(),
                Err(crate::executors::ExecutorError::CommandBuild(
                    crate::command::CommandBuildError::ClaudeSessionSelector("--continue")
                ))
            ));
        }
    }

    #[test]
    fn headless_profiles_accept_shell_names_outside_the_executable_position() {
        for base in [
            "/fixture/claude-wrapper",
            "env FOO=1 claude",
            "env -u sh claude --append-system-prompt 'Explain --resume'",
            "env --unset=sh -C /work -- SHELL=/bin/sh claude --append-system-prompt 'Explain --resume'",
            "claude sh --append-system-prompt 'Explain --resume'",
        ] {
            let claude = claude_from(serde_json::json!({ "base_command_override": base }));
            assert!(claude.build_command_builder().is_ok(), "{base}");
        }
    }

    #[test]
    fn interactive_spec_keeps_resume_with_a_headless_selector_override() {
        let claude = claude_from(serde_json::json!({ "additional_params": ["--continue"] }));
        let spec = claude.interactive_cli_spec(Path::new("/tmp")).unwrap();
        assert_eq!(spec.resume, CliResume::Flag("--resume".into()));
        assert_eq!(
            spec.continue_fallback,
            CliContinue::Flag("--continue".into())
        );
    }

    #[tokio::test]
    async fn headless_entry_points_refuse_the_profile_before_spawn() {
        use crate::{
            command::CommandBuildError,
            env::{ExecutionEnv, RepoContext},
            executors::ExecutorError,
        };

        let fixture = tempfile::tempdir().unwrap();
        let cwd = fixture.path();
        let claude = claude_from(serde_json::json!({
            "base_command_override": cwd.join("unused-claude"),
            "additional_params": ["--session-id=22222222-2222-4222-8222-222222222222"],
        }));
        let env = ExecutionEnv::new(RepoContext::default(), false, String::new());
        let assert_refused = |error| {
            assert!(
                matches!(
                    error,
                    Some(ExecutorError::CommandBuild(
                        CommandBuildError::ClaudeSessionSelector("--session-id")
                    ))
                ),
                "{error:?}"
            );
        };

        // Both builders must refuse the profile before returning a launch recipe.
        assert_refused(claude.build_command_builder().err());
        assert_refused(
            claude
                .build_slash_commands_discovery_command_builder()
                .err(),
        );
        assert_refused(claude.spawn(cwd, "fixture", &env).await.err());
        assert_refused(claude.spawn_review(cwd, "fixture", None, &env).await.err());
        assert_refused(
            claude
                .spawn_follow_up(cwd, "fixture", "fixture-id", None, &env)
                .await
                .err(),
        );
        assert_refused(
            claude
                .discover_agents_and_slash_commands_initial(cwd)
                .await
                .err(),
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn corrupt_transcript_refuses_follow_up_and_review_before_launch() {
        use std::os::unix::fs::PermissionsExt;

        use crate::env::{ExecutionEnv, RepoContext};

        let fixture =
            tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")).unwrap();
        let cwd = fixture.path().canonicalize().unwrap();
        let script = cwd.join("claude");
        std::fs::write(&script, "#!/bin/sh\n: > started\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = cwd.join("profile-config");
        let project = config.join("projects/saved");
        std::fs::create_dir_all(&project).unwrap();
        for dir in [&project, &config.join("projects")] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let native = "22222222-2222-4222-8222-222222222222";
        let archive = project.join(format!("{native}.jsonl.zst"));
        std::fs::write(&archive, b"incomplete archive").unwrap();
        std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o600)).unwrap();
        let claude = claude_from(serde_json::json!({
            "base_command_override": script,
            "env": {"CLAUDE_CONFIG_DIR": "profile-config", "HOME": cwd.join("home")},
        }));
        let mut env = ExecutionEnv::new(RepoContext::default(), false, String::new());
        env.insert("CLAUDE_CONFIG_DIR", "other-config");
        for review in [false, true] {
            let result = if review {
                claude
                    .spawn_review(&cwd, "review", Some(native), &env)
                    .await
            } else {
                claude
                    .spawn_follow_up(&cwd, "follow-up", native, Some("reset-id"), &env)
                    .await
            };
            match result {
                Err(error) => assert!(
                    error
                        .to_string()
                        .contains("incomplete transcript archive pair"),
                    "{error}"
                ),
                Ok(mut spawned) => {
                    spawned.child.wait().await.unwrap();
                    panic!("Claude started with an incomplete archive");
                }
            }
        }
        assert!(!cwd.join("started").exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn env_wrapper_selects_restore_location_or_refuses_launch() {
        use std::os::unix::fs::PermissionsExt;

        use crate::{
            env::{ExecutionEnv, RepoContext},
            executors::ExecutorError,
        };

        let fixture =
            tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")).unwrap();
        let cwd = fixture.path().canonicalize().unwrap();
        let script = cwd.join("claude");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let native = "22222222-2222-4222-8222-222222222222";
        for base in ["cfg", "home/.claude", "nested/profile"] {
            let project = cwd.join(base).join("projects/saved");
            std::fs::create_dir_all(&project).unwrap();
            for dir in [&project, project.parent().unwrap()] {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let archive = project.join(format!("{native}.jsonl.zst"));
            std::fs::write(&archive, b"incomplete archive").unwrap();
            std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let env = ExecutionEnv::new(RepoContext::default(), false, String::new());
        for (prefix, expected) in [
            (
                "CLAUDE_CONFIG_DIR=ignored CLAUDE_CONFIG_DIR=cfg",
                "incomplete transcript archive pair",
            ),
            ("-u CLAUDE_CONFIG_DIR", "incomplete transcript archive pair"),
            ("-C nested", "incomplete transcript archive pair"),
            ("-i", "unsupported env option for Claude resume: -i"),
        ] {
            let claude = claude_from(serde_json::json!({
                "base_command_override": format!("/usr/bin/env {prefix} {}", script.display()),
                "env": {"HOME": cwd.join("home"), "CLAUDE_CONFIG_DIR": "profile"},
            }));
            let result = claude
                .spawn_follow_up(&cwd, "fixture", native, None, &env)
                .await;
            match result {
                Err(ExecutorError::ClaudeTranscriptRestore(reason)) => assert_eq!(reason, expected),
                Ok(mut spawned) => {
                    spawned.child.wait().await.unwrap();
                    panic!("Claude started with an unchecked env wrapper");
                }
                Err(error) => panic!("{error}"),
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn relative_config_uses_same_lock_for_restore_and_retry() {
        use workspace_utils::claude_transcript_restore::{
            ConversationLock, LOCK_DIR, RestoreError,
        };

        let root = tempfile::tempdir().unwrap();
        use super::{CommandParts, ExecutionEnv, prepare_claude_resume};

        let root = root.path().canonicalize().unwrap();
        let cwd = root.join("effective-cwd");
        let worktree = root.join("worktree");
        let config = cwd.join("config");
        std::fs::create_dir(&worktree).unwrap();
        std::fs::create_dir_all(config.join("projects")).unwrap();
        let native = "22222222-2222-4222-8222-222222222222";
        let mut env = ExecutionEnv::new(crate::env::RepoContext::default(), false, String::new());
        env.insert("CLAUDE_CONFIG_DIR", "config");
        let command = CommandParts::new("claude".into(), vec!["--resume".into(), native.into()]);
        let lock_path = config
            .join("projects")
            .join(LOCK_DIR)
            .join(format!("{native}.lock"));
        for worktree in [None, Some(worktree)] {
            let retry = worktree.is_some();
            let (lock, store) = prepare_claude_resume(&cwd, native, &env, &command, worktree)
                .await
                .unwrap();
            assert_eq!(store, retry.then(|| (config.clone(), config.clone())));
            assert!(lock.is_some());
            assert!(lock_path.is_file());
            assert!(matches!(
                ConversationLock::try_acquire_for_current_user(&root, Some(&config), &cwd, native),
                Err(RestoreError::Busy { .. })
            ));
            drop(lock);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn gated_restore_releases_before_launch() {
        claude_launch_budget_fixture(false).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stalled_claude_launch_returns_timeout() {
        claude_launch_budget_fixture(true).await;
    }

    #[cfg(target_os = "linux")]
    async fn claude_launch_budget_fixture(stall: bool) {
        use std::{
            io::{Read, Write},
            os::unix::{
                fs::{MetadataExt, PermissionsExt},
                net::UnixStream,
            },
        };

        use crate::env::{ExecutionEnv, RepoContext};

        const FIXTURE: &str = "BC_EXECUTOR_BUDGET_FIXTURE";
        let Some(cwd) = std::env::var_os(FIXTURE).map(std::path::PathBuf::from) else {
            let tmp = tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."))
                .unwrap();
            let cwd = tmp.path().canonicalize().unwrap();
            let home = cwd.join("home");
            let data = cwd.join("data");
            std::fs::create_dir(&home).unwrap();
            std::fs::create_dir(&data).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    if stall {
                        "executors::claude::cli_launch_tests::stalled_claude_launch_returns_timeout"
                    } else {
                        "executors::claude::cli_launch_tests::gated_restore_releases_before_launch"
                    },
                    "--nocapture",
                ])
                .env(FIXTURE, &cwd)
                .env("HOME", home)
                .env("BC_DATA_DIR", data)
                .env("CLAUDE_CONFIG_DIR", cwd.join("config"))
                .env(
                    "PATH",
                    std::env::join_paths(
                        std::iter::once(cwd.clone())
                            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                    )
                    .unwrap(),
                )
                .env_remove("ANTHROPIC_API_KEY")
                .env_remove("ANTHROPIC_AUTH_TOKEN")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        };
        let config = cwd.join("config");
        let project = config.join("projects/pane");
        std::fs::create_dir_all(&project).unwrap();
        for dir in [&project, project.parent().unwrap()] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let native = "22222222-2222-4222-8222-222222222222";
        let transcript = project.join(format!("{native}.jsonl"));
        let archive = transcript.with_extension("jsonl.zst");
        let record = transcript.with_extension("jsonl.zst.meta");
        std::fs::write(&archive, b"fixture transcript\n").unwrap();
        let owner = std::fs::metadata(&archive).unwrap();
        std::fs::write(&record, format!("version=1\nnative_id={native}\nsha256=a4efb28c1727da06107bee9c9eaedbe5dd7815d34263b8659b1692246b50a9ae\nbytes=19\nuid={}\ngid={}\nmode=0600\nmtime_ns=1000000000\n", owner.uid(), owner.gid())).unwrap();
        for path in [&archive, &record] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let gate = cwd.join("decoder-gate");
        if stall {
            std::fs::rename(&archive, &transcript).unwrap();
            std::fs::remove_file(&record).unwrap();
        } else {
            assert!(
                std::process::Command::new("/usr/bin/mkfifo")
                    .arg(&gate)
                    .status()
                    .unwrap()
                    .success()
            );
            let decoder = cwd.join("zstd");
            std::fs::write(&decoder, format!("#!/bin/sh\nif [ \"$2\" = -t ]; then\n  : > '{}'\n  read release < '{}'\nelse\n  exec /bin/cat\nfi\n", cwd.join("decoder-ready").display(), gate.display())).unwrap();
            std::fs::set_permissions(&decoder, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let script = cwd.join("claude");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ -f '{}' ] && : > started\n",
                transcript.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let profiles = workspace_utils::assets::profiles_path();
        assert_eq!(profiles.parent(), Some(cwd.join("data").as_path()));
        std::fs::write(
            profiles,
            serde_json::to_vec(&serde_json::json!({
                "executors": {"CLAUDE_CODE": {"FIXTURE_BUDGET": {"CLAUDE_CODE": {
                    "base_command_override": script,
                    "env": {"CLAUDE_CONFIG_DIR": config, "HOME": cwd.join("home")},
                }}}},
            }))
            .unwrap(),
        )
        .unwrap();
        let mut env = ExecutionEnv::new(RepoContext::default(), false, String::new());
        use crate::{
            actions::{
                ExecutorAction, ExecutorActionType,
                coding_agent_follow_up::CodingAgentFollowUpRequest,
            },
            approvals::NoopExecutorApprovalService,
            executors::{BaseCodingAgent, ExecutorError},
            profile::ExecutorConfig,
        };
        let action = ExecutorAction::new(
            ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
                prompt: "fixture".into(),
                session_id: native.into(),
                reset_to_message_id: None,
                executor_config: ExecutorConfig {
                    variant: Some("FIXTURE_BUDGET".into()),
                    ..ExecutorConfig::new(BaseCodingAgent::ClaudeCode)
                },
                working_dir: None,
            }),
            None,
        );
        let budget = std::time::Duration::from_millis(150);
        let approvals = std::sync::Arc::new(NoopExecutorApprovalService {});
        if stall {
            env.stall_claude_launch = true;
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                action.spawn_with_budget(&cwd, approvals, &env, budget, None, None),
            )
            .await
            .unwrap();
            assert!(matches!(result, Err(ExecutorError::LaunchTimeout)));
            assert!(!cwd.join("started").exists());
            return;
        }
        let (mut ready_r, mut ready_w) = UnixStream::pair().unwrap();
        ready_r
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let ready = cwd.join("decoder-ready");
        let open_gate = gate.clone();
        let waiter = tokio::task::spawn_blocking(move || {
            use std::os::unix::fs::OpenOptionsExt;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if ready.exists()
                    && let Ok(file) = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(nix::libc::O_NONBLOCK)
                        .open(&open_gate)
                {
                    ready_w.write_all(b"+").unwrap();
                    return file;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "decoder never reached its FIFO"
                );
                std::thread::yield_now();
            }
        });
        use crate::actions::Executable;
        let launch = action.typ().spawn(&cwd, approvals, &env);
        let release = async {
            tokio::task::spawn_blocking(move || ready_r.read_exact(&mut [0]))
                .await
                .unwrap()
                .unwrap();
            let mut writer = waiter.await.unwrap();
            assert!(!cwd.join("started").exists());
            writer.write_all(b"go\n").unwrap();
        };
        let (child, ()) = tokio::join!(launch, release);
        let mut child = child.unwrap();
        assert!(child.child.wait().await.unwrap().success());
        drop(child);
        assert!(cwd.join("started").exists());
        assert_eq!(std::fs::read(transcript).unwrap(), b"fixture transcript\n");
    }

    #[test]
    fn pinned_opus_5_5_is_offered_with_effort() {
        let models = models_from_aliases(["opus".to_string()], &default_effort_options());
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["opus", "claude-opus-5-5"]);
        assert_eq!(models[1].name, "Opus 5.5");
        assert!(!models[1].reasoning_options.is_empty());

        let deduped = models_from_aliases(["claude-opus-5-5".to_string()], &[]);
        assert_eq!(deduped.len(), 1);
    }

    #[test]
    fn fallback_picker_offers_opus_5_5_without_sonnet() {
        let ids: Vec<String> = default_discovered_options()
            .model_selector
            .models
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            ids,
            ["fable", "opus", "opus[1m]", "haiku", "claude-opus-5-5"]
        );
    }

    #[test]
    fn interactive_spec_defaults_to_opus_max() {
        let claude = claude_from(serde_json::json!({}));
        let spec = claude.interactive_cli_spec(Path::new("/tmp")).unwrap();
        assert!(spec.base_args.windows(2).any(|w| w == ["--model", "opus"]));
        assert!(spec.base_args.windows(2).any(|w| w == ["--effort", "max"]));
    }
}

/// Aliases offered when the CLI bundle cannot be read (not installed yet, an
/// `npx` cache that has not been populated, an unfamiliar bundle layout).
///
/// Deliberately a short curated list rather than the union of every alias we
/// have seen: on the degraded path it is better to under-offer than to list a
/// model the pinned CLI would reject at launch.
const FALLBACK_MODEL_ALIASES: &[&str] = &["fable", "opus", "opus[1m]", "haiku"];

/// Full model ids offered after the aliases on both the discovered and the
/// fallback path. The CLI forwards a full id to the API unchanged, so these do
/// not depend on the bundle's alias table.
const PINNED_MODEL_IDS: &[&str] = &["claude-opus-5-5"];

/// Effort tiers offered in the picker.
///
/// Derived from the `ClaudeEffort` enum (strum `VariantNames`, lowercased) so a
/// future effort tier automatically appears instead of silently missing from a
/// hand-written list. `from_names_with_default` sorts by rank, so declaration
/// order is irrelevant.
fn default_effort_options() -> Vec<crate::model_selector::ReasoningOption> {
    use strum::VariantNames;

    crate::model_selector::ReasoningOption::from_names_with_default(
        ClaudeEffort::VARIANTS.iter().copied(),
        CLI_DEFAULT_EFFORT,
    )
}

/// Build picker entries from CLI model aliases, attaching the effort tiers to
/// the models whose CLI accepts `--effort`.
fn models_from_aliases(
    aliases: impl IntoIterator<Item = String>,
    effort_options: &[crate::model_selector::ReasoningOption],
) -> Vec<crate::model_selector::ModelInfo> {
    let mut ids: Vec<String> = aliases.into_iter().collect();
    for pinned in PINNED_MODEL_IDS {
        if !ids.iter().any(|id| id == pinned) {
            ids.push(pinned.to_string());
        }
    }
    ids.into_iter()
        .map(|id| crate::model_selector::ModelInfo {
            name: model_discovery::label_for_alias(&id),
            reasoning_options: if model_supports_effort(&id) {
                effort_options.to_vec()
            } else {
                vec![]
            },
            provider_id: None,
            id,
        })
        .collect()
}

/// The model aliases the configured CLI actually accepts, or `None` to keep the
/// static fallback. Blocking file IO — callers run it off the async runtime.
fn discover_cli_models(base_command: &str) -> Option<Vec<String>> {
    let bundle = model_discovery::resolve_cli_bundle(base_command)?;
    let aliases = model_discovery::extract_model_aliases(&bundle)?;
    tracing::debug!(
        "Discovered {} Claude Code model aliases from {}",
        aliases.len(),
        bundle.display()
    );
    Some(aliases)
}

fn default_discovered_options() -> crate::executor_discovery::ExecutorDiscoveredOptions {
    use crate::{
        executor_discovery::ExecutorDiscoveredOptions, model_selector::ModelSelectorConfig,
    };
    let effort_options = default_effort_options();

    ExecutorDiscoveredOptions {
        model_selector: ModelSelectorConfig {
            providers: vec![],
            models: models_from_aliases(
                FALLBACK_MODEL_ALIASES.iter().map(|a| a.to_string()),
                &effort_options,
            ),
            default_model: Some("opus".to_string()),
            agents: vec![],
            permissions: vec![
                PermissionPolicy::Auto,
                PermissionPolicy::Supervised,
                PermissionPolicy::Plan,
            ],
        },
        slash_commands: ClaudeCode::hardcoded_slash_commands(),
        loading_models: false,
        loading_agents: false,
        loading_slash_commands: false,
        error: None,
    }
}

#[async_trait]
impl StandardCodingAgentExecutor for ClaudeCode {
    fn apply_overrides(&mut self, executor_config: &ExecutorConfig) {
        if let Some(model_id) = &executor_config.model_id {
            self.model = Some(model_id.clone());
        }
        if let Some(agent) = &executor_config.agent_id {
            self.agent = Some(agent.clone());
        }
        if let Some(reasoning_id) = &executor_config.reasoning_id {
            self.effort = reasoning_id.parse().ok();
        }
        if let Some(permission_policy) = executor_config.permission_policy.clone() {
            match permission_policy {
                PermissionPolicy::Plan => {
                    self.plan = Some(true);
                    self.approvals = Some(false);
                }
                PermissionPolicy::Supervised => {
                    self.plan = Some(false);
                    self.approvals = Some(true);
                }
                PermissionPolicy::Auto => {
                    self.plan = Some(false);
                    self.approvals = Some(false);
                }
            }
        }
    }

    fn use_approvals(&mut self, approvals: Arc<dyn ExecutorApprovalService>) {
        self.approvals_service = Some(approvals);
    }

    fn interactive_cli_spec(&self, _cwd: &Path) -> Option<CliLaunchSpec> {
        // `--model`/`--effort` mirror headless mode; unset falls back to Opus at
        // max effort, and effort is omitted for models without effort support.
        let mut base_args = interactive_cli_args(
            self.model.as_deref(),
            self.effort.as_ref().map(AsRef::as_ref),
        );
        // CLI mode skips per-tool approval for the app-created (trusted)
        // worktree, matching the historical hardcoded launch. The separate
        // one-time folder-trust dialog is pre-accepted in the deployment layer.
        base_args.push("--dangerously-skip-permissions".to_string());
        Some(
            CliLaunchSpec::new("claude", base_args)
                .with_resume(CliResume::Flag("--resume".to_string()))
                .with_prompt_arg(CliPromptArg::Positional)
                .with_continue(CliContinue::Flag("--continue".to_string())),
        )
    }

    async fn spawn(
        &self,
        current_dir: &Path,
        prompt: &str,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let command_builder = self.build_command_builder()?;
        let command_parts = command_builder.build_initial()?;
        self.spawn_internal(
            current_dir,
            prompt,
            command_parts,
            env,
            #[cfg(target_os = "linux")]
            None,
            #[cfg(target_os = "linux")]
            None,
        )
        .await
    }

    async fn spawn_follow_up(
        &self,
        current_dir: &Path,
        prompt: &str,
        session_id: &str,
        reset_to_message_id: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let command_builder = self.build_command_builder()?;

        let mut args = vec!["--resume".to_string(), session_id.to_string()];

        // --resume-session-at truncates Claude's conversation history to the specified
        // message and continues from there.
        if let Some(uuid) = reset_to_message_id {
            args.push("--resume-session-at".to_string());
            args.push(uuid.to_string());
        }

        let command_parts = command_builder.build_follow_up(&args)?;
        #[cfg(target_os = "linux")]
        {
            self.spawn_resume(current_dir, prompt, session_id, command_parts, env)
                .await
        }
        #[cfg(not(target_os = "linux"))]
        self.spawn_internal(current_dir, prompt, command_parts, env)
            .await
    }

    fn normalize_logs(
        &self,
        msg_store: Arc<MsgStore>,
        current_dir: &Path,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let entry_index_provider = EntryIndexProvider::start_from(&msg_store);

        // Process stdout logs (Claude's JSON output)
        let h1 = ClaudeLogProcessor::process_logs(
            msg_store.clone(),
            current_dir,
            entry_index_provider.clone(),
            HistoryStrategy::Default,
        );

        // Process stderr logs
        let h2 = normalize_claude_stderr_logs(msg_store, entry_index_provider);

        vec![h1, h2]
    }

    async fn discover_options(
        &self,
        workdir: Option<&Path>,
        repo_path: Option<&Path>,
    ) -> Result<futures::stream::BoxStream<'static, json_patch::Patch>, ExecutorError> {
        use crate::{
            executor_discovery::ExecutorConfigCacheKey, executors::utils::executor_options_cache,
        };

        let cache = executor_options_cache();
        let cmd_key = self.compute_cmd_key();
        let base_executor = BaseCodingAgent::ClaudeCode;

        let (target_path, initial_options) = if let Some(wd) = workdir {
            let wd_buf = wd.to_path_buf();
            let target_key =
                ExecutorConfigCacheKey::new(Some(&wd_buf), cmd_key.clone(), base_executor);
            if let Some(cached) = cache.get(&target_key) {
                return Ok(Box::pin(futures::stream::once(async move {
                    patch::executor_discovered_options(cached.as_ref().clone().with_loading(false))
                })));
            }
            let provisional = repo_path
                .and_then(|rp| {
                    let rp_buf = rp.to_path_buf();
                    let repo_key =
                        ExecutorConfigCacheKey::new(Some(&rp_buf), cmd_key.clone(), base_executor);
                    cache.get(&repo_key)
                })
                .or_else(|| {
                    let global_key =
                        ExecutorConfigCacheKey::new(None, cmd_key.clone(), base_executor);
                    cache.get(&global_key)
                });
            (
                Some(wd.to_path_buf()),
                provisional
                    .map(|p| {
                        let mut opts = p.as_ref().clone();
                        opts.loading_models = true;
                        opts.loading_agents = true;
                        opts.loading_slash_commands = true;
                        opts
                    })
                    .unwrap_or_else(|| {
                        let mut opts = default_discovered_options();
                        opts.loading_models = true;
                        opts.loading_agents = true;
                        opts.loading_slash_commands = true;
                        opts
                    }),
            )
        } else if let Some(rp) = repo_path {
            let rp_buf = rp.to_path_buf();
            let target_key =
                ExecutorConfigCacheKey::new(Some(&rp_buf), cmd_key.clone(), base_executor);
            if let Some(cached) = cache.get(&target_key) {
                return Ok(Box::pin(futures::stream::once(async move {
                    patch::executor_discovered_options(cached.as_ref().clone().with_loading(false))
                })));
            }
            let global_key = ExecutorConfigCacheKey::new(None, cmd_key.clone(), base_executor);
            let provisional = cache.get(&global_key);
            (
                Some(rp.to_path_buf()),
                provisional
                    .map(|p| {
                        let mut opts = p.as_ref().clone();
                        opts.loading_models = true;
                        opts.loading_agents = true;
                        opts.loading_slash_commands = true;
                        opts
                    })
                    .unwrap_or_else(|| {
                        let mut opts = default_discovered_options();
                        opts.loading_models = true;
                        opts.loading_agents = true;
                        opts.loading_slash_commands = true;
                        opts
                    }),
            )
        } else {
            let global_key = ExecutorConfigCacheKey::new(None, cmd_key.clone(), base_executor);
            if let Some(cached) = cache.get(&global_key) {
                return Ok(Box::pin(futures::stream::once(async move {
                    patch::executor_discovered_options(cached.as_ref().clone().with_loading(false))
                })));
            }
            let mut opts = default_discovered_options();
            opts.loading_models = true;
            opts.loading_agents = true;
            opts.loading_slash_commands = true;
            (None, opts)
        };

        let initial_patch = patch::executor_discovered_options(initial_options);

        let this = self.clone();
        let cmd_key_for_discovery = cmd_key.clone();

        let discovery_stream = async_stream::stream! {
            let discovery_path = target_path.as_deref().unwrap_or(Path::new(".")).to_path_buf();
            let mut final_options = default_discovered_options();

            // Models come from the CLI bundle this executor will actually launch,
            // so a version-pinned base command is described by its own alias set
            // rather than by whatever was hardcoded when the picker was written.
            // Reading a ~240 MB bundle is blocking IO; keep it off the runtime.
            let base_cmd = this
                .cmd
                .base_command_override
                .clone()
                .unwrap_or_else(|| {
                    base_command(this.claude_code_router.unwrap_or(false)).to_string()
                });
            let discovered = tokio::task::spawn_blocking(move || discover_cli_models(&base_cmd))
                .await
                .ok()
                .flatten();
            if let Some(aliases) = discovered {
                let models = models_from_aliases(aliases, &default_effort_options());
                final_options.model_selector.models = models.clone();
                yield patch::update_models(models);
            }
            // Always resolve the loading state, so a failed read settles the UI
            // on the fallback list instead of spinning forever.
            yield patch::models_loaded();

            match this.discover_agents_and_slash_commands_initial(&discovery_path).await {
                Ok((mut agent_options, slash_commands_initial, plugins)) => {
                    let default_agents = [
                        "Bash",
                        "general-purpose",
                        "statusline-setup",
                        "Explore",
                        "Plan",
                    ];
                    agent_options.retain(|a| !default_agents.contains(&a.id.as_str()));
                    final_options.model_selector.agents = agent_options.clone();
                    yield patch::update_agents(agent_options);
                    yield patch::agents_loaded();

                    let defaults = Self::hardcoded_slash_commands();
                    let slash_commands = reorder_slash_commands(
                        [slash_commands_initial, defaults].concat()
                    );
                    final_options.slash_commands = slash_commands.clone();
                    yield patch::update_slash_commands(slash_commands);

                    let slash_commands_with_descriptions = Self::fill_slash_command_descriptions(
                        &discovery_path,
                        &plugins,
                        &final_options.slash_commands,
                    ).await;
                    final_options.slash_commands = slash_commands_with_descriptions;
                    yield patch::update_slash_commands(final_options.slash_commands.clone());
                    yield patch::slash_commands_loaded();

                    let cache = executor_options_cache();
                    if let Some(path) = &target_path {
                        let target_cache_key = ExecutorConfigCacheKey::new(
                            Some(path),
                            cmd_key_for_discovery.clone(),
                            BaseCodingAgent::ClaudeCode,
                        );
                        cache.put(target_cache_key, final_options.clone());
                    }
                    let global_cache_key = ExecutorConfigCacheKey::new(
                        None,
                        cmd_key_for_discovery,
                        BaseCodingAgent::ClaudeCode,
                    );
                    cache.put(global_cache_key, final_options);
                }
                Err(e) => {
                    tracing::warn!("Failed to discover Claude Code options: {}", e);
                    yield patch::discovery_error(e.to_string());
                }
            }
        };

        Ok(Box::pin(
            futures::stream::once(async move { initial_patch }).chain(discovery_stream),
        ))
    }

    fn get_preset_options(&self) -> ExecutorConfig {
        use crate::model_selector::*;

        let permission_policy = if self.plan.unwrap_or(false) {
            PermissionPolicy::Plan
        } else if self.dangerously_skip_permissions.unwrap_or(false) {
            PermissionPolicy::Auto
        } else if self.approvals.unwrap_or(false) {
            PermissionPolicy::Supervised
        } else {
            PermissionPolicy::Auto
        };

        ExecutorConfig {
            executor: BaseCodingAgent::ClaudeCode,
            variant: None,
            model_id: self.model.clone().or_else(|| {
                default_discovered_options()
                    .model_selector
                    .default_model
                    .clone()
            }),
            agent_id: None,
            reasoning_id: self.effort.as_ref().map(|e| e.as_ref().to_owned()),
            permission_policy: Some(permission_policy),
        }
    }

    // MCP configuration methods

    fn default_mcp_config_path(&self) -> Option<std::path::PathBuf> {
        dirs::home_dir().map(|home| home.join(".claude.json"))
    }

    fn get_availability_info(&self) -> AvailabilityInfo {
        let auth_file_path = dirs::home_dir().map(|home| home.join(".claude.json"));

        if let Some(path) = auth_file_path
            && let Some(timestamp) = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
        {
            return AvailabilityInfo::LoginDetected {
                last_auth_timestamp: timestamp,
            };
        }
        AvailabilityInfo::NotFound
    }
}

pub const RETRY_RESTORE_TIMEOUT: Duration = Duration::from_secs(60);
const RETRY_RESET_ALLOWANCE: Duration = Duration::from_secs(120);
const RETRY_LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
pub const RETRY_RESERVATION_TTL: Duration = Duration::from_secs(
    RETRY_RESTORE_TIMEOUT.as_secs()
        + RETRY_RESET_ALLOWANCE.as_secs()
        + RETRY_LAUNCH_TIMEOUT.as_secs(),
);

#[cfg(target_os = "linux")]
async fn prepare_claude_resume(
    current_dir: &Path,
    native_id: &str,
    env: &ExecutionEnv,
    command: &CommandParts,
    retry_worktree: Option<PathBuf>,
) -> Result<
    (
        Option<workspace_utils::claude_transcript_restore::ConversationLock>,
        Option<(PathBuf, PathBuf)>, // a retry's configured store and its resolved path
    ),
    ExecutorError,
> {
    use workspace_utils::claude_transcript_restore::{ConversationLock, RestoreError};

    let get = |key| {
        env.get(key)
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os(key))
    };
    let (cwd, home, config) = command.claude_resume_location(
        current_dir.to_owned(),
        get("HOME"),
        get("CLAUDE_CONFIG_DIR"),
    )?;
    let home = home.filter(|path| !path.is_empty());
    let config = config.filter(|path| !path.is_empty());
    if home.is_none() && config.is_none() {
        return Err(ExecutorError::ClaudeTranscriptRestore(
            "HOME is missing".into(),
        ));
    }
    let native_id = native_id.to_owned();
    let hint = env.claude_inventory_hint.clone();
    let cancel = env.start_cancel.clone().unwrap_or_default();
    let deadline = retry_worktree
        .as_ref()
        .map(|_| std::time::Instant::now() + RETRY_RESTORE_TIMEOUT);
    let result = tokio::task::spawn_blocking(move || {
        let cwd = std::path::absolute(cwd).map_err(|source| RestoreError::Io {
            operation: "resolve Claude working directory",
            source,
        })?;
        let home = Path::new(home.as_deref().unwrap_or_default());
        let config = config.as_deref().map(Path::new);
        let pinned_config = if let Some(worktree) = retry_worktree {
            let worktree = worktree.canonicalize().map_err(|source| RestoreError::Io {
                operation: "resolve retry worktree",
                source,
            })?;
            let configured =
                workspace_utils::claude_transcript_restore::claude_config_dir(home, config, &cwd);
            if !configured.is_absolute() {
                return Err(RestoreError::Refused(
                    "Claude config directory must resolve to an absolute path",
                ));
            }
            let pinned = resolve_retry_store(&configured, &worktree, &mut 0)?;
            resolve_retry_store(&pinned.join("projects"), &worktree, &mut 0)?;
            Some((configured, pinned))
        } else {
            None
        };
        let lock = match ConversationLock::acquire(
            home,
            pinned_config
                .as_ref()
                .map(|(_, pinned)| pinned.as_path())
                .or(config),
            &cwd,
            &native_id,
            unsafe { nix::libc::geteuid() },
        ) {
            Ok(lock) => lock,
            Err(RestoreError::NoStore) if hint.is_none() => return Ok((None, pinned_config)),
            Err(error) => return Err(error),
        };
        lock.prepare_with_decoder(
            hint.as_deref(),
            || {
                workspace_utils::shell::resolve_executable_path_blocking("zstd")
                    .filter(|path| path.is_absolute())
                    .unwrap_or_default()
            },
            &cancel,
            deadline,
        )?;
        Ok((Some(lock), pinned_config))
    })
    .await
    .map_err(|error| ExecutorError::ClaudeTranscriptRestore(error.to_string()))?;
    result.map_err(|error| match error {
        RestoreError::Cancelled => ExecutorError::StartCancelled,
        error @ RestoreError::Busy { .. } => ExecutorError::ClaudeTranscriptBusy(error.to_string()),
        error => ExecutorError::ClaudeTranscriptRestore(error.to_string()),
    })
}

#[cfg(target_os = "linux")]
fn install_resume_stdio(
    mut child: command_group::AsyncGroupChild,
    (reader, writer): (tokio::process::ChildStdout, tokio::fs::File),
    claude_lock: &mut Option<workspace_utils::claude_transcript_restore::ConversationLock>,
) -> Result<
    (
        command_group::AsyncGroupChild,
        tokio::process::ChildStdout,
        tokio::process::ChildStdin,
        tokio::fs::File,
    ),
    ExecutorError,
> {
    let stdio = child.inner();
    let stdout = stdio.stdout.replace(reader);
    let stdin = stdio.stdin.take();
    match stdout.zip(stdin) {
        Some((stdout, stdin)) => Ok((child, stdout, stdin, writer)),
        None => {
            let mut spawned = SpawnedChild::from(child);
            spawned.claude_lock = claude_lock.take();
            Err(ExecutorError::ClaudeStdio {
                child: Box::new(spawned),
                error: std::io::Error::other("missing Claude protocol pipe"),
            })
        }
    }
}

// Inspect each symlink hop, including paths that leave the worktree again.
#[cfg(target_os = "linux")]
fn resolve_retry_store(
    path: &Path,
    worktree: &Path,
    links: &mut u32,
) -> Result<PathBuf, workspace_utils::claude_transcript_restore::RestoreError> {
    use std::path::Component;

    use workspace_utils::claude_transcript_restore::RestoreError;

    let mut resolved = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::RootDir | Component::CurDir => continue,
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                if resolved.starts_with(worktree) {
                    return Err(RestoreError::Refused(
                        "Claude store path crosses the worktree",
                    ));
                }
                let metadata =
                    std::fs::symlink_metadata(&resolved).map_err(|source| RestoreError::Io {
                        operation: "inspect retry Claude store path",
                        source,
                    })?;
                if metadata.is_symlink() {
                    *links += 1;
                    if *links > 40 {
                        return Err(RestoreError::Refused("too many Claude store symlinks"));
                    }
                    let target =
                        std::fs::read_link(&resolved).map_err(|source| RestoreError::Io {
                            operation: "read retry Claude store symlink",
                            source,
                        })?;
                    resolved.pop();
                    resolved = resolve_retry_store(&resolved.join(target), worktree, links)?;
                } else if !metadata.is_dir() {
                    return Err(RestoreError::Refused(
                        "Claude store path must name a directory",
                    ));
                }
            }
            Component::Prefix(_) => unreachable!("Linux paths have no prefix"),
        }
    }
    Ok(resolved)
}

impl ClaudeCode {
    /// Prepare the exact command and carry any transcript guard into launch.
    #[cfg(target_os = "linux")]
    #[allow(clippy::type_complexity)]
    pub async fn prepare_retry_launch(
        mut self,
        current_dir: PathBuf,
        action: crate::actions::ExecutorActionType,
        mut env: ExecutionEnv,
        inventory_hint: Option<PathBuf>,
        cancel: CancellationToken,
    ) -> Result<
        impl FnOnce(
            Arc<dyn ExecutorApprovalService>,
            CancellationToken,
            Option<(uuid::Uuid, tokio::sync::watch::Sender<Option<uuid::Uuid>>)>,
            chrono::DateTime<chrono::Utc>,
        ) -> futures::future::BoxFuture<'static, Result<SpawnedChild, ExecutorError>>
        + Send,
        ExecutorError,
    > {
        use crate::actions::ExecutorActionType;

        let (cwd, prompt, config, resume) = match action {
            ExecutorActionType::CodingAgentInitialRequest(request) => (
                request.effective_dir(&current_dir),
                request.prompt,
                request.executor_config,
                None,
            ),
            ExecutorActionType::CodingAgentFollowUpRequest(request) => (
                request.effective_dir(&current_dir),
                request.prompt,
                request.executor_config,
                Some((request.session_id, request.reset_to_message_id)),
            ),
            _ => unreachable!("Claude retry requires a coding-agent request"),
        };
        if config.has_overrides() {
            self.apply_overrides(&config);
        }
        env = env.with_profile(&self.cmd);
        env.start_cancel = Some(cancel);
        env.check_start_cancel()?;
        let builder = self.build_command_builder()?;
        let mut store_check = None;
        let (command, lock) = if let Some((native_id, message_id)) = resume {
            let mut args = vec!["--resume".to_owned(), native_id.clone()];
            if let Some(message_id) = message_id {
                args.extend(["--resume-session-at".to_owned(), message_id]);
            }
            let command = builder.build_follow_up(&args)?;
            env.claude_inventory_hint = inventory_hint;
            let (lock, store) =
                prepare_claude_resume(&cwd, &native_id, &env, &command, Some(current_dir)).await?;
            let (Some(lock), Some(store)) = (lock, store) else {
                return Err(ExecutorError::ClaudeTranscriptRestore(
                    "Claude projects directory is missing".into(),
                ));
            };
            store_check = Some(store);
            env.claude_resume_budget = Some(RETRY_LAUNCH_TIMEOUT);
            (command, Some(lock))
        } else {
            (builder.build_initial()?, None)
        };
        // The launch environment already contains the profile; CLAUDE_CONFIG_DIR stays as given.
        self.cmd.env = None;
        Ok(
            move |approvals,
                  cancel,
                  notice,
                  expires_at|
                  -> futures::future::BoxFuture<'static, _> {
                self.use_approvals(approvals);
                env.start_cancel = Some(cancel);
                if let Some((id, notice)) = notice {
                    env.set_spawn_notice(id, notice);
                }
                Box::pin(async move {
                    // Claude resolves the store again at launch; refuse if it moved after the restore.
                    if let Some((configured, pinned)) = store_check
                        && tokio::fs::canonicalize(&configured).await.ok() != Some(pinned)
                    {
                        return Err(ExecutorError::ClaudeTranscriptRestore(
                            "the Claude store moved after the transcript restore".into(),
                        ));
                    }
                    let resume = lock.is_some();
                    let launch =
                        self.spawn_internal(&cwd, &prompt, command, &env, lock, Some(expires_at));
                    if resume {
                        launch.await
                    } else {
                        tokio::time::timeout(RETRY_LAUNCH_TIMEOUT, launch)
                            .await
                            .map_err(|_| ExecutorError::LaunchTimeout)?
                    }
                })
            },
        )
    }

    #[cfg(target_os = "linux")]
    async fn spawn_resume(
        &self,
        current_dir: &Path,
        prompt: &str,
        session_id: &str,
        command_parts: CommandParts,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let profile_env = env.clone().with_profile(&self.cmd);
        let (lock, _) =
            prepare_claude_resume(current_dir, session_id, &profile_env, &command_parts, None)
                .await?;
        let mut launch_env = env.clone();
        launch_env.claude_resume_budget =
            Some(env.claude_resume_budget.unwrap_or(Duration::from_secs(30)));
        self.spawn_internal(current_dir, prompt, command_parts, &launch_env, lock, None)
            .await
    }

    async fn spawn_internal(
        &self,
        current_dir: &Path,
        prompt: &str,
        command_parts: CommandParts,
        env: &ExecutionEnv,
        #[cfg(target_os = "linux")] mut claude_lock: Option<
            workspace_utils::claude_transcript_restore::ConversationLock,
        >,
        #[cfg(target_os = "linux")] retry_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<SpawnedChild, ExecutorError> {
        let launch = async {
            #[cfg(all(test, target_os = "linux"))]
            if env.stall_claude_launch {
                std::future::pending::<()>().await;
            }
            let (program_path, args) = command_parts.into_resolved().await?;
            let mut command = Command::new(program_path);
            command
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .current_dir(current_dir)
                .env("NPM_CONFIG_LOGLEVEL", "error")
                .args(&args);
            env.clone()
                .with_profile(&self.cmd)
                .apply_to_command(&mut command);
            if self.disable_api_key.unwrap_or(false) {
                command.env_remove("ANTHROPIC_API_KEY");
                tracing::info!("ANTHROPIC_API_KEY removed from environment");
            }
            #[cfg(target_os = "linux")]
            if retry_expires_at.is_some_and(|expires_at| chrono::Utc::now() >= expires_at) {
                return Err(ExecutorError::LaunchTimeout);
            }
            env.spawn_group(&mut command)
        };
        #[cfg(target_os = "linux")]
        let (mut child, pipe) = if let Some(budget) = env.claude_resume_budget {
            tokio::time::timeout(budget, async {
                let pipe = allocate_stdout_pipe()?;
                Ok::<_, ExecutorError>((launch.await?, Some(pipe)))
            })
            .await
            .map_err(|_| ExecutorError::LaunchTimeout)??
        } else {
            (launch.await?, None)
        };
        #[cfg(not(target_os = "linux"))]
        let mut child = launch.await?;
        let combined_prompt = self.append_prompt.combine_prompt(prompt);
        fn configure_stdio(
            child: &mut command_group::AsyncGroupChild,
        ) -> Result<
            (
                tokio::process::ChildStdout,
                tokio::process::ChildStdin,
                tokio::fs::File,
            ),
            ExecutorError,
        > {
            let child_stdout = child.inner().stdout.take().ok_or_else(|| {
                ExecutorError::Io(std::io::Error::other("Claude Code missing stdout"))
            })?;
            let child_stdin = child.inner().stdin.take().ok_or_else(|| {
                ExecutorError::Io(std::io::Error::other("Claude Code missing stdin"))
            })?;
            let (reader, new_stdout) = allocate_stdout_pipe()?;
            child.inner().stdout = Some(reader);
            Ok((child_stdout, child_stdin, new_stdout))
        }
        #[cfg(target_os = "linux")]
        let (child, child_stdout, child_stdin, new_stdout) = if let Some((reader, writer)) = pipe {
            install_resume_stdio(child, (reader, writer), &mut claude_lock)?
        } else {
            let (stdout, stdin, writer) = configure_stdio(&mut child)?;
            (child, stdout, stdin, writer)
        };
        #[cfg(not(target_os = "linux"))]
        let (child_stdout, child_stdin, new_stdout) = configure_stdio(&mut child)?;
        let permission_mode = self.permission_mode();
        let hooks = self.get_hooks(env.commit_reminder);

        // Create cancellation token for graceful shutdown
        let cancel = CancellationToken::new();

        // Spawn task to handle the SDK client with control protocol
        let prompt_clone = combined_prompt.clone();
        let approvals_clone = self.approvals_service.clone();
        let repo_context = env.repo_context.clone();
        let commit_reminder_prompt = env.commit_reminder_prompt.clone();
        let cancel_for_task = cancel.clone();
        let start_cancel = env.start_cancel.clone();
        tokio::spawn(async move {
            let log_writer = LogWriter::new(new_stdout);
            let client = ClaudeAgentClient::new(
                log_writer.clone(),
                approvals_clone,
                repo_context,
                commit_reminder_prompt,
                cancel_for_task.clone(),
            );
            let protocol_peer =
                ProtocolPeer::spawn(child_stdin, child_stdout, client.clone(), cancel_for_task);

            // Initialize control protocol
            if let Err(e) = protocol_peer.initialize(hooks).await {
                tracing::error!("Failed to initialize control protocol: {e}");
                let _ = log_writer
                    .log_raw(&format!("Error: Failed to initialize - {e}"))
                    .await;
                return;
            }

            if let Err(e) = protocol_peer.set_permission_mode(permission_mode).await {
                tracing::warn!("Failed to set permission mode to {permission_mode}: {e}");
            }

            // Send user message
            if let Err(e) = protocol_peer
                .send_user_message(prompt_clone, start_cancel.as_ref())
                .await
            {
                tracing::error!("Failed to send prompt: {e}");
                let _ = log_writer
                    .log_raw(&format!("Error: Failed to send prompt - {e}"))
                    .await;
            }
        });

        Ok(SpawnedChild {
            child,
            #[cfg(target_os = "linux")]
            claude_lock,
            exit_signal: None,
            cancel: Some(cancel),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryStrategy {
    // Claude-code format
    Default,
    // Claude's on-disk native store. Unlike executor history, it is the only
    // source for CLI-authored user turns, so plain user content is renderable.
    NativeClaude,
}

/// Default context window for models (used until we get actual value from result)
const DEFAULT_CLAUDE_CONTEXT_WINDOW: u32 = 200_000;

/// Handles log processing and interpretation for Claude executor
pub struct ClaudeLogProcessor {
    model_name: Option<String>,
    // Map tool_use_id -> structured info for follow-up ToolResult replacement
    tool_map: HashMap<String, ClaudeToolCallInfo>,
    // Strategy controlling how to handle history and user messages
    strategy: HistoryStrategy,
    streaming_messages: HashMap<String, StreamingMessageState>,
    streaming_message_id: Option<String>,
    last_assistant_message: Option<String>,
    // Main model name (excluding subagents). Only used internally for context window tracking.
    main_model_name: Option<String>,
    main_model_context_window: u32,
    context_tokens_used: u32,
}

impl ClaudeLogProcessor {
    #[cfg(test)]
    fn new() -> Self {
        Self::new_with_strategy(HistoryStrategy::Default)
    }

    fn new_with_strategy(strategy: HistoryStrategy) -> Self {
        Self {
            model_name: None,
            main_model_name: None,
            tool_map: HashMap::new(),
            strategy,
            streaming_messages: HashMap::new(),
            streaming_message_id: None,
            last_assistant_message: None,
            main_model_context_window: DEFAULT_CLAUDE_CONTEXT_WINDOW,
            context_tokens_used: 0,
        }
    }

    /// Process raw logs and convert them to normalized entries with patches
    pub fn process_logs(
        msg_store: Arc<MsgStore>,
        current_dir: &Path,
        entry_index_provider: EntryIndexProvider,
        strategy: HistoryStrategy,
    ) -> tokio::task::JoinHandle<()> {
        let current_dir_clone = current_dir.to_owned();
        tokio::spawn(async move {
            let mut stream = msg_store.history_plus_stream();
            let mut buffer = String::new();
            let worktree_path = current_dir_clone.to_string_lossy().to_string();
            let mut session_id_extracted = false;
            let mut processor = Self::new_with_strategy(strategy);
            // Track pending assistant UUID - only committed when we see a Result message
            let mut pending_assistant_uuid: Option<String> = None;
            let mut last_native_uuid: Option<String> = None;

            while let Some(Ok(msg)) = stream.next().await {
                let chunk = match msg {
                    LogMsg::Stdout(x) => x,
                    LogMsg::JsonPatch(_)
                    | LogMsg::SessionId(_)
                    | LogMsg::MessageId(_)
                    | LogMsg::NativeUuid(_)
                    | LogMsg::Stderr(_)
                    | LogMsg::Ready => continue,
                    LogMsg::Finished => break,
                };

                buffer.push_str(&chunk);

                // Process complete JSON lines
                for line in buffer
                    .split_inclusive('\n')
                    .filter(|l| l.ends_with('\n'))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
                {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }

                    // Filter out claude-code-router service messages
                    if trimmed.starts_with("Service not running, starting service")
                        || trimmed
                            .contains("claude code router service has been successfully stopped")
                    {
                        continue;
                    }

                    match serde_json::from_str::<ClaudeJson>(trimmed) {
                        Ok(claude_json) => {
                            if !session_id_extracted
                                && let Some(session_id) = Self::extract_session_id(&claude_json)
                            {
                                msg_store.push_session_id(session_id);
                                session_id_extracted = true;
                            }

                            // Track message UUIDs for --resume-session-at:
                            // - User messages: always valid, push immediately and clear pending
                            // - Assistant messages: may have incomplete tool calls, store as pending
                            // - Result messages: confirms assistant turn is complete, commit pending
                            match &claude_json {
                                ClaudeJson::User {
                                    uuid, is_replay, ..
                                } => {
                                    pending_assistant_uuid = None;
                                    if !*is_replay && let Some(uuid) = uuid {
                                        if last_native_uuid.as_ref() != Some(uuid) {
                                            msg_store.push_native_uuid(uuid.clone());
                                            last_native_uuid = Some(uuid.clone());
                                        }
                                        msg_store.push_message_id(uuid.clone());
                                    }
                                }
                                ClaudeJson::Assistant { uuid, .. } => {
                                    if let Some(uuid) = uuid
                                        && last_native_uuid.as_ref() != Some(uuid)
                                    {
                                        msg_store.push_native_uuid(uuid.clone());
                                        last_native_uuid = Some(uuid.clone());
                                    }
                                    pending_assistant_uuid = uuid.clone();
                                }
                                ClaudeJson::StreamEvent {
                                    uuid: Some(uuid), ..
                                } => {
                                    if last_native_uuid.as_ref() != Some(uuid) {
                                        msg_store.push_native_uuid(uuid.clone());
                                        last_native_uuid = Some(uuid.clone());
                                    }
                                }
                                ClaudeJson::Result { .. } => {
                                    if let Some(uuid) = pending_assistant_uuid.take() {
                                        msg_store.push_message_id(uuid);
                                    }
                                }
                                _ => {}
                            }

                            let patches = processor.normalize_entries(
                                &claude_json,
                                &worktree_path,
                                &entry_index_provider,
                            );
                            for patch in patches {
                                msg_store.push_patch(patch);
                            }
                        }
                        Err(_) => {
                            // Handle non-JSON output as raw system message
                            if !trimmed.is_empty() {
                                let entry = NormalizedEntry {
                                    timestamp: None,
                                    entry_type: NormalizedEntryType::SystemMessage,
                                    content: trimmed.to_string(),
                                    metadata: None,
                                };

                                let patch_id = entry_index_provider.next();
                                let patch =
                                    ConversationPatch::add_normalized_entry(patch_id, entry);
                                msg_store.push_patch(patch);
                            }
                        }
                    }
                }

                // Keep the partial line in the buffer
                buffer = buffer.rsplit('\n').next().unwrap_or("").to_owned();
            }

            // Handle any remaining content in buffer
            if !buffer.trim().is_empty() {
                let entry = NormalizedEntry {
                    timestamp: None,
                    entry_type: NormalizedEntryType::SystemMessage,
                    content: buffer.trim().to_string(),
                    metadata: None,
                };

                let patch_id = entry_index_provider.next();
                let patch = ConversationPatch::add_normalized_entry(patch_id, entry);
                msg_store.push_patch(patch);
            }
        })
    }

    /// Extract session ID from Claude JSON
    fn extract_session_id(claude_json: &ClaudeJson) -> Option<String> {
        match claude_json {
            ClaudeJson::System { .. } => None, // session might not have been initialized yet
            ClaudeJson::Assistant { session_id, .. } => session_id.clone(),
            ClaudeJson::User { session_id, .. } => session_id.clone(),
            ClaudeJson::ToolUse { session_id, .. } => session_id.clone(),
            ClaudeJson::ToolResult { session_id, .. } => session_id.clone(),
            ClaudeJson::Result { session_id, .. } => session_id.clone(),
            ClaudeJson::StreamEvent { .. } => None, // session might not have been initialized yet
            ClaudeJson::ApprovalRequested { .. } => None,
            ClaudeJson::ApprovalResponse { .. } => None,
            ClaudeJson::QuestionResponse { .. } => None,
            ClaudeJson::ControlRequest { .. } => None,
            ClaudeJson::ControlResponse { .. } => None,
            ClaudeJson::ControlCancelRequest { .. } => None,
            ClaudeJson::RateLimitEvent { session_id, .. } => session_id.clone(),
            ClaudeJson::Unknown { .. } => None,
        }
    }

    /// Generate warning entry if API key source is ANTHROPIC_API_KEY
    fn warn_if_unmanaged_key(src: &Option<String>) -> Option<NormalizedEntry> {
        match src.as_deref() {
            Some("ANTHROPIC_API_KEY") => {
                tracing::warn!(
                    "ANTHROPIC_API_KEY env variable detected, your Anthropic subscription is not being used"
                );
                Some(NormalizedEntry {
                    timestamp: None,
                    entry_type: NormalizedEntryType::ErrorMessage { error_type: NormalizedEntryError::Other,
                    },
                    content: "Claude Code + ANTHROPIC_API_KEY detected. Usage will be billed via Anthropic pay-as-you-go instead of your Claude subscription. If this is unintended, please select the `disable_api_key` checkbox in the conding-agent-configurations settings page.".to_string(),
                    metadata: None,
                })
            }
            _ => None,
        }
    }

    /// Normalize Claude tool_result content to either Markdown string or parsed JSON.
    /// - If content is a string that parses as JSON, return Json with parsed value.
    /// - If content is a string (non-JSON), return Markdown with the raw string.
    /// - If content is an array of { text: string }, join texts as Markdown.
    /// - Otherwise return Json with the original value.
    fn normalize_claude_tool_result_value(
        content: &serde_json::Value,
    ) -> (crate::logs::ToolResultValueType, serde_json::Value) {
        if let Some(s) = content.as_str() {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(s) {
                return (crate::logs::ToolResultValueType::Json, parsed);
            }
            return (
                crate::logs::ToolResultValueType::Markdown,
                serde_json::Value::String(s.to_string()),
            );
        }

        if let Ok(items) = serde_json::from_value::<Vec<ClaudeToolResultTextItem>>(content.clone())
            && !items.is_empty()
        {
            let joined = items
                .into_iter()
                .map(|i| i.text)
                .collect::<Vec<_>>()
                .join("\n\n");
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&joined) {
                return (crate::logs::ToolResultValueType::Json, parsed);
            }
            return (
                crate::logs::ToolResultValueType::Markdown,
                serde_json::Value::String(joined),
            );
        }

        (crate::logs::ToolResultValueType::Json, content.clone())
    }

    fn build_tool_use_entry(
        tool_data: &ClaudeToolData,
        worktree_path: &str,
        status: ToolStatus,
    ) -> (NormalizedEntry, String, String) {
        let tool_name = tool_data.get_name().to_string();
        let action_type = Self::extract_action_type(tool_data, worktree_path);
        let content = Self::generate_concise_content(tool_data, &action_type, worktree_path);
        let entry = Self::tool_use_entry(tool_name.clone(), action_type, status, content.clone());
        (entry, tool_name, content)
    }

    fn tool_use_entry(
        tool_name: String,
        action_type: ActionType,
        status: ToolStatus,
        content: String,
    ) -> NormalizedEntry {
        NormalizedEntry {
            timestamp: None,
            entry_type: NormalizedEntryType::ToolUse {
                tool_name,
                action_type,
                status,
            },
            content,
            metadata: None,
        }
    }

    fn replace_tool_entry_status(
        &mut self,
        tool_call_id: &str,
        status: ToolStatus,
        worktree_path: &str,
        patches: &mut Vec<json_patch::Patch>,
    ) {
        if let Some(info) = self.tool_map.get(tool_call_id).cloned() {
            let action_type = Self::extract_action_type(&info.tool_data, worktree_path);
            let entry = Self::tool_use_entry(
                info.tool_name.clone(),
                action_type,
                status,
                info.content.clone(),
            );
            patches.push(ConversationPatch::replace(info.entry_index, entry));
        }
    }

    /// Convert Claude content item to normalized entry
    fn content_item_to_normalized_entry(
        content_item: &ClaudeContentItem,
        role: &str,
        worktree_path: &str,
        last_assistant_message: &mut Option<String>,
    ) -> Option<NormalizedEntry> {
        match content_item {
            ClaudeContentItem::Text { text } => {
                let entry_type = match role {
                    "assistant" => NormalizedEntryType::AssistantMessage,
                    _ => return None,
                };
                *last_assistant_message = Some(text.clone());
                Some(NormalizedEntry {
                    timestamp: None,
                    entry_type,
                    content: text.clone(),
                    metadata: Some(
                        serde_json::to_value(content_item).unwrap_or(serde_json::Value::Null),
                    ),
                })
            }
            // Thinking the CLI does not display is stored as an empty block.
            ClaudeContentItem::Thinking { thinking } if thinking.trim().is_empty() => None,
            ClaudeContentItem::Thinking { thinking } => Some(NormalizedEntry {
                timestamp: None,
                entry_type: NormalizedEntryType::Thinking,
                content: thinking.clone(),
                metadata: Some(
                    serde_json::to_value(content_item).unwrap_or(serde_json::Value::Null),
                ),
            }),
            ClaudeContentItem::ToolUse { tool_data, id: _ } => {
                let (entry, _, _) =
                    Self::build_tool_use_entry(tool_data, worktree_path, ToolStatus::Created);
                Some(entry)
            }
            ClaudeContentItem::ToolResult { .. } => {
                // TODO: Add proper ToolResult support to NormalizedEntry when the type system supports it
                None
            }
            ClaudeContentItem::Unknown => None,
        }
    }

    /// Extract action type from structured tool data
    fn extract_action_type(tool_data: &ClaudeToolData, worktree_path: &str) -> ActionType {
        match tool_data {
            ClaudeToolData::Read { file_path } => ActionType::FileRead {
                path: make_path_relative(file_path, worktree_path),
            },
            ClaudeToolData::Edit {
                file_path,
                old_string,
                new_string,
            } => {
                let changes = if old_string.is_some() || new_string.is_some() {
                    vec![FileChange::Edit {
                        unified_diff: create_unified_diff(
                            file_path,
                            &old_string.clone().unwrap_or_default(),
                            &new_string.clone().unwrap_or_default(),
                        ),
                        has_line_numbers: false,
                    }]
                } else {
                    vec![]
                };
                ActionType::FileEdit {
                    path: make_path_relative(file_path, worktree_path),
                    changes,
                }
            }
            ClaudeToolData::MultiEdit { file_path, edits } => {
                let changes: Vec<FileChange> = edits
                    .iter()
                    .filter(|edit| edit.old_string.is_some() || edit.new_string.is_some())
                    .map(|edit| FileChange::Edit {
                        unified_diff: create_unified_diff(
                            file_path,
                            &edit.old_string.clone().unwrap_or_default(),
                            &edit.new_string.clone().unwrap_or_default(),
                        ),
                        has_line_numbers: false,
                    })
                    .collect();
                ActionType::FileEdit {
                    path: make_path_relative(file_path, worktree_path),
                    changes,
                }
            }
            ClaudeToolData::Write { file_path, content } => {
                let diffs = vec![FileChange::Write {
                    content: content.clone(),
                }];
                ActionType::FileEdit {
                    path: make_path_relative(file_path, worktree_path),
                    changes: diffs,
                }
            }
            ClaudeToolData::Bash { command, .. } => ActionType::CommandRun {
                command: command.clone(),
                result: None,
                category: CommandCategory::from_command(command),
            },
            ClaudeToolData::Grep { pattern, .. } => ActionType::Search {
                query: pattern.clone(),
            },
            ClaudeToolData::WebFetch { url, .. } => ActionType::WebFetch { url: url.clone() },
            ClaudeToolData::WebSearch { query, .. } => ActionType::WebFetch { url: query.clone() },
            ClaudeToolData::Task {
                description,
                prompt,
                subagent_type,
            } => {
                let task_description = if let Some(desc) = description {
                    desc.clone()
                } else {
                    prompt.clone().unwrap_or_default()
                };
                ActionType::TaskCreate {
                    description: task_description,
                    subagent_type: subagent_type.clone(),
                    result: None,
                }
            }
            ClaudeToolData::ExitPlanMode { plan } => {
                ActionType::PlanPresentation { plan: plan.clone() }
            }
            ClaudeToolData::NotebookEdit { .. } => ActionType::Tool {
                tool_name: "NotebookEdit".to_string(),
                arguments: Some(serde_json::to_value(tool_data).unwrap_or(serde_json::Value::Null)),
                result: None,
            },
            ClaudeToolData::TodoWrite { todos } => ActionType::TodoManagement {
                todos: todos
                    .iter()
                    .map(|t| TodoItem {
                        content: t.content.clone(),
                        status: t.status.clone(),
                        priority: t.priority.clone(),
                    })
                    .collect(),
                operation: "write".to_string(),
            },
            ClaudeToolData::TodoRead { .. } => ActionType::TodoManagement {
                todos: vec![],
                operation: "read".to_string(),
            },
            ClaudeToolData::Glob { pattern, .. } => ActionType::Search {
                query: pattern.clone(),
            },
            ClaudeToolData::LS { .. } => ActionType::Other {
                description: "List directory".to_string(),
            },
            ClaudeToolData::Oracle { .. } => ActionType::Other {
                description: "Oracle".to_string(),
            },
            ClaudeToolData::Mermaid { .. } => ActionType::Other {
                description: "Mermaid diagram".to_string(),
            },
            ClaudeToolData::CodebaseSearchAgent { .. } => ActionType::Other {
                description: "Codebase search".to_string(),
            },
            ClaudeToolData::UndoEdit { .. } => ActionType::Other {
                description: "Undo edit".to_string(),
            },
            ClaudeToolData::AskUserQuestion { questions } => ActionType::AskUserQuestion {
                questions: questions
                    .iter()
                    .map(|q| AskUserQuestionItem {
                        question: q.question.clone(),
                        header: q.header.clone(),
                        options: q
                            .options
                            .iter()
                            .map(|o| AskUserQuestionOption {
                                label: o.label.clone(),
                                description: o.description.clone(),
                            })
                            .collect(),
                        multi_select: q.multi_select,
                    })
                    .collect(),
            },
            ClaudeToolData::Unknown { .. } => {
                // Surface MCP tools as generic Tool with args
                let name = tool_data.get_name();
                if name.starts_with("mcp__") {
                    let parts: Vec<&str> = name.split("__").collect();
                    let label = if parts.len() >= 3 {
                        format!("mcp:{}:{}", parts[1], parts[2])
                    } else {
                        name.to_string()
                    };
                    // Extract `input` if present by serializing then deserializing to a tiny struct
                    let args = serde_json::to_value(tool_data)
                        .ok()
                        .and_then(|v| serde_json::from_value::<ClaudeToolWithInput>(v).ok())
                        .map(|w| w.input)
                        .unwrap_or(serde_json::Value::Null);
                    ActionType::Tool {
                        tool_name: label,
                        arguments: Some(args),
                        result: None,
                    }
                } else {
                    ActionType::Other {
                        description: format!("Tool: {}", tool_data.get_name()),
                    }
                }
            }
        }
    }

    /// Convert Claude JSON to normalized patches
    fn normalize_entries(
        &mut self,
        claude_json: &ClaudeJson,
        worktree_path: &str,
        entry_index_provider: &EntryIndexProvider,
    ) -> Vec<json_patch::Patch> {
        let mut patches = Vec::new();
        match claude_json {
            ClaudeJson::System {
                subtype,
                api_key_source,
                model,
                status,
                tool_use_id,
                description,
                task_type,
                prompt,
                summary,
                ..
            } => {
                // emit billing warning if required
                if let Some(warning) = Self::warn_if_unmanaged_key(api_key_source) {
                    let idx = entry_index_provider.next();
                    patches.push(ConversationPatch::add_normalized_entry(idx, warning));
                }

                // keep the existing behaviour for the normal system message
                match subtype.as_deref() {
                    Some("init") => {
                        if self.main_model_name.is_none() {
                            // this name matches the model names in the usage report in the result message
                            if let Some(model) = model {
                                self.main_model_name = Some(model.clone());
                                if model.contains("[1m]") {
                                    self.main_model_context_window = 1_000_000;
                                }
                            }
                        }
                        // Skip system init messages because it doesn't contain the actual model that will be used in assistant messages in case of claude-code-router.
                        // We'll send system initialized message with first assistant message that has a model field.
                    }
                    Some("status") => {
                        if let Some(status) = status {
                            patches.push(add_system_message(status.clone(), entry_index_provider));
                        }
                    }
                    Some("compact_boundary") => {}
                    Some("task_started") => {
                        if let Some(tool_use_id) = tool_use_id
                            && !self.tool_map.contains_key(tool_use_id)
                        {
                            let desc = description.clone().unwrap_or_else(|| "Task".to_string());
                            let subagent_type = task_type.clone();
                            let entry = Self::tool_use_entry(
                                "Task".to_string(),
                                ActionType::TaskCreate {
                                    description: desc.clone(),
                                    subagent_type: subagent_type.clone(),
                                    result: None,
                                },
                                ToolStatus::Created,
                                desc.clone(),
                            );
                            let idx = entry_index_provider.next();
                            patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                            self.tool_map.insert(
                                tool_use_id.clone(),
                                ClaudeToolCallInfo {
                                    entry_index: idx,
                                    tool_name: "Task".to_string(),
                                    tool_data: ClaudeToolData::Task {
                                        subagent_type,
                                        description: description.clone(),
                                        prompt: prompt.clone(),
                                    },
                                    content: desc,
                                },
                            );
                        }
                    }
                    Some("task_progress") => {
                        if let (Some(tool_use_id), Some(desc)) = (tool_use_id, description)
                            && let Some(info) = self.tool_map.get(tool_use_id).cloned()
                        {
                            let subagent_type =
                                if let ClaudeToolData::Task { subagent_type, .. } = &info.tool_data
                                {
                                    subagent_type.clone()
                                } else {
                                    None
                                };
                            let entry = Self::tool_use_entry(
                                info.tool_name.clone(),
                                ActionType::TaskCreate {
                                    description: info.content.clone(),
                                    subagent_type,
                                    result: None,
                                },
                                ToolStatus::Created,
                                desc.clone(),
                            );
                            patches.push(ConversationPatch::replace(info.entry_index, entry));
                        }
                    }
                    Some("task_notification") => {
                        if let Some(tool_use_id) = tool_use_id
                            && let Some(info) = self.tool_map.get(tool_use_id).cloned()
                        {
                            let task_status = match status.as_deref() {
                                Some("failed") | Some("error") => ToolStatus::Failed,
                                _ => ToolStatus::Success,
                            };
                            let subagent_type =
                                if let ClaudeToolData::Task { subagent_type, .. } = &info.tool_data
                                {
                                    subagent_type.clone()
                                } else {
                                    None
                                };
                            let desc = summary
                                .clone()
                                .or(description.clone())
                                .unwrap_or_else(|| info.content.clone());
                            let entry = Self::tool_use_entry(
                                info.tool_name.clone(),
                                ActionType::TaskCreate {
                                    description: desc.clone(),
                                    subagent_type,
                                    result: None,
                                },
                                task_status,
                                desc,
                            );
                            patches.push(ConversationPatch::replace(info.entry_index, entry));
                        }
                    }
                    Some(subtype) => {
                        let entry = NormalizedEntry {
                            timestamp: None,
                            entry_type: NormalizedEntryType::SystemMessage,
                            content: format!("System: {subtype}"),
                            metadata: Some(
                                serde_json::to_value(claude_json)
                                    .unwrap_or(serde_json::Value::Null),
                            ),
                        };
                        let idx = entry_index_provider.next();
                        patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                    }
                    None => {
                        let entry = NormalizedEntry {
                            timestamp: None,
                            entry_type: NormalizedEntryType::SystemMessage,
                            content: "System message".to_string(),
                            metadata: Some(
                                serde_json::to_value(claude_json)
                                    .unwrap_or(serde_json::Value::Null),
                            ),
                        };
                        let idx = entry_index_provider.next();
                        patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                    }
                }
            }
            ClaudeJson::Assistant { message, .. } => {
                if let Some(patch) = extract_model_name(self, message, entry_index_provider) {
                    patches.push(patch);
                }

                let mut streaming_message_state = message
                    .id
                    .as_ref()
                    .and_then(|id| self.streaming_messages.remove(id));

                for (content_index, item) in message.content.items().enumerate() {
                    let entry_index = streaming_message_state
                        .as_mut()
                        .and_then(|state| state.content_entry_index(content_index));

                    match item {
                        ClaudeContentItem::ToolUse { id, tool_data } => {
                            let (entry, tool_name, content_text) = Self::build_tool_use_entry(
                                tool_data,
                                worktree_path,
                                ToolStatus::Created,
                            );
                            let existing_idx = entry_index
                                .or_else(|| self.tool_map.get(id).map(|info| info.entry_index));
                            let is_new = existing_idx.is_none();
                            let id_num =
                                existing_idx.unwrap_or_else(|| entry_index_provider.next());
                            self.tool_map.insert(
                                id.clone(),
                                ClaudeToolCallInfo {
                                    entry_index: id_num,
                                    tool_name: tool_name.clone(),
                                    tool_data: tool_data.clone(),
                                    content: content_text,
                                },
                            );
                            let patch = if is_new {
                                ConversationPatch::add_normalized_entry(id_num, entry)
                            } else {
                                ConversationPatch::replace(id_num, entry)
                            };
                            patches.push(patch);
                        }
                        ClaudeContentItem::Text { .. } | ClaudeContentItem::Thinking { .. } => {
                            if let Some(entry) = Self::content_item_to_normalized_entry(
                                item,
                                &message.role,
                                worktree_path,
                                &mut self.last_assistant_message,
                            ) {
                                let is_new = entry_index.is_none();
                                let idx =
                                    entry_index.unwrap_or_else(|| entry_index_provider.next());
                                let patch = if is_new {
                                    ConversationPatch::add_normalized_entry(idx, entry)
                                } else {
                                    ConversationPatch::replace(idx, entry)
                                };
                                patches.push(patch);
                            }
                        }
                        ClaudeContentItem::ToolResult { .. } => {}
                        ClaudeContentItem::Unknown => {}
                    }
                }
            }
            ClaudeJson::User {
                message,
                is_synthetic,
                is_replay,
                ..
            } => {
                // Skip replay messages entirely - they're historical context from resumed sessions
                if *is_replay {
                    return patches;
                }

                if matches!(self.strategy, HistoryStrategy::NativeClaude) && !*is_synthetic {
                    for item in message.content.items() {
                        if let ClaudeContentItem::Text { text } = item {
                            let entry = NormalizedEntry {
                                timestamp: None,
                                entry_type: NormalizedEntryType::UserMessage,
                                content: text.clone(),
                                metadata: Some(
                                    serde_json::to_value(item).unwrap_or(serde_json::Value::Null),
                                ),
                            };
                            let id = entry_index_provider.next();
                            patches.push(ConversationPatch::add_normalized_entry(id, entry));
                        }
                    }
                    if let Some(text) = message.content.as_text() {
                        let entry = NormalizedEntry {
                            timestamp: None,
                            entry_type: NormalizedEntryType::UserMessage,
                            content: text.clone(),
                            metadata: Some(serde_json::Value::String(text.clone())),
                        };
                        let id = entry_index_provider.next();
                        patches.push(ConversationPatch::add_normalized_entry(id, entry));
                    }
                }

                if *is_synthetic {
                    for item in message.content.items() {
                        if let ClaudeContentItem::Text { text } = item {
                            let entry = NormalizedEntry {
                                timestamp: None,
                                entry_type: NormalizedEntryType::SystemMessage,
                                content: text.clone(),
                                metadata: None,
                            };
                            let id = entry_index_provider.next();
                            patches.push(ConversationPatch::add_normalized_entry(id, entry));
                        }
                    }
                }

                if !matches!(self.strategy, HistoryStrategy::NativeClaude)
                    && let Some(mut text) = message.content.as_text().cloned()
                {
                    if text.starts_with("<local-command-stdout>")
                        && text.ends_with("</local-command-stdout>")
                    {
                        text = text
                            .trim_start_matches("<local-command-stdout>")
                            .trim_end_matches("</local-command-stdout>")
                            .to_string();
                    }
                    patches.push(add_system_message(text.clone(), entry_index_provider));
                }

                for item in message.content.items() {
                    if let ClaudeContentItem::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } = item
                        && let Some(info) = self.tool_map.get(tool_use_id).cloned()
                    {
                        let is_command = matches!(info.tool_data, ClaudeToolData::Bash { .. });

                        let _display_tool_name = if is_command {
                            info.tool_name.clone()
                        } else {
                            let raw_name = info.tool_data.get_name().to_string();
                            if raw_name.starts_with("mcp__") {
                                let parts: Vec<&str> = raw_name.split("__").collect();
                                if parts.len() >= 3 {
                                    format!("mcp:{}:{}", parts[1], parts[2])
                                } else {
                                    raw_name
                                }
                            } else {
                                raw_name
                            }
                        };

                        if is_command {
                            let content_str = if let Some(s) = content.as_str() {
                                s.to_string()
                            } else {
                                content.to_string()
                            };

                            let result = if let Ok(result) =
                                serde_json::from_str::<AmpBashResult>(&content_str)
                            {
                                Some(crate::logs::CommandRunResult {
                                    exit_status: Some(crate::logs::CommandExitStatus::ExitCode {
                                        code: result.exit_code,
                                    }),
                                    output: Some(result.output),
                                })
                            } else {
                                Some(crate::logs::CommandRunResult {
                                    exit_status: (*is_error).map(|is_error| {
                                        crate::logs::CommandExitStatus::Success {
                                            success: !is_error,
                                        }
                                    }),
                                    output: Some(content_str),
                                })
                            };

                            let status = if is_error.unwrap_or(false) {
                                ToolStatus::Failed
                            } else {
                                ToolStatus::Success
                            };

                            let entry = Self::tool_use_entry(
                                info.tool_name.clone(),
                                ActionType::CommandRun {
                                    command: info.content.clone(),
                                    result,
                                    category: CommandCategory::from_command(&info.content),
                                },
                                status,
                                info.content.clone(),
                            );
                            patches.push(ConversationPatch::replace(info.entry_index, entry));
                        } else if matches!(info.tool_data, ClaudeToolData::Task { .. }) {
                            // Handle Task tool results - capture subagent output
                            let (res_type, res_value) =
                                Self::normalize_claude_tool_result_value(content);

                            let status = if is_error.unwrap_or(false) {
                                ToolStatus::Failed
                            } else {
                                ToolStatus::Success
                            };

                            // Extract subagent_type from the original tool_data
                            let subagent_type =
                                if let ClaudeToolData::Task { subagent_type, .. } = &info.tool_data
                                {
                                    subagent_type.clone()
                                } else {
                                    None
                                };

                            let entry = Self::tool_use_entry(
                                info.tool_name.clone(),
                                ActionType::TaskCreate {
                                    description: info.content.clone(),
                                    subagent_type,
                                    result: Some(crate::logs::ToolResult {
                                        r#type: res_type,
                                        value: res_value,
                                    }),
                                },
                                status,
                                info.content.clone(),
                            );
                            patches.push(ConversationPatch::replace(info.entry_index, entry));
                        } else if matches!(
                            info.tool_data,
                            ClaudeToolData::Unknown { .. }
                                | ClaudeToolData::Oracle { .. }
                                | ClaudeToolData::Mermaid { .. }
                                | ClaudeToolData::CodebaseSearchAgent { .. }
                                | ClaudeToolData::NotebookEdit { .. }
                        ) {
                            let (res_type, res_value) =
                                Self::normalize_claude_tool_result_value(content);

                            let args_to_show = serde_json::to_value(&info.tool_data)
                                .ok()
                                .and_then(|v| serde_json::from_value::<ClaudeToolWithInput>(v).ok())
                                .map(|w| w.input)
                                .unwrap_or(serde_json::Value::Null);

                            let tool_name = info.tool_data.get_name().to_string();
                            let is_mcp = tool_name.starts_with("mcp__");
                            let label = if is_mcp {
                                let parts: Vec<&str> = tool_name.split("__").collect();
                                if parts.len() >= 3 {
                                    format!("mcp:{}:{}", parts[1], parts[2])
                                } else {
                                    tool_name.clone()
                                }
                            } else {
                                tool_name.clone()
                            };

                            let status = if is_error.unwrap_or(false) {
                                ToolStatus::Failed
                            } else {
                                ToolStatus::Success
                            };

                            let entry = Self::tool_use_entry(
                                label.clone(),
                                ActionType::Tool {
                                    tool_name: label,
                                    arguments: Some(args_to_show),
                                    result: Some(crate::logs::ToolResult {
                                        r#type: res_type,
                                        value: res_value,
                                    }),
                                },
                                status,
                                info.content.clone(),
                            );
                            patches.push(ConversationPatch::replace(info.entry_index, entry));
                        }
                        // Note: With control protocol, denials are handled via protocol messages
                        // rather than error content parsing
                    }
                }
            }
            ClaudeJson::ToolUse { tool_data, id, .. } => {
                let (entry, tool_name_value, content_text) =
                    Self::build_tool_use_entry(tool_data, worktree_path, ToolStatus::Created);
                let existing = self.tool_map.get(id);
                let (idx, is_new) = if let Some(info) = existing {
                    (info.entry_index, false)
                } else {
                    (entry_index_provider.next(), true)
                };
                let patch = if is_new {
                    ConversationPatch::add_normalized_entry(idx, entry)
                } else {
                    ConversationPatch::replace(idx, entry)
                };
                patches.push(patch);

                self.tool_map.insert(
                    id.clone(),
                    ClaudeToolCallInfo {
                        entry_index: idx,
                        tool_name: tool_name_value,
                        tool_data: tool_data.clone(),
                        content: content_text,
                    },
                );
            }
            ClaudeJson::ToolResult { .. } => {
                // Add proper ToolResult support to NormalizedEntry when the type system supports it
            }
            ClaudeJson::StreamEvent {
                event,
                parent_tool_use_id,
                ..
            } => match event {
                ClaudeStreamEvent::MessageStart { message } => {
                    if message.role == "assistant" {
                        if let Some(patch) = extract_model_name(self, message, entry_index_provider)
                        {
                            patches.push(patch);
                        }

                        if let Some(message_id) = message.id.clone() {
                            self.streaming_messages.insert(
                                message_id.clone(),
                                StreamingMessageState::new(message.role.clone()),
                            );
                            self.streaming_message_id = Some(message_id);
                        } else {
                            self.streaming_message_id = None;
                        }
                    } else {
                        self.streaming_message_id = None;
                    }
                }
                ClaudeStreamEvent::ContentBlockStart {
                    index,
                    content_block,
                } => {
                    if let Some(state) = self
                        .streaming_message_id
                        .as_ref()
                        .and_then(|id| self.streaming_messages.get_mut(id))
                    {
                        state.content_block_start(*index, content_block.clone());
                    }
                }
                ClaudeStreamEvent::ContentBlockDelta { index, delta } => {
                    if let Some(state) = self
                        .streaming_message_id
                        .as_ref()
                        .and_then(|id| self.streaming_messages.get_mut(id))
                        && let Some(patch) = state.apply_content_block_delta(
                            *index,
                            delta,
                            worktree_path,
                            entry_index_provider,
                            &mut self.last_assistant_message,
                        )
                    {
                        patches.push(patch);
                    }
                }
                ClaudeStreamEvent::ContentBlockStop { .. } => {}
                ClaudeStreamEvent::MessageDelta { usage, .. } => {
                    // do not report context token usage for subagents
                    if parent_tool_use_id.is_none()
                        && let Some(usage) = usage
                    {
                        let input_tokens = usage.input_tokens.unwrap_or(0)
                            + usage.cache_creation_input_tokens.unwrap_or(0)
                            + usage.cache_read_input_tokens.unwrap_or(0);
                        let output_tokens = usage.output_tokens.unwrap_or(0);
                        let total_tokens = input_tokens + output_tokens;
                        self.context_tokens_used = total_tokens as u32;

                        patches.push(self.add_token_usage_entry(entry_index_provider));
                    }
                }
                ClaudeStreamEvent::MessageStop => {
                    if let Some(message_id) = self.streaming_message_id.take() {
                        let _ = self.streaming_messages.remove(&message_id);
                    }
                }
                ClaudeStreamEvent::Unknown => {}
            },
            ClaudeJson::Result {
                model_usage,
                subtype,
                result,
                ..
            } => {
                // get the real model context window and correct the context usage entry
                if let Some(context_window) = model_usage.as_ref().and_then(|model_usage| {
                    self.main_model_name
                        .as_ref()
                        .and_then(|name| model_usage.get(name))
                        .and_then(|usage| usage.context_window)
                }) {
                    self.main_model_context_window = context_window;
                    patches.push(self.add_token_usage_entry(entry_index_provider));
                }

                if matches!(subtype.as_deref(), Some("success"))
                    && let Some(text) = result.as_ref().and_then(|v| v.as_str())
                    && (self.last_assistant_message.is_none()
                        || matches!(&self.last_assistant_message, Some(message) if !message.contains(text)))
                {
                    let entry = NormalizedEntry {
                        timestamp: None,
                        entry_type: NormalizedEntryType::AssistantMessage,
                        content: text.to_string(),
                        metadata: Some(
                            serde_json::to_value(claude_json).unwrap_or(serde_json::Value::Null),
                        ),
                    };
                    let idx = entry_index_provider.next();
                    patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                }
            }
            ClaudeJson::ApprovalRequested {
                tool_call_id,
                tool_name: _,
                approval_id,
            } => {
                self.replace_tool_entry_status(
                    tool_call_id,
                    ToolStatus::PendingApproval {
                        approval_id: approval_id.clone(),
                    },
                    worktree_path,
                    &mut patches,
                );
            }
            ClaudeJson::ApprovalResponse {
                tool_call_id,
                tool_name,
                approval_status,
            } => {
                if let Some(status) = ToolStatus::from_approval_status(approval_status) {
                    self.replace_tool_entry_status(
                        tool_call_id,
                        status,
                        worktree_path,
                        &mut patches,
                    );
                }

                let entry_opt = match approval_status {
                    ApprovalStatus::Pending | ApprovalStatus::Approved => None,
                    ApprovalStatus::Denied { reason } => Some(NormalizedEntry {
                        timestamp: None,
                        entry_type: NormalizedEntryType::UserFeedback {
                            denied_tool: tool_name.clone(),
                        },
                        content: reason
                            .as_ref()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "User denied this tool use request".to_string()),
                        metadata: None,
                    }),
                    ApprovalStatus::TimedOut => Some(NormalizedEntry {
                        timestamp: None,
                        entry_type: NormalizedEntryType::ErrorMessage {
                            error_type: NormalizedEntryError::Other,
                        },
                        content: format!("Approval timed out for tool {tool_name}"),
                        metadata: None,
                    }),
                };

                if let Some(entry) = entry_opt {
                    let idx = entry_index_provider.next();
                    patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                }
            }
            ClaudeJson::QuestionResponse {
                tool_call_id,
                tool_name: _,
                question_status,
            } => {
                let status = ToolStatus::from_question_status(question_status);
                self.replace_tool_entry_status(tool_call_id, status, worktree_path, &mut patches);
                let entry_opt = match question_status {
                    QuestionStatus::Answered { answers } => {
                        let qa_pairs: Vec<AnsweredQuestion> = answers
                            .iter()
                            .map(|qa| AnsweredQuestion {
                                question: qa.question.clone(),
                                answer: qa.answer.clone(),
                            })
                            .collect();
                        Some(NormalizedEntry {
                            timestamp: None,
                            entry_type: NormalizedEntryType::UserAnsweredQuestions {
                                answers: qa_pairs,
                            },
                            content: format!(
                                "Answered {} question{}",
                                answers.len(),
                                if answers.len() != 1 { "s" } else { "" }
                            ),
                            metadata: None,
                        })
                    }
                    QuestionStatus::TimedOut => None,
                };

                if let Some(entry) = entry_opt {
                    let idx = entry_index_provider.next();
                    patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                }
            }
            ClaudeJson::Unknown { data } => {
                let entry = NormalizedEntry {
                    timestamp: None,
                    entry_type: NormalizedEntryType::SystemMessage,
                    content: format!(
                        "Unrecognized JSON message: {}",
                        serde_json::to_value(data).unwrap_or_default()
                    ),
                    metadata: None,
                };
                let idx = entry_index_provider.next();
                patches.push(ConversationPatch::add_normalized_entry(idx, entry));
            }
            ClaudeJson::ControlRequest { .. }
            | ClaudeJson::ControlResponse { .. }
            | ClaudeJson::ControlCancelRequest { .. }
            | ClaudeJson::RateLimitEvent { .. } => {}
        }
        patches
    }
    /// Generate concise, readable content for tool usage using structured data
    fn generate_concise_content(
        tool_data: &ClaudeToolData,
        action_type: &ActionType,
        worktree_path: &str,
    ) -> String {
        match action_type {
            ActionType::FileRead { path } => path.to_string(),
            ActionType::FileEdit { path, .. } => path.to_string(),
            ActionType::CommandRun { command, .. } => command.to_string(),
            ActionType::Search { query } => query.to_string(),
            ActionType::WebFetch { url } => url.to_string(),
            ActionType::TaskCreate { description, .. } => {
                if description.is_empty() {
                    "Task".to_string()
                } else {
                    format!("Task: `{description}`")
                }
            }
            ActionType::Tool { .. } => match tool_data {
                ClaudeToolData::NotebookEdit { notebook_path, .. } => {
                    format!("`{}`", make_path_relative(notebook_path, worktree_path))
                }
                ClaudeToolData::Unknown { .. } => {
                    let name = tool_data.get_name();
                    if name.starts_with("mcp__") {
                        let parts: Vec<&str> = name.split("__").collect();
                        if parts.len() >= 3 {
                            return format!("mcp:{}:{}", parts[1], parts[2]);
                        }
                    }
                    name.to_string()
                }
                _ => tool_data.get_name().to_string(),
            },
            ActionType::PlanPresentation { plan } => plan.clone(),
            ActionType::TodoManagement { .. } => "TODO list updated".to_string(),
            ActionType::AskUserQuestion { questions } => {
                if questions.len() == 1 {
                    questions[0].question.clone()
                } else {
                    format!("{} questions", questions.len())
                }
            }
            ActionType::Other { description: _ } => match tool_data {
                ClaudeToolData::LS { path } => {
                    let relative_path = make_path_relative(path, worktree_path);
                    if relative_path.is_empty() {
                        "List directory".to_string()
                    } else {
                        format!("List directory: {relative_path}")
                    }
                }
                ClaudeToolData::Glob { pattern, path, .. } => {
                    if let Some(search_path) = path {
                        format!(
                            "Find files: `{}` in {}",
                            pattern,
                            make_path_relative(search_path, worktree_path)
                        )
                    } else {
                        format!("Find files: `{pattern}`")
                    }
                }
                ClaudeToolData::Oracle { task, .. } => {
                    if let Some(t) = task {
                        format!("Oracle: `{t}`")
                    } else {
                        "Oracle".to_string()
                    }
                }
                ClaudeToolData::Mermaid { .. } => "Mermaid diagram".to_string(),
                ClaudeToolData::CodebaseSearchAgent { query, path, .. } => {
                    match (query.as_ref(), path.as_ref()) {
                        (Some(q), Some(p)) if !q.is_empty() && !p.is_empty() => format!(
                            "Codebase search: `{}` in {}",
                            q,
                            make_path_relative(p, worktree_path)
                        ),
                        (Some(q), _) if !q.is_empty() => format!("Codebase search: `{q}`"),
                        _ => "Codebase search".to_string(),
                    }
                }
                ClaudeToolData::UndoEdit { path, .. } => {
                    if let Some(p) = path.as_ref() {
                        let rel = make_path_relative(p, worktree_path);
                        if rel.is_empty() {
                            "Undo edit".to_string()
                        } else {
                            format!("Undo edit: `{rel}`")
                        }
                    } else {
                        "Undo edit".to_string()
                    }
                }
                _ => tool_data.get_name().to_string(),
            },
        }
    }

    fn add_token_usage_entry(
        &mut self,
        entry_index_provider: &EntryIndexProvider,
    ) -> json_patch::Patch {
        let entry = NormalizedEntry {
            timestamp: None,
            entry_type: NormalizedEntryType::TokenUsageInfo(crate::logs::TokenUsageInfo {
                total_tokens: self.context_tokens_used,
                model_context_window: self.main_model_context_window,
            }),
            content: format!(
                "Tokens used: {} / Context window: {}",
                self.context_tokens_used, self.main_model_context_window
            ),
            metadata: None,
        };
        let idx = entry_index_provider.next();
        ConversationPatch::add_normalized_entry(idx, entry)
    }
}

fn add_system_message(
    content: String,
    entry_index_provider: &EntryIndexProvider,
) -> json_patch::Patch {
    let entry = NormalizedEntry {
        timestamp: None,
        entry_type: NormalizedEntryType::SystemMessage,
        content,
        metadata: None,
    };
    let id = entry_index_provider.next();
    ConversationPatch::add_normalized_entry(id, entry)
}

fn extract_model_name(
    processor: &mut ClaudeLogProcessor,
    message: &ClaudeMessage,
    entry_index_provider: &EntryIndexProvider,
) -> Option<json_patch::Patch> {
    if processor.model_name.is_none()
        && let Some(model) = message.model.as_ref()
    {
        processor.model_name = Some(model.clone());
        let entry = NormalizedEntry {
            timestamp: None,
            entry_type: NormalizedEntryType::SystemMessage,
            content: format!("System initialized with model: {model}"),
            metadata: None,
        };
        let id = entry_index_provider.next();
        Some(ConversationPatch::add_normalized_entry(id, entry))
    } else {
        None
    }
}

struct StreamingMessageState {
    role: String,
    contents: HashMap<usize, StreamingContentState>,
}

impl StreamingMessageState {
    fn new(role: String) -> Self {
        Self {
            role,
            contents: HashMap::new(),
        }
    }

    fn content_block_start(&mut self, index: usize, content_block: ClaudeContentItem) {
        if let Some(state) = StreamingContentState::from_content_block(content_block) {
            self.contents.insert(index, state);
        }
    }

    fn apply_content_block_delta(
        &mut self,
        index: usize,
        delta: &ClaudeContentBlockDelta,
        worktree_path: &str,
        entry_index_provider: &EntryIndexProvider,
        last_assistant_message: &mut Option<String>,
    ) -> Option<json_patch::Patch> {
        if let std::collections::hash_map::Entry::Vacant(e) = self.contents.entry(index) {
            let new_state = StreamingContentState::from_delta(delta)?;
            e.insert(new_state);
        }

        let entry_state = self.contents.get_mut(&index)?;
        entry_state.apply_content_delta(delta);

        let content_item = entry_state.to_content_item();
        let entry = ClaudeLogProcessor::content_item_to_normalized_entry(
            &content_item,
            &self.role,
            worktree_path,
            last_assistant_message,
        )?;

        if let Some(existing_index) = entry_state.entry_index {
            Some(ConversationPatch::replace(existing_index, entry))
        } else {
            let entry_index = entry_index_provider.next();
            entry_state.entry_index = Some(entry_index);
            Some(ConversationPatch::add_normalized_entry(entry_index, entry))
        }
    }

    fn content_entry_index(&self, content_index: usize) -> Option<usize> {
        self.contents
            .get(&content_index)
            .and_then(|s| s.entry_index)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamingContentKind {
    Text,
    Thinking,
}

struct StreamingContentState {
    kind: StreamingContentKind,
    buffer: String,
    entry_index: Option<usize>,
}

impl StreamingContentState {
    fn from_content_block(content_block: ClaudeContentItem) -> Option<Self> {
        match content_block {
            ClaudeContentItem::Text { text } => Some(Self {
                kind: StreamingContentKind::Text,
                buffer: text,
                entry_index: None,
            }),
            ClaudeContentItem::Thinking { thinking } => Some(Self {
                kind: StreamingContentKind::Thinking,
                buffer: thinking,
                entry_index: None,
            }),
            _ => None,
        }
    }

    fn from_delta(delta: &ClaudeContentBlockDelta) -> Option<Self> {
        match delta {
            ClaudeContentBlockDelta::TextDelta { .. } => Some(Self {
                kind: StreamingContentKind::Text,
                buffer: String::new(),
                entry_index: None,
            }),
            ClaudeContentBlockDelta::ThinkingDelta { .. } => Some(Self {
                kind: StreamingContentKind::Thinking,
                buffer: String::new(),
                entry_index: None,
            }),
            _ => None,
        }
    }

    fn apply_content_delta(&mut self, delta: &ClaudeContentBlockDelta) {
        match (self.kind, delta) {
            (StreamingContentKind::Text, ClaudeContentBlockDelta::TextDelta { text }) => {
                self.buffer.push_str(text);
            }
            (
                StreamingContentKind::Thinking,
                ClaudeContentBlockDelta::ThinkingDelta { thinking },
            ) => {
                self.buffer.push_str(thinking);
            }
            // Signature deltas are sent at the end of thinking blocks for verification;
            // they don't contain display content so we ignore them.
            (StreamingContentKind::Thinking, ClaudeContentBlockDelta::SignatureDelta { .. }) => {}
            _ => {
                tracing::warn!(
                    "Mismatched content types: delta {:?}, kind {:?}",
                    delta,
                    self.kind
                );
            }
        }
    }

    fn to_content_item(&self) -> ClaudeContentItem {
        match self.kind {
            StreamingContentKind::Text => ClaudeContentItem::Text {
                text: self.buffer.clone(),
            },
            StreamingContentKind::Thinking => ClaudeContentItem::Thinking {
                thinking: self.buffer.clone(),
            },
        }
    }
}

// Data structures for parsing Claude's JSON output format
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClaudeJson {
    System {
        subtype: Option<String>,
        session_id: Option<String>,
        cwd: Option<String>,
        tools: Option<Vec<serde_json::Value>>,
        model: Option<String>,
        #[serde(default, rename = "apiKeySource")]
        api_key_source: Option<String>,
        status: Option<String>,
        #[serde(default)]
        slash_commands: Vec<String>,
        #[serde(default)]
        plugins: Vec<ClaudePlugin>,
        #[serde(default)]
        agents: Vec<String>,
        #[serde(default)]
        task_id: Option<String>,
        #[serde(default)]
        tool_use_id: Option<String>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        task_type: Option<String>,
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        last_tool_name: Option<String>,
    },
    Assistant {
        message: ClaudeMessage,
        session_id: Option<String>,
        #[serde(default)]
        uuid: Option<String>,
    },
    User {
        message: ClaudeMessage,
        session_id: Option<String>,
        #[serde(default)]
        uuid: Option<String>,
        #[serde(default, rename = "isSynthetic")]
        is_synthetic: bool,
        #[serde(default, rename = "isReplay")]
        is_replay: bool,
    },
    ToolUse {
        id: String,
        tool_name: String,
        #[serde(flatten)]
        tool_data: ClaudeToolData,
        session_id: Option<String>,
    },
    ToolResult {
        result: serde_json::Value,
        is_error: Option<bool>,
        session_id: Option<String>,
    },
    StreamEvent {
        event: ClaudeStreamEvent,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        parent_tool_use_id: Option<String>,
        #[serde(default)]
        uuid: Option<String>,
    },
    Result {
        #[serde(default)]
        subtype: Option<String>,
        #[serde(default, alias = "isError")]
        is_error: Option<bool>,
        #[serde(default, alias = "durationMs")]
        duration_ms: Option<u64>,
        #[serde(default)]
        result: Option<serde_json::Value>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default, alias = "numTurns")]
        num_turns: Option<u32>,
        #[serde(default, alias = "sessionId")]
        session_id: Option<String>,
        #[serde(default, alias = "modelUsage")]
        model_usage: Option<HashMap<String, ClaudeModelUsage>>,
        #[serde(default)]
        usage: Option<ClaudeUsage>,
    },
    ApprovalRequested {
        tool_call_id: String,
        tool_name: String,
        approval_id: String,
    },
    ApprovalResponse {
        tool_call_id: String,
        tool_name: String,
        approval_status: ApprovalStatus,
    },
    QuestionResponse {
        tool_call_id: String,
        tool_name: String,
        question_status: QuestionStatus,
    },
    ControlRequest {
        request_id: String,
        request: ControlRequestType,
    },
    ControlResponse {
        response: ControlResponseType,
    },
    ControlCancelRequest {
        request_id: String,
    },
    RateLimitEvent {
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        rate_limit_info: Option<serde_json::Value>,
    },
    // Catch-all for unknown message types
    #[serde(untagged)]
    Unknown {
        #[serde(flatten)]
        data: HashMap<String, serde_json::Value>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ClaudePlugin {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct ClaudeMessage {
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub message_type: Option<String>,
    pub role: String,
    pub model: Option<String>,
    pub content: ClaudeMessageContent,
    pub stop_reason: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum ClaudeMessageContent {
    Array(Vec<ClaudeContentItem>),
    Text(String),
}

impl ClaudeMessageContent {
    fn items(&self) -> impl Iterator<Item = &ClaudeContentItem> {
        match self {
            ClaudeMessageContent::Array(items) => items.iter(),
            ClaudeMessageContent::Text(_) => [].iter(),
        }
    }

    fn as_text(&self) -> Option<&String> {
        match self {
            ClaudeMessageContent::Text(s) => Some(s),
            _ => None,
        }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "type")]
pub enum ClaudeContentItem {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "thinking")]
    Thinking { thinking: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        #[serde(flatten)]
        tool_data: ClaudeToolData,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: serde_json::Value,
        is_error: Option<bool>,
    },
    /// Any content-block type we don't model yet (e.g. a new block type added
    /// by a newer Claude CLI). Captured so one unknown block can't fail the
    /// whole message parse and drop its sibling text/tool content.
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "type")]
pub enum ClaudeStreamEvent {
    #[serde(rename = "message_start")]
    MessageStart { message: ClaudeMessage },
    #[serde(rename = "content_block_start")]
    ContentBlockStart {
        index: usize,
        content_block: ClaudeContentItem,
    },
    #[serde(rename = "content_block_delta")]
    ContentBlockDelta {
        index: usize,
        delta: ClaudeContentBlockDelta,
    },
    #[serde(rename = "content_block_stop")]
    ContentBlockStop { index: usize },
    #[serde(rename = "message_delta")]
    MessageDelta {
        #[serde(default)]
        delta: Option<ClaudeMessageDelta>,
        #[serde(default)]
        usage: Option<ClaudeUsage>,
    },
    #[serde(rename = "message_stop")]
    MessageStop,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "type")]
pub enum ClaudeContentBlockDelta {
    #[serde(rename = "text_delta")]
    TextDelta { text: String },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta { thinking: String },
    #[serde(rename = "signature_delta")]
    SignatureDelta {
        #[serde(default)]
        signature: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct ClaudeMessageDelta {
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub stop_sequence: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct ClaudeUsage {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default, rename = "cache_creation_input_tokens")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, rename = "cache_read_input_tokens")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    pub service_tier: Option<String>,
}

/// Per-model usage statistics from result message
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeModelUsage {
    #[serde(default)]
    pub context_window: Option<u32>,
}

/// Structured tool data for Claude tools based on real samples
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "name", content = "input")]
pub enum ClaudeToolData {
    #[serde(rename = "TodoWrite", alias = "todo_write")]
    TodoWrite {
        todos: Vec<ClaudeTodoItem>,
    },
    #[serde(rename = "Task", alias = "task", alias = "Agent")]
    Task {
        subagent_type: Option<String>,
        description: Option<String>,
        prompt: Option<String>,
    },
    #[serde(rename = "Glob", alias = "glob")]
    Glob {
        #[serde(alias = "filePattern")]
        pattern: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        limit: Option<u32>,
    },
    #[serde(rename = "LS", alias = "list_directory", alias = "ls")]
    LS {
        path: String,
    },
    #[serde(rename = "Read", alias = "read")]
    Read {
        #[serde(alias = "path")]
        file_path: String,
    },
    #[serde(rename = "Bash", alias = "bash")]
    Bash {
        #[serde(alias = "cmd", alias = "command_line")]
        command: String,
        #[serde(default)]
        description: Option<String>,
    },
    #[serde(rename = "Grep", alias = "grep")]
    Grep {
        pattern: String,
        #[serde(default)]
        output_mode: Option<String>,
        #[serde(default)]
        path: Option<String>,
    },
    ExitPlanMode {
        plan: String,
    },
    #[serde(rename = "Edit", alias = "edit_file")]
    Edit {
        #[serde(alias = "path")]
        file_path: String,
        #[serde(alias = "old_str")]
        old_string: Option<String>,
        #[serde(alias = "new_str")]
        new_string: Option<String>,
    },
    #[serde(rename = "MultiEdit", alias = "multi_edit")]
    MultiEdit {
        #[serde(alias = "path")]
        file_path: String,
        edits: Vec<ClaudeEditItem>,
    },
    #[serde(rename = "Write", alias = "create_file", alias = "write_file")]
    Write {
        #[serde(alias = "path")]
        file_path: String,
        content: String,
    },
    #[serde(rename = "NotebookEdit", alias = "notebook_edit")]
    NotebookEdit {
        notebook_path: String,
        new_source: String,
        edit_mode: String,
        #[serde(default)]
        cell_id: Option<String>,
    },
    #[serde(rename = "WebFetch", alias = "read_web_page")]
    WebFetch {
        url: String,
        #[serde(default)]
        prompt: Option<String>,
    },
    #[serde(rename = "WebSearch", alias = "web_search")]
    WebSearch {
        query: String,
        #[serde(default)]
        num_results: Option<u32>,
    },
    // Amp-only utilities for better UX
    #[serde(rename = "Oracle", alias = "oracle")]
    Oracle {
        #[serde(default)]
        task: Option<String>,
        #[serde(default)]
        files: Option<Vec<String>>,
        #[serde(default)]
        context: Option<String>,
    },
    #[serde(rename = "Mermaid", alias = "mermaid")]
    Mermaid {
        code: String,
    },
    #[serde(rename = "CodebaseSearchAgent", alias = "codebase_search_agent")]
    CodebaseSearchAgent {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        include: Option<Vec<String>>,
        #[serde(default)]
        exclude: Option<Vec<String>>,
        #[serde(default)]
        limit: Option<u32>,
    },
    #[serde(rename = "UndoEdit", alias = "undo_edit")]
    UndoEdit {
        #[serde(default, alias = "file_path")]
        path: Option<String>,
        #[serde(default)]
        steps: Option<u32>,
    },
    #[serde(rename = "TodoRead", alias = "todo_read")]
    TodoRead {},
    AskUserQuestion {
        questions: Vec<AskUserQuestionInputItem>,
    },
    #[serde(untagged)]
    Unknown {
        #[serde(flatten)]
        data: std::collections::HashMap<String, serde_json::Value>,
    },
}

// Helper structs for parsing tool_result content and generic tool input
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
struct ClaudeToolResultTextItem {
    text: String,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
struct ClaudeToolWithInput {
    #[serde(default)]
    input: serde_json::Value,
}

// Amp's claude-compatible Bash tool_result content format
// Example content (often delivered as a JSON string):
//   {"output":"...","exitCode":0}
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
struct AmpBashResult {
    #[serde(default)]
    output: String,
    #[serde(rename = "exitCode")]
    exit_code: i32,
}

#[derive(Debug, Clone)]
struct ClaudeToolCallInfo {
    entry_index: usize,
    tool_name: String,
    tool_data: ClaudeToolData,
    content: String,
}

/// A single question from AskUserQuestion tool input.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct AskUserQuestionInputItem {
    pub question: String,
    pub header: String,
    pub options: Vec<AskUserQuestionInputOption>,
    #[serde(rename = "multiSelect")]
    pub multi_select: bool,
}

/// An option for an AskUserQuestion question.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct AskUserQuestionInputOption {
    pub label: String,
    pub description: String,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct ClaudeTodoItem {
    #[serde(default)]
    pub id: Option<String>,
    pub content: String,
    pub status: String,
    #[serde(default)]
    pub priority: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct ClaudeEditItem {
    pub old_string: Option<String>,
    pub new_string: Option<String>,
}

impl ClaudeToolData {
    pub fn get_name(&self) -> &str {
        match self {
            ClaudeToolData::TodoWrite { .. } => "TodoWrite",
            ClaudeToolData::Task { .. } => "Task",
            ClaudeToolData::Glob { .. } => "Glob",
            ClaudeToolData::LS { .. } => "LS",
            ClaudeToolData::Read { .. } => "Read",
            ClaudeToolData::Bash { .. } => "Bash",
            ClaudeToolData::Grep { .. } => "Grep",
            ClaudeToolData::ExitPlanMode { .. } => "ExitPlanMode",
            ClaudeToolData::Edit { .. } => "Edit",
            ClaudeToolData::MultiEdit { .. } => "MultiEdit",
            ClaudeToolData::Write { .. } => "Write",
            ClaudeToolData::NotebookEdit { .. } => "NotebookEdit",
            ClaudeToolData::WebFetch { .. } => "WebFetch",
            ClaudeToolData::WebSearch { .. } => "WebSearch",
            ClaudeToolData::TodoRead { .. } => "TodoRead",
            ClaudeToolData::Oracle { .. } => "Oracle",
            ClaudeToolData::Mermaid { .. } => "Mermaid",
            ClaudeToolData::CodebaseSearchAgent { .. } => "CodebaseSearchAgent",
            ClaudeToolData::UndoEdit { .. } => "UndoEdit",
            ClaudeToolData::AskUserQuestion { .. } => "AskUserQuestion",
            ClaudeToolData::Unknown { data } => data
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logs::utils::{EntryIndexProvider, patch::extract_normalized_entry_from_patch};

    fn patches_to_entries(patches: &[json_patch::Patch]) -> Vec<NormalizedEntry> {
        patches
            .iter()
            .filter_map(|patch| extract_normalized_entry_from_patch(patch).map(|(_, entry)| entry))
            .collect()
    }

    fn normalize_helper(
        processor: &mut ClaudeLogProcessor,
        json: &ClaudeJson,
        worktree: &str,
    ) -> Vec<NormalizedEntry> {
        let provider = EntryIndexProvider::test_new();
        let patches = processor.normalize_entries(json, worktree, &provider);
        patches_to_entries(&patches)
    }

    fn normalize(json: &ClaudeJson, worktree: &str) -> Vec<NormalizedEntry> {
        let mut processor = ClaudeLogProcessor::new();
        normalize_helper(&mut processor, json, worktree)
    }

    #[test]
    fn suppresses_claude_cli_teardown_dump() {
        // The benign control-protocol teardown dump the bundled CLI prints when
        // killed mid-request: a hook-callback header carrying minified source,
        // standalone minified frames, "Stream closed", and stack frames into the
        // bundled runtime. All should be filtered from surfaced stderr.
        let dump = [
            "Error in hook callback STOP_GIT_CHECK_CALLBACK_ID: 9559 | ${H.map((q)=>q.description)}",
            "9560 | `)}",
            "9561 | Re-create them if still needed.",
            "error: Stream closed",
            "      at sendRequest (/$bunfs/root/src/entrypoints/cli.js:9564:133)",
            "      at <anonymous> (/$bunfs/root/src/entrypoints/cli.js:8954:2026)",
            "      at next (1:11)", // fileless stack frame (no /$bunfs/ path)
        ];
        for line in dump {
            assert!(
                is_suppressed_stderr_line(line),
                "expected suppression of: {line}"
            );
        }
        // The pre-existing Fast mode warning stays suppressed.
        assert!(is_suppressed_stderr_line(
            "[WARN] Fast mode requires the native binary"
        ));
    }

    #[test]
    fn preserves_actionable_stderr_lines() {
        // Real, actionable errors and unrelated stack frames must still surface.
        for line in [
            "Error: ENOENT: no such file or directory, open '/tmp/x'",
            "thread 'main' panicked at src/main.rs:10:5",
            "warning: unused variable `x`",
            "123 apples and 4 oranges", // leading digits but not a "<n> | " frame
            "at startup the server bound to port 8080", // starts "at " but not a frame
            "",
        ] {
            assert!(
                !is_suppressed_stderr_line(line),
                "did not expect suppression of: {line}"
            );
        }
    }

    #[test]
    fn minified_source_frame_detection() {
        assert!(is_minified_source_frame("9560 | `)}"));
        assert!(is_minified_source_frame("  42 | const x = 1;"));
        assert!(!is_minified_source_frame("9560 |no space"));
        assert!(!is_minified_source_frame("| 9560"));
        assert!(!is_minified_source_frame("hello | world"));
        assert!(!is_minified_source_frame("9560"));
    }

    #[test]
    fn js_stack_frame_detection() {
        assert!(is_js_stack_frame("      at next (1:11)"));
        assert!(is_js_stack_frame(
            "      at sendRequest (/$bunfs/root/src/entrypoints/cli.js:9564:133)"
        ));
        assert!(is_js_stack_frame(
            "at processTicksAndRejections (node:internal/process/task_queues:95:5)"
        ));
        assert!(!is_js_stack_frame(
            "at startup the server bound to port 8080"
        ));
        assert!(!is_js_stack_frame("Error: something failed"));
        assert!(!is_js_stack_frame("flatten(a, b)"));
    }

    #[test]
    fn teardown_filter_swallows_dump_split_across_chunks() {
        // The minified frame is one giant line arriving over several chunks. The
        // first chunk carries the `<lineno> | ` prefix; later chunks don't.
        let mut filter = TeardownNoiseFilter::default();

        let mut chunk1 = vec!["9564 | `)}async sendRequest(H,$,q){".to_string()];
        filter.retain(&mut chunk1);
        assert!(chunk1.is_empty(), "prefixed partial should be dropped");

        // Continuation arrives WITHOUT the prefix (this is the leak case).
        let mut chunk2 = vec!["),Y.reject(new PA)};createCanUseTool(H){".to_string()];
        filter.retain(&mut chunk2);
        assert!(
            chunk2.is_empty(),
            "unprefixed continuation must be swallowed"
        );

        // Final continuation chunk completes the logical line with a newline.
        let mut chunk3 = vec!["let D=...}\n".to_string()];
        filter.retain(&mut chunk3);
        assert!(
            chunk3.is_empty(),
            "completing continuation must be swallowed"
        );

        // Normal output after the dump is preserved again.
        let mut chunk4 = vec!["Done building\n".to_string()];
        filter.retain(&mut chunk4);
        assert_eq!(chunk4, vec!["Done building\n".to_string()]);
    }

    #[test]
    fn teardown_filter_preserves_surrounding_output() {
        let mut filter = TeardownNoiseFilter::default();
        let mut lines = vec![
            "Compiling project\n".to_string(),
            "error: Stream closed\n".to_string(),
            "      at next (1:11)\n".to_string(),
            "      at sendRequest (/$bunfs/root/src/entrypoints/cli.js:9564:133)\n".to_string(),
            "Build finished\n".to_string(),
        ];
        filter.retain(&mut lines);
        assert_eq!(
            lines,
            vec![
                "Compiling project\n".to_string(),
                "Build finished\n".to_string(),
            ]
        );
    }

    #[test]
    fn unknown_content_block_does_not_drop_sibling_content() {
        // A new content-block type must not fail the whole message parse — the
        // sibling assistant text must still be normalized. Without the catch-all
        // on ClaudeContentItem the entire message degraded to a raw fallback and
        // the text was lost.
        let assistant_json = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"hello"},{"type":"brand_new_block","data":123}]}}"#;
        let parsed: ClaudeJson = serde_json::from_str(assistant_json).unwrap();
        let entries = normalize(&parsed, "");
        assert!(
            entries.iter().any(
                |e| matches!(e.entry_type, NormalizedEntryType::AssistantMessage)
                    && e.content == "hello"
            ),
            "expected assistant text to survive an unknown sibling block; got {entries:?}"
        );
    }

    #[test]
    fn test_claude_json_parsing() {
        let system_json =
            r#"{"type":"system","subtype":"init","session_id":"abc123","model":"claude-sonnet-4"}"#;
        let parsed: ClaudeJson = serde_json::from_str(system_json).unwrap();

        // System messages no longer extract session_id
        assert_eq!(ClaudeLogProcessor::extract_session_id(&parsed), None);

        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 0);

        let assistant_json = r#"
        {"type":"assistant","message":{"type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"Hi! I'm Claude Code."}]}}"#;
        let parsed: ClaudeJson = serde_json::from_str(assistant_json).unwrap();
        let entries = normalize(&parsed, "");

        assert_eq!(entries.len(), 2);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::SystemMessage
        ));
        assert_eq!(
            entries[0].content,
            "System initialized with model: claude-sonnet-4-20250514"
        );
    }

    #[test]
    fn test_assistant_message_parsing() {
        let assistant_json = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Hello world"}]},"session_id":"abc123"}"#;
        let parsed: ClaudeJson = serde_json::from_str(assistant_json).unwrap();

        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::AssistantMessage
        ));
        assert_eq!(entries[0].content, "Hello world");
    }

    #[test]
    fn test_result_message_emits_final_text_if_not_seen() {
        let result_json = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":6059,"result":"Final result"}"#;
        let parsed: ClaudeJson = serde_json::from_str(result_json).unwrap();

        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::AssistantMessage
        ));
        assert_eq!(entries[0].content, "Final result");
    }

    #[test]
    fn test_thinking_content() {
        let thinking_json = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Let me think about this..."}]}}"#;
        let parsed: ClaudeJson = serde_json::from_str(thinking_json).unwrap();

        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::Thinking
        ));
        assert_eq!(entries[0].content, "Let me think about this...");
    }

    #[test]
    fn test_todo_tool_empty_list() {
        // Test TodoWrite with empty todo list
        let empty_data = ClaudeToolData::TodoWrite { todos: vec![] };

        let action_type =
            ClaudeLogProcessor::extract_action_type(&empty_data, "/tmp/test-worktree");
        let result = ClaudeLogProcessor::generate_concise_content(
            &empty_data,
            &action_type,
            "/tmp/test-worktree",
        );

        assert_eq!(result, "TODO list updated");
    }

    #[test]
    fn test_glob_tool_content_extraction() {
        // Test Glob with pattern and path
        let glob_data = ClaudeToolData::Glob {
            pattern: "**/*.ts".to_string(),
            path: Some("/tmp/test-worktree/src".to_string()),
            limit: None,
        };

        let action_type = ClaudeLogProcessor::extract_action_type(&glob_data, "/tmp/test-worktree");
        let result = ClaudeLogProcessor::generate_concise_content(
            &glob_data,
            &action_type,
            "/tmp/test-worktree",
        );

        assert_eq!(result, "**/*.ts");
    }

    #[test]
    fn test_glob_tool_pattern_only() {
        // Test Glob with pattern only
        let glob_data = ClaudeToolData::Glob {
            pattern: "*.js".to_string(),
            path: None,
            limit: None,
        };

        let action_type = ClaudeLogProcessor::extract_action_type(&glob_data, "/tmp/test-worktree");
        let result = ClaudeLogProcessor::generate_concise_content(
            &glob_data,
            &action_type,
            "/tmp/test-worktree",
        );

        assert_eq!(result, "*.js");
    }

    #[test]
    fn test_ls_tool_content_extraction() {
        // Test LS with path
        let ls_data = ClaudeToolData::LS {
            path: "/tmp/test-worktree/components".to_string(),
        };

        let action_type = ClaudeLogProcessor::extract_action_type(&ls_data, "/tmp/test-worktree");
        let result = ClaudeLogProcessor::generate_concise_content(
            &ls_data,
            &action_type,
            "/tmp/test-worktree",
        );

        assert_eq!(result, "List directory: components");
    }

    #[test]
    fn test_path_relative_conversion() {
        // Test with relative path (should remain unchanged)
        let relative_result = make_path_relative("src/main.rs", "/tmp/test-worktree");
        assert_eq!(relative_result, "src/main.rs");

        // Test with absolute path (should become relative if possible)
        let test_worktree = "/tmp/test-worktree";
        let absolute_path = format!("{test_worktree}/src/main.rs");
        let absolute_result = make_path_relative(&absolute_path, test_worktree);
        assert_eq!(absolute_result, "src/main.rs");
    }

    #[tokio::test]
    async fn test_streaming_patch_generation() {
        use std::sync::Arc;

        use workspace_utils::msg_store::MsgStore;

        let executor = ClaudeCode {
            claude_code_router: Some(false),
            plan: None,
            approvals: None,
            model: None,
            effort: None,
            agent: None,
            append_prompt: AppendPrompt::default(),
            dangerously_skip_permissions: None,
            cmd: crate::command::CmdOverrides {
                base_command_override: None,
                additional_params: None,
                env: None,
            },
            approvals_service: None,
            disable_api_key: None,
        };
        let msg_store = Arc::new(MsgStore::new());
        let current_dir = std::path::PathBuf::from("/tmp/test-worktree");

        // Push some test messages
        msg_store.push_stdout(
            r#"{"type":"system","subtype":"init","session_id":"test123"}"#.to_string(),
        );
        msg_store.push_stdout(r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Hello"}]}}"#.to_string());
        msg_store.push_finished();

        // Start normalization (this spawns async task)
        executor.normalize_logs(msg_store.clone(), &current_dir);

        // Give some time for async processing
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Check that the history now contains patch messages
        let history = msg_store.get_history();
        let patch_count = history
            .iter()
            .filter(|msg| matches!(msg, workspace_utils::log_msg::LogMsg::JsonPatch(_)))
            .count();
        assert!(
            patch_count > 0,
            "Expected JsonPatch messages to be generated from streaming processing"
        );
    }

    #[tokio::test]
    async fn emits_each_consecutive_live_uuid_once_for_native_linking() {
        let msg_store = Arc::new(MsgStore::new());
        let processor = ClaudeLogProcessor::process_logs(
            msg_store.clone(),
            Path::new("/tmp/test-worktree"),
            EntryIndexProvider::default(),
            HistoryStrategy::Default,
        );
        msg_store.push_stdout(
            concat!(
                "{\"type\":\"user\",\"uuid\":\"replayed-uuid\",\"isReplay\":true,\"message\":{\"role\":\"user\",\"content\":\"history\"}}\n",
                "{\"type\":\"user\",\"uuid\":\"user-uuid\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n",
                "{\"type\":\"assistant\",\"uuid\":\"assistant-uuid\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}}\n",
                "{\"type\":\"stream_event\",\"uuid\":\"assistant-uuid\",\"event\":{\"type\":\"message_stop\"}}\n",
                "{\"type\":\"stream_event\",\"uuid\":\"event-uuid\",\"event\":{\"type\":\"message_stop\"}}\n",
                "{\"type\":\"stream_event\",\"uuid\":\"event-uuid\",\"event\":{\"type\":\"message_stop\"}}\n"
            )
            .to_string(),
        );
        msg_store.push_finished();
        processor.await.unwrap();

        let native_uuids = msg_store
            .get_history()
            .into_iter()
            .filter_map(|msg| match msg {
                LogMsg::NativeUuid(uuid) => Some(uuid),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            native_uuids,
            ["user-uuid", "assistant-uuid", "event-uuid"]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_session_id_extraction() {
        let system_json = r#"{"type":"system","session_id":"test-session-123"}"#;
        let parsed: ClaudeJson = serde_json::from_str(system_json).unwrap();

        // System messages no longer extract session_id
        assert_eq!(ClaudeLogProcessor::extract_session_id(&parsed), None);

        let tool_use_json = r#"{"id":"t1","type":"tool_use","tool_name":"read","input":{},"session_id":"another-session"}"#;
        let parsed_tool: ClaudeJson = serde_json::from_str(tool_use_json).unwrap();

        assert_eq!(
            ClaudeLogProcessor::extract_session_id(&parsed_tool),
            Some("another-session".to_string())
        );
    }

    #[test]
    fn test_amp_tool_aliases_create_file_and_edit_file() {
        // Amp "create_file" should deserialize into Write with alias field "path"
        let assistant_with_create = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t1","name":"create_file","input":{"path":"/tmp/work/src/new.txt","content":"hello"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(assistant_with_create).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        match &entries[0].entry_type {
            NormalizedEntryType::ToolUse { action_type, .. } => match action_type {
                ActionType::FileEdit { path, .. } => assert_eq!(path, "src/new.txt"),
                other => panic!("Expected FileEdit, got {other:?}"),
            },
            other => panic!("Expected ToolUse, got {other:?}"),
        }

        // Amp "edit_file" should deserialize into Edit with aliases for path/old_str/new_str
        let assistant_with_edit = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t2","name":"edit_file","input":{"path":"/tmp/work/README.md","old_str":"foo","new_str":"bar"}}
                ]
            }
        }"#;
        let parsed_edit: ClaudeJson = serde_json::from_str(assistant_with_edit).unwrap();
        let entries = normalize(&parsed_edit, "/tmp/work");
        assert_eq!(entries.len(), 1);
        match &entries[0].entry_type {
            NormalizedEntryType::ToolUse { action_type, .. } => match action_type {
                ActionType::FileEdit { path, .. } => assert_eq!(path, "README.md"),
                other => panic!("Expected FileEdit, got {other:?}"),
            },
            other => panic!("Expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn test_amp_tool_aliases_oracle_mermaid_codebase_undo() {
        // Oracle with task
        let oracle_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t1","name":"oracle","input":{"task":"Assess project status"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(oracle_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Oracle: `Assess project status`");

        // Mermaid with code
        let mermaid_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t2","name":"mermaid","input":{"code":"graph TD; A-->B;"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(mermaid_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Mermaid diagram");

        // CodebaseSearchAgent with query
        let csa_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t3","name":"codebase_search_agent","input":{"query":"TODO markers"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(csa_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Codebase search: `TODO markers`");

        // UndoEdit shows file path when available
        let undo_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t4","name":"undo_edit","input":{"path":"README.md"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(undo_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Undo edit: `README.md`");
    }

    #[test]
    fn test_amp_bash_and_task_content() {
        // Bash with alias field cmd
        let bash_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t1","name":"bash","input":{"cmd":"echo hello"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(bash_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        // Content should display the command
        assert_eq!(entries[0].content, "echo hello");

        // Task content should include description/prompt wrapped in backticks
        let task_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t2","name":"task","input":{"subagent_type":"Task","prompt":"Add header to README"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(task_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Task: `Add header to README`");
    }

    #[test]
    fn test_task_description_or_prompt_backticks() {
        // When description present, use it
        let with_desc = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t3","name":"Task","input":{
                        "subagent_type":"Task",
                        "prompt":"Fallback prompt",
                        "description":"Primary description"
                    }}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(with_desc).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Task: `Primary description`");

        // When description missing, fall back to prompt
        let no_desc = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t4","name":"Task","input":{
                        "subagent_type":"Task",
                        "prompt":"Only prompt"
                    }}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(no_desc).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Task: `Only prompt`");
    }

    #[test]
    fn test_tool_result_parsing_ignored() {
        let tool_result_json = r#"{"type":"tool_result","result":"File content here","is_error":false,"session_id":"test123"}"#;
        let parsed: ClaudeJson = serde_json::from_str(tool_result_json).unwrap();

        // Test session ID extraction from ToolResult still works
        assert_eq!(
            ClaudeLogProcessor::extract_session_id(&parsed),
            Some("test123".to_string())
        );

        // ToolResult messages should be ignored (produce no entries) until proper support is added
        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 0);
    }

    #[test]
    fn test_content_item_tool_result_ignored() {
        let assistant_with_tool_result = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_result","tool_use_id":"tool_123","content":"Operation completed","is_error":false}]}}"#;
        let parsed: ClaudeJson = serde_json::from_str(assistant_with_tool_result).unwrap();

        // ToolResult content items should be ignored (produce no entries) until proper support is added
        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 0);
    }

    #[test]
    fn test_api_key_source_warning() {
        // Test with ANTHROPIC_API_KEY - should generate warning
        let system_with_env_key = r#"{"type":"system","subtype":"init","apiKeySource":"ANTHROPIC_API_KEY","session_id":"test123"}"#;
        let parsed: ClaudeJson = serde_json::from_str(system_with_env_key).unwrap();
        let entries = normalize(&parsed, "");

        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::ErrorMessage {
                error_type: NormalizedEntryError::Other,
            },
        ));
        assert_eq!(
            entries[0].content,
            "Claude Code + ANTHROPIC_API_KEY detected. Usage will be billed via Anthropic pay-as-you-go instead of your Claude subscription. If this is unintended, please select the `disable_api_key` checkbox in the conding-agent-configurations settings page."
        );

        // Test with managed API key source - should not generate warning
        let system_with_managed_key = r#"{"type":"system","subtype":"init","apiKeySource":"/login managed key","session_id":"test123"}"#;
        let parsed_managed: ClaudeJson = serde_json::from_str(system_with_managed_key).unwrap();
        let entries_managed = normalize(&parsed_managed, "");

        assert_eq!(entries_managed.len(), 0); // No warning for managed key

        // Test with other apiKeySource values - should not generate warning
        let system_other_key = r#"{"type":"system","subtype":"init","apiKeySource":"OTHER_KEY","session_id":"test123"}"#;
        let parsed_other: ClaudeJson = serde_json::from_str(system_other_key).unwrap();
        let entries_other = normalize(&parsed_other, "");

        assert_eq!(entries_other.len(), 0); // No warning for other keys

        // Test with missing apiKeySource - should not generate warning
        let system_no_key = r#"{"type":"system","subtype":"init","session_id":"test123"}"#;
        let parsed_no_key: ClaudeJson = serde_json::from_str(system_no_key).unwrap();
        let entries_no_key = normalize(&parsed_no_key, "");

        assert_eq!(entries_no_key.len(), 0); // No warning when field is missing
    }

    #[test]
    fn test_mixed_content_with_thinking_ignores_tool_result() {
        let complex_assistant_json = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"I need to read the file first"},{"type":"text","text":"I'll help you with that"},{"type":"tool_result","tool_use_id":"tool_789","content":"Success","is_error":false}]}}"#;
        let parsed: ClaudeJson = serde_json::from_str(complex_assistant_json).unwrap();

        let entries = normalize(&parsed, "");
        // Only thinking and text entries should be processed, tool_result ignored
        assert_eq!(entries.len(), 2);

        // Check thinking entry
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::Thinking
        ));
        assert_eq!(entries[0].content, "I need to read the file first");

        // Check assistant message
        assert!(matches!(
            entries[1].entry_type,
            NormalizedEntryType::AssistantMessage
        ));
        assert_eq!(entries[1].content, "I'll help you with that");

        // ToolResult entry is ignored - no third entry
    }

    #[test]
    fn test_control_request_with_permission_suggestions() {
        let control_request_json = r#"{"type":"control_request","request_id":"f559d907-b139-475b-addd-79c05591eb99","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"./gradlew :web:testApi","timeout":300000,"description":"Run API tests"},"permission_suggestions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"./gradlew :web:testApi:"}],"behavior":"allow","destination":"localSettings"}],"tool_use_id":"toolu_014PR3WXsJfiftSCbjcjEbeM"}}"#;
        let parsed: ClaudeJson = serde_json::from_str(control_request_json).unwrap();
        assert!(matches!(parsed, ClaudeJson::ControlRequest { .. }));
    }
}
