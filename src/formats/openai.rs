//! What Chat Completions and Responses share: explicit prompt caching, which must survive translation from Chat
//! Completions to Responses, and the content and tool choice they spell alike.

use serde_json::{Map, Value, json};

use crate::ir::{CacheTextBlock, Format, Message, Part, Request, Role, ToolChoice, Upstream, merge_adjacent};

/// Reference: CLIProxyAPI responsesInputAudioToChatPart and 3401d71e.
pub(super) fn audio_field<'a>(part: &'a Value, key: &str) -> Option<&'a str> {
    [&part["input_audio"][key], &part[key]].into_iter().filter_map(Value::as_str).find(|s| !s.trim().is_empty())
}

pub(super) fn audio(part: &Value) -> Option<Part> {
    Some(Part::Audio {
        data: audio_field(part, "data")?.into(),
        format: audio_field(part, "format").unwrap_or_default().into(),
    })
}

pub(super) fn audio_part(data: &str, format: &str) -> Value {
    let mut part = json!({"type":"input_audio","input_audio":{"data":data}});
    if !format.is_empty() {
        part["input_audio"]["format"] = format.into();
    }
    part
}

/// Keep compatible OpenAI cache controls, including explicit caller extensions, when translating into Responses.
/// Provider-specific cache controls (such as Anthropic's TTLs) are not interchangeable.
///
/// Only prewarming fails a request: it asks for a different kind of request. Hints
/// that can't be carried over exactly are dropped, so the upstream falls back to its
/// default caching rather than the client losing its answer.
pub(super) fn preserve_cache_hints(
    source: Format,
    target: Upstream,
    original: &Value,
    translated: &mut Value,
) -> Result<(), String> {
    if target != Upstream::Responses && original["prompt_cache_options"]["prewarm"] == true {
        return Err("Prompt cache prewarming is only supported by the Responses API".into());
    }
    if let Err(reason) = carry_cache_hints(source, target, original, translated) {
        tracing::warn!("dropping explicit prompt cache hints: {reason}");
        strip_breakpoints(translated);
        if let Some(body) = translated.as_object_mut() {
            body.remove("prompt_cache_options");
        }
        if target == Upstream::Responses {
            for field in ["prompt_cache_key", "prompt_cache_retention"] {
                if !original[field].is_null() {
                    translated[field] = original[field].clone();
                }
            }
        }
    }
    Ok(())
}

fn strip_breakpoints(body: &mut Value) {
    // get_mut, not indexing: indexing a missing key would insert a null field.
    for field in ["messages", "input"] {
        for item in body.get_mut(field).and_then(Value::as_array_mut).into_iter().flatten() {
            for part in ["content", "output"] {
                for block in item.get_mut(part).and_then(Value::as_array_mut).into_iter().flatten() {
                    if let Some(block) = block.as_object_mut() {
                        block.remove("prompt_cache_breakpoint");
                    }
                }
            }
        }
    }
}

