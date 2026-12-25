//! Cross-format conversion refuses input that would lose conversation content. Hosted tools and items with no
//! counterpart in the target format are dropped.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Frame, StreamRenderer};
use crate::ir::{Event, Format, Part, Request, ToolIdentity, Upstream};
use crate::thinking::Thinking;
use crate::{Error, Result};

/// `thinking` overrides the request's own reasoning settings, as a model suffix does. The result is the request for
/// the target format's public API; the provider applies its upstream's own rules when it prepares the request.
pub fn translate(
    source: Format,
    target: Upstream,
    body: &Value,
    model: &str,
    thinking: Option<Thinking>,
) -> Result<(Value, Request)> {
    if !body.is_object() {
        return Err(Error::InvalidRequest("body must be a JSON object".into()));
    }
    if source == Format::Gemini {
        return Err(Error::InvalidRequest(super::gemini::CLIENT_ONLY.into()));
    }
    let codex = if source == Format::Responses { codex_items(body)? } else { Cow::Borrowed(body) };
    let body: &Value = &codex;
    if body.get("tools").is_some_and(|value| !value.is_null() && !value.is_array()) {
        return Err(Error::InvalidRequest("tools must be an array".into()));
    }
    let mut normalized = Cow::Borrowed(body);
    let identities =
        if source == Format::Responses { normalize_responses(normalized.to_mut(), target)? } else { BTreeMap::new() };
    validate(source, target, &normalized)?;
    let mut request = super::parse_request(source, &normalized).map_err(Error::InvalidRequest)?;
    if target == Upstream::Gemini {
        super::gemini::validate_request(&request)?;
    }
    request.responses_tools.identities = identities;
    // A tool excluded by allowed_tools must not reappear in a later system message.
    if target == Upstream::Claude && source == Format::Responses && body["tool_choice"]["type"] == "allowed_tools" {
        let offered: std::collections::BTreeSet<_> = request.tools.iter().map(|tool| tool.name.as_str()).collect();
        request.messages.retain_mut(|message| {
            let before = message.parts.len();
            message
                .parts
                .retain(|part| !matches!(part, Part::ToolAddition(tool) if !offered.contains(tool.name.as_str())));
            before == 0 || !message.parts.is_empty()
        });
    }
    shorten_tool_names(&mut request);
    crate::ir::pair_tool_calls(&mut request.messages, target == Upstream::Responses);
    // Anthropic's structured output needs a closed schema, so JSON mode becomes an instruction. Reference: CLIProxyAPI
    // BuildClaudeStructuredOutputInstruction.
    if target == Upstream::Claude && matches!(request.response_format, Some(crate::ir::ResponseFormat::JsonObject)) {
        request.response_format = None;
        request.json_text = true;
        request.system.push(
            "You must format your entire response as a valid JSON object. Do not include any explanations, markdown \
             code blocks (such as ```json), or any text outside of the JSON object."
                .into(),
        );
    }
    request.thinking =
        thinking.or(request.thinking).and_then(|thinking| crate::thinking::resolve(target, thinking, model));
    if source == Format::Responses && request.responses_tools.searches() {
        let declared = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(
                body["input"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|item| item["type"] == "additional_tools")
                    .flat_map(|item| item["tools"].as_array().into_iter().flatten()),
            )
            .filter(|tool| tool["defer_loading"] != true)
            .flat_map(|tool| tool_wire_names(tool, None, &request.responses_tools.identities))
            .collect::<std::collections::BTreeSet<_>>();
        for item in body["input"].as_array().into_iter().flatten().filter(|item| item["type"] == "tool_search_output") {
            let names = item["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|tool| tool_wire_names(tool, None, &request.responses_tools.identities))
                .filter(|name| !declared.contains(name))
                .collect::<Vec<_>>();
            request.responses_tools.deferred.extend(names.iter().cloned());
            if let Some(id) = item["call_id"].as_str() {
                request.responses_tools.search_results.insert(super::claude::sanitize_tool_id(id), names);
            }
        }
    }
    let mut translated = build(target, &request, model);
    super::openai::preserve_cache_hints(source, target, body, &mut translated).map_err(Error::InvalidRequest)?;
    Ok((translated, request))
}

pub fn build(format: Upstream, request: &Request, model: &str) -> Value {
    match format {
        Upstream::Chat => super::chat::build_request(request, model),
        Upstream::Claude => super::claude::build_request(request, model),
        Upstream::Responses => super::responses::build_request(request, model),
        Upstream::Gemini => super::gemini::build_request(request, model),
    }
}

/// Codex input that only proxi gives meaning to, as ordinary input: subagent tasks and proxi's own compaction
/// capsules. Borrows `body` unchanged when neither is present.
fn codex_items(body: &Value) -> Result<Cow<'_, Value>> {
    let needs_expand = body["input"].as_array().is_some_and(|items| {
        items.iter().any(|item| matches!(item["type"].as_str(), Some("agent_message" | "compaction")))
    });
    if !needs_expand {
        return Ok(Cow::Borrowed(body));
    }
    let mut body = body.clone();
    agent_messages(&mut body);
    crate::compaction::expand(&mut body)?;
    Ok(Cow::Owned(body))
}

