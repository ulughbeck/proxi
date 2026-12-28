//! OpenAI Responses API (also what the ChatGPT Codex backend speaks).

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Value, json};

use super::{Frame, StreamParser, StreamRenderer, args_string, blank, openai, params_or_empty};
use crate::ir::*;
use crate::sse::SseEvent;
use crate::thinking::Thinking;

/// Foreign reasoning signatures are tunnelled through `encrypted_content`
/// so they survive a round trip through Responses clients such as Codex.
const CLAUDE_SIG: &str = "cpx-claude:";
const GEMINI_SIG: &str = "cpx-gemini:";
/// Claude's redacted thinking, carried the same way. Reference: CLIProxyAPI `claude-redacted-thinking:`.
const CLAUDE_REDACTED: &str = "cpx-claude-redacted:";

fn sig_from_encrypted(enc: &str) -> Sig {
    if let Some(details) =
        enc.strip_prefix("cpx-chat:").and_then(|value| serde_json::from_str::<Vec<Value>>(value).ok())
    {
        Sig::Chat(details)
    } else if let Some(s) = enc.strip_prefix(CLAUDE_SIG) {
        Sig::Claude(s.to_string())
    } else if let Some(signature) = enc.strip_prefix(GEMINI_SIG) {
        Sig::Gemini(signature.to_string())
    } else {
        Sig::Codex(enc.to_string())
    }
}

fn sig_to_encrypted(sig: &Sig) -> String {
    match sig {
        Sig::Chat(details) => format!("cpx-chat:{}", serde_json::to_string(details).expect("JSON reasoning details")),
        Sig::Claude(s) => format!("{CLAUDE_SIG}{s}"),
        Sig::Gemini(signature) => format!("{GEMINI_SIG}{signature}"),
        Sig::Codex(encrypted) => encrypted.clone(),
        // Only a Claude client carries commentary back, and it never reaches a Responses client's reasoning.
        Sig::Commentary => String::new(),
    }
}

// ------------------------------------------------------------------ request in

/// OpenAI's hosted web search, in any of its versions.
pub(super) fn web_search_tool(kind: &str) -> bool {
    matches!(kind, "web_search" | "web_search_2025_08_26" | "web_search_preview" | "web_search_preview_2025_03_11")
}

/// A web search call item, with the pages it found when the request asked for its sources.
fn web_search(item: &Value) -> WebSearch {
    let action = &item["action"];
    let query = action["query"]
        .as_str()
        .or_else(|| action["queries"].as_array().and_then(|queries| queries.first()?.as_str()))
        .unwrap_or_default();
    let results = action["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|source| {
            let url = source["url"].as_str().filter(|url| !url.is_empty())?;
            let title = source["title"].as_str().filter(|title| !title.is_empty()).unwrap_or(url);
            Some(WebPage { url: url.to_string(), title: title.to_string() })
        })
        .collect();
    WebSearch { id: item["id"].as_str().unwrap_or_default().to_string(), query: query.to_string(), results }
}

/// The Responses API limits call IDs to 64 characters. A longer ID from another format becomes a stable hash, so
/// a call and its result still match. Reference: CLIProxyAPI issue #6501.
fn call_id(id: &str) -> String {
    use sha2::Digest;
    if id.len() <= 64 {
        return id.to_string();
    }
    format!("call_{:x}", sha2::Sha256::digest(id.as_bytes()))[..64].to_string()
}

pub fn parse_request(v: &Value) -> Result<Request, String> {
    let mut req = Request {
        max_tokens: v["max_output_tokens"].as_u64(),
        temperature: v["temperature"].as_f64(),
        top_p: v["top_p"].as_f64(),
        parallel_tool_calls: v["parallel_tool_calls"].as_bool(),
        ..Default::default()
    };
    if let Some(i) = v["instructions"].as_str().filter(|s| !s.is_empty()) {
        req.system.push(i.to_string());
    }
    if let Some(e) = v["reasoning"]["effort"].as_str() {
        req.thinking = Thinking::from_effort(e);
    }
    // An explicit null or "none" turns summaries off. Reference: CLIProxyAPI responsesSummaryConfig.
    req.summary = match v["reasoning"].get("summary") {
        Some(Value::Null) => Some(false),
        Some(Value::String(summary)) => match summary.trim().to_ascii_lowercase().as_str() {
            "auto" | "concise" | "detailed" => Some(true),
            "none" => Some(false),
            _ => None,
        },
        _ => None,
    };
    req.response_format = match v["text"]["format"]["type"].as_str() {
        Some("json_object") => Some(ResponseFormat::JsonObject),
        Some("json_schema") => {
            let f = &v["text"]["format"];
            Some(ResponseFormat::JsonSchema {
                name: f["name"].as_str().unwrap_or("response").to_string(),
                schema: f["schema"].clone(),
                strict: f["strict"].as_bool().unwrap_or(false),
            })
        }
        _ => None,
    };

    for t in v["tools"].as_array().into_iter().flatten() {
        match t["type"].as_str() {
            Some(kind) if web_search_tool(kind) => {
                req.web_search = Some(SearchTool {
                    allowed_domains: t["filters"].get("allowed_domains").filter(|v| !v.is_null()).cloned(),
                    user_location: t.get("user_location").filter(|v| !v.is_null()).cloned(),
                    ..Default::default()
                })
            }
            Some("custom") => {
                req.custom_tools.insert(t["name"].as_str().unwrap_or_default().to_string(), t.clone());
                req.tools.extend(tool(t));
            }
            _ => req.tools.extend(tool(t)),
        }
    }
    req.tool_choice = openai::parse_tool_choice(&v["tool_choice"], |o| {
        o.get("name")?.as_str().filter(|_| matches!(o.get("type").and_then(Value::as_str), Some("function" | "custom")))
    })?;
    openai::keep_allowed(&mut req.tools, &mut req.web_search, &v["tool_choice"]);

    match &v["input"] {
        Value::String(s) => req.messages.push(Message { role: Role::User, parts: vec![Part::Text(s.clone())] }),
        Value::Array(items) => {
            let mut items = items.clone();
            sanitize_orphan_outputs(&mut items);
            parse_items(&items, &mut req)
        }
        _ => {}
    }
    req.messages = openai::merge_turns(req.messages);
    Ok(req)
}

/// A function or freeform tool as the other formats declare it.
fn tool(t: &Value) -> Option<Tool> {
    match t["type"].as_str() {
        // An omitted `strict` defaults to true here, but only a client that asked for it has a schema to match.
        Some("function") => Some(Tool {
            name: t["name"].as_str().unwrap_or_default().to_string(),
            description: t["description"].as_str().unwrap_or_default().to_string(),
            parameters: params_or_empty(&t["parameters"]),
            strict: t["strict"] == true,
        }),
        Some("custom") => {
            // Codex tells the model not to wrap its patch in JSON, which only holds for a freeform tool; here the
            // tool takes a JSON object. Reference: CLIProxyAPI applypatch.Description.
            let original = t["description"].as_str().unwrap_or_default();
            let original = original.replace("This is a FREEFORM tool, so do not wrap the patch in JSON.", "");
            let mut description = original.trim().to_string();
            if !description.is_empty() {
                description.push_str("\n\n");
            }
            description.push_str("Call this tool with a JSON object whose `input` field holds the complete raw input.");
            if let Some(format) = custom_format(t)
                && let Some(definition) = format["definition"].as_str()
            {
                let syntax = format["syntax"].as_str().map(|syntax| format!("{syntax} ")).unwrap_or_default();
                description
                    .push_str(&format!("\n\nThe `input` argument must follow this {syntax}grammar:\n{definition}"));
            }
            Some(Tool {
                name: t["name"].as_str().unwrap_or_default().to_string(),
                description,
                parameters: json!({
                    "type": "object",
                    "properties": { "input": { "type": "string", "description": "Raw tool input" } },
                    "required": ["input"]
                }),
                strict: false,
            })
        }
        _ => None,
    }
}

/// A freeform tool's input format. Chat nests a grammar under `grammar`; the Responses shape is flat. Reference:
/// CLIProxyAPI 2443e883 and 1d54b2d5, `ResponsesCustomToolDescription`.
fn custom_format(tool: &Value) -> Option<Value> {
    let format = tool.get("format").filter(|format| format.is_object())?;
    if format["type"] == "grammar" && format["grammar"].is_object() {
        let mut flat = format["grammar"].clone();
        flat["type"] = "grammar".into();
        return Some(flat);
    }
    Some(format.clone())
}

/// The call a tool item answers or makes: `call_id`, `tool_call_id`, `callId`, then `id` unless it names an output
/// item. Reference: CLIProxyAPI ExtractResponsesCallID.
fn item_call_id(item: &Value) -> String {
    let text = |key: &str| match &item[key] {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    };
    ["call_id", "tool_call_id", "callId"]
        .into_iter()
        .map(text)
        .find(|id| !id.is_empty())
        .unwrap_or_else(|| Some(text("id")).filter(|id| !id.starts_with("fco_")).unwrap_or_default())
}

fn is_output_item(item: &Value) -> bool {
    matches!(item["type"].as_str(), Some("function_call_output" | "custom_tool_call_output"))
}

