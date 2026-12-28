//! Claude Code's identity on a third-party subscription request: its billing block and system prompt, the caller's
//! instructions moved into the conversation, the date reminder, and its metadata.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::family::legacy;
use crate::auth::Credentials;

const CC_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const CC_FINGERPRINT_SALT: &str = "59cf53e54c78";

/// Claude Code's billing system block. The signature is added when the request is finalized.
pub fn billing_header(first_user_text: &str, version: &str, entrypoint: &str) -> String {
    format!(
        "x-anthropic-billing-header: cc_version={version}.{}; cc_entrypoint={entrypoint};",
        cc_fingerprint(first_user_text, version)
    )
}

/// JavaScript-compatible 3-char build fingerprint Claude Code puts in its billing header.
fn cc_fingerprint(message: &str, version: &str) -> String {
    let mut sampled = [b'0' as u16; 3];
    for (i, unit) in message.encode_utf16().take(21).enumerate() {
        match i {
            4 => sampled[0] = unit,
            7 => sampled[1] = unit,
            20 => sampled[2] = unit,
            _ => {}
        }
    }
    let input = format!("{CC_FINGERPRINT_SALT}{}{version}", String::from_utf16_lossy(&sampled));
    format!("{:x}", Sha256::digest(input.as_bytes()))[..3].to_string()
}

pub fn first_user_text(body: &Value) -> (Option<usize>, &str) {
    let Some(msgs) = body["messages"].as_array() else { return (None, "") };
    let Some(idx) = msgs.iter().position(|m| m["role"] == "user") else { return (None, "") };
    (Some(idx), message_text(&msgs[idx]))
}

