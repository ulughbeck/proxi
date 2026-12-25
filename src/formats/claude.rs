//! Anthropic Messages API.

use serde_json::{Value, json};

use super::{Frame, StreamParser, StreamRenderer, blank, params_or_empty, text_of};
use crate::ir::*;
use crate::sse::SseEvent;

/// Foreign reasoning state rides in the thinking `signature` so Claude clients
/// (Claude Code) send it back on the next turn.
const CODEX_SIG: &str = "cpx-codex:";
const GEMINI_SIG: &str = "cpx-gemini:";
/// Marks thinking that was GPT's commentary. Reference: CLIProxyAPI's `cpa:commentary:v1`.
pub(crate) const COMMENTARY_SIG: &str = "cpx-commentary:";

fn sig_from_signature(s: &str) -> Sig {
    if let Some(details) = s.strip_prefix("cpx-chat:").and_then(|value| serde_json::from_str::<Vec<Value>>(value).ok())
    {
        Sig::Chat(details)
    } else if s == COMMENTARY_SIG {
        Sig::Commentary
    } else if let Some(enc) = s.strip_prefix(CODEX_SIG) {
        Sig::Codex(enc.to_string())
    } else if let Some(signature) = s.strip_prefix(GEMINI_SIG) {
        Sig::Gemini(signature.to_string())
    } else {
        Sig::Claude(s.to_string())
    }
}

fn sig_to_signature(sig: &Sig) -> String {
    match sig {
        Sig::Chat(details) => format!("cpx-chat:{}", serde_json::to_string(details).expect("JSON reasoning details")),
        Sig::Claude(s) => s.clone(),
        Sig::Codex(encrypted) => format!("{CODEX_SIG}{encrypted}"),
        Sig::Gemini(signature) => format!("{GEMINI_SIG}{signature}"),
        Sig::Commentary => COMMENTARY_SIG.into(),
    }
}

// ------------------------------------------------------------------ request in

pub fn parse_request(v: &Value) -> Result<Request, String> {
    let mut req = Request {
        max_tokens: v["max_tokens"].as_u64(),
        temperature: v["temperature"].as_f64(),
        top_p: v["top_p"].as_f64(),
        ..Default::default()
    };
    req.stop = v["stop_sequences"]
        .as_array()
        .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
        .unwrap_or_default();

    match &v["system"] {
        Value::String(s) if !s.is_empty() => req.system.push(s.clone()),
        Value::Array(blocks) => {
            for b in blocks {
                // Claude Code's billing line means nothing to another model, and its per-conversation fingerprint
                // would start every prompt differently. Reference: CLIProxyAPI IsClaudeCodeAttributionSystemText.
                if let Some(t) =
                    b["text"].as_str().filter(|t| !t.is_empty() && !t.starts_with("x-anthropic-billing-header:"))
                {
                    req.system.push(t.to_string());
                }
            }
        }
        _ => {}
    }

    req.thinking = crate::thinking::Thinking::from_claude(v);
    // `display` counts only with thinking that is on. Another model shows its thoughts for either visible mode.
    // Reference: CLIProxyAPI claudeSummaryConfigFromGetter, commit 13fdcc5e.
    if matches!(v["thinking"]["type"].as_str(), Some("enabled" | "adaptive")) {
        req.summary = match v["thinking"]["display"].as_str() {
            Some("summarized" | "updates") => Some(true),
            Some("omitted") => Some(false),
            _ => None,
        };
    }
    req.fast = v["speed"] == "fast";
    // Anthropic's structured output is always enforced, and OpenAI enforces a schema only in strict mode, whose rules
    // are narrower. Claude Code's own session-title schema breaks them, so such a schema goes unenforced rather than
    // refused. Reference: CLIProxyAPI aa365277.
    let format = &v["output_config"]["format"];
    if format["type"] == "json_schema" {
        req.response_format = Some(ResponseFormat::JsonSchema {
            name: "response".into(),
            schema: format["schema"].clone(),
            strict: !loose(&format["schema"]),
        });
    }

    let messages = v["messages"].as_array().ok_or("`messages` must be an array")?;
    let mut added = Vec::new();
    for m in messages {
        let role = match m["role"].as_str() {
            Some("assistant") => Role::Assistant,
            // A mid-conversation system message keeps its place.
            Some("system") => {
                let t = text_of(&m["content"]);
                if !t.is_empty() {
                    req.messages.push(Message { role: Role::System, parts: vec![Part::Text(t)] });
                }
                // Claude Code can declare a tool in the middle of the conversation. Another model only sees tools
                // in the request's list, so the definition joins it. Reference: CLIProxyAPI 12d97cfe.
                for block in m["content"].as_array().into_iter().flatten() {
                    let definition = &block["tool"]["definition"];
                    if block["type"] == "tool_addition"
                        && !web_search_tool(definition)
                        && let Some(tool) = parse_tool(definition)
                    {
                        added.push(tool);
                    }
                }
                continue;
            }
            _ => Role::User,
        };
        req.messages.push(Message { role, parts: blocks_to_parts(&m["content"]) });
    }
    req.messages = merge_adjacent(req.messages);

    for t in v["tools"].as_array().into_iter().flatten() {
        if web_search_tool(t) {
            req.web_search = Some(SearchTool {
                allowed_domains: t.get("allowed_domains").filter(|v| !v.is_null()).cloned(),
                blocked_domains: t.get("blocked_domains").filter(|v| !v.is_null()).cloned(),
                user_location: t.get("user_location").filter(|v| !v.is_null()).cloned(),
                max_uses: t["max_uses"].as_u64(),
            });
            continue;
        }
        req.tools.extend(parse_tool(t));
    }
    // A tool declared again later replaces the earlier one in place.
    for tool in added {
        match req.tools.iter_mut().find(|existing| existing.name == tool.name) {
            Some(existing) => *existing = tool,
            None => req.tools.push(tool),
        }
    }
    req.tool_choice = match v["tool_choice"]["type"].as_str() {
        Some("any") => ToolChoice::Required,
        Some("none") => ToolChoice::None,
        Some("tool") => ToolChoice::Tool(v["tool_choice"]["name"].as_str().unwrap_or_default().to_string()),
        _ => ToolChoice::Auto,
    };
    if v["tool_choice"]["disable_parallel_tool_use"].as_bool() == Some(true) {
        req.parallel_tool_calls = Some(false);
    }
    Ok(req)
}

/// A client-defined tool. Anthropic-defined server/client tools (bash_*, ...) have no schema.
fn parse_tool(t: &Value) -> Option<Tool> {
    let name = t["name"].as_str()?;
    t.get("input_schema")?;
    Some(Tool {
        name: name.to_string(),
        description: t["description"].as_str().unwrap_or_default().to_string(),
        parameters: params_or_empty(&t["input_schema"]),
        strict: t["strict"] == true,
    })
}