/// Codex Desktop's own delegation outputs carry no call id and must pass untouched.
fn is_delegation_output(item: &Value) -> bool {
    item["type"].as_str().map(str::trim) == Some("function_call_output")
        && item["namespace"].as_str().map(str::trim) == Some("codex_app")
        && matches!(item["name"].as_str().map(str::trim), Some("create_thread" | "send_message_to_thread"))
}

fn trimmed_name(item: &Value) -> &str {
    item["name"].as_str().map_or("", str::trim)
}

/// Gives outputs without a call id the id of a call before them, first by exact id, then by tool name, then in order,
/// leaving calls that a later output names explicitly alone. Reference: CLIProxyAPI NormalizeResponsesToolCallOutputs.
fn pair_tool_outputs(items: &mut [Value]) {
    let mut explicit: HashMap<String, i32> = HashMap::new();
    for item in items.iter().filter(|item| is_output_item(item)) {
        let id = item_call_id(item);
        if !id.is_empty() {
            *explicit.entry(id).or_default() += 1;
        }
    }
    let mut pending: Vec<String> = Vec::new();
    let mut names: HashMap<String, String> = HashMap::new();
    let mut i = 0;
    while i < items.len() {
        if matches!(items[i]["type"].as_str(), Some("function_call" | "custom_tool_call")) {
            let id = item_call_id(&items[i]);
            if !id.is_empty() {
                names.insert(id.clone(), items[i]["name"].as_str().unwrap_or_default().to_string());
                pending.push(id);
            }
            i += 1;
        } else if is_output_item(&items[i]) {
            let start = i;
            while i < items.len() && is_output_item(&items[i]) {
                i += 1;
            }
            if pending.is_empty() {
                continue;
            }
            let outputs = &items[start..i];
            let mut used = vec![false; outputs.len()];
            let mut matched: Vec<Option<usize>> = vec![None; pending.len()];
            for (p, id) in pending.iter().enumerate() {
                if let Some(o) = (0..outputs.len()).find(|&o| !used[o] && item_call_id(&outputs[o]) == *id) {
                    used[o] = true;
                    matched[p] = Some(o);
                    *explicit.entry(id.clone()).or_default() -= 1;
                }
            }
            let free = |o: usize, used: &[bool]| {
                !used[o] && item_call_id(&outputs[o]).is_empty() && !is_delegation_output(&outputs[o])
            };
            for (p, id) in pending.iter().enumerate() {
                let expected = names[id].as_str();
                if matched[p].is_some() || explicit.get(id).is_some_and(|n| *n > 0) || expected.is_empty() {
                    continue;
                }
                if let Some(o) = (0..outputs.len()).find(|&o| {
                    free(o, &used) && !trimmed_name(&outputs[o]).is_empty() && trimmed_name(&outputs[o]) == expected
                }) {
                    used[o] = true;
                    matched[p] = Some(o);
                }
            }
            for (p, id) in pending.iter().enumerate() {
                let expected = names[id].as_str();
                if matched[p].is_some() || explicit.get(id).is_some_and(|n| *n > 0) {
                    continue;
                }
                let name_fits = |o: usize| {
                    let name = trimmed_name(&outputs[o]);
                    name.is_empty() || expected.is_empty() || name == expected
                };
                if let Some(o) = (0..outputs.len()).find(|&o| free(o, &used) && name_fits(o)) {
                    used[o] = true;
                    matched[p] = Some(o);
                }
            }
            let mut left = Vec::new();
            for (p, id) in std::mem::take(&mut pending).into_iter().enumerate() {
                match matched[p] {
                    Some(o) => {
                        let output = &mut items[start + o];
                        if output["call_id"].as_str() != Some(&id) {
                            output["call_id"] = id.into();
                        }
                    }
                    None => left.push(id),
                }
            }
            pending = left;
        } else {
            i += 1;
        }
    }
}

/// The user message that stands in for an output with no call to answer: the tool's name and text, then any parts
/// that are not text, such as images, kept as content parts.
fn orphan_output_message(item: &Value) -> Value {
    let name = Some(trimmed_name(item)).filter(|name| !name.is_empty()).unwrap_or("tool");
    let mut text = String::new();
    let mut extra: Vec<Value> = Vec::new();
    match &item["output"] {
        Value::Null => {}
        Value::String(s) => text = s.trim().to_string(),
        Value::Array(parts) => {
            let mut lines: Vec<&str> = Vec::new();
            for part in parts {
                match part {
                    Value::String(s) => lines.extend(Some(s.trim()).filter(|s| !s.is_empty())),
                    Value::Object(_) => {
                        match ["text", "input_text", "output_text"].iter().find_map(|k| part[*k].as_str()) {
                            Some(s) => lines.extend(Some(s.trim()).filter(|s| !s.is_empty())),
                            None => extra.push(part.clone()),
                        }
                    }
                    _ => {}
                }
            }
            text = if lines.is_empty() && extra.is_empty() { item["output"].to_string() } else { lines.join("\n") };
        }
        other => text = other.to_string(),
    }
    if text.is_empty() {
        text = "(empty)".into();
    }
    let mut content = vec![json!({ "type": "input_text", "text": format!("Tool output from {name}:\n{text}") })];
    content.append(&mut extra);
    json!({ "type": "message", "role": "user", "content": content })
}

/// A tool that generates images: the hosted image tool, or Codex's own image tool by its name or namespace.
pub fn image_tool(tool: &Value) -> bool {
    tool["type"] == "image_generation"
        || tool["name"] == "image_gen.imagegen"
        || (tool["type"] == "namespace" && tool["name"] == "image_gen")
}

/// Whether a Responses request asks for image generation itself: it declares an image tool, top-level or in an
/// `additional_tools` item, or makes the model use one.
pub fn requests_images(body: &Value) -> bool {
    let additional = body["input"].as_array().into_iter().flatten().filter(|item| item["type"] == "additional_tools");
    body["tools"].as_array().into_iter().flatten().any(image_tool)
        || additional.flat_map(|item| item["tools"].as_array().into_iter().flatten()).any(image_tool)
        || body["tool_choice"]["type"] == "image_generation"
}

/// Rewrites tool outputs that answer no call, such as the Companion Page context Codex Desktop injects as a
/// `function_call_output` with no `call_id`, into user messages. Strict backends refuse them with HTTP 400. An output
/// right after a call that has no id of its own, and Codex Desktop's delegation outputs, stay. Reference:
/// CLIProxyAPI 05e668cf, SanitizeOrphanResponsesToolOutputsInputDoc.
pub fn sanitize_orphan_outputs(items: &mut [Value]) {
    let original_call_ids: Vec<Option<String>> =
        items.iter().map(|item| item["call_id"].as_str().map(|id| id.trim().to_string())).collect();
    pair_tool_outputs(items);
    let mut pending_output: Option<&str> = None;
    for (i, item) in items.iter_mut().enumerate() {
        let kind = item["type"].as_str().unwrap_or_default().trim().to_string();
        if !item.is_object() {
            pending_output = None;
            continue;
        }
        if matches!(kind.as_str(), "function_call" | "custom_tool_call") {
            pending_output = item_call_id(item).is_empty().then_some(if kind == "function_call" {
                "function_call_output"
            } else {
                "custom_tool_call_output"
            });
            continue;
        }
        if !is_output_item(item) || is_delegation_output(item) {
            pending_output = None;
            continue;
        }
        let explicit = ["call_id", "tool_call_id", "callId"]
            .iter()
            .find_map(|key| item[*key].as_str().map(str::trim).filter(|id| !id.is_empty()))
            .map(str::to_string);
        if let Some(id) = explicit {
            pending_output = None;
            if original_call_ids[i].as_deref() != Some(id.as_str()) {
                item["call_id"] = id.into();
            }
            continue;
        }
        let follows_unnamed_call = pending_output == Some(kind.as_str())
            && trimmed_name(item).is_empty()
            && item["id"].as_str().is_none_or(|id| id.trim().is_empty());
        pending_output = None;
        if !follows_unnamed_call {
            *item = orphan_output_message(item);
        }
    }
}

