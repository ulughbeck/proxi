//! OpenAI Chat Completions.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::{Frame, StreamRenderer, args_string, openai, params_or_empty, text_of};
use crate::ir::*;
use crate::thinking::Thinking;

// ------------------------------------------------------------------ request in

pub fn parse_request(v: &Value) -> Result<Request, String> {
    let mut req = Request {
        include_usage: v["stream_options"]["include_usage"].as_bool().unwrap_or(false),
        max_tokens: v["max_completion_tokens"].as_u64().or_else(|| v["max_tokens"].as_u64()),
        temperature: v["temperature"].as_f64(),
        top_p: v["top_p"].as_f64(),
        parallel_tool_calls: v["parallel_tool_calls"].as_bool(),
        ..Default::default()
    };
    // Claude rejects empty stop sequences. Reference: CLIProxyAPI 36c837c6.
    match &v["stop"] {
        Value::String(s) if !s.is_empty() => req.stop.push(s.clone()),
        Value::Array(a) => {
            req.stop.extend(a.iter().filter_map(|s| s.as_str().filter(|s| !s.is_empty()).map(String::from)));
        }
        _ => {}
    }
    if let Some(budget) = v["reasoning"]["max_tokens"].as_u64() {
        req.thinking = Some(Thinking::Budget(budget.min(u32::MAX as u64) as u32));
    }
    if let Some(effort) = v["reasoning_effort"].as_str().or_else(|| v["reasoning"]["effort"].as_str()) {
        req.thinking = Thinking::from_effort(effort);
    }
    // Lower-precedence fallback for Google SDK clients sending thinking_config through extra_body.
    // Reference: CLIProxyAPI ffa55112, extractOpenAIGoogleThinkingFields.
    if req.thinking.is_none() {
        req.thinking = google_extra_thinking(v);
    }
    req.response_format = match v["response_format"]["type"].as_str() {
        Some("json_object") => Some(ResponseFormat::JsonObject),
        Some("json_schema") => {
            let js = &v["response_format"]["json_schema"];
            Some(ResponseFormat::JsonSchema {
                name: js["name"].as_str().unwrap_or("response").to_string(),
                schema: js["schema"].clone(),
                strict: js["strict"].as_bool().unwrap_or(false),
            })
        }
        _ => None,
    };

    let messages = v["messages"].as_array().ok_or("`messages` must be an array")?;
    for m in messages {
        match m["role"].as_str().unwrap_or("user") {
            // Only the leading instructions are the system prompt; later ones keep their place.
            "system" | "developer" if req.messages.is_empty() => {
                openai::parse_system(&m["content"], &mut req);
            }
            "system" | "developer" => {
                req.messages.push(Message { role: Role::System, parts: content_parts(&m["content"]) })
            }
            "assistant" => {
                let mut parts = Vec::new();
                for key in ["reasoning_content", "reasoning"] {
                    if let Some(r) = m[key].as_str().filter(|s| !s.is_empty()) {
                        parts.push(Part::Reasoning { text: r.to_string(), sig: None });
                        break;
                    }
                }
                if let Some(details) = m["reasoning_details"].as_array().filter(|details| !details.is_empty()) {
                    parts.push(Part::Reasoning { text: String::new(), sig: Some(Sig::Chat(details.clone())) });
                }
                let content = content_parts(&m["content"]);
                if openai::has_breakpoints(&content) {
                    parts.extend(content);
                } else {
                    let text = text_of(&m["content"]);
                    if !text.is_empty() {
                        parts.push(Part::Text(text));
                    }
                }
                if let Some(refusal) = m["refusal"].as_str().filter(|text| !text.is_empty()) {
                    parts.push(Part::Text(refusal.into()));
                }
                for tc in m["tool_calls"].as_array().into_iter().flatten() {
                    let id = tc["id"].as_str().unwrap_or_default().to_string();
                    if tc["type"] == "custom" {
                        // A custom call carries raw input, which the tool takes inside a JSON object.
                        let call = custom_definition(tc);
                        parts.push(Part::ToolCall {
                            id,
                            name: call["name"].as_str().unwrap_or_default().to_string(),
                            args: json!({ "input": call["input"].as_str().unwrap_or_default() }).to_string(),
                        });
                        continue;
                    }
                    let f = &tc["function"];
                    parts.push(Part::ToolCall {
                        id,
                        name: f["name"].as_str().unwrap_or_default().to_string(),
                        args: args_string(&f["arguments"]),
                    });
                }
                req.messages.push(Message { role: Role::Assistant, parts });
            }
            "tool" | "function" => {
                let id = m["tool_call_id"].as_str().or_else(|| m["name"].as_str()).unwrap_or_default();
                req.messages.push(Message {
                    role: Role::User,
                    parts: vec![Part::ToolResult {
                        id: id.to_string(),
                        content: content_parts(&m["content"]),
                        is_error: false,
                    }],
                });
            }
            _ => req.messages.push(Message { role: Role::User, parts: content_parts(&m["content"]) }),
        }
    }
    req.messages = openai::merge_turns(req.messages);

    for t in v["tools"].as_array().into_iter().flatten() {
        if t["type"] == "custom" {
            // The same wrapper as a Responses custom tool. Reference: CLIProxyAPI 2443e883, `customToolDefinition`.
            let mut flat = custom_definition(t).clone();
            flat["type"] = "custom".into();
            if let Ok(parsed) = super::responses::parse_request(&json!({ "tools": [flat] })) {
                req.tools.extend(parsed.tools);
                req.custom_tools.extend(parsed.custom_tools);
            }
            continue;
        }
        let f = if t["type"] == "function" { &t["function"] } else { t };
        if let Some(name) = f["name"].as_str() {
            req.tools.push(Tool {
                name: name.to_string(),
                description: f["description"].as_str().unwrap_or_default().to_string(),
                parameters: params_or_empty(&f["parameters"]),
                strict: f["strict"] == true,
            });
        }
    }
    req.tool_choice = openai::parse_tool_choice(&v["tool_choice"], |o| match o.get("type").and_then(Value::as_str) {
        Some("custom") => o.get("custom").and_then(|custom| custom.get("name")).or_else(|| o.get("name"))?.as_str(),
        _ => o.get("function")?["name"].as_str(),
    })?;
    openai::keep_allowed(&mut req.tools, &mut req.web_search, &v["tool_choice"]);
    Ok(req)
}

