//! Format translators. Each module knows how to:
//! * parse a client request into the IR (`parse_request`)
//! * render IR events back to its own wire format (`Renderer`, `render_full`)
//!
//! and each upstream format also knows how to:
//! * build an upstream request from the IR (`build_request`)
//! * decode the upstream stream into IR events (`Parser`)

pub mod chat;
pub mod claude;
pub mod gemini;
mod openai;
pub mod responses;
mod translate;
pub(crate) use translate::agent_messages;
pub use translate::{build, translate};

use std::borrow::Cow;

use serde_json::Value;

use crate::ir::{Aggregate, Event, Format, Request, Upstream};
use crate::sse::SseEvent;

/// One outgoing stream frame. `event` is the SSE event name (also used as the
/// websocket message type for the Responses API).
#[derive(Debug, Clone)]
pub struct Frame {
    pub event: Option<Cow<'static, str>>,
    pub data: String,
}

impl Frame {
    pub fn data(data: impl Into<String>) -> Self {
        Self { event: None, data: data.into() }
    }
    pub fn named(event: &'static str, data: impl Into<String>) -> Self {
        Self { event: Some(Cow::Borrowed(event)), data: data.into() }
    }
    pub fn to_sse(&self) -> String {
        crate::sse::frame(self.event.as_deref(), &self.data)
    }
}

/// How an upstream event ends its stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Completed,
    /// The upstream stopped early, as at its output limit.
    Incomplete,
    Failed,
}

/// Decodes one upstream stream. Besides its IR events, each format knows which of its events end the stream, report a
/// failure, or may be held back before any output.
pub trait StreamParser: Send {
    fn feed(&mut self, ev: &SseEvent, out: &mut Vec<Event>);
    /// [`feed`](Self::feed) for an event whose JSON data is already parsed.
    fn feed_value(&mut self, event: Option<&str>, value: &Value, out: &mut Vec<Event>) {
        let ev = SseEvent { event: event.map(String::from), data: value.to_string() };
        self.feed(&ev, out);
    }
    /// Rewrites an event before it is decoded or relayed.
    fn normalize(&mut self, _ev: &mut SseEvent) -> crate::Result<()> {
        Ok(())
    }
    /// [`normalize`](Self::normalize) for an already-parsed JSON event. Returns whether `value` was mutated and needs
    /// re-serialization before relaying.
    fn normalize_value(&mut self, _event: Option<&str>, _raw_len: usize, _value: &mut Value) -> crate::Result<bool> {
        Ok(false)
    }
    /// How the event ends the stream, or `None` when more follow.
    fn end(&self, ev: &SseEvent) -> Option<End>;
    /// [`end`](Self::end) for an event whose data is already parsed, given with its SSE event name if it had one.
    fn end_value(&self, event: Option<&str>, value: &Value) -> Option<End>;
    /// Whether the event reports a failure. A failure need not end the stream.
    fn failed(&self, ev: &SseEvent) -> bool;
    /// [`failed`](Self::failed) for an already-parsed JSON event.
    fn failed_value(&self, event: Option<&str>, value: &Value) -> bool {
        let ev = SseEvent { event: event.map(String::from), data: value.to_string() };
        self.failed(&ev)
    }
    /// Whether an event before the first output may be held back, so that a later error can still go to another
    /// account. The list is closed: any other event, such as a server-side web search starting, may already have had
    /// effects upstream that another account would repeat. Reference: CLIProxyAPI isCodexBootstrapBufferableEvent.
    fn holdable(&self, ev: &SseEvent) -> bool;
    /// [`holdable`](Self::holdable) for an already-parsed JSON event.
    fn holdable_value(&self, event: Option<&str>, value: &Value) -> bool {
        let ev = SseEvent { event: event.map(String::from), data: value.to_string() };
        self.holdable(&ev)
    }
    /// The upstream's own final response in a terminal event, which a native client receives in place of one rendered
    /// from the IR, with the fields the IR does not model.
    fn response(&self, _ev: &SseEvent) -> Option<Value> {
        None
    }
    /// A provider whose final chunk has no explicit stream terminator can finish at EOF.
    fn eof(&self) -> Option<End> {
        None
    }
    /// The error body for a stream that ended before its terminal event after only empty events, when that is a
    /// model's empty answer and not a broken connection.
    fn empty_eof(&self) -> Option<Value> {
        None
    }
}