fn carry_cache_hints(source: Format, target: Upstream, original: &Value, translated: &mut Value) -> Result<(), String> {
    let field = if source == Format::Responses { "input" } else { "messages" };
    let breakpoints = breakpoint_count(original, field);
    if target != Upstream::Responses {
        if breakpoints > 0 || original["prompt_cache_options"]["mode"] == "explicit" {
            return Err(
                "Explicit OpenAI prompt caching cannot be translated to this provider; use its native cache controls"
                    .into(),
            );
        }
        return Ok(());
    }
    if breakpoints != breakpoint_count(translated, "input") {
        return Err("This request's prompt cache breakpoints cannot be preserved during format translation; use the upstream's native API format".into());
    }
    if breakpoints > 0 {
        let mut conversation_started = false;
        for item in original[field].as_array().into_iter().flatten() {
            if item["content"].as_array().is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    !matches!(
                        block["type"].as_str(),
                        Some("text" | "input_text" | "output_text" | "image_url" | "input_image")
                    )
                })
            }) {
                return Err(
                    "Cache breakpoints with unsupported content require the upstream's native API format".into()
                );
            }
            if matches!(item["role"].as_str(), Some("system" | "developer")) {
                if conversation_started {
                    return Err(
                        "Cache breakpoints with interleaved system messages require the upstream's native API format"
                            .into(),
                    );
                }
            } else {
                conversation_started = true;
            }
            if item["role"] == "assistant"
                && item["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|b| !matches!(b["type"].as_str(), Some("text" | "output_text")))
                })
            {
                return Err(
                    "Cache breakpoints with non-text assistant content require the upstream's native API format".into(),
                );
            }
        }
    }
    for field in ["prompt_cache_key", "prompt_cache_retention"] {
        if !original[field].is_null() {
            translated[field] = original[field].clone();
        }
    }
    if let Some(options) = original["prompt_cache_options"].as_object() {
        let mut compatible = serde_json::Map::new();
        for field in ["mode", "ttl", "prewarm"] {
            if let Some(value) = options.get(field) {
                compatible.insert(field.into(), value.clone());
            }
        }
        translated["prompt_cache_options"] = Value::Object(compatible);
    }
    Ok(())
}

/// Explicit cache breakpoints in the content of a request's `field` items.
fn breakpoint_count(body: &Value, field: &str) -> usize {
    body[field]
        .as_array()
        .into_iter()
        .flatten()
        .map(|message| {
            ["content", "output"]
                .iter()
                .map(|field| {
                    message[field]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|block| !block["prompt_cache_breakpoint"].is_null())
                        .count()
                })
                .sum::<usize>()
        })
        .sum()
}

pub(super) fn parse_system(content: &Value, req: &mut Request) {
    let text = super::text_of(content);
    if text.is_empty() {
        return;
    }
    if let Some(blocks) = content.as_array()
        && blocks.iter().any(|block| !block["prompt_cache_breakpoint"].is_null())
    {
        let blocks = blocks
            .iter()
            .filter_map(|block| {
                Some(CacheTextBlock {
                    text: block["text"].as_str()?.to_string(),
                    breakpoint: block["prompt_cache_breakpoint"]["mode"] == "explicit",
                })
            })
            .collect();
        req.system_cache_blocks.insert(req.system.len(), blocks);
    }
    req.system.push(text);
}

pub(super) fn system_blocks(req: &Request, index: usize, kind: &str) -> Value {
    match req.system_cache_blocks.get(&index) {
        Some(blocks) => Value::Array(
            blocks
                .iter()
                .map(|block| {
                    let mut value = json!({"type": kind, "text": block.text});
                    if block.breakpoint {
                        value["prompt_cache_breakpoint"] = json!({"mode": "explicit"});
                    }
                    value
                })
                .collect(),
        ),
        None => json!([{"type": kind, "text": req.system[index]}]),
    }
}

pub(super) fn mark_breakpoint(content: &mut [Value]) {
    if let Some(last) = content.last_mut() {
        last["prompt_cache_breakpoint"] = json!({"mode": "explicit"});
    }
}

pub(super) fn has_breakpoints(parts: &[Part]) -> bool {
    parts.iter().any(|part| match part {
        Part::CacheBreakpoint => true,
        Part::ToolResult { content, .. } => has_breakpoints(content),
        _ => false,
    })
}

/// Merges adjacent turns with the same role, unless the client marked cache breakpoints, whose places merging would
/// move.
pub(super) fn merge_turns(messages: Vec<Message>) -> Vec<Message> {
    if messages.iter().any(|m| has_breakpoints(&m.parts)) {
        merge_tool_calls(messages)
    } else {
        merge_adjacent(messages)
    }
}

