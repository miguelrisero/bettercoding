//! Application-enforced history. A process with SQLite write access can rewrite this ledger.
use std::{borrow::Cow, cell::Cell};

use chrono::{DateTime, Datelike, SecondsFormat, Timelike, Utc};
use html5ever::tokenizer::{
    BufferQueue, StartTag, TagToken, Token, TokenSink, TokenSinkResult, Tokenizer, states::RawKind,
};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqlitePool};
use ts_rs::TS;
use uuid::Uuid;

pub const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_ANSWER_BYTES: usize = 256 * 1024;

fn required_nullable<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
}
fn deserialize_expiry_seconds<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<i64>, D::Error> {
    i64::deserialize(deserializer).map(Some)
}
fn serialize_allow_text<S: serde::Serializer>(
    allow_text: &Option<bool>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_bool(allow_text.unwrap_or(true))
}
fn utc_string(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Nanos, true)
}
fn normalize_show_at(value: Option<&str>) -> Result<Option<String>> {
    value
        .map(|value| {
            let parsed = DateTime::parse_from_rfc3339(value)
                .map_err(|_| InputError::Code("SCHEMA_INVALID"))?
                .with_timezone(&Utc);
            // Fixed four-digit years and ordinary seconds keep SQLite text ordering exact.
            if !(1..=9999).contains(&parsed.year()) || parsed.nanosecond() >= 1_000_000_000 {
                return Err(InputError::Code("SCHEMA_INVALID"));
            }
            Ok(utc_string(parsed))
        })
        .transpose()
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InputChoice {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InputContract {
    pub choices: Vec<InputChoice>,
    // Always store a Boolean so older releases can still read new Inputs.
    #[serde(default, serialize_with = "serialize_allow_text")]
    #[ts(optional)]
    pub allow_text: Option<bool>,
    pub allow_no_answer_yet: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InputAnswer {
    pub choice_id: Option<String>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InputContent {
    pub title: String,
    pub html: String,
    pub contract: InputContract,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateInput {
    /// Absolute deadline in timezone-bearing RFC3339. Null sets no deadline.
    #[serde(
        default,
        with = "serde_with::rust::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    #[ts(optional, type = "string | null")]
    pub expires_at: Option<Option<String>>,

    /// Positive whole seconds after creation. Supply only one of expires_in and expires_at.
    #[serde(
        default,
        deserialize_with = "deserialize_expiry_seconds",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "i64", range(min = 1))]
    #[ts(optional, type = "number")]
    pub expires_in: Option<i64>,

    /// Omit to preserve the schedule; null clears it. Timestamps require RFC3339 with a timezone.
    #[serde(
        default,
        with = "serde_with::rust::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    #[ts(optional, type = "string | null")]
    pub show_at: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    pub external_key: String,
    pub request_id: String,
    #[ts(type = "number")]
    pub expected_sequence: i64,
    pub content: InputContent,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PublishInput {
    /// Omit to preserve the deadline; null clears it. Requires timezone-bearing RFC3339.
    #[serde(
        default,
        with = "serde_with::rust::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    #[ts(optional, type = "string | null")]
    pub expires_at: Option<Option<String>>,

    /// Omit to preserve the schedule; null clears it. Timestamps require RFC3339 with a timezone.
    #[serde(
        default,
        with = "serde_with::rust::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    #[ts(optional, type = "string | null")]
    pub show_at: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    pub request_id: String,
    #[ts(type = "number")]
    pub expected_sequence: i64,
    pub content: InputContent,
    pub request_answer: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct SnoozeInput {
    pub request_id: String,
    #[ts(type = "number")]
    pub expected_sequence: i64,
    #[serde(deserialize_with = "required_nullable")]
    pub show_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnswerDisposition {
    Close,
    KeepOpen,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnswerInput {
    pub request_id: String,
    #[ts(type = "number")]
    pub expected_sequence: i64,
    #[ts(type = "number")]
    pub version: i64,
    pub answer: InputAnswer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub disposition: Option<AnswerDisposition>,
}

/// An owner message on an open Input. It records no answer and keeps the status open.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct FollowUpInput {
    pub request_id: String,
    #[ts(type = "number")]
    pub expected_sequence: i64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InputStatusWrite {
    pub request_id: String,
    #[ts(type = "number")]
    pub expected_sequence: i64,
    pub status: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow, TS)]
pub struct WorkspaceInput {
    pub expires_at: Option<String>,
    pub show_at: Option<String>,
    pub priority: String,
    pub id: String,
    pub workspace_id: Uuid,
    pub external_key: String,
    pub creator: String,
    #[ts(type = "number")]
    pub current_version: i64,
    pub status: String,
    #[ts(type = "number")]
    pub sequence: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct InputVersion {
    #[ts(type = "number")]
    pub version: i64,
    pub title: String,
    pub html: Option<String>,
    pub contract: InputContract,
    pub content_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct InputDetail {
    pub input: WorkspaceInput,
    pub version: InputVersion,
    pub answers: Vec<InputEvent>,
    /// Owner `follow_up_posted` events and `version_published` events in sequence
    /// order. Version payloads omit `content.html`; read the version for the page.
    pub thread: Vec<InputEvent>,
    /// True while the Input is open and an owner follow-up is newer than the
    /// creator agent's last published version.
    pub awaiting_agent: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow, TS)]
pub struct InputEvent {
    #[ts(type = "number")]
    pub cursor: i64,
    pub id: String,
    pub workspace_id: Uuid,
    pub input_id: String,
    #[ts(type = "number")]
    pub sequence: i64,
    pub actor_kind: String,
    pub actor: String,
    pub event_type: String,
    #[ts(type = "number")]
    pub version: i64,
    #[sqlx(json)]
    pub payload: Value,
    pub request_id: String,
    pub request_hash: String,
    pub created_at: String,
    pub prev_hash: String,
    pub hash: String,
}

#[derive(Debug, Serialize, Deserialize, TS)]
pub struct InputReceipt {
    pub input_id: String,
    #[ts(type = "number")]
    pub version: i64,
    #[ts(type = "number")]
    pub sequence: i64,
    pub status: String,
    pub event: InputEvent,
    pub owner_url: String,
}

#[derive(Debug, Serialize, TS)]
pub struct InputPage {
    pub inputs: Vec<InputDetail>,
    pub next_cursor: Option<String>,
    #[ts(type = "number")]
    pub pending_count: i64,
    /// Open Inputs whose newest owner follow-up has no later agent version.
    #[ts(type = "number")]
    pub awaiting_agent_count: i64,
}

#[derive(Debug, Serialize, TS)]
pub struct InputEventPage {
    pub events: Vec<InputEvent>,
    #[ts(type = "number")]
    pub next_cursor: i64,
}

#[derive(Debug, Serialize, TS)]
pub struct InputVerification {
    pub valid: bool,
    #[ts(type = "number")]
    pub checked: i64,
    #[ts(type = "number | null")]
    pub first_break: Option<i64>,
}

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("{0}")]
    Code(&'static str),
    #[error("SEQUENCE_CONFLICT: current_sequence={0}")]
    Sequence(i64),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
type Result<T> = std::result::Result<T, InputError>;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputActorKind {
    OwnerUi,
    AgentMcp,
}
impl InputActorKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::OwnerUi => "owner_ui",
            Self::AgentMcp => "agent_mcp",
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "operation", content = "body", rename_all = "snake_case")]
pub enum InputWrite {
    Create(CreateInput),
    Publish(PublishInput),
    Answer(AnswerInput),
    Status(InputStatusWrite),
    Undo(InputStatusWrite),
    Snooze(SnoozeInput),
    FollowUp(FollowUpInput),
}
impl InputWrite {
    fn write_key(&self) -> (&str, i64) {
        match self {
            Self::Create(v) => (&v.request_id, v.expected_sequence),
            Self::Publish(v) => (&v.request_id, v.expected_sequence),
            Self::Answer(v) => (&v.request_id, v.expected_sequence),
            Self::Snooze(v) => (&v.request_id, v.expected_sequence),
            Self::FollowUp(v) => (&v.request_id, v.expected_sequence),
            Self::Status(v) | Self::Undo(v) => (&v.request_id, v.expected_sequence),
        }
    }
}

fn canonical(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(object) => {
                let mut entries: Vec<_> = object.iter().collect();
                entries.sort_by_key(|(key, _)| *key);
                Value::Object(
                    entries
                        .into_iter()
                        .map(|(k, v)| (k.clone(), sorted(v)))
                        .collect(),
                )
            }
            Value::Array(values) => Value::Array(values.iter().map(sorted).collect()),
            value => value.clone(),
        }
    }
    sorted(value).to_string()
}
fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
fn event_hash(event: &InputEvent) -> String {
    let data = json!({
        "id": event.id, "workspace_id": event.workspace_id, "input_id": event.input_id,
        "sequence": event.sequence, "actor_kind": event.actor_kind, "actor": event.actor,
        "event_type": event.event_type, "version": event.version,
        "payload": event.payload, "request_id": event.request_id,
        "request_hash": event.request_hash, "created_at": event.created_at,
    });
    digest(&format!("{}{}", event.prev_hash, canonical(&data)))
}

impl InputContract {
    fn validate(&self) -> Result<()> {
        let mut ids = std::collections::HashSet::new();
        if self.choices.len() > 100 {
            return Err(InputError::Code("SCHEMA_INVALID"));
        }
        for choice in &self.choices {
            if choice.id.is_empty()
                || choice.id.len() > 128
                || choice.label.trim().is_empty()
                || choice.label.len() > 1024
                || !ids.insert(&choice.id)
            {
                return Err(InputError::Code("SCHEMA_INVALID"));
            }
        }
        Ok(())
    }
    pub fn validate_answer(&self, answer: &InputAnswer) -> Result<bool> {
        if serde_json::to_vec(answer)?.len() > MAX_ANSWER_BYTES {
            return Err(InputError::Code("PAYLOAD_TOO_LARGE"));
        }
        if answer
            .choice_id
            .as_ref()
            .is_some_and(|id| !self.choices.iter().any(|c| &c.id == id))
        {
            return Err(InputError::Code("ANSWER_INVALID"));
        }
        let empty =
            answer.choice_id.is_none() && answer.text.as_ref().is_none_or(|s| s.trim().is_empty());
        if empty && !self.allow_no_answer_yet {
            return Err(InputError::Code("ANSWER_INVALID"));
        }
        Ok(empty)
    }
}
impl InputContent {
    fn validate(&self, workspace: Uuid) -> Result<()> {
        if self.html.len() > MAX_HTML_BYTES {
            return Err(InputError::Code("PAYLOAD_TOO_LARGE"));
        }
        if self.title.trim().is_empty() || self.title.len() > 512 {
            return Err(InputError::Code("SCHEMA_INVALID"));
        }
        self.contract.validate()?;
        validate_image_sources(&self.html, workspace)
    }
}

fn validate_image_sources(html: &str, workspace: Uuid) -> Result<()> {
    struct Images {
        preview: String,
        svg_depth: Cell<usize>,
        invalid: Cell<bool>,
    }
    impl TokenSink for Images {
        type Handle = ();

        fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
            let TagToken(tag) = token else {
                return TokenSinkResult::Continue;
            };
            let name: &str = &tag.name;
            // shortcut: track SVG nesting only; use a tree builder if namespace recovery matters.
            if name == "svg" {
                let depth = self.svg_depth.get();
                if tag.kind != StartTag {
                    self.svg_depth.set(depth.saturating_sub(1));
                } else if !tag.self_closing {
                    self.svg_depth.set(depth + 1);
                }
            }
            if tag.kind != StartTag {
                return TokenSinkResult::Continue;
            }
            let attribute = |name: &str| {
                tag.attrs
                    .iter()
                    .find(|attr| attr.name.local.as_ref() == name)
                    .map(|attr| attr.value.as_ref())
            };
            let invalid = match name {
                "img" => attribute("src").is_some_and(|source| {
                    !is_embedded_raster(source)
                        && workspace_image_path(source, &self.preview).is_none()
                }),
                "image" if self.svg_depth.get() > 0 => attribute("href")
                    .or_else(|| attribute("xlink:href"))
                    .is_some_and(|source| {
                        !source.starts_with("blob:")
                            && !source
                                .get(..11)
                                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:image/"))
                    }),
                "script" | "style" if tag.self_closing && self.svg_depth.get() > 0 => {
                    return TokenSinkResult::Continue;
                }
                "script" => return TokenSinkResult::RawData(RawKind::ScriptData),
                "style" => return TokenSinkResult::RawData(RawKind::Rawtext),
                _ if self.svg_depth.get() > 0 => return TokenSinkResult::Continue,
                "xmp" | "iframe" | "noembed" | "noframes" | "noscript" => {
                    return TokenSinkResult::RawData(RawKind::Rawtext);
                }
                "title" | "textarea" => return TokenSinkResult::RawData(RawKind::Rcdata),
                "plaintext" => return TokenSinkResult::Plaintext,
                _ => return TokenSinkResult::Continue,
            };
            if invalid {
                self.invalid.set(true);
            }
            TokenSinkResult::Continue
        }

        fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
            self.svg_depth.get() > 0
        }
    }

    let input = BufferQueue::default();
    input.push_back(html.into());
    let tokenizer = Tokenizer::new(
        Images {
            preview: format!("workspaces/{workspace}/files/preview/"),
            svg_depth: Cell::new(0),
            invalid: Cell::new(false),
        },
        Default::default(),
    );
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    if tokenizer.sink.invalid.get() {
        return Err(InputError::Code("IMAGE_SOURCE_INVALID"));
    }
    Ok(())
}

// Match the embedded image pattern in input-rich-content.js.
fn is_embedded_raster(source: &str) -> bool {
    let Some((kind, data)) = source
        .strip_prefix("data:image/")
        .and_then(|source| source.split_once(";base64,"))
    else {
        return false;
    };
    matches!(
        kind,
        "png" | "jpeg" | "gif" | "webp" | "avif" | "bmp" | "x-icon"
    ) && !data.is_empty()
        && data.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '+' | '/' | '=')
                // JavaScript's \s includes BOM but excludes NEL.
                || (c.is_whitespace() && c != '\u{85}')
                || c == '\u{feff}'
        })
}

// Match inputImagePath; the server cannot check the browser's origin or host ID.
fn workspace_image_path(source: &str, preview: &str) -> Option<()> {
    let parsed;
    let mut path = if source.starts_with("http://") || source.starts_with("https://") {
        parsed = url::Url::parse(source).ok()?;
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some_and(|query| !query.is_empty())
            || parsed
                .fragment()
                .is_some_and(|fragment| !fragment.is_empty())
        {
            return None;
        }
        parsed.path()
    } else {
        source
    };
    if !path.starts_with(".bettercoding-uploads/") {
        let mut route = path.strip_prefix("/api/")?;
        if let Some(host) = route.strip_prefix("host/") {
            let (id, rest) = host.split_once('/')?;
            image_path_segment(id)?;
            route = rest;
        }
        path = route.strip_prefix(preview)?;
    }
    let mut segments = path.rsplit('/');
    let last = image_path_segment(segments.next()?)?;
    let (_, ext) = last.rsplit_once('.')?;
    (matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "bmp" | "ico"
    ) && segments.all(|segment| image_path_segment(segment).is_some()))
    .then_some(())
}

fn image_path_segment(segment: &str) -> Option<Cow<'_, str>> {
    let decoded = percent_decode_str(segment).decode_utf8().ok()?;
    (!decoded.is_empty()
        && !matches!(decoded.as_ref(), "." | "..")
        && !decoded.contains(['%', '\\', '/', '?', '#'])
        && !decoded.bytes().any(|b| b < 32))
    .then_some(decoded)
}

fn validate_priority(priority: &str) -> Result<()> {
    if !["P0", "P1", "P2", "P3", "P4"].contains(&priority) {
        return Err(InputError::Code("SCHEMA_INVALID"));
    }
    Ok(())
}