pub trait StreamRenderer: Send {
    fn push(&mut self, ev: &Event, out: &mut Vec<Frame>);
    fn finish(&mut self, out: &mut Vec<Frame>);
}

pub fn parse_request(format: Format, body: &Value) -> Result<Request, String> {
    match format {
        Format::Chat => chat::parse_request(body),
        Format::Claude => claude::parse_request(body),
        Format::Responses => responses::parse_request(body),
        Format::Gemini => Err(gemini::CLIENT_ONLY.into()),
    }
}

pub fn parser(format: Upstream) -> Box<dyn StreamParser> {
    match format {
        Upstream::Chat => Box::new(chat::Parser::default()),
        Upstream::Claude => Box::new(claude::Parser::default()),
        Upstream::Responses => Box::new(responses::Parser::default()),
        Upstream::Gemini => Box::new(gemini::Parser::default()),
    }
}

pub fn renderer(format: Format, model: &str, req: &Request) -> Box<dyn StreamRenderer> {
    let mut renderer: Box<dyn StreamRenderer> = match format {
        Format::Chat => Box::new(chat::Renderer::new(model, req.include_usage)),
        Format::Claude => Box::new(claude::Renderer::new(model)),
        Format::Responses => Box::new(responses::Renderer::new(model, req)),
        Format::Gemini => Box::new(gemini::Renderer::new(model)),
    };
    if req.json_text {
        renderer = Box::new(translate::JsonRenderer { inner: renderer, fenced: None, held: String::new() });
    }
    let needs_tool_restore = format == Format::Responses
        && req
            .responses_tools
            .identities
            .iter()
            .any(|(wire, identity)| wire != &identity.name || identity.namespace.is_some() || identity.search);
    if needs_tool_restore {
        Box::new(translate::ToolRenderer {
            inner: renderer,
            identities: req.responses_tools.identities.clone(),
            search_items: Default::default(),
        })
    } else if !req.tool_names.is_empty() {
        Box::new(translate::NameRenderer { inner: renderer, names: req.tool_names.clone() })
    } else {
        renderer
    }
}

pub fn render_full(format: Format, agg: &Aggregate, model: &str, req: &Request) -> Value {
    let renamed;
    let agg = if req.tool_names.is_empty() && !req.json_text {
        agg
    } else {
        let mut copy = agg.clone();
        for part in &mut copy.parts {
            match part {
                crate::ir::Part::ToolCall { name, .. } => {
                    if let Some(original) = req.tool_names.get(name) {
                        *name = original.clone();
                    }
                }
                crate::ir::Part::Text(text) if req.json_text => {
                    if let Some(unfenced) = translate::unfence(text) {
                        *text = unfenced;
                    }
                }
                _ => {}
            }
        }
        renamed = copy;
        &renamed
    };
    let mut value = match format {
        Format::Chat => chat::render_full(agg, model, req),
        Format::Claude => claude::render_full(agg, model),
        Format::Responses => responses::render_full(agg, model, req),
        Format::Gemini => gemini::render_full(agg, model),
    };
    if format == Format::Responses {
        translate::restore_tools(&mut value, &req.responses_tools.identities);
    }
    value
}

/// Marks a complete upstream body that is a failure in disguise, so that classification sees what the events say.
pub fn mark_failure(format: Upstream, body: &mut Value) {
    if format == Upstream::Gemini {
        gemini::mark_zero_output(body);
    }
}