fn blocks_to_parts(content: &Value) -> Vec<Part> {
    let blocks = match content {
        Value::String(s) => return vec![Part::Text(s.clone())],
        Value::Array(b) => b,
        _ => return vec![],
    };
    let mut parts = Vec::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => {
                if let Some(t) = b["text"].as_str() {
                    parts.push(Part::Text(t.to_string()));
                }
            }
            Some("image") => {
                let src = &b["source"];
                match src["type"].as_str() {
                    Some("base64") => parts.push(Part::Image(Image::Base64 {
                        mime: src["media_type"].as_str().unwrap_or("image/png").to_string(),
                        data: src["data"].as_str().unwrap_or_default().to_string(),
                    })),
                    Some("url") => {
                        parts.push(Part::Image(Image::Url(src["url"].as_str().unwrap_or_default().to_string())))
                    }
                    _ => {}
                }
            }
            Some("thinking") => parts.push(Part::Reasoning {
                text: b["thinking"].as_str().unwrap_or_default().to_string(),
                sig: b["signature"].as_str().filter(|s| !s.is_empty()).map(sig_from_signature),
            }),
            Some("redacted_thinking") => {
                parts.push(Part::RedactedReasoning(b["data"].as_str().unwrap_or_default().to_string()))
            }
            Some("tool_use") => parts.push(Part::ToolCall {
                id: b["id"].as_str().unwrap_or_default().to_string(),
                name: b["name"].as_str().unwrap_or_default().to_string(),
                args: b["input"].to_string(),
            }),
            Some("tool_result") => parts.push(Part::ToolResult {
                id: b["tool_use_id"].as_str().unwrap_or_default().to_string(),
                content: blocks_to_parts(&b["content"]),
                is_error: b["is_error"].as_bool().unwrap_or(false),
            }),
            // Claude Code's tool search names the deferred tools it loads. A translated request offers every tool
            // from the start, so the model is told the tool is there. A `tool_addition` that defines a tool joins the
            // request's tools, and the markers for tools coming and going have nothing else to do.
            Some("tool_reference") => {
                if let Some(name) = b["tool_name"].as_str().or(b["name"].as_str()) {
                    parts.push(Part::Text(format!("Loaded the {name} tool; it can be called now.")));
                }
            }
            Some("server_tool_use") if b["name"] == "web_search" => parts.push(Part::WebSearch(WebSearch {
                id: b["id"].as_str().unwrap_or_default().to_string(),
                query: b["input"]["query"].as_str().unwrap_or_default().to_string(),
                results: Vec::new(),
            })),
            Some("web_search_tool_result") => {
                let id = b["tool_use_id"].as_str().unwrap_or_default();
                let pages = web_pages(&b["content"]);
                match parts.iter_mut().rev().find_map(|part| match part {
                    Part::WebSearch(search) if search.id == id => Some(search),
                    _ => None,
                }) {
                    Some(search) => search.results = pages,
                    None => parts.push(Part::WebSearch(WebSearch {
                        id: id.to_string(),
                        query: String::new(),
                        results: pages,
                    })),
                }
            }
            Some("document") => {
                if let Some(document) = crate::document::Document::from_claude(b) {
                    parts.push(Part::Document(document));
                }
                if let Some(t) = b["source"]["data"].as_str().filter(|_| b["source"]["type"] == "text") {
                    parts.push(Part::Text(t.to_string()));
                }
            }
            _ => {}
        }
    }
    parts
}

/// Whether a schema breaks OpenAI's strict-mode rules: some object leaves a property out of `required` or does not
/// close itself with `additionalProperties: false`. Only schema keywords are visited, so a property that happens to
/// be named `properties` is not mistaken for one.
fn loose(schema: &Value) -> bool {
    let Some(object) = schema.as_object() else {
        return schema.as_array().is_some_and(|schemas| schemas.iter().any(loose));
    };
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        let required = object.get("required").and_then(Value::as_array);
        if properties.keys().any(|name| !required.is_some_and(|required| required.iter().any(|r| r == name)))
            || object.get("additionalProperties") != Some(&Value::Bool(false))
            || properties.values().any(loose)
        {
            return true;
        }
    }
    let maps = ["$defs", "definitions"];
    let values = ["items", "prefixItems", "additionalProperties", "anyOf", "oneOf", "allOf", "not"];
    maps.iter().filter_map(|keyword| object.get(*keyword).and_then(Value::as_object)).any(|map| map.values().any(loose))
        || values.iter().filter_map(|keyword| object.get(*keyword)).any(loose)
}

/// Anthropic's hosted web search, in any of its versions.
pub(super) fn web_search_tool(tool: &Value) -> bool {
    tool["type"].as_str().is_some_and(|kind| kind.starts_with("web_search_"))
}

/// The pages a `web_search_tool_result` block found. An error result found none.
fn web_pages(content: &Value) -> Vec<WebPage> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|result| {
            let url = result["url"].as_str().filter(|url| !url.is_empty())?;
            let title = result["title"].as_str().filter(|title| !title.is_empty()).unwrap_or(url);
            Some(WebPage { url: url.to_string(), title: title.to_string() })
        })
        .collect()
}

// ----------------------------------------------------------------- request out

pub fn sanitize_tool_id(id: &str) -> String {
    let s: String =
        id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    if s.is_empty() { new_id("toolu_") } else { s }
}

fn image_block(img: &Image) -> Value {
    match img {
        Image::Base64 { mime, data } => {
            json!({ "type": "image", "source": { "type": "base64", "media_type": mime, "data": data } })
        }
        Image::Url(u) => json!({ "type": "image", "source": { "type": "url", "url": u } }),
    }
}

