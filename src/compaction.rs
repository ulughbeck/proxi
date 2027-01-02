//! CLIProxyAPI-compatible context capsules. The fixed key is a wire encoding, not a user secret.

use crate::ir::Upstream;
use crate::{Error, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use btls::symm::{Cipher, decrypt_aead, encrypt_aead};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const PREFIX: &str = "cpa-ag-compact-v1:";
const PROMPT: &str = "Please provide a concise and comprehensive summary of the preceding conversation and task progress so far, including user goals, key findings, actions taken, and current status, so that work can continue smoothly.";

/// Whether the Responses input asks the provider to compact the conversation.
pub(crate) fn triggered(body: &Value) -> bool {
    body["input"].as_array().into_iter().flatten().any(|item| item["type"] == "compaction_trigger")
}

fn key() -> [u8; 32] {
    Sha256::digest(b"CLIProxyAPI").into()
}
fn invalid() -> Error {
    Error::InvalidRequest("invalid compaction capsule".into())
}

pub fn seal(summary: &str, model: &str) -> Result<String> {
    let nonce = rand::random::<[u8; 12]>();
    let data =
        serde_json::to_vec(&json!({"summary":summary,"model":model,"created_at":chrono::Utc::now().timestamp()}))?;
    let mut tag = [0u8; 16];
    let ciphertext =
        encrypt_aead(Cipher::aes_256_gcm(), &key(), Some(&nonce), &[], &data, &mut tag).map_err(|_| invalid())?;
    let mut encoded = Vec::with_capacity(12 + ciphertext.len() + 16);
    encoded.extend_from_slice(&nonce);
    encoded.extend_from_slice(&ciphertext);
    encoded.extend_from_slice(&tag);
    Ok(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(encoded)))
}

pub fn unseal(value: &str) -> Result<String> {
    let raw = value.strip_prefix(PREFIX).ok_or_else(invalid)?;
    let data = URL_SAFE_NO_PAD.decode(raw).map_err(|_| invalid())?;
    if data.len() < 28 {
        return Err(invalid());
    }
    let split = data.len() - 16;
    let plaintext =
        decrypt_aead(Cipher::aes_256_gcm(), &key(), Some(&data[..12]), &[], &data[12..split], &data[split..])
            .map_err(|_| invalid())?;
    let value: Value = serde_json::from_slice(&plaintext).map_err(|_| invalid())?;
    value["summary"].as_str().map(String::from).ok_or_else(invalid)
}

/// Turns proxi's capsules into the summaries they hold, for an upstream other than OpenAI's, which can't read
/// OpenAI's own compactions either; those are left out.
pub fn expand(body: &mut Value) -> Result<()> {
    expand_capsules(body, false)
}

/// Turns proxi's capsules into the summaries they hold, for OpenAI's backends, which read their own compactions but
/// not proxi's: a conversation compacted on Claude can move to ChatGPT.
pub fn expand_own(body: &mut Value) -> Result<()> {
    expand_capsules(body, true)
}

/// A compaction only OpenAI can read, as `encrypted_content` that is not one of proxi's capsules.
pub fn sealed(item: &Value) -> Option<&str> {
    let content = item["encrypted_content"].as_str().filter(|content| !content.trim().is_empty())?;
    (item["type"] == "compaction" && !content.trim().starts_with(PREFIX)).then_some(content)
}

fn expand_capsules(body: &mut Value, keep_foreign: bool) -> Result<()> {
    let Some(input) = body["input"].as_array_mut() else { return Ok(()) };
    if !input.iter().any(|item| item["type"] == "compaction") {
        return Ok(());
    }
    let mut expanded = Vec::with_capacity(input.len());
    for item in std::mem::take(input) {
        if item["type"] == "compaction" {
            let capsule = item["encrypted_content"].as_str().unwrap_or_default().trim();
            if !capsule.starts_with(PREFIX) {
                if keep_foreign {
                    expanded.push(item);
                }
                continue;
            }
            expanded.push(json!({"type":"message","role":"developer","content":[{"type":"input_text","text":format!("Context summary from previous turns:\n{}",unseal(capsule)?)}]}));
        } else {
            expanded.push(item);
        }
    }
    *input = expanded;
    Ok(())
}