fn parse_items(items: &[Value], req: &mut Request) {
    for it in items {
        let kind = it["type"].as_str().unwrap_or(if it.get("role").is_some() { "message" } else { "" });
        match kind {
            "message" => {
                let role = it["role"].as_str().unwrap_or("user");
                // Only the leading instructions are the system prompt; later ones keep their place.
                if (role == "system" || role == "developer") && req.messages.is_empty() {
                    openai::parse_system(&it["content"], req);
                    continue;
                }
                let parts = content_parts(&it["content"]);
                let role = match role {
                    "assistant" => Role::Assistant,
                    "system" | "developer" => Role::System,
                    _ => Role::User,
                };
                req.messages.push(Message { role, parts });
            }
            "function_call" => req.messages.push(Message {
                role: Role::Assistant,
                parts: vec![Part::ToolCall {
                    id: it["call_id"].as_str().unwrap_or_default().to_string(),
                    name: it["name"].as_str().unwrap_or_default().to_string(),
                    args: args_string(&it["arguments"]),
                }],
            }),
            "custom_tool_call" => req.messages.push(Message {
                role: Role::Assistant,
                parts: vec![Part::ToolCall {
                    id: it["call_id"].as_str().unwrap_or_default().to_string(),
                    name: it["name"].as_str().unwrap_or_default().to_string(),
                    args: json!({ "input": it["input"].as_str().unwrap_or_default() }).to_string(),
                }],
            }),
            // An output that survives sanitizing with no id sits behind a call that has none either, and no other
            // format can pair them, so it becomes text.
            "function_call_output" | "custom_tool_call_output" if item_call_id(it).is_empty() => {
                let message = orphan_output_message(it);
                req.messages.push(Message { role: Role::User, parts: content_parts(&message["content"]) });
            }
            "function_call_output" | "custom_tool_call_output" => {
                let content = match &it["output"] {
                    Value::String(s) => vec![Part::Text(s.clone())],
                    Value::Array(_) => content_parts(&it["output"]),
                    other => vec![Part::Text(other.to_string())],
                };
                req.messages.push(Message {
                    role: Role::User,
                    parts: vec![Part::ToolResult {
                        id: it["call_id"].as_str().unwrap_or_default().to_string(),
                        content,
                        // Codex marks a tool that did not finish as incomplete. Reference: CLIProxyAPI 59930ba3.
                        is_error: it["status"]
                            .as_str()
                            .is_some_and(|status| status.trim().eq_ignore_ascii_case("incomplete")),
                    }],
                });
            }
            "web_search_call" => {
                req.messages.push(Message { role: Role::Assistant, parts: vec![Part::WebSearch(web_search(it))] })
            }
            "reasoning" => {
                let text: Vec<&str> =
                    it["summary"].as_array().into_iter().flatten().filter_map(|s| s["text"].as_str()).collect();
                if let Some(data) = it["encrypted_content"].as_str().and_then(|s| s.strip_prefix(CLAUDE_REDACTED)) {
                    req.messages.push(Message {
                        role: Role::Assistant,
                        parts: vec![Part::RedactedReasoning(data.to_string())],
                    });
                    continue;
                }
                let sig = it["encrypted_content"].as_str().filter(|s| !s.is_empty()).map(sig_from_encrypted);
                req.messages.push(Message {
                    role: Role::Assistant,
                    parts: vec![Part::Reasoning { text: text.join("\n\n"), sig }],
                });
            }
            // Only user turns can carry images elsewhere, so the model learns what it made rather than seeing it.
            "image_generation_call" => {
                let mut text = "Generated an image.".to_string();
                if let Some(prompt) = it["revised_prompt"].as_str().filter(|prompt| !prompt.is_empty()) {
                    text = format!("Generated an image from this prompt: {prompt}");
                }
                req.messages.push(Message { role: Role::Assistant, parts: vec![Part::Text(text)] })
            }
            // Tools added mid-conversation that the translation kept in place (see `translate::normalize_responses`).
            "additional_tools" => {
                let tools: Vec<Part> =
                    it["tools"].as_array().into_iter().flatten().filter_map(tool).map(Part::ToolAddition).collect();
                if !tools.is_empty() {
                    req.messages.push(Message { role: Role::System, parts: tools });
                }
            }
            // Codex-only bookkeeping that has no meaning to another model.
            "tool_search_call" | "tool_search_output" => {}
            kind => tracing::warn!("dropping a Responses `{kind}` input item, which the target has no counterpart for"),
        }
    }
}

fn content_parts(v: &Value) -> Vec<Part> {
    match v {
        Value::String(s) => vec![Part::Text(s.clone())],
        Value::Array(items) => openai::blocks(items, |c| match c["type"].as_str() {
            Some("input_text") | Some("output_text") | Some("text") => {
                c["text"].as_str().map(|t| Part::Text(t.to_string()))
            }
            Some("refusal") => c["refusal"].as_str().map(|t| Part::Text(t.to_string())),
            Some("input_file") => crate::document::Document::from_openai(c).map(Part::Document),
            Some("input_audio") => openai::audio(c),
            Some("input_image") => c["image_url"].as_str().map(|u| Part::Image(Image::from_url(u))),
            _ => None,
        }),
        _ => vec![],
    }
}

// ----------------------------------------------------------------- request out

/// Whether an OpenAI model accepts reasoning settings. When no list says, they are sent, and a model that rejects
/// them is retried without them (see `providers::openai::without_reasoning`).
fn reasons(model: &str) -> bool {
    crate::thinking::model(model) != crate::thinking::Model::Unsupported
}

/// The request for the public API. A backend with other rules, such as ChatGPT's, adjusts it when preparing it.
pub fn build_request(req: &Request, model: &str) -> Value {
    let mut out = json!({
        "model": model,
        "instructions": "",
        "input": input_items(req, phased(model)),
        "stream": true,
        "store": false,
        "parallel_tool_calls": req.parallel_tool_calls.unwrap_or(true),
    });
    let o = out.as_object_mut().unwrap();
    // Without stored responses, encrypted reasoning carries the model's state into the next turn.
    let mut include = Vec::new();
    if reasons(model) {
        include.push("reasoning.encrypted_content");
    }
    let mut tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            if let Some(declared) = req.custom_tools.get(&t.name) {
                // OpenAI runs a freeform tool itself, so it gets the client's own words, not the JSON wrapper's.
                let mut tool = json!({ "type": "custom", "name": t.name });
                if let Some(description) = declared["description"].as_str() {
                    tool["description"] = description.into();
                }
                if let Some(format) = custom_format(declared) {
                    tool["format"] = format;
                }
                tool
            } else {
                json!({ "type": "function", "name": t.name, "description": t.description, "parameters": t.parameters, "strict": t.strict })
            }
        })
        .collect();
    if let Some(search) = &req.web_search {
        let mut tool = json!({ "type": "web_search" });
        if let Some(domains) = &search.allowed_domains {
            tool["filters"] = json!({ "allowed_domains": domains });
        }
        if let Some(location) = &search.user_location {
            tool["user_location"] = location.clone();
        }
        tools.push(tool);
        // A Claude client lists the pages a search found.
        include.push("web_search_call.action.sources");
    }
    if !include.is_empty() {
        o.insert("include".into(), include.into());
    }
    if !tools.is_empty() {
        o.insert("tools".into(), tools.into());
        o.insert("tool_choice".into(), tool_choice(req));
    }
    match &req.response_format {
        Some(ResponseFormat::JsonObject) => {
            o.insert("text".into(), json!({ "format": { "type": "json_object" } }));
        }
        Some(ResponseFormat::JsonSchema { name, schema, strict }) => {
            o.insert(
                "text".into(),
                json!({ "format": { "type": "json_schema", "name": name, "schema": schema, "strict": strict } }),
            );
        }
        None => {}
    }
    // Claude Code's fast mode is OpenAI's priority processing. Reference: CLIProxyAPI codex_claude_request.go.
    if req.fast {
        o.insert("service_tier".into(), "priority".into());
    }
    // The API refuses a limit below 16, which Claude Code's one-token quota probe asks for.
    if let Some(m) = req.max_tokens {
        o.insert("max_output_tokens".into(), m.max(16).into());
    }
    // Reasoning models refuse sampling settings, which Claude clients send for any model. An unlisted model keeps
    // them, and the provider retries without them if it refuses. Reference: CLIProxyAPI codex_executor.go, which
    // removes them for API keys too.
    if !matches!(crate::thinking::model(model), crate::thinking::Model::Known(_)) {
        if let Some(t) = req.temperature {
            o.insert("temperature".into(), t.into());
        }
        if let Some(t) = req.top_p {
            o.insert("top_p".into(), t.into());
        }
    }
    if let Some(thinking) = req.thinking {
        // The public API only returns summaries to verified organizations, so ask only when reasoning is on. A
        // Responses client's own `summary` setting never comes through here: its request is relayed as it is.
        if thinking != Thinking::Off {
            out["reasoning"] = json!({ "summary": "auto" });
        }
        crate::thinking::write(Upstream::Responses, &mut out, thinking, model);
    }
    out
}

/// Whether the model is a GPT model, which reads the `phase` of assistant messages. Reference: CLIProxyAPI
/// shouldEmitCodexAssistantPhase, commit 3d444a02.
fn phased(model: &str) -> bool {
    let model = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
    model.starts_with("gpt") || model.contains("codex")
}

/// Marks the assistant message at `pending` with `phase`: `commentary` when more assistant output follows it in the
/// same turn, `final_answer` when it ends the turn.
fn settle(input: &mut [Value], pending: &mut Option<usize>, phase: &str) {
    if let Some(index) = pending.take() {
        input[index]["phase"] = phase.into();
    }
}

