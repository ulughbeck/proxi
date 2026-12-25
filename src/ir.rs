//! Provider-neutral request / response model.
//!
//! Every client format parses into [`Request`] and every provider stream is
//! decoded into [`Event`]s, so N formats need 2N translators instead of N².

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::Value;

/// A client's wire format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    /// OpenAI /v1/chat/completions
    Chat,
    /// OpenAI /v1/responses (Codex)
    Responses,
    /// Anthropic /v1/messages
    Claude,
    /// Gemini API /v1beta/models/{model}:generateContent, which serves only Gemini models.
    Gemini,
}

/// The wire format a provider sends upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Upstream {
    Chat,
    Responses,
    Claude,
    Gemini,
}

impl Upstream {
    /// The same wire format as a client speaks it.
    pub fn format(self) -> Format {
        match self {
            Upstream::Chat => Format::Chat,
            Upstream::Responses => Format::Responses,
            Upstream::Claude => Format::Claude,
            Upstream::Gemini => Format::Gemini,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub responses_tools: ResponsesTools,
    pub system: Vec<String>,
    /// Original text-block boundaries for OpenAI system messages with cache markers.
    pub system_cache_blocks: BTreeMap<usize, Vec<CacheTextBlock>>,
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub tool_choice: ToolChoice,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub stop: Vec<String>,
    pub thinking: Option<crate::thinking::Thinking>,
    /// Whether the client asked for reasoning summaries; `None` when it did not say.
    pub summary: Option<bool>,
    pub response_format: Option<ResponseFormat>,
    pub parallel_tool_calls: Option<bool>,
    /// Chat clients that asked for usage in the final stream chunk.
    pub include_usage: bool,
    /// Freeform tools by name, each as the client declared it. Other upstreams see a function whose single argument is
    /// `input`.
    pub custom_tools: BTreeMap<String, Value>,
    /// The client offered the vendor's hosted web search, which both upstream APIs run themselves.
    pub web_search: Option<SearchTool>,
    /// Names given to tools whose own names the upstream refuses, mapped to the client's names.
    pub tool_names: BTreeMap<String, String>,
    /// The client asked for faster output at a higher price, as Claude Code's fast mode does.
    pub fast: bool,
    /// The client asked for any JSON object, which the model was only told to write, so a code block it wraps the
    /// object in is removed from the answer.
    pub json_text: bool,
}

/// Hosted web search settings both APIs share. Claude's blocked domains and use limit have no OpenAI equivalent, and
/// are left out there.
#[derive(Debug, Clone, Default)]
pub struct SearchTool {
    pub allowed_domains: Option<Value>,
    pub blocked_domains: Option<Value>,
    pub user_location: Option<Value>,
    pub max_uses: Option<u64>,
}

/// A web search the upstream ran by itself, and the pages it found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WebSearch {
    pub id: String,
    pub query: String,
    pub results: Vec<WebPage>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WebPage {
    pub url: String,
    pub title: String,
}

impl WebSearch {
    /// The search as plain text, for history going to the other vendor: its result blocks are sealed by the vendor
    /// that ran it, but the model still needs to know what it searched and found.
    pub fn text(&self) -> String {
        let mut text = format!("Searched the web for \"{}\".", self.query);
        for page in &self.results {
            text.push_str(&format!("\n- {}: {}", page.title, page.url));
        }
        text
    }
}

/// How a Responses client's namespaced and searchable tools map to the flat tool names of the other formats.
#[derive(Debug, Clone, Default)]
pub struct ResponsesTools {
    /// Each flat wire name's tool as the client declared it.
    pub identities: BTreeMap<String, ToolIdentity>,
    /// Tools that only a client-side tool search loads.
    pub deferred: BTreeSet<String>,
    /// The tools each tool search call returned, by call ID.
    pub search_results: BTreeMap<String, Vec<String>>,
}

impl ResponsesTools {
    /// The client declared a tool search, so some of its tools load only when a search returns them.
    pub fn searches(&self) -> bool {
        self.identities.values().any(|identity| identity.search)
    }
}

#[derive(Debug, Clone)]
pub struct ToolIdentity {
    pub name: String,
    pub namespace: Option<String>,
    pub search: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    /// Instructions given mid-conversation. Leading instructions go to `Request::system`.
    System,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Sig {
    /// Opaque OpenRouter reasoning details, including encrypted state.
    Chat(Vec<Value>),
    Claude(String),
    /// A Gemini thought signature, including one attached to a function call.
    Gemini(String),
    /// A Codex reasoning item's encrypted_content.
    Codex(String),
    /// Commentary GPT wrote before its tool calls, which a Claude client shows as thinking. It goes back to GPT as the
    /// message it was.
    Commentary,
}

#[derive(Debug, Clone)]
pub enum Part {
    Text(String),
    /// The model declined to answer. Only upstream output carries one; request history keeps refusals as text.
    Refusal(String),
    Image(Image),
    /// Inline audio shared by Chat and Responses.
    Audio {
        data: String,
        format: String,
    },
    Document(crate::document::Document),
    /// OpenAI explicit cache boundary immediately after the preceding content part.
    CacheBreakpoint,
    Reasoning {
        text: String,
        sig: Option<Sig>,
    },
    RedactedReasoning(String),
    ToolCall {
        id: String,
        name: String,
        args: String,
    },
    ToolResult {
        id: String,
        content: Vec<Part>,
        is_error: bool,
    },
    WebSearch(WebSearch),
    /// A tool the client declared at this point in the conversation, in a system message. `Request::tools` lists it
    /// too, so formats that declare tools only up front still offer it.
    ToolAddition(Tool),
}

#[derive(Debug, Clone)]
pub struct CacheTextBlock {
    pub text: String,
    pub breakpoint: bool,
}

#[derive(Debug, Clone)]
pub enum Image {
    Base64 { mime: String, data: String },
    Url(String),
}

impl Image {
    pub fn from_url(url: &str) -> Image {
        if let Some(rest) = url.strip_prefix("data:")
            && let Some((meta, data)) = rest.split_once(',')
        {
            let mime = meta.strip_suffix(";base64").unwrap_or(meta).to_string();
            return Image::Base64 { mime, data: data.to_string() };
        }
        Image::Url(url.to_string())
    }

    pub fn to_url(&self) -> String {
        match self {
            Image::Base64 { mime, data } => format!("data:{mime};base64,{data}"),
            Image::Url(u) => u.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    /// The client asked for arguments that always match the schema.
    pub strict: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    Required,
    Tool(String),
}

#[derive(Debug, Clone)]
pub enum ResponseFormat {
    JsonObject,
    JsonSchema { name: String, schema: Value, strict: bool },
}

// ---------------------------------------------------------------- stream events

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Finish {
    #[default]
    Stop,
    Length,
    ToolCalls,
    /// A content filter or safety classifier stopped the answer.
    Filter,
    /// Anthropic paused a long server-tool turn; the client continues it by sending the turn back.
    Pause,
    /// The conversation filled the model's context window.
    ContextExceeded,
}

impl Finish {
    /// The finish to report for a turn: an upstream that called tools but reported an ordinary stop, a pause, or none
    /// at all, finished for the tool calls, which the client runs before anything else. Reference: CLIProxyAPI
    /// mapCodexStopReasonToClaude.
    pub fn settle(reported: Option<Finish>, called_tools: bool) -> Finish {
        match reported.unwrap_or_default() {
            Finish::Stop | Finish::Pause if called_tools => Finish::ToolCalls,
            finish => finish,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
}

impl Usage {
    pub fn merge(&mut self, o: &Usage) {
        self.input = self.input.max(o.input);
        self.output = self.output.max(o.output);
        self.cache_read = self.cache_read.max(o.cache_read);
        self.cache_write = self.cache_write.max(o.cache_write);
        self.reasoning = self.reasoning.max(o.reasoning);
    }
    /// Prompt tokens including cached ones (OpenAI semantics).
    pub fn prompt_total(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Text(String),
    Refusal(String),
    Reasoning(String),
    ReasoningSig(Sig),
    /// The reasoning so far ends without a signature, such as a Codex commentary message relayed as reasoning, so
    /// later reasoning starts a new block.
    ReasoningEnd,
    RedactedReasoning(String),
    ToolStart {
        key: usize,
        id: String,
        name: String,
    },
    ToolArgs {
        key: usize,
        delta: String,
    },
    /// The upstream finished this call's arguments. A call without one stays open until the stream finishes, so
    /// its arguments can still arrive after other output has started.
    ToolEnd {
        key: usize,
    },
    /// A finished hosted web search.
    WebSearch(WebSearch),
    /// An image emitted by an upstream model.
    Image {
        mime: String,
        data: String,
    },
    Usage(Usage),
    Finish(Finish),
    Error {
        status: u16,
        message: String,
    },
}

/// Collects a stream of events into a complete assistant turn.
#[derive(Debug, Default, Clone)]
pub struct Aggregate {
    pub parts: Vec<Part>,
    pub usage: Usage,
    pub finish: Option<Finish>,
    tool_index: Vec<(usize, usize)>,
    /// The last part is reasoning that [`Event::ReasoningEnd`] closed.
    reasoning_ended: bool,
}

impl Aggregate {
    pub fn push(&mut self, ev: &Event) {
        let ended = std::mem::take(&mut self.reasoning_ended);
        match ev {
            Event::Text(t) => match self.parts.last_mut() {
                Some(Part::Text(s)) => s.push_str(t),
                _ => self.parts.push(Part::Text(t.clone())),
            },
            Event::Refusal(t) => match self.parts.last_mut() {
                Some(Part::Refusal(s)) => s.push_str(t),
                _ => self.parts.push(Part::Refusal(t.clone())),
            },
            Event::Reasoning(t) => match self.parts.last_mut() {
                Some(Part::Reasoning { text, sig: None }) if !ended => text.push_str(t),
                _ => self.parts.push(Part::Reasoning { text: t.clone(), sig: None }),
            },
            Event::ReasoningSig(s) => match self.parts.last_mut() {
                Some(Part::Reasoning { sig, .. }) if sig.is_none() && !ended => *sig = Some(s.clone()),
                _ => self.parts.push(Part::Reasoning { text: String::new(), sig: Some(s.clone()) }),
            },
            Event::ReasoningEnd => self.reasoning_ended = matches!(self.parts.last(), Some(Part::Reasoning { .. })),
            Event::RedactedReasoning(d) => self.parts.push(Part::RedactedReasoning(d.clone())),
            Event::ToolStart { key, id, name } => {
                self.tool_index.push((*key, self.parts.len()));
                self.parts.push(Part::ToolCall { id: id.clone(), name: name.clone(), args: String::new() });
            }
            Event::ToolArgs { key, delta } => {
                if let Some(Part::ToolCall { args, .. }) = self.tool_part(*key) {
                    args.push_str(delta);
                }
            }
            Event::Image { mime, data } => {
                self.parts.push(Part::Image(Image::Base64 { mime: mime.clone(), data: data.clone() }))
            }
            Event::WebSearch(search) => self.parts.push(Part::WebSearch(search.clone())),
            Event::ToolEnd { .. } | Event::Error { .. } => {}
            Event::Usage(u) => self.usage.merge(u),
            Event::Finish(f) => self.finish = Some(*f),
        }
    }

    fn tool_part(&mut self, key: usize) -> Option<&mut Part> {
        let idx = self.tool_index.iter().rev().find(|(k, _)| *k == key).map(|(_, i)| *i)?;
        self.parts.get_mut(idx)
    }

    pub fn finish_reason(&self) -> Finish {
        Finish::settle(self.finish, self.has_tool_calls())
    }

    pub fn has_tool_calls(&self) -> bool {
        self.parts.iter().any(|p| matches!(p, Part::ToolCall { .. }))
    }

    pub fn text(&self) -> String {
        self.parts.iter().filter_map(|p| if let Part::Text(t) = p { Some(t.as_str()) } else { None }).collect()
    }

    pub fn refusal_text(&self) -> String {
        self.parts.iter().filter_map(|p| if let Part::Refusal(t) = p { Some(t.as_str()) } else { None }).collect()
    }

    pub fn reasoning_text(&self) -> String {
        self.parts
            .iter()
            .filter_map(|p| if let Part::Reasoning { text, .. } = p { Some(text.as_str()) } else { None })
            .collect()
    }
}

// ---------------------------------------------------------------- helpers

pub fn new_id(prefix: &str) -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}{}", &id[..24])
}

pub fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Parses tool arguments as a JSON object. Blank or null arguments are an empty object; non-object or invalid JSON is
/// wrapped as `{"_raw": <text>}` so upstreams that require an object (Claude, Gemini) never reject it.
/// Reference: CLIProxyAPI c975104f.
pub fn parse_args(args: &str) -> Value {
    let trimmed = args.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Value::Object(Default::default());
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => serde_json::json!({ "_raw": args }),
    }
}

/// Flattens the text parts of tool result content.
pub fn parts_text(parts: &[Part]) -> String {
    let mut out = String::new();
    for p in parts {
        if let Part::Text(t) = p {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(t);
        }
    }
    out
}

/// Merges adjacent messages with the same role (required by Claude).
pub fn merge_adjacent(messages: Vec<Message>) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    for m in messages {
        if m.parts.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.role == m.role => last.parts.extend(m.parts),
            _ => out.push(m),
        }
    }
    out
}

/// Answers each turn's tool calls before the next assistant turn, as both upstream APIs require. A session that died
/// while a tool ran leaves a call without a result, and a rewind or fork can leave a result whose call is gone; either
/// would fail every later turn. A missing result becomes an error result, and a stray one becomes its content as
/// user input. A user message with other content closes the open calls itself, with the error results ahead of that
/// content, because Chat and Gemini upstreams reject a result that follows user text.
/// Reference: CLIProxyAPI repairClaudeToolPairing, commit 2bcebaa8.
///
/// Responses takes a result anywhere after its call, so with `late` a call whose ID no other call shares stays open
/// past the batch when a later message answers it, and that answer arrives as the result it is. A call without an ID,
/// or with one another call reuses, is answered within its batch or not at all. Reference: CLIProxyAPI c8c22496,
/// explicitPendingBySourceID in codex_openai_request.go.
pub fn pair_tool_calls(messages: &mut Vec<Message>, late: bool) {
    let interrupted = |open: &mut Vec<String>| -> Vec<Part> {
        open.drain(..)
            .map(|id| Part::ToolResult {
                id,
                content: vec![Part::Text("The tool call was interrupted before any output was recorded.".into())],
                is_error: true,
            })
            .collect()
    };
    let unanswered = |open: &mut Vec<String>| Message { role: Role::User, parts: interrupted(open) };
    let answered_later = if late { answered_later(messages) } else { HashSet::new() };
    // Calls a later message answers, open past their batch.
    let mut carried: Vec<String> = Vec::new();
    let carry = |open: &mut Vec<String>, carried: &mut Vec<String>| {
        carried.extend(open.extract_if(.., |id| answered_later.contains(id)));
    };
    let mut out = Vec::with_capacity(messages.len() + 1);
    let mut open: Vec<String> = Vec::new();
    for mut message in std::mem::take(messages) {
        match message.role {
            Role::Assistant => {
                // Consecutive assistant messages are one turn, so its calls are answered after the last of them.
                // A tool added between them does not end the turn.
                let continues = out
                    .iter()
                    .rev()
                    .find(|last: &&Message| !last.parts.iter().all(|part| matches!(part, Part::ToolAddition(_))))
                    .is_some_and(|last| last.role == Role::Assistant);
                if !continues {
                    carry(&mut open, &mut carried);
                }
                if !continues && !open.is_empty() {
                    out.push(unanswered(&mut open));
                }
                open.extend(message.parts.iter().filter_map(|part| match part {
                    Part::ToolCall { id, .. } => Some(id.clone()),
                    _ => None,
                }));
            }
            Role::User => {
                let mut parts = Vec::with_capacity(message.parts.len());
                for part in message.parts {
                    match part {
                        Part::ToolResult { id, content, is_error } => {
                            if let Some(at) = open.iter().position(|call| *call == id) {
                                open.remove(at);
                                parts.push(Part::ToolResult { id, content, is_error });
                            } else if let Some(at) = carried.iter().position(|call| *call == id) {
                                carried.remove(at);
                                parts.push(Part::ToolResult { id, content, is_error });
                            } else if content.is_empty() {
                                parts.push(Part::Text("Tool result was empty.".into()));
                            } else {
                                parts.extend(content);
                            }
                        }
                        part => parts.push(part),
                    }
                }
                // Results the client sent come first; a message of results alone leaves the other calls open.
                let results = parts.iter().take_while(|part| matches!(part, Part::ToolResult { .. })).count();
                if results < parts.len() {
                    carry(&mut open, &mut carried);
                }
                if results < parts.len() && !open.is_empty() {
                    parts.splice(results..results, interrupted(&mut open));
                }
                message.parts = parts;
            }
            Role::System => {}
        }
        out.push(message);
    }
    open.append(&mut carried);
    if !open.is_empty() {
        out.push(unanswered(&mut open));
    }
    *messages = out;
}

/// The IDs of calls that no other call shares and that a later message answers.
fn answered_later(messages: &[Message]) -> HashSet<String> {
    let mut calls: HashMap<&str, Option<usize>> = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        for part in &message.parts {
            if let Part::ToolCall { id, .. } = part
                && !id.is_empty()
            {
                // A second call with the ID makes it ambiguous.
                calls.entry(id).and_modify(|at| *at = None).or_insert(Some(index));
            }
        }
    }
    let mut later = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        for part in &message.parts {
            if let Part::ToolResult { id, .. } = part
                && calls.get(id.as_str()).copied().flatten().is_some_and(|at| at < index)
            {
                later.insert(id.clone());
            }
        }
    }
    later
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(parts: Vec<Part>) -> Message {
        Message { role: Role::User, parts }
    }

    fn result(id: &str) -> Part {
        Part::ToolResult { id: id.into(), content: vec![Part::Text("done".into())], is_error: false }
    }

    fn call(id: &str) -> Part {
        Part::ToolCall { id: id.into(), name: "lookup".into(), args: "{}".into() }
    }

    #[test]
    fn missing_results_go_ahead_of_the_next_user_text() {
        let mut messages = vec![
            Message { role: Role::Assistant, parts: vec![call("a"), call("b")] },
            user(vec![result("a")]),
            user(vec![Part::Text("never mind".into())]),
        ];
        pair_tool_calls(&mut messages, false);
        assert_eq!(messages.len(), 3);
        assert!(matches!(&messages[1].parts[..], [Part::ToolResult { id, is_error: false, .. }] if id == "a"));
        assert!(matches!(
            &messages[2].parts[..],
            [Part::ToolResult { id, is_error: true, .. }, Part::Text(text)] if id == "b" && text == "never mind"
        ));
    }

    #[test]
    fn a_message_of_results_leaves_the_other_calls_open() {
        let mut messages = vec![
            Message { role: Role::Assistant, parts: vec![call("a"), call("b")] },
            user(vec![result("a")]),
            user(vec![result("b")]),
        ];
        pair_tool_calls(&mut messages, false);
        assert_eq!(messages.len(), 3);
        assert!(matches!(&messages[2].parts[..], [Part::ToolResult { id, is_error: false, .. }] if id == "b"));
    }
}