/// Preserve marked content boundaries while keeping parallel function calls in
/// one assistant turn, so that their results can follow it together, as Messages requires.
fn merge_tool_calls(messages: Vec<Message>) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    for message in messages {
        if let Some(last) = out.last_mut()
            && last.role == Role::Assistant
            && message.role == Role::Assistant
            && last.parts.iter().chain(&message.parts).any(|p| matches!(p, Part::ToolCall { .. }))
        {
            last.parts.extend(message.parts);
        } else {
            out.push(message);
        }
    }
    out
}

/// Content blocks as parts, each followed by its explicit cache breakpoint. `part` reads one block of the dialect.
pub(super) fn blocks(items: &[Value], part: impl Fn(&Value) -> Option<Part>) -> Vec<Part> {
    items
        .iter()
        .flat_map(|block| {
            let part = part(block);
            let breakpoint = (part.is_some() && block["prompt_cache_breakpoint"]["mode"] == "explicit")
                .then_some(Part::CacheBreakpoint);
            part.into_iter().chain(breakpoint)
        })
        .collect()
}

/// A `tool_choice`. `forced` names the tool an object choice forces, in the dialect's shape.
pub(super) fn parse_tool_choice<'a>(
    choice: &'a Value,
    forced: impl Fn(&'a Map<String, Value>) -> Option<&'a str>,
) -> Result<ToolChoice, String> {
    Ok(match choice {
        Value::String(s) if s == "none" => ToolChoice::None,
        Value::String(s) if s == "required" => ToolChoice::Required,
        Value::Object(o) => match forced(o) {
            Some(name) => ToolChoice::Tool(name.to_string()),
            // A list of allowed tools keeps its mode; the list itself narrows the tools, in `keep_allowed`.
            // Reference: CLIProxyAPI 7075ec9e and c8419674.
            None => match o.get("type").and_then(Value::as_str).unwrap_or("object") {
                "auto" => ToolChoice::Auto,
                "none" => ToolChoice::None,
                "required" | "any" => ToolChoice::Required,
                "allowed_tools" => {
                    let mode = o.get("mode").or_else(|| o.get("allowed_tools")?.get("mode"));
                    match mode.and_then(Value::as_str) {
                        Some("none") => ToolChoice::None,
                        Some("required") => ToolChoice::Required,
                        _ => ToolChoice::Auto,
                    }
                }
                // Both APIs name their hosted web search this way when it is forced.
                kind if kind.starts_with("web_search") || kind == "google_search" => {
                    ToolChoice::Tool("web_search".into())
                }
                // Another hosted tool the target cannot run leaves the model to choose. Reference: CLIProxyAPI
                // ConvertOpenAIResponsesRequestToClaude.
                "file_search" | "code_interpreter" | "image_generation" | "computer_use_preview" => ToolChoice::Auto,
                kind => return Err(format!("cannot translate tool_choice {kind}")),
            },
        },
        _ => ToolChoice::Auto,
    })
}