/// The system prompt and conversation as input items. With `phases`, assistant text from another client's history
/// gets the phase GPT gave it. Reference: CLIProxyAPI convertClaudeRequestToCodex, commit 3d444a02.
fn input_items(req: &Request, phases: bool) -> Vec<Value> {
    let mut input = Vec::new();
    if !req.system.is_empty() {
        if req.system_cache_blocks.is_empty() {
            input.push(json!({
                "type": "message", "role": "developer",
                "content": [{ "type": "input_text", "text": req.system.join("\n\n") }]
            }));
        } else {
            for index in 0..req.system.len() {
                input.push(json!({
                    "type": "message", "role": "developer",
                    "content": openai::system_blocks(req, index, "input_text")
                }));
            }
        }
    }
    let custom: HashSet<&str> = req.custom_tools.keys().map(String::as_str).collect();
    let mut custom_calls: HashSet<String> = HashSet::new();
    let mut pending = None::<usize>;
    for m in &req.messages {
        let assistant = m.role == Role::Assistant;
        if !assistant {
            settle(&mut input, &mut pending, "final_answer");
        }
        let mut content = Vec::new();
        let flush = |content: &mut Vec<Value>, input: &mut Vec<Value>, pending: &mut Option<usize>| {
            if !content.is_empty() {
                let role = match m.role {
                    Role::Assistant => "assistant",
                    Role::System => "developer",
                    Role::User => "user",
                };
                if assistant && phases {
                    settle(input, pending, "commentary");
                    *pending = Some(input.len());
                }
                input.push(json!({ "type": "message", "role": role, "content": std::mem::take(content) }));
            }
        };
        for p in &m.parts {
            match p {
                Part::Text(t) => {
                    let ty = if m.role == Role::Assistant { "output_text" } else { "input_text" };
                    content.push(json!({ "type": ty, "text": t }));
                }
                Part::WebSearch(search) => {
                    let ty = if m.role == Role::Assistant { "output_text" } else { "input_text" };
                    content.push(json!({ "type": ty, "text": search.text() }));
                }
                Part::Document(document) => content.push(document.openai()),
                Part::Audio { data, format } if m.role == Role::User => {
                    content.push(openai::audio_part(data, format));
                }
                Part::Image(i) if m.role == Role::User => {
                    content.push(json!({ "type": "input_image", "image_url": i.to_url() }));
                }
                Part::CacheBreakpoint => openai::mark_breakpoint(&mut content),
                // GPT's own commentary goes back as the message it was, so it keeps its narration across turns.
                // Reference: CLIProxyAPI appendCommentaryContent.
                Part::Reasoning { text, sig: Some(Sig::Commentary) }
                    if m.role == Role::Assistant && !text.is_empty() =>
                {
                    flush(&mut content, &mut input, &mut pending);
                    settle(&mut input, &mut pending, "commentary");
                    input.push(json!({ "type": "message", "role": "assistant", "phase": "commentary",
                        "content": [{ "type": "output_text", "text": text }] }));
                }
                Part::Reasoning { text, sig: Some(sig @ Sig::Codex(_)) } => {
                    flush(&mut content, &mut input, &mut pending);
                    settle(&mut input, &mut pending, "commentary");
                    let summary: Vec<Value> =
                        if text.is_empty() { vec![] } else { vec![json!({ "type": "summary_text", "text": text })] };
                    input.push(
                        json!({ "type": "reasoning", "summary": summary, "encrypted_content": sig_to_encrypted(sig) }),
                    );
                }
                Part::ToolCall { id, name, args, .. } => {
                    flush(&mut content, &mut input, &mut pending);
                    settle(&mut input, &mut pending, "commentary");
                    if custom.contains(name.as_str()) {
                        custom_calls.insert(id.clone());
                        let raw = parse_args(args);
                        let text = raw["input"].as_str().map(String::from).unwrap_or_else(|| args.clone());
                        input.push(
                            json!({ "type": "custom_tool_call", "call_id": call_id(id), "name": name, "input": text }),
                        );
                    } else {
                        input.push(json!({
                            "type": "function_call", "call_id": call_id(id), "name": name,
                            "arguments": if args.is_empty() { "{}" } else { args }
                        }));
                    }
                }
                Part::ToolResult { id, content: c, .. } => {
                    flush(&mut content, &mut input, &mut pending);
                    settle(&mut input, &mut pending, "final_answer");
                    let ty = if custom_calls.contains(id) { "custom_tool_call_output" } else { "function_call_output" };
                    input.push(json!({ "type": ty, "call_id": call_id(id), "output": tool_output(c) }));
                }
                _ => {}
            }
        }
        flush(&mut content, &mut input, &mut pending);
    }
    settle(&mut input, &mut pending, "final_answer");
    input
}

/// A tool result's `output`: plain text when that loses nothing, or content parts for images, files, and cache
/// breakpoints.
fn tool_output(content: &[Part]) -> Value {
    let images: Vec<&Image> =
        content.iter().filter_map(|p| if let Part::Image(i) = p { Some(i) } else { None }).collect();
    if openai::has_breakpoints(content) || content.iter().any(|p| matches!(p, Part::Document(_))) {
        let mut parts = Vec::new();
        for part in content {
            match part {
                Part::Text(text) => parts.push(json!({"type": "input_text", "text": text})),
                Part::Image(image) => parts.push(json!({"type": "input_image", "image_url": image.to_url()})),
                Part::Document(document) => parts.push(document.openai()),
                Part::CacheBreakpoint => openai::mark_breakpoint(&mut parts),
                _ => {}
            }
        }
        Value::Array(parts)
    } else if images.is_empty() {
        Value::String(parts_text(content))
    } else {
        let mut parts = vec![json!({ "type": "input_text", "text": parts_text(content) })];
        parts.extend(images.iter().map(|i| json!({ "type": "input_image", "image_url": i.to_url() })));
        Value::Array(parts)
    }
}

// --------------------------------------------------------------- stream parser

/// Subscription streams can leave terminal output empty after sending completed items separately.
#[derive(Default)]
pub(crate) struct OutputItems {
    indexed: BTreeMap<u64, Value>,
    unindexed: Vec<Value>,
    bytes: usize,
}

impl OutputItems {
    pub(crate) fn normalize(&mut self, event: &mut SseEvent) -> crate::Result<()> {
        let Ok(mut value) = serde_json::from_str::<Value>(&event.data) else { return Ok(()) };
        if self.normalize_value(event.data.len(), &mut value)? {
            event.data = value.to_string();
            if event.data.len() > 32 * 1024 * 1024 {
                return Err(crate::Error::Upstream {
                    status: 502,
                    message: "upstream completed output exceeds 32 MiB".into(),
                    retry_after: None,
                });
            }
        }
        Ok(())
    }

    pub(crate) fn normalize_value(&mut self, raw_len: usize, value: &mut Value) -> crate::Result<bool> {
        const MAX_BYTES: usize = 32 * 1024 * 1024;
        let mut changed = false;
        match value["type"].as_str() {
            Some("response.created") => *self = Self::default(),
            Some("response.output_item.done") if value["item"].is_object() => {
                self.bytes = self.bytes.saturating_add(raw_len);
                if self.bytes > MAX_BYTES {
                    return Err(crate::Error::Upstream {
                        status: 502,
                        message: "upstream completed output exceeds 32 MiB".into(),
                        retry_after: None,
                    });
                }
                let item = value["item"].clone();
                if let Some(index) = value["output_index"].as_u64() {
                    self.indexed.insert(index, item);
                } else {
                    self.unindexed.push(item);
                }
            }
            Some("response.completed" | "response.incomplete") if value["response"].is_object() => {
                let response = &mut value["response"];
                if response["output"].as_array().is_none_or(Vec::is_empty) {
                    if !self.indexed.is_empty() || !self.unindexed.is_empty() {
                        response["output"] = self.indexed.values().chain(&self.unindexed).cloned().collect();
                        changed = true;
                    }
                } else if let Some(items) = response["output"].as_array_mut() {
                    // Preserve terminal items, but restore IDs omitted from their final copies.
                    for (index, item) in items.iter_mut().enumerate().filter(|(_, item)| item.is_object()) {
                        if (item["id"].is_null() || item["id"].as_str().is_some_and(|id| id.trim().is_empty()))
                            && let Some(id) = self.indexed.get(&(index as u64)).and_then(|item| item["id"].as_str())
                            && !id.trim().is_empty()
                        {
                            item["id"] = id.into();
                            changed = true;
                        }
                    }
                }
                *self = Self::default();
                let oversized =
                    if changed { crate::history::json_byte_len(value) > MAX_BYTES } else { raw_len > MAX_BYTES };
                if oversized {
                    return Err(crate::Error::Upstream {
                        status: 502,
                        message: "upstream completed output exceeds 32 MiB".into(),
                        retry_after: None,
                    });
                }
            }
            _ => {}
        }
        Ok(changed)
    }
}

#[derive(Default)]
pub struct Parser {
    started_tools: HashSet<usize>,
    had_args: HashSet<usize>,
    reasoning_parts: HashMap<usize, u64>,
    text_seen: HashSet<usize>,
    reasoning_seen: HashSet<usize>,
    /// Message items in the commentary phase, by output index.
    commentary: HashSet<usize>,
    /// The output index of the last visible message with text.
    visible: Option<usize>,
    output: OutputItems,
}

/// A Responses output item the model produces itself and has not started on. Any other item, such as a web search
/// call, may already be running upstream.
fn unstarted(item: &Value) -> bool {
    let parts = |field: &str| item[field].as_array().into_iter().flatten().all(empty_part);
    match item["type"].as_str() {
        Some("message") => parts("content"),
        Some("reasoning") => blank(&item["encrypted_content"]) && parts("summary") && parts("content"),
        Some("function_call") => blank(&item["arguments"]),
        Some("custom_tool_call") => blank(&item["input"]),
        _ => false,
    }
}

/// A text part that is still empty. A part of another type may carry content in a field this does not check.
fn empty_part(part: &Value) -> bool {
    match part["type"].as_str() {
        Some("output_text" | "summary_text" | "text" | "reasoning_text") => blank(&part["text"]),
        Some("refusal") => blank(&part["refusal"]),
        _ => false,
    }
}