/// Codex subagents receive their task as `agent_message` items. Other formats get them as user messages, with each
/// `encrypted_content` part as text. Reference: CLIProxyAPI normalizeCodexAgentMessages.
pub(crate) fn agent_messages(body: &mut Value) {
    for item in body["input"].as_array_mut().into_iter().flatten() {
        if item["type"] != "agent_message" {
            continue;
        }
        for part in item["content"].as_array_mut().into_iter().flatten() {
            if part["type"] == "encrypted_content"
                && let Some(text) = part["encrypted_content"].as_str().map(String::from)
            {
                *part = json!({"type": "input_text", "text": text});
            }
        }
        item["type"] = "message".into();
        item["role"] = "user".into();
        if let Some(item) = item.as_object_mut() {
            item.remove("author");
            item.remove("recipient");
        }
    }
}

/// OpenAI's hosted tools that Claude has no counterpart for. The model goes without them rather than the request
/// failing, so a client that always offers one, as Codex does image generation, still works on Claude. Reference:
/// CLIProxyAPI isUnsupportedOpenAIBuiltinToolType.
fn claude_cannot_run(kind: &str) -> bool {
    let hosted = openai_only(kind);
    if hosted {
        tracing::info!("Claude cannot run OpenAI's hosted {kind} tool; the model goes without it");
    }
    hosted
}

fn openai_only(kind: &str) -> bool {
    matches!(kind, "image_generation" | "file_search" | "code_interpreter" | "computer_use_preview")
}

fn unsupported(kind: &str) -> Error {
    Error::InvalidRequest(format!("cannot translate {kind}; use the provider's native API format"))
}