pub fn build_request(req: &Request, model: &str) -> Value {
    let mut out = json!({ "model": model });
    let o = out.as_object_mut().unwrap();

    // Other formats let a client ask for more than the model can write, which Claude refuses. Reference: CLIProxyAPI
    // ConvertOpenAIResponsesRequestToClaude.
    let limit = crate::models::get(model).and_then(|entry| entry["max_completion_tokens"].as_u64());
    let max_tokens = match req.max_tokens {
        Some(max_tokens) => limit.map_or(max_tokens, |limit| max_tokens.min(limit)),
        None => crate::thinking::default_max_tokens(model),
    };
    o.insert("max_tokens".into(), max_tokens.into());
    if let Some(thinking) = req.thinking {
        crate::thinking::write(Upstream::Claude, &mut out, thinking, model);
    }
    let mut thinking_on = matches!(out["thinking"]["type"].as_str(), Some("enabled" | "adaptive" | "between_tools"));
    let manual_thinking = out["thinking"]["type"] == "enabled";
    // The newest models omit thinking text unless asked, so a client's summary choice decides it. Claude accepts
    // `display` only with adaptive or manual thinking. Reference: CLIProxyAPI ApplyTranslatedSummaryToClaude.
    if let Some(summary) = req.summary
        && matches!(out["thinking"]["type"].as_str(), Some("enabled" | "adaptive"))
    {
        out["thinking"]["display"] = if summary { "summarized" } else { "omitted" }.into();
    }
    let o = out.as_object_mut().unwrap();

    // Only manual thinking requires a signed thinking block on the last tool turn.
    // Adaptive thinking accepts unsigned history; keep its mode and effort stable.
    if manual_thinking {
        let last_assistant = req.messages.iter().rev().find(|m| m.role == Role::Assistant);
        if let Some(m) = last_assistant {
            let has_tool = m.parts.iter().any(|p| matches!(p, Part::ToolCall { .. }));
            let signed = m
                .parts
                .iter()
                .any(|p| matches!(p, Part::Reasoning { sig: Some(Sig::Claude(_)), .. } | Part::RedactedReasoning(_)));
            if has_tool && !signed {
                o.insert("thinking".into(), json!({ "type": "disabled" }));
                o.remove("output_config");
                thinking_on = false;
            }
        }
    }

    // Claude rejects blank text blocks, and a cache breakpoint on one. Reference: CLIProxyAPI df07b1e5.
    let system: Vec<Value> =
        req.system.iter().filter(|t| !t.trim().is_empty()).map(|t| json!({ "type": "text", "text": t })).collect();
    if !system.is_empty() {
        o.insert("system".into(), system.into());
    }

    // A tool added mid-conversation is declared where it appeared, in a system turn (inline-tools-2026-09-15), so the
    // tool list and the history before it stay the cached prefix. Anthropic takes a system turn only after a user turn
    // and before the next assistant turn or the end, so an addition waits for the next user turn to close. One the
    // model calls before then, or one no user turn closes, joins `tools` instead, and its earlier declarations in place
    // go. The provider moves them all into `tools` for a model or account without inline tools. Reference: CLIProxyAPI
    // 4f105a70, convertOpenAIResponsesRequestToClaude.
    let added: std::collections::BTreeSet<&str> = req
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .filter_map(|p| match p {
            Part::ToolAddition(tool) => Some(tool.name.as_str()),
            _ => None,
        })
        .collect();
    let mut pending: Vec<&Tool> = Vec::new();
    // Additions that join `tools`, each with the number of messages its earlier declarations in place sit within.
    let mut late: Vec<(&Tool, usize)> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    for m in &req.messages {
        pending.extend(m.parts.iter().filter_map(|p| match p {
            Part::ToolAddition(tool) => Some(tool),
            _ => None,
        }));
        let mut blocks = Vec::new();
        let mut results = Vec::new();
        for p in &m.parts {
            match p {
                // Mid-conversation instructions become a reminder in the user turn, which every model accepts
                // wherever it falls.
                Part::Text(t) if m.role == Role::System && !t.trim().is_empty() => blocks.push(json!({
                    "type": "text", "text": format!("<system-reminder>\n{}\n</system-reminder>", t.trim_end())
                })),
                Part::Text(t) if !t.trim().is_empty() => blocks.push(json!({ "type": "text", "text": t })),
                Part::WebSearch(search) => blocks.push(json!({ "type": "text", "text": search.text() })),
                Part::Image(i) => blocks.push(image_block(i)),
                Part::Document(document) => blocks.push(document.claude()),
                // Claude has no commentary of its own to hold GPT's narration, so it stays in the history as text.
                // The marker never goes upstream. Reference: CLIProxyAPI 531721bf, RestoreCodexCommentaryMarkers.
                Part::Reasoning { text, sig: Some(Sig::Commentary) }
                    if m.role == Role::Assistant && !text.trim().is_empty() =>
                {
                    blocks.push(json!({ "type": "text", "text": text }))
                }
                Part::Reasoning { text, sig: Some(Sig::Claude(s)) } if m.role == Role::Assistant => {
                    blocks.push(json!({ "type": "thinking", "thinking": text, "signature": s }))
                }
                Part::RedactedReasoning(d) if m.role == Role::Assistant => {
                    blocks.push(json!({ "type": "redacted_thinking", "data": d }))
                }
                Part::ToolCall { id, name, args, .. } => blocks.push(json!({
                    "type": "tool_use", "id": sanitize_tool_id(id), "name": name, "input": parse_args(args)
                })),
                Part::ToolResult { id, content, is_error, .. } => {
                    let inner: Vec<Value> = content
                        .iter()
                        .filter_map(|c| match c {
                            Part::Text(t) if !t.trim().is_empty() => Some(json!({ "type": "text", "text": t })),
                            Part::Image(i) => Some(image_block(i)),
                            Part::Document(document) => Some(document.claude()),
                            _ => None,
                        })
                        .collect();
                    let mut r = json!({ "type": "tool_result", "tool_use_id": sanitize_tool_id(id), "content": inner });
                    if *is_error {
                        r["is_error"] = true.into();
                    }
                    results.push(r);
                }
                _ => {}
            }
        }
        if results.is_empty() && blocks.is_empty() {
            continue;
        }
        let role = if m.role == Role::Assistant { "assistant" } else { "user" };
        if role == "assistant" && !pending.is_empty() {
            if messages.last().is_some_and(|last| last["role"] != "assistant") {
                messages.push(tool_additions(&mut pending));
            } else {
                for p in &m.parts {
                    if let Part::ToolCall { name, .. } = p
                        && let Some(at) = pending.iter().position(|tool| tool.name == *name)
                    {
                        late.push((pending.remove(at), messages.len()));
                    }
                }
            }
        }
        match messages.last_mut() {
            // Consecutive turns with the same role merge; for user turns, tool_result blocks must lead.
            Some(last) if last["role"] == role => {
                let content = last["content"].as_array_mut().expect("content array");
                if role == "user" {
                    let at = content.iter().take_while(|block| block["type"] == "tool_result").count();
                    content.splice(at..at, results);
                } else {
                    content.extend(results);
                }
                content.extend(blocks);
            }
            _ => {
                results.extend(blocks);
                messages.push(json!({ "role": role, "content": results }));
            }
        }
    }
    if !pending.is_empty() {
        if messages.last().is_some_and(|last| last["role"] != "assistant") {
            messages.push(tool_additions(&mut pending));
        } else {
            late.extend(pending.drain(..).map(|tool| (tool, messages.len())));
        }
    }
    if !late.is_empty() {
        for (index, message) in messages.iter_mut().enumerate().filter(|(_, m)| m["role"] == "system") {
            let content = message["content"].as_array_mut().expect("content array");
            content.retain(|block| {
                !late.iter().any(|(tool, before)| index < *before && block["tool"]["definition"]["name"] == tool.name)
            });
        }
        messages.retain(|m| m["role"] != "system" || m["content"].as_array().is_some_and(|c| !c.is_empty()));
    }
    let inline = messages.iter().any(|m| m["role"] == "system");
    o.insert("messages".into(), messages.into());

    let mut tools: Vec<Value> = req.tools.iter().filter(|t| !added.contains(t.name.as_str())).map(tool_json).collect();
    // A later definition of a tool that joins `tools` replaces the earlier one.
    for (tool, _) in late {
        let tool = tool_json(tool);
        match tools.iter_mut().find(|existing| existing["name"] == tool["name"]) {
            Some(existing) => *existing = tool,
            None => tools.push(tool),
        }
    }
    if let Some(search) = &req.web_search {
        let mut tool = json!({ "type": "web_search_20250305", "name": "web_search" });
        for (field, value) in [
            ("allowed_domains", &search.allowed_domains),
            ("blocked_domains", &search.blocked_domains),
            ("user_location", &search.user_location),
        ] {
            if let Some(value) = value {
                tool[field] = value.clone();
            }
        }
        if let Some(max_uses) = search.max_uses {
            tool["max_uses"] = max_uses.into();
        }
        // First, so the tool-list cache breakpoint stays on a client tool.
        tools.insert(0, tool);
    }
    let offered = !tools.is_empty() || inline;
    if !tools.is_empty() {
        o.insert("tools".into(), tools.into());
    }
    if offered {
        // Tools stay declared when calls are off, so tool_use and tool_result history remains valid.
        let mut tc = match &req.tool_choice {
            ToolChoice::None => json!({ "type": "none" }),
            ToolChoice::Required => json!({ "type": "any" }),
            ToolChoice::Tool(n) => json!({ "type": "tool", "name": n }),
            ToolChoice::Auto => json!({ "type": "auto" }),
        };
        // Forced tool use is incompatible with thinking. Let the model choose instead, keeping any limit on parallel
        // calls.
        if matches!(tc["type"].as_str(), Some("any" | "tool")) && thinking_on {
            tc = json!({ "type": "auto" });
        }
        if req.parallel_tool_calls == Some(false) && tc["type"] != "none" {
            tc["disable_parallel_tool_use"] = true.into();
        }
        o.insert("tool_choice".into(), tc);
    }
    if !thinking_on {
        if let Some(t) = req.temperature {
            o.insert("temperature".into(), t.clamp(0.0, 1.0).into());
        } else if let Some(p) = req.top_p {
            o.insert("top_p".into(), p.into());
        }
    }
    if !req.stop.is_empty() {
        o.insert("stop_sequences".into(), req.stop.clone().into());
    }
    if let Some(ResponseFormat::JsonSchema { schema, .. }) = &req.response_format {
        let oc = o.entry("output_config").or_insert_with(|| json!({}));
        oc["format"] = json!({ "type": "json_schema", "schema": output_schema(schema) });
    }
    o.insert("stream".into(), true.into());
    cache_breakpoints(&mut out);
    if req.responses_tools.searches() {
        tool_search(&mut out, &req.responses_tools);
    }
    out
}