/// Reads Google's `thinking_config` / `thinkingConfig` nested under `extra_body.google`,
/// `extra_body.extra_body.google`, or top-level `google`. Reference: CLIProxyAPI ffa55112.
fn google_extra_thinking(body: &Value) -> Option<Thinking> {
    let candidates = [&body["extra_body"]["google"], &body["extra_body"]["extra_body"]["google"], &body["google"]];
    for google in candidates {
        let Some(google) = google.as_object() else { continue };
        for key in ["thinking_config", "thinkingConfig"] {
            let Some(config) = google.get(key).and_then(Value::as_object) else { continue };
            for level_key in ["thinking_level", "thinkingLevel"] {
                if let Some(thinking) = config.get(level_key).and_then(Value::as_str).and_then(Thinking::from_effort) {
                    return Some(thinking);
                }
            }
            for budget_key in ["thinking_budget", "thinkingBudget"] {
                if let Some(budget) = config.get(budget_key).and_then(Value::as_i64) {
                    return Some(match budget {
                        ..=-1 => Thinking::Auto,
                        0 => Thinking::Off,
                        n => Thinking::Budget(n.min(u32::MAX as i64) as u32),
                    });
                }
            }
        }
    }
    None
}

/// Chat nests a custom tool under `custom`; the Responses shape is flat. Reference: CLIProxyAPI 2443e883.
pub(super) fn custom_definition(tool: &Value) -> &Value {
    if tool["custom"].is_object() { &tool["custom"] } else { tool }
}

fn content_parts(v: &Value) -> Vec<Part> {
    match v {
        Value::String(s) => vec![Part::Text(s.clone())],
        Value::Array(items) => openai::blocks(items, |it| match it["type"].as_str() {
            Some("text") | Some("input_text") => it["text"].as_str().map(|t| Part::Text(t.to_string())),
            Some("input_audio") => openai::audio(it),
            Some("file") => crate::document::Document::from_openai(&it["file"]).map(Part::Document),
            Some("image_url") => it["image_url"]["url"]
                .as_str()
                .or_else(|| it["image_url"].as_str())
                .map(|url| Part::Image(Image::from_url(url))),
            _ => it.as_str().map(|t| Part::Text(t.to_string())),
        }),
        Value::Null => vec![],
        other => vec![Part::Text(other.to_string())],
    }
}

// ------------------------------------------------------------- stream renderer

pub struct Renderer {
    id: String,
    model: String,
    created: i64,
    include_usage: bool,
    sent_role: bool,
    /// Calls by event key: their index and whether any arguments were sent.
    tools: HashMap<usize, (usize, bool)>,
    usage: Usage,
    finish: Option<Finish>,
    errored: bool,
}

impl Renderer {
    pub fn new(model: &str, include_usage: bool) -> Self {
        Self {
            id: new_id("chatcmpl-"),
            model: model.to_string(),
            created: now_secs(),
            include_usage,
            sent_role: false,
            tools: HashMap::new(),
            usage: Usage::default(),
            finish: None,
            errored: false,
        }
    }

    fn chunk(&mut self, mut delta: Map<String, Value>, finish: Option<&str>) -> Frame {
        if !self.sent_role {
            self.sent_role = true;
            delta.insert("role".into(), "assistant".into());
        }
        Frame::data(
            json!({
                "id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model,
                "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
            })
            .to_string(),
        )
    }
}