/// Reads a leading "P<n> · " title prefix, the level agents wrote into titles before priority existed.
fn title_priority(title: &str) -> Option<String> {
    let rest = title.strip_prefix('P')?;
    let level = rest.chars().next().filter(|c| ('0'..='4').contains(c))?;
    rest[1..].starts_with(" · ").then(|| format!("P{level}"))
}

/// Counts open Inputs by the `InputDetail::awaiting_agent` rule. Scheduled Inputs
/// count too, because the agent still owes them a reply.
const AWAITING_AGENT_COUNT: &str = "SELECT count(*) FROM workspace_inputs i WHERE i.workspace_id=? AND i.status='open' AND coalesce((SELECT max(e.sequence) FROM workspace_input_events e WHERE e.workspace_id=i.workspace_id AND e.input_id=i.id AND e.event_type='follow_up_posted' AND e.actor_kind='owner_ui'),0) > coalesce((SELECT max(e.sequence) FROM workspace_input_events e WHERE e.workspace_id=i.workspace_id AND e.input_id=i.id AND e.event_type='version_published' AND e.actor_kind='agent_mcp'),0)";

impl WorkspaceInput {
    pub async fn set_priority(
        pool: &SqlitePool,
        workspace: Uuid,
        id: &str,
        priority: &str,
    ) -> Result<Self> {
        Self::reconcile_expiry(pool, Some(workspace), Some(id), None).await?;
        validate_priority(priority)?;
        let input = sqlx::query_as("UPDATE workspace_inputs SET priority=? WHERE workspace_id=? AND id=? AND status IN ('open','answered') RETURNING *")
            .bind(priority).bind(workspace).bind(id).fetch_optional(pool).await?;
        match input {
            Some(input) => Ok(input),
            None => {
                Self::get(pool, workspace, id).await?;
                Err(InputError::Code("INVALID_TRANSITION"))
            }
        }
    }

    pub async fn get(pool: &SqlitePool, workspace: Uuid, id: &str) -> Result<Self> {
        Self::reconcile_expiry(pool, Some(workspace), Some(id), None).await?;
        sqlx::query_as("SELECT * FROM workspace_inputs WHERE workspace_id=? AND id=?")
            .bind(workspace)
            .bind(id)
            .fetch_optional(pool)
            .await?
            .ok_or(InputError::Code("NOT_FOUND"))
    }
    pub async fn detail(
        pool: &SqlitePool,
        workspace: Uuid,
        id: &str,
        version: Option<i64>,
        html: bool,
    ) -> Result<InputDetail> {
        Self::reconcile_expiry(pool, Some(workspace), Some(id), None).await?;
        let mut tx = pool.begin().await?;
        let input = sqlx::query_as("SELECT * FROM workspace_inputs WHERE workspace_id=? AND id=?")
            .bind(workspace)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(InputError::Code("NOT_FOUND"))?;
        let detail = Self::detail_on(&mut tx, input, version, html).await?;
        tx.commit().await?;
        Ok(detail)
    }

    async fn detail_on(
        connection: &mut sqlx::SqliteConnection,
        input: Self,
        version: Option<i64>,
        html: bool,
    ) -> Result<InputDetail> {
        let workspace = input.workspace_id;
        let id = &input.id;
        let version = version.unwrap_or(input.current_version);
        let (title, body, contract, content_hash): (String, String, String, String) = sqlx::query_as(
            "SELECT title,html,contract,content_hash FROM workspace_input_versions WHERE workspace_id=? AND input_id=? AND version=?")
            .bind(workspace).bind(id).bind(version).fetch_optional(&mut *connection).await?
            .ok_or(InputError::Code("NOT_FOUND"))?;
        let answers = sqlx::query_as("SELECT * FROM workspace_input_events WHERE workspace_id=? AND input_id=? AND event_type='answer_submitted' ORDER BY sequence")
            .bind(workspace).bind(id).fetch_all(&mut *connection).await?;
        let thread: Vec<InputEvent> = sqlx::query_as("SELECT cursor,id,workspace_id,input_id,sequence,actor_kind,actor,event_type,version,json_remove(payload,'$.content.html') AS payload,request_id,request_hash,created_at,prev_hash,hash FROM workspace_input_events WHERE workspace_id=? AND input_id=? AND event_type IN ('follow_up_posted','version_published') ORDER BY sequence")
            .bind(workspace).bind(id).fetch_all(&mut *connection).await?;
        let last = |event_type: &str, actor_kind: &str| {
            thread
                .iter()
                .filter(|e| e.event_type == event_type && e.actor_kind == actor_kind)
                .map(|e| e.sequence)
                .max()
                .unwrap_or(0)
        };
        let awaiting_agent = input.status == "open"
            && last("follow_up_posted", "owner_ui") > last("version_published", "agent_mcp");
        Ok(InputDetail {
            input,
            version: InputVersion {
                version,
                title,
                html: html.then_some(body),
                contract: serde_json::from_str(&contract)?,
                content_hash,
            },
            answers,
            thread,
            awaiting_agent,
        })
    }
    pub async fn list(
        pool: &SqlitePool,
        workspace: Uuid,
        status: Option<&str>,
        cursor: &str,
        limit: i64,
    ) -> Result<InputPage> {
        let statuses: Vec<_> = status.map(|s| s.split(',').collect()).unwrap_or_default();
        if statuses
            .iter()
            .any(|s| !["open", "answered", "closed", "cancelled", "expired"].contains(s))
        {
            return Err(InputError::Code("INVALID_TRANSITION"));
        }
        let filter = statuses.join(",");
        let cutoff = utc_string(Utc::now());
        Self::reconcile_expiry(pool, Some(workspace), None, Some(&cutoff)).await?;
        let mut tx = pool.begin().await?;
        // A writer can make a due row visible after the probe and before this snapshot.
        let rows: Vec<WorkspaceInput> = sqlx::query_as("SELECT * FROM workspace_inputs WHERE workspace_id=?1 AND id>?2 AND (?3='' OR instr(','||?3||',', ','||status||',')>0) AND (status!='open' OR ((show_at IS NULL OR show_at<=?4) AND (expires_at IS NULL OR expires_at>?4))) ORDER BY id LIMIT ?5")
            .bind(workspace).bind(cursor).bind(&filter).bind(&cutoff).bind(limit.clamp(1, 100)+1).fetch_all(&mut *tx).await?;
        let more = rows.len() > limit.clamp(1, 100) as usize;
        let mut inputs = Vec::new();
        for row in rows.into_iter().take(limit.clamp(1, 100) as usize) {
            inputs.push(Self::detail_on(&mut tx, row, None, false).await?);
        }
        let next_cursor = more.then(|| inputs.last().unwrap().input.id.clone());
        let (pending_count,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM workspace_inputs WHERE workspace_id=?1 AND status='open' AND (show_at IS NULL OR show_at<=?2) AND (expires_at IS NULL OR expires_at>?2)",
        )
        .bind(workspace)
        .bind(&cutoff)
        .fetch_one(&mut *tx)
        .await?;
        let (awaiting_agent_count,): (i64,) = sqlx::query_as(AWAITING_AGENT_COUNT)
            .bind(workspace)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(InputPage {
            inputs,
            next_cursor,
            pending_count,
            awaiting_agent_count,
        })
    }
    pub async fn events(
        pool: &SqlitePool,
        workspace: Uuid,
        id: Option<&str>,
        cursor: i64,
        limit: i64,
    ) -> Result<InputEventPage> {
        Self::reconcile_expiry(pool, Some(workspace), id, None).await?;
        let events: Vec<InputEvent> = sqlx::query_as("SELECT * FROM workspace_input_events WHERE workspace_id=? AND cursor>? AND (? IS NULL OR input_id=?) ORDER BY cursor LIMIT ?")
            .bind(workspace).bind(cursor).bind(id).bind(id).bind(limit.clamp(1,100)).fetch_all(pool).await?;
        let next_cursor = events.last().map_or(cursor, |e| e.cursor);
        Ok(InputEventPage {
            events,
            next_cursor,
        })
    }
    pub async fn verify(pool: &SqlitePool, workspace: Uuid, id: &str) -> Result<InputVerification> {
        let projection = Self::get(pool, workspace, id).await?;
        let events: Vec<InputEvent> = sqlx::query_as("SELECT * FROM workspace_input_events WHERE workspace_id=? AND input_id=? ORDER BY sequence")
            .bind(workspace).bind(id).fetch_all(pool).await?;
        let mut prev = String::new();
        let mut checked = 0;
        for event in events {
            if event.sequence != checked + 1
                || event.prev_hash != prev
                || event.hash != event_hash(&event)
            {
                return Ok(InputVerification {
                    valid: false,
                    checked,
                    first_break: Some(event.sequence),
                });
            }
            checked += 1;
            prev = event.hash;
        }
        let valid = checked == projection.sequence && checked > 0;
        Ok(InputVerification {
            valid,
            checked,
            first_break: (!valid).then_some(checked + 1),
        })
    }
    pub async fn write(
        pool: &SqlitePool,
        workspace: Uuid,
        id: Option<&str>,
        actor_kind: InputActorKind,
        actor: &str,
        write: InputWrite,
    ) -> Result<InputReceipt> {
        let (request_id, expected) = write.write_key();
        if request_id.is_empty() || request_id.len() > 128 || actor.is_empty() || actor.len() > 256
        {
            return Err(InputError::Code("SCHEMA_INVALID"));
        }
        let request_hash = digest(&canonical(
            &json!({"input_id": id, "actor_kind":actor_kind, "actor":actor, "write":write}),
        ));
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let live_workspace: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM workspaces WHERE id=?")
            .bind(workspace)
            .fetch_optional(&mut *tx)
            .await?;
        if live_workspace.is_none() {
            return Err(InputError::Code("NOT_FOUND"));
        }
        if let Some(event) = sqlx::query_as::<_, InputEvent>(
            "SELECT * FROM workspace_input_events WHERE workspace_id=? AND request_id=?",
        )
        .bind(workspace)
        .bind(request_id)
        .fetch_optional(&mut *tx)
        .await?
        {
            if event.request_hash != request_hash {
                return Err(InputError::Code("IDEMPOTENCY_CONFLICT"));
            }
            let status = event.payload["status"]
                .as_str()
                .ok_or(InputError::Code("NOT_FOUND"))?
                .to_string();
            return Ok(receipt(event, status));
        }
        let accepted_at = Utc::now();
        let now = utc_string(accepted_at);
        let mut content = None;
        let mut new_generation = false;
        let (mut input, event_type, payload) = match &write {
            InputWrite::Create(request) => {
                if !matches!(actor_kind, InputActorKind::AgentMcp) {
                    return Err(InputError::Code("FORBIDDEN"));
                }
                if expected != 0 {
                    return Err(InputError::Sequence(0));
                }
                if request.external_key.is_empty() || request.external_key.len() > 256 {
                    return Err(InputError::Code("SCHEMA_INVALID"));
                }
                request.content.validate(workspace)?;
                if let Some(priority) = &request.priority {
                    validate_priority(priority)?;
                }
                let exists: Option<(String,)> = sqlx::query_as(
                    "SELECT id FROM workspace_inputs WHERE workspace_id=? AND external_key=?",
                )
                .bind(workspace)
                .bind(&request.external_key)
                .fetch_optional(&mut *tx)
                .await?;
                if exists.is_some() {
                    return Err(InputError::Code("IDEMPOTENCY_CONFLICT"));
                }
                let expires_at = if let Some(seconds) = request.expires_in {
                    if seconds <= 0 || request.expires_at.is_some() {
                        return Err(InputError::Code("SCHEMA_INVALID"));
                    }
                    let deadline = chrono::TimeDelta::try_seconds(seconds)
                        .and_then(|duration| accepted_at.checked_add_signed(duration))
                        .filter(|deadline| deadline.year() <= 9999)
                        .ok_or(InputError::Code("SCHEMA_INVALID"))?;
                    Some(utc_string(deadline))
                } else {
                    normalize_show_at(request.expires_at.as_ref().and_then(|v| v.as_deref()))?
                };
                new_generation = true;
                let input = Self {
                    expires_at,
                    show_at: normalize_show_at(
                        request.show_at.as_ref().and_then(|v| v.as_deref()),
                    )?,
                    priority: request
                        .priority
                        .clone()
                        .or_else(|| title_priority(&request.content.title))
                        .unwrap_or_else(|| "P2".into()),
                    id: Uuid::new_v4().to_string(),
                    workspace_id: workspace,
                    external_key: request.external_key.clone(),
                    creator: actor.to_string(),
                    current_version: 1,
                    status: "open".into(),
                    sequence: 0,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                };
                sqlx::query("INSERT INTO workspace_inputs (id,workspace_id,external_key,creator,current_version,status,sequence,created_at,updated_at,priority,show_at,expires_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)")
                    .bind(&input.id).bind(workspace).bind(&input.external_key).bind(actor).bind(1).bind("open").bind(0).bind(&now).bind(&now).bind(&input.priority).bind(&input.show_at).bind(&input.expires_at).execute(&mut *tx).await?;
                content = Some(request.content.clone());
                (
                    input,
                    "created",
                    json!({"external_key":request.external_key,"creator":actor,"content":request.content}),
                )
            }
            _ => {
                let id = id.ok_or(InputError::Code("NOT_FOUND"))?;
                let mut input: Self =
                    sqlx::query_as("SELECT * FROM workspace_inputs WHERE workspace_id=? AND id=?")
                        .bind(workspace)
                        .bind(id)
                        .fetch_optional(&mut *tx)
                        .await?
                        .ok_or(InputError::Code("NOT_FOUND"))?;
                if expire_on(&mut tx, Some(workspace), Some(id), &now, None).await? > 0 {
                    tx.commit().await?;
                    return Err(InputError::Code("INVALID_TRANSITION"));
                }
                if input.sequence != expected {
                    return Err(InputError::Sequence(input.sequence));
                }
                if matches!(actor_kind, InputActorKind::AgentMcp) && input.creator != actor {
                    return Err(InputError::Code("FORBIDDEN"));
                }
                let (event_type, payload) = match &write {
                    InputWrite::Publish(request) => {
                        if !matches!(actor_kind, InputActorKind::AgentMcp) {
                            return Err(InputError::Code("FORBIDDEN"));
                        }
                        if !["open", "answered"].contains(&input.status.as_str()) {
                            return Err(InputError::Code("INVALID_TRANSITION"));
                        }
                        request.content.validate(workspace)?;
                        if let Some(priority) = request
                            .priority
                            .clone()
                            .or_else(|| title_priority(&request.content.title))
                        {
                            validate_priority(&priority)?;
                            input.priority = priority;
                        }
                        if let Some(expires_at) = &request.expires_at {
                            input.expires_at = normalize_show_at(expires_at.as_deref())?;
                        }
                        if let Some(show_at) = &request.show_at {
                            input.show_at = normalize_show_at(show_at.as_deref())?;
                            new_generation = true;
                        }
                        new_generation |= request.request_answer && input.status == "answered";
                        input.current_version += 1;
                        if request.request_answer {
                            input.status = "open".into();
                        }
                        content = Some(request.content.clone());
                        (
                            "version_published",
                            json!({"content":request.content,"request_answer":request.request_answer}),
                        )
                    }
                    InputWrite::Snooze(request) => {
                        if !matches!(actor_kind, InputActorKind::OwnerUi) {
                            return Err(InputError::Code("FORBIDDEN"));
                        }
                        if input.status != "open" {
                            return Err(InputError::Code("INVALID_TRANSITION"));
                        }
                        input.show_at = normalize_show_at(request.show_at.as_deref())?;
                        new_generation = true;
                        ("snoozed", json!({"show_at":input.show_at}))
                    }
                    InputWrite::FollowUp(request) => {
                        if !matches!(actor_kind, InputActorKind::OwnerUi) {
                            return Err(InputError::Code("FORBIDDEN"));
                        }
                        if input.status != "open" {
                            return Err(InputError::Code("INVALID_TRANSITION"));
                        }
                        if request.text.len() > MAX_ANSWER_BYTES {
                            return Err(InputError::Code("PAYLOAD_TOO_LARGE"));
                        }
                        if request.text.trim().is_empty() {
                            return Err(InputError::Code("SCHEMA_INVALID"));
                        }
                        ("follow_up_posted", json!({"text":request.text}))
                    }
                    InputWrite::Answer(request) => {
                        if !matches!(actor_kind, InputActorKind::OwnerUi) {
                            return Err(InputError::Code("FORBIDDEN"));
                        }
                        if request.version != input.current_version {
                            return Err(InputError::Code("VERSION_CONFLICT"));
                        }
                        if input.status != "open" {
                            return Err(InputError::Code("INVALID_TRANSITION"));
                        }
                        let (contract, hash): (String, String) = sqlx::query_as("SELECT contract,content_hash FROM workspace_input_versions WHERE workspace_id=? AND input_id=? AND version=?").bind(workspace).bind(id).bind(input.current_version).fetch_one(&mut *tx).await?;
                        let no_answer = serde_json::from_str::<InputContract>(&contract)?
                            .validate_answer(&request.answer)?;
                        let mut payload = json!({"answer":request.answer,"no_answer_yet":no_answer,"content_hash":hash});
                        if let Some(disposition) = request.disposition {
                            payload["disposition"] = json!(disposition);
                        }
                        match request.disposition {
                            Some(AnswerDisposition::Close) => {
                                payload["prior_status"] =
                                    json!(if no_answer { "open" } else { "answered" });
                                input.status = "closed".into();
                            }
                            Some(AnswerDisposition::KeepOpen) => {}
                            None if !no_answer => input.status = "answered".into(),
                            None => {}
                        }
                        ("answer_submitted", payload)
                    }
                    InputWrite::Status(request) => {
                        if !["closed", "cancelled"].contains(&request.status.as_str())
                            || !["open", "answered"].contains(&input.status.as_str())
                        {
                            return Err(InputError::Code("INVALID_TRANSITION"));
                        }
                        if request.status == "cancelled"
                            && !matches!(actor_kind, InputActorKind::AgentMcp)
                        {
                            return Err(InputError::Code("FORBIDDEN"));
                        }
                        let prior = input.status.clone();
                        input.status = request.status.clone();
                        (
                            if input.status == "closed" {
                                "closed"
                            } else {
                                "cancelled"
                            },
                            json!({"prior_status":prior,"reason":request.reason}),
                        )
                    }
                    InputWrite::Undo(_) => {
                        if !matches!(actor_kind, InputActorKind::OwnerUi)
                            || input.status != "closed"
                        {
                            return Err(InputError::Code("INVALID_TRANSITION"));
                        }
                        let last: InputEvent = sqlx::query_as("SELECT * FROM workspace_input_events WHERE workspace_id=? AND input_id=? ORDER BY sequence DESC LIMIT 1").bind(workspace).bind(id).fetch_one(&mut *tx).await?;
                        let closed_by_answer = last.event_type == "answer_submitted"
                            && last.payload["disposition"] == json!(AnswerDisposition::Close);
                        if (last.event_type != "closed" && !closed_by_answer)
                            || last.actor_kind != "owner_ui"
                            || last.actor != actor
                        {
                            return Err(InputError::Code("FORBIDDEN"));
                        }
                        let payload = last.payload;
                        if payload["prior_status"] == "open"
                            && input
                                .expires_at
                                .as_deref()
                                .is_some_and(|deadline| deadline <= now.as_str())
                        {
                            return Err(InputError::Code("INVALID_TRANSITION"));
                        }
                        input.status = payload["prior_status"]
                            .as_str()
                            .filter(|s| ["open", "answered"].contains(s))
                            .ok_or(InputError::Code("INVALID_TRANSITION"))?
                            .to_string();
                        let (title, html, contract): (String, String, String) = sqlx::query_as("SELECT title,html,contract FROM workspace_input_versions WHERE workspace_id=? AND input_id=? AND version=?").bind(workspace).bind(id).bind(input.current_version).fetch_one(&mut *tx).await?;
                        new_generation = input.status == "open";
                        let snapshot = InputContent {
                            title,
                            html,
                            contract: serde_json::from_str(&contract)?,
                        };
                        input.current_version += 1;
                        content = Some(snapshot.clone());
                        (
                            "version_published",
                            json!({"undo_event_id":last.id,"content":snapshot}),
                        )
                    }
                    InputWrite::Create(_) => unreachable!(),
                };
                (input, event_type, payload)
            }
        };
        input.sequence += 1;
        let mut payload = payload;
        let expires_now = input.status == "open"
            && input
                .expires_at
                .as_deref()
                .is_some_and(|deadline| deadline <= now.as_str());
        let receipt_status = if expires_now {
            "expired".to_string()
        } else {
            input.status.clone()
        };
        payload["status"] = json!(receipt_status);
        payload["expires_at"] = json!(input.expires_at);
        payload["show_at"] = json!(input.show_at);
        if let Some(content) = content {
            let hash = digest(&canonical(&serde_json::to_value(&content)?));
            sqlx::query("INSERT INTO workspace_input_versions (workspace_id,input_id,version,title,html,contract,content_hash) VALUES (?,?,?,?,?,?,?)")
                .bind(workspace).bind(&input.id).bind(input.current_version).bind(&content.title).bind(&content.html).bind(canonical(&serde_json::to_value(&content.contract)?)).bind(hash).execute(&mut *tx).await?;
        }
        let previous: Option<(String,)> = sqlx::query_as("SELECT hash FROM workspace_input_events WHERE workspace_id=? AND input_id=? ORDER BY sequence DESC LIMIT 1").bind(workspace).bind(&input.id).fetch_optional(&mut *tx).await?;
        let mut event = InputEvent {
            cursor: 0,
            id: Uuid::new_v4().to_string(),
            workspace_id: workspace,
            input_id: input.id.clone(),
            sequence: input.sequence,
            actor_kind: actor_kind.as_str().into(),
            actor: actor.into(),
            event_type: event_type.into(),
            version: input.current_version,
            payload,
            request_id: request_id.into(),
            request_hash,
            created_at: now.clone(),
            prev_hash: previous.map_or_else(String::new, |p| p.0),
            hash: String::new(),
        };
        insert_event(&mut tx, &mut event).await?;
        sqlx::query("UPDATE workspace_inputs SET current_version=?,status=?,sequence=?,updated_at=?,priority=?,show_at=?,expires_at=? WHERE workspace_id=? AND id=?")
            .bind(input.current_version).bind(&input.status).bind(input.sequence).bind(&now).bind(&input.priority).bind(&input.show_at).bind(&input.expires_at).bind(workspace).bind(&input.id).execute(&mut *tx).await?;
        if new_generation || input.status != "open" {
            sqlx::query("UPDATE workspace_input_availability SET finished_at=? WHERE workspace_id=? AND input_id=? AND finished_at IS NULL")
                .bind(&now).bind(workspace).bind(&input.id).execute(&mut *tx).await?;
        }
        if new_generation {
            sqlx::query("UPDATE workspace_inputs SET availability_generation=? WHERE workspace_id=? AND id=?")
                .bind(&event.id).bind(workspace).bind(&input.id).execute(&mut *tx).await?;
            if input.status == "open" {
                let available = input
                    .show_at
                    .as_deref()
                    .is_none_or(|time| time <= now.as_str());
                sqlx::query("INSERT INTO workspace_input_availability(generation,workspace_id,input_id,available_event_id) VALUES (?,?,?,?)")
                    .bind(&event.id).bind(workspace).bind(&input.id).bind(available.then_some(&event.id)).execute(&mut *tx).await?;
            }
        }
        expire_on(&mut tx, Some(workspace), Some(&input.id), &now, None).await?;
        tx.commit().await?;
        Ok(receipt(event, receipt_status))
    }
}
#[derive(Debug, FromRow)]
pub struct InputNotificationClaim {
    pub generation: String,
    pub workspace_id: Uuid,
    pub token: String,
}

