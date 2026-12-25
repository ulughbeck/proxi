//! Claude Code wire rules shared by streaming, buffered requests, and token counting.

use serde_json::{Value, json};

use super::family::{self, legacy};
use crate::{Error, Result};

pub fn validate_messages(body: &Value, count: bool) -> Result<()> {
    let messages = body["messages"]
        .as_array()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| Error::InvalidRequest("messages must be a nonempty array".into()))?;
    for message in messages {
        let role = message["role"].as_str().unwrap_or_default();
        if !matches!(role, "user" | "assistant")
            && (count || role != "system" || legacy(body["model"].as_str().unwrap_or_default()))
        {
            return Err(Error::InvalidRequest("invalid message role".into()));
        }
        if !message["content"].is_string() && !message["content"].is_array() {
            return Err(Error::InvalidRequest("message content must be a string or array".into()));
        }
        for block in message["content"].as_array().into_iter().flatten() {
            if block["type"].as_str().is_none_or(str::is_empty) {
                return Err(Error::InvalidRequest("content blocks must be typed objects".into()));
            }
        }
    }
    Ok(())
}

pub fn count_body(body: &mut Value) {
    let modern = !legacy(body["model"].as_str().unwrap_or_default());
    let system = body.as_object_mut().and_then(|b| b.shift_remove("system"));
    let mut reminders = Vec::new();
    for block in match system {
        Some(Value::String(s)) => vec![json!({"text":s})],
        Some(Value::Array(b)) => b,
        _ => vec![],
    } {
        if let Some(text) = block["text"].as_str().filter(|s| !s.trim().is_empty()) {
            if super::cloak::identity(text) || text.starts_with("x-anthropic-billing-header") {
                continue;
            }
            let text = if modern {
                text.trim_end().to_string()
            } else {
                format!("<system-reminder>\n{}\n</system-reminder>", text.trim_end())
            };
            let mut reminder = json!({"type":"text","text":text});
            if let Some(cache) = block.get("cache_control") {
                reminder["cache_control"] = cache.clone();
            }
            reminders.push(reminder);
        }
    }
    if !reminders.is_empty() {
        if modern && let Some(messages) = body["messages"].as_array_mut() {
            let at = messages
                .iter()
                .position(|message| message["role"] == "user")
                .map(|first| first + messages[first..].iter().take_while(|message| message["role"] == "user").count())
                .unwrap_or(0);
            messages.splice(at..at, reminders.into_iter().map(|block| json!({"role":"system","content":[block]})));
        } else if let Some(user) =
            body["messages"].as_array_mut().and_then(|messages| messages.iter_mut().find(|m| m["role"] == "user"))
        {
            let content = &mut user["content"];
            let mut blocks = match content.take() {
                Value::String(s) => vec![json!({"type":"text","text":s})],
                Value::Array(b) => b,
                _ => vec![],
            };
            let at = blocks.iter().take_while(|b| b["type"] == "tool_result").count();
            blocks.splice(at..at, reminders);
            *content = blocks.into();
        } else if let Some(messages) = body["messages"].as_array_mut() {
            messages.insert(0, json!({"role":"user","content":reminders}));
        }
    }
    if let Some(body) = body.as_object_mut() {
        for field in ["stream", "max_tokens", "metadata", "context_management", "diagnostics"] {
            body.shift_remove(field);
        }
    }
}

/// What the model refuses in a request translated from another format, which a Claude client would have left out:
/// sampling settings and a final assistant turn.
pub fn translated(body: &mut Value, model: &str) {
    if family::rejects_sampling(model)
        && let Some(object) = body.as_object_mut()
    {
        object.shift_remove("temperature");
        object.shift_remove("top_p");
    }
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        end_without_prefill(messages, model);
    }
}