pub fn summary(mut body: Value) -> Result<Value> {
    expand(&mut body)?;
    let mut input = crate::history::input(&body)?;
    // Reference: CLIProxyAPI 56eaf797. A summary has no running clock or turn budget.
    input.retain(|item| {
        !matches!(
            item["type"].as_str(),
            Some(
                "compaction_trigger"
                    | "configuration_update"
                    | "clock_call"
                    | "clock_call_output"
                    | "reasoning_deadline"
            )
        )
    });
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|tool| tool["type"] != "clock");
    }
    if let Some(reasoning) = body.get_mut("reasoning").and_then(Value::as_object_mut)
        && let Some(settings) = reasoning.get_mut("experimental").and_then(Value::as_object_mut)
        && settings.remove("persistent").is_some()
        && settings.is_empty()
    {
        reasoning.remove("experimental");
    }
    input.push(json!({"type":"message","role":"user","content":[{"type":"input_text","text":PROMPT}]}));
    body["input"] = input.into();
    // A client's `text.format` schema would shape the summary as that JSON instead of prose.
    // Reference: CLIProxyAPI PrepareAntigravityCompactionSummaryPayloadDoc, commit d576416a.
    if let Some(body) = body.as_object_mut() {
        for field in
            ["stream", "tool_choice", "previous_response_id", "parallel_tool_calls", "truncation", "metadata", "text"]
        {
            body.remove(field);
        }
    }
    let has_tools = body["tools"].as_array().is_some_and(|v| !v.is_empty())
        || body["input"].as_array().into_iter().flatten().any(|item| item["type"] == "additional_tools");
    if has_tools {
        body["tool_choice"] = "none".into();
    } else {
        for item in body["input"].as_array_mut().into_iter().flatten() {
            let (role, text) = match item["type"].as_str() {
                Some("function_call" | "custom_tool_call") => (
                    "assistant",
                    format!(
                        "Tool call {}: {}",
                        item["name"].as_str().unwrap_or_default(),
                        item["arguments"].as_str().unwrap_or_default()
                    ),
                ),
                Some("function_call_output" | "custom_tool_call_output") => (
                    "user",
                    format!(
                        "Tool result: {}",
                        item["output"].as_str().map(String::from).unwrap_or_else(|| item["output"].to_string())
                    ),
                ),
                _ => continue,
            };
            *item = json!({"type":"message","role":role,"content":[{"type":"input_text","text":text}]});
        }
    }
    body["stream"] = false.into();
    Ok(body)
}

