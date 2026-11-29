use std::{collections::HashMap, path::PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use ts_rs::TS;
use workspace_utils::shell::resolve_executable_path;

use crate::executors::ExecutorError;

#[derive(Debug, Error)]
pub enum CommandBuildError {
    #[error("base command cannot be parsed: {0}")]
    InvalidBase(String),
    #[error("base command is empty after parsing")]
    EmptyCommand,
    #[error("failed to quote command: {0}")]
    QuoteError(#[from] shlex::QuoteError),
    #[error("invalid shell parameters: {0}")]
    InvalidShellParams(String),
    #[error("Claude profile cannot select a session; remove {0} from the command overrides")]
    ClaudeSessionSelector(&'static str),
    #[error(
        "Claude profile cannot use an opaque command; use a direct executable or wrapper without embedded session selectors"
    )]
    OpaqueClaudeCommand,
}

#[derive(Debug, Clone)]
pub struct CommandParts {
    program: String,
    args: Vec<String>,
}

impl CommandParts {
    pub fn new(program: String, args: Vec<String>) -> Self {
        Self { program, args }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn claude_resume_location(
        &self,
        mut cwd: PathBuf,
        mut home: Option<std::ffi::OsString>,
        mut config: Option<std::ffi::OsString>,
    ) -> Result<
        (
            PathBuf,
            Option<std::ffi::OsString>,
            Option<std::ffi::OsString>,
        ),
        ExecutorError,
    > {
        let parts: Vec<_> = std::iter::once(&self.program)
            .chain(&self.args)
            .cloned()
            .collect();
        let mut error = None;
        let mut chdir = None;
        let parsed = profile_executable(&parts, |prefix| match prefix {
            EnvPrefix::Chdir(Some(dir)) => chdir = Some(dir),
            EnvPrefix::Unset(Some("HOME")) => home = None,
            EnvPrefix::Unset(Some("CLAUDE_CONFIG_DIR")) => config = None,
            EnvPrefix::Unset(Some(_)) => {}
            EnvPrefix::Assign(value) => match value.split_once('=') {
                Some(("HOME", value)) => home = Some(value.into()),
                Some(("CLAUDE_CONFIG_DIR", value)) => config = Some(value.into()),
                _ => {}
            },
            EnvPrefix::Unsupported(flag) => {
                error = Some(format!("unsupported env option for Claude resume: {flag}"));
            }
            EnvPrefix::Chdir(None) | EnvPrefix::Unset(None) => {
                error = Some("missing env option value for Claude resume".into());
            }
            EnvPrefix::End(_) => {
                if let Some(dir) = chdir.take() {
                    cwd.push(dir);
                }
            }
        });
        if let Some(error) = error {
            return Err(ExecutorError::ClaudeTranscriptRestore(error));
        }
        parsed.map_err(|error| ExecutorError::ClaudeTranscriptRestore(error.to_string()))?;
        Ok((cwd, home, config))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn pin_claude_config(self, config: &std::path::Path) -> Result<Self, ExecutorError> {
        let config = config.to_str().ok_or_else(|| {
            ExecutorError::ClaudeTranscriptRestore("Claude config path must be UTF-8".into())
        })?;
        let mut parts: Vec<_> = std::iter::once(self.program).chain(self.args).collect();
        let mut last_env_end = None;
        profile_executable(&parts, |prefix| {
            if let EnvPrefix::End(remaining) = prefix {
                last_env_end = Some(parts.len() - remaining);
            }
        })?;
        if let Some(end) = last_env_end {
            parts.insert(end, format!("CLAUDE_CONFIG_DIR={config}"));
        }
        let mut parts = parts.into_iter();
        Ok(Self::new(
            parts.next().expect("command has a program"),
            parts.collect(),
        ))
    }

    pub async fn into_resolved(self) -> Result<(PathBuf, Vec<String>), ExecutorError> {
        let CommandParts { program, args } = self;
        let executable = resolve_executable_path(&program)
            .await
            .ok_or(ExecutorError::ExecutableNotFound { program })?;
        Ok((executable, args))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema, Default)]
pub struct CmdOverrides {
    #[schemars(
        title = "Base Command Override",
        description = "Override the base command with a custom command"
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_command_override: Option<String>,
    #[schemars(
        title = "Additional Parameters",
        description = "Additional parameters to append to the base command"
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_params: Option<Vec<String>>,
    #[schemars(
        title = "Environment Variables",
        description = "Environment variables to set when running the executor"
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema)]
pub struct CommandBuilder {
    /// Base executable command (e.g., "npx -y @anthropic-ai/claude-code@latest")
    pub base: String,
    /// Optional parameters to append to the base command
    pub params: Option<Vec<String>>,
}

impl CommandBuilder {
    pub fn new<S: Into<String>>(base: S) -> Self {
        Self {
            base: base.into(),
            params: None,
        }
    }

    pub fn params<I>(mut self, params: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        self.params = Some(params.into_iter().map(|p| p.into()).collect());
        self
    }

    pub fn override_base<S: Into<String>>(mut self, base: S) -> Self {
        self.base = base.into();
        self
    }

    pub fn extend_params<I>(mut self, more: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        let extra: Vec<String> = more.into_iter().map(|p| p.into()).collect();
        match &mut self.params {
            Some(p) => p.extend(extra),
            None => self.params = Some(extra),
        }
        self
    }

    pub fn build_initial(&self) -> Result<CommandParts, CommandBuildError> {
        self.build(&[])
    }

    pub fn build_follow_up(
        &self,
        additional_args: &[String],
    ) -> Result<CommandParts, CommandBuildError> {
        self.build(additional_args)
    }

    fn build(&self, additional_args: &[String]) -> Result<CommandParts, CommandBuildError> {
        let mut parts = vec![];
        let base_parts = split_command_line(&self.base)?;
        parts.extend(base_parts);
        if let Some(ref params) = self.params {
            parts.extend(params.clone());
        }
        parts.extend(additional_args.iter().cloned());

        if parts.is_empty() {
            return Err(CommandBuildError::EmptyCommand);
        }

        let program = parts.remove(0);
        Ok(CommandParts::new(program, parts))
    }
}

fn split_command_line(input: &str) -> Result<Vec<String>, CommandBuildError> {
    #[cfg(windows)]
    {
        let parts = winsplit::split(input);
        if parts.is_empty() {
            Err(CommandBuildError::EmptyCommand)
        } else {
            Ok(parts)
        }
    }

    #[cfg(not(windows))]
    {
        shlex::split(input).ok_or_else(|| CommandBuildError::InvalidBase(input.to_string()))
    }
}

fn parse_additional_params(overrides: &CmdOverrides) -> Result<Vec<String>, CommandBuildError> {
    let joined = overrides
        .additional_params
        .as_deref()
        .unwrap_or_default()
        .join(" ");
    if joined.trim().is_empty() {
        return Ok(Vec::new());
    }
    split_command_line(&joined)
        .map_err(|err| CommandBuildError::InvalidShellParams(format!("{joined}: {err}")))
}

pub fn apply_overrides(
    builder: CommandBuilder,
    overrides: &CmdOverrides,
) -> Result<CommandBuilder, CommandBuildError> {
    let extra = parse_additional_params(overrides)?;
    Ok(with_parsed_overrides(builder, overrides, extra))
}

pub(crate) fn with_parsed_overrides(
    mut builder: CommandBuilder,
    overrides: &CmdOverrides,
    extra: Vec<String>,
) -> CommandBuilder {
    if let Some(base) = &overrides.base_command_override {
        builder = builder.override_base(base.clone());
    }
    if !extra.is_empty() {
        builder = builder.extend_params(extra);
    }
    builder
}

pub(crate) fn validate_claude_overrides(
    overrides: &CmdOverrides,
) -> Result<Vec<String>, CommandBuildError> {
    let extra = parse_additional_params(overrides)?;
    if let Some(base) = &overrides.base_command_override {
        let parts = split_command_line(base)?;
        let (program, args) = profile_executable(&parts, |_| {})?;
        if is_shell(program) || contains_claude_selector(program) {
            return Err(CommandBuildError::OpaqueClaudeCommand);
        }
        validate_claude_args(args)?;
    }
    // BetterCoding inserts its own arguments between the base and extra arguments.
    validate_claude_args(&extra)?;
    Ok(extra)
}

fn executable_name(program: &str) -> &str {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    name.strip_suffix(".exe").unwrap_or(name)
}

#[derive(Clone, Copy)]
enum EnvPrefix<'a> {
    Chdir(Option<&'a str>),
    Unset(Option<&'a str>),
    Assign(&'a str),
    Unsupported(&'a str),
    End(usize),
}

fn profile_executable<'a>(
    mut parts: &'a [String],
    mut visit: impl FnMut(EnvPrefix<'a>),
) -> Result<(&'a str, &'a [String]), CommandBuildError> {
    while let Some((program, args)) = parts.split_first() {
        match executable_name(program) {
            "busybox" => {
                parts = args;
                continue;
            }
            "env" => {}
            _ => return Ok((program, args)),
        }
        let mut args = args;
        while let Some((flag, rest)) = args.split_first() {
            if flag == "--" {
                args = rest;
                break;
            }
            if let Some(option) = flag.strip_prefix("--") {
                let (name, inline) = option
                    .split_once('=')
                    .map_or((option, false), |(name, _)| (name, true));
                let value = option
                    .split_once('=')
                    .map(|(_, value)| value)
                    .or_else(|| rest.first().map(String::as_str));
                args = match name {
                    name if !name.is_empty() && "split-string".starts_with(name) => {
                        return Err(CommandBuildError::OpaqueClaudeCommand);
                    }
                    "chdir" | "unset" => {
                        visit(if name == "chdir" {
                            EnvPrefix::Chdir(value)
                        } else {
                            EnvPrefix::Unset(value)
                        });
                        if inline {
                            rest
                        } else {
                            rest.get(1..).unwrap_or_default()
                        }
                    }
                    _ => {
                        visit(EnvPrefix::Unsupported(flag));
                        rest
                    }
                };
            } else if let Some(options) = flag.strip_prefix('-') {
                args = rest;
                if options.is_empty() {
                    visit(EnvPrefix::Unsupported(flag));
                }
                for (index, option) in options.char_indices() {
                    match option {
                        'S' => return Err(CommandBuildError::OpaqueClaudeCommand),
                        'C' | 'u' => {
                            let trailing = &options[index + 1..];
                            let value = if trailing.is_empty() {
                                args = rest.get(1..).unwrap_or_default();
                                rest.first().map(String::as_str)
                            } else {
                                Some(trailing)
                            };
                            visit(if option == 'C' {
                                EnvPrefix::Chdir(value)
                            } else {
                                EnvPrefix::Unset(value)
                            });
                            break;
                        }
                        _ => visit(EnvPrefix::Unsupported(flag)),
                    }
                }
            } else {
                break;
            }
        }
        let assignments = args.iter().take_while(|arg| arg.contains('=')).count();
        for assignment in &args[..assignments] {
            visit(EnvPrefix::Assign(assignment));
        }
        visit(EnvPrefix::End(args.len() - assignments));
        parts = &args[assignments..];
    }
    Err(CommandBuildError::EmptyCommand)
}

fn is_shell(arg: &str) -> bool {
    matches!(
        executable_name(arg),
        "sh" | "bash"
            | "rbash"
            | "dash"
            | "ash"
            | "zsh"
            | "ksh"
            | "mksh"
            | "fish"
            | "csh"
            | "tcsh"
            | "cmd"
            | "pwsh"
            | "powershell"
    )
}

fn claude_long_selector(flag: &str) -> Option<&'static str> {
    [
        "--resume",
        "--continue",
        "--session-id",
        "--from-pr",
        "--teleport",
    ]
    .into_iter()
    .find(|selector| *selector == flag)
}

fn claude_short_option(arg: &str) -> Option<&str> {
    arg.strip_prefix('-')
        .map(|short| short.trim_start_matches(['p', 'h', 'v']))
}

fn claude_short_selector(arg: &str) -> Option<&'static str> {
    match claude_short_option(arg)?.chars().next()? {
        'r' => Some("-r"),
        'c' => Some("-c"),
        _ => None,
    }
}

fn contains_claude_selector(arg: &str) -> bool {
    arg.split(|ch: char| !(ch.is_alphanumeric() || matches!(ch, '-' | '_' | '/' | '\\' | '.')))
        .any(|word| {
            claude_long_selector(word)
                .or_else(|| claude_short_selector(word))
                .is_some()
        })
}

fn claude_variadic_option(flag: &str) -> bool {
    matches!(
        flag,
        "--add-dir"
            | "--allowedTools"
            | "--allowed-tools"
            | "--betas"
            | "--disallowedTools"
            | "--disallowed-tools"
            | "--file"
            | "--mcp-config"
            | "--tools"
    )
}

// A required value can start with a dash.
fn claude_option_requires_value(flag: &str) -> bool {
    matches!(
        flag,
        "--agent"
            | "--agents"
            | "--append-system-prompt"
            | "--append-system-prompt-file"
            | "--autocompact"
            | "--debug-file"
            | "--effort"
            | "--environment"
            | "--fallback-model"
            | "--input-format"
            | "--json-schema"
            | "--max-budget-usd"
            | "--max-turns"
            | "--model"
            | "--name"
            | "--output-format"
            | "--permission-mode"
            | "--permission-prompt-tool"
            | "--permission-prompts"
            | "--plugin-dir"
            | "--plugin-url"
            | "--remote-control-session-name-prefix"
            | "--setting-sources"
            | "--settings"
            | "--system-prompt"
            | "--system-prompt-file"
            | "--system-prompt-snapshot"
    )
}

fn validate_claude_args(args: &[String]) -> Result<(), CommandBuildError> {
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        let (flag, inline_value) = arg
            .split_once('=')
            .map_or((arg.as_str(), false), |(flag, _)| (flag, true));
        if let Some(selector) = claude_long_selector(flag) {
            return Err(CommandBuildError::ClaudeSessionSelector(selector));
        }
        if let Some(selector) = claude_short_selector(arg) {
            return Err(CommandBuildError::ClaudeSessionSelector(selector));
        }
        match claude_short_option(arg) {
            Some("n") => {
                args.next();
                continue;
            }
            Some(short) if short.starts_with(['n', 'd', 'w']) => continue,
            _ => {}
        }
        if claude_variadic_option(flag) {
            while args.next_if(|value| !value.starts_with('-')).is_some() {}
            continue;
        }
        if claude_option_requires_value(flag) {
            if !inline_value {
                args.next();
            }
            continue;
        }
        if contains_claude_selector(arg) {
            return Err(CommandBuildError::OpaqueClaudeCommand);
        }
    }
    Ok(())
}