/// Tools a translated request declares mid-conversation join `tools` where the model or account cannot take them in
/// place: a later definition replaces the earlier one, and a new tool goes ahead of the deferred ones, which tool
/// search only ever appends to. System turns left empty go. Reference: CLIProxyAPI 4f105a70, whose translator falls
/// back to `tools[]` unless pinResponsesInlineAdditionalTools opts in.
pub fn tool_additions_in_tools(body: &mut Value) {
    let mut added = Vec::new();
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else { return };
    for message in messages.iter_mut().filter(|message| message["role"] == "system") {
        if let Some(content) = message["content"].as_array_mut() {
            added.extend(content.extract_if(.., |block| {
                block["type"] == "tool_addition" && block["tool"]["type"] == "tool_definition"
            }));
        }
    }
    if added.is_empty() {
        return;
    }
    messages
        .retain(|message| message["role"] != "system" || message["content"].as_array().is_none_or(|c| !c.is_empty()));
    let tools = body.get_mut("tools").and_then(Value::as_array_mut).map(std::mem::take).unwrap_or_default();
    let (mut tools, deferred): (Vec<_>, Vec<_>) = tools.into_iter().partition(|tool| tool["defer_loading"] != true);
    let breakpoint = tools.last_mut().and_then(|tool| tool.as_object_mut()?.shift_remove("cache_control"));
    for mut block in added {
        let tool = block["tool"]["definition"].take();
        match tools.iter_mut().find(|existing| existing["name"] == tool["name"]) {
            Some(existing) => *existing = tool,
            None => tools.push(tool),
        }
    }
    if let Some(breakpoint) = breakpoint {
        tools.last_mut().expect("tools")["cache_control"] = breakpoint;
    }
    tools.extend(deferred);
    body["tools"] = tools.into();
}

/// Forced tool use (`tool_choice` `any` or `tool`) that Anthropic would refuse, from any client: the newest models
/// refuse it outright, so the model chooses instead, keeping any limit on parallel calls; the others refuse it with
/// thinking on, so thinking is turned off. Reference: CLIProxyAPI NormalizeClaudeToolChoice and
/// disableThinkingIfToolChoiceForced.
pub fn forced_tools(body: &mut Value, model: &str) {
    let Some(choice) =
        body.get_mut("tool_choice").filter(|choice| matches!(choice["type"].as_str(), Some("any" | "tool")))
    else {
        return;
    };
    if family::rejects_forced_tool_use(model) {
        let mut auto = json!({ "type": "auto" });
        if let Some(limit) = choice.get("disable_parallel_tool_use") {
            auto["disable_parallel_tool_use"] = limit.clone();
        }
        *choice = auto;
        return;
    }
    let Some(object) = body.as_object_mut() else { return };
    if object.get("thinking").is_some_and(|thinking| thinking["type"] != "disabled") {
        object.shift_remove("thinking");
        if let Some(config) = object.get_mut("output_config").and_then(Value::as_object_mut) {
            config.shift_remove("effort");
            if config.is_empty() {
                object.shift_remove("output_config");
            }
        }
    }
}

/// Anthropic refuses an empty domain list on web search as ambiguous, while OpenAI clients send one to mean no limit.
/// Reference: CLIProxyAPI sanitizeClaudeWebSearchDomains.
pub fn web_search_domains(body: &mut Value) {
    for tool in body.get_mut("tools").and_then(Value::as_array_mut).into_iter().flatten() {
        if tool["type"].as_str().is_some_and(|kind| kind.starts_with("web_search_"))
            && let Some(tool) = tool.as_object_mut()
        {
            for field in ["allowed_domains", "blocked_domains"] {
                if tool.get(field).and_then(Value::as_array).is_some_and(Vec::is_empty) {
                    tool.shift_remove(field);
                }
            }
        }
    }
}

/// Claude Code gives its advisor the request's model ID, `(high)`-style thinking suffix included, and Anthropic
/// refuses that as an unknown model, after which Claude Code turns the advisor off. Reference: CLIProxyAPI 8bdffcad.
pub fn advisor_models(body: &mut Value) {
    for tool in body.get_mut("tools").and_then(Value::as_array_mut).into_iter().flatten() {
        if tool["type"].as_str().is_some_and(|kind| kind.starts_with("advisor_"))
            && let Some(model) = tool["model"].as_str()
        {
            let (base, _) = crate::thinking::split_suffix(model);
            tool["model"] = base.into();
        }
    }
}