fn tool_json(t: &Tool) -> Value {
    let mut tool = json!({ "name": t.name, "description": t.description, "input_schema": input_schema(&t.parameters) });
    if t.strict {
        tool["strict"] = true.into();
    }
    tool
}

/// A system turn that declares the waiting tools.
fn tool_additions(pending: &mut Vec<&Tool>) -> Value {
    let content: Vec<Value> = pending
        .drain(..)
        .map(|tool| json!({"type":"tool_addition","tool":{"type":"tool_definition","definition":tool_json(tool)}}))
        .collect();
    json!({ "role": "system", "content": content })
}

/// Fits another format's output schema to what Claude's structured output accepts: objects are closed, `oneOf`
/// becomes `anyOf`, and constraints it cannot enforce, such as `minimum` or `maxLength`, move into the description,
/// where they still guide the model. Reference: the Anthropic SDKs' transform_schema.
fn output_schema(schema: &Value) -> Value {
    const FORMATS: &[&str] =
        &["date-time", "time", "date", "duration", "email", "hostname", "uri", "ipv4", "ipv6", "uuid"];
    let Some(source) = schema.as_object() else { return schema.clone() };
    if let Some(reference) = source.get("$ref") {
        return json!({ "$ref": reference });
    }
    let mut rest = source.clone();
    let mut fitted = serde_json::Map::new();
    for keyword in ["$defs", "definitions"] {
        if let Some(Value::Object(defs)) = rest.remove(keyword) {
            let defs = defs.iter().map(|(name, def)| (name.clone(), output_schema(def))).collect();
            fitted.insert(keyword.into(), Value::Object(defs));
        }
    }
    let branches =
        |value: Option<Value>| value.and_then(|v| v.as_array().map(|b| b.iter().map(output_schema).collect()));
    let any_of = rest.remove("anyOf");
    let one_of = rest.remove("oneOf");
    if let Some(any_of) = branches(any_of).or(branches(one_of)) {
        fitted.insert("anyOf".into(), Value::Array(any_of));
    }
    if let Some(all_of) = branches(rest.remove("allOf")) {
        fitted.insert("allOf".into(), Value::Array(all_of));
    }
    for keyword in ["type", "title", "description", "enum", "const", "default"] {
        if let Some(value) = rest.remove(keyword) {
            fitted.insert(keyword.into(), value);
        }
    }
    let types = fitted.get("type").cloned().unwrap_or_default();
    let kinds = |kind: &str| match &types {
        Value::String(t) => t == kind,
        Value::Array(types) => types.iter().any(|t| t == kind),
        _ => false,
    };
    if kinds("object") || rest.contains_key("properties") {
        let properties = rest.remove("properties").and_then(|p| p.as_object().cloned()).unwrap_or_default();
        let properties = properties.iter().map(|(name, property)| (name.clone(), output_schema(property))).collect();
        fitted.insert("properties".into(), Value::Object(properties));
        rest.remove("additionalProperties");
        fitted.insert("additionalProperties".into(), false.into());
        if let Some(required) = rest.remove("required") {
            fitted.insert("required".into(), required);
        }
    }
    if kinds("string")
        && let Some(format) = rest.remove("format")
    {
        match format.as_str() {
            Some(name) if FORMATS.contains(&name) => fitted.insert("format".into(), format),
            _ => rest.insert("format".into(), format),
        };
    }
    if kinds("array") {
        if let Some(items) = rest.remove("items") {
            fitted.insert("items".into(), output_schema(&items));
        }
        match rest.remove("minItems") {
            Some(min) if min == 0 || min == 1 => fitted.insert("minItems".into(), min),
            Some(min) => rest.insert("minItems".into(), min),
            None => None,
        };
    }
    if !rest.is_empty() {
        let constraints: Vec<String> = rest.iter().map(|(keyword, value)| format!("{keyword}: {value}")).collect();
        let constraints = format!("{{{}}}", constraints.join(", "));
        let description = match fitted.get("description").and_then(Value::as_str) {
            Some(description) if !description.is_empty() => format!("{description}\n\n{constraints}"),
            _ => constraints,
        };
        fitted.insert("description".into(), description.into());
    }
    Value::Object(fitted)
}