/// Token usage. Cached tokens are counted in the input.
fn usage_of(u: &Value) -> Option<Usage> {
    if !u.is_object() {
        return None;
    }
    let input = u["input_tokens"].as_u64().unwrap_or(0);
    let cached = u["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0);
    Some(Usage {
        input: input.saturating_sub(cached),
        cache_read: cached,
        output: u["output_tokens"].as_u64().unwrap_or(0),
        reasoning: u["output_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or(0),
        cache_write: 0,
    })
}

/// The status an in-stream error stands for, from its code or else its type. A request the upstream will refuse
/// anywhere is a 400, so it neither fails over nor cools the account. Reference: CLIProxyAPI
/// codexTerminalFailureStatus and requestFaultCodes.
fn status_of_error(error: &Value) -> u16 {
    [&error["code"], &error["type"], &error["error_type"]]
        .into_iter()
        .filter_map(Value::as_str)
        .map(status_of_code)
        .find(|status| *status != 502)
        .unwrap_or(502)
}

/// The error object of an `error` event. A WebSocket error frame nests it as `body.error`; a plain event carries it
/// as `error` or in the event itself. Reference: CLIProxyAPI buildCodexWebsocketErrorPayload.
fn error_object(event: &Value) -> &Value {
    [&event["error"], &event["body"]["error"]].into_iter().find(|error| error.is_object()).unwrap_or(event)
}

/// The HTTP status a WebSocket error frame reports for itself.
pub fn frame_status(event: &Value) -> Option<u16> {
    ["status", "status_code"]
        .into_iter()
        .find_map(|field| event[field].as_u64())
        .and_then(|status| u16::try_from(status).ok())
        .filter(|status| *status > 0)
}

/// Whether a Responses event is private to the Codex backend and must not reach this client. Timing telemetry and
/// subscription usage never go to anyone. Other `codex.*` events and moderation metadata are not public Responses
/// events, and clients that parse a closed event list fail on them, so only a Codex client receives them. Errors
/// always pass. Reference: CLIProxyAPI 86d951cd and ae65e26d, responsesSSEFramer.shouldFilterPrivateEvent.
pub fn private_event(kind: &str, codex_client: bool) -> bool {
    match kind {
        "response.failed" | "response.error" | "error" => false,
        "response.subscription_usage" => true,
        _ if kind.starts_with("responsesapi.") => true,
        _ => !codex_client && (kind.starts_with("codex.") || kind == "response.metadata"),
    }
}

/// Closes the gaps that withheld private events leave in a response's `sequence_number`s. Reference: CLIProxyAPI
/// edad474f, shiftResponsesPayloadSequenceNumberBytes.
#[derive(Default)]
pub struct Sequence {
    withheld: u64,
}

impl Sequence {
    /// Counts an event the client does not get.
    pub fn withhold(&mut self, event: &Value) {
        self.withheld += u64::from(event["sequence_number"].is_u64());
    }

    /// Whether [`Self::renumber`] has anything to do, so that a stream with no gap is not parsed for it.
    pub fn has_gap(&self) -> bool {
        self.withheld > 0
    }

    /// Numbers an event the client gets as if the withheld ones had never been sent. Each response counts from its
    /// own `response.created`. Returns whether the event changed.
    pub fn renumber(&mut self, event: &mut Value) -> bool {
        if event["type"] == "response.created" {
            self.withheld = 0;
        }
        let Some(number) = event["sequence_number"].as_u64().filter(|_| self.has_gap()) else { return false };
        event["sequence_number"] = number.saturating_sub(self.withheld).into();
        true
    }
}

fn status_of_code(code: &str) -> u16 {
    match code {
        "rate_limit_exceeded"
        | "rate_limit_error"
        | "model_cooldown"
        | "usage_limit_reached"
        | "insufficient_quota"
        | "credit_balance_exhausted"
        | "quota_exhausted"
        // A plan's shared allowance is spent. Reference: CLIProxyAPI 4b6f627d, codexTerminalFailureStatus.
        | "subscription_sharing_usage_limit_exceeded"
        | "subscription_sharing_v2_usage_limit_exceeded" => 429,
        "invalid_prompt"
        | "invalid_request_error"
        | "invalid_request"
        | "bad_request_error"
        | "context_length_exceeded"
        | "cyber_policy"
        // Policy blocks reject the request itself, so no other account would take it. Reference: CLIProxyAPI
        // 1f76e479, requestFaultCodes.
        | "cyber_policy_violation"
        | "bio_policy"
        | "misalignment_policy_violation"
        | "content_policy_violation"
        | "image_content_policy_violation"
        | "message_too_big"
        | "string_above_max_length"
        | "invalid_value"
        | "unsupported_value"
        // Reference: CLIProxyAPI 8fb60326.
        | "image_generation_user_error"
        | "previous_response_not_found" => 400,
        // Transient capacity, which another account or a moment later may have. Reference: CLIProxyAPI 9a35fa12,
        // isCodexTransientCapacityError.
        "turn_rate_limit_exceeded" | "model_at_capacity" | "model_is_at_capacity" => 429,
        "server_is_overloaded" | "slow_down" => 503,
        "authentication_error" | "invalid_api_key" | "unauthorized" => 401,
        "permission_error" | "forbidden" | "permission_denied" => 403,
        "not_found_error" | "not_found" | "model_not_found" => 404,
        _ => 502,
    }
}

fn finish_of(resp: &Value) -> Finish {
    match resp["incomplete_details"]["reason"].as_str() {
        Some("max_output_tokens") => Finish::Length,
        Some("content_filter") => Finish::Filter,
        _ if resp["end_turn"] == false => Finish::Pause,
        _ => Finish::Stop,
    }
}

/// A GPT-5 message the model writes before its final answer, such as "I'll check the tests first". Other formats
/// would show it run together with the answer, so it is relayed as reasoning. Reference: CLIProxyAPI 376015c3.
fn commentary(item: &Value) -> bool {
    item["phase"] == "commentary"
}

/// The text of a finished commentary message, as reasoning that ends with it.
fn commentary_events(item: &Value, streamed: bool, out: &mut Vec<Event>) {
    if !streamed {
        let text = item["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["text"].as_str())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !text.is_empty() {
            out.push(Event::Reasoning(text));
        }
    }
    out.push(Event::ReasoningSig(Sig::Commentary));
    out.push(Event::ReasoningEnd);
}

/// The text and refusal content of a finished message item, the one at `index` of the output.
fn message_events(item: &Value, index: usize, visible: &mut Option<usize>, out: &mut Vec<Event>) {
    for c in item["content"].as_array().into_iter().flatten() {
        if c["type"] == "refusal" {
            if let Some(t) = c["refusal"].as_str().filter(|t| !t.is_empty()) {
                out.push(Event::Refusal(t.to_string()));
            }
        } else if let Some(t) = c["text"].as_str().filter(|t| !t.is_empty()) {
            visible_text(index, visible, t.to_string(), out);
        }
    }
}

/// Text of the visible message at `index` of the output. A message after another starts a new paragraph, since a
/// client shows the joined text as one message. Reference: CLIProxyAPI 93ee0b48, prepareVisibleMessageDelta.
fn visible_text(index: usize, visible: &mut Option<usize>, text: String, out: &mut Vec<Event>) {
    if visible.is_some_and(|last| last != index) {
        out.push(Event::Text("\n\n".into()));
    }
    *visible = Some(index);
    out.push(Event::Text(text));
}

/// A generated image from the hosted image tool, which ChatGPT adds to Codex requests.
fn image_event(item: &Value) -> Option<Event> {
    let data = item["result"].as_str().filter(|data| !data.is_empty())?;
    let format = item["output_format"].as_str().unwrap_or("png");
    Some(Event::Image { mime: format!("image/{format}"), data: data.to_string() })
}

impl StreamParser for Parser {
    fn normalize(&mut self, ev: &mut SseEvent) -> crate::Result<()> {
        self.output.normalize(ev)
    }

    fn normalize_value(&mut self, _event: Option<&str>, raw_len: usize, value: &mut Value) -> crate::Result<bool> {
        self.output.normalize_value(raw_len, value)
    }

    fn end(&self, ev: &SseEvent) -> Option<super::End> {
        self.end_value(ev.event.as_deref(), &serde_json::from_str(&ev.data).ok()?)
    }

    fn end_value(&self, _event: Option<&str>, value: &Value) -> Option<super::End> {
        match value["type"].as_str()? {
            "response.completed" => Some(super::End::Completed),
            "response.incomplete" => Some(super::End::Incomplete),
            "response.failed" | "error" => Some(super::End::Failed),
            // A Codex WebSocket turn can end with `response.done`, which carries the outcome in its status.
            // Reference: CLIProxyAPI normalizeCodexWebsocketCompletion.
            "response.done" => Some(match value["response"]["status"].as_str() {
                Some("incomplete") => super::End::Incomplete,
                Some("failed") => super::End::Failed,
                _ => super::End::Completed,
            }),
            _ => None,
        }
    }

    /// An incomplete response with output is a length stop; only an empty one, with no output items and zero output
    /// tokens, failed. Reference: CLIProxyAPI IsCodexTerminalEmptyIncomplete.
    fn failed(&self, ev: &SseEvent) -> bool {
        if ev.event.as_deref() == Some("error") {
            return true;
        }
        let Ok(value) = serde_json::from_str::<Value>(&ev.data) else { return false };
        self.failed_value(ev.event.as_deref(), &value)
    }

    fn failed_value(&self, event: Option<&str>, value: &Value) -> bool {
        if event == Some("error") {
            return true;
        }
        match value["type"].as_str() {
            Some("error" | "response.failed") => true,
            Some("response.incomplete") => {
                value["response"]["output"].as_array().is_none_or(Vec::is_empty)
                    && value["response"]["usage"]["output_tokens"].as_u64() == Some(0)
            }
            _ => false,
        }
    }

    fn holdable(&self, ev: &SseEvent) -> bool {
        if ev.data.trim().is_empty() {
            return true;
        }
        let Ok(value) = serde_json::from_str::<Value>(&ev.data) else { return false };
        self.holdable_value(ev.event.as_deref(), &value)
    }

    fn holdable_value(&self, event: Option<&str>, value: &Value) -> bool {
        match value["type"].as_str().or(event) {
            Some(
                "response.created"
                | "response.in_progress"
                | "codex.rate_limits"
                | "codex.response.metadata"
                | "response.metadata"
                | "keepalive",
            ) => true,
            Some("response.output_item.added") => unstarted(&value["item"]),
            Some("response.content_part.added" | "response.reasoning_summary_part.added") => empty_part(&value["part"]),
            _ => false,
        }
    }

    fn response(&self, ev: &SseEvent) -> Option<Value> {
        let value = serde_json::from_str::<Value>(&ev.data).ok()?;
        matches!(value["type"].as_str(), Some("response.completed" | "response.incomplete" | "response.done"))
            .then(|| value["response"].clone())
    }

    fn feed(&mut self, ev: &SseEvent, out: &mut Vec<Event>) {
        let Ok(v) = serde_json::from_str::<Value>(&ev.data) else { return };
        self.feed_value(ev.event.as_deref(), &v, out);
    }

    fn feed_value(&mut self, event: Option<&str>, v: &Value, out: &mut Vec<Event>) {
        let kind = v["type"].as_str().or(event).unwrap_or_default();
        let idx = v["output_index"].as_u64().unwrap_or(0) as usize;
        match kind {
            "response.output_item.added" => {
                let item = &v["item"];
                match item["type"].as_str() {
                    Some("function_call") | Some("custom_tool_call") => {
                        self.started_tools.insert(idx);
                        out.push(Event::ToolStart {
                            key: idx,
                            id: item["call_id"].as_str().unwrap_or_default().to_string(),
                            name: item["name"].as_str().unwrap_or_default().to_string(),
                        });
                        if let Some(a) = item["arguments"].as_str().filter(|a| !a.is_empty()) {
                            self.had_args.insert(idx);
                            out.push(Event::ToolArgs { key: idx, delta: a.to_string() });
                        }
                    }
                    Some("message") if commentary(item) => {
                        self.commentary.insert(idx);
                    }
                    _ => {}
                }
            }
            "response.output_text.delta" => {
                self.text_seen.insert(idx);
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    if self.commentary.contains(&idx) {
                        out.push(Event::Reasoning(d.to_string()));
                    } else {
                        visible_text(idx, &mut self.visible, d.to_string(), out);
                    }
                }
            }
            "response.refusal.delta" => {
                self.text_seen.insert(idx);
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    out.push(Event::Refusal(d.to_string()));
                }
            }
            "response.reasoning_summary_part.added" => {
                let n = self.reasoning_parts.entry(idx).or_insert(0);
                if *n > 0 {
                    out.push(Event::Reasoning("\n\n".into()));
                }
                *n += 1;
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.reasoning_seen.insert(idx);
                    out.push(Event::Reasoning(d.to_string()));
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.had_args.insert(idx);
                    out.push(Event::ToolArgs { key: idx, delta: d.to_string() });
                }
            }
            "response.output_item.done" => {
                let item = &v["item"];
                match item["type"].as_str() {
                    Some("reasoning") => {
                        // Some upstreams send the reasoning text only on the finished item.
                        if !self.reasoning_seen.contains(&idx)
                            && let Some(text) = reasoning_text(item)
                        {
                            out.push(Event::Reasoning(text));
                        }
                        if let Some(enc) = item["encrypted_content"].as_str().filter(|s| !s.is_empty()) {
                            out.push(Event::ReasoningSig(sig_from_encrypted(enc)));
                        }
                    }
                    Some("function_call") => {
                        let recovered = !self.started_tools.remove(&idx);
                        if recovered {
                            out.push(Event::ToolStart {
                                key: idx,
                                id: item["call_id"].as_str().unwrap_or_default().to_string(),
                                name: item["name"].as_str().unwrap_or_default().to_string(),
                            });
                        }
                        if recovered || !self.had_args.contains(&idx) {
                            out.push(Event::ToolArgs { key: idx, delta: args_string(&item["arguments"]) });
                        }
                        out.push(Event::ToolEnd { key: idx });
                    }
                    Some("custom_tool_call") => {
                        if !self.started_tools.remove(&idx) {
                            out.push(Event::ToolStart {
                                key: idx,
                                id: item["call_id"].as_str().unwrap_or_default().to_string(),
                                name: item["name"].as_str().unwrap_or_default().to_string(),
                            });
                        }
                        let input = item["input"].as_str().unwrap_or_default();
                        out.push(Event::ToolArgs { key: idx, delta: json!({ "input": input }).to_string() });
                        out.push(Event::ToolEnd { key: idx });
                    }
                    Some("message") if self.commentary.remove(&idx) || commentary(item) => {
                        commentary_events(item, self.text_seen.contains(&idx), out)
                    }
                    Some("message") if !self.text_seen.contains(&idx) => {
                        message_events(item, idx, &mut self.visible, out)
                    }
                    Some("image_generation_call") => out.extend(image_event(item)),
                    Some("web_search_call") => out.push(Event::WebSearch(web_search(item))),
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                let r = &v["response"];
                if let Some(u) = usage_of(&r["usage"]) {
                    out.push(Event::Usage(u));
                }
                out.push(Event::Finish(finish_of(r)));
            }
            "response.failed" => {
                let e = if v["response"]["error"].is_object() { &v["response"]["error"] } else { error_object(v) };
                out.push(Event::Error {
                    status: status_of_error(e),
                    message: e["message"].as_str().unwrap_or("response failed").to_string(),
                });
            }
            "error" => {
                let e = error_object(v);
                out.push(Event::Error {
                    status: frame_status(v).unwrap_or_else(|| status_of_error(e)),
                    message: e["message"].as_str().unwrap_or("upstream error").to_string(),
                });
            }
            _ => {}
        }
    }
}