/// Anthropic refuses a tool whose schema names a property outside `^[a-zA-Z0-9_.-]{1,64}$`, which MCP servers and
/// OpenAI clients use (`not[labels]`). Clients resend their tools every turn, so one such tool fails the whole
/// conversation. The model reads schemas as prompt text, so the tool keeps its original schema in its description
/// under an open object schema, and calls it with the original names. Nothing in history or responses is renamed.
/// Reference: CLIProxyAPI NormalizeClaudeToolPropertyNamesDoc, commit f0c9c2d0.
pub fn tool_property_names(body: &mut Value) {
    body.get_mut("tools").and_then(Value::as_array_mut).into_iter().flatten().for_each(schema_as_text);
    body.get_mut("messages")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .flat_map(|message| message.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten())
        .filter(|part| part["type"] == "tool_addition" && part["tool"]["type"] == "tool_definition")
        .for_each(|part| schema_as_text(&mut part["tool"]["definition"]));
}

fn schema_as_text(tool: &mut Value) {
    // Anthropic's own tools carry no schema, so only client tools reach this.
    if !tool["input_schema"].is_object() || !rejected_property(&tool["input_schema"], 0) {
        return;
    }
    let schema = tool["input_schema"].to_string();
    let existing = tool["description"].as_str().map(str::trim_end).filter(|text| !text.trim().is_empty());
    let description = format!(
        "{}The input object must conform to the following JSON Schema. Use its property names exactly as \
         written, including any characters such as brackets:\n{schema}",
        existing.map(|text| format!("{text}\n\n")).unwrap_or_default()
    );
    tool["description"] = description.into();
    tool["input_schema"] = json!({"type":"object"});
    // Anthropic cannot enforce a schema it no longer sees.
    if let Some(tool) = tool.as_object_mut() {
        tool.shift_remove("strict");
    }
}

/// Whether a schema, or a subschema at a JSON Schema position, declares a property name Anthropic refuses. Keyword
/// values that are data (`const`, `enum`, `default`) are not schemas and are skipped. A schema nested too deep to
/// inspect counts as refused, so it takes the fallback that keeps the whole schema as text.
fn rejected_property(schema: &Value, depth: usize) -> bool {
    let Some(schema) = schema.as_object() else { return false };
    if depth > 256 {
        return true;
    }
    let accepted = |name: &str| {
        (1..=64).contains(&name.len())
            && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    };
    let nested = |value: &Value| rejected_property(value, depth + 1);
    schema.iter().any(|(key, value)| match key.as_str() {
        "properties" => {
            value.as_object().is_some_and(|properties| properties.iter().any(|(name, v)| !accepted(name) || nested(v)))
        }
        "$defs" | "definitions" | "patternProperties" | "dependentSchemas" | "dependencies" => {
            value.as_object().is_some_and(|map| map.values().any(nested))
        }
        "allOf" | "anyOf" | "oneOf" | "prefixItems" => value.as_array().is_some_and(|list| list.iter().any(nested)),
        "items" => value.as_array().map_or_else(|| nested(value), |list| list.iter().any(nested)),
        "additionalProperties"
        | "unevaluatedProperties"
        | "additionalItems"
        | "unevaluatedItems"
        | "contains"
        | "propertyNames"
        | "not"
        | "if"
        | "then"
        | "else"
        | "contentSchema" => nested(value),
        _ => false,
    })
}

/// Anthropic rejects a final assistant turn that ends in thinking, so trailing thinking blocks are removed. Newer
/// models reject any final assistant turn, which would continue it as a prefill, so it is dropped. Reference:
/// CLIProxyAPI stripTrailingClaudeThinkingBlocks and dropUnsupportedClaudeAssistantPrefill.
fn end_without_prefill(messages: &mut Vec<Value>, model: &str) {
    let Some(last) = messages.last_mut().filter(|message| message["role"] == "assistant") else { return };
    if let Some(blocks) = last["content"].as_array_mut() {
        while blocks
            .last()
            .is_some_and(|block| matches!(block["type"].as_str(), Some("thinking" | "redacted_thinking")))
        {
            blocks.pop();
        }
        if blocks.is_empty() {
            messages.pop();
            return;
        }
    }
    if messages.len() > 1 && family::rejects_prefill(model) {
        messages.pop();
    }
}