/// Claude takes only an object schema with no union at its root, while other formats allow one, as Codex desktop's
/// automation tool has. Each object branch's properties join the root; only `allOf` makes its branches' required
/// properties required. Reference: CLIProxyAPI NormalizeClaudeToolInputSchema.
fn input_schema(schema: &Value) -> Value {
    let Some(mut root) = schema.as_object().cloned() else { return json!({ "type": "object", "properties": {} }) };
    let mut properties = root.get("properties").and_then(Value::as_object).cloned().unwrap_or_default();
    for union in ["anyOf", "oneOf", "allOf"] {
        let Some(branches) = root.remove(union) else { continue };
        for branch in branches.as_array().into_iter().flatten() {
            let object = match &branch["type"] {
                Value::Null => true,
                Value::String(kind) => kind == "object",
                Value::Array(kinds) => kinds.iter().any(|kind| kind == "object"),
                _ => false,
            };
            if !object {
                continue;
            }
            for (name, property) in branch["properties"].as_object().into_iter().flatten() {
                properties.entry(name.clone()).or_insert_with(|| property.clone());
            }
            if union == "allOf" {
                let required = root.entry("required").or_insert_with(|| json!([]));
                if let (Some(required), Some(more)) = (required.as_array_mut(), branch["required"].as_array()) {
                    for name in more {
                        if !required.contains(name) {
                            required.push(name.clone());
                        }
                    }
                }
            }
        }
    }
    if root.get("required").and_then(Value::as_array).is_some_and(Vec::is_empty) {
        root.remove("required");
    }
    root.insert("type".into(), "object".into());
    root.insert("properties".into(), properties.into());
    root.into()
}

/// A Responses client's tool search becomes Anthropic's: tools it has not loaded are deferred, and each search
/// result refers to the tools it found.
fn tool_search(body: &mut Value, tools: &ResponsesTools) {
    let mut declared = Vec::new();
    let mut deferred = Vec::new();
    for mut tool in body["tools"].as_array().cloned().unwrap_or_default() {
        if tool["name"].as_str().is_some_and(|name| tools.deferred.contains(name)) {
            tool["defer_loading"] = true.into();
            tool.as_object_mut().expect("tool object").remove("cache_control");
            deferred.push(tool);
        } else {
            declared.push(tool);
        }
    }
    // Deferred tools can't hold the tool-list cache breakpoint, so the last loaded tool does.
    if let Some(tool) = declared.last_mut() {
        tool["cache_control"] = json!({"type": "ephemeral"});
    }
    // A client tool of that name, in `tools` or added mid-conversation, keeps it and the request goes without the
    // anchor.
    let inline = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .any(|block| block["tool"]["definition"]["name"] == "tool_search_deferred_anchor");
    if !inline && !declared.iter().chain(&deferred).any(|tool| tool["name"] == "tool_search_deferred_anchor") {
        declared.push(json!({"name":"tool_search_deferred_anchor","description":"Placeholder that is never loaded; tool search returns the real tools.","input_schema":{"type":"object","properties":{}},"defer_loading":true}));
    }
    declared.extend(deferred);
    body["tools"] = declared.into();
    for message in body["messages"].as_array_mut().into_iter().flatten() {
        for block in message["content"].as_array_mut().into_iter().flatten() {
            if block["type"] == "tool_result"
                && let Some(names) = block["tool_use_id"].as_str().and_then(|id| tools.search_results.get(id))
                && !names.is_empty()
            {
                block["content"] = names
                    .iter()
                    .map(|name| json!({"type":"tool_reference","tool_name":name}))
                    .collect::<Vec<_>>()
                    .into();
            }
        }
    }
}

/// A translated request carries no Anthropic cache controls, so mark the stable prefix the way Claude Code does:
/// the tool list, the system prompt, and the conversation so far. That is three of Anthropic's four breakpoints, and
/// providers add none of their own to a request that already has some. Reference: CLIProxyAPI
/// injectMessagesCacheControl.
fn cache_breakpoints(body: &mut Value) {
    let ephemeral = || json!({ "type": "ephemeral" });
    // `get_mut`, because indexing would add a null `tools` or `system` that Claude rejects.
    if let Some(tool) = body.get_mut("tools").and_then(Value::as_array_mut).and_then(|tools| tools.last_mut()) {
        tool["cache_control"] = ephemeral();
    }
    if let Some(block) = body.get_mut("system").and_then(Value::as_array_mut).and_then(|blocks| blocks.last_mut()) {
        block["cache_control"] = ephemeral();
    }
    if let Some(block) = body["messages"]
        .as_array_mut()
        .and_then(|messages| messages.iter_mut().rev().find(|message| message["role"] == "user"))
        .and_then(|message| message["content"].as_array_mut())
        .and_then(|blocks| blocks.last_mut())
    {
        block["cache_control"] = ephemeral();
    }
}

// --------------------------------------------------------------- stream parser

#[derive(Default)]
pub struct Parser {
    tools: std::collections::HashSet<usize>,
    /// Thinking signatures buffered per block index until `content_block_stop`. Reference: CLIProxyAPI
    /// claude_content_stream.go.
    signatures: std::collections::HashMap<usize, String>,
    /// Open web search calls by block index, with their ID and the input so far.
    searching: std::collections::HashMap<usize, (String, String)>,
    /// Each finished web search call's query, by ID, until its result arrives.
    queries: std::collections::HashMap<String, String>,
}

/// The explanation of a policy or cyber refusal, which Anthropic reports in `stop_details`. A refusal is a fault of
/// the request: another account would refuse it too, and it must not cool this one down. A bare `refusal` stop reason
/// without details stays a normal finish. Reference: CLIProxyAPI c3938b72 and 03a8743c, ClaudePolicyRefusalMessage.
fn policy_refusal(stop_reason: &Value, details: &Value) -> Option<String> {
    let text = |value: &Value| value.as_str().unwrap_or_default().trim().to_ascii_lowercase();
    if !details.is_object() {
        return None;
    }
    let category = text(&details["category"]);
    if text(stop_reason) != "refusal" && text(&details["type"]) != "refusal" && category != "cyber" {
        return None;
    }
    let explanation = details["explanation"].as_str().unwrap_or_default().trim();
    let category = if category.is_empty() { String::new() } else { format!(" ({category})") };
    Some(if explanation.is_empty() {
        format!("claude refusal{category}")
    } else {
        format!("claude refusal{category}: {explanation}")
    })
}

/// The finish of a message, or the request fault when Anthropic refused it for policy.
fn finish_event(stop_reason: &str, container: &Value) -> Event {
    match policy_refusal(&container["stop_reason"], &container["stop_details"]) {
        Some(message) => Event::Error { status: 400, message },
        None => Event::Finish(finish_of(stop_reason)),
    }
}

fn finish_of(s: &str) -> Finish {
    match s {
        "max_tokens" => Finish::Length,
        "model_context_window_exceeded" => Finish::ContextExceeded,
        "pause_turn" => Finish::Pause,
        "tool_use" => Finish::ToolCalls,
        "refusal" | "sensitive" => Finish::Filter,
        _ => Finish::Stop,
    }
}

fn usage_of(u: &Value) -> Usage {
    Usage {
        input: u["input_tokens"].as_u64().unwrap_or(0),
        output: u["output_tokens"].as_u64().unwrap_or(0),
        cache_read: u["cache_read_input_tokens"].as_u64().unwrap_or(0),
        cache_write: u["cache_creation_input_tokens"].as_u64().unwrap_or(0),
        // A part of the output tokens, as in OpenAI's accounting. Reference: CLIProxyAPI 43f5386b.
        reasoning: u["output_tokens_details"]["thinking_tokens"].as_u64().unwrap_or(0),
    }
}