fn validate(format: Format, target: Upstream, body: &Value) -> Result<()> {
    let field = if format == Format::Responses { "input" } else { "messages" };
    if !body[field].is_array() && !(format == Format::Responses && body[field].is_string()) {
        return Err(Error::InvalidRequest(format!(
            "{field} must be {}",
            if format == Format::Responses { "a string or array" } else { "an array" }
        )));
    }
    for tool in body["tools"].as_array().into_iter().flatten() {
        let supported = match format {
            Format::Responses => tool["type"].as_str().is_some_and(|kind| {
                matches!(kind, "function" | "custom")
                    || super::responses::web_search_tool(kind)
                    || (target == Upstream::Claude && claude_cannot_run(kind))
            }),
            Format::Chat => {
                tool["type"] == "function"
                    || (tool["type"] == "custom"
                        && super::chat::custom_definition(tool)["name"].as_str().is_some_and(|name| !name.is_empty()))
            }
            Format::Claude => tool["input_schema"].is_object() || super::claude::web_search_tool(tool),
            // `translate` refuses Gemini clients before this.
            Format::Gemini => false,
        };
        if !supported {
            return Err(unsupported(tool["type"].as_str().unwrap_or("server tool")));
        }
    }
    // One answer per request: the other formats have no way to ask for more.
    if format == Format::Chat && body["n"].as_u64().is_some_and(|n| n > 1) {
        return Err(unsupported("n greater than 1"));
    }
    for item in body[field].as_array().into_iter().flatten() {
        if !item.is_object() {
            return Err(Error::InvalidRequest(format!("each {field} entry must be an object")));
        }
        if format == Format::Chat {
            for key in ["audio", "images", "function_call"] {
                if !item[key].is_null() {
                    return Err(unsupported(key));
                }
            }
        }
        // Claude Code's mid-conversation tool changes ride in system messages.
        let system_part = |part: &Value| match part["type"].as_str() {
            Some("text" | "input_text" | "output_text") => true,
            Some("tool_addition" | "tool_removal") => format == Format::Claude,
            _ => false,
        };
        if matches!(item["role"].as_str(), Some("system" | "developer"))
            && item["content"].as_array().is_some_and(|parts| !parts.iter().all(system_part))
        {
            return Err(unsupported("non-text system content"));
        }
        // Only user turns can carry images and files in the other formats.
        if item["role"] == "assistant"
            && item["content"].as_array().into_iter().flatten().any(|part| {
                matches!(
                    part["type"].as_str(),
                    Some("image_url" | "input_image" | "image" | "file" | "input_file" | "document")
                )
            })
        {
            return Err(unsupported("assistant image or file content"));
        }
        // A reference stands for stored conversation that only OpenAI can read, so dropping it would lose that
        // content. Other items the target cannot take are dropped, as CLIProxyAPI does.
        if format == Format::Responses && item["type"] == "item_reference" {
            return Err(unsupported("item_reference"));
        }
        for content_field in ["content", "output"] {
            for part in item[content_field].as_array().into_iter().flatten() {
                if matches!((format, target), (Format::Chat, Upstream::Responses) | (Format::Responses, Upstream::Chat))
                    && item["role"] == "user"
                    && content_field == "content"
                    && part["type"] == "input_audio"
                {
                    if super::openai::audio_field(part, "data").is_none() {
                        return Err(unsupported("malformed input_audio"));
                    }
                    continue;
                }
                validate_part(format, part)?;
            }
        }
    }
    Ok(())
}

fn validate_part(format: Format, part: &Value) -> Result<()> {
    let kind = part["type"].as_str().unwrap_or("");
    let supported = match format {
        Format::Responses => {
            matches!(kind, "input_text" | "output_text" | "text" | "refusal" | "input_image" | "input_file")
        }
        Format::Chat => matches!(kind, "text" | "input_text" | "image_url" | "file"),
        Format::Claude => {
            matches!(
                kind,
                "text"
                    | "image"
                    | "thinking"
                    | "redacted_thinking"
                    | "tool_use"
                    | "tool_result"
                    | "web_search_tool_result"
                    | "tool_reference"
                    | "tool_addition"
                    | "tool_removal"
            ) || (kind == "server_tool_use" && part["name"] == "web_search")
                || (kind == "document" && matches!(part["source"]["type"].as_str(), Some("text" | "url" | "base64")))
        }
        Format::Gemini => false,
    };
    if !supported {
        return Err(unsupported(kind));
    }
    if matches!(kind, "input_file" | "file") {
        let file = if kind == "file" { &part["file"] } else { part };
        if !crate::document::Document::is_valid_openai(file) {
            return Err(unsupported("provider file ID or malformed file"));
        }
    }
    if kind == "document" && part["source"]["type"] != "text" && !crate::document::Document::is_valid_claude(part) {
        return Err(unsupported("malformed document"));
    }
    if kind == "tool_result" {
        for content in part["content"].as_array().into_iter().flatten() {
            validate_part(format, content)?;
        }
    }
    Ok(())
}