/// Converts a complete (non-streaming) upstream JSON body into events.
pub fn full_to_events(format: Upstream, body: &Value) -> Vec<Event> {
    match format {
        Upstream::Chat => chat::full_to_events(body),
        Upstream::Claude => claude::full_to_events(body),
        Upstream::Responses => responses::full_to_events(body),
        Upstream::Gemini => gemini::full_to_events(body),
    }
}

/// Error body in the client's dialect. An input too long for the model is reported the way each client recognizes:
/// Codex by the `context_length_exceeded` code, which it does not retry, and Claude Code by a message starting "prompt
/// is too long". References: CLIProxyAPI 43f27e3a, ff9339fe, and LiteLLM exception_mapping_utils.
pub fn error_body(format: Format, status: u16, message: &str) -> Value {
    use serde_json::json;
    let overflow = matches!(status, 400 | 413 | 415 | 422) && context_overflow(message);
    match format {
        Format::Claude => {
            let message = if overflow && !message.to_ascii_lowercase().starts_with("prompt is too long") {
                format!("prompt is too long: {message}")
            } else {
                message.to_string()
            };
            json!({ "type": "error", "error": { "type": claude_error_type(status), "message": message } })
        }
        Format::Chat | Format::Responses => {
            let code = if overflow {
                json!("context_length_exceeded")
            } else if status == 403 && message == "error code: 1010" {
                json!("unauthorized_client")
            } else {
                json!(status)
            };
            json!({ "error": { "message": message, "type": openai_error_type(status), "code": code } })
        }
        Format::Gemini => json!({ "error": { "code": status, "message": message, "status": google_status(status) } }),
    }
}

/// The error body for an account refusal no retry fixes, such as a terms-of-service suspension: `code` names it,
/// `retryable` is false, and the appeal link rides in the message as well as its own field. Gemini clients get it
/// as Google's ErrorInfo. Reference: CLIProxyAPI BuildErrorResponseBodyWithError and
/// applyResponsesWebsocketTOSViolationDoc, commit 7d3e9b88.
pub fn denial_body(
    format: Format,
    status: u16,
    code: &str,
    reason: &str,
    message: &str,
    appeal_url: Option<&str>,
) -> Value {
    use serde_json::json;
    let message = match appeal_url {
        Some(url) if !message.contains(url) => format!("{message} (appeal: {url})"),
        _ => message.to_string(),
    };
    let mut body = match format {
        Format::Gemini => {
            let mut info = json!({"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":reason});
            if let Some(url) = appeal_url {
                info["metadata"] = json!({"appeal_url": url});
            }
            return json!({"error":{"code":status,"message":message,"status":google_status(status),"details":[info]}});
        }
        Format::Claude => json!({"type":"error","error":{"type":"permission_error","message":message,"code":code}}),
        Format::Chat | Format::Responses => {
            json!({"error":{"message":message,"type":"permission_error","code":code}})
        }
    };
    body["error"]["retryable"] = false.into();
    if let Some(url) = appeal_url {
        body["error"]["appeal_url"] = url.into();
    }
    body
}

/// Whether an upstream error says the input does not fit the model's context window, in Claude's, OpenAI's, or
/// Google's words. Reference: CLIProxyAPI ff9339fe, isGoogleInputTokenExceededMessage.
pub(crate) fn context_overflow(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.starts_with("prompt is too long")
        || ["context_length_exceeded", "exceeds the context window", "maximum context length"]
            .iter()
            .any(|phrase| message.contains(phrase))
        || google_input_token_exceeded(&message)
}

fn google_input_token_exceeded(lower: &str) -> bool {
    const PHRASE: &str = "input token count";
    let mut remaining = lower;
    while let Some(index) = remaining.find(PHRASE) {
        let mut rest = remaining[index + PHRASE.len()..].trim_start();
        if let Some(after_open) = rest.strip_prefix('(')
            && let Some(end) = after_open.find(')')
        {
            rest = after_open[end + 1..].trim_start();
        }
        if rest.starts_with("exceeds the maximum") {
            return true;
        }
        remaining = &remaining[index + PHRASE.len()..];
    }
    false
}