async fn insert_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    event: &mut InputEvent,
) -> Result<()> {
    event.hash = event_hash(event);
    event.cursor = sqlx::query("INSERT INTO workspace_input_events (id,workspace_id,input_id,sequence,actor_kind,actor,event_type,version,payload,request_id,request_hash,created_at,prev_hash,hash) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
        .bind(&event.id).bind(event.workspace_id).bind(&event.input_id).bind(event.sequence).bind(&event.actor_kind).bind(&event.actor).bind(&event.event_type).bind(event.version).bind(canonical(&event.payload)).bind(&event.request_id).bind(&event.request_hash).bind(&event.created_at).bind(&event.prev_hash).bind(&event.hash).execute(&mut **tx).await?.last_insert_rowid();
    Ok(())
}

// Call inside the caller's write transaction so a due record cannot race a write.
async fn expire_on(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    workspace: Option<Uuid>,
    id: Option<&str>,
    now: &str,
    cutoff: Option<&str>,
) -> Result<usize> {
    let due: Vec<WorkspaceInput> = sqlx::query_as("SELECT * FROM workspace_inputs WHERE status='open' AND expires_at<=? AND (? IS NULL OR workspace_id=?) AND (? IS NULL OR id=?) ORDER BY expires_at,id")
        .bind(cutoff.unwrap_or(now)).bind(workspace).bind(workspace).bind(id).bind(id).fetch_all(&mut **tx).await?;
    for input in &due {
        let (previous,): (String,) = sqlx::query_as("SELECT hash FROM workspace_input_events WHERE workspace_id=? AND input_id=? ORDER BY sequence DESC LIMIT 1")
            .bind(input.workspace_id).bind(&input.id).fetch_one(&mut **tx).await?;
        let mut event = InputEvent {
            cursor: 0,
            id: Uuid::new_v4().to_string(),
            workspace_id: input.workspace_id,
            input_id: input.id.clone(),
            sequence: input.sequence + 1,
            actor_kind: "system".into(),
            actor: "input_expiry".into(),
            event_type: "expired".into(),
            version: input.current_version,
            payload: json!({"status":"expired", "expires_at":input.expires_at}),
            request_id: format!("expiry:{}", Uuid::new_v4()),
            request_hash: digest(&canonical(
                &json!({"input_id":input.id, "expires_at":input.expires_at}),
            )),
            created_at: now.into(),
            prev_hash: previous,
            hash: String::new(),
        };
        insert_event(tx, &mut event).await?;
        sqlx::query("UPDATE workspace_inputs SET status='expired',sequence=?,updated_at=? WHERE workspace_id=? AND id=?")
            .bind(event.sequence).bind(now).bind(input.workspace_id).bind(&input.id).execute(&mut **tx).await?;
        sqlx::query("UPDATE workspace_input_availability SET finished_at=? WHERE workspace_id=? AND input_id=? AND finished_at IS NULL")
            .bind(now).bind(input.workspace_id).bind(&input.id).execute(&mut **tx).await?;
    }
    Ok(due.len())
}

impl WorkspaceInput {
    async fn reconcile_expiry(
        pool: &SqlitePool,
        workspace: Option<Uuid>,
        id: Option<&str>,
        cutoff: Option<&str>,
    ) -> Result<usize> {
        let probe_time = cutoff.map_or_else(|| Cow::Owned(utc_string(Utc::now())), Cow::Borrowed);
        let due = sqlx::query_scalar::<_, i64>("SELECT 1 FROM workspace_inputs WHERE status='open' AND expires_at<=? AND (? IS NULL OR workspace_id=?) AND (? IS NULL OR id=?) LIMIT 1")
            .bind(probe_time.as_ref()).bind(workspace).bind(workspace).bind(id).bind(id).fetch_optional(pool).await?;
        if due.is_none() {
            return Ok(0);
        }
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = utc_string(Utc::now());
        let count = expire_on(&mut tx, workspace, id, &now, cutoff).await?;
        tx.commit().await?;
        Ok(count)
    }

    /// Release at most 100 generations per tick, including overdue work after restart.
    pub async fn release_due(pool: &SqlitePool) -> Result<usize> {
        let now = utc_string(Utc::now());
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        expire_on(&mut tx, None, None, &now, None).await?;
        let due: Vec<(String, Uuid, String, i64, i64)> = sqlx::query_as("SELECT a.generation,i.workspace_id,i.id,i.sequence,i.current_version FROM workspace_input_availability a JOIN workspace_inputs i ON i.id=a.input_id AND i.workspace_id=a.workspace_id JOIN workspaces w ON w.id=i.workspace_id WHERE a.generation=i.availability_generation AND a.available_event_id IS NULL AND a.finished_at IS NULL AND i.status='open' AND (i.expires_at IS NULL OR i.expires_at>?) AND (i.show_at IS NULL OR i.show_at<=?) ORDER BY i.show_at,i.id LIMIT 100")
            .bind(&now).bind(&now).fetch_all(&mut *tx).await?;
        for (generation, workspace, id, sequence, version) in &due {
            let (previous,): (String,) = sqlx::query_as("SELECT hash FROM workspace_input_events WHERE workspace_id=? AND input_id=? ORDER BY sequence DESC LIMIT 1")
                .bind(workspace).bind(id).fetch_one(&mut *tx).await?;
            let mut event = InputEvent {
                cursor: 0,
                id: Uuid::new_v4().to_string(),
                workspace_id: *workspace,
                input_id: id.clone(),
                sequence: sequence + 1,
                actor_kind: "system".into(),
                actor: "input_availability".into(),
                event_type: "available".into(),
                version: *version,
                payload: json!({"status":"open", "generation":generation}),
                request_id: format!("availability:{}", Uuid::new_v4()),
                request_hash: digest(&canonical(&json!({"generation":generation}))),
                created_at: now.clone(),
                prev_hash: previous,
                hash: String::new(),
            };
            insert_event(&mut tx, &mut event).await?;
            sqlx::query(
                "UPDATE workspace_inputs SET sequence=?,updated_at=? WHERE workspace_id=? AND id=?",
            )
            .bind(event.sequence)
            .bind(&now)
            .bind(workspace)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE workspace_input_availability SET available_event_id=? WHERE generation=?",
            )
            .bind(&event.id)
            .bind(generation)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(due.len())
    }

    /// One atomic, expiring claim. Competing workers cannot own the same token.
    pub async fn claim_notification(pool: &SqlitePool) -> Result<Option<InputNotificationClaim>> {
        Self::reconcile_expiry(pool, None, None, None).await?;
        let time = Utc::now();
        let now = utc_string(time);
        let until = utc_string(time + chrono::Duration::seconds(60));
        let token = Uuid::new_v4().to_string();
        let claim = sqlx::query_as("UPDATE workspace_input_availability SET claim_token=?,claim_until=? WHERE generation=(SELECT a.generation FROM workspace_input_availability a JOIN workspace_inputs i ON i.id=a.input_id AND i.workspace_id=a.workspace_id JOIN workspaces w ON w.id=i.workspace_id WHERE a.generation=i.availability_generation AND a.available_event_id IS NOT NULL AND a.finished_at IS NULL AND (a.claim_until IS NULL OR a.claim_until<=?) AND i.status='open' AND (i.expires_at IS NULL OR i.expires_at>?) AND (i.show_at IS NULL OR i.show_at<=?) ORDER BY a.generation LIMIT 1) RETURNING generation,workspace_id,claim_token AS token")
            .bind(&token).bind(until).bind(&now).bind(&now).bind(&now).fetch_optional(pool).await?;
        Ok(claim)
    }

    /// Recheck immediately before the external call. OS display remains best effort.
    pub async fn notification_is_current(
        pool: &SqlitePool,
        claim: &InputNotificationClaim,
    ) -> Result<bool> {
        let now = utc_string(Utc::now());
        let live: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM workspace_input_availability a JOIN workspace_inputs i ON i.id=a.input_id AND i.workspace_id=a.workspace_id JOIN workspaces w ON w.id=i.workspace_id WHERE a.generation=? AND a.claim_token=? AND a.claim_until>? AND a.finished_at IS NULL AND a.available_event_id IS NOT NULL AND a.generation=i.availability_generation AND i.status='open' AND (i.expires_at IS NULL OR i.expires_at>?) AND (i.show_at IS NULL OR i.show_at<=?)")
            .bind(&claim.generation).bind(&claim.token).bind(&now).bind(&now).bind(&now).fetch_optional(pool).await?;
        Ok(live.is_some())
    }

    pub async fn finish_notification(
        pool: &SqlitePool,
        claim: &InputNotificationClaim,
    ) -> Result<bool> {
        let now = utc_string(Utc::now());
        Ok(sqlx::query("UPDATE workspace_input_availability SET finished_at=?,claim_token=NULL,claim_until=NULL WHERE generation=? AND claim_token=? AND claim_until>? AND finished_at IS NULL")
            .bind(&now).bind(&claim.generation).bind(&claim.token).bind(&now).execute(pool).await?.rows_affected()==1)
    }
}

fn receipt(event: InputEvent, status: String) -> InputReceipt {
    InputReceipt {
        input_id: event.input_id.clone(),
        version: event.version,
        sequence: event.sequence,
        status,
        owner_url: format!(
            "/workspaces/{}#input={}",
            event.workspace_id, event.input_id
        ),
        event,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_presence_preserves_legacy_hashes_and_null() {
        let legacy =
            json!({"external_key":"k","request_id":"r","expected_sequence":0,"content":content()});
        let parsed: CreateInput = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), legacy);
        for value in [Value::Null, json!("2026-11-11T09:00:00+01:00")] {
            let mut body = legacy.clone();
            body["expires_at"] = value;
            let parsed: CreateInput = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), body);
        }
    }

    fn relative_expiry_request(seconds: Value) -> Value {
        json!({
            "external_key": "relative", "request_id": "relative", "expected_sequence": 0,
            "content": content(), "expires_in": seconds,
        })
    }

    async fn write_expiring_input(
        pool: &SqlitePool,
        workspace: Uuid,
        body: Value,
    ) -> Result<InputReceipt> {
        WorkspaceInput::write(
            pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(serde_json::from_value(body)?),
        )
        .await
    }

    #[tokio::test]
    async fn relative_expiry_retries_keep_the_first_deadline() {
        let (pool, workspace) = setup().await;
        let body = relative_expiry_request(json!(7200));
        let first = write_expiring_input(&pool, workspace, body.clone())
            .await
            .unwrap();
        let retry = write_expiring_input(&pool, workspace, body).await.unwrap();
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(retry).unwrap()
        );
        let row = WorkspaceInput::get(&pool, workspace, &first.input_id)
            .await
            .unwrap();
        let deadline = row.expires_at.unwrap();
        assert_eq!(first.event.payload["expires_at"], deadline);
        assert_eq!(row.created_at, first.event.created_at);
        assert_eq!(
            DateTime::parse_from_rfc3339(&deadline).unwrap()
                - DateTime::parse_from_rfc3339(&row.created_at).unwrap(),
            chrono::TimeDelta::hours(2)
        );
        assert!(matches!(
            write_expiring_input(&pool, workspace, relative_expiry_request(json!(7201))).await,
            Err(InputError::Code("IDEMPOTENCY_CONFLICT"))
        ));
    }

    #[tokio::test]
    async fn relative_expiry_rejects_invalid_seconds_and_absolute_conflicts() {
        let (pool, workspace) = setup().await;
        for seconds in [Value::Null, json!(1.5), json!("60"), json!(u64::MAX)] {
            assert!(matches!(
                write_expiring_input(&pool, workspace, relative_expiry_request(seconds)).await,
                Err(InputError::Json(_))
            ));
        }
        for seconds in [0, -1, i64::MAX, 1_000_000_000_000] {
            assert!(matches!(
                write_expiring_input(&pool, workspace, relative_expiry_request(json!(seconds)))
                    .await,
                Err(InputError::Code("SCHEMA_INVALID"))
            ));
        }
        for absolute in [Value::Null, json!("2099-01-01T00:00:00Z")] {
            let mut body = relative_expiry_request(json!(60));
            body["expires_at"] = absolute;
            assert!(matches!(
                write_expiring_input(&pool, workspace, body).await,
                Err(InputError::Code("SCHEMA_INVALID"))
            ));
        }
        let page = WorkspaceInput::list(&pool, workspace, None, "", 10)
            .await
            .unwrap();
        assert!(page.inputs.is_empty());
    }

    #[tokio::test]
    async fn relative_expiry_keeps_due_inputs_in_done_and_counts_only_available_pending() {
        let (pool, workspace) = setup().await;
        let expired = write_expiring_input(&pool, workspace, relative_expiry_request(json!(7200)))
            .await
            .unwrap();
        let mut body = relative_expiry_request(json!(7200));
        body["external_key"] = json!("live");
        body["request_id"] = json!("live");
        let live = write_expiring_input(&pool, workspace, body.clone())
            .await
            .unwrap();
        body["external_key"] = json!("scheduled");
        body["request_id"] = json!("scheduled");
        body["show_at"] = json!("2099-01-01T00:00:00Z");
        write_expiring_input(&pool, workspace, body).await.unwrap();

        sqlx::query(
            "UPDATE workspace_inputs SET expires_at='2000-01-01T00:00:00.000000000Z' WHERE id=?",
        )
        .bind(&expired.input_id)
        .execute(&pool)
        .await
        .unwrap();
        let pending = WorkspaceInput::list(&pool, workspace, Some("open"), "", 10)
            .await
            .unwrap();
        assert_eq!(pending.pending_count, 1);
        assert_eq!(pending.inputs.len(), 1);
        assert_eq!(pending.inputs[0].input.id, live.input_id);
        let done = WorkspaceInput::list(
            &pool,
            workspace,
            Some("answered,closed,cancelled,expired"),
            "",
            10,
        )
        .await
        .unwrap();
        assert_eq!(done.pending_count, 1);
        assert_eq!(done.inputs.len(), 1);
        assert_eq!(done.inputs[0].input.id, expired.input_id);
        assert_eq!(done.inputs[0].input.status, "expired");
        let detail = WorkspaceInput::detail(&pool, workspace, &expired.input_id, None, true)
            .await
            .unwrap();
        assert_eq!(detail.version.html, Some(content().html));
    }

    #[tokio::test]
    async fn expiry_rejects_late_writes_and_preserves_exact_retry_and_history() {
        let (pool, workspace) = setup().await;
        let original = seed(&pool, workspace).await;
        sqlx::query("UPDATE workspace_inputs SET expires_at='2000-01-01T00:00:00.000000000Z'")
            .execute(&pool)
            .await
            .unwrap();
        let retry = seed(&pool, workspace).await;
        assert_eq!(
            serde_json::to_value(&original).unwrap(),
            serde_json::to_value(retry).unwrap()
        );
        assert!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(&original.input_id),
                InputActorKind::OwnerUi,
                "owner",
                answer(1, 1)
            )
            .await
            .is_err()
        );
        let detail = WorkspaceInput::detail(&pool, workspace, &original.input_id, None, true)
            .await
            .unwrap();
        assert_eq!(detail.input.status, "expired");
        assert_eq!(detail.input.current_version, 1);
        assert_eq!(detail.input.sequence, 2);
        assert_eq!(
            detail.version.html.as_deref(),
            Some(content().html.as_str())
        );
        assert!(detail.answers.is_empty());
        for write in [
            publish(2),
            status(2, "closed"),
            InputWrite::Undo(InputStatusWrite {
                request_id: "undo".into(),
                expected_sequence: 2,
                status: "open".into(),
                reason: None,
            }),
        ] {
            assert!(
                WorkspaceInput::write(
                    &pool,
                    workspace,
                    Some(&original.input_id),
                    InputActorKind::AgentMcp,
                    "requester",
                    write
                )
                .await
                .is_err()
            );
        }
        let events = WorkspaceInput::events(&pool, workspace, Some(&original.input_id), 0, 100)
            .await
            .unwrap()
            .events;
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].actor_kind, "system");
        assert_eq!(events[1].event_type, "expired");
        assert_eq!(
            events[1].payload["expires_at"],
            "2000-01-01T00:00:00.000000000Z"
        );
        assert!(
            WorkspaceInput::verify(&pool, workspace, &original.input_id)
                .await
                .unwrap()
                .valid
        );
        assert!(
            WorkspaceInput::list(&pool, workspace, Some("open"), "", 1)
                .await
                .unwrap()
                .inputs
                .is_empty()
        );
        assert_eq!(
            WorkspaceInput::list(&pool, workspace, Some("expired"), "", 1)
                .await
                .unwrap()
                .inputs
                .len(),
            1
        );
        assert!(
            WorkspaceInput::claim_notification(&pool)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn expiry_migration_preserves_family_foreign_keys_history_and_cursor_high_water() {
        for retain_rows in [true, false] {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await
                .unwrap();
            sqlx::raw_sql("PRAGMA foreign_keys=ON; CREATE TABLE workspaces(id BLOB PRIMARY KEY); INSERT INTO workspaces VALUES (X'01');").execute(&pool).await.unwrap();
            for migration in [
                include_str!("../../migrations/20261027090000_workspace_inputs.sql"),
                include_str!("../../migrations/20261028120000_workspace_input_priority.sql"),
                include_str!("../../migrations/20261030120000_workspace_input_schedule.sql"),
                include_str!("../../migrations/20261122090000_workspace_input_follow_up.sql"),
            ] {
                sqlx::raw_sql(migration).execute(&pool).await.unwrap();
            }
            if retain_rows {
                sqlx::raw_sql("INSERT INTO workspace_inputs VALUES ('legacy',X'01','key','agent',1,'open',2,'old','old','P2',NULL,'event'); INSERT INTO workspace_input_versions VALUES (X'01','legacy',1,'title','html','{}','content-hash'); INSERT INTO workspace_input_events VALUES (7,'event',X'01','legacy',1,'agent_mcp','agent','created',1,'{}','request','request-hash','old','','hash'); INSERT INTO workspace_input_events VALUES (8,'follow-up',X'01','legacy',2,'owner_ui','owner','follow_up_posted',1,'{}','reply','reply-hash','old','hash','follow-up-hash'); INSERT INTO workspace_input_availability VALUES ('event',X'01','legacy','event','token','until','finished');").execute(&pool).await.unwrap();
            }
            sqlx::raw_sql("DELETE FROM sqlite_sequence WHERE name='workspace_input_events'; INSERT INTO sqlite_sequence(name,seq) VALUES ('workspace_input_events',77);").execute(&pool).await.unwrap();
            let tables = [
                "workspace_inputs",
                "workspace_input_versions",
                "workspace_input_events",
                "workspace_input_availability",
            ];
            let mut before = Vec::new();
            for table in tables {
                let (rows,): (String,) = sqlx::query_as(&format!("SELECT json_group_array(json_object({})) FROM {table}", match table {
                    "workspace_inputs" => "'id',id,'status',status,'sequence',sequence,'priority',priority,'show_at',show_at,'generation',availability_generation",
                    "workspace_input_versions" => "'input_id',input_id,'version',version,'title',title,'html',html,'contract',contract,'hash',content_hash",
                    "workspace_input_events" => "'cursor',cursor,'id',id,'payload',payload,'request_hash',request_hash,'hash',hash,'prev_hash',prev_hash",
                    _ => "'generation',generation,'available',available_event_id,'token',claim_token,'until',claim_until,'finished',finished_at",
                })).fetch_one(&pool).await.unwrap();
                before.push(rows);
            }
            let objects: Vec<(String,)> = sqlx::query_as("SELECT name FROM sqlite_master WHERE (name LIKE 'workspace_input%') AND type IN ('index','trigger') ORDER BY name").fetch_all(&pool).await.unwrap();
            let mut tx = pool.begin().await.unwrap();
            sqlx::raw_sql(include_str!(
                "../../migrations/20261122090001_workspace_input_expiry.sql"
            ))
            .execute(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
            for (table, before) in tables.into_iter().zip(before) {
                let (rows,): (String,) = sqlx::query_as(&format!("SELECT json_group_array(json_object({})) FROM {table}", match table {
                    "workspace_inputs" => "'id',id,'status',status,'sequence',sequence,'priority',priority,'show_at',show_at,'generation',availability_generation",
                    "workspace_input_versions" => "'input_id',input_id,'version',version,'title',title,'html',html,'contract',contract,'hash',content_hash",
                    "workspace_input_events" => "'cursor',cursor,'id',id,'payload',payload,'request_hash',request_hash,'hash',hash,'prev_hash',prev_hash",
                    _ => "'generation',generation,'available',available_event_id,'token',claim_token,'until',claim_until,'finished',finished_at",
                })).fetch_one(&pool).await.unwrap();
                assert_eq!(before, rows, "{table}");
            }
            let after: Vec<(String,)> = sqlx::query_as("SELECT name FROM sqlite_master WHERE (name LIKE 'workspace_input%') AND type IN ('index','trigger') ORDER BY name").fetch_all(&pool).await.unwrap();
            assert!(objects.iter().all(|object| after.contains(object)));
            assert!(
                sqlx::query("PRAGMA foreign_key_check")
                    .fetch_all(&pool)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let (high_water,): (i64,) = sqlx::query_as(
                "SELECT max(seq) FROM sqlite_sequence WHERE name='workspace_input_events'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(high_water, 77);
            let (deadlines,): (i64,) = sqlx::query_as(
                "SELECT count(*) FROM workspace_inputs WHERE expires_at IS NOT NULL",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(deadlines, 0);
            if retain_rows {
                for query in [
                    "DELETE FROM workspace_input_events",
                    "UPDATE workspace_input_events SET hash='bad'",
                    "DELETE FROM workspace_input_versions",
                    "UPDATE workspace_input_versions SET html='bad'",
                    "UPDATE workspace_inputs SET status='bad'",
                    "UPDATE workspace_inputs SET priority='P9'",
                    "UPDATE workspace_inputs SET id='other'",
                ] {
                    assert!(sqlx::query(query).execute(&pool).await.is_err(), "{query}");
                }
                sqlx::query("UPDATE workspace_inputs SET status='expired'")
                    .execute(&pool)
                    .await
                    .unwrap();
                let inserted = sqlx::query("INSERT INTO workspace_input_events(id,workspace_id,input_id,sequence,actor_kind,actor,event_type,version,payload,request_id,request_hash,created_at,prev_hash,hash) VALUES ('expiry',X'01','legacy',3,'system','input_expiry','expired',1,'{}','expiry','rh','now','follow-up-hash','h2')").execute(&pool).await.unwrap();
                assert_eq!(inserted.last_insert_rowid(), 78);
            }
        }
    }

    #[tokio::test]
    async fn expiry_migration_accepts_follow_up_and_expiry_events() {
        let (pool, workspace) = setup().await;
        let id = seed(&pool, workspace).await.input_id;
        let reply = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&id),
            InputActorKind::OwnerUi,
            "owner",
            follow_up(1, "Keep this open"),
        )
        .await
        .unwrap();
        assert_eq!(reply.event.event_type, "follow_up_posted");
        sqlx::query("UPDATE workspace_inputs SET expires_at=? WHERE id=?")
            .bind("2000-01-01T00:00:00.000000000Z")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        let events = WorkspaceInput::events(&pool, workspace, Some(&id), reply.event.cursor, 10)
            .await
            .unwrap();
        assert_eq!(events.events.len(), 1);
        assert_eq!(events.events[0].event_type, "expired");
        assert_eq!(events.events[0].prev_hash, reply.event.hash);
    }

    #[tokio::test]
    async fn expiry_boundary_and_terminal_states_keep_versions_and_answers() {
        let (pool, workspace) = setup().await;
        let open = seed(&pool, workspace).await;
        let no_answer = InputWrite::Answer(AnswerInput {
            request_id: "wait".into(),
            expected_sequence: 1,
            version: 1,
            answer: InputAnswer::default(),
            disposition: None,
        });
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&open.input_id),
            InputActorKind::OwnerUi,
            "owner",
            no_answer,
        )
        .await
        .unwrap();
        let deadline = "2099-01-01T00:00:00.000000000Z";
        sqlx::query("UPDATE workspace_inputs SET expires_at=?")
            .bind(deadline)
            .execute(&pool)
            .await
            .unwrap();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        assert_eq!(
            expire_on(
                &mut tx,
                Some(workspace),
                None,
                deadline,
                Some("2098-12-31T23:59:59.999999999Z"),
            )
            .await
            .unwrap(),
            0
        );
        let recorded_at = "2099-01-01T00:00:00.000000001Z";
        assert_eq!(
            expire_on(&mut tx, Some(workspace), None, recorded_at, Some(deadline))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            expire_on(&mut tx, Some(workspace), None, deadline, None)
                .await
                .unwrap(),
            0
        );
        tx.commit().await.unwrap();
        let detail = WorkspaceInput::detail(&pool, workspace, &open.input_id, None, true)
            .await
            .unwrap();
        assert_eq!(detail.input.sequence, 3);
        assert_eq!(detail.input.current_version, 1);
        assert_eq!(detail.input.updated_at, recorded_at);
        assert_eq!(detail.answers.len(), 1);
        for terminal in ["answered", "closed", "cancelled"] {
            let mut request = match create() {
                InputWrite::Create(r) => r,
                _ => unreachable!(),
            };
            request.external_key = terminal.into();
            request.request_id = terminal.into();
            let created = WorkspaceInput::write(
                &pool,
                workspace,
                None,
                InputActorKind::AgentMcp,
                "requester",
                InputWrite::Create(request),
            )
            .await
            .unwrap();
            let (actor_kind, actor, write) = match terminal {
                "answered" => (InputActorKind::OwnerUi, "owner", answer(1, 1)),
                "closed" => (InputActorKind::OwnerUi, "owner", status(1, "closed")),
                _ => (
                    InputActorKind::AgentMcp,
                    "requester",
                    status(1, "cancelled"),
                ),
            };
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(&created.input_id),
                actor_kind,
                actor,
                write,
            )
            .await
            .unwrap();
            sqlx::query("UPDATE workspace_inputs SET expires_at='2000-01-01T00:00:00.000000000Z' WHERE id=?").bind(&created.input_id).execute(&pool).await.unwrap();
            let detail = WorkspaceInput::detail(&pool, workspace, &created.input_id, None, true)
                .await
                .unwrap();
            assert_eq!(detail.input.status, terminal);
            assert_eq!(detail.input.sequence, 2);
            if terminal == "closed" {
                let undo = InputWrite::Undo(InputStatusWrite {
                    request_id: "undo-closed".into(),
                    expected_sequence: 2,
                    status: "open".into(),
                    reason: None,
                });
                assert!(
                    WorkspaceInput::write(
                        &pool,
                        workspace,
                        Some(&created.input_id),
                        InputActorKind::OwnerUi,
                        "owner",
                        undo
                    )
                    .await
                    .is_err()
                );
            }
            assert!(
                WorkspaceInput::verify(&pool, workspace, &created.input_id)
                    .await
                    .unwrap()
                    .valid
            );
        }
    }

    #[tokio::test]
    async fn expiry_create_publish_normalize_preserve_clear_replace_and_suppress_notifications() {
        let (pool, workspace) = setup().await;
        let mut request = match create() {
            InputWrite::Create(r) => r,
            _ => unreachable!(),
        };
        request.expires_at = Some(Some("2099-01-01T01:00:00+01:00".into()));
        let created = WorkspaceInput::write(
            &pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(request),
        )
        .await
        .unwrap();
        let id = &created.input_id;
        assert_eq!(
            WorkspaceInput::get(&pool, workspace, id)
                .await
                .unwrap()
                .expires_at
                .as_deref(),
            Some("2099-01-01T00:00:00.000000000Z")
        );
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::AgentMcp,
            "requester",
            publish(1),
        )
        .await
        .unwrap();
        assert_eq!(
            WorkspaceInput::get(&pool, workspace, id)
                .await
                .unwrap()
                .expires_at
                .as_deref(),
            Some("2099-01-01T00:00:00.000000000Z")
        );
        let mut request = match publish(2) {
            InputWrite::Publish(r) => r,
            _ => unreachable!(),
        };
        request.expires_at = Some(None);
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Publish(request),
        )
        .await
        .unwrap();
        assert!(
            WorkspaceInput::get(&pool, workspace, id)
                .await
                .unwrap()
                .expires_at
                .is_none()
        );
        let claim = WorkspaceInput::claim_notification(&pool)
            .await
            .unwrap()
            .unwrap();
        let mut request = match publish(3) {
            InputWrite::Publish(r) => r,
            _ => unreachable!(),
        };
        request.expires_at = Some(Some("2000-01-01T01:00:00+01:00".into()));
        let receipt = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Publish(request.clone()),
        )
        .await
        .unwrap();
        assert_eq!(receipt.status, "expired");
        let retry = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Publish(request),
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(receipt).unwrap(),
            serde_json::to_value(retry).unwrap()
        );
        assert!(
            !WorkspaceInput::notification_is_current(&pool, &claim)
                .await
                .unwrap()
        );
        assert_eq!(
            WorkspaceInput::get(&pool, workspace, id)
                .await
                .unwrap()
                .sequence,
            5
        );
        assert!(
            WorkspaceInput::verify(&pool, workspace, id)
                .await
                .unwrap()
                .valid
        );
        for (index, value) in [
            None,
            Some("2000-01-01T00:00:00Z"),
            Some("invalid"),
            Some("2026-11-11T00:00:00"),
            Some("2026-11-11T00:00:60Z"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut request = match create() {
                InputWrite::Create(r) => r,
                _ => unreachable!(),
            };
            request.external_key = format!("expiry-{index}");
            request.request_id = request.external_key.clone();
            request.expires_at = Some(value.map(str::to_string));
            let result = WorkspaceInput::write(
                &pool,
                workspace,
                None,
                InputActorKind::AgentMcp,
                "requester",
                InputWrite::Create(request),
            )
            .await;
            if index < 2 {
                assert_eq!(
                    result.unwrap().status,
                    if index == 1 { "expired" } else { "open" }
                );
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[tokio::test]
    async fn expiry_reconciles_before_pagination_worker_release_and_final_notification_check() {
        let (pool, workspace) = setup().await;
        for index in 0..4 {
            let mut request = match create() {
                InputWrite::Create(r) => r,
                _ => unreachable!(),
            };
            request.external_key = format!("row-{index}");
            request.request_id = request.external_key.clone();
            let created = WorkspaceInput::write(
                &pool,
                workspace,
                None,
                InputActorKind::AgentMcp,
                "requester",
                InputWrite::Create(request),
            )
            .await
            .unwrap();
            if index < 2 {
                sqlx::query("UPDATE workspace_inputs SET expires_at='2000-01-01T00:00:00.000000000Z' WHERE id=?").bind(&created.input_id).execute(&pool).await.unwrap();
            }
        }
        let page = WorkspaceInput::list(&pool, workspace, Some("open"), "", 1)
            .await
            .unwrap();
        assert_eq!(page.pending_count, 2);
        assert_eq!(page.inputs.len(), 1);
        let page = WorkspaceInput::list(
            &pool,
            workspace,
            Some("open"),
            page.next_cursor.as_deref().unwrap(),
            1,
        )
        .await
        .unwrap();
        assert_eq!(page.pending_count, 2);
        assert!(page.next_cursor.is_none());
        let claim = WorkspaceInput::claim_notification(&pool)
            .await
            .unwrap()
            .unwrap();
        sqlx::query("UPDATE workspace_inputs SET expires_at='2000-01-01T00:00:00.000000000Z' WHERE status='open'").execute(&pool).await.unwrap();
        assert!(
            !WorkspaceInput::notification_is_current(&pool, &claim)
                .await
                .unwrap()
        );
        assert_eq!(WorkspaceInput::release_due(&pool).await.unwrap(), 0);
        assert!(
            WorkspaceInput::claim_notification(&pool)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            WorkspaceInput::list(&pool, workspace, Some("expired"), "", 100)
                .await
                .unwrap()
                .inputs
                .len(),
            4
        );
    }

    #[test]
    fn accepts_embedded_images_and_workspace_raster_paths() {
        let workspace = Uuid::from_u128(1);
        let root = format!("/api/workspaces/{workspace}/files/preview");
        let mut content = content();
        for html in [
            r#"<img src="data:image/png;base64,iVBORw0KGgo=">"#.into(),
            r#"<img src="data:image/png;base64,iVBO&#10;Rw0KGgo=">"#.into(),
            r#"<img src=".bettercoding-uploads/a/b.png">"#.into(),
            format!(r#"<img src="{root}/x.png">"#),
            format!(r#"<img src="https://host{root}/x.png">"#),
            format!(r#"<img src="https://host{root}/a/%2e%2e/b.png">"#),
            format!(r#"<img src="https://host{root}/x.png?">"#),
            format!(r#"<img src="https://host{root}/x.png#">"#),
            format!(r#"<img src="/api/host/relay/workspaces/{workspace}/files/preview/a%20b.JPEG">"#),
            r#"<svg><image xlink:href="blob:example"/></svg>"#.into(),
            r#"<svg><image href="data:image/png;base64,iVBORw0KGgo=" xlink:href="chart.png"/></svg>"#.into(),
        ] {
            content.html = html;
            assert!(content.validate(workspace).is_ok(), "{}", content.html);
        }
    }

    #[test]
    fn rejects_image_sources_the_frame_cannot_load() {
        let workspace = Uuid::from_u128(1);
        let root = format!("/api/workspaces/{workspace}/files/preview");
        let mut content = content();
        for html in [
            format!(
                r#"<img src="/api/workspaces/{}/files/preview/x.png">"#,
                Uuid::from_u128(2)
            ),
            r#"<img src="https://example.com/x.png">"#.into(),
            r#"<img src=".bettercoding-uploads/a/../b.png">"#.into(),
            r#"<IMG SRC="DATA:IMAGE/PNG;base64,iVBORw0KGgo=">"#.into(),
            r#"<img src="blob:example">"#.into(),
            r#"<img src="data:image/svg+xml;base64,PHN2Zy8+">"#.into(),
            r#"<img src="data:image/jpg;base64,iVBORw0KGgo=">"#.into(),
            r#"<img src="data:image/png;base64,">"#.into(),
            r#"<img src="data:image/png;base64,iVBO%20Rw0KGgo=">"#.into(),
            format!(r#"<img src="{root}/a%2fb.png">"#),
            format!(r#"<img src="{root}/a%25b.png">"#),
            format!(r#"<img src="{root}/a%00b.png">"#),
            format!(r#"<img src="{root}//b.png">"#),
            format!(r#"<img src="{root}/x.svg">"#),
            format!(r#"<img src="https://user@host{root}/x.png">"#),
            format!(r#"<img src="https://host{root}/x.png?size=1">"#),
            format!(r#"<img src="https://host{root}/x.png#fragment">"#),
            r#"<svg><image href="x.png"/></svg>"#.into(),
            r#"<svg><image xlink:href=".bettercoding-uploads/x.png"/></svg>"#.into(),
            r#"<img src="">"#.into(),
        ] {
            content.html = html;
            assert!(
                matches!(
                    content.validate(workspace),
                    Err(InputError::Code("IMAGE_SOURCE_INVALID"))
                ),
                "{}",
                content.html
            );
        }
    }

    #[test]
    fn ignores_image_markup_in_text_and_ignores_srcset() {
        let mut content = content();
        content.html = r#"
            <script>const html = '<img src="x.png">';</script>
            <style>/* <img src="x.png"> */</style>
            <!-- <img src="x.png"> -->
            <p>&lt;img src="x.png"&gt;</p>
            <textarea><img src="x.png"></textarea>
            <img srcset="https://example.com/x.png 1x">
        "#
        .into();
        assert!(content.validate(Uuid::from_u128(1)).is_ok());
    }

    #[tokio::test]
    async fn publishing_an_input_rejects_invalid_image_sources() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let InputWrite::Publish(mut request) = publish(created.sequence) else {
            unreachable!()
        };
        request.content.html = r#"<img src="https://example.com/x.png">"#.into();
        let result = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Publish(request),
        )
        .await;
        assert!(matches!(
            result,
            Err(InputError::Code("IMAGE_SOURCE_INVALID"))
        ));
    }

    #[test]
    fn schedule_presence_and_timestamp_contract() {
        let legacy =
            json!({"external_key":"k","request_id":"r","expected_sequence":0,"content":content()});
        let request: CreateInput = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), legacy);
        let mut explicit = legacy;
        explicit["show_at"] = Value::Null;
        let request: CreateInput = serde_json::from_value(explicit.clone()).unwrap();
        assert_eq!(request.show_at, Some(None));
        assert_eq!(serde_json::to_value(request).unwrap(), explicit);
        assert_eq!(
            normalize_show_at(Some("2026-11-02T09:00:00+01:00"))
                .unwrap()
                .as_deref(),
            Some("2026-11-02T08:00:00.000000000Z")
        );
        for value in [
            "2026-11-02T08:00:00",
            "invalid",
            "2026-02-30T08:00:00Z",
            "2026-11-02T08:00:60Z",
            "9999-12-31T23:59:59-01:00",
        ] {
            assert!(normalize_show_at(Some(value)).is_err(), "{value}");
        }
        assert!(
            serde_json::from_value::<SnoozeInput>(json!({"request_id":"s","expected_sequence":1}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<SnoozeInput>(
                json!({"request_id":"s","expected_sequence":1,"show_at":null})
            )
            .is_ok()
        );
    }

    #[tokio::test]
    async fn scheduled_visibility_snooze_and_exact_retry() {
        let (pool, workspace) = setup().await;
        let mut request = match create() {
            InputWrite::Create(r) => r,
            _ => unreachable!(),
        };
        request.show_at = Some(Some("2099-11-02T09:00:00+01:00".into()));
        let created = WorkspaceInput::write(
            &pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(request.clone()),
        )
        .await
        .unwrap();
        let retry = WorkspaceInput::write(
            &pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(request),
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(&created).unwrap(),
            serde_json::to_value(retry).unwrap()
        );
        let detail = WorkspaceInput::detail(&pool, workspace, &created.input_id, None, true)
            .await
            .unwrap();
        assert_eq!(
            detail.input.show_at.as_deref(),
            Some("2099-11-02T08:00:00.000000000Z")
        );
        for status in [None, Some("open"), Some("open,answered")] {
            let page = WorkspaceInput::list(&pool, workspace, status, "", 1)
                .await
                .unwrap();
            assert!(page.inputs.is_empty());
            assert_eq!(page.pending_count, 0);
        }
        // An omitted publish field preserves the schedule and its delivery generation.
        let published = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::AgentMcp,
            "requester",
            publish(1),
        )
        .await
        .unwrap();
        assert_eq!(
            WorkspaceInput::get(&pool, workspace, &created.input_id)
                .await
                .unwrap()
                .show_at,
            detail.input.show_at
        );
        let published_hash =
            WorkspaceInput::detail(&pool, workspace, &created.input_id, None, true)
                .await
                .unwrap()
                .version
                .content_hash;
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(&created.input_id),
                InputActorKind::OwnerUi,
                "owner",
                InputWrite::Snooze(SnoozeInput {
                    request_id: "stale".into(),
                    expected_sequence: 1,
                    show_at: None
                })
            )
            .await,
            Err(InputError::Sequence(2))
        ));
        let snooze = || {
            InputWrite::Snooze(SnoozeInput {
                request_id: "snooze".into(),
                expected_sequence: published.sequence,
                show_at: None,
            })
        };
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(&created.input_id),
                InputActorKind::AgentMcp,
                "requester",
                snooze()
            )
            .await,
            Err(InputError::Code("FORBIDDEN"))
        ));
        let shown = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::OwnerUi,
            "owner",
            snooze(),
        )
        .await
        .unwrap();
        assert_eq!(shown.version, published.version);
        assert_eq!(shown.event.actor_kind, "owner_ui");
        assert_eq!(shown.event.event_type, "snoozed");
        assert!(shown.event.payload.get("answer").is_none());
        assert_eq!(
            WorkspaceInput::list(&pool, workspace, None, "", 1)
                .await
                .unwrap()
                .pending_count,
            1
        );
        assert_eq!(
            WorkspaceInput::detail(&pool, workspace, &created.input_id, None, true)
                .await
                .unwrap()
                .version
                .content_hash,
            published_hash
        );
        let claim = WorkspaceInput::claim_notification(&pool)
            .await
            .unwrap()
            .unwrap();
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::OwnerUi,
            "owner",
            answer(shown.sequence, shown.version),
        )
        .await
        .unwrap();
        assert!(
            !WorkspaceInput::notification_is_current(&pool, &claim)
                .await
                .unwrap()
        );
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(&created.input_id),
                InputActorKind::OwnerUi,
                "owner",
                InputWrite::Snooze(SnoozeInput {
                    request_id: "answered-snooze".into(),
                    expected_sequence: shown.sequence + 1,
                    show_at: None
                })
            )
            .await,
            Err(InputError::Code("INVALID_TRANSITION"))
        ));
        let retry = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::OwnerUi,
            "owner",
            snooze(),
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(shown).unwrap(),
            serde_json::to_value(retry).unwrap()
        );
        assert!(
            WorkspaceInput::verify(&pool, workspace, &created.input_id)
                .await
                .unwrap()
                .valid
        );
    }

    #[tokio::test]
    async fn future_no_answer_preserves_due_notification() {
        let (pool, workspace) = setup().await;
        let mut request = match create() {
            InputWrite::Create(r) => r,
            _ => unreachable!(),
        };
        request.show_at = Some(Some("2099-01-01T00:00:00Z".into()));
        let created = WorkspaceInput::write(
            &pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(request),
        )
        .await
        .unwrap();
        let receipt = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::OwnerUi,
            "owner",
            InputWrite::Answer(AnswerInput {
                request_id: "no-answer".into(),
                expected_sequence: 1,
                version: 1,
                answer: InputAnswer::default(),
                disposition: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(receipt.status, "open");
        assert_eq!(WorkspaceInput::release_due(&pool).await.unwrap(), 0);
        sqlx::query("UPDATE workspace_inputs SET show_at='2000-01-01T00:00:00.000000000Z'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(WorkspaceInput::release_due(&pool).await.unwrap(), 1);
        assert!(
            WorkspaceInput::claim_notification(&pool)
                .await
                .unwrap()
                .is_some()
        );
        let detail = WorkspaceInput::detail(&pool, workspace, &created.input_id, None, false)
            .await
            .unwrap();
        assert_eq!(detail.input.current_version, 1);
        assert_eq!(detail.answers.len(), 1);
        assert_eq!(detail.answers[0].payload["no_answer_yet"], true);
        assert!(
            WorkspaceInput::verify(&pool, workspace, &created.input_id)
                .await
                .unwrap()
                .valid
        );
    }

    #[tokio::test]
    async fn concurrent_snooze_lists_keep_rows_and_count_in_one_snapshot() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let mut sequence = 1;
        for n in 0..20 {
            let show_at = (n % 2 == 0).then(|| "2099-01-01T00:00:00Z".into());
            let (page, receipt) = tokio::join!(
                WorkspaceInput::list(&pool, workspace, None, "", 1),
                WorkspaceInput::write(
                    &pool,
                    workspace,
                    Some(&created.input_id),
                    InputActorKind::OwnerUi,
                    "owner",
                    InputWrite::Snooze(SnoozeInput {
                        request_id: format!("snooze-{n}"),
                        expected_sequence: sequence,
                        show_at,
                    })
                )
            );
            let page = page.unwrap();
            sequence = receipt.unwrap().sequence;
            assert_eq!(page.inputs.len() as i64, page.pending_count);
            assert!(
                page.inputs
                    .iter()
                    .all(|detail| detail.input.show_at.is_none())
            );
        }
    }

    #[tokio::test]
    async fn publish_null_legacy_hash_and_invalid_schedule_are_atomic() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let legacy = json!({"request_id":"publish-legacy","expected_sequence":1,"content":content(),"request_answer":false});
        let published = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Publish(serde_json::from_value(legacy.clone()).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(
            published.event.request_hash,
            digest(&canonical(
                &json!({"input_id":created.input_id,"actor_kind":"agent_mcp","actor":"requester","write":{"operation":"publish","body":legacy}})
            ))
        );
        let mut request: PublishInput = serde_json::from_value(json!({"request_id":"scheduled","expected_sequence":2,"content":content(),"request_answer":false,"show_at":"2099-01-01T01:00:00+01:00"})).unwrap();
        let scheduled = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Publish(request.clone()),
        )
        .await
        .unwrap();
        request.show_at = Some(Some("2099-01-01T00:00:00Z".into()));
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(&created.input_id),
                InputActorKind::AgentMcp,
                "requester",
                InputWrite::Publish(request.clone())
            )
            .await,
            Err(InputError::Code("IDEMPOTENCY_CONFLICT"))
        ));
        request.request_id = "invalid".into();
        request.expected_sequence = scheduled.sequence;
        request.show_at = Some(Some("invalid".into()));
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(&created.input_id),
                InputActorKind::AgentMcp,
                "requester",
                InputWrite::Publish(request.clone())
            )
            .await,
            Err(InputError::Code("SCHEMA_INVALID"))
        ));
        assert_eq!(
            WorkspaceInput::get(&pool, workspace, &created.input_id)
                .await
                .unwrap()
                .sequence,
            scheduled.sequence
        );
        request.request_id = "clear".into();
        request.show_at = Some(None);
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Publish(request),
        )
        .await
        .unwrap();
        assert!(
            WorkspaceInput::get(&pool, workspace, &created.input_id)
                .await
                .unwrap()
                .show_at
                .is_none()
        );
    }

    #[tokio::test]
    async fn availability_release_claim_recovery_and_suppression() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let first = WorkspaceInput::claim_notification(&pool)
            .await
            .unwrap()
            .unwrap();
        assert!(
            WorkspaceInput::claim_notification(&pool)
                .await
                .unwrap()
                .is_none()
        );
        // A new worker sees durable expired work and receives a different claim token.
        sqlx::query(
            "UPDATE workspace_input_availability SET claim_until='2000-01-01T00:00:00.000000000Z'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let recovered = WorkspaceInput::claim_notification(&pool)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(first.token, recovered.token);
        assert!(
            !WorkspaceInput::finish_notification(&pool, &first)
                .await
                .unwrap()
        );
        assert!(
            WorkspaceInput::finish_notification(&pool, &recovered)
                .await
                .unwrap()
        );
        assert!(
            WorkspaceInput::claim_notification(&pool)
                .await
                .unwrap()
                .is_none()
        );
        let scheduled = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::OwnerUi,
            "owner",
            InputWrite::Snooze(SnoozeInput {
                request_id: "later".into(),
                expected_sequence: 1,
                show_at: Some("2099-01-01T00:00:00Z".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(WorkspaceInput::release_due(&pool).await.unwrap(), 0);
        // Advance only the retained in-memory fixture's schedule to simulate downtime.
        sqlx::query("UPDATE workspace_inputs SET show_at='2000-01-01T00:00:00.000000000Z'")
            .execute(&pool)
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            WorkspaceInput::release_due(&pool),
            WorkspaceInput::release_due(&pool)
        );
        assert_eq!(a.unwrap() + b.unwrap(), 1);
        let input = WorkspaceInput::get(&pool, workspace, &created.input_id)
            .await
            .unwrap();
        assert_eq!(input.sequence, scheduled.sequence + 1);
        assert_eq!(input.current_version, 1);
        let events = WorkspaceInput::events(&pool, workspace, Some(&created.input_id), 0, 100)
            .await
            .unwrap()
            .events;
        assert_eq!(events.last().unwrap().actor_kind, "system");
        assert_eq!(events.last().unwrap().event_type, "available");
        assert!(events.last().unwrap().payload.get("answer").is_none());
        let (a, b) = tokio::join!(
            WorkspaceInput::claim_notification(&pool),
            WorkspaceInput::claim_notification(&pool)
        );
        assert_eq!(
            usize::from(a.unwrap().is_some()) + usize::from(b.unwrap().is_some()),
            1
        );
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::AgentMcp,
            "requester",
            status(input.sequence, "closed"),
        )
        .await
        .unwrap();
        assert!(
            WorkspaceInput::claim_notification(&pool)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            WorkspaceInput::verify(&pool, workspace, &created.input_id)
                .await
                .unwrap()
                .valid
        );
    }

    #[tokio::test]
    async fn rescheduling_cancellation_and_workspace_loss_suppress_claims() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let old = WorkspaceInput::claim_notification(&pool)
            .await
            .unwrap()
            .unwrap();
        let rescheduled = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::OwnerUi,
            "owner",
            InputWrite::Snooze(SnoozeInput {
                request_id: "reschedule".into(),
                expected_sequence: 1,
                show_at: Some("2099-01-01T00:00:00Z".into()),
            }),
        )
        .await
        .unwrap();
        assert!(
            !WorkspaceInput::notification_is_current(&pool, &old)
                .await
                .unwrap()
        );
        assert!(
            WorkspaceInput::claim_notification(&pool)
                .await
                .unwrap()
                .is_none()
        );
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::AgentMcp,
            "requester",
            status(rescheduled.sequence, "cancelled"),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE workspace_inputs SET show_at=NULL")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(WorkspaceInput::release_due(&pool).await.unwrap(), 0);
        assert!(
            WorkspaceInput::claim_notification(&pool)
                .await
                .unwrap()
                .is_none()
        );
        let mut request = match create() {
            InputWrite::Create(r) => r,
            _ => unreachable!(),
        };
        request.external_key = "second".into();
        request.request_id = "second".into();
        let second = WorkspaceInput::write(
            &pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(request),
        )
        .await
        .unwrap();
        let claim = WorkspaceInput::claim_notification(&pool)
            .await
            .unwrap()
            .unwrap();
        sqlx::query("DELETE FROM workspaces WHERE id=?")
            .bind(workspace)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            !WorkspaceInput::notification_is_current(&pool, &claim)
                .await
                .unwrap()
        );
        assert!(
            WorkspaceInput::claim_notification(&pool)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(WorkspaceInput::release_due(&pool).await.unwrap(), 0);
        assert!(
            WorkspaceInput::verify(&pool, workspace, &second.input_id)
                .await
                .unwrap()
                .valid
        );
    }

    #[tokio::test]
    async fn migration_preserves_history_high_water_and_has_no_backlog() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql("PRAGMA foreign_keys=ON; CREATE TABLE workspaces(id BLOB PRIMARY KEY); INSERT INTO workspaces VALUES (X'01');").execute(&pool).await.unwrap();
        for migration in [
            include_str!("../../migrations/20261027090000_workspace_inputs.sql"),
            include_str!("../../migrations/20261028120000_workspace_input_priority.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        sqlx::raw_sql("INSERT INTO workspace_inputs VALUES ('legacy',X'01','key','agent',1,'open',1,'old','old','P2'); INSERT INTO workspace_input_events VALUES (7,'event',X'01','legacy',1,'agent_mcp','agent','created',1,'{}','request','request-hash','old','','hash'); UPDATE sqlite_sequence SET seq=77 WHERE name='workspace_input_events';").execute(&pool).await.unwrap();
        let before: (i64, String, String, String) =
            sqlx::query_as("SELECT cursor,payload,request_hash,hash FROM workspace_input_events")
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261030120000_workspace_input_schedule.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261122090000_workspace_input_follow_up.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let after: (i64, String, String, String) =
            sqlx::query_as("SELECT cursor,payload,request_hash,hash FROM workspace_input_events")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(before, after);
        let (high_water,): (i64,) =
            sqlx::query_as("SELECT seq FROM sqlite_sequence WHERE name='workspace_input_events'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(high_water, 77);
        let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM workspace_input_availability")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
        sqlx::raw_sql(include_str!(
            "../../migrations/20261122090001_workspace_input_expiry.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(WorkspaceInput::release_due(&pool).await.unwrap(), 0);
        assert!(
            WorkspaceInput::claim_notification(&pool)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn scheduling_preserves_answered_status_and_filters_before_pagination() {
        let (pool, workspace) = setup().await;
        for n in 0..4 {
            let mut request = match create() {
                InputWrite::Create(r) => r,
                _ => unreachable!(),
            };
            request.request_id = format!("create-{n}");
            request.external_key = request.request_id.clone();
            request.show_at = if n < 2 {
                Some(Some("2099-01-01T00:00:00Z".into()))
            } else {
                Some(Some("2000-01-01T00:00:00Z".into()))
            };
            WorkspaceInput::write(
                &pool,
                workspace,
                None,
                InputActorKind::AgentMcp,
                "requester",
                InputWrite::Create(request),
            )
            .await
            .unwrap();
        }
        let first = WorkspaceInput::list(&pool, workspace, None, "", 1)
            .await
            .unwrap();
        assert_eq!(first.inputs.len(), 1);
        assert_eq!(first.pending_count, 2);
        let second = WorkspaceInput::list(
            &pool,
            workspace,
            None,
            first.next_cursor.as_deref().unwrap(),
            1,
        )
        .await
        .unwrap();
        assert_eq!(second.inputs.len(), 1);
        assert!(second.next_cursor.is_none());
        let id = &first.inputs[0].input.id;
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            answer(1, 1),
        )
        .await
        .unwrap();
        let mut request = match publish(2) {
            InputWrite::Publish(r) => r,
            _ => unreachable!(),
        };
        request.request_answer = false;
        request.show_at = Some(Some("2099-01-01T00:00:00Z".into()));
        let receipt = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Publish(request),
        )
        .await
        .unwrap();
        assert_eq!(receipt.status, "answered");
        assert_eq!(
            WorkspaceInput::detail(&pool, workspace, id, None, false)
                .await
                .unwrap()
                .answers
                .len(),
            1
        );
        assert_eq!(
            WorkspaceInput::list(&pool, workspace, Some("answered"), "", 100)
                .await
                .unwrap()
                .inputs
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn input_reads_without_due_expiry_do_not_wait_for_a_writer() {
        use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

        let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let directory = tempfile::tempdir_in(scratch).unwrap();
        let options = SqliteConnectOptions::new()
            .filename(directory.path().join("inputs.sqlite"))
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::ZERO);
        let pool = SqlitePoolOptions::new()
            .min_connections(2)
            .max_connections(2)
            .connect_with(options)
            .await
            .unwrap();
        let (pool, workspace) = setup_on(pool).await;
        let id = seed(&pool, workspace).await.input_id;
        let writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();

        let input = WorkspaceInput::get(&pool, workspace, &id).await.unwrap();
        assert_eq!(input.status, "open");
        let detail = WorkspaceInput::detail(&pool, workspace, &id, None, false)
            .await
            .unwrap();
        assert_eq!(detail.input.id, id);
        let page = WorkspaceInput::list(&pool, workspace, Some("open"), "", 1)
            .await
            .unwrap();
        assert_eq!(page.pending_count, 1);
        let events = WorkspaceInput::events(&pool, workspace, Some(&id), 0, 10)
            .await
            .unwrap();
        assert_eq!(events.events.len(), 1);
        assert!(
            WorkspaceInput::verify(&pool, workspace, &id)
                .await
                .unwrap()
                .valid
        );

        writer.rollback().await.unwrap();
        pool.close().await;
    }

    #[tokio::test]
    async fn pending_excludes_due_open_rows_visible_after_reconciliation_probe() {
        use std::sync::{
            Arc,
            atomic::{AtomicU8, Ordering},
        };

        let checkouts = Arc::new(AtomicU8::new(0));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .before_acquire({
                let checkouts = checkouts.clone();
                move |conn, _| {
                    let step = checkouts.load(Ordering::Relaxed);
                    if step > 0 {
                        checkouts.fetch_sub(1, Ordering::Relaxed);
                    }
                    Box::pin(async move {
                        if step == 1 {
                            // Make a due row visible after the probe but before the read snapshot.
                            sqlx::query("UPDATE workspace_inputs SET expires_at='2000-01-01T00:00:00.000000000Z'")
                                .execute(conn)
                                .await?;
                        }
                        Ok(true)
                    })
                }
            })
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let (pool, workspace) = setup_on(pool).await;
        let id = seed(&pool, workspace).await.input_id;
        checkouts.store(2, Ordering::Relaxed);
        let pending = WorkspaceInput::list(&pool, workspace, Some("open"), "", 10)
            .await
            .unwrap();
        let status: String = sqlx::query_scalar("SELECT status FROM workspace_inputs WHERE id=?")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "open");
        assert_eq!(pending.pending_count, 0);
        assert!(pending.inputs.is_empty());

        let done = WorkspaceInput::list(&pool, workspace, Some("expired"), "", 10)
            .await
            .unwrap();
        assert_eq!(done.pending_count, 0);
        assert_eq!(done.inputs.len(), 1);
        assert_eq!(done.inputs[0].input.id, id);
        assert_eq!(done.inputs[0].input.status, "expired");
        let events = WorkspaceInput::events(&pool, workspace, Some(&id), 0, 10)
            .await
            .unwrap();
        assert_eq!(events.events.len(), 2);
        assert_eq!(events.events[1].event_type, "expired");
        assert_eq!(events.events[1].prev_hash, events.events[0].hash);
    }

    async fn setup() -> (SqlitePool, Uuid) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        setup_on(pool).await
    }

    async fn setup_on(pool: SqlitePool) -> (SqlitePool, Uuid) {
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE workspaces (id BLOB PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261027090000_workspace_inputs.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261028120000_workspace_input_priority.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261030120000_workspace_input_schedule.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261122090000_workspace_input_follow_up.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261122090001_workspace_input_expiry.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let workspace = Uuid::new_v4();
        sqlx::query("INSERT INTO workspaces (id) VALUES (?)")
            .bind(workspace)
            .execute(&pool)
            .await
            .unwrap();
        (pool, workspace)
    }
    #[tokio::test]
    async fn title_prefix_sets_priority_and_backfills_open_inputs() {
        assert_eq!(title_priority("P3 · Ship"), Some("P3".into()));
        assert_eq!(title_priority("P5 · Ship"), None);
        assert_eq!(title_priority("P1: Ship"), None);
        let (pool, workspace) = setup().await;
        let make = |key: &str, title: &str, priority: Option<&str>| {
            let mut content = content();
            content.title = title.into();
            InputWrite::Create(CreateInput {
                expires_at: None,
                expires_in: None,
                show_at: None,
                priority: priority.map(Into::into),
                external_key: key.into(),
                request_id: key.into(),
                expected_sequence: 0,
                content,
            })
        };
        let write = |write| {
            WorkspaceInput::write(
                &pool,
                workspace,
                None,
                InputActorKind::AgentMcp,
                "requester",
                write,
            )
        };
        let priority = |id: String| {
            let pool = pool.clone();
            async move {
                WorkspaceInput::get(&pool, workspace, &id)
                    .await
                    .unwrap()
                    .priority
            }
        };
        let derived = write(make("derived", "P3 · Ship", None)).await.unwrap();
        assert_eq!(priority(derived.input_id.clone()).await, "P3");
        let explicit = write(make("explicit", "P3 · Ship", Some("P1")))
            .await
            .unwrap();
        assert_eq!(priority(explicit.input_id).await, "P1");
        let mut content = content();
        content.title = "P0 · Ship now".into();
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&derived.input_id),
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Publish(PublishInput {
                expires_at: None,
                show_at: None,
                priority: None,
                request_id: "republish".into(),
                expected_sequence: 1,
                content,
                request_answer: false,
            }),
        )
        .await
        .unwrap();
        assert_eq!(priority(derived.input_id).await, "P0");

        // Inputs written before the fallback existed: stored P2 under a prefixed title.
        let open = write(make("open", "P4 · Later", Some("P2"))).await.unwrap();
        let closed = write(make("closed", "P0 · Done", Some("P2")))
            .await
            .unwrap();
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&closed.input_id),
            InputActorKind::AgentMcp,
            "requester",
            status(1, "closed"),
        )
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261028130000_workspace_input_priority_from_title.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(priority(open.input_id).await, "P4");
        assert_eq!(priority(closed.input_id).await, "P2");
    }
    #[tokio::test]
    async fn workspace_input_priority_defaults_updates_and_legacy_retry() {
        let (pool, workspace) = setup().await;
        let legacy = json!({"external_key":"legacy","request_id":"legacy-create","expected_sequence":0,"content":content()});
        let request: CreateInput = serde_json::from_value(legacy.clone()).unwrap();
        let created = WorkspaceInput::write(
            &pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(request.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            WorkspaceInput::get(&pool, workspace, &created.input_id)
                .await
                .unwrap()
                .priority,
            "P2"
        );
        let old_hash = digest(&canonical(
            &json!({"input_id":null,"actor_kind":"agent_mcp","actor":"requester","write":{"operation":"create","body":legacy}}),
        ));
        assert_eq!(created.event.request_hash, old_hash);
        let retry = WorkspaceInput::write(
            &pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(request),
        )
        .await
        .unwrap();
        assert_eq!(retry.event.id, created.event.id);

        let mut request = match create() {
            InputWrite::Create(request) => request,
            _ => unreachable!(),
        };
        request.priority = Some("P1".into());
        let created = WorkspaceInput::write(
            &pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(request.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            WorkspaceInput::get(&pool, workspace, &created.input_id)
                .await
                .unwrap()
                .priority,
            "P1"
        );
        let legacy_publish = json!({"request_id":"publish-1","expected_sequence":1,"content":content(),"request_answer":true});
        let published = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::AgentMcp,
            "requester",
            publish(1),
        )
        .await
        .unwrap();
        assert_eq!(
            WorkspaceInput::get(&pool, workspace, &created.input_id)
                .await
                .unwrap()
                .priority,
            "P1"
        );
        assert_eq!(
            published.event.request_hash,
            digest(&canonical(
                &json!({"input_id":created.input_id,"actor_kind":"agent_mcp","actor":"requester","write":{"operation":"publish","body":legacy_publish}})
            ))
        );
        let retry = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::AgentMcp,
            "requester",
            publish(1),
        )
        .await
        .unwrap();
        assert_eq!(retry.event.id, published.event.id);
        let mut update = match publish(2) {
            InputWrite::Publish(request) => request,
            _ => unreachable!(),
        };
        update.priority = Some("invalid".into());
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(&created.input_id),
                InputActorKind::AgentMcp,
                "requester",
                InputWrite::Publish(update.clone())
            )
            .await,
            Err(InputError::Code("SCHEMA_INVALID"))
        ));
        update.priority = Some("P0".into());
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Publish(update),
        )
        .await
        .unwrap();
        assert_eq!(
            WorkspaceInput::get(&pool, workspace, &created.input_id)
                .await
                .unwrap()
                .priority,
            "P0"
        );
        request.external_key = "invalid".into();
        request.request_id = "invalid".into();
        request.priority = Some("P5".into());
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                None,
                InputActorKind::AgentMcp,
                "requester",
                InputWrite::Create(request)
            )
            .await,
            Err(InputError::Code("SCHEMA_INVALID"))
        ));
    }

    fn content() -> InputContent {
        InputContent {
            title: "Choose the rollout".into(),
            html: "<h1>Rollout</h1>".into(),
            contract: InputContract {
                choices: vec![InputChoice {
                    id: "ship".into(),
                    label: "Ship".into(),
                }],
                allow_text: Some(true),
                allow_no_answer_yet: true,
            },
        }
    }
    fn create() -> InputWrite {
        InputWrite::Create(CreateInput {
            expires_at: None,
            expires_in: None,
            show_at: None,
            priority: None,
            external_key: "rollout".into(),
            request_id: "create".into(),
            expected_sequence: 0,
            content: content(),
        })
    }
    async fn seed(pool: &SqlitePool, workspace: Uuid) -> InputReceipt {
        WorkspaceInput::write(
            pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            create(),
        )
        .await
        .unwrap()
    }
    fn answer(sequence: i64, version: i64) -> InputWrite {
        InputWrite::Answer(AnswerInput {
            request_id: format!("answer-{sequence}-{version}"),
            expected_sequence: sequence,
            version,
            answer: InputAnswer {
                choice_id: Some("ship".into()),
                text: Some("Go".into()),
            },
            disposition: None,
        })
    }
    fn status(sequence: i64, status: &str) -> InputWrite {
        InputWrite::Status(InputStatusWrite {
            request_id: format!("{status}-{sequence}"),
            expected_sequence: sequence,
            status: status.into(),
            reason: None,
        })
    }
    fn publish(sequence: i64) -> InputWrite {
        InputWrite::Publish(PublishInput {
            expires_at: None,
            show_at: None,
            priority: None,
            request_id: format!("publish-{sequence}"),
            expected_sequence: sequence,
            content: content(),
            request_answer: true,
        })
    }

    fn follow_up(sequence: i64, text: &str) -> InputWrite {
        InputWrite::FollowUp(FollowUpInput {
            request_id: format!("follow-up-{sequence}"),
            expected_sequence: sequence,
            text: text.into(),
        })
    }

    #[tokio::test]
    async fn follow_up_keeps_input_open_and_agent_edit_keeps_thread_and_bumps_version() {
        let (pool, workspace) = setup().await;
        let id = seed(&pool, workspace).await.input_id;
        let write = |actor_kind, actor: &'static str, change| {
            WorkspaceInput::write(&pool, workspace, Some(&id), actor_kind, actor, change)
        };

        // An agent cannot post a follow-up, and blank text is refused.
        assert!(matches!(
            write(InputActorKind::AgentMcp, "requester", follow_up(1, "x")).await,
            Err(InputError::Code("FORBIDDEN"))
        ));
        assert!(matches!(
            write(InputActorKind::OwnerUi, "owner", follow_up(1, "  ")).await,
            Err(InputError::Code("SCHEMA_INVALID"))
        ));

        let receipt = write(
            InputActorKind::OwnerUi,
            "owner",
            follow_up(1, "Do not act yet, I am checking"),
        )
        .await
        .unwrap();
        assert_eq!(receipt.status, "open");
        assert_eq!(receipt.version, 1);
        assert_eq!(receipt.event.event_type, "follow_up_posted");
        assert_eq!(receipt.event.actor_kind, "owner_ui");
        assert_eq!(
            receipt.event.payload["text"],
            "Do not act yet, I am checking"
        );

        // Agents see the follow-up typed as a follow-up, never as an answer.
        let detail = WorkspaceInput::detail(&pool, workspace, &id, None, false)
            .await
            .unwrap();
        assert_eq!(detail.input.status, "open");
        assert!(detail.answers.is_empty());
        assert!(detail.awaiting_agent);
        assert_eq!(detail.thread.len(), 1);
        assert_eq!(detail.thread[0].event_type, "follow_up_posted");
        let page = WorkspaceInput::list(&pool, workspace, Some("open"), "", 50)
            .await
            .unwrap();
        assert_eq!(page.pending_count, 1);
        assert_eq!(page.awaiting_agent_count, 1);
        assert!(page.inputs[0].awaiting_agent);
        let events = WorkspaceInput::events(&pool, workspace, Some(&id), 0, 100)
            .await
            .unwrap()
            .events;
        assert_eq!(events.last().unwrap().event_type, "follow_up_posted");

        // A stale agent edit fails, so the agent must read the follow-up first.
        let mut edit = match publish(1) {
            InputWrite::Publish(r) => r,
            _ => unreachable!(),
        };
        edit.request_answer = false;
        assert!(matches!(
            write(
                InputActorKind::AgentMcp,
                "requester",
                InputWrite::Publish(edit.clone())
            )
            .await,
            Err(InputError::Sequence(2))
        ));
        edit.expected_sequence = 2;
        edit.request_id = "publish-2".into();
        edit.content.title = "Adapted rollout".into();
        let receipt = write(
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Publish(edit),
        )
        .await
        .unwrap();
        assert_eq!(receipt.status, "open");
        assert_eq!(receipt.version, 2);

        let detail = WorkspaceInput::detail(&pool, workspace, &id, None, false)
            .await
            .unwrap();
        assert_eq!(detail.input.status, "open");
        assert_eq!(detail.input.current_version, 2);
        assert_eq!(detail.version.title, "Adapted rollout");
        assert!(!detail.awaiting_agent);
        let kinds: Vec<_> = detail
            .thread
            .iter()
            .map(|e| e.event_type.as_str())
            .collect();
        assert_eq!(kinds, ["follow_up_posted", "version_published"]);
        assert!(detail.thread[1].payload["content"].get("html").is_none());
        assert_eq!(
            detail.thread[1].payload["content"]["title"],
            "Adapted rollout"
        );
        assert_eq!(
            WorkspaceInput::list(&pool, workspace, Some("open"), "", 50)
                .await
                .unwrap()
                .awaiting_agent_count,
            0
        );

        // A second follow-up reopens the agent's turn; the ledger stays valid.
        write(InputActorKind::OwnerUi, "owner", follow_up(3, "Now go"))
            .await
            .unwrap();
        let detail = WorkspaceInput::detail(&pool, workspace, &id, None, false)
            .await
            .unwrap();
        assert!(detail.awaiting_agent);
        assert_eq!(detail.thread.len(), 3);
        assert!(
            WorkspaceInput::verify(&pool, workspace, &id)
                .await
                .unwrap()
                .valid
        );

        // Follow-ups need an open Input.
        write(InputActorKind::OwnerUi, "owner", answer(4, 2))
            .await
            .unwrap();
        assert!(matches!(
            write(InputActorKind::OwnerUi, "owner", follow_up(5, "late")).await,
            Err(InputError::Code("INVALID_TRANSITION"))
        ));
        assert!(
            !WorkspaceInput::detail(&pool, workspace, &id, None, false)
                .await
                .unwrap()
                .awaiting_agent
        );
    }

    #[tokio::test]
    async fn atomic_append_rolls_back_projection_and_version_on_event_failure() {
        let (pool, workspace) = setup().await;
        sqlx::raw_sql("CREATE TRIGGER fail_event BEFORE INSERT ON workspace_input_events BEGIN SELECT RAISE(ABORT, 'failure'); END;").execute(&pool).await.unwrap();
        assert!(
            WorkspaceInput::write(
                &pool,
                workspace,
                None,
                InputActorKind::AgentMcp,
                "requester",
                create()
            )
            .await
            .is_err()
        );
        for table in [
            "workspace_inputs",
            "workspace_input_versions",
            "workspace_input_events",
        ] {
            let (count,): (i64,) = sqlx::query_as(&format!("SELECT count(*) FROM {table}"))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(count, 0);
        }
    }
    #[tokio::test]
    async fn hash_chain_detects_first_tampered_event_and_rows_are_immutable() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let id = &created.input_id;
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            answer(1, 1),
        )
        .await
        .unwrap();
        assert!(
            WorkspaceInput::verify(&pool, workspace, id)
                .await
                .unwrap()
                .valid
        );
        assert!(
            sqlx::query("UPDATE workspace_input_events SET actor='forged'")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("DELETE FROM workspace_input_events")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("UPDATE workspace_input_versions SET html='forged'")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("DELETE FROM workspace_input_versions")
                .execute(&pool)
                .await
                .is_err()
        );
        sqlx::query("DROP TRIGGER workspace_input_events_no_update")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE workspace_input_events SET actor='forged' WHERE sequence=2")
            .execute(&pool)
            .await
            .unwrap();
        let result = WorkspaceInput::verify(&pool, workspace, id).await.unwrap();
        assert!(!result.valid);
        assert_eq!(result.first_break, Some(2));
        assert_eq!(result.checked, 1);
    }
    #[tokio::test]
    async fn request_id_retries_return_original_receipt_and_reject_different_write() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let retry = seed(&pool, workspace).await;
        assert_eq!(created.event.id, retry.event.id);
        let id = &created.input_id;
        let first = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            answer(1, 1),
        )
        .await
        .unwrap();
        let retry = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            answer(1, 1),
        )
        .await
        .unwrap();
        assert_eq!(first.event.id, retry.event.id);
        let mut changed = match create() {
            InputWrite::Create(c) => c,
            _ => unreachable!(),
        };
        changed.content.title = "Different".into();
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                None,
                InputActorKind::AgentMcp,
                "requester",
                InputWrite::Create(changed)
            )
            .await,
            Err(InputError::Code("IDEMPOTENCY_CONFLICT"))
        ));
        let mut duplicate = match create() {
            InputWrite::Create(c) => c,
            _ => unreachable!(),
        };
        duplicate.request_id = "different-id".into();
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                None,
                InputActorKind::AgentMcp,
                "requester",
                InputWrite::Create(duplicate)
            )
            .await,
            Err(InputError::Code("IDEMPOTENCY_CONFLICT"))
        ));
    }
    #[tokio::test]
    async fn expected_sequence_serializes_competing_answers() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let id = &created.input_id;
        let left = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            answer(1, 1),
        );
        let mut other = match answer(1, 1) {
            InputWrite::Answer(a) => a,
            _ => unreachable!(),
        };
        other.request_id = "other".into();
        let right = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            InputWrite::Answer(other),
        );
        let (a, b) = tokio::join!(left, right);
        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
        assert!(
            matches!(a, Err(InputError::Sequence(2))) || matches!(b, Err(InputError::Sequence(2)))
        );
    }
    #[tokio::test]
    async fn stale_version_and_agent_answers_are_refused() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let id = &created.input_id;
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::AgentMcp,
            "requester",
            publish(1),
        )
        .await
        .unwrap();
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(id),
                InputActorKind::OwnerUi,
                "owner",
                answer(2, 1)
            )
            .await,
            Err(InputError::Code("VERSION_CONFLICT"))
        ));
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(id),
                InputActorKind::AgentMcp,
                "requester",
                answer(2, 2)
            )
            .await,
            Err(InputError::Code("FORBIDDEN"))
        ));
        assert_eq!(
            WorkspaceInput::get(&pool, workspace, id)
                .await
                .unwrap()
                .sequence,
            2
        );
    }
    #[tokio::test]
    async fn transitions_close_undo_followup_cancel_preserve_history() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let id = &created.input_id;
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            answer(1, 1),
        )
        .await
        .unwrap();
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(id),
                InputActorKind::OwnerUi,
                "owner",
                answer(2, 1)
            )
            .await,
            Err(InputError::Code("INVALID_TRANSITION"))
        ));
        let closed = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            status(2, "closed"),
        )
        .await
        .unwrap();
        let undo = InputWrite::Undo(InputStatusWrite {
            request_id: "undo".into(),
            expected_sequence: closed.sequence,
            status: "closed".into(),
            reason: None,
        });
        let undone = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            undo,
        )
        .await
        .unwrap();
        assert_eq!(undone.status, "answered");
        assert_eq!(undone.version, 2);
        let published = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::AgentMcp,
            "requester",
            publish(4),
        )
        .await
        .unwrap();
        assert_eq!(published.status, "open");
        assert_eq!(published.version, 3);
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(id),
                InputActorKind::OwnerUi,
                "owner",
                status(5, "cancelled")
            )
            .await,
            Err(InputError::Code("FORBIDDEN"))
        ));
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::AgentMcp,
            "requester",
            status(5, "cancelled"),
        )
        .await
        .unwrap();
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(id),
                InputActorKind::AgentMcp,
                "requester",
                publish(6)
            )
            .await,
            Err(InputError::Code("INVALID_TRANSITION"))
        ));
        assert_eq!(
            WorkspaceInput::detail(&pool, workspace, id, Some(1), false)
                .await
                .unwrap()
                .answers
                .len(),
            1
        );
        assert!(
            WorkspaceInput::verify(&pool, workspace, id)
                .await
                .unwrap()
                .valid
        );
    }
    #[tokio::test]
    async fn workspace_scope_requester_ownership_and_event_cursor_are_enforced() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let foreign = Uuid::new_v4();
        assert!(matches!(
            WorkspaceInput::detail(&pool, foreign, &created.input_id, None, true).await,
            Err(InputError::Code("NOT_FOUND"))
        ));
        assert!(
            WorkspaceInput::events(&pool, foreign, None, 0, 100)
                .await
                .unwrap()
                .events
                .is_empty()
        );
        assert!(
            WorkspaceInput::list(&pool, foreign, None, "", 50)
                .await
                .unwrap()
                .inputs
                .is_empty()
        );
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(&created.input_id),
                InputActorKind::AgentMcp,
                "other",
                status(1, "closed")
            )
            .await,
            Err(InputError::Code("FORBIDDEN"))
        ));
        let first = WorkspaceInput::events(&pool, workspace, None, 0, 1)
            .await
            .unwrap();
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::AgentMcp,
            "requester",
            status(1, "closed"),
        )
        .await
        .unwrap();
        let second = WorkspaceInput::events(&pool, workspace, None, first.next_cursor, 1)
            .await
            .unwrap();
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].event_type, "closed");
        assert!(second.next_cursor > first.next_cursor);
    }
    #[tokio::test]
    async fn answered_inputs_leave_pending_and_remain_in_answered_history() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let before = WorkspaceInput::list(&pool, workspace, Some("open"), "", 50)
            .await
            .unwrap();
        assert_eq!(before.pending_count, 1);
        assert_eq!(before.inputs.len(), 1);
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::OwnerUi,
            "owner",
            answer(1, 1),
        )
        .await
        .unwrap();
        let pending = WorkspaceInput::list(&pool, workspace, Some("open"), "", 50)
            .await
            .unwrap();
        assert_eq!(pending.pending_count, before.pending_count - 1);
        assert!(pending.inputs.is_empty());
        let answered = WorkspaceInput::list(&pool, workspace, Some("answered"), "", 50)
            .await
            .unwrap();
        assert_eq!(answered.pending_count, 0);
        assert_eq!(answered.inputs.len(), 1);
        assert_eq!(answered.inputs[0].input.id, created.input_id);
        assert_eq!(answered.inputs[0].input.status, "answered");
        assert_eq!(answered.inputs[0].answers.len(), 1);
    }
    #[tokio::test]
    async fn no_answer_yet_stays_open_and_invalid_contract_answers_fail() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let empty = InputWrite::Answer(AnswerInput {
            request_id: "empty".into(),
            expected_sequence: 1,
            version: 1,
            answer: InputAnswer::default(),
            disposition: None,
        });
        let result = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::OwnerUi,
            "owner",
            empty,
        )
        .await
        .unwrap();
        assert_eq!(result.status, "open");
        assert_eq!(result.event.payload["no_answer_yet"], true);
        let pending = WorkspaceInput::list(&pool, workspace, Some("open"), "", 50)
            .await
            .unwrap();
        assert_eq!(pending.pending_count, 1);
        assert_eq!(pending.inputs.len(), 1);
        assert_eq!(pending.inputs[0].input.id, created.input_id);
        let contract = InputContract {
            choices: vec![],
            allow_text: Some(false),
            allow_no_answer_yet: false,
        };
        assert!(contract.validate_answer(&InputAnswer::default()).is_err());
        assert!(
            contract
                .validate_answer(&InputAnswer {
                    choice_id: Some("invented".into()),
                    text: None
                })
                .is_err()
        );
    }

    #[tokio::test]
    async fn legacy_contract_and_answer_serialization_stays_compatible() {
        for allow_text in [true, false] {
            let contract =
                json!({"choices":[],"allow_text":allow_text,"allow_no_answer_yet":false});
            let legacy: InputContract = serde_json::from_value(contract.clone()).unwrap();
            assert_eq!(serde_json::to_value(legacy).unwrap(), contract);
        }

        let (pool, workspace) = setup().await;
        let contract = json!({"choices":[],"allow_no_answer_yet":false});
        let text_only: InputContract = serde_json::from_value(contract.clone()).unwrap();
        let InputWrite::Create(mut request) = create() else {
            unreachable!()
        };
        request.content.contract = text_only;
        let created = WorkspaceInput::write(
            &pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(request.clone()),
        )
        .await
        .unwrap();
        let stored: (String,) = sqlx::query_as("SELECT contract FROM workspace_input_versions WHERE workspace_id=? AND input_id=? AND version=1")
            .bind(workspace)
            .bind(&created.input_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&stored.0).unwrap(),
            json!({"choices":[],"allow_text":true,"allow_no_answer_yet":false})
        );

        let mut explicit_null = contract;
        explicit_null["allow_text"] = Value::Null;
        request.content.contract = serde_json::from_value(explicit_null).unwrap();
        let replay = WorkspaceInput::write(
            &pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(request),
        )
        .await
        .unwrap();
        assert_eq!(replay.event.id, created.event.id);

        let answer = json!({
            "request_id":"answer", "expected_sequence":1, "version":1,
            "answer":{"choice_id":null,"text":"Go"}
        });
        let body: AnswerInput = serde_json::from_value(answer.clone()).unwrap();
        let legacy_hash = digest(&canonical(&json!({
            "input_id":created.input_id, "actor_kind":"owner_ui", "actor":"owner",
            "write":{"operation":"answer","body":answer}
        })));
        let submitted = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::OwnerUi,
            "owner",
            InputWrite::Answer(body.clone()),
        )
        .await
        .unwrap();
        assert_eq!(submitted.status, "answered");
        assert_eq!(submitted.event.request_hash, legacy_hash);
        let replay = WorkspaceInput::write(
            &pool,
            workspace,
            Some(&created.input_id),
            InputActorKind::OwnerUi,
            "owner",
            InputWrite::Answer(body),
        )
        .await
        .unwrap();
        assert_eq!(replay.event.id, submitted.event.id);
    }

    #[tokio::test]
    async fn explicit_answers_keep_or_close_the_input_and_preserve_the_note() {
        let (pool, workspace) = setup().await;
        let InputWrite::Create(mut request) = create() else {
            unreachable!()
        };
        request.content.contract.allow_text = Some(false);
        let created = WorkspaceInput::write(
            &pool,
            workspace,
            None,
            InputActorKind::AgentMcp,
            "requester",
            InputWrite::Create(request),
        )
        .await
        .unwrap();
        let id = &created.input_id;
        let write = |disposition, expected_sequence, request_id: &str, choice_id, text: &str| {
            InputWrite::Answer(AnswerInput {
                request_id: request_id.into(),
                expected_sequence,
                version: 1,
                answer: InputAnswer {
                    choice_id,
                    text: Some(text.into()),
                },
                disposition: Some(disposition),
            })
        };
        let keep = || write(AnswerDisposition::KeepOpen, 1, "keep", None, "More context");
        let kept = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            keep(),
        )
        .await
        .unwrap();
        assert_eq!(kept.status, "open");
        assert_eq!(kept.event.event_type, "answer_submitted");
        assert_eq!(kept.event.payload["no_answer_yet"], false);
        assert_eq!(kept.event.payload["disposition"], "keep_open");
        let pending = WorkspaceInput::list(&pool, workspace, Some("open"), "", 50)
            .await
            .unwrap();
        assert_eq!(pending.pending_count, 1);
        assert_eq!(
            pending.inputs[0].answers[0].payload["answer"]["text"],
            "More context"
        );

        let close = || {
            write(
                AnswerDisposition::Close,
                2,
                "submit-close",
                Some("ship".into()),
                "Go",
            )
        };
        let closed = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            close(),
        )
        .await
        .unwrap();
        assert_eq!(closed.status, "closed");
        assert_eq!(closed.event.event_type, "answer_submitted");
        assert_eq!(
            closed.event.payload["answer"],
            json!({"choice_id":"ship","text":"Go"})
        );
        let replayed = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            close(),
        )
        .await
        .unwrap();
        assert_eq!(replayed.event.id, closed.event.id);
        assert!(matches!(
            WorkspaceInput::write(
                &pool,
                workspace,
                Some(id),
                InputActorKind::OwnerUi,
                "owner",
                write(
                    AnswerDisposition::KeepOpen,
                    2,
                    "submit-close",
                    Some("ship".into()),
                    "Go"
                ),
            )
            .await,
            Err(InputError::Code("IDEMPOTENCY_CONFLICT"))
        ));
        let pending = WorkspaceInput::list(&pool, workspace, Some("open"), "", 50)
            .await
            .unwrap();
        assert_eq!(pending.pending_count, 0);
        let undone = WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            InputWrite::Undo(InputStatusWrite {
                request_id: "undo-answer-close".into(),
                expected_sequence: closed.sequence,
                status: "closed".into(),
                reason: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(undone.status, "answered");
        let detail = WorkspaceInput::detail(&pool, workspace, id, None, false)
            .await
            .unwrap();
        assert_eq!(detail.answers.len(), 2);
        assert!(
            WorkspaceInput::verify(&pool, workspace, id)
                .await
                .unwrap()
                .valid
        );
    }

    #[tokio::test]
    async fn workspace_deletion_retains_verifiable_history_and_refuses_every_write() {
        let (pool, workspace) = setup().await;
        let created = seed(&pool, workspace).await;
        let id = &created.input_id;
        WorkspaceInput::write(
            &pool,
            workspace,
            Some(id),
            InputActorKind::OwnerUi,
            "owner",
            answer(1, 1),
        )
        .await
        .unwrap();
        let before = WorkspaceInput::detail(&pool, workspace, id, Some(1), true)
            .await
            .unwrap();
        let events_before = WorkspaceInput::events(&pool, workspace, None, 0, 100)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query("DELETE FROM workspaces WHERE id=?")
                .bind(workspace)
                .execute(&pool)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        let retained = WorkspaceInput::detail(&pool, workspace, id, Some(1), true)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(before).unwrap(),
            serde_json::to_value(retained).unwrap()
        );
        let events_after = WorkspaceInput::events(&pool, workspace, None, 0, 100)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(events_before).unwrap(),
            serde_json::to_value(events_after).unwrap()
        );
        assert!(
            WorkspaceInput::verify(&pool, workspace, id)
                .await
                .unwrap()
                .valid
        );
        let undo = InputWrite::Undo(InputStatusWrite {
            request_id: "deleted-undo".into(),
            expected_sequence: 2,
            status: "closed".into(),
            reason: None,
        });
        for write in [
            create(),
            publish(2),
            answer(2, 1),
            status(2, "closed"),
            undo,
        ] {
            assert!(matches!(
                WorkspaceInput::write(
                    &pool,
                    workspace,
                    Some(id),
                    InputActorKind::OwnerUi,
                    "owner",
                    write
                )
                .await,
                Err(InputError::Code("NOT_FOUND"))
            ));
        }
        assert!(
            sqlx::query("UPDATE workspace_inputs SET workspace_id=? WHERE id=?")
                .bind(Uuid::new_v4())
                .bind(id)
                .execute(&pool)
                .await
                .is_err()
        );
    }

    #[test]
    fn canonical_hash_ignores_object_insertion_order() {
        let a: Value = serde_json::from_str(r#"{"b":1,"a":{"y":2,"x":3}}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"a":{"x":3,"y":2},"b":1}"#).unwrap();
        assert_eq!(canonical(&a), canonical(&b));
    }
}