/// Refuses a summary the upstream did not finish, which the translated answer no longer shows: a Gemini candidate that
/// ended with anything but STOP, even with no reason at all, and a Claude message that ended in a refusal. Reference:
/// CLIProxyAPI validateGeminiRawCompactionSummaryFinishReason, commits 41681e2a and ace29b6a.
pub(crate) fn check_ending(upstream: Upstream, body: &Value) -> Result<()> {
    let error = |message: String| Err(Error::Upstream { status: 502, message, retry_after: None });
    let reason = |value: &Value| value.as_str().unwrap_or_default().trim().to_string();
    match upstream {
        Upstream::Claude if reason(&body["stop_reason"]).eq_ignore_ascii_case("refusal") => {
            error("the model refused to write a compaction summary".into())
        }
        Upstream::Gemini => {
            let candidates = if body["candidates"].is_array() { body } else { &body["response"] };
            let candidate = &candidates["candidates"][0];
            let camel = reason(&candidate["finishReason"]);
            let reason = if camel.is_empty() { reason(&candidate["finish_reason"]) } else { camel };
            if candidate.is_null() {
                error("Gemini returned no compaction summary".into())
            } else if !reason.eq_ignore_ascii_case("STOP") {
                let reason = if reason.is_empty() { "no finish reason" } else { &reason };
                error(format!("Gemini's compaction summary ended with {reason}, not STOP"))
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

pub fn finish(value: Value, model: &str) -> Result<Value> {
    // A summary cut off by the token limit would silently lose the rest of the conversation.
    if let Some(status) = value["status"].as_str().filter(|status| *status != "completed") {
        return Err(Error::Upstream {
            status: 502,
            message: format!("compaction summary is {status}, not complete"),
            retry_after: None,
        });
    }
    let text = value["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "message")
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        return Err(Error::Upstream {
            status: 502,
            message: "compaction returned no text summary".into(),
            retry_after: None,
        });
    }
    let capsule = seal(&text, model)?;
    Ok(
        json!({"id":format!("cmp_{}",uuid::Uuid::new_v4()),"object":"response.compaction","created_at":chrono::Utc::now().timestamp(),
        "output":[{"id":format!("cmp_{}",uuid::Uuid::new_v4()),"type":"compaction","encrypted_content":capsule}],"usage":value["usage"]}),
    )
}

pub fn stream(mut response: Value, model: &str) -> Vec<u8> {
    response["object"] = "response".into();
    response["model"] = model.into();
    response["status"] = "completed".into();
    let items = response["output"].as_array().cloned().unwrap_or_default();
    let mut started = response.clone();
    started["status"] = "in_progress".into();
    started["output"] = json!([]);
    let mut values = Vec::with_capacity(items.len() * 2 + 3);
    values.push(json!({"type":"response.created","response":started}));
    values.push(json!({"type":"response.in_progress","response":started}));
    for (index, item) in items.into_iter().enumerate() {
        values.push(json!({"type":"response.output_item.added","output_index":index,"item":item}));
        values.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
    }
    values.push(json!({"type":"response.completed","response":response}));
    values
        .into_iter()
        .enumerate()
        .map(|(index, mut value)| {
            value["sequence_number"] = index.into();
            crate::sse::frame(value["type"].as_str(), &value.to_string())
        })
        .collect::<String>()
        .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capsules_match_fixed_aes_256_gcm_layout_and_reject_tampering() {
        // Fixed 12-byte nonce + AES-256-GCM(key=SHA256("CLIProxyAPI"), plaintext={"summary":"hello"}) + 16-byte tag.
        let nonce = [0u8; 12];
        let plaintext = br#"{"summary":"hello"}"#;
        let mut tag = [0u8; 16];
        let ciphertext = encrypt_aead(Cipher::aes_256_gcm(), &key(), Some(&nonce), &[], plaintext, &mut tag).unwrap();
        let mut wire = Vec::with_capacity(12 + ciphertext.len() + 16);
        wire.extend_from_slice(&nonce);
        wire.extend_from_slice(&ciphertext);
        wire.extend_from_slice(&tag);
        let capsule = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(&wire));
        // Independently produced vector (Node crypto / Go cipher.NewGCM AES-256-GCM).
        let expected = "cpa-ag-compact-v1:AAAAAAAAAAAAAAAABZritBxr4IzuC75fKKjbBwu3lausOrSQhhEiaKjwagHOq1c";
        assert_eq!(capsule, expected);
        assert_eq!(unseal(expected).unwrap(), "hello");
        // Verify seal/unseal round-trip and tampered tag rejection.
        let sealed = seal("summary text", "gpt-5.4").unwrap();
        assert_eq!(unseal(&sealed).unwrap(), "summary text");
        let mut tampered = URL_SAFE_NO_PAD.decode(sealed.strip_prefix(PREFIX).unwrap()).unwrap();
        *tampered.last_mut().unwrap() ^= 1;
        let bad = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(&tampered));
        assert!(unseal(&bad).is_err());
    }
}