fn claude_error_type(status: u16) -> &'static str {
    match status {
        400 | 422 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        415 => "invalid_request_error",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

/// The google.rpc status name Gemini clients read beside the HTTP code.
fn google_status(status: u16) -> &'static str {
    match status {
        400 | 413 | 415 | 422 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        409 => "ABORTED",
        429 => "RESOURCE_EXHAUSTED",
        499 => "CANCELLED",
        501 => "UNIMPLEMENTED",
        503 | 529 => "UNAVAILABLE",
        504 => "DEADLINE_EXCEEDED",
        _ => "INTERNAL",
    }
}

fn openai_error_type(status: u16) -> &'static str {
    match status {
        400 | 404 | 413 | 415 | 422 => "invalid_request_error",
        401 | 403 => "authentication_error",
        429 => "rate_limit_exceeded",
        _ => "server_error",
    }
}

// ------------------------------------------------------------ small JSON helpers

pub(crate) fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut out = String::new();
            for it in items {
                let t = it.get("text").and_then(Value::as_str).or_else(|| it.as_str());
                if let Some(t) = t {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
            out
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub(crate) fn args_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "{}".into(),
        other => other.to_string(),
    }
}

/// A field that is missing or still empty.
pub(crate) fn blank(value: &Value) -> bool {
    value.is_null() || value == ""
}