/// Responses Lite moves tools into input[].additional_tools. Namespace names must survive the return trip.
///
/// Every declared tool joins `tools`. For a Claude target, an `additional_tools` item after the conversation has
/// started also stays in place with the tools it adds, so Claude can declare them where they appeared and leave the
/// cached tool list and history alone (see `claude::build_request`). A tool the leading declarations already own, or
/// one declared again unchanged, is not added again; a changed definition is. Reference: CLIProxyAPI 4f105a70,
/// buildResponsesInlineToolAdditions.
fn normalize_responses(body: &mut Value, target: Upstream) -> Result<BTreeMap<String, ToolIdentity>> {
    let mut declared = body["tools"].as_array().cloned().unwrap_or_default();
    let mut discovered = Vec::new();
    for item in body["input"].as_array().into_iter().flatten() {
        if item["type"] == "additional_tools" {
            declared.extend(item["tools"].as_array().into_iter().flatten().cloned());
        }
        if item["type"] == "tool_search_output" {
            discovered.extend(item["tools"].as_array().into_iter().flatten().cloned());
        }
    }
    let search = declared.iter().any(|tool| tool["type"] == "tool_search" && tool["execution"] == "client");
    // Hosted tools keep their own entries; they have no name to flatten.
    let (hosted, declared): (Vec<_>, Vec<_>) = declared.into_iter().partition(|tool| {
        tool["type"].as_str().is_some_and(|kind| super::responses::web_search_tool(kind) || openai_only(kind))
    });
    let mut flat = BTreeMap::new();
    let mut identities = BTreeMap::new();
    for tool in declared {
        if !search || tool["defer_loading"] != true {
            flatten(tool, None, &mut flat, &mut identities)?;
        }
    }
    let mut more = BTreeMap::new();
    for tool in discovered {
        flatten(tool, None, &mut more, &mut identities)?;
    }
    more.retain(|name, _| !flat.contains_key(name));
    let in_place = if target == Upstream::Claude { tool_additions(body, &identities, search)? } else { vec![] };
    body["tools"] = flat.into_values().chain(more.into_values()).chain(hosted).collect::<Vec<_>>().into();
    // A forced choice names the tool the way its declaration did, so it gets the same wire name.
    if let Some(name) = body["tool_choice"]["name"].as_str() {
        let namespace = body["tool_choice"]["namespace"].as_str();
        let wire = identities
            .iter()
            .find(|(_, identity)| identity.name == name && identity.namespace.as_deref() == namespace)
            .map(|(wire, _)| wire.clone())
            .or_else(|| (namespace.is_none() && identities.contains_key(name)).then(|| name.to_string()))
            .ok_or_else(|| Error::InvalidRequest(format!("tool_choice names undeclared tool {name}")))?;
        body["tool_choice"]["name"] = wire.into();
        if let Some(choice) = body["tool_choice"].as_object_mut() {
            choice.remove("namespace");
        }
    }
    if let Some(items) = body["input"].as_array_mut() {
        let mut in_place = in_place.into_iter();
        items.retain_mut(|item| {
            if item["type"] != "additional_tools" {
                return true;
            }
            match in_place.next().flatten() {
                Some(tools) => {
                    item["tools"] = tools.into();
                    true
                }
                None => false,
            }
        });
        for item in items {
            if item["type"] == "tool_search_call" {
                if item["execution"] != "client" {
                    return Err(unsupported("hosted tool search"));
                }
                item["type"] = "function_call".into();
                item["name"] = "tool_search".into();
                if !item["arguments"].is_string() {
                    item["arguments"] = item["arguments"].to_string().into();
                }
            } else if item["type"] == "tool_search_output" {
                // The tools this search found, by the names the model calls them.
                let names: Vec<_> = item["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|tool| tool_wire_names(tool, None, &identities))
                    .collect();
                item["type"] = "function_call_output".into();
                item["output"] = format!("Tools now available to call: {}.", names.join(", ")).into();
            }
            if matches!(item["type"].as_str(), Some("function_call" | "custom_tool_call")) {
                let namespace = item["namespace"].as_str();
                if let Some((wire, _)) = identities.iter().find(|(_, identity)| {
                    identity.name == item["name"].as_str().unwrap_or_default()
                        && identity.namespace.as_deref() == namespace
                }) {
                    item["name"] = wire.clone().into();
                }
            }
        }
    }
    Ok(identities)
}

/// For each `additional_tools` item in order, the flattened tools it adds in place, or `None` when it adds none.
fn tool_additions(
    body: &Value,
    identities: &BTreeMap<String, ToolIdentity>,
    search: bool,
) -> Result<Vec<Option<Vec<Value>>>> {
    let items = body["input"].as_array().map_or(&[][..], Vec::as_slice);
    // Leading instructions and declarations come before the conversation, and belong to the cached prefix.
    let started = items
        .iter()
        .position(|item| {
            item["type"] != "additional_tools" && !matches!(item["role"].as_str(), Some("system" | "developer"))
        })
        .unwrap_or(items.len());
    let leading = items[..started]
        .iter()
        .filter(|item| item["type"] == "additional_tools")
        .flat_map(|item| item["tools"].as_array().into_iter().flatten());
    let owned: std::collections::BTreeSet<String> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(leading)
        .flat_map(|tool| tool_wire_names(tool, None, identities))
        .collect();
    let mut latest: BTreeMap<String, Value> = BTreeMap::new();
    let mut additions = Vec::new();
    for (index, item) in items.iter().enumerate().filter(|(_, item)| item["type"] == "additional_tools") {
        if index < started {
            additions.push(None);
            continue;
        }
        // Tool search, hosted tools, and deferred tools keep their places in `tools`.
        let mut flat = BTreeMap::new();
        let mut scratch = identities.clone();
        for tool in item["tools"].as_array().into_iter().flatten() {
            let hosted =
                tool["type"].as_str().is_some_and(|kind| super::responses::web_search_tool(kind) || openai_only(kind));
            if !hosted && tool["type"] != "tool_search" && !(search && tool["defer_loading"] == true) {
                flatten(tool.clone(), None, &mut flat, &mut scratch)?;
            }
        }
        let mut tools = Vec::new();
        for (wire, tool) in flat {
            if owned.contains(&wire) || (search && tool["defer_loading"] == true) || latest.get(&wire) == Some(&tool) {
                continue;
            }
            latest.insert(wire, tool.clone());
            tools.push(tool);
        }
        additions.push((!tools.is_empty()).then_some(tools));
    }
    Ok(additions)
}

fn flatten(
    mut tool: Value,
    namespace: Option<&str>,
    flat: &mut BTreeMap<String, Value>,
    identities: &mut BTreeMap<String, ToolIdentity>,
) -> Result<()> {
    if tool["type"] == "namespace" {
        let name = tool["name"].as_str().ok_or_else(|| unsupported("unnamed tool namespace"))?;
        if namespace.is_some() {
            return Err(unsupported("nested tool namespaces"));
        }
        for child in tool["tools"].as_array().into_iter().flatten() {
            flatten(child.clone(), Some(name), flat, identities)?;
        }
        return Ok(());
    }
    let search = tool["type"] == "tool_search";
    if search {
        if tool["execution"] != "client" {
            return Err(unsupported("hosted tool search"));
        }
        let parameters = tool["parameters"].as_object().cloned();
        tool = json!({"type":"function", "name":"tool_search", "description":"Find deferred tools available to this client.",
            "parameters":{"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"number"}},"required":["query"],"additionalProperties":false}});
        if let Some(parameters) = parameters {
            tool["parameters"] = parameters.into();
            tool["parameters"]["type"] = "object".into();
            if !tool["parameters"]["properties"].is_object() {
                tool["parameters"]["properties"] = json!({});
            }
            tool["parameters"]["properties"]["query"] = json!({"type":"string"});
            if !tool["parameters"]["required"].is_array() {
                tool["parameters"]["required"] = json!([]);
            }
            if !tool["parameters"]["required"].as_array().expect("required array").iter().any(|value| value == "query")
            {
                tool["parameters"]["required"].as_array_mut().expect("required array").push("query".into());
            }
        }
    }
    if !matches!(tool["type"].as_str(), Some("function" | "custom")) {
        return Err(unsupported(tool["type"].as_str().unwrap_or("tool")));
    }
    let name =
        tool["name"].as_str().filter(|name| !name.is_empty()).ok_or_else(|| unsupported("unnamed tool"))?.to_string();
    let mut wire = namespace.map(|namespace| format!("{namespace}__{name}")).unwrap_or_else(|| name.clone());
    if wire.len() > 64 || !wire.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')) {
        let digest = format!("{:x}", Sha256::digest(wire.as_bytes()));
        let prefix: String = wire
            .chars()
            .map(
                |character| {
                    if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') { character } else { '_' }
                },
            )
            .take(47)
            .collect();
        wire = format!("{prefix}_{}", &digest[..16]);
    }
    if let Some(previous) = identities.get(&wire)
        && (previous.name != name || previous.namespace.as_deref() != namespace)
    {
        return Err(unsupported("colliding tool namespace names"));
    }
    tool["name"] = wire.clone().into();
    identities.insert(wire.clone(), ToolIdentity { name, namespace: namespace.map(String::from), search });
    flat.insert(wire, tool);
    Ok(())
}

/// Both upstreams take tool names of at most 64 letters, digits, `_` and `-`, while Claude Code names MCP tools
/// `mcp__<server>__<tool>`, which can run longer. Such a tool keeps its own last part where it can, so the model still
/// reads what it does, and answers name it as the client did. Reference: CLIProxyAPI shortenNameIfNeeded.
fn shorten_tool_names(request: &mut Request) {
    let mut names = BTreeMap::new();
    let mut taken: std::collections::BTreeSet<String> =
        request.tools.iter().map(|tool| tool.name.clone()).filter(|name| valid_tool_name(name)).collect();
    let history = request.messages.iter().flat_map(|message| &message.parts).filter_map(|part| match part {
        crate::ir::Part::ToolCall { name, .. } => Some(name.clone()),
        _ => None,
    });
    let all: Vec<String> = request.tools.iter().map(|tool| tool.name.clone()).chain(history).collect();
    for name in all {
        if valid_tool_name(&name) || names.contains_key(&name) {
            continue;
        }
        let clean: String =
            name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
        // The server part stays while the cleaned name fits, so two servers' tools keep distinct names.
        let base = match (clean.strip_prefix("mcp__"), clean.rsplit_once("__")) {
            (Some(_), Some((_, tool))) if clean.len() > 64 && !tool.is_empty() => mcp_name(tool),
            _ => clean,
        };
        let base: String = base.chars().take(64).collect();
        let mut short = base.clone();
        let mut n = 1;
        while taken.contains(&short) {
            let suffix = format!("_{n}");
            short = format!("{}{suffix}", base.chars().take(64 - suffix.len()).collect::<String>());
            n += 1;
        }
        taken.insert(short.clone());
        names.insert(name, short);
    }
    if names.is_empty() {
        return;
    }
    for tool in &mut request.tools {
        if let Some(short) = names.get(&tool.name) {
            tool.name = short.clone();
        }
    }
    for part in request.messages.iter_mut().flat_map(|message| &mut message.parts) {
        if let Part::ToolCall { name, .. } | Part::ToolAddition(crate::ir::Tool { name, .. }) = part
            && let Some(short) = names.get(name)
        {
            *name = short.clone();
        }
    }
    if let crate::ir::ToolChoice::Tool(name) = &mut request.tool_choice
        && let Some(short) = names.get(name)
    {
        *name = short.clone();
    }
    request.tool_names = names.into_iter().map(|(name, short)| (short, name)).collect();
}

/// The name of an MCP tool without its `mcp__<server>__` prefix. A gateway names a tool
/// `[mcp_]<server words>-<hex id>_<tool>`, and plain truncation would keep only the shared server part, so every tool
/// of the server would collapse to the same name. If the name is too long, the server words and the tool's own name
/// stay and the instance id goes. Reference: CLIProxyAPI 08437a67, gatewayToolNamePattern.
fn mcp_name(tool: &str) -> String {
    static GATEWAY: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let full = format!("mcp__{tool}");
    if full.len() <= 64 {
        return full;
    }
    let gateway = GATEWAY.get_or_init(|| {
        regex::Regex::new(r"^(?:mcp_)?([a-z][a-z0-9-]*?)-[0-9a-f]{6,}(?:-[0-9a-f]+)*_(.+)$")
            .expect("valid gateway tool pattern")
    });
    match gateway.captures(tool) {
        Some(parts) if 5 + parts[1].len() + 1 + parts[2].len() <= 64 => format!("mcp__{}_{}", &parts[1], &parts[2]),
        _ => full,
    }
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Claude, told to answer with only a JSON object, still often wraps it in a ```json code block, which a client in
/// JSON mode cannot parse. One block around the whole answer is removed; text inside the object never changes.
/// CLIProxyAPI sends the same instruction and leaves the block in.
pub(super) fn unfence(text: &str) -> Option<String> {
    let body = text.trim_start().strip_prefix("```")?;
    let body = &body[body.find('\n')? + 1..];
    let body = body.trim_end();
    Some(body.strip_suffix("```").unwrap_or(body).trim_end().to_string())
}

/// [`unfence`] for a stream: the opening line is held until it is known to be a fence, and a possible closing fence
/// at the end until the answer ends.
pub(super) struct JsonRenderer {
    pub inner: Box<dyn StreamRenderer>,
    pub fenced: Option<bool>,
    pub held: String,
}

impl JsonRenderer {
    fn text(&mut self, delta: &str, output: &mut Vec<Frame>) {
        self.held.push_str(delta);
        if self.fenced.is_none() {
            let start = self.held.trim_start();
            if start.is_empty() || "```".starts_with(start) {
                return;
            }
            if let Some(fence) = start.strip_prefix("```") {
                let Some(newline) = fence.find('\n') else { return };
                self.held = fence[newline + 1..].to_string();
                self.fenced = Some(true);
            } else {
                self.fenced = Some(false);
            }
        }
        // Only a fenced answer holds its end back: whitespace and up to three backticks, perhaps more whitespace.
        let keep = if self.fenced == Some(true) {
            let body = self.held.trim_end();
            let ticks = body.len() - body.trim_end_matches('`').len();
            if ticks <= 3 { body.trim_end_matches('`').trim_end().len() } else { body.len() }
        } else {
            self.held.len()
        };
        let rest = self.held.split_off(keep);
        let text = std::mem::replace(&mut self.held, rest);
        if !text.is_empty() {
            self.inner.push(&Event::Text(text), output);
        }
    }

    /// Ends the answer's text, dropping a closing fence.
    fn flush(&mut self, output: &mut Vec<Frame>) {
        if self.held.is_empty() && self.fenced.is_none() {
            return;
        }
        let held = std::mem::take(&mut self.held);
        let text = match self.fenced {
            Some(true) => {
                let body = held.trim_end();
                body.strip_suffix("```").unwrap_or(body).trim_end().to_string()
            }
            _ => held,
        };
        self.fenced.get_or_insert(false);
        if !text.is_empty() {
            self.inner.push(&Event::Text(text), output);
        }
    }
}

impl StreamRenderer for JsonRenderer {
    fn push(&mut self, event: &Event, output: &mut Vec<Frame>) {
        match event {
            Event::Text(delta) => self.text(delta, output),
            Event::Usage(_) => self.inner.push(event, output),
            _ => {
                self.flush(output);
                self.inner.push(event, output);
            }
        }
    }
    fn finish(&mut self, output: &mut Vec<Frame>) {
        self.flush(output);
        self.inner.finish(output);
    }
}

/// Gives tool calls back the names the client declared, for tools renamed by [`shorten_tool_names`].
pub(super) struct NameRenderer {
    pub inner: Box<dyn StreamRenderer>,
    pub names: BTreeMap<String, String>,
}

impl StreamRenderer for NameRenderer {
    fn push(&mut self, event: &Event, output: &mut Vec<Frame>) {
        match event {
            Event::ToolStart { key, id, name } if self.names.contains_key(name) => {
                let name = self.names[name].clone();
                self.inner.push(&Event::ToolStart { key: *key, id: id.clone(), name }, output)
            }
            _ => self.inner.push(event, output),
        }
    }
    fn finish(&mut self, output: &mut Vec<Frame>) {
        self.inner.finish(output);
    }
}

pub(super) fn restore_tools(value: &mut Value, identities: &BTreeMap<String, ToolIdentity>) {
    match value {
        Value::Object(object) => {
            // The echoed tool_choice names the tool as the client declared it.
            if matches!(object.get("type").and_then(Value::as_str), Some("function" | "custom"))
                && let Some(identity) = object.get("name").and_then(Value::as_str).and_then(|name| identities.get(name))
                && !identity.search
            {
                object.insert("name".into(), identity.name.clone().into());
                if let Some(namespace) = &identity.namespace {
                    object.insert("namespace".into(), namespace.clone().into());
                }
            }
            if matches!(object.get("type").and_then(Value::as_str), Some("function_call" | "custom_tool_call"))
                && let Some(identity) = object.get("name").and_then(Value::as_str).and_then(|name| identities.get(name))
            {
                object.insert("name".into(), identity.name.clone().into());
                if let Some(namespace) = &identity.namespace {
                    object.insert("namespace".into(), namespace.clone().into());
                }
                if identity.search {
                    object.insert("type".into(), "tool_search_call".into());
                    object.insert("execution".into(), "client".into());
                    if let Some(call_id) = object.get("call_id").and_then(Value::as_str).map(String::from) {
                        object.insert("id".into(), format!("tsc_{call_id}").into());
                    }
                    let arguments = object
                        .get("arguments")
                        .and_then(Value::as_str)
                        .and_then(|text| serde_json::from_str::<Value>(text).ok())
                        .unwrap_or_else(|| json!({}));
                    object.insert("arguments".into(), arguments);
                    object.remove("name");
                }
            }
            for value in object.values_mut() {
                restore_tools(value, identities);
            }
        }
        Value::Array(array) => {
            for value in array {
                restore_tools(value, identities);
            }
        }
        _ => {}
    }
}

pub(super) struct ToolRenderer {
    pub inner: Box<dyn StreamRenderer>,
    pub identities: BTreeMap<String, ToolIdentity>,
    pub search_items: std::collections::BTreeSet<String>,
}

impl ToolRenderer {
    fn rewrite(&mut self, frames: Vec<Frame>, output: &mut Vec<Frame>) {
        for mut frame in frames {
            let skip = match frame.event.as_deref() {
                // Text and reasoning delta/part frames never carry tool names or tool_search items.
                Some(
                    "response.output_text.delta"
                    | "response.output_text.done"
                    | "response.reasoning_summary_text.delta"
                    | "response.reasoning_summary_text.done"
                    | "response.content_part.added"
                    | "response.content_part.done"
                    | "response.reasoning_summary_part.added"
                    | "response.reasoning_summary_part.done"
                    | "error",
                ) => true,
                Some("response.function_call_arguments.delta" | "response.function_call_arguments.done") => {
                    self.search_items.is_empty()
                }
                _ => false,
            };
            if skip {
                output.push(frame);
                continue;
            }
            if let Ok(mut value) = serde_json::from_str::<Value>(&frame.data) {
                if value["item"]["name"]
                    .as_str()
                    .and_then(|name| self.identities.get(name))
                    .is_some_and(|identity| identity.search)
                    && let Some(id) = value["item"]["id"].as_str()
                {
                    self.search_items.insert(id.into());
                }
                if matches!(
                    value["type"].as_str(),
                    Some("response.function_call_arguments.delta" | "response.function_call_arguments.done")
                ) && value["item_id"].as_str().is_some_and(|id| self.search_items.contains(id))
                {
                    continue;
                }
                restore_tools(&mut value, &self.identities);
                frame.data = value.to_string();
            }
            output.push(frame);
        }
    }
}

impl StreamRenderer for ToolRenderer {
    fn push(&mut self, event: &Event, output: &mut Vec<Frame>) {
        let mut frames = Vec::new();
        self.inner.push(event, &mut frames);
        self.rewrite(frames, output);
    }
    fn finish(&mut self, output: &mut Vec<Frame>) {
        let mut frames = Vec::new();
        self.inner.finish(&mut frames);
        self.rewrite(frames, output);
    }
}

fn tool_wire_names(tool: &Value, namespace: Option<&str>, identities: &BTreeMap<String, ToolIdentity>) -> Vec<String> {
    if tool["type"] == "namespace" {
        return tool["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|child| tool_wire_names(child, tool["name"].as_str(), identities))
            .collect();
    }
    identities
        .iter()
        .filter(|(_, identity)| {
            identity.name
                == tool["name"].as_str().unwrap_or(if tool["type"] == "tool_search" { "tool_search" } else { "" })
                && identity.namespace.as_deref() == namespace
        })
        .map(|(wire, _)| wire.clone())
        .collect()
}