/// A message's first text that is not a reminder.
fn message_text(message: &Value) -> &str {
    match &message["content"] {
        Value::String(s) => s.as_str(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .find(|t| !t.starts_with("<system-reminder>"))
            .unwrap_or_default(),
        _ => "",
    }
}

/// Claude Code's identity line, or the Agent SDK's, which the CLI identity replaces. Reference: CLIProxyAPI
/// isClaudeCodeIdentitySystemText.
pub(super) fn identity(text: &str) -> bool {
    matches!(
        text.trim(),
        CC_IDENTITY
            | "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK."
            | "You are a Claude agent, built on Anthropic's Claude Agent SDK."
    )
}

/// Makes a third-party request look like Claude Code: Claude Code's system prompt on top, the caller's instructions
/// moved into the first user turn, the date reminder, and Claude Code's context management.
pub fn cloak_body(body: &mut Value, session_id: &str, version: &str, dates: &SessionDates) {
    let configured_cache = super::has_claude_cache_control(body);
    let modern = !legacy(body["model"].as_str().unwrap_or_default());
    let original: Vec<Value> = match &body["system"] {
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        Value::Array(blocks) => blocks.clone(),
        _ => vec![],
    };
    let caller: Vec<Value> = original
        .iter()
        .filter_map(|block| {
            let text = block["text"].as_str()?;
            if text.trim().is_empty() || identity(text) || text.starts_with("x-anthropic-billing-header") {
                return None;
            }
            let mut reminder =
                json!({"type": "text", "text": format!("<system-reminder>\n{}\n</system-reminder>", text.trim_end())});
            if !block["cache_control"].is_null() {
                reminder["cache_control"] = block["cache_control"].clone();
            }
            Some(reminder)
        })
        .collect();

    let (first_user, text) = first_user_text(body);
    let billing = billing_header(text, version, "cli");
    body["system"] = json!([
        { "type": "text", "text": billing },
        { "type": "text", "text": CC_IDENTITY }
    ]);
    for block in &original {
        let text = block["text"].as_str().unwrap_or_default();
        let index = if identity(text) {
            Some(1)
        } else if text.starts_with("x-anthropic-billing-header") {
            Some(0)
        } else {
            None
        };
        if let Some(index) = index
            && !block["cache_control"].is_null()
        {
            body["system"][index]["cache_control"] = block["cache_control"].clone();
        }
    }
    // An extra 5m breakpoint could exceed Anthropic's four-breakpoint limit or
    // precede the caller's 1h breakpoint. Respect explicit and automatic caching.
    if !configured_cache {
        body["system"][1]["cache_control"] = json!({"type": "ephemeral"});
    }

    if let Some(idx) = first_user.filter(|_| !caller.is_empty()) {
        let has_long_cache = caller.iter().any(|b| b["cache_control"]["ttl"] == "1h");
        let short_cache = |block: &Value| !block["cache_control"].is_null() && block["cache_control"]["ttl"] != "1h";
        let earlier_short_cache = body["system"].as_array().unwrap().iter().any(short_cache)
            || body["messages"].as_array().unwrap()[..idx]
                .iter()
                .any(|message| message["content"].as_array().into_iter().flatten().any(short_cache));
        let content = &mut body["messages"][idx]["content"];
        let mut blocks = match content.take() {
            Value::String(s) => vec![json!({ "type": "text", "text": s })],
            Value::Array(a) => a,
            _ => vec![],
        };
        let at = blocks.iter().take_while(|b| b["type"] == "tool_result").count();
        let ttl_conflict = has_long_cache && (earlier_short_cache || blocks[..at].iter().any(short_cache));
        if ttl_conflict {
            // Keep the original system-cache order before any earlier assistant
            // or leading tool-result block with a shorter cache lifetime.
            body["system"] = cloaked_system_in_original_order(&original, &body["system"], caller);
            body["messages"][idx]["content"] = Value::Array(blocks);
        } else if !modern {
            blocks.splice(at..at, caller);
            body["messages"][idx]["content"] = Value::Array(blocks);
        } else {
            body["messages"][idx]["content"] = Value::Array(blocks);
            let messages = body["messages"].as_array_mut().expect("messages array");
            let insert_at = idx + messages[idx..].iter().take_while(|m| m["role"] == "user").count();
            let inserted = caller
                .into_iter()
                .map(|mut block| {
                    let text = block["text"].as_str().unwrap_or_default();
                    block["text"] = text
                        .strip_prefix("<system-reminder>\n")
                        .and_then(|s| s.strip_suffix("\n</system-reminder>"))
                        .unwrap_or(text)
                        .to_string()
                        .into();
                    json!({"role":"system","content":[block]})
                })
                .collect::<Vec<_>>();
            if messages.get(insert_at..insert_at + inserted.len()) != Some(inserted.as_slice()) {
                messages.splice(insert_at..insert_at, inserted);
            }
        }
    } else if first_user.is_none() {
        body["system"] = cloaked_system_in_original_order(&original, &body["system"], caller);
    }

    let caller = caller_date(body);
    add_current_date(body, &dates.pin(session_id, caller));
    // Claude Code sends this with thinking on. `keep: all` keeps every thinking block, so nothing changes upstream.
    // Anthropic rejects it when thinking is off.
    if body.get("context_management").is_none()
        && matches!(body["thinking"]["type"].as_str(), Some("enabled" | "adaptive"))
    {
        body["context_management"] = json!({"edits":[{"type":"clear_thinking_20251015","keep":"all"}]});
    }
}

/// Puts the body's top-level keys in the order Claude Code writes them. Keys it does not send keep their order ahead
/// of `diagnostics` and `stream`. Reference: CLIProxyAPI 18107b36, OrderClaudeTopLevelKeysBytes.
pub fn order_keys(body: &mut Value) {
    const FIRST: [&str; 9] = [
        "model",
        "messages",
        "system",
        "tools",
        "metadata",
        "max_tokens",
        "thinking",
        "context_management",
        "output_config",
    ];
    let Some(object) = body.as_object_mut() else { return };
    let mut members: Vec<_> = std::mem::take(object).into_iter().collect();
    members.sort_by_key(|(key, _)| match key.as_str() {
        "diagnostics" => FIRST.len() + 1,
        "stream" => FIRST.len() + 2,
        key => FIRST.iter().position(|first| *first == key).unwrap_or(FIRST.len()),
    });
    object.extend(members);
}

/// Names the account's own device and account in `metadata.user_id`, as its own Claude Code would. A caller's value,
/// even Claude Code's own, names the caller's login, and sent to every account it would tie them all to one device.
/// Only the native session survives. Reference: CLIProxyAPI 1fb379b7, rebuildClaudeMetadataUserID.
pub fn identify(body: &mut Value, credentials: &Credentials, session_id: &str, native: bool) {
    let existing = match &body["metadata"]["user_id"] {
        Value::Object(_) => Some(body["metadata"]["user_id"].clone()),
        Value::String(s) => serde_json::from_str::<Value>(s).ok(),
        _ => None,
    };
    // Only Claude Code itself keeps the session it names. Any other caller's session is already folded into
    // `session_id`, which is scoped to this account.
    let session = existing
        .as_ref()
        .filter(|_| native)
        .and_then(|v| v["session_id"].as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(session_id)
        .to_string();
    let mut user_id = serde_json::Map::new();
    user_id.insert("device_id".into(), credentials.device_id.as_deref().unwrap_or_default().into());
    user_id.insert("account_uuid".into(), credentials.account_id.as_deref().unwrap_or_default().into());
    user_id.insert("session_id".into(), session.into());
    if !body["metadata"].is_object() {
        body["metadata"] = json!({});
    }
    body["metadata"]["user_id"] = Value::Object(user_id).to_string().into();
}

/// The session ID a translated request presents to one account: a UUIDv4, as Claude Code sends, derived from the
/// client's session and the account. A conversation that fails over to another account appears there as a different
/// session, so the two accounts are not tied together. Reference: CLIProxyAPI 901b3aa6
/// ClaudeAgentSessionUUIDForRequestWithCredential.
pub fn account_session(session: &str, credentials: &Credentials) -> String {
    let scope = match (credentials.account_id.as_deref(), credentials.device_id.as_deref()) {
        (Some(account), _) if !account.is_empty() => format!("account:{account}"),
        (_, Some(device)) if !device.is_empty() => format!("device:{device}"),
        _ => String::new(),
    };
    derived_uuid(&format!("proxi\0claude\0agent-conversation\0cred\0{scope}\0{session}"))
}

/// The ID of the prompt a request works on, shared by every step of its tool loop, as Claude Code's is. It is derived
/// from the session the account sees, the prompt's place in the conversation, and its text, so nothing is stored and
/// two accounts never send the same one. `None` when the request holds no prompt, as a Threads continuation with only
/// tool results. Reference: CLIProxyAPI IsClaudeNewPromptTurn and de9cd278, deriveClaudeDeterministicPromptID, which
/// derives it from the first message because it also signs the ID into the billing block, ahead of the cached prefix.
/// proxi sends only the header, so a new prompt can have a new ID without touching the prompt cache.
pub fn prompt_id(body: &Value, session: &str, credentials: &Credentials) -> Option<String> {
    let result = |block: &Value| block["type"] == "tool_result";
    let prompts = body["messages"].as_array()?.iter().filter(|message| {
        message["role"] == "user" && !message["content"].as_array().is_some_and(|blocks| blocks.iter().any(result))
    });
    let (index, prompt) = prompts.enumerate().last()?;
    let text = message_text(prompt);
    // The session alone would do for a cloaked request, whose session is already scoped to the account.
    let session = account_session(session, credentials);
    Some(derived_uuid(&format!("proxi\0claude\0prompt\0{session}\0{index}\0{text}")))
}

fn derived_uuid(seed: &str) -> String {
    let digest = Sha256::digest(seed);
    let mut bytes: [u8; 16] = digest[..16].try_into().expect("a SHA-256 digest has 32 bytes");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

/// The date each session started, so its first message, and with it the prompt cache, stays the same across
/// midnight. Reference: CLIProxyAPI 6d57ac90.
#[derive(Default)]
pub struct SessionDates(std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>);

impl SessionDates {
    /// The date pinned for a session. A new session takes the date the caller's own reminder states, or today.
    /// Reference: CLIProxyAPI resolveClaudeSessionPinnedDate.
    fn pin(&self, session: &str, caller: Option<String>) -> String {
        let mut dates = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = std::time::Instant::now();
        if dates.len() >= 4096 {
            dates.retain(|_, (_, used)| now.duration_since(*used) < std::time::Duration::from_secs(24 * 3600));
            // Requests without a session each have a new ID. Forgetting the dates costs at most one cache miss.
            if dates.len() >= 4096 {
                dates.clear();
            }
        }
        if let Some(entry) = dates.get_mut(session) {
            entry.1 = now;
            return entry.0.clone();
        }
        let date = caller.unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string());
        dates.insert(session.to_string(), (date.clone(), now));
        date
    }
}

const DATE_REMINDER: &str = "<system-reminder>\nAs you answer the user's questions, you can use the following context:\n# currentDate\nToday's date is ";

/// The date in the caller's own reminder at the start of the first user message, as `YYYY-MM-DD`.
fn caller_date(body: &Value) -> Option<String> {
    let message = body["messages"].as_array()?.iter().find(|message| message["role"] == "user")?;
    let texts = match &message["content"] {
        Value::String(text) => vec![text.as_str()],
        Value::Array(blocks) => blocks.iter().filter_map(|block| block["text"].as_str()).collect(),
        _ => Vec::new(),
    };
    let date = texts.into_iter().find_map(|text| text.strip_prefix(DATE_REMINDER))?.get(..10)?;
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok().map(|_| date.to_string())
}

/// Claude Code's date reminder leads the first user message, after any tool results, which Anthropic requires
/// first. A reminder already there is replaced. Reference: CLIProxyAPI injectClaudeCodeCurrentDate.
fn add_current_date(body: &mut Value, date: &str) {
    let Some(message) =
        body["messages"].as_array_mut().and_then(|messages| messages.iter_mut().find(|m| m["role"] == "user"))
    else {
        return;
    };
    let mut blocks = match message["content"].take() {
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        Value::Array(blocks) => blocks,
        other => {
            message["content"] = other;
            return;
        }
    };
    // An existing reminder is cut out. Text after it in the same block is the user's and stays.
    blocks.retain_mut(|block| {
        let Some(text) =
            block["text"].as_str().filter(|text| block["type"] == "text" && text.starts_with(DATE_REMINDER))
        else {
            return true;
        };
        const END: &str = "</system-reminder>";
        let rest = text.find(END).map_or("", |end| text[end + END.len()..].trim_start()).to_string();
        block["text"] = rest.clone().into();
        !rest.is_empty()
    });
    let at = blocks.iter().take_while(|block| block["type"] == "tool_result").count();
    let text = format!(
        "{DATE_REMINDER}{date}.\n\n      IMPORTANT: this context may or may not be relevant to your tasks. You should not \
         respond to this context unless it is highly relevant to your task.\n</system-reminder>\n\n"
    );
    blocks.insert(at, json!({"type": "text", "text": text}));
    message["content"] = blocks.into();
}

fn cloaked_system_in_original_order(original: &[Value], identity: &Value, caller: Vec<Value>) -> Value {
    let mut system = Vec::new();
    for index in 0..2 {
        let present = original.iter().any(|block| {
            let text = block["text"].as_str().unwrap_or_default();
            if index == 0 { text.starts_with("x-anthropic-billing-header") } else { self::identity(text) }
        });
        if !present {
            system.push(identity[index].clone());
        }
    }
    let mut reminders = caller.into_iter();
    for block in original {
        let text = block["text"].as_str().unwrap_or_default();
        if self::identity(text) {
            system.push(identity[1].clone());
        } else if text.starts_with("x-anthropic-billing-header") {
            system.push(identity[0].clone());
        } else if !text.trim().is_empty()
            && let Some(reminder) = reminders.next()
        {
            system.push(reminder);
        }
    }
    Value::Array(system)
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;

    // Claude Code 2.1.321 sent cc_version=2.1.321.20d for the prompt "say ok". Reference: CLIProxyAPI b4e7dbd2.
    #[test]
    fn the_fingerprint_matches_a_claude_code_2_1_321_capture() {
        assert_eq!(cc_fingerprint("say ok", "2.1.321"), "20d");
    }
}