/// A tool's parameter schema, or an empty object schema when it has none.
pub(crate) fn params_or_empty(v: &Value) -> Value {
    if v.is_object() { v.clone() } else { serde_json::json!({ "type": "object", "properties": {} }) }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::ir::{Event, Part, Sig};
    use crate::sse::SseEvent;

    fn sse(data: serde_json::Value) -> SseEvent {
        SseEvent { event: None, data: data.to_string() }
    }

    #[test]
    fn interleaved_tool_calls_reach_a_claude_client_one_block_at_a_time() {
        let mut renderer = claude::Renderer::new("gpt-5.4");
        let mut frames = Vec::new();
        for event in [
            Event::ToolStart { key: 0, id: "a".into(), name: "read".into() },
            Event::ToolStart { key: 1, id: "b".into(), name: "write".into() },
            Event::ToolArgs { key: 1, delta: "{\"b\":1}".into() },
            Event::ToolArgs { key: 0, delta: "{\"a\":".into() },
            Event::Text("between".into()),
            Event::ToolArgs { key: 0, delta: "1}".into() },
            Event::ToolEnd { key: 0 },
            Event::ToolEnd { key: 1 },
        ] {
            renderer.push(&event, &mut frames);
        }
        renderer.finish(&mut frames);
        let events: Vec<serde_json::Value> = frames.iter().map(|f| serde_json::from_str(&f.data).unwrap()).collect();
        let mut open: Option<u64> = None;
        let mut inputs = std::collections::BTreeMap::<u64, String>::new();
        for event in &events {
            let index = event["index"].as_u64();
            match event["type"].as_str() {
                Some("content_block_start") => {
                    assert!(open.is_none(), "{event} starts inside block {open:?}");
                    open = index;
                }
                Some("content_block_delta") => {
                    assert_eq!(index, open, "{event}");
                    if let Some(json) = event["delta"]["partial_json"].as_str() {
                        inputs.entry(index.unwrap()).or_default().push_str(json);
                    }
                }
                Some("content_block_stop") => open = None,
                _ => {}
            }
        }
        assert_eq!(inputs.values().cloned().collect::<Vec<_>>(), ["{\"a\":1}", "{\"b\":1}"]);
        assert!(events.iter().any(|event| event["delta"]["text"] == "between"));
    }

    #[test]
    fn a_token_limit_above_what_claude_can_write_is_lowered_to_it() {
        crate::models::learn(&[json!({"id":"claude-limit-test","max_completion_tokens":64000})]);
        let body = json!({"model":"m","max_output_tokens":100000,"input":"q"});
        let req = parse_request(Format::Responses, &body).unwrap();
        assert_eq!(claude::build_request(&req, "claude-limit-test")["max_tokens"], 64000);
    }

    #[test]
    fn chat_to_claude_orders_tool_results_and_drops_unsigned_thinking() {
        let body = json!({
            "model": "claude-opus-5-5",
            "reasoning_effort": "high",
            "messages": [
                { "role": "system", "content": "be brief" },
                { "role": "user", "content": "weather?" },
                { "role": "assistant", "content": null, "tool_calls": [
                    { "id": "call.1", "type": "function", "function": { "name": "get_weather", "arguments": "{\"city\":\"Paris\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "call.1", "content": "sunny" },
                { "role": "user", "content": "thanks" }
            ]
        });
        let req = parse_request(Format::Chat, &body).unwrap();
        let out = claude::build_request(&req, "claude-opus-5-5");
        assert_eq!(out["system"][0]["text"], "be brief");
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        // Tool ids are sanitized and the result leads the following user turn.
        assert_eq!(msgs[1]["content"][0]["id"], "call_1");
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "call_1");
        assert_eq!(msgs[2]["content"][1]["text"], "thanks");
        // Adaptive thinking accepts unsigned tool history without changing effort.
        assert_eq!(out["thinking"]["type"], "adaptive");
        assert_eq!(out["output_config"]["effort"], "high");
    }

    #[test]
    fn effort_maps_to_adaptive_or_budget_thinking() {
        // What Anthropic's model list reports about a model that only takes budgets.
        crate::models::learn(&[json!({
            "id": "claude-sonnet-4-5-20250929", "max_completion_tokens": 64000,
            "thinking": { "min": 1024, "max": 64000, "zero_allowed": true, "levels": [] }
        })]);
        let body =
            json!({ "model": "x", "reasoning_effort": "low", "messages": [{ "role": "user", "content": "hi" }] });
        let req = parse_request(Format::Chat, &body).unwrap();
        let adaptive = claude::build_request(&req, "claude-sonnet-5-5");
        assert_eq!(adaptive["thinking"]["type"], "adaptive");
        assert_eq!(adaptive["output_config"]["effort"], "low");
        let budget = claude::build_request(&req, "claude-sonnet-4-5-20250929");
        assert_eq!(budget["thinking"]["type"], "enabled");
        assert_eq!(budget["thinking"]["budget_tokens"], 1024);
    }

    #[test]
    fn reasoning_sent_only_on_the_finished_item_is_kept() {
        let item = json!({ "type": "reasoning", "id": "rs", "summary": [], "content": [{ "type": "reasoning_text", "text": "raw" }] });
        let mut p = parser(Upstream::Responses);
        let mut evs = Vec::new();
        for d in [
            json!({ "type": "response.created", "response": { "id": "r1" } }),
            json!({ "type": "response.output_item.done", "output_index": 0, "item": item }),
        ] {
            p.feed(&sse(d), &mut evs);
        }
        assert!(evs.iter().any(|event| matches!(event, Event::Reasoning(text) if text == "raw")));
        let full = full_to_events(Upstream::Responses, &json!({ "output": [item] }));
        assert!(full.iter().any(|event| matches!(event, Event::Reasoning(text) if text == "raw")));
    }

    #[test]
    fn codex_stream_aggregates_reasoning_text_and_tools() {
        let mut p = parser(Upstream::Responses);
        let mut evs = Vec::new();
        for d in [
            json!({ "type": "response.created", "response": { "id": "r1", "model": "gpt-6-astra" } }),
            json!({ "type": "response.reasoning_summary_part.added", "output_index": 0 }),
            json!({ "type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "think" }),
            json!({ "type": "response.output_item.done", "output_index": 0, "item": { "type": "reasoning", "id": "rs", "encrypted_content": "ENC" } }),
            json!({ "type": "response.output_text.delta", "output_index": 1, "delta": "hi" }),
            json!({ "type": "response.output_item.added", "output_index": 2, "item": { "type": "function_call", "call_id": "c1", "name": "f" } }),
            json!({ "type": "response.function_call_arguments.delta", "output_index": 2, "delta": "{\"a\":1}" }),
            json!({ "type": "response.output_item.done", "output_index": 2, "item": { "type": "function_call", "call_id": "c1", "name": "f", "arguments": "{\"a\":1}" } }),
            json!({ "type": "response.completed", "response": { "usage": { "input_tokens": 10, "input_tokens_details": { "cached_tokens": 4 }, "output_tokens": 5 } } }),
        ] {
            p.feed(&sse(d), &mut evs);
        }
        let mut agg = Aggregate::default();
        evs.iter().for_each(|e| agg.push(e));
        assert_eq!(agg.text(), "hi");
        assert_eq!(agg.reasoning_text(), "think");
        assert!(
            matches!(&agg.parts[0], Part::Reasoning { sig: Some(Sig::Codex(encrypted)), .. } if encrypted == "ENC")
        );
        assert!(matches!(&agg.parts[2], Part::ToolCall { args, .. } if args == "{\"a\":1}"));
        assert_eq!((agg.usage.input, agg.usage.cache_read, agg.usage.output), (6, 4, 5));
        assert_eq!(agg.finish_reason(), crate::ir::Finish::ToolCalls);
    }

    #[test]
    fn codex_commentary_is_reasoning_of_its_own_before_the_answer() {
        let commentary = |text: &str| json!({ "type": "message", "phase": "commentary", "content": [{ "type": "output_text", "text": text }] });
        let answer = json!({ "type": "message", "phase": "final_answer", "content": [{ "type": "output_text", "text": "done" }] });
        let mut p = parser(Upstream::Responses);
        let mut evs = Vec::new();
        for d in [
            json!({ "type": "response.created", "response": { "id": "r1" } }),
            json!({ "type": "response.output_item.added", "output_index": 0, "item": { "type": "message", "phase": "commentary", "content": [] } }),
            json!({ "type": "response.output_text.delta", "output_index": 0, "delta": "I'll check." }),
            json!({ "type": "response.output_item.done", "output_index": 0, "item": commentary("I'll check.") }),
            json!({ "type": "response.reasoning_summary_text.delta", "output_index": 1, "delta": "think" }),
            json!({ "type": "response.output_item.done", "output_index": 1, "item": { "type": "reasoning", "encrypted_content": "ENC" } }),
            json!({ "type": "response.output_item.done", "output_index": 2, "item": commentary("Found it.") }),
            json!({ "type": "response.output_item.done", "output_index": 3, "item": answer }),
            json!({ "type": "response.completed", "response": {} }),
        ] {
            p.feed(&sse(d), &mut evs);
        }
        let mut agg = Aggregate::default();
        evs.iter().for_each(|e| agg.push(e));
        assert_eq!(agg.text(), "done");
        assert!(matches!(&agg.parts[0], Part::Reasoning { text, sig: Some(Sig::Commentary) } if text == "I'll check."));
        assert!(matches!(&agg.parts[1], Part::Reasoning { text, sig: Some(Sig::Codex(_)) } if text == "think"));
        assert!(matches!(&agg.parts[2], Part::Reasoning { text, sig: Some(Sig::Commentary) } if text == "Found it."));

        // A Claude client sees separate thinking blocks, and only the reasoning item's is signed.
        let mut r = renderer(Format::Claude, "gpt-6-astra", &Request::default());
        let mut frames = Vec::new();
        evs.iter().for_each(|e| r.push(e, &mut frames));
        r.finish(&mut frames);
        let values = frames.iter().filter_map(|f| serde_json::from_str::<serde_json::Value>(&f.data).ok());
        let starts = values.filter(|v| v["type"] == "content_block_start").count();
        assert_eq!(starts, 4);

        let full = full_to_events(Upstream::Responses, &json!({ "output": [commentary("I'll check."), answer] }));
        let mut agg = Aggregate::default();
        full.iter().for_each(|e| agg.push(e));
        assert_eq!((agg.reasoning_text().as_str(), agg.text().as_str()), ("I'll check.", "done"));
    }

    #[test]
    fn codex_reasoning_round_trips_through_claude_clients() {
        // Render a Codex signature to a Claude client...
        let req = Request::default();
        let mut r = renderer(Format::Claude, "gpt-6-astra", &req);
        let mut frames = Vec::new();
        r.push(&Event::Reasoning("t".into()), &mut frames);
        r.push(&Event::ReasoningSig(Sig::Codex("ENC".into())), &mut frames);
        r.finish(&mut frames);
        let sig = frames
            .iter()
            .filter_map(|f| serde_json::from_str::<serde_json::Value>(&f.data).ok())
            .find_map(|v| v["delta"]["signature"].as_str().map(String::from))
            .unwrap();
        // ...and parse it back when the client replays the conversation.
        let body = json!({ "model": "gpt-6-astra", "messages": [
            { "role": "user", "content": "q" },
            { "role": "assistant", "content": [{ "type": "thinking", "thinking": "t", "signature": sig }, { "type": "text", "text": "a" }] },
            { "role": "user", "content": "q2" }
        ]});
        let parsed = parse_request(Format::Claude, &body).unwrap();
        let out = responses::build_request(&parsed, "gpt-6-astra");
        let reasoning = out["input"].as_array().unwrap().iter().find(|i| i["type"] == "reasoning").unwrap();
        assert_eq!(reasoning["encrypted_content"], "ENC");
    }

    #[test]
    fn responses_renderer_emits_a_complete_sequence() {
        let req = Request::default();
        let mut r = renderer(Format::Responses, "m", &req);
        let mut frames = Vec::new();
        for ev in [
            Event::Text("hel".into()),
            Event::Text("lo".into()),
            Event::ToolStart { key: 0, id: "c1".into(), name: "f".into() },
            Event::ToolArgs { key: 0, delta: "{}".into() },
        ] {
            r.push(&ev, &mut frames);
        }
        r.finish(&mut frames);
        let kinds: Vec<_> = frames.iter().map(|f| f.event.clone().unwrap().into_owned()).collect();
        assert_eq!(kinds.first().unwrap(), "response.created");
        assert_eq!(kinds.last().unwrap(), "response.completed");
        let done: serde_json::Value = serde_json::from_str(&frames.last().unwrap().data).unwrap();
        let output = done["response"]["output"].as_array().unwrap();
        assert_eq!(output[0]["content"][0]["text"], "hello");
        assert_eq!(output[1]["call_id"], "c1");
        // Sequence numbers are strictly increasing.
        let seqs: Vec<u64> = frames
            .iter()
            .map(|f| serde_json::from_str::<serde_json::Value>(&f.data).unwrap()["sequence_number"].as_u64().unwrap())
            .collect();
        assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1));
    }

    #[test]
    fn model_suffix_parsing() {
        use crate::thinking::{Level, Thinking, split_suffix};
        assert_eq!(split_suffix("gpt-6-astra(high)"), ("gpt-6-astra".into(), Some(Thinking::Level(Level::High))));
        assert_eq!(split_suffix("claude-opus-4-1(8000)"), ("claude-opus-4-1".into(), Some(Thinking::Budget(8000))));
        assert_eq!(split_suffix("plain"), ("plain".into(), None));
    }
}
