//! Native Gemini generateContent request and response translation.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::{End, Frame, StreamParser, StreamRenderer};
use crate::document::Source;
use crate::ir::{
    Aggregate, Event, Finish, Image, Message, Part, Request, ResponseFormat, Role, Sig, ToolChoice, Upstream, Usage,
    WebPage, WebSearch, new_id, parse_args, parts_text,
};
use crate::sse::SseEvent;
use crate::{Error, Result};

const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";

/// Gemini clients are served only by Gemini upstreams, which take their requests as sent. Translating their
/// thought signatures and function responses to another vendor would lose them.
pub const CLIENT_ONLY: &str = "the Gemini API route serves only Gemini models";

/// Gemini accepts inline media, but not arbitrary remote URLs in these content parts.
pub fn validate_request(req: &Request) -> Result<()> {
    for part in req.messages.iter().flat_map(|message| &message.parts) {
        validate_part(part)?;
    }
    if let Some(search) = &req.web_search
        && search.blocked_domains.is_some()
    {
        return Err(Error::InvalidRequest("Gemini web search cannot use blocked domains".into()));
    }
    Ok(())
}

fn validate_part(part: &Part) -> Result<()> {
    match part {
        Part::Image(Image::Url(_)) | Part::Document(crate::document::Document { source: Source::Url(_), .. }) => {
            Err(Error::InvalidRequest("Gemini requires inline image and document data".into()))
        }
        Part::RedactedReasoning(_) => Err(Error::InvalidRequest("Gemini cannot replay redacted reasoning".into())),
        Part::ToolResult { content, .. } => {
            for part in content {
                validate_part(part)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Reference: CLIProxyAPI v8.0.46 ConvertClaudeRequestToGemini and
/// convertOpenAIResponsesRequestToGemini (commit 9717e325ba6ab2c7483ea93ccb5f2047eb2e7dd5).
pub fn build_request(req: &Request, model: &str) -> Value {
    let mut out = json!({ "contents": contents(&req.messages), "safetySettings": [
        {"category":"HARM_CATEGORY_HARASSMENT","threshold":"OFF"},
        {"category":"HARM_CATEGORY_HATE_SPEECH","threshold":"OFF"},
        {"category":"HARM_CATEGORY_SEXUALLY_EXPLICIT","threshold":"OFF"},
        {"category":"HARM_CATEGORY_DANGEROUS_CONTENT","threshold":"OFF"},
        {"category":"HARM_CATEGORY_CIVIC_INTEGRITY","threshold":"BLOCK_NONE"}
    ] });
    if !req.system.is_empty() {
        out["systemInstruction"] = json!({
            "parts": req.system.iter().filter(|text| !text.is_empty()).map(|text| json!({"text":text})).collect::<Vec<_>>()
        });
    }
    let mut tools = Vec::new();
    if let Some(search) = &req.web_search {
        let mut tool = json!({"googleSearch":{}});
        if let Some(domains) = &search.allowed_domains {
            tool["googleSearch"]["includedDomains"] = domains.clone();
        }
        tools.push(tool);
    }
    if !req.tools.is_empty() {
        tools.push(json!({"functionDeclarations":req.tools.iter().map(|tool| {
            let mut value = json!({"name":tool.name,"description":tool.description,"parametersJsonSchema":tool.parameters});
            if tool.strict { value["parametersJsonSchema"]["additionalProperties"] = false.into(); }
            value
        }).collect::<Vec<_>>() }));
    }
    if !tools.is_empty() {
        out["tools"] = tools.into();
    }
    if !req.tools.is_empty() {
        let mode = match req.tool_choice {
            ToolChoice::Auto if req.tools.iter().any(|tool| tool.strict) => "VALIDATED",
            ToolChoice::Auto => "AUTO",
            ToolChoice::None => "NONE",
            ToolChoice::Required | ToolChoice::Tool(_) => "ANY",
        };
        out["toolConfig"] = json!({"functionCallingConfig":{"mode":mode}});
        // Gemini cannot limit a turn to one call, so `parallel_tool_calls: false` is ignored. Reference: CLIProxyAPI
        // ConvertOpenAIResponsesRequestToGemini. Its Chat path (commit 49eec664) turns tools off instead, which
        // makes "at most one call" mean "no calls".
        if let ToolChoice::Tool(name) = &req.tool_choice {
            out["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"] = json!([name]);
        }
        if req.web_search.is_some() {
            out["toolConfig"]["includeServerSideToolInvocations"] = true.into();
        }
    }
    let mut config = json!({});
    if let Some(value) = req.max_tokens {
        config["maxOutputTokens"] = value.into();
    }
    if let Some(value) = req.temperature {
        config["temperature"] = value.into();
    }
    if let Some(value) = req.top_p {
        config["topP"] = value.into();
    }
    if !req.stop.is_empty() {
        config["stopSequences"] = json!(req.stop);
    }
    if let Some(format) = &req.response_format {
        config["responseMimeType"] = "application/json".into();
        if let ResponseFormat::JsonSchema { schema, .. } = format {
            config["responseJsonSchema"] = schema.clone();
        }
    }
    if !config.as_object().expect("object").is_empty() {
        out["generationConfig"] = config;
    }
    if let Some(thinking) = req.thinking {
        crate::thinking::write(Upstream::Gemini, &mut out, thinking, model);
    }
    if let Some(summary) = req.summary
        && req.thinking.is_some()
        && req.thinking != Some(crate::thinking::Thinking::Off)
    {
        out["generationConfig"]["thinkingConfig"]["includeThoughts"] = summary.into();
    }
    out
}

/// Gathers the results of one model turn's calls into a single user turn, in call order, and moves any
/// system notices that sit among them behind it. Gemini rejects a call group answered across several turns.
/// Reference: CLIProxyAPI 3ac38498 and orderOpenAIResponsesFunctionCallOutputs.
fn group_results<'a>(messages: &'a [Message]) -> Vec<Cow<'a, Message>> {
    let mut out = Vec::with_capacity(messages.len());
    let mut at = 0;
    while at < messages.len() {
        let message = &messages[at];
        at += 1;
        out.push(Cow::Borrowed(message));
        if message.role != Role::Assistant {
            continue;
        }
        let call_ids = |message: &'a Message| {
            message.parts.iter().filter_map(|part| match part {
                Part::ToolCall { id, .. } => Some(id.as_str()),
                _ => None,
            })
        };
        let mut calls = call_ids(message).collect::<Vec<_>>();
        while let Some(next) = messages.get(at).filter(|next| next.role == Role::Assistant) {
            calls.extend(call_ids(next));
            out.push(Cow::Borrowed(next));
            at += 1;
        }
        let mut results = Vec::new();
        let mut notices = Vec::new();
        let mut rest = None;
        let mut end = at;
        let mut open = calls.len();
        while let Some(next) = messages.get(end) {
            let leading = next.parts.iter().take_while(|part| matches!(part, Part::ToolResult { .. })).count();
            if next.role == Role::User && leading > 0 {
                open = open.saturating_sub(leading);
                results.extend(&next.parts[..leading]);
                end += 1;
                // Text that follows the results belongs to the same client turn, so it ends the group.
                if leading < next.parts.len() {
                    rest = Some(Message { role: Role::User, parts: next.parts[leading..].to_vec() });
                    break;
                }
            } else if next.role == Role::System && open > 0 {
                notices.push(next);
                end += 1;
            } else {
                break;
            }
        }
        if results.is_empty() {
            continue;
        }
        let position = |part: &&Part| match part {
            Part::ToolResult { id, .. } => calls.iter().position(|call| call == id).unwrap_or(calls.len()),
            _ => calls.len(),
        };
        results.sort_by_key(position);
        let mut parts = results.into_iter().cloned().collect::<Vec<_>>();
        // Without notices the text rides in the result turn, ahead of the results.
        if notices.is_empty() {
            parts.extend(rest.take().into_iter().flat_map(|message| message.parts));
        }
        out.push(Cow::Owned(Message { role: Role::User, parts }));
        out.extend(notices.into_iter().map(Cow::Borrowed));
        out.extend(rest.map(Cow::Owned));
        at = end;
    }
    out
}

fn contents(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut names = BTreeMap::<String, String>::new();
    for message in messages {
        if message.role == Role::Assistant {
            for part in &message.parts {
                if let Part::ToolCall { id, name, .. } = part {
                    names.insert(id.clone(), name.clone());
                }
            }
        }
    }
    for message in &group_results(messages) {
        let role = if message.role == Role::Assistant { "model" } else { "user" };
        let mut parts = Vec::new();
        let mut pending_signature = None::<String>;
        for part in &message.parts {
            match part {
                Part::Text(text) if message.role == Role::System => {
                    parts.push(json!({"text":format!("<system-reminder>\n{text}\n</system-reminder>")}));
                }
                Part::Text(text) if !text.is_empty() => {
                    let mut part = json!({"text":text});
                    if message.role == Role::Assistant
                        && let Some(signature) = pending_signature.take()
                    {
                        part["thoughtSignature"] = signature.into();
                    }
                    parts.push(part);
                }
                Part::Refusal(text) if !text.is_empty() => parts.push(json!({"text":text})),
                Part::WebSearch(search) => parts.push(json!({"text":search.text()})),
                Part::Image(Image::Base64 { mime, data }) => {
                    parts.push(json!({"inlineData":{"mimeType":mime,"data":data}}))
                }
                Part::Document(document) => {
                    if let Source::Base64 { mime, data } = &document.source {
                        parts.push(json!({"inlineData":{"mimeType":mime,"data":data}}));
                    }
                }
                Part::Reasoning { text, sig } if message.role == Role::Assistant => {
                    if *sig == Some(Sig::Commentary) {
                        if !text.is_empty() {
                            parts.push(json!({"text":text}));
                        }
                    } else if let Some(Sig::Gemini(signature)) = sig {
                        // A signature-only part belongs to the answer text or function call that follows it.
                        if text.is_empty() {
                            if let Some(previous) = pending_signature.replace(signature.clone()) {
                                parts.push(json!({"text":"","thoughtSignature":previous}));
                            }
                        } else {
                            parts.push(json!({"text":text,"thought":true,"thoughtSignature":signature}));
                        }
                    } else if !text.is_empty() {
                        parts.push(json!({"text":text,"thought":true}));
                    }
                }
                Part::ToolCall { id, name, args } => {
                    let mut part = json!({"functionCall":{"id":id,"name":name,"args":parse_args(args)}});
                    if let Some(signature) = pending_signature.take() {
                        part["thoughtSignature"] = signature.into();
                    }
                    parts.push(part);
                }
                Part::ToolResult { id, content, is_error } => {
                    let name = names.get(id).map(String::as_str).unwrap_or(id);
                    // Tool output stays a string, since parsed JSON can draw an upstream 400, and a failure goes under
                    // `error`. Reference: CLIProxyAPI 9d0a60bf, 81de4b9c, 068fe153.
                    let key = if *is_error { "error" } else { "result" };
                    let response = json!({ key: parts_text(content) });
                    let mut result = json!({"id":id,"name":name,"response":response});
                    // Media rides inside the response, not beside it. Reference: CLIProxyAPI be864305, 728ea8b8,
                    // 4e26182d.
                    let media = content
                        .iter()
                        .filter_map(|item| match item {
                            Part::Image(Image::Base64 { mime, data })
                            | Part::Document(crate::document::Document {
                                source: Source::Base64 { mime, data }, ..
                            }) => Some(json!({"inlineData":{"mimeType":mime,"data":data}})),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if !media.is_empty() {
                        result["parts"] = media.into();
                    }
                    parts.push(json!({"functionResponse":result}));
                }
                Part::CacheBreakpoint
                | Part::Reasoning { .. }
                | Part::RedactedReasoning(_)
                | Part::Image(_)
                | Part::Audio { .. }
                | Part::ToolAddition(_) => {}
                Part::Text(_) | Part::Refusal(_) => {}
            }
        }
        // A signature that ended the turn goes back as the empty text part that carried it.
        if let Some(signature) = pending_signature {
            parts.push(json!({"text":"","thoughtSignature":signature}));
        }
        if !parts.is_empty() {
            let has_result = parts.iter().any(|part| part["functionResponse"].is_object());
            if role == "user" && has_result {
                // Place all follow-up user parts (text, images, documents) before function responses while preserving
                // relative order within each group. Reference: CLIProxyAPI ReorderGeminiUserParts and 7fa52365.
                parts.sort_by_key(|part| part["functionResponse"].is_object());
            }
            if let Some(last) = out.last_mut()
                && role == "user"
                && last["role"] == role
                && !has_result
                && last["parts"]
                    .as_array()
                    .is_some_and(|parts| parts.iter().all(|part| !part["functionResponse"].is_object()))
            {
                last["parts"].as_array_mut().expect("parts array").extend(parts);
                continue;
            }
            out.push(json!({"role":role,"parts":parts}));
        }
    }
    // Only the first call in each parallel group needs a fallback signature. Thought parts keep the group open.
    // Reference: CLIProxyAPI SanitizeGeminiRequestThoughtSignatures, commit 9717e325.
    for content in &mut out {
        if content["role"] != "model" {
            continue;
        }
        let mut first_call_seen = false;
        for part in content["parts"].as_array_mut().expect("parts array") {
            let call = part["functionCall"].is_object();
            if part["thoughtSignature"] == SKIP_SIGNATURE && !(call && !first_call_seen) {
                part.as_object_mut().expect("part object").remove("thoughtSignature");
            }
            if call && !first_call_seen && part["thoughtSignature"].as_str().is_none_or(str::is_empty) {
                part["thoughtSignature"] = SKIP_SIGNATURE.into();
            }
            if call || part["thought"] != true {
                first_call_seen = call;
            }
        }
    }
    // Gemini rejects an unfinished assistant prefill. Keep signed thought and tool turns.
    // Reference: CLIProxyAPI stripTrailingOpenAIResponsesModelPrefill.
    if out.last().is_some_and(|content| {
        content["role"] == "model"
            && content["parts"].as_array().is_some_and(|parts| {
                parts.iter().all(|part| {
                    part["text"].is_string() && part["thought"] != true && part["thoughtSignature"].is_null()
                })
            })
    }) {
        out.pop();
    }
    out
}

#[derive(Default)]
pub struct Parser {
    next_tool: usize,
    saw_tool: bool,
    /// Text, a tool call or an image has come out of the model, as opposed to thoughts alone. A response that ends
    /// abnormally before this is a failure, and one that ends abnormally after it is a cut-short answer.
    output: bool,
    pending_end: Option<End>,
    active_tool: Option<ActiveTool>,
    grounded: bool,
    /// A frame with candidates or usage has come in, whether or not it held anything.
    shell: bool,
    /// A candidate finished with CONTINUATION, which Antigravity sends when the turn goes on in another request.
    continued: bool,
    /// The signature of an empty text part, until the part after it shows whose it is.
    carrier: Option<String>,
    /// The last part was a tool call or result of Google's own, which proxi does not relay.
    server_tool: bool,
    /// The signatures those parts carried.
    server_signatures: Vec<String>,
}

struct ActiveTool {
    key: usize,
    id: String,
    name: String,
    args: Value,
}

/// Marks the error that stands for a turn that ended abnormally with no output, as the `status` of an error object
/// the parser adds to the frame. The Google provider reads it to try another account without cooling this one; keep
/// it equal to `ZERO_OUTPUT` in `providers/google/mod.rs`.
const ZERO_OUTPUT: &str = "PROXI_ZERO_OUTPUT";

fn zero_output(code: u16, message: String) -> Value {
    json!({"error":{"code":code,"status":ZERO_OUTPUT,"message":message}})
}

/// The status of an abnormal finish. The marker error carries it so the provider still fails over, and it is what the
/// client sees once no account is left.
///
/// Why: this deviates from CLIProxyAPI, which answers 502. The model fails the same way on a retry, and clients retry
/// 5xx and `server_error`, so each retry would spend the user's quota again. 422 maps to no server or transient code in
/// any client format.
const ABNORMAL_FINISH: u16 = 422;

/// Whether a part holds a tool call or media with something in it. An empty shell such as `functionCall: {}` does
/// not. Reference: CLIProxyAPI InspectGeminiZeroOutputPayload.
fn tool_or_media(part: &Value) -> bool {
    let filled = |value: &Value, keys: &[&str]| {
        keys.iter().any(|key| value[*key].as_str().is_some_and(|s| !s.trim().is_empty()))
    };
    let non_empty = |value: &Value, keys: &[&str]| {
        keys.iter().any(|key| match &value[*key] {
            Value::Array(items) => !items.is_empty(),
            Value::Object(fields) => !fields.is_empty(),
            _ => false,
        })
    };
    let either = |keys: [&str; 2], check: &dyn Fn(&Value) -> bool| keys.into_iter().any(|key| check(&part[key]));
    either(["functionCall", "function_call"], &|call| {
        call.is_object() && (filled(call, &["name", "id"]) || non_empty(call, &["partialArgs", "partial_args", "args"]))
    }) || either(["inlineData", "inline_data"], &|data| data.is_object() && filled(data, &["data"]))
        || either(["fileData", "file_data"], &|data| data.is_object() && filled(data, &["fileUri", "file_uri"]))
        || either(["executableCode", "executable_code"], &|code| code.is_object() && filled(code, &["code"]))
        || either(["codeExecutionResult", "code_execution_result"], &|result| {
            result.is_object() && filled(result, &["output", "outcome"])
        })
        // Reference: CLIProxyAPI 3e7faea9.
        || either(["audioTranscription", "audio_transcription"], &|at| at.is_object() && filled(at, &["text"]))
}

/// Whether a part carries something the client sees: text or a tool call or media with content, but not a thought,
/// whose draft images stay out of the answer. Whitespace is not text.
fn visible(part: &Value) -> bool {
    part["thought"] != true
        && (part["text"].as_str().is_some_and(|text| !text.trim().is_empty()) || tool_or_media(part))
}

/// A thought with text, or with a tool call or media, is not an empty shell, though it is no output.
fn thought_output(part: &Value) -> bool {
    part["thought"] == true && (part["text"].as_str().is_some_and(|text| !text.is_empty()) || tool_or_media(part))
}

/// Grounding chunks count as output even with no parts.
fn frame_has_output(value: &Value) -> bool {
    value["candidates"].as_array().is_some_and(|candidates| {
        candidates.iter().any(|candidate| {
            candidate["groundingMetadata"]["groundingChunks"].as_array().is_some_and(|chunks| !chunks.is_empty())
                || candidate["content"]["parts"].as_array().is_some_and(|parts| parts.iter().any(visible))
        })
    })
}

/// The error for the first candidate whose finish reason ends the turn with no output.
fn invalid_candidate(value: &Value, output: bool) -> Option<String> {
    value["candidates"].as_array()?.iter().find_map(|candidate| {
        finish_reason(candidate)
            .filter(|reason| invalid_finish(reason, output))
            .map(|reason| abnormal(candidate, reason))
    })
}

/// Gemini's `finishMessage` says what went wrong, such as which call was malformed, so the error keeps it.
fn abnormal(candidate: &Value, reason: &str) -> String {
    match candidate["finishMessage"].as_str().map(str::trim).filter(|message| !message.is_empty()) {
        Some(message) => format!("Gemini response finished with {reason}: {message}"),
        None => format!("Gemini response finished with {reason}"),
    }
}

/// Whether a part is a tool call Google runs itself, or its result.
fn server_side_tool(part: &Value) -> bool {
    ["toolCall", "tool_call", "toolResponse", "tool_response"].iter().any(|field| part[field].is_object())
}

impl Parser {
    /// Sends a signature ahead of the part it belongs to, as a signature-only reasoning block.
    fn carry(signature: String, out: &mut Vec<Event>) {
        out.push(Event::ReasoningEnd);
        out.push(Event::ReasoningSig(Sig::Gemini(signature)));
        out.push(Event::ReasoningEnd);
    }

    fn finish_tool(&mut self, out: &mut Vec<Event>) {
        if let Some(tool) = self.active_tool.take() {
            out.push(Event::ToolArgs { key: tool.key, delta: tool.args.to_string() });
            out.push(Event::ToolEnd { key: tool.key });
        }
    }

    fn call(&mut self, call: &Value, signature: Option<&str>, out: &mut Vec<Event>) {
        let name = call["name"].as_str().unwrap_or_default();
        let id = call["id"].as_str().unwrap_or_default();
        // A chunk without a name continues the open call even when it brings the call's ID late, since that ID may
        // differ from the one proxi made up when the call started without one. Reference: CLIProxyAPI 6f8aa9ca.
        let continues = self
            .active_tool
            .as_ref()
            .is_some_and(|tool| name.is_empty() || (name == tool.name && (id.is_empty() || id == tool.id)));
        if !continues {
            self.finish_tool(out);
            if name.is_empty() {
                return;
            }
            if let Some(signature) = signature {
                out.push(Event::ReasoningEnd);
                out.push(Event::ReasoningSig(Sig::Gemini(signature.into())));
                out.push(Event::ReasoningEnd);
            }
            let key = self.next_tool;
            self.next_tool += 1;
            self.saw_tool = true;
            let id = if id.is_empty() { new_id("call_") } else { id.to_string() };
            out.push(Event::ToolStart { key, id: id.clone(), name: name.into() });
            self.active_tool = Some(ActiveTool { key, id, name: name.into(), args: json!({}) });
        }
        if let Some(tool) = self.active_tool.as_mut() {
            if let Some(args) = call.get("args").filter(|args| args.is_object()) {
                tool.args = args.clone();
            }
            let partials = call.get("partialArgs").or_else(|| call.get("partial_args")).and_then(Value::as_array);
            for partial in partials.into_iter().flatten() {
                let Some(path) = partial["jsonPath"].as_str().or_else(|| partial["json_path"].as_str()) else {
                    continue;
                };
                let value = [
                    "stringValue",
                    "string_value",
                    "numberValue",
                    "number_value",
                    "boolValue",
                    "bool_value",
                    "nullValue",
                    "null_value",
                ]
                .into_iter()
                .find_map(|field| partial.get(field));
                if let Some(value) = value {
                    set_partial(&mut tool.args, path, value);
                }
            }
        }
        if call["willContinue"] != true && call["will_continue"] != true {
            self.finish_tool(out);
        }
    }
}

fn set_partial(root: &mut Value, path: &str, value: &Value) {
    let mut path = match path.strip_prefix('$') {
        Some(path) => path,
        None => return,
    };
    let mut at = root;
    while !path.is_empty() {
        if let Some(rest) = path.strip_prefix('.') {
            let end = rest.find(['.', '[']).unwrap_or(rest.len());
            if end == 0 {
                return;
            }
            let key = &rest[..end];
            if !at.is_object() {
                *at = json!({});
            }
            at = &mut at[key];
            path = &rest[end..];
        } else if let Some(rest) = path.strip_prefix('[') {
            let Some((index, tail)) = rest.split_once(']') else { return };
            let Ok(index) = index.parse::<usize>() else { return };
            if index > 1024 {
                return;
            }
            if !at.is_array() {
                *at = json!([]);
            }
            let items = at.as_array_mut().expect("array");
            if items.len() <= index {
                items.resize(index + 1, Value::Null);
            }
            at = &mut items[index];
            path = tail;
        } else {
            return;
        }
    }
    if let (Value::String(existing), Some(delta)) = (&mut *at, value.as_str()) {
        existing.push_str(delta);
    } else {
        *at = value.clone();
    }
}

impl StreamParser for Parser {
    fn normalize(&mut self, event: &mut SseEvent) -> Result<()> {
        let Ok(mut value) = serde_json::from_str::<Value>(&event.data) else { return Ok(()) };
        if self.normalize_value(event.event.as_deref(), event.data.len(), &mut value)? {
            event.data = value.to_string();
        }
        Ok(())
    }

    fn normalize_value(&mut self, _event: Option<&str>, _raw_len: usize, value: &mut Value) -> Result<bool> {
        let mut changed = in_band_error(value);
        if value["response"].is_object()
            && (value["response"]["candidates"].is_array()
                || value["response"]["usageMetadata"].is_object()
                || value["response"]["usage_metadata"].is_object()
                || value["response"]["promptFeedback"].is_object()
                || value["response"]["error"].is_object())
        {
            *value = value["response"].take();
            changed = true;
        }
        changed |= camel_case_fields(value);
        self.continued |= value["candidates"].as_array().into_iter().flatten().any(|candidate| {
            candidate["finishReason"].as_str().is_some_and(|reason| reason.trim().eq_ignore_ascii_case("CONTINUATION"))
        });
        // Events after the commit may never reach `feed`, so output is noted here.
        self.output |= frame_has_output(value);
        self.shell |= value["candidates"].is_array() || value["usageMetadata"].is_object();
        // The error body names the failure for the provider, since a zero-output turn is no fault of the account.
        if !value["error"].is_object()
            && let Some(message) = invalid_candidate(value, self.output)
        {
            let error = zero_output(ABNORMAL_FINISH, message)["error"].take();
            value["error"] = error;
            changed = true;
        }
        Ok(changed)
    }

    fn end(&self, event: &SseEvent) -> Option<End> {
        if event.data.trim() == "[DONE]" {
            return self.pending_end;
        }
        self.end_value(event.event.as_deref(), &serde_json::from_str::<Value>(&event.data).ok()?)
    }

    fn end_value(&self, _event: Option<&str>, value: &Value) -> Option<End> {
        if value["error"].is_object() {
            return Some(End::Failed);
        }
        let finish = finish_reason(&value["candidates"][0]);
        let output = self.output || frame_has_output(value);
        let terminal = finish.map(|reason| terminal(reason, output)).or(self.pending_end);
        if value["usageMetadata"].is_object() { terminal } else { None }
    }

    fn failed(&self, event: &SseEvent) -> bool {
        serde_json::from_str::<Value>(&event.data).is_ok_and(|value| self.failed_value(event.event.as_deref(), &value))
    }

    fn failed_value(&self, _event: Option<&str>, value: &Value) -> bool {
        let output = self.output || frame_has_output(value);
        value["error"].is_object() || invalid_candidate(value, output).is_some()
    }

    fn holdable(&self, event: &SseEvent) -> bool {
        if event.data.trim().is_empty() {
            return true;
        }
        // A candidate with nothing in it, such as a lone signature, or a non-JSON frame (such as an HTML error page
        // returned with HTTP 200) is held too, so that a stream that ends with no output fails before the commit and
        // another account takes the request. Reference: CLIProxyAPI f2efe2c4 and 20be744e.
        serde_json::from_str::<Value>(&event.data)
            .map_or(true, |value| self.holdable_value(event.event.as_deref(), &value))
    }

    fn holdable_value(&self, _event: Option<&str>, value: &Value) -> bool {
        let empty = |candidate: &Value| {
            finish_reason(candidate).is_none()
                && candidate["groundingMetadata"]["groundingChunks"].as_array().is_none_or(Vec::is_empty)
                && candidate["content"]["parts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .all(|part| !visible(part) && !thought_output(part))
        };
        value["candidates"].as_array().into_iter().flatten().all(empty)
            && !value["error"].is_object()
            && !value["promptFeedback"]["blockReason"].as_str().is_some_and(|reason| !reason.trim().is_empty())
    }

    fn eof(&self) -> Option<End> {
        // Antigravity can close a complete tool-call response without finishReason.
        // Reference: CLIProxyAPI antigravityNoFinishReasonSSE, commit 9717e325.
        self.pending_end
            .or_else(|| (self.saw_tool && self.active_tool.is_none()).then_some(End::Completed))
            // Why: a turn Antigravity left at CONTINUATION goes on in a request proxi does not make. CLIProxyAPI
            // resumes it with the continuation token; proxi ends the answer it has as cut short.
            .or_else(|| (self.continued && self.output).then_some(End::Incomplete))
    }

    /// Frames with candidates but no output, then a close, are an empty answer. Reference: CLIProxyAPI
    /// GeminiZeroOutputStreamGuard.Finalize.
    fn empty_eof(&self) -> Option<Value> {
        (self.shell && !self.output).then(|| zero_output(502, "upstream stream closed with zero output".into()))
    }

    fn feed(&mut self, event: &SseEvent, out: &mut Vec<Event>) {
        let Ok(value) = serde_json::from_str::<Value>(&event.data) else { return };
        self.feed_value(event.event.as_deref(), &value, out);
    }

    fn feed_value(&mut self, _event: Option<&str>, value: &Value, out: &mut Vec<Event>) {
        self.output |= frame_has_output(value);
        if value["error"].is_object() {
            let error = &value["error"];
            // A code that is not an HTTP error, such as a 200 inside the body, must still fail the request.
            // Reference: CLIProxyAPI ec25cc83.
            out.push(Event::Error {
                status: error["code"].as_u64().filter(|code| (400..=599).contains(code)).unwrap_or(502) as u16,
                message: error["message"].as_str().unwrap_or("Gemini request failed").into(),
            });
            return;
        }
        for candidate in value["candidates"].as_array().into_iter().flatten().take(1) {
            for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
                let signature = part["thoughtSignature"].as_str().or_else(|| part["thought_signature"].as_str());
                // A signature on answer text, or on an empty text part, rides ahead of it as a signature-only
                // reasoning block, which the request puts back on the part that follows it. Reference: CLIProxyAPI
                // 9176cb22 and 4a9effcb.
                let call = part.get("functionCall").or_else(|| part.get("function_call")).filter(|c| c.is_object());
                // Google rejects a function call that comes back with the signature of its own tool's call, so a
                // signature beside one of those parts goes nowhere. Reference: CLIProxyAPI 3fd0027d,
                // ConvertGeminiResponseToOpenAIResponses.
                if server_side_tool(part) {
                    self.carrier = None;
                    self.server_tool = true;
                    self.server_signatures.extend(signature.map(String::from));
                    continue;
                }
                if let Some(carrier) = self.carrier.take() {
                    Self::carry(carrier, out);
                }
                self.server_tool &= part["text"] == "" && call.is_none();
                if let Some(signature) = signature
                    && part["thought"] != true
                    && part["text"].is_string()
                    && call.is_none()
                {
                    if part["text"] != "" {
                        Self::carry(signature.into(), out);
                    } else if !self.server_tool && !self.server_signatures.iter().any(|seen| seen == signature) {
                        self.carrier = Some(signature.into());
                    }
                }
                if let Some(text) = part["text"].as_str().filter(|text| !text.is_empty()) {
                    if part["thought"] == true {
                        out.push(Event::Reasoning(text.into()));
                    } else {
                        out.push(Event::Text(text.into()));
                    }
                }
                if let Some(signature) = signature
                    && part["thought"] == true
                {
                    out.push(Event::ReasoningSig(Sig::Gemini(signature.into())));
                }
                if let Some(call) = call {
                    self.call(call, signature, out);
                }
                // A thought's image is a draft, not part of the answer. Reference: CLIProxyAPI 6684f3b5.
                if part["thought"] != true
                    && let Some(data) = part.get("inlineData").or_else(|| part.get("inline_data"))
                    && let (Some(mime), Some(data)) =
                        (data["mimeType"].as_str().or_else(|| data["mime_type"].as_str()), data["data"].as_str())
                {
                    out.push(Event::Image { mime: mime.into(), data: data.into() });
                }
            }
            // Reference: CLIProxyAPI webSearchQueryFromGrounding and webSearchResultsFromGrounding, commit 9717e325.
            if !self.grounded {
                let metadata = &candidate["groundingMetadata"];
                let mut seen = std::collections::BTreeSet::new();
                let results = metadata["groundingChunks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|chunk| {
                        let url = chunk["web"]["uri"].as_str().filter(|url| !url.is_empty())?;
                        if !seen.insert(url) {
                            return None;
                        }
                        Some(WebPage { url: url.into(), title: chunk["web"]["title"].as_str().unwrap_or(url).into() })
                    })
                    .collect::<Vec<_>>();
                if !results.is_empty() {
                    self.grounded = true;
                    out.push(Event::WebSearch(WebSearch {
                        id: new_id("search_"),
                        query: metadata["webSearchQueries"][0].as_str().unwrap_or_default().into(),
                        results,
                    }));
                }
            }
            // The turn is over, so nothing follows to say whose the signature is.
            if (finish_reason(candidate).is_some() || self.pending_end.is_some())
                && let Some(carrier) = self.carrier.take()
            {
                Self::carry(carrier, out);
            }
            if let Some(reason) = finish_reason(candidate) {
                self.finish_tool(out);
                self.pending_end = Some(terminal(reason, self.output));
                if invalid_finish(reason, self.output) {
                    out.push(Event::Error { status: ABNORMAL_FINISH, message: abnormal(candidate, reason) });
                } else {
                    out.push(Event::Finish(finish(reason, self.saw_tool)));
                }
            }
        }
        if let Some(reason) = value["promptFeedback"]["blockReason"].as_str() {
            self.pending_end = Some(End::Completed);
            out.push(Event::Refusal(format!("Gemini blocked the prompt: {reason}")));
            out.push(Event::Finish(Finish::Filter));
        }
        if let Some(usage) = usage(value) {
            out.push(Event::Usage(usage));
        }
    }
}

fn finish(reason: &str, saw_tool: bool) -> Finish {
    if saw_tool {
        return Finish::ToolCalls;
    }
    match reason {
        "MAX_TOKENS" => Finish::Length,
        "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "SPII" | "BLOCKLIST" | "IMAGE_SAFETY"
        | "MALFORMED_RESPONSE" => Finish::Filter,
        _ => Finish::Stop,
    }
}

/// A trailing chunk can carry an empty `finishReason`; it must not replace an earlier one such as SAFETY. The
/// unspecified enum value and Antigravity's CONTINUATION are placeholders too, not the end of the turn. Reference:
/// CLIProxyAPI 24b04548, aa1decff, 7f09ac5e, and IsNonTerminalAntigravityFinishReason in 3ef60518.
fn finish_reason(candidate: &Value) -> Option<&str> {
    candidate["finishReason"].as_str().map(str::trim).filter(|reason| {
        !reason.is_empty()
            && *reason != "0"
            && !reason.eq_ignore_ascii_case("FINISH_REASON_UNSPECIFIED")
            && !reason.eq_ignore_ascii_case("CONTINUATION")
    })
}

/// Gives snake_case `usage_metadata` and `finish_reason` their camelCase names, which the rest of the parser reads.
/// Reference: CLIProxyAPI cc281aab, antigravityUsageField, and 3ef60518.
fn camel_case_fields(value: &mut Value) -> bool {
    let mut changed = false;
    let Some(object) = value.as_object_mut() else { return false };
    if !object.get("usageMetadata").is_some_and(Value::is_object)
        && let Some(Value::Object(usage)) = object.remove("usage_metadata")
    {
        let usage = usage.into_iter().map(|(key, value)| (camel_case(&key), value)).collect();
        object.insert("usageMetadata".into(), Value::Object(usage));
        changed = true;
    }
    for candidate in object.get_mut("candidates").and_then(Value::as_array_mut).into_iter().flatten() {
        let Some(candidate) = candidate.as_object_mut() else { continue };
        if candidate.get("finishReason").is_none_or(Value::is_null)
            && let Some(reason) = candidate.remove("finish_reason")
        {
            candidate.insert("finishReason".into(), reason);
            changed = true;
        }
    }
    changed
}

fn camel_case(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    let mut upper = false;
    for character in key.chars() {
        if character == '_' {
            upper = true;
        } else if upper {
            out.extend(character.to_uppercase());
            upper = false;
        } else {
            out.push(character);
        }
    }
    out
}

/// Turns an in-band error into the error object the parser reads, with an HTTP status as its `code`: a string error
/// becomes its message, a numeric-string code or `status_code` is read, and a gRPC code or status name such as
/// RESOURCE_EXHAUSTED maps to its HTTP status, else 502. A frame with candidates is output, not an error, and an
/// error that is null, false, or blank is none. A streamed array gives up the element that holds the error, and
/// the error's text loses any token it quotes. Reference: CLIProxyAPI geminiInBandError,
/// normalizeGeminiSSEFrame, and MapGoogleRPCStatusToHTTP, commit 44c9b4e0.
fn in_band_error(value: &mut Value) -> bool {
    let mut changed = false;
    let holds_error = |item: &Value| {
        [&item["error"], &item["response"]["error"]]
            .iter()
            .any(|error| error.as_object().is_some_and(|error| !error.is_empty()) || error.is_string())
    };
    if let Some(found) = value.as_array().and_then(|items| items.iter().find(|item| holds_error(item))).cloned() {
        *value = found;
        changed = true;
    }
    let candidates = |container: &Value| container["candidates"].as_array().is_some_and(|list| !list.is_empty());
    let output = candidates(value) || candidates(&value["response"]);
    for nested in [false, true] {
        let container = if nested { value.get_mut("response") } else { Some(&mut *value) };
        let Some(container) = container.and_then(Value::as_object_mut) else { continue };
        let Some(error) = container.get("error") else { continue };
        let ours = error["status"] == ZERO_OUTPUT;
        let blank = match error {
            Value::Object(_) => false,
            Value::String(text) => text.trim().is_empty(),
            _ => true,
        };
        if !ours && (blank || output) {
            container.remove("error");
            changed = true;
            continue;
        }
        if ours {
            continue;
        }
        let error = container.get_mut("error").expect("checked error");
        let before = error.clone();
        if let Value::String(text) = error {
            *error = json!({"message": text.trim()});
        }
        let status = in_band_status(error);
        error["code"] = status.into();
        crate::error::redact_value(error);
        changed |= *error != before;
    }
    changed
}

fn in_band_status(error: &Value) -> u16 {
    let integer = |value: &Value| {
        match value {
            Value::Number(number) => number.as_u64(),
            Value::String(text) => {
                let text = text.trim();
                (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
                    .then(|| text.parse().ok())
                    .flatten()
            }
            _ => None,
        }
        .filter(|code| *code > 0)
    };
    let http = |code: &u64| (400..=599).contains(code);
    let status_code = integer(&error["status_code"]);
    let code = match integer(&error["code"]) {
        None => status_code,
        Some(code) if !http(&code) => status_code.filter(http).or(Some(code)),
        code => code,
    };
    if let Some(code) = code.filter(http) {
        return code as u16;
    }
    let by_code = match code {
        Some(1) => Some(499),
        Some(3 | 9 | 11) => Some(400),
        Some(4) => Some(504),
        Some(5) => Some(404),
        Some(6 | 10) => Some(409),
        Some(7) => Some(403),
        Some(8) => Some(429),
        Some(12) => Some(501),
        Some(2 | 13 | 15) => Some(500),
        Some(14) => Some(503),
        Some(16) => Some(401),
        _ => None,
    };
    by_code.unwrap_or_else(|| {
        match error["status"].as_str().map(|status| status.trim().to_ascii_uppercase()).as_deref() {
            Some("CANCELLED") => 499,
            Some("INVALID_ARGUMENT" | "FAILED_PRECONDITION" | "OUT_OF_RANGE") => 400,
            Some("UNAUTHENTICATED") => 401,
            Some("PERMISSION_DENIED") => 403,
            Some("NOT_FOUND") => 404,
            Some("ALREADY_EXISTS" | "ABORTED") => 409,
            Some("RESOURCE_EXHAUSTED") => 429,
            Some("UNKNOWN" | "INTERNAL" | "DATA_LOSS") => 500,
            Some("UNIMPLEMENTED") => 501,
            Some("UNAVAILABLE") => 503,
            Some("DEADLINE_EXCEEDED") => 504,
            _ => 502,
        }
    })
}

fn terminal(reason: &str, output: bool) -> End {
    if invalid_finish(reason, output) {
        return End::Failed;
    }
    match reason {
        "MAX_TOKENS" => End::Incomplete,
        "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "SPII" | "BLOCKLIST" | "IMAGE_SAFETY"
        | "MALFORMED_RESPONSE" => End::Incomplete,
        _ => End::Completed,
    }
}

/// A turn that ended abnormally before any output has nothing to keep, so another account can take it. After output,
/// it ends like any other turn. Other finish reasons are stops, not retryable failures that could spend another
/// account's quota. Reference: CLIProxyAPI cf07c78a, IsGeminiZeroOutputAbnormalFinishReason.
fn invalid_finish(reason: &str, output: bool) -> bool {
    !output
        && ["MALFORMED_FUNCTION_CALL", "UNEXPECTED_TOOL_CALL", "MALFORMED_RESPONSE"]
            .iter()
            .any(|abnormal| reason.eq_ignore_ascii_case(abnormal))
}

/// Adds the zero-output error to a complete body that ended abnormally with no output, as `normalize` does for a
/// frame, so that classification reads the marker from the body the failure carries.
pub fn mark_zero_output(value: &mut Value) {
    let body = if value["response"].is_object() { &mut value["response"] } else { value };
    if !body["error"].is_object()
        && let Some(message) = invalid_candidate(body, frame_has_output(body))
    {
        let error = zero_output(ABNORMAL_FINISH, message)["error"].take();
        body["error"] = error;
    }
}

/// Reference: CLIProxyAPI v8.0.46 ConvertGeminiResponseToClaude and
/// ConvertGeminiResponseToOpenAI (commit 9717e325ba6ab2c7483ea93ccb5f2047eb2e7dd5).
pub fn full_to_events(value: &Value) -> Vec<Event> {
    let mut parser = Parser::default();
    let mut event = SseEvent { event: None, data: value.to_string() };
    let mut out = Vec::new();
    if parser.normalize(&mut event).is_ok() {
        parser.feed(&event, &mut out);
    }
    out
}

/// A whole turn as a Gemini client reads it. A signature-only reasoning block goes back on the part after it, where
/// Gemini sent it, so the client can return it on that part.
pub fn render_full(turn: &Aggregate, model: &str) -> Value {
    let mut parts = Vec::new();
    let mut signature = None::<String>;
    let mut searches = Vec::new();
    for part in &turn.parts {
        let mut value = match part {
            Part::Reasoning { text, sig } => {
                let own = match sig {
                    Some(Sig::Gemini(signature)) => Some(signature.clone()),
                    _ => None,
                };
                if text.is_empty() {
                    signature = own.or(signature);
                    continue;
                }
                let mut value = json!({"text":text,"thought":true});
                if let Some(own) = own {
                    value["thoughtSignature"] = own.into();
                }
                parts.push(value);
                continue;
            }
            Part::Text(text) | Part::Refusal(text) => json!({"text":text}),
            Part::ToolCall { id, name, args } => json!({"functionCall":{"id":id,"name":name,"args":parse_args(args)}}),
            Part::Image(Image::Base64 { mime, data }) => json!({"inlineData":{"mimeType":mime,"data":data}}),
            Part::WebSearch(search) => {
                searches.push(search);
                continue;
            }
            _ => continue,
        };
        if let Some(signature) = signature.take() {
            value["thoughtSignature"] = signature.into();
        }
        parts.push(value);
    }
    if let Some(signature) = signature {
        parts.push(json!({"text":"","thoughtSignature":signature}));
    }
    let finish = match turn.finish_reason() {
        Finish::Length | Finish::ContextExceeded => "MAX_TOKENS",
        Finish::Filter => "SAFETY",
        Finish::Stop | Finish::ToolCalls | Finish::Pause => "STOP",
    };
    let mut candidate = json!({"content":{"role":"model","parts":parts},"finishReason":finish,"index":0});
    if !searches.is_empty() {
        candidate["groundingMetadata"] = json!({
            "webSearchQueries": searches.iter().map(|search| &search.query).collect::<Vec<_>>(),
            "groundingChunks": searches.iter().flat_map(|search| &search.results)
                .map(|page| json!({"web":{"uri":page.url,"title":page.title}})).collect::<Vec<_>>(),
        });
    }
    let usage = &turn.usage;
    json!({"candidates":[candidate],"modelVersion":model,"usageMetadata":{
        "promptTokenCount":usage.prompt_total(),
        "candidatesTokenCount":usage.output.saturating_sub(usage.reasoning),
        "thoughtsTokenCount":usage.reasoning,
        "cachedContentTokenCount":usage.cache_read,
        "totalTokenCount":usage.prompt_total() + usage.output,
    }})
}

/// Gemini clients are served natively, so their streams reach them as the upstream sent them. A rendered stream is
/// the whole turn in one chunk.
pub struct Renderer {
    model: String,
    turn: Aggregate,
}

impl Renderer {
    pub fn new(model: &str) -> Self {
        Self { model: model.into(), turn: Aggregate::default() }
    }
}

impl StreamRenderer for Renderer {
    fn push(&mut self, event: &Event, out: &mut Vec<Frame>) {
        if let Event::Error { status, message } = event {
            out.push(Frame::data(super::error_body(crate::ir::Format::Gemini, *status, message).to_string()));
        } else {
            self.turn.push(event);
        }
    }

    fn finish(&mut self, out: &mut Vec<Frame>) {
        out.push(Frame::data(render_full(&self.turn, &self.model).to_string()));
    }
}

/// Reference: CLIProxyAPI bd5ec531, parseGeminiFamilyUsageDetail. Tokens read from tool results count as input.
pub fn usage(value: &Value) -> Option<Usage> {
    let metadata = &value["usageMetadata"];
    let prompt = metadata["promptTokenCount"]
        .as_u64()?
        .saturating_add(metadata["toolUsePromptTokenCount"].as_u64().unwrap_or(0));
    let cached = metadata["cachedContentTokenCount"].as_u64().unwrap_or(0);
    let reasoning = metadata["thoughtsTokenCount"].as_u64().unwrap_or(0);
    let output = metadata["candidatesTokenCount"].as_u64().unwrap_or_else(|| {
        metadata["totalTokenCount"].as_u64().unwrap_or(prompt).saturating_sub(prompt).saturating_sub(reasoning)
    });
    Some(Usage {
        input: prompt.saturating_sub(cached),
        output: output.saturating_add(reasoning),
        cache_read: cached,
        reasoning,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_visibility_does_not_reenable_thinking_on_an_unsupported_model() {
        let model = "gemini-no-thinking-summary-check";
        crate::models::learn(&[json!({"id":model,"thinking":false})]);
        let request = json!({"input":"question","reasoning":{"effort":"high","summary":"auto"}});
        let (wire, _) =
            crate::formats::translate(crate::ir::Format::Responses, Upstream::Gemini, &request, model, None).unwrap();
        assert!(wire["generationConfig"].get("thinkingConfig").is_none());
    }
}