fn delta(k: &str, v: Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(k.into(), v);
    m
}

fn finish_str(f: Finish) -> &'static str {
    match f {
        Finish::Stop | Finish::Pause => "stop",
        Finish::Length | Finish::ContextExceeded => "length",
        Finish::ToolCalls => "tool_calls",
        Finish::Filter => "content_filter",
    }
}

impl Renderer {
    /// A call that ends without arguments takes none; Chat clients expect `{}` rather than an empty string.
    fn end_tool(&mut self, key: usize, out: &mut Vec<Frame>) {
        if let Some((idx, false)) = self.tools.get(&key).copied() {
            self.tools.insert(key, (idx, true));
            let f = self.chunk(delta("tool_calls", json!([{ "index": idx, "function": { "arguments": "{}" } }])), None);
            out.push(f);
        }
    }
}

fn usage_json(u: &Usage) -> Value {
    json!({
        "prompt_tokens": u.prompt_total(),
        "completion_tokens": u.output,
        "total_tokens": u.prompt_total() + u.output,
        "prompt_tokens_details": { "cached_tokens": u.cache_read },
        "completion_tokens_details": { "reasoning_tokens": u.reasoning },
    })
}

impl StreamRenderer for Renderer {
    fn push(&mut self, ev: &Event, out: &mut Vec<Frame>) {
        match ev {
            Event::Text(t) => {
                let f = self.chunk(delta("content", t.as_str().into()), None);
                out.push(f);
            }
            Event::Refusal(t) => {
                let f = self.chunk(delta("refusal", t.as_str().into()), None);
                out.push(f);
            }
            Event::Reasoning(t) => {
                let f = self.chunk(delta("reasoning_content", t.as_str().into()), None);
                out.push(f);
            }
            Event::ToolStart { key, id, name } => {
                let idx = self.tools.len();
                self.tools.insert(*key, (idx, false));
                let f = self.chunk(
                    delta(
                        "tool_calls",
                        json!([{ "index": idx, "id": id, "type": "function", "function": { "name": name, "arguments": "" } }]),
                    ),
                    None,
                );
                out.push(f);
            }
            Event::ToolArgs { key, delta: d } => {
                if let Some((idx, _)) = self.tools.get(key).copied()
                    && !d.is_empty()
                {
                    self.tools.insert(*key, (idx, true));
                    let f = self
                        .chunk(delta("tool_calls", json!([{ "index": idx, "function": { "arguments": d } }])), None);
                    out.push(f);
                }
            }
            Event::ToolEnd { key } => self.end_tool(*key, out),
            Event::Image { mime, data } => {
                // OpenRouter-style image output.
                let img =
                    json!([{ "type": "image_url", "image_url": { "url": format!("data:{mime};base64,{data}") } }]);
                let f = self.chunk(delta("images", img), None);
                out.push(f);
            }
            Event::Usage(u) => self.usage.merge(u),
            Event::Finish(f) => self.finish = Some(*f),
            Event::Error { status, message } => {
                self.errored = true;
                out.push(Frame::data(super::error_body(crate::ir::Format::Chat, *status, message).to_string()));
            }
            Event::ReasoningSig(Sig::Chat(details)) => {
                let frame = self.chunk(delta("reasoning_details", json!(details)), None);
                out.push(frame);
            }
            Event::ReasoningSig(_) | Event::ReasoningEnd | Event::RedactedReasoning(_) | Event::WebSearch(_) => {}
        }
    }

    fn finish(&mut self, out: &mut Vec<Frame>) {
        if self.errored {
            out.push(Frame::data("[DONE]"));
            return;
        }
        let mut keys: Vec<usize> = self.tools.keys().copied().collect();
        keys.sort_unstable();
        for key in keys {
            self.end_tool(key, out);
        }
        let finish = Finish::settle(self.finish, !self.tools.is_empty());
        let frame = self.chunk(Map::new(), Some(finish_str(finish)));
        out.push(frame);
        if self.include_usage {
            out.push(Frame::data(
                json!({
                    "id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model,
                    "choices": [], "usage": usage_json(&self.usage)
                })
                .to_string(),
            ));
        }
        out.push(Frame::data("[DONE]"));
    }
}