/// Claude Code asks the models it shows thinking progress for to send that progress, and a request sent as Claude
/// Code without it would get its thinking redacted. A display the client chose is kept. Reference: CLIProxyAPI
/// applyClaudeCloakThinkingDisplay.
pub fn progress_display(body: &mut Value) {
    let active = matches!(body["thinking"]["type"].as_str(), Some("enabled" | "adaptive"));
    if active
        && body["thinking"].get("display").is_none()
        && family::progress_display(body["model"].as_str().unwrap_or_default())
    {
        body["thinking"]["display"] = "updates".into();
    }
}

/// Sampling settings Anthropic rejects in a request that was not written for it, as a cloaked third-party
/// request may be. With thinking on, `temperature` must be 1 and `top_p` at least 0.95, and `top_k` is not
/// allowed; the newest models take neither setting, and no model takes both. Claude Code's own requests are
/// left alone. Reference: CLIProxyAPI normalizeClaudeSamplingForUpstream.
pub fn sampling(body: &mut Value) {
    let thinking = matches!(body["thinking"]["type"].as_str(), Some("enabled" | "adaptive"));
    let rejects = family::rejects_sampling(body["model"].as_str().unwrap_or_default());
    let Some(object) = body.as_object_mut() else { return };
    if rejects || (thinking && object.get("temperature").is_some_and(|value| value.as_f64() != Some(1.0))) {
        object.shift_remove("temperature");
    }
    if rejects
        || (thinking && object.get("top_p").is_some_and(|value| value.as_f64().is_none_or(|p| p < 0.95)))
        || object.contains_key("temperature")
    {
        object.shift_remove("top_p");
    }
    if thinking {
        object.shift_remove("top_k");
    }
}

/// A client that marks no cache breakpoints of its own gets Claude Code's: the tool list, the system prompt, and the
/// conversation so far. Without them nothing of its conversation is cached. Reference: CLIProxyAPI
/// shouldEnsureCacheControl.
pub fn default_breakpoints(body: &mut Value) {
    let ephemeral = || json!({ "type": "ephemeral" });
    if let Some(tool) = body
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .and_then(|tools| tools.iter_mut().rev().find(|t| t["defer_loading"] != true))
    {
        tool["cache_control"] = ephemeral();
    }
    if let Some(text) = body["system"].as_str().filter(|text| !text.trim().is_empty()).map(String::from) {
        body["system"] = json!([{ "type": "text", "text": text }]);
    }
    if let Some(block) = body.get_mut("system").and_then(Value::as_array_mut).and_then(|blocks| blocks.last_mut()) {
        block["cache_control"] = ephemeral();
    }
    let Some(message) =
        body["messages"].as_array_mut().and_then(|messages| messages.iter_mut().rev().find(|m| m["role"] == "user"))
    else {
        return;
    };
    if let Some(text) = message["content"].as_str().filter(|text| !text.trim().is_empty()).map(String::from) {
        message["content"] = json!([{ "type": "text", "text": text }]);
    }
    if let Some(block) = message["content"].as_array_mut().and_then(|blocks| blocks.last_mut())
        && !matches!(block["type"].as_str(), Some("thinking" | "redacted_thinking"))
    {
        block["cache_control"] = ephemeral();
    }
}