/// A reasoning item's text: its summary, or else its raw reasoning content. Reference: CLIProxyAPI a68c7d8e.
fn reasoning_text(item: &Value) -> Option<String> {
    ["summary", "content"].into_iter().find_map(|field| {
        let parts = item[field]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str().filter(|text| !text.is_empty()))
            .collect::<Vec<_>>();
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    })
}

pub fn full_to_events(v: &Value) -> Vec<Event> {
    let r = if v["response"].is_object() { &v["response"] } else { v };
    let mut out = Vec::new();
    // A failed response can still arrive with HTTP 200, and must not read as an empty success.
    if r["status"] == "failed" {
        let e = &r["error"];
        out.push(Event::Error {
            status: status_of_error(e),
            message: e["message"].as_str().unwrap_or("response failed").to_string(),
        });
    }
    let mut visible = None;
    for (i, item) in r["output"].as_array().into_iter().flatten().enumerate() {
        match item["type"].as_str() {
            Some("reasoning") => {
                if let Some(text) = reasoning_text(item) {
                    out.push(Event::Reasoning(text));
                }
                if let Some(enc) = item["encrypted_content"].as_str().filter(|s| !s.is_empty()) {
                    out.push(Event::ReasoningSig(sig_from_encrypted(enc)));
                }
            }
            Some("message") if commentary(item) => commentary_events(item, false, &mut out),
            Some("message") => message_events(item, i, &mut visible, &mut out),
            Some("image_generation_call") => out.extend(image_event(item)),
            Some("web_search_call") => out.push(Event::WebSearch(web_search(item))),
            Some("function_call") => {
                out.push(Event::ToolStart {
                    key: i,
                    id: item["call_id"].as_str().unwrap_or_default().to_string(),
                    name: item["name"].as_str().unwrap_or_default().to_string(),
                });
                out.push(Event::ToolArgs { key: i, delta: args_string(&item["arguments"]) });
            }
            Some("custom_tool_call") => {
                out.push(Event::ToolStart {
                    key: i,
                    id: item["call_id"].as_str().unwrap_or_default().to_string(),
                    name: item["name"].as_str().unwrap_or_default().to_string(),
                });
                let input = item["input"].as_str().unwrap_or_default();
                out.push(Event::ToolArgs { key: i, delta: json!({ "input": input }).to_string() });
            }
            _ => {}
        }
    }
    if let Some(u) = usage_of(&r["usage"]) {
        out.push(Event::Usage(u));
    }
    out.push(Event::Finish(finish_of(r)));
    out
}

// ------------------------------------------------------------- stream renderer

enum Item {
    None,
    Reasoning { index: usize, id: String, text: String, sig: Option<Sig> },
    Message { index: usize, id: String, text: String, refusal: bool },
}