fn status_of_error(kind: &str) -> u16 {
    match kind {
        "invalid_request_error" => 400,
        "authentication_error" => 401,
        "permission_error" => 403,
        "not_found_error" => 404,
        "rate_limit_error" => 429,
        "overloaded_error" => 529,
        _ => 500,
    }
}

impl StreamParser for Parser {
    fn end(&self, ev: &SseEvent) -> Option<super::End> {
        self.end_value(ev.event.as_deref(), &Value::Null)
    }

    fn end_value(&self, event: Option<&str>, _value: &Value) -> Option<super::End> {
        match event {
            Some("message_stop") => Some(super::End::Completed),
            Some("error") => Some(super::End::Failed),
            _ => None,
        }
    }

    fn failed(&self, ev: &SseEvent) -> bool {
        ev.event.as_deref() == Some("error")
            || serde_json::from_str::<Value>(&ev.data).is_ok_and(|value| self.failed_value(ev.event.as_deref(), &value))
    }

    fn failed_value(&self, event: Option<&str>, value: &Value) -> bool {
        event == Some("error") || value["type"] == "error"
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
            Some("ping") => true,
            Some("message_start") => value["message"]["content"].as_array().is_none_or(Vec::is_empty),
            Some("content_block_start") => {
                let block = &value["content_block"];
                match block["type"].as_str() {
                    Some("text") => blank(&block["text"]),
                    Some("thinking") => blank(&block["thinking"]) && blank(&block["signature"]),
                    Some("tool_use") => block["input"].as_object().is_none_or(serde_json::Map::is_empty),
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn feed(&mut self, ev: &SseEvent, out: &mut Vec<Event>) {
        let Ok(v) = serde_json::from_str::<Value>(&ev.data) else { return };
        self.feed_value(ev.event.as_deref(), &v, out);
    }

    fn feed_value(&mut self, event: Option<&str>, v: &Value, out: &mut Vec<Event>) {
        let kind = v["type"].as_str().or(event).unwrap_or_default();
        match kind {
            "message_start" => {
                let m = &v["message"];
                out.push(Event::Usage(usage_of(&m["usage"])));
            }
            "content_block_start" => {
                let key = v["index"].as_u64().unwrap_or(0) as usize;
                let b = &v["content_block"];
                match b["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = b["text"].as_str().filter(|t| !t.is_empty()) {
                            out.push(Event::Text(t.to_string()));
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = b["thinking"].as_str().filter(|t| !t.is_empty()) {
                            out.push(Event::Reasoning(t.to_string()));
                        }
                        if let Some(sig) = b["signature"].as_str().filter(|s| !s.is_empty()) {
                            self.signatures.entry(key).or_default().push_str(sig);
                        }
                    }
                    Some("redacted_thinking") => {
                        out.push(Event::RedactedReasoning(b["data"].as_str().unwrap_or_default().to_string()))
                    }
                    Some("server_tool_use") if b["name"] == "web_search" => {
                        let input = b["input"].as_object().filter(|o| !o.is_empty()).map(|o| Value::Object(o.clone()));
                        let id = b["id"].as_str().unwrap_or_default().to_string();
                        self.searching.insert(key, (id, input.map(|i| i.to_string()).unwrap_or_default()));
                    }
                    Some("web_search_tool_result") => {
                        let id = b["tool_use_id"].as_str().unwrap_or_default().to_string();
                        let query = self.queries.remove(&id).unwrap_or_default();
                        out.push(Event::WebSearch(WebSearch { id, query, results: web_pages(&b["content"]) }));
                    }
                    Some("tool_use") => {
                        self.tools.insert(key);
                        out.push(Event::ToolStart {
                            key,
                            id: b["id"].as_str().unwrap_or_default().to_string(),
                            name: b["name"].as_str().unwrap_or_default().to_string(),
                        });
                        if let Some(input) = b["input"].as_object().filter(|o| !o.is_empty()) {
                            out.push(Event::ToolArgs { key, delta: Value::Object(input.clone()).to_string() });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let key = v["index"].as_u64().unwrap_or(0) as usize;
                let d = &v["delta"];
                match d["type"].as_str() {
                    Some("text_delta") => out.push(Event::Text(d["text"].as_str().unwrap_or_default().to_string())),
                    Some("thinking_delta") => {
                        out.push(Event::Reasoning(d["thinking"].as_str().unwrap_or_default().to_string()))
                    }
                    Some("signature_delta") => {
                        if let Some(sig) = d["signature"].as_str().filter(|s| !s.is_empty()) {
                            self.signatures.entry(key).or_default().push_str(sig);
                        }
                    }
                    Some("input_json_delta") if self.searching.contains_key(&key) => {
                        if let Some((_, input)) = self.searching.get_mut(&key) {
                            input.push_str(d["partial_json"].as_str().unwrap_or_default());
                        }
                    }
                    Some("input_json_delta") => {
                        let p = d["partial_json"].as_str().unwrap_or_default();
                        if !p.is_empty() {
                            out.push(Event::ToolArgs { key, delta: p.to_string() });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let key = v["index"].as_u64().unwrap_or(0) as usize;
                if let Some(sig) = self.signatures.remove(&key).filter(|s| !s.is_empty()) {
                    out.push(Event::ReasoningSig(Sig::Claude(sig)));
                }
                if self.tools.remove(&key) {
                    out.push(Event::ToolEnd { key });
                }
                if let Some((id, input)) = self.searching.remove(&key) {
                    self.queries.insert(id, parse_args(&input)["query"].as_str().unwrap_or_default().to_string());
                }
            }
            "message_stop" => {
                if !self.signatures.is_empty() {
                    let mut remaining: Vec<_> = self.signatures.drain().collect();
                    remaining.sort_by_key(|(key, _)| *key);
                    for (_, sig) in remaining {
                        if !sig.is_empty() {
                            out.push(Event::ReasoningSig(Sig::Claude(sig)));
                        }
                    }
                }
            }
            "message_delta" => {
                if let Some(r) = v["delta"]["stop_reason"].as_str() {
                    out.push(finish_event(r, &v["delta"]));
                }
                if v["usage"].is_object() {
                    out.push(Event::Usage(usage_of(&v["usage"])));
                }
            }
            "error" => {
                let e = &v["error"];
                out.push(Event::Error {
                    status: status_of_error(e["type"].as_str().unwrap_or_default()),
                    message: e["message"].as_str().unwrap_or("upstream error").to_string(),
                });
            }
            _ => {}
        }
    }
}

pub fn full_to_events(v: &Value) -> Vec<Event> {
    let mut out = Vec::new();
    let mut queries = std::collections::HashMap::new();
    for (i, b) in v["content"].as_array().into_iter().flatten().enumerate() {
        match b["type"].as_str() {
            Some("server_tool_use") if b["name"] == "web_search" => {
                queries.insert(b["id"].as_str().unwrap_or_default(), b["input"]["query"].as_str().unwrap_or_default());
            }
            Some("web_search_tool_result") => {
                let id = b["tool_use_id"].as_str().unwrap_or_default();
                let query = queries.get(id).copied().unwrap_or_default().to_string();
                out.push(Event::WebSearch(WebSearch { id: id.to_string(), query, results: web_pages(&b["content"]) }));
            }
            Some("text") => out.push(Event::Text(b["text"].as_str().unwrap_or_default().to_string())),
            Some("thinking") => {
                out.push(Event::Reasoning(b["thinking"].as_str().unwrap_or_default().to_string()));
                if let Some(s) = b["signature"].as_str().filter(|s| !s.is_empty()) {
                    out.push(Event::ReasoningSig(Sig::Claude(s.to_string())));
                }
            }
            Some("redacted_thinking") => {
                out.push(Event::RedactedReasoning(b["data"].as_str().unwrap_or_default().to_string()))
            }
            Some("tool_use") => {
                out.push(Event::ToolStart {
                    key: i,
                    id: b["id"].as_str().unwrap_or_default().to_string(),
                    name: b["name"].as_str().unwrap_or_default().to_string(),
                });
                out.push(Event::ToolArgs { key: i, delta: b["input"].to_string() });
            }
            _ => {}
        }
    }
    out.push(Event::Usage(usage_of(&v["usage"])));
    out.push(finish_event(v["stop_reason"].as_str().unwrap_or("end_turn"), v));
    out
}

// ------------------------------------------------------------- stream renderer

#[derive(Clone, Copy, PartialEq)]
enum Block {
    None,
    Text,
    Thinking,
}

pub struct Renderer {
    id: String,
    model: String,
    started: bool,
    /// The open text or thinking block and its index.
    block: Block,
    index: usize,
    /// Open tool_use blocks as (event key, block index). Each stays open until its upstream call ends, so late
    /// argument deltas still reach the right block.
    tools: Vec<(usize, usize)>,
    /// The tool call whose block is streaming, and the output that arrived while it was, held until it ends. A Claude
    /// stream has one content block open at a time, but an upstream may start a second call, or text, before the
    /// first call's arguments are done. Reference: CLIProxyAPI fecebcca.
    streaming_tool: Option<usize>,
    held: Vec<Event>,
    next: usize,
    usage: Usage,
    finish: Option<Finish>,
    any_tool: bool,
    refused: bool,
    errored: bool,
}

impl Renderer {
    pub fn new(model: &str) -> Self {
        Self {
            id: new_id("msg_"),
            model: model.to_string(),
            started: false,
            block: Block::None,
            index: 0,
            tools: Vec::new(),
            streaming_tool: None,
            held: Vec::new(),
            next: 0,
            usage: Usage::default(),
            finish: None,
            any_tool: false,
            refused: false,
            errored: false,
        }
    }

    /// Releases the output held behind a tool call that ended. A held call that starts holds the rest again.
    fn release(&mut self, out: &mut Vec<Frame>) {
        while self.streaming_tool.is_none() && !self.held.is_empty() {
            for event in std::mem::take(&mut self.held) {
                self.push(&event, out);
            }
        }
    }

    fn ensure_started(&mut self, out: &mut Vec<Frame>) {
        if self.started {
            return;
        }
        self.started = true;
        out.push(Frame::named(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": self.id, "type": "message", "role": "assistant", "model": self.model,
                    "content": [], "stop_reason": null, "stop_sequence": null,
                    "usage": {
                        "input_tokens": self.usage.input, "output_tokens": 0,
                        "cache_read_input_tokens": self.usage.cache_read,
                        "cache_creation_input_tokens": self.usage.cache_write
                    }
                }
            })
            .to_string(),
        ));
    }

    fn stop(index: usize, out: &mut Vec<Frame>) {
        out.push(Frame::named(
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": index }).to_string(),
        ));
    }

    /// Closes the open text or thinking block.
    fn close(&mut self, out: &mut Vec<Frame>) {
        if self.block != Block::None {
            Self::stop(self.index, out);
            self.block = Block::None;
        }
    }

    /// Starts a block after closing any open text or thinking block, and returns its index.
    fn open(&mut self, block: Block, content: Value, out: &mut Vec<Frame>) -> usize {
        self.close(out);
        let index = self.next;
        self.next += 1;
        out.push(Frame::named(
            "content_block_start",
            json!({ "type": "content_block_start", "index": index, "content_block": content }).to_string(),
        ));
        if block != Block::None {
            self.block = block;
            self.index = index;
        }
        index
    }

    fn delta(index: usize, d: Value, out: &mut Vec<Frame>) {
        out.push(Frame::named(
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": index, "delta": d }).to_string(),
        ));
    }

    fn text(&mut self, text: &str, out: &mut Vec<Frame>) {
        if self.block != Block::Text {
            self.open(Block::Text, json!({ "type": "text", "text": "" }), out);
        }
        Self::delta(self.index, json!({ "type": "text_delta", "text": text }), out);
    }
}

/// A web search as Claude's own search reports it: the call with its query, then the pages it found. The pages carry
/// no `encrypted_content`, so a client that sends them back to Claude has them refused; Claude Code only reads them.
/// Reference: CLIProxyAPI codex_claude_response_web_search.go.
fn search_blocks(search: &WebSearch) -> [Value; 2] {
    let id = if search.id.is_empty() { new_id("srvtoolu_") } else { sanitize_tool_id(&search.id) };
    let pages: Vec<Value> = search
        .results
        .iter()
        .map(|page| json!({ "type": "web_search_result", "title": page.title, "url": page.url, "page_age": null }))
        .collect();
    [
        json!({ "type": "server_tool_use", "id": id, "name": "web_search", "input": { "query": search.query } }),
        json!({ "type": "web_search_tool_result", "tool_use_id": id, "content": pages }),
    ]
}

/// A refusal from an OpenAI upstream arrives as content with an ordinary stop; Claude reports it as the stop reason.
fn stop_reason(f: Finish, refused: bool) -> &'static str {
    match f {
        Finish::Stop if refused => "refusal",
        Finish::Stop => "end_turn",
        Finish::Length => "max_tokens",
        Finish::ToolCalls => "tool_use",
        Finish::Filter => "refusal",
        Finish::Pause => "pause_turn",
        Finish::ContextExceeded => "model_context_window_exceeded",
    }
}

impl StreamRenderer for Renderer {
    fn push(&mut self, ev: &Event, out: &mut Vec<Frame>) {
        if let Some(streaming) = self.streaming_tool {
            let own = matches!(ev, Event::ToolArgs { key, .. } | Event::ToolEnd { key } if *key == streaming);
            let passive = matches!(ev, Event::Usage(_) | Event::Finish(_) | Event::Error { .. });
            if !own && !passive {
                self.held.push(ev.clone());
                return;
            }
            if let Event::ToolEnd { .. } = ev {
                self.render(ev, out);
                self.streaming_tool = None;
                self.release(out);
                return;
            }
        }
        if let Event::ToolStart { key, .. } = ev {
            self.streaming_tool = Some(*key);
        }
        self.render(ev, out);
    }

    fn finish(&mut self, out: &mut Vec<Frame>) {
        // A call whose end never came holds nothing back once the stream is over.
        while !self.held.is_empty() {
            self.streaming_tool = None;
            self.release(out);
        }
        self.finish_message(out);
    }
}

impl Renderer {
    fn render(&mut self, ev: &Event, out: &mut Vec<Frame>) {
        if let Event::Usage(u) = ev {
            self.usage.merge(u);
            return;
        }
        self.ensure_started(out);
        match ev {
            Event::Text(t) => self.text(t, out),
            // Claude has no refusal content, so the explanation is text and the stop reason says it was a refusal.
            Event::Refusal(t) => {
                self.refused = true;
                self.text(t, out);
            }
            Event::Reasoning(t) => {
                // Anthropic rejects a whitespace-only thinking block, so whitespace only extends an open one.
                // Reference: CLIProxyAPI 69637a66.
                if self.block != Block::Thinking && t.trim().is_empty() {
                    return;
                }
                if self.block != Block::Thinking {
                    self.open(Block::Thinking, json!({ "type": "thinking", "thinking": "", "signature": "" }), out);
                }
                Self::delta(self.index, json!({ "type": "thinking_delta", "thinking": t }), out);
            }
            Event::ReasoningSig(sig) => {
                if self.block != Block::Thinking {
                    self.open(Block::Thinking, json!({ "type": "thinking", "thinking": "", "signature": "" }), out);
                }
                Self::delta(self.index, json!({ "type": "signature_delta", "signature": sig_to_signature(sig) }), out);
                // A signature ends the thinking block.
                self.close(out);
            }
            Event::ReasoningEnd if self.block == Block::Thinking => self.close(out),
            Event::RedactedReasoning(d) => {
                self.open(Block::Thinking, json!({ "type": "redacted_thinking", "data": d }), out);
                self.close(out);
            }
            Event::ToolStart { key, id, name } => {
                self.any_tool = true;
                let index = self.open(
                    Block::None,
                    json!({ "type": "tool_use", "id": sanitize_tool_id(id), "name": name, "input": {} }),
                    out,
                );
                self.tools.push((*key, index));
            }
            Event::ToolArgs { key, delta } => {
                if let Some(&(_, index)) = self.tools.iter().find(|(k, _)| k == key) {
                    Self::delta(index, json!({ "type": "input_json_delta", "partial_json": delta }), out);
                }
            }
            Event::ToolEnd { key } => {
                if let Some(at) = self.tools.iter().position(|(k, _)| k == key) {
                    Self::stop(self.tools.remove(at).1, out);
                }
            }
            Event::WebSearch(search) => {
                for block in search_blocks(search) {
                    let input = block["input"].clone();
                    let mut start = block;
                    if !input.is_null() {
                        start["input"] = json!({});
                    }
                    let index = self.open(Block::None, start, out);
                    if !input.is_null() {
                        Self::delta(
                            index,
                            json!({ "type": "input_json_delta", "partial_json": input.to_string() }),
                            out,
                        );
                    }
                    Self::stop(index, out);
                }
            }
            Event::Image { mime, data } => {
                // Assistant turns can't carry image blocks; inline it as a markdown data URL.
                self.text(&format!("![image](data:{mime};base64,{data})"), out);
            }
            Event::Finish(f) => self.finish = Some(*f),
            Event::Error { status, message } => {
                self.errored = true;
                out.push(Frame::named("error", super::error_body(Format::Claude, *status, message).to_string()));
            }
            _ => {}
        }
    }

    fn finish_message(&mut self, out: &mut Vec<Frame>) {
        if self.errored {
            return;
        }
        self.ensure_started(out);
        self.close(out);
        for (_, index) in std::mem::take(&mut self.tools) {
            Self::stop(index, out);
        }
        let finish = Finish::settle(self.finish, self.any_tool);
        out.push(Frame::named(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": stop_reason(finish, self.refused), "stop_sequence": null },
                "usage": {
                    "input_tokens": self.usage.input, "output_tokens": self.usage.output,
                    "cache_read_input_tokens": self.usage.cache_read,
                    "cache_creation_input_tokens": self.usage.cache_write
                }
            })
            .to_string(),
        ));
        out.push(Frame::named("message_stop", json!({ "type": "message_stop" }).to_string()));
    }
}

pub fn render_full(agg: &Aggregate, model: &str) -> Value {
    let mut content = Vec::new();
    for p in &agg.parts {
        match p {
            Part::Text(t) | Part::Refusal(t) => content.push(json!({ "type": "text", "text": t })),
            Part::Reasoning { text, sig: None } if text.trim().is_empty() => {}
            Part::Reasoning { text, sig } => {
                let s = sig.as_ref().map(sig_to_signature).unwrap_or_default();
                content.push(json!({ "type": "thinking", "thinking": text, "signature": s }));
            }
            Part::RedactedReasoning(d) => content.push(json!({ "type": "redacted_thinking", "data": d })),
            Part::Image(i) => content.push(json!({ "type": "text", "text": format!("![image]({})", i.to_url()) })),
            Part::ToolCall { id, name, args, .. } => content.push(json!({
                "type": "tool_use", "id": sanitize_tool_id(id), "name": name, "input": parse_args(args)
            })),
            Part::WebSearch(search) => content.extend(search_blocks(search)),
            _ => {}
        }
    }
    let refused = agg.parts.iter().any(|p| matches!(p, Part::Refusal(_)));
    json!({
        "id": new_id("msg_"),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason(agg.finish_reason(), refused),
        "stop_sequence": null,
        "usage": {
            "input_tokens": agg.usage.input,
            "output_tokens": agg.usage.output,
            "cache_read_input_tokens": agg.usage.cache_read,
            "cache_creation_input_tokens": agg.usage.cache_write
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseEvent;

    #[test]
    fn chunked_signature_deltas_assemble_on_content_block_stop() {
        let mut parser = Parser::default();
        let mut events = Vec::new();
        for (kind, data) in [
            (
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-"}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"part2"}}),
            ),
            ("content_block_stop", json!({"type":"content_block_stop","index":0})),
        ] {
            parser.feed(&SseEvent { event: Some(kind.into()), data: data.to_string() }, &mut events);
        }
        let sigs: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::ReasoningSig(Sig::Claude(s)) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(sigs, vec!["sig-part2"]);
    }

    #[test]
    fn consecutive_assistant_messages_merge_into_one_turn() {
        let req = Request {
            messages: vec![
                Message { role: Role::User, parts: vec![Part::Text("hi".into())] },
                Message { role: Role::Assistant, parts: vec![Part::Text("part 1".into())] },
                Message { role: Role::Assistant, parts: vec![Part::Text("part 2".into())] },
            ],
            ..Request::default()
        };
        let built = build_request(&req, "claude-sonnet-4-6");
        let msgs = built["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"].as_array().unwrap().len(), 2);
    }
}