/// A top-level `cache_control` asks Anthropic to cache automatically. Moving it onto the last cacheable block of the
/// conversation, the system prompt, or the tools lets the cache limits and the long TTL rules count it. A block's own
/// valid setting stays unless it is a bare one and the top-level setting says more. Reference: CLIProxyAPI beb43359
/// materializeTopLevelCacheControlDoc.
pub fn materialize_cache_control(body: &mut Value) {
    let top = body["cache_control"].clone();
    if top["type"] != "ephemeral" {
        return;
    }
    let text = |content: &Value| content.as_str().filter(|text| !text.trim().is_empty()).map(String::from);
    let wrap = |value: &mut Value, text: String| *value = json!([{ "type": "text", "text": text }]);
    let cacheable = |block: &&mut Value| !matches!(block["type"].as_str(), Some("thinking" | "redacted_thinking"));
    let target = 'found: {
        if let Some(message) =
            body["messages"].as_array_mut().and_then(|messages| messages.iter_mut().rev().find(|m| m["role"] == "user"))
        {
            if let Some(text) = text(&message["content"]) {
                wrap(&mut message["content"], text);
            }
            if let Some(block) =
                message["content"].as_array_mut().and_then(|blocks| blocks.last_mut().filter(cacheable))
            {
                break 'found Some(block);
            }
        }
        if let Some(text) = text(&body["system"]) {
            wrap(&mut body["system"], text);
        }
        if let Some(block) = body["system"].as_array_mut().and_then(|blocks| blocks.last_mut()) {
            break 'found Some(block);
        }
        body["tools"].as_array_mut().and_then(|tools| tools.iter_mut().rev().find(|t| t["defer_loading"] != true))
    };
    let Some(block) = target else { return };
    let bare = |cache: &Value| cache.as_object().is_some_and(|cache| cache.len() == 1);
    let existing = &block["cache_control"];
    if existing["type"] != "ephemeral" || (bare(existing) && !bare(&top)) {
        block["cache_control"] = top;
    }
    if let Some(object) = body.as_object_mut() {
        object.shift_remove("cache_control");
    }
}

/// Claude Code caches its conversation for an hour on a subscription, so breakpoints proxi places for a request it
/// sends as Claude Code do too. A TTL the caller wrote out stays, and a caller that asked only for five minutes keeps
/// five minutes everywhere, since one-hour cache writes cost more. Reference: CLIProxyAPI
/// upgradeClaudeCacheControlTTL and bb282dba.
pub fn long_cache(body: &mut Value) {
    let ttls = || {
        let blocks = ["tools", "system"].into_iter().flat_map(|field| body[field].as_array().into_iter().flatten());
        let messages = body["messages"].as_array().into_iter().flatten();
        blocks
            .chain(messages.flat_map(|message| message["content"].as_array().into_iter().flatten()))
            .filter_map(|block| block["cache_control"]["ttl"].as_str())
    };
    if ttls().any(|ttl| ttl == "5m") && !ttls().any(|ttl| ttl == "1h") {
        return;
    }
    let mut upgrade = |block: &mut Value| {
        if let Some(cache) = block.get_mut("cache_control").and_then(Value::as_object_mut)
            && cache.get("type").is_some_and(|kind| kind == "ephemeral")
            && !cache.contains_key("ttl")
        {
            cache.insert("ttl".into(), "1h".into());
        }
    };
    for field in ["tools", "system"] {
        body.get_mut(field).and_then(Value::as_array_mut).into_iter().flatten().for_each(&mut upgrade);
    }
    for message in body.get_mut("messages").and_then(Value::as_array_mut).into_iter().flatten() {
        message.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten().for_each(&mut upgrade);
    }
}