/// A call stays open until its upstream call ends, so late argument deltas still reach it.
struct ToolItem {
    key: usize,
    index: usize,
    id: String,
    call_id: String,
    name: String,
    args: String,
    custom: bool,
    /// The upstream closed the call. It is finished once more output follows, since only the last output can have
    /// been cut off by the token limit.
    ended: bool,
}

pub struct Renderer {
    id: String,
    model: String,
    created: i64,
    seq: u64,
    started: bool,
    /// The open reasoning or message item.
    item: Item,
    tools: Vec<ToolItem>,
    /// Finished items by output index.
    output: BTreeMap<usize, Value>,
    next: usize,
    usage: Usage,
    finish: Option<Finish>,
    custom: HashSet<String>,
    echo: Value,
    done: bool,
}

impl Renderer {
    pub fn new(model: &str, req: &Request) -> Self {
        Self {
            id: new_id("resp_"),
            model: model.to_string(),
            created: now_secs(),
            seq: 0,
            started: false,
            item: Item::None,
            tools: Vec::new(),
            output: BTreeMap::new(),
            next: 0,
            usage: Usage::default(),
            finish: None,
            custom: req.custom_tools.keys().cloned().collect(),
            echo: request_echo(req),
            done: false,
        }
    }

    fn emit(&mut self, kind: &'static str, mut data: Value, out: &mut Vec<Frame>) {
        data["type"] = kind.into();
        data["sequence_number"] = self.seq.into();
        self.seq += 1;
        out.push(Frame::named(kind, data.to_string()));
    }

    fn response(&self, status: &str) -> Value {
        let mut r = json!({
            "id": self.id, "object": "response", "created_at": self.created, "status": status,
            "model": self.model, "output": self.output.values().collect::<Vec<_>>(), "error": null,
            "incomplete_details": null,
        });
        merge(&mut r, &self.echo);
        r
    }

    fn ensure_started(&mut self, out: &mut Vec<Frame>) {
        if self.started {
            return;
        }
        self.started = true;
        let r = self.response("in_progress");
        self.emit("response.created", json!({ "response": r }), out);
        let r = self.response("in_progress");
        self.emit("response.in_progress", json!({ "response": r }), out);
    }

    /// Reserves the next output index.
    fn index(&mut self) -> usize {
        self.next += 1;
        self.next - 1
    }

    fn done_item(&mut self, idx: usize, item: Value, out: &mut Vec<Frame>) {
        self.emit("response.output_item.done", json!({ "output_index": idx, "item": item }), out);
        self.output.insert(idx, item);
    }

    /// Finishes the open reasoning or message item.
    fn close(&mut self, out: &mut Vec<Frame>) {
        self.close_as("completed", out);
    }

    fn close_as(&mut self, status: &str, out: &mut Vec<Frame>) {
        match std::mem::replace(&mut self.item, Item::None) {
            Item::None => {}
            Item::Reasoning { index: idx, id, text, sig } => {
                let mut summary = vec![];
                if !text.is_empty() {
                    let part = json!({ "type": "summary_text", "text": text });
                    self.emit(
                        "response.reasoning_summary_text.done",
                        json!({ "item_id": id, "output_index": idx, "summary_index": 0, "text": text }),
                        out,
                    );
                    self.emit(
                        "response.reasoning_summary_part.done",
                        json!({ "item_id": id, "output_index": idx, "summary_index": 0, "part": part }),
                        out,
                    );
                    summary.push(part);
                }
                let mut item = json!({ "id": id, "type": "reasoning", "summary": summary });
                if let Some(s) = &sig {
                    item["encrypted_content"] = sig_to_encrypted(s).into();
                }
                self.done_item(idx, item, out);
            }
            Item::Message { index: idx, id, text, refusal } => {
                let (part, kind, field) = if refusal {
                    (json!({ "type": "refusal", "refusal": text }), "response.refusal.done", "refusal")
                } else {
                    (
                        json!({ "type": "output_text", "text": text, "annotations": [] }),
                        "response.output_text.done",
                        "text",
                    )
                };
                self.emit(kind, json!({ "item_id": id, "output_index": idx, "content_index": 0, field: text }), out);
                self.emit(
                    "response.content_part.done",
                    json!({ "item_id": id, "output_index": idx, "content_index": 0, "part": part }),
                    out,
                );
                let item =
                    json!({ "id": id, "type": "message", "status": status, "role": "assistant", "content": [part] });
                self.done_item(idx, item, out);
            }
        }
    }

    fn close_tool(&mut self, tool: ToolItem, status: &str, out: &mut Vec<Frame>) {
        let ToolItem { index: idx, id, call_id, name, args, custom, .. } = tool;
        let args = if args.is_empty() { "{}".to_string() } else { args };
        let item = if custom {
            let input = custom_input(&args);
            self.emit(
                "response.custom_tool_call_input.delta",
                json!({ "item_id": id, "output_index": idx, "delta": input }),
                out,
            );
            self.emit(
                "response.custom_tool_call_input.done",
                json!({ "item_id": id, "output_index": idx, "input": input }),
                out,
            );
            json!({ "id": id, "type": "custom_tool_call", "status": status, "call_id": call_id, "name": name, "input": input })
        } else {
            self.emit(
                "response.function_call_arguments.done",
                json!({ "item_id": id, "output_index": idx, "arguments": args }),
                out,
            );
            json!({ "id": id, "type": "function_call", "status": status, "call_id": call_id, "name": name, "arguments": args })
        };
        self.done_item(idx, item, out);
    }

    fn open_reasoning(&mut self, out: &mut Vec<Frame>) {
        self.close(out);
        let id = new_id("rs_");
        let idx = self.index();
        self.emit(
            "response.output_item.added",
            json!({ "output_index": idx, "item": { "id": id, "type": "reasoning", "summary": [] } }),
            out,
        );
        self.item = Item::Reasoning { index: idx, id, text: String::new(), sig: None };
    }

    /// Appends reasoning text, starting a reasoning item unless one without a signature is open.
    fn reasoning(&mut self, delta: &str, out: &mut Vec<Frame>) {
        if !matches!(self.item, Item::Reasoning { sig: None, .. }) {
            self.open_reasoning(out);
        }
        if let Item::Reasoning { index, id, text, .. } = &mut self.item {
            let (idx, id) = (*index, id.clone());
            let first = text.is_empty();
            text.push_str(delta);
            if first {
                self.emit(
                    "response.reasoning_summary_part.added",
                    json!({ "item_id": id, "output_index": idx, "summary_index": 0, "part": { "type": "summary_text", "text": "" } }),
                    out,
                );
            }
            self.emit(
                "response.reasoning_summary_text.delta",
                json!({ "item_id": id, "output_index": idx, "summary_index": 0, "delta": delta }),
                out,
            );
        }
    }

    /// Starts a function or custom tool call item.
    fn open_tool(&mut self, key: usize, call_id: &str, name: &str, out: &mut Vec<Frame>) {
        self.close(out);
        let custom = self.custom.contains(name);
        let id = new_id(if custom { "ctc_" } else { "fc_" });
        let idx = self.index();
        let item = if custom {
            json!({ "id": id, "type": "custom_tool_call", "status": "in_progress", "call_id": call_id, "name": name, "input": "" })
        } else {
            json!({ "id": id, "type": "function_call", "status": "in_progress", "call_id": call_id, "name": name, "arguments": "" })
        };
        self.emit("response.output_item.added", json!({ "output_index": idx, "item": item }), out);
        let (call_id, name) = (call_id.to_string(), name.to_string());
        self.tools.push(ToolItem { key, index: idx, id, call_id, name, args: String::new(), custom, ended: false });
    }

    /// Appends text or refusal content, starting a message item of that kind if needed.
    fn content(&mut self, delta: &str, refusal: bool, out: &mut Vec<Frame>) {
        if !matches!(self.item, Item::Message { refusal: r, .. } if r == refusal) {
            self.close(out);
            let id = new_id("msg_");
            let idx = self.index();
            self.emit(
                "response.output_item.added",
                json!({ "output_index": idx, "item": { "id": id, "type": "message", "status": "in_progress", "role": "assistant", "content": [] } }),
                out,
            );
            let part = if refusal {
                json!({ "type": "refusal", "refusal": "" })
            } else {
                json!({ "type": "output_text", "text": "", "annotations": [] })
            };
            self.emit(
                "response.content_part.added",
                json!({ "item_id": id, "output_index": idx, "content_index": 0, "part": part }),
                out,
            );
            self.item = Item::Message { index: idx, id, text: String::new(), refusal };
        }
        if let Item::Message { index, id, text, .. } = &mut self.item {
            text.push_str(delta);
            let data = json!({ "item_id": id, "output_index": index, "content_index": 0, "delta": delta });
            let kind = if refusal { "response.refusal.delta" } else { "response.output_text.delta" };
            self.emit(kind, data, out);
        }
    }
}