pub fn render_full(agg: &Aggregate, model: &str, req: &Request) -> Value {
    let mut msg = json!({ "role": "assistant", "content": Value::Null });
    let text = agg.text();
    if !text.is_empty() {
        msg["content"] = text.into();
    }
    let refusal = agg.refusal_text();
    if !refusal.is_empty() {
        msg["refusal"] = refusal.into();
    }
    let reasoning = agg.reasoning_text();
    if !reasoning.is_empty() {
        msg["reasoning_content"] = reasoning.into();
    }
    let details: Vec<Value> = agg
        .parts
        .iter()
        .filter_map(|part| match part {
            Part::Reasoning { sig: Some(Sig::Chat(details)), .. } => Some(details.as_slice()),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect();
    if !details.is_empty() {
        msg["reasoning_details"] = details.into();
    }
    let calls: Vec<Value> = agg
        .parts
        .iter()
        .filter_map(|p| match p {
            // A custom tool takes raw input. A streamed chunk has no shape for one, so the stream keeps `function`.
            // CLIProxyAPI answers with `function` in both.
            Part::ToolCall { id, name, args, .. } if req.custom_tools.contains_key(name) => Some(json!({
                "id": id, "type": "custom", "custom": { "name": name, "input": super::responses::custom_input(args) }
            })),
            Part::ToolCall { id, name, args, .. } => Some(json!({
                "id": id, "type": "function", "function": { "name": name, "arguments": if args.is_empty() { "{}" } else { args } }
            })),
            _ => None,
        })
        .collect();
    if !calls.is_empty() {
        msg["tool_calls"] = Value::Array(calls);
    }
    let images: Vec<Value> = agg
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::Image(i) => Some(json!({ "type": "image_url", "image_url": { "url": i.to_url() } })),
            _ => None,
        })
        .collect();
    if !images.is_empty() {
        msg["images"] = Value::Array(images);
    }
    json!({
        "id": new_id("chatcmpl-"),
        "object": "chat.completion",
        "created": now_secs(),
        "model": model,
        "choices": [{ "index": 0, "message": msg, "finish_reason": finish_str(agg.finish_reason()) }],
        "usage": usage_json(&agg.usage),
    })
}

// --------------------------------------------------------------- upstream out

/// Reference: CLIProxyAPI OpenAICompatExecutor, commit 9717e325.
pub fn build_request(req: &Request, model: &str) -> Value {
    fn content(parts: &[Part]) -> Vec<Value> {
        parts
            .iter()
            .filter_map(|part| match part {
                Part::Text(text) | Part::Refusal(text) => Some(json!({"type":"text","text":text})),
                Part::Audio { data, format } => Some(openai::audio_part(data, format)),
                Part::Image(image) => Some(json!({"type":"image_url","image_url":{"url":image.to_url()}})),
                Part::Document(document) => {
                    let mut file = document.openai();
                    file.as_object_mut().expect("file object").remove("type");
                    Some(json!({"type":"file","file":file}))
                }
                Part::WebSearch(search) => Some(json!({"type":"text","text":search.text()})),
                _ => None,
            })
            .collect()
    }
    // Reference: CLIProxyAPI ShouldNormalizeOpenAIToolResultsForModel. Unknown capabilities keep images.
    let omit_images = crate::models::with(model, |entry| {
        entry["input_modalities"]
            .as_array()
            .is_some_and(|inputs| !inputs.is_empty() && !inputs.iter().any(|kind| kind == "image"))
    })
    .unwrap_or(false);
    let mut messages = Vec::new();
    for system in &req.system {
        messages.push(json!({"role":"system","content":system}));
    }
    for message in &req.messages {
        let role = match message.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::System => "system",
        };
        let mut wire = json!({"role":role,"content":content(&message.parts)});
        let mut calls = Vec::new();
        let mut details = Vec::new();
        let mut reasoning = String::new();
        for part in &message.parts {
            match part {
                Part::ToolCall { id, name, args } => {
                    calls.push(json!({"id":id,"type":"function","function":{"name":name,"arguments":args}}))
                }
                Part::Reasoning { text, sig } => {
                    reasoning.push_str(text);
                    if let Some(Sig::Chat(values)) = sig {
                        details.extend(values.iter().cloned());
                    }
                }
                _ => {}
            }
        }
        if !calls.is_empty() {
            wire["tool_calls"] = calls.into();
        }
        if !details.is_empty() {
            wire["reasoning_details"] = details.into();
        } else if !reasoning.is_empty() {
            wire["reasoning_content"] = reasoning.into();
        }
        // Chat tool messages carry only text, so tool-result images and files follow in a user message.
        // Reference: CLIProxyAPI insertRelayedToolMediaMessages, commit d039fe22.
        let mut relayed = Vec::new();
        let mut outputs = 0;
        for part in &message.parts {
            if let Part::ToolResult { id, content: parts, .. } = part {
                let (text, media): (Vec<_>, Vec<_>) = content(parts)
                    .into_iter()
                    .map(|item| {
                        if omit_images && item["type"] == "image_url" {
                            json!({"type":"text","text":"[image omitted: unsupported by upstream]"})
                        } else {
                            item
                        }
                    })
                    .partition(|item| item["type"] == "text");
                let text = text.iter().filter_map(|item| item["text"].as_str()).collect::<Vec<_>>().join("\n");
                let text =
                    if text.trim().is_empty() && !media.is_empty() { relay_text(media.iter()).1.into() } else { text };
                messages.push(json!({"role":"tool","tool_call_id":id,"content":text}));
                outputs += 1;
                if !media.is_empty() {
                    relayed.push((id, media));
                }
            }
        }
        if !relayed.is_empty() {
            let all = relayed.iter().flat_map(|(_, media)| media.iter());
            let mut items = vec![json!({"type":"text","text":relay_text(all).0})];
            let labels = relayed.len() > 1 || outputs > 1;
            for (id, media) in relayed {
                if labels && !id.is_empty() {
                    items.push(json!({"type":"text","text":format!("Tool call {id}:")}));
                }
                items.extend(media);
            }
            // Only a user turn of non-blank text absorbs the relay; one with its own media keeps it separate.
            let parts = wire["content"].as_array_mut().expect("content array");
            let text_only = parts.iter().all(|item| item["type"] == "text")
                && parts.iter().any(|item| item["text"].as_str().is_some_and(|text| !text.trim().is_empty()));
            if message.role == Role::User && text_only {
                items.append(parts);
                *parts = items;
            } else {
                messages.push(json!({"role":"user","content":items}));
            }
        }
        if wire["content"].as_array().is_some_and(Vec::is_empty) {
            if message.role != Role::Assistant {
                continue;
            }
            // Some Chat upstreams reject an assistant message without content, even when it carries tool calls.
            // Reference: CLIProxyAPI ConvertClaudeRequestToOpenAI, commit b6ba51bc.
            wire["content"] = "".into();
        }
        messages.push(wire);
    }
    let mut out = json!({"model":model,"messages":messages,"stream":true,"stream_options":{"include_usage":true}});
    if let Some(value) = req.max_tokens {
        out["max_tokens"] = value.into();
    }
    if let Some(value) = req.temperature {
        out["temperature"] = value.into();
    }
    if let Some(value) = req.top_p {
        out["top_p"] = value.into();
    }
    if let Some(value) = req.parallel_tool_calls {
        out["parallel_tool_calls"] = value.into();
    }
    if !req.stop.is_empty() {
        out["stop"] = json!(req.stop);
    }
    if !req.tools.is_empty() {
        out["tools"] = req.tools.iter().map(|tool| json!({"type":"function","function":{"name":tool.name,"description":tool.description,"parameters":tool.parameters,"strict":tool.strict}})).collect();
        out["tool_choice"] = match &req.tool_choice {
            ToolChoice::Auto => json!("auto"),
            ToolChoice::None => json!("none"),
            ToolChoice::Required => json!("required"),
            ToolChoice::Tool(name) => json!({"type":"function","function":{"name":name}}),
        };
    }
    if let Some(format) = &req.response_format {
        out["response_format"] = match format {
            ResponseFormat::JsonObject => json!({"type":"json_object"}),
            ResponseFormat::JsonSchema { name, schema, strict } => {
                json!({"type":"json_schema","json_schema":{"name":name,"schema":schema,"strict":strict}})
            }
        };
    }
    if let Some(thinking) = req.thinking {
        crate::thinking::write(Upstream::Chat, &mut out, thinking, model);
    }
    out
}