/// Narrows the tools to those an `allowed_tools` choice permits, in either API's shape. A name that matches no tool,
/// as a namespaced one may not, leaves every tool offered rather than losing one. Reference: CLIProxyAPI
/// ConvertOpenAIRequestToClaude, 7075ec9e, and c8419674.
pub(super) fn keep_allowed(
    tools: &mut Vec<crate::ir::Tool>,
    web_search: &mut Option<crate::ir::SearchTool>,
    choice: &Value,
) {
    if choice["type"] != "allowed_tools" {
        return;
    }
    let Some(list) = choice["tools"].as_array().or_else(|| choice["allowed_tools"]["tools"].as_array()) else { return };
    let mut allowed = Vec::new();
    let mut allows_search = false;
    for tool in list {
        if let Some(name) = tool["function"]["name"].as_str().or(tool["name"].as_str()) {
            allowed.push(name);
        } else if tool["type"].as_str().is_some_and(|kind| kind.starts_with("web_search") || kind == "google_search")
            || tool.get("google_search").is_some()
        {
            allows_search = true;
        }
    }
    if allowed.iter().all(|name| tools.iter().any(|tool| tool.name == *name)) {
        tools.retain(|tool| allowed.contains(&tool.name.as_str()));
        if !allows_search {
            *web_search = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::formats::{parse_request, responses};

    fn translated_cache_request(body: &Value) -> Result<Value, String> {
        let req = parse_request(Format::Chat, body)?;
        let mut out = responses::build_request(&req, "gpt-6-astra");
        preserve_cache_hints(Format::Chat, Upstream::Responses, body, &mut out)?;
        Ok(out)
    }

    #[test]
    fn openai_cache_hints_and_exact_text_boundaries_survive_translation() {
        let body = json!({
            "model":"gpt-6-astra",
            "prompt_cache_key":"task", "prompt_cache_retention":"24h",
            "prompt_cache_options":{"mode":"explicit","ttl":"30m"},
            "messages":[
                {"role":"system","content":[
                    {"type":"text","text":"stable instructions","prompt_cache_breakpoint":{"mode":"explicit"}},
                    {"type":"text","text":"variable instructions"}
                ]},
                {"role":"user","content":[
                    {"type":"text","text":"stable context","prompt_cache_breakpoint":{"mode":"explicit"}},
                    {"type":"text","text":"changing question"}
                ]},
                {"role":"user","content":"another user turn"},
                {"role":"assistant","content":[
                    {"type":"text","text":"stable answer","prompt_cache_breakpoint":{"mode":"explicit"}},
                    {"type":"text","text":"answer suffix"}
                ]}
            ]
        });
        let responses = translated_cache_request(&body).unwrap();
        for field in ["prompt_cache_key", "prompt_cache_retention", "prompt_cache_options"] {
            assert_eq!(responses[field], body[field]);
        }
        for index in [0, 1, 3] {
            assert_eq!(responses["input"][index]["content"][0]["prompt_cache_breakpoint"], json!({"mode":"explicit"}));
            assert!(responses["input"][index]["content"][1]["prompt_cache_breakpoint"].is_null());
        }
        assert_eq!(responses["input"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn openai_cache_breakpoints_preserve_images_and_tool_text_boundaries() {
        let body = json!({"messages":[
            {"role":"user","content":[
                {"type":"image_url","image_url":{"url":"https://example.com/image.png"},"prompt_cache_breakpoint":{"mode":"explicit"}},
                {"type":"text","text":"describe this"}
            ]},
            {"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"call_1","content":[
                {"type":"text","text":"stable result","prompt_cache_breakpoint":{"mode":"explicit"}},
                {"type":"text","text":"volatile result"}
            ]}
        ]});
        let responses = translated_cache_request(&body).unwrap();
        assert_eq!(responses["input"][0]["content"][0]["prompt_cache_breakpoint"], json!({"mode":"explicit"}));
        assert_eq!(responses["input"][2]["output"][0]["prompt_cache_breakpoint"], json!({"mode":"explicit"}));
        assert!(responses["input"][2]["output"][1]["prompt_cache_breakpoint"].is_null());
    }

    #[test]
    fn cache_translation_rejects_unsupported_boundaries_and_responses_only_prewarm() {
        let body = json!({"messages":[{"role":"user","content":[
            {"type":"file","file":{"file_id":"file_1"}},
            {"type":"text","text":"cached suffix","prompt_cache_breakpoint":{"mode":"explicit"}}
        ]}],"prompt_cache_key":"task","prompt_cache_options":{"mode":"explicit"}});
        // Boundaries that can't be kept fall back to default caching; the request still goes.
        let out = translated_cache_request(&body).unwrap();
        assert!(out["prompt_cache_options"].is_null());
        assert_eq!(out["prompt_cache_key"], "task");
        assert!(!out.to_string().contains("prompt_cache_breakpoint"));
        let body = json!({"messages":[{"role":"user","content":"context"}],"prompt_cache_options":{"prewarm":true}});
        assert_eq!(translated_cache_request(&body).unwrap()["prompt_cache_options"], json!({"prewarm":true}));
        let mut claude = json!({});
        let error = preserve_cache_hints(Format::Chat, Upstream::Claude, &body, &mut claude).unwrap_err();
        assert!(error.contains("prewarming"), "{error}");
        let body =
            json!({"messages":[{"role":"user","content":"question"}],"prompt_cache_options":{"mode":"explicit"}});
        let mut claude = json!({});
        preserve_cache_hints(Format::Chat, Upstream::Claude, &body, &mut claude).unwrap();
        assert_eq!(claude, json!({}));
        let mut out = json!({});
        preserve_cache_hints(
            Format::Claude,
            Upstream::Responses,
            &json!({"cache_control":{"type":"ephemeral","ttl":"1h"}}),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, json!({}));
    }

    #[test]
    fn cache_translation_keeps_intentional_explicit_mode_without_breakpoints() {
        let body = json!({"messages":[{"role":"user","content":"uncached question"}],
            "prompt_cache_options":{"mode":"explicit","ttl":"30m"}});
        let out = translated_cache_request(&body).unwrap();
        assert_eq!(out["prompt_cache_options"], body["prompt_cache_options"]);
    }

    #[test]
    fn cache_translation_preserves_explicit_openai_extensions_from_claude() {
        let original = json!({
            "messages":[{"role":"user","content":"question"}],
            "cache_control":{"type":"ephemeral","ttl":"1h"},
            "prompt_cache_key":"task", "prompt_cache_retention":"24h",
            "prompt_cache_options":{"mode":"implicit","ttl":"30m"}
        });
        let mut out = json!({});
        preserve_cache_hints(Format::Claude, Upstream::Responses, &original, &mut out).unwrap();
        for field in ["prompt_cache_key", "prompt_cache_retention", "prompt_cache_options"] {
            assert_eq!(out[field], original[field]);
        }
        assert!(out["cache_control"].is_null());
    }

    #[test]
    fn cache_translation_drops_breakpoints_that_reordering_would_move() {
        // Why each request can't keep its breakpoints, and that it still goes out without them.
        let cases = [
            (
                json!({"messages":[
                    {"role":"user","content":"question"},
                    {"role":"system","content":[{"type":"text","text":"late instructions","prompt_cache_breakpoint":{"mode":"explicit"}}]}
                ]}),
                "interleaved",
            ),
            (
                json!({"messages":[{"role":"user","content":[
                    {"type":"file","file":{"file_id":"file_1"}},
                    {"type":"text","text":"cached suffix","prompt_cache_breakpoint":{"mode":"explicit"}}
                ]}]}),
                "unsupported content",
            ),
        ];
        for (original, reason) in cases {
            let req = parse_request(Format::Chat, &original).unwrap();
            let mut built = responses::build_request(&req, "gpt-6-astra");
            assert!(
                carry_cache_hints(Format::Chat, Upstream::Responses, &original, &mut built)
                    .unwrap_err()
                    .contains(reason)
            );
            let out = translated_cache_request(&original).unwrap();
            assert!(!out.to_string().contains("prompt_cache_breakpoint"), "{reason}");
        }
    }

    #[test]
    fn cache_breakpoints_keep_parallel_tool_calls_in_one_assistant_turn() {
        let original = json!({"input":[
            {"role":"user","content":[{"type":"input_text","text":"context","prompt_cache_breakpoint":{"mode":"explicit"}}]},
            {"type":"function_call","call_id":"a","name":"first","arguments":"{}"},
            {"type":"function_call","call_id":"b","name":"second","arguments":"{}"},
            {"type":"function_call_output","call_id":"a","output":"first result"},
            {"type":"function_call_output","call_id":"b","output":"second result"}
        ]});
        let req = parse_request(Format::Responses, &original).unwrap();
        let calls = |message: &Message| message.parts.iter().filter(|p| matches!(p, Part::ToolCall { .. })).count();
        assert_eq!(req.messages.iter().map(calls).collect::<Vec<_>>(), [0, 2, 0, 0]);
    }
}