/// Retain the last tool/system boundaries and recent messages when Anthropic's limit is exceeded. With
/// `normalize_ttl`, a one-hour breakpoint after a five-minute one becomes five minutes too, because Anthropic rejects
/// a longer TTL after a shorter one in tools, system, messages order.
pub fn cache_limits(body: &mut Value, normalize_ttl: bool) {
    #[derive(Clone, Copy)]
    enum Slot {
        Tool(usize),
        System(usize),
        Message(usize, usize),
    }
    impl Slot {
        fn block_mut(self, body: &mut Value) -> Option<&mut serde_json::Map<String, Value>> {
            match self {
                Self::Tool(i) => body["tools"].get_mut(i)?.as_object_mut(),
                Self::System(i) => body["system"].get_mut(i)?.as_object_mut(),
                Self::Message(m, i) => body["messages"].get_mut(m)?["content"].get_mut(i)?.as_object_mut(),
            }
        }
    }
    let valid = |value: &Value| value["cache_control"]["type"] == "ephemeral";
    let tools = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, value)| valid(value))
        .map(|(index, _)| Slot::Tool(index))
        .collect::<Vec<_>>();
    let system = body["system"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, value)| valid(value))
        .map(|(index, _)| Slot::System(index))
        .collect::<Vec<_>>();
    let messages = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .flat_map(|(message, value)| {
            value["content"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .filter(|(_, value)| valid(value))
                .map(move |(index, _)| Slot::Message(message, index))
        })
        .collect::<Vec<_>>();
    let max = if body.get("thread").is_some_and(|value| !value.is_null()) { 3 } else { 4 };
    let mut excess = (tools.len() + system.len() + messages.len()).saturating_sub(max);
    let priority = system
        .iter()
        .take(system.len().saturating_sub(1))
        .chain(tools.iter().take(tools.len().saturating_sub(1)))
        .chain(&messages)
        .chain(system.last())
        .chain(tools.last());
    for &slot in priority {
        if excess == 0 {
            break;
        }
        if let Some(parent) = slot.block_mut(body) {
            parent.shift_remove("cache_control");
        }
        excess -= 1;
    }
    if normalize_ttl {
        let mut short = false;
        for &slot in tools.iter().chain(&system).chain(&messages) {
            if let Some(cache) =
                slot.block_mut(body).and_then(|block| block.get_mut("cache_control")).and_then(Value::as_object_mut)
            {
                if cache.get("ttl").is_some_and(|ttl| ttl == "1h") {
                    if short {
                        cache.shift_remove("ttl");
                    }
                } else {
                    short = true;
                }
            }
        }
    }
    // A global scope is valid only when every earlier breakpoint is global too. Cloaking puts an unscoped breakpoint
    // on Claude Code's identity and moves the caller's globally scoped system blocks after it, so those fall back to
    // the default scope. Reference: CLIProxyAPI normalizeCacheControlScopeDoc, commit 30828f57.
    let mut narrower = false;
    for &slot in tools.iter().chain(&system).chain(&messages) {
        if let Some(cache) =
            slot.block_mut(body).and_then(|block| block.get_mut("cache_control")).and_then(Value::as_object_mut)
        {
            if cache.get("scope").is_some_and(|scope| scope == "global") {
                if narrower {
                    cache.shift_remove("scope");
                }
            } else {
                narrower = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats;
    use crate::ir::Format;

    fn translated_body(body: &Value, model: &str) -> Value {
        let request = formats::parse_request(Format::Chat, body).unwrap();
        let mut out = formats::claude::build_request(&request, model);
        translated(&mut out, model);
        forced_tools(&mut out, model);
        out
    }

    #[test]
    fn a_tool_with_property_names_anthropic_refuses_keeps_its_schema_as_text() {
        let schema = json!({"type":"object","properties":{"query":{"type":"string"},
            "filter":{"type":"object","properties":{"not[labels]":{"type":"array"}}}}});
        let mut body = json!({
            "tools":[
                {"name":"search","description":"Search issues.","input_schema":schema,"strict":true},
                {"name":"plain","input_schema":{"type":"object","properties":{"a.b-c_1":{"enum":["x[y]"]}}}},
                {"type":"web_search_20250305","name":"web_search"}],
            "messages":[{"role":"user","content":[{"type":"tool_addition","tool":{"type":"tool_definition",
                "definition":{"name":"later","input_schema":{"$defs":{"d":{"properties":{"a b":{}}}}}}}}]}]});
        tool_property_names(&mut body);
        let search = &body["tools"][0];
        assert_eq!(search["input_schema"], json!({"type":"object"}));
        assert!(search.get("strict").is_none());
        let description = search["description"].as_str().unwrap();
        assert!(description.starts_with("Search issues.\n\n"), "{description}");
        assert!(description.ends_with(&schema.to_string()), "{description}");
        // Accepted names and enum data are left alone, and server tools have no schema to check.
        assert_eq!(body["tools"][1]["input_schema"]["properties"]["a.b-c_1"]["enum"][0], "x[y]");
        assert_eq!(body["tools"][2], json!({"type":"web_search_20250305","name":"web_search"}));
        let later = &body["messages"][0]["content"][0]["tool"]["definition"];
        assert_eq!(later["input_schema"], json!({"type":"object"}));
    }

    #[test]
    fn any_client_forcing_a_tool_gets_what_the_model_accepts() {
        let forced = json!({"model":"m","max_tokens":2048,"thinking":{"type":"enabled","budget_tokens":1024},
            "output_config":{"effort":"high"},"tool_choice":{"type":"tool","name":"extract"},
            "tools":[{"name":"extract","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"hi"}]});
        let mut newest = forced.clone();
        forced_tools(&mut newest, "claude-opus-5-5");
        assert_eq!(newest["tool_choice"], json!({"type":"auto"}));
        assert_eq!(newest["thinking"]["type"], "enabled");
        // Older models take the forced tool, but not with thinking on.
        let mut older = forced;
        forced_tools(&mut older, "claude-sonnet-4-6");
        assert_eq!(older["tool_choice"]["name"], "extract");
        assert!(older.get("thinking").is_none() && older.get("output_config").is_none(), "{older}");
    }

    #[test]
    fn empty_web_search_domain_lists_are_left_out() {
        let mut body = json!({"tools":[{"type":"web_search_20250305","name":"web_search","allowed_domains":[],
            "blocked_domains":["a.example"]}]});
        web_search_domains(&mut body);
        assert!(body["tools"][0].get("allowed_domains").is_none());
        assert_eq!(body["tools"][0]["blocked_domains"], json!(["a.example"]));
    }

    #[test]
    fn translated_requests_drop_sampling_and_forced_tools_the_model_rejects() {
        let body = json!({
            "model": "x", "temperature": 0.2, "parallel_tool_calls": false,
            "tool_choice": { "type": "function", "function": { "name": "read_file" } },
            "tools": [{ "type": "function", "function": { "name": "read_file", "parameters": { "type": "object" } } }],
            "messages": [{ "role": "user", "content": "hi" }]
        });
        for model in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-1"] {
            let out = translated_body(&body, model);
            assert!(out["temperature"].is_null(), "{model}");
            assert_eq!(out["tool_choice"], json!({ "type": "auto", "disable_parallel_tool_use": true }), "{model}");
        }
        // Opus 4.8 keeps forced tools but rejects sampling; Sonnet 4.6 accepts both.
        let opus = translated_body(&body, "claude-opus-4-8");
        assert!(opus["temperature"].is_null());
        assert_eq!(opus["tool_choice"]["name"], "read_file");
        let sonnet = translated_body(&body, "claude-sonnet-4-6");
        assert_eq!(sonnet["temperature"], 0.2);
        assert_eq!(sonnet["tool_choice"]["type"], "tool");
        assert_eq!(sonnet["tool_choice"]["disable_parallel_tool_use"], true);

        // With thinking on, a forced choice becomes auto but keeps the parallel-call limit.
        let mut thinking = body.clone();
        thinking["reasoning_effort"] = "high".into();
        let out = translated_body(&thinking, "claude-sonnet-4-6");
        assert_eq!(out["thinking"]["type"], "adaptive");
        assert!(out["temperature"].is_null());
        assert_eq!(out["tool_choice"], json!({ "type": "auto", "disable_parallel_tool_use": true }));
    }

    #[test]
    fn newer_models_drop_a_final_assistant_turn() {
        for model in
            ["claude-fable-5-1", "claude-opus-5-5", "claude-haiku-5-5", "claude-sonnet-4-6", "vertex/claude-sonnet-5"]
        {
            assert!(family::rejects_prefill(model), "{model}");
        }
        for model in ["claude-sonnet-4-5-20250929", "claude-opus-4-8", "claude-haiku-4-5", "claude-3-7-sonnet-20250219"]
        {
            assert!(!family::rejects_prefill(model), "{model}");
        }
        let turns = || {
            vec![
                json!({"role":"user","content":[{"type":"text","text":"q"}]}),
                json!({"role":"assistant","content":[{"type":"text","text":"partial"},{"type":"thinking","thinking":"t","signature":"s"}]}),
            ]
        };
        let mut messages = turns();
        end_without_prefill(&mut messages, "claude-opus-5-5");
        assert_eq!(messages.len(), 1);
        // An older model keeps the prefill, without the trailing thinking it cannot end on.
        let mut messages = turns();
        end_without_prefill(&mut messages, "claude-opus-4-8");
        assert_eq!(messages[1]["content"], json!([{"type":"text","text":"partial"}]));
    }
}