/// The relay notice and the tool message's stand-in text for relayed tool media.
/// Reference: CLIProxyAPI responsesToolResultRelayNoticeText and responsesToolResultRelayPlaceholder, commit d039fe22.
fn relay_text<'a>(mut media: impl Iterator<Item = &'a Value> + Clone) -> (&'static str, &'static str) {
    let image = media.clone().any(|item| item["type"] == "image_url");
    let file = media.any(|item| item["type"] == "file");
    match (image, file) {
        (false, true) => (
            "Documents returned by the preceding tool call(s):",
            "[Tool returned document content; the documents follow in the next user message.]",
        ),
        (true, true) => (
            "Media returned by the preceding tool call(s):",
            "[Tool returned media content; the attachments follow in the next user message.]",
        ),
        _ => (
            "Images returned by the preceding tool call(s):",
            "[Tool returned image content; the images follow in the next user message.]",
        ),
    }
}

fn finish_of(value: &str) -> Finish {
    match value {
        "length" => Finish::Length,
        "tool_calls" | "function_call" => Finish::ToolCalls,
        "content_filter" => Finish::Filter,
        _ => Finish::Stop,
    }
}

fn read_usage(value: &Value) -> Usage {
    let read = value["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0);
    let write = value["prompt_tokens_details"]["cache_write_tokens"].as_u64().unwrap_or(0);
    Usage {
        input: value["prompt_tokens"].as_u64().unwrap_or(0).saturating_sub(read).saturating_sub(write),
        output: value["completion_tokens"].as_u64().unwrap_or(0),
        cache_read: read,
        cache_write: write,
        reasoning: value["completion_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or(0),
    }
}

#[derive(Default)]
pub struct Parser {
    custom_patch: bool,
    terminal: Option<super::End>,
    failed: bool,
    tools: std::collections::BTreeMap<usize, ToolStream>,
    details: Vec<Value>,
    details_sent: bool,
}

#[derive(Default)]
struct ToolStream {
    id: String,
    name: String,
    arguments: String,
    sent: usize,
    started: bool,
    ended: bool,
    conflict: bool,
}

/// Reads typed content parts in order. Unknown part types are dropped.
/// Reference: CLIProxyAPI 6044c5d1, `extractOpenAIContentPartThinkingText` and `appendOpenAINonStreamingMessageContent`.
fn response_parts(parts: &[Value], out: &mut Vec<Event>) {
    for part in parts {
        let (text, make): (&str, fn(String) -> Event) = match part {
            Value::String(text) => (text, Event::Text),
            Value::Object(_) => match part["type"].as_str() {
                Some("text") => (part["text"].as_str().unwrap_or_default(), Event::Text),
                Some("thinking" | "reasoning") => {
                    let text = ["thinking", "reasoning", "reasoning_content", "text"]
                        .iter()
                        .find_map(|field| reasoning_text(&part[*field]))
                        .unwrap_or_default();
                    (text, Event::Reasoning)
                }
                _ => continue,
            },
            _ => continue,
        };
        if !text.is_empty() {
            out.push(make(text.into()));
        }
    }
}

/// A reasoning field is a string, or an object with a nested `text` or `summary`.
fn reasoning_text(value: &Value) -> Option<&str> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text),
        Value::Object(_) => ["text", "summary", "thinking"].iter().find_map(|key| reasoning_text(&value[*key])),
        _ => None,
    }
}