fn merge(dst: &mut Value, src: &Value) {
    if let (Some(d), Some(s)) = (dst.as_object_mut(), src.as_object()) {
        for (k, v) in s {
            d.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
}

fn tool_choice(req: &Request) -> Value {
    match &req.tool_choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Tool(n) if req.custom_tools.contains_key(n) => json!({ "type": "custom", "name": n }),
        // A Claude client forces its web search by the tool's name, which is no function here.
        ToolChoice::Tool(n) if req.web_search.is_some() && !req.tools.iter().any(|tool| tool.name == *n) => {
            json!({ "type": "web_search" })
        }
        ToolChoice::Tool(n) => json!({ "type": "function", "name": n }),
    }
}

/// Request parameters echoed back on the response object.
fn request_echo(req: &Request) -> Value {
    json!({
        "parallel_tool_calls": req.parallel_tool_calls.unwrap_or(true),
        "tool_choice": tool_choice(req),
        "tools": [],
        "store": false,
        "reasoning": { "effort": req.thinking.and_then(Thinking::effort), "summary": "auto" },
    })
}

fn error_code(status: u16) -> &'static str {
    match status {
        429 => "rate_limit_exceeded",
        400 | 404 | 413 | 422 => "invalid_request_error",
        401 | 403 => "invalid_api_key",
        503 | 529 => "server_is_overloaded",
        _ => "server_error",
    }
}

/// A custom tool's raw input from its JSON arguments: the `input` field, or the only string field when the model
/// named it otherwise, as `patch`. Anything else is passed on as it came.
pub(super) fn custom_input(args: &str) -> String {
    let value = parse_args(args);
    if let Some(input) = value["input"].as_str() {
        return input.to_string();
    }
    match value.as_object().map(|object| object.values().collect::<Vec<_>>()).as_deref() {
        Some([Value::String(input)]) => input.clone(),
        _ => args.to_string(),
    }
}

fn usage_json(u: &Usage) -> Value {
    json!({
        "input_tokens": u.prompt_total(),
        "input_tokens_details": { "cached_tokens": u.cache_read },
        "output_tokens": u.output,
        "output_tokens_details": { "reasoning_tokens": u.reasoning },
        "total_tokens": u.prompt_total() + u.output,
    })
}

impl StreamRenderer for Renderer {
    fn push(&mut self, ev: &Event, out: &mut Vec<Frame>) {
        match ev {
            Event::Usage(u) => return self.usage.merge(u),
            Event::Finish(f) => return self.finish = Some(*f),
            _ => {}
        }
        self.ensure_started(out);
        if !matches!(ev, Event::ToolArgs { .. } | Event::ToolEnd { .. }) {
            let (ended, open) = std::mem::take(&mut self.tools).into_iter().partition(|tool| tool.ended);
            self.tools = open;
            for tool in ended {
                self.close_tool(tool, "completed", out);
            }
        }
        match ev {
            Event::Reasoning(t) => self.reasoning(t, out),
            Event::ReasoningSig(s) => {
                if !matches!(self.item, Item::Reasoning { sig: None, .. }) {
                    self.open_reasoning(out);
                }
                if let Item::Reasoning { sig, .. } = &mut self.item {
                    *sig = Some(s.clone());
                }
            }
            Event::ReasoningEnd if matches!(self.item, Item::Reasoning { .. }) => self.close(out),
            // Codex keeps it as an encrypted reasoning item and sends it back, so Claude's reasoning chain survives.
            Event::RedactedReasoning(data) => {
                self.close(out);
                let idx = self.index();
                let item = json!({ "id": new_id("rs_"), "type": "reasoning", "summary": [],
                    "encrypted_content": format!("{CLAUDE_REDACTED}{data}") });
                self.emit("response.output_item.added", json!({ "output_index": idx, "item": item }), out);
                self.done_item(idx, item, out);
            }
            Event::Text(t) => self.content(t, false, out),
            Event::Refusal(t) => self.content(t, true, out),
            Event::ToolStart { key, id, name } => self.open_tool(*key, id, name, out),
            Event::ToolArgs { key, delta } => {
                if let Some(tool) = self.tools.iter_mut().find(|tool| tool.key == *key) {
                    tool.args.push_str(delta);
                    if !tool.custom {
                        let data = json!({ "item_id": tool.id, "output_index": tool.index, "delta": delta });
                        self.emit("response.function_call_arguments.delta", data, out);
                    }
                }
            }
            Event::ToolEnd { key } => {
                if let Some(tool) = self.tools.iter_mut().find(|tool| tool.key == *key) {
                    tool.ended = true;
                }
            }
            Event::WebSearch(search) => {
                self.close(out);
                let idx = self.index();
                let id = if search.id.is_empty() { new_id("ws_") } else { search.id.clone() };
                let sources: Vec<Value> =
                    search.results.iter().map(|page| json!({ "type": "url", "url": page.url })).collect();
                let action = json!({ "type": "search", "query": search.query, "sources": sources });
                let item = json!({ "id": id, "type": "web_search_call", "status": "in_progress", "action": action });
                self.emit("response.output_item.added", json!({ "output_index": idx, "item": item }), out);
                let mut item = item;
                item["status"] = "completed".into();
                self.done_item(idx, item, out);
            }
            Event::Image { mime, data } => {
                self.close(out);
                let idx = self.index();
                let format = mime.rsplit('/').next().unwrap_or("png");
                let item = json!({
                    "id": new_id("ig_"), "type": "image_generation_call", "status": "completed",
                    "result": data, "output_format": format,
                });
                self.emit("response.output_item.added", json!({ "output_index": idx, "item": item }), out);
                self.done_item(idx, item, out);
            }
            Event::Error { status, message } => {
                self.close_all("incomplete", out);
                self.done = true;
                let mut r = self.response("failed");
                let code = if super::context_overflow(message) {
                    "context_length_exceeded"
                } else if *status == 403 && message == "error code: 1010" {
                    "unauthorized_client"
                } else {
                    error_code(*status)
                };
                r["error"] = json!({ "code": code, "message": message });
                self.emit("response.failed", json!({ "response": r }), out);
            }
            _ => {}
        }
    }

    fn finish(&mut self, out: &mut Vec<Frame>) {
        if self.done {
            return;
        }
        let response = self.complete(out);
        let kind = if response["status"] == "incomplete" { "response.incomplete" } else { "response.completed" };
        self.emit(kind, json!({ "response": response }), out);
    }
}

impl Renderer {
    fn complete(&mut self, out: &mut Vec<Frame>) -> Value {
        self.done = true;
        self.ensure_started(out);
        // Output cut off by the token limit is incomplete, so Codex does not run a tool call whose arguments end
        // early. Reference: CLIProxyAPI claudeResponsesOutputStatus.
        let cut = matches!(self.finish, Some(Finish::Length | Finish::ContextExceeded));
        self.close_all(if cut { "incomplete" } else { "completed" }, out);
        // Reference: CLIProxyAPI claudeResponsesTerminalState. Codex continues a turn that did not end. Output cut
        // off by the context window is incomplete rather than failed: Codex drops a failed response's usage, and
        // context_length_exceeded means the input alone is too long.
        let status = match self.finish {
            Some(Finish::Length | Finish::ContextExceeded | Finish::Filter) => "incomplete",
            _ => "completed",
        };
        let mut r = self.response(status);
        r["usage"] = usage_json(&self.usage);
        match self.finish {
            Some(Finish::Length | Finish::ContextExceeded) => {
                r["incomplete_details"] = json!({ "reason": "max_output_tokens" })
            }
            Some(Finish::Filter) => r["incomplete_details"] = json!({ "reason": "content_filter" }),
            Some(Finish::Pause) => r["end_turn"] = false.into(),
            _ => {}
        }
        r
    }

    /// Finishes every open item. `status` applies to the last one only, the only output a stop can cut off; an open
    /// message or reasoning item is always the last.
    fn close_all(&mut self, status: &str, out: &mut Vec<Frame>) {
        self.close_as(status, out);
        let last = self.next.saturating_sub(1);
        for tool in std::mem::take(&mut self.tools) {
            let status = if tool.index == last { status } else { "completed" };
            self.close_tool(tool, status, out);
        }
    }
}

pub fn render_full(agg: &Aggregate, model: &str, req: &Request) -> Value {
    let mut r = Renderer::new(model, req);
    let mut sink = Vec::new();
    for (key, p) in agg.parts.iter().enumerate() {
        match p {
            Part::Text(t) => r.push(&Event::Text(t.clone()), &mut sink),
            Part::Refusal(t) => r.push(&Event::Refusal(t.clone()), &mut sink),
            Part::Image(Image::Base64 { mime, data }) => {
                r.push(&Event::Image { mime: mime.clone(), data: data.clone() }, &mut sink)
            }
            Part::Reasoning { text, sig } => {
                if !text.is_empty() {
                    r.push(&Event::Reasoning(text.clone()), &mut sink);
                }
                if let Some(s) = sig {
                    r.push(&Event::ReasoningSig(s.clone()), &mut sink);
                }
                r.push(&Event::ReasoningEnd, &mut sink);
            }
            Part::ToolCall { id, name, args, .. } => {
                r.push(&Event::ToolStart { key, id: id.clone(), name: name.clone() }, &mut sink);
                r.push(&Event::ToolArgs { key, delta: args.clone() }, &mut sink);
                r.push(&Event::ToolEnd { key }, &mut sink);
            }
            Part::WebSearch(search) => r.push(&Event::WebSearch(search.clone()), &mut sink),
            Part::RedactedReasoning(data) => r.push(&Event::RedactedReasoning(data.clone()), &mut sink),
            _ => {}
        }
    }
    r.usage = agg.usage.clone();
    r.finish = agg.finish;
    r.complete(&mut sink)
}