// Reference: CLIProxyAPI recoverBareApplyPatch. Each file and each update hunk must be complete.
fn bare_patch(input: &str) -> bool {
    let mut lines = input.lines().peekable();
    if lines.next() != Some("*** Begin Patch") {
        return false;
    }
    let named = |line: &str, prefix: &str| line.strip_prefix(prefix).is_some_and(|s| !s.trim().is_empty());
    lines.next_if(|line| named(line, "*** Environment ID: "));
    let mut files = false;
    while let Some(line) = lines.next() {
        if line == "*** End Patch" {
            return files && lines.next().is_none();
        }
        files = true;
        if named(line, "*** Delete File: ") {
            continue;
        }
        if named(line, "*** Add File: ") {
            if lines.next_if(|l| l.starts_with('+')).is_none() {
                return false;
            }
            while lines.next_if(|l| l.starts_with('+')).is_some() {}
            continue;
        }
        if !named(line, "*** Update File: ") {
            return false;
        }
        lines.next_if(|l| named(l, "*** Move to: "));
        loop {
            lines.next_if(|l| *l == "@@" || l.starts_with("@@ "));
            if lines.next_if(|l| l.starts_with(['+', '-', ' '])).is_none() {
                return false;
            }
            while lines.next_if(|l| l.starts_with(['+', '-', ' '])).is_some() {}
            if !lines.peek().is_some_and(|l| *l == "@@" || l.starts_with("@@ ")) {
                break;
            }
        }
        lines.next_if_eq(&"*** End of File");
    }
    false
}

impl Parser {
    pub(crate) fn for_request(request: &Request) -> Self {
        Self {
            custom_patch: request.custom_tools.contains_key("apply_patch")
                && request.tools.iter().filter(|tool| tool.name == "apply_patch").count() == 1,
            ..Self::default()
        }
    }

    // Reference: CLIProxyAPI eaa49395. Only a complete response can establish that the patch has no trailing fragments.
    fn finish_patches(&mut self, out: &mut Vec<Event>) {
        if !self.custom_patch || self.failed {
            return;
        }
        for tool in self.tools.values() {
            if tool.name != "apply_patch" || tool.ended {
                continue;
            }
            let args = tool.arguments.trim();
            let reason = if self.terminal != Some(super::End::Completed) {
                "incomplete response"
            } else if !tool.started
                || tool.conflict
                || self.tools.values().filter(|other| other.id == tool.id).count() != 1
            {
                "conflicting call identity"
            } else if bare_patch(args) {
                continue;
            } else {
                "invalid patch"
            };
            tracing::warn!(reason, bytes = args.len(), "Rejected upstream apply_patch arguments");
            self.failed = true;
            out.push(Event::Error {
                status: 502,
                message: "Invalid apply_patch tool arguments received from upstream.".into(),
            });
            return;
        }
        for (&key, tool) in &mut self.tools {
            if tool.name == "apply_patch" && !tool.ended {
                out.push(Event::ToolArgs {
                    key,
                    delta: serde_json::json!({"input":tool.arguments.trim()}).to_string(),
                });
                out.push(Event::ToolEnd { key });
                tool.ended = true;
            }
        }
    }

    fn flush_details(&mut self, out: &mut Vec<Event>) {
        if !self.details_sent && !self.details.is_empty() {
            out.push(Event::ReasoningSig(Sig::Chat(self.details.clone())));
            self.details_sent = true;
        }
    }
    fn value(&mut self, value: &Value, out: &mut Vec<Event>) {
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            self.failed = true;
            out.push(Event::Error {
                status: error["code"]
                    .as_u64()
                    .and_then(|code| u16::try_from(code).ok())
                    .filter(|code| (400..600).contains(code))
                    .unwrap_or(502),
                message: error["message"].as_str().unwrap_or("Chat upstream error").into(),
            });
            return;
        }
        if value["usage"].is_object() {
            out.push(Event::Usage(read_usage(&value["usage"])));
        }
        let Some(choice) = value["choices"].as_array().and_then(|choices| choices.first()) else { return };
        let delta = choice.get("delta").or_else(|| choice.get("message")).unwrap_or(&Value::Null);
        for image in delta["images"].as_array().into_iter().flatten() {
            if let Some(url) = image["image_url"]["url"].as_str() {
                match Image::from_url(url) {
                    Image::Base64 { mime, data } => out.push(Event::Image { mime, data }),
                    Image::Url(_) => {
                        self.failed = true;
                        out.push(Event::Error {
                            status: 502,
                            message: "Chat upstream returned an unsupported remote image".into(),
                        });
                    }
                }
            }
        }
        match &delta["content"] {
            Value::String(text) if !text.is_empty() => out.push(Event::Text(text.clone())),
            Value::Array(parts) => response_parts(parts, out),
            _ => {}
        }
        for (field, make) in
            [("refusal", Event::Refusal as fn(String) -> Event), ("reasoning_content", Event::Reasoning)]
        {
            if let Some(text) = delta[field].as_str().filter(|text| !text.is_empty()) {
                out.push(make(text.into()));
            }
        }
        if delta["reasoning_content"].is_null()
            && let Some(text) = delta["reasoning"].as_str().filter(|text| !text.is_empty())
        {
            out.push(Event::Reasoning(text.into()));
        }
        for detail in delta["reasoning_details"].as_array().into_iter().flatten() {
            if delta["reasoning_content"].is_null()
                && delta["reasoning"].is_null()
                && let Some(text) = detail["text"].as_str().or_else(|| detail["summary"].as_str())
            {
                out.push(Event::Reasoning(text.into()));
            }
            let index = detail["index"].as_u64();
            if let Some(existing) =
                self.details.iter_mut().find(|entry| index.is_some() && entry["index"].as_u64() == index)
            {
                if let (Some(target), Some(source)) = (existing.as_object_mut(), detail.as_object()) {
                    for (key, value) in source {
                        if matches!(key.as_str(), "text" | "summary" | "data" | "signature")
                            && let Some(next) = value.as_str()
                            && let Some(Value::String(prior)) = target.get_mut(key)
                        {
                            prior.push_str(next);
                        } else {
                            target.insert(key.clone(), value.clone());
                        }
                    }
                }
            } else {
                self.details.push(detail.clone());
            }
        }
        for tool in delta["tool_calls"].as_array().into_iter().flatten() {
            let key = tool["index"].as_u64().unwrap_or(0) as usize;
            let entry = self.tools.entry(key).or_default();
            if entry.ended {
                continue;
            }
            if entry.started && self.custom_patch {
                entry.conflict |= [(&tool["id"], &entry.id), (&tool["function"]["name"], &entry.name)]
                    .iter()
                    .any(|(value, prior)| value.as_str().is_some_and(|s| !s.is_empty() && s != prior.as_str()));
            }
            if !entry.started {
                entry.id.push_str(tool["id"].as_str().unwrap_or_default());
                entry.name.push_str(tool["function"]["name"].as_str().unwrap_or_default());
                if !entry.id.is_empty() && !entry.name.is_empty() {
                    out.push(Event::ToolStart { key, id: entry.id.clone(), name: entry.name.clone() });
                    entry.started = true;
                }
            }
            entry.arguments.push_str(tool["function"]["arguments"].as_str().unwrap_or_default());
            if self.custom_patch && entry.name == "apply_patch" && !entry.arguments.trim_start().starts_with('{') {
                continue;
            }
            if entry.started && entry.sent < entry.arguments.len() {
                out.push(Event::ToolArgs { key, delta: entry.arguments[entry.sent..].into() });
                entry.sent = entry.arguments.len();
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str().filter(|s| !s.is_empty())
            && self.terminal != Some(super::End::Incomplete)
        {
            if self.tools.values().any(|entry| !entry.started) {
                self.failed = true;
                out.push(Event::Error { status: 502, message: "Incomplete Chat upstream tool call".into() });
            }
            self.terminal = Some(if matches!(reason, "length" | "content_filter") {
                super::End::Incomplete
            } else {
                super::End::Completed
            });
            self.flush_details(out);
            out.push(Event::Finish(finish_of(reason)));
        }
        // Reference: CLIProxyAPI d65cad05. Some Chat streams finish before the last argument fragment.
        if let Some(end) = self.terminal {
            for (&key, tool) in &mut self.tools {
                if self.custom_patch && tool.name == "apply_patch" && !tool.arguments.trim_start().starts_with('{') {
                    continue;
                }
                if tool.started
                    && !tool.ended
                    && (end == super::End::Incomplete
                        || tool.arguments.trim().is_empty()
                        || serde_json::from_str::<serde::de::IgnoredAny>(&tool.arguments).is_ok())
                {
                    tool.ended = true;
                    tool.arguments = String::new();
                    out.push(Event::ToolEnd { key });
                }
            }
        }
    }
}

impl super::StreamParser for Parser {
    fn feed(&mut self, event: &crate::sse::SseEvent, out: &mut Vec<Event>) {
        if event.data.trim() == "[DONE]" {
            self.finish_patches(out);
            if self.failed {
                return;
            }
            if self.terminal.is_none() || self.tools.values().any(|entry| !entry.ended) {
                self.failed = true;
                out.push(Event::Error { status: 502, message: "Incomplete Chat upstream response".into() });
            }
            self.flush_details(out);
            return;
        }
        match serde_json::from_str::<Value>(&event.data) {
            Ok(value) => self.value(&value, out),
            Err(_) => {
                self.failed = true;
                out.push(Event::Error { status: 502, message: "Invalid Chat upstream event".into() });
            }
        }
    }
    fn feed_value(&mut self, _event: Option<&str>, value: &Value, out: &mut Vec<Event>) {
        self.value(value, out);
    }
    fn end(&self, event: &crate::sse::SseEvent) -> Option<super::End> {
        if event.data.trim() == "[DONE]" {
            Some(
                if self.failed
                    || self.tools.values().any(|entry| {
                        !entry.ended
                            && !(self.custom_patch
                                && entry.name == "apply_patch"
                                && !entry.conflict
                                && bare_patch(entry.arguments.trim()))
                    })
                {
                    super::End::Failed
                } else {
                    self.terminal.unwrap_or(super::End::Failed)
                },
            )
        } else {
            serde_json::from_str::<Value>(&event.data)
                .ok()
                .and_then(|value| self.end_value(event.event.as_deref(), &value))
        }
    }
    fn end_value(&self, _event: Option<&str>, value: &Value) -> Option<super::End> {
        value.get("error").filter(|error| !error.is_null()).map(|_| super::End::Failed)
    }
    // Only this event counts. An error found earlier already produced its own error event.
    fn failed(&self, event: &crate::sse::SseEvent) -> bool {
        serde_json::from_str::<Value>(&event.data).ok().is_some_and(|value| self.failed_value(None, &value))
    }
    fn failed_value(&self, _event: Option<&str>, value: &Value) -> bool {
        value.get("error").is_some_and(|error| !error.is_null())
    }
    fn holdable(&self, event: &crate::sse::SseEvent) -> bool {
        serde_json::from_str::<Value>(&event.data).ok().is_some_and(|value| self.holdable_value(None, &value))
    }
    fn holdable_value(&self, _event: Option<&str>, value: &Value) -> bool {
        value["choices"].as_array().is_some_and(|choices| {
            choices.iter().all(|choice| {
                choice["delta"].as_object().is_some_and(|delta| {
                    delta.iter().all(|(key, value)| key == "role" || value.is_null() || value.as_str() == Some(""))
                })
            })
        })
    }
    fn eof(&self) -> Option<super::End> {
        if self.failed || self.tools.values().any(|entry| !entry.ended) { None } else { self.terminal }
    }
}

pub fn full_to_events(value: &Value) -> Vec<Event> {
    full_for_request(value, &Request::default())
}

pub(crate) fn full_for_request(value: &Value, request: &Request) -> Vec<Event> {
    let mut parser = Parser::for_request(request);
    let mut out = Vec::new();
    let needs_tool_indices = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("tool_calls"))
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty());
    if needs_tool_indices {
        let mut value = value.clone();
        if let Some(tools) = value["choices"][0]["message"]["tool_calls"].as_array_mut() {
            for (index, tool) in tools.iter_mut().enumerate() {
                tool["index"] = index.into();
            }
        }
        parser.value(&value, &mut out);
    } else {
        parser.value(value, &mut out);
    }
    parser.finish_patches(&mut out);
    parser.flush_details(&mut out);
    if !parser.failed && (parser.terminal.is_none() || parser.tools.values().any(|entry| !entry.ended)) {
        out.push(Event::Error { status: 502, message: "Incomplete Chat upstream response".into() });
    }
    out
}
