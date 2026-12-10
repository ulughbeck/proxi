//! Prompt hashes, bounded content capture, and secret masking.

use serde_json::{Value, json};

const CONTENT_LIMIT: usize = 64 * 1024;

/// Fields that make up the prompt prefix, in the order caches see them.
const PREFIX_FIELDS: [&str; 7] =
    ["tools", "system", "instructions", "messages", "input", "systemInstruction", "contents"];
/// Fields that change caching or reasoning without being part of the prompt text.
const SETTING_FIELDS: [&str; 10] = [
    "cache_control",
    "prompt_cache_key",
    "prompt_cache_retention",
    "prompt_cache_options",
    "reasoning",
    "reasoning_effort",
    "thinking",
    "output_config",
    "generationConfig",
    "toolConfig",
];

/// Hash and size of each prompt field, and the prefix segments: one per whole field, or one per conversation item.
pub(super) fn digest(body: &Value) -> (serde_json::Map<String, Value>, Vec<(String, u64)>) {
    let body = if body["request"]["contents"].is_array() { &body["request"] } else { body };
    let mut fields = serde_json::Map::new();
    let mut segments = Vec::new();
    for name in PREFIX_FIELDS.iter().chain(&SETTING_FIELDS) {
        let Some(value) = body.get(*name) else { continue };
        let prefix = PREFIX_FIELDS.contains(name);
        let summary = match value.as_array().filter(|_| matches!(*name, "messages" | "input" | "contents")) {
            Some(items) => {
                let mut joined = Vec::with_capacity(items.len() * 8);
                let mut bytes = 0;
                for (index, item) in items.iter().enumerate() {
                    let (hash, size) = hash(item);
                    segments.push((format!("{name}[{index}]"), hash));
                    joined.extend_from_slice(&hash.to_le_bytes());
                    bytes += size;
                }
                json!({"hash": format!("{:016x}", twox_hash::XxHash64::oneshot(0, &joined)), "bytes": bytes, "items": items.len()})
            }
            None => {
                let (hash, bytes) = hash(value);
                if prefix {
                    segments.push(((*name).into(), hash));
                }
                let mut summary = json!({"hash": format!("{hash:016x}"), "bytes": bytes});
                if let Some(items) = value.as_array() {
                    summary["items"] = items.len().into();
                }
                summary
            }
        };
        fields.insert((*name).into(), summary);
    }
    (fields, segments)
}

fn hash(value: &Value) -> (u64, usize) {
    use std::hash::Hasher;
    struct HashWriter {
        hasher: twox_hash::XxHash64,
        bytes: usize,
    }
    impl std::io::Write for HashWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.hasher.write(buf);
            self.bytes = self.bytes.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = HashWriter { hasher: twox_hash::XxHash64::with_seed(0), bytes: 0 };
    if serde_json::to_writer(&mut writer, value).is_err() {
        return (twox_hash::XxHash64::oneshot(0, &[]), 0);
    }
    (writer.hasher.finish(), writer.bytes)
}

pub(super) fn captured(value: &Value) -> Value {
    let bytes = crate::history::json_byte_len(value);
    if bytes > CONTENT_LIMIT {
        return json!({"omitted": true, "bytes": bytes});
    }
    let mut value = value.clone();
    redact(&mut value);
    value
}

fn redact(value: &mut Value) {
    match value {
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("reasoning.encrypted") && object.contains_key("data")
            {
                object.insert("data".into(), "[redacted]".into());
            }
            for (key, value) in object {
                if matches!(
                    key.to_ascii_lowercase().as_str(),
                    "authorization"
                        | "x-api-key"
                        | "x-goog-api-key"
                        | "api_key"
                        | "access_token"
                        | "refresh_token"
                        | "id_token"
                        | "encrypted_content"
                        | "signature"
                        | "thoughtsignature"
                        | "thought_signature"
                ) {
                    *value = "[redacted]".into();
                } else {
                    redact(value);
                }
            }
        }
        Value::Array(array) => array.iter_mut().for_each(redact),
        Value::String(text) => {
            if let std::borrow::Cow::Owned(masked) = secrets().replace_all(text, "[redacted]") {
                *text = masked;
            }
        }
        _ => {}
    }
}

/// Credentials by their shape, as when a prompt quotes a `.env` file or a tool prints a token: API keys, bearer
/// tokens, JWTs, cloud and Git host tokens, and private keys.
fn secrets() -> &'static regex::Regex {
    static SECRETS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    SECRETS.get_or_init(|| {
        regex::Regex::new(concat!(
            r"\bsk-[A-Za-z0-9_-]{20,}",
            r"|(?i:bearer)\s+[A-Za-z0-9._~+/=-]{20,}",
            r"|\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]+",
            r"|\bgh[pousr]_[A-Za-z0-9]{36,}|\bgithub_pat_[A-Za-z0-9_]{40,}",
            r"|\b(?:AKIA|ASIA)[0-9A-Z]{16}\b|\bAIza[0-9A-Za-z_-]{35}|\bxox[abpr]-[A-Za-z0-9-]{10,}",
            r"|-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
        ))
        .expect("valid secret pattern")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_content_masks_secrets_by_name_and_by_shape() {
        let key = format!("sk-ant-api03-{}", "a".repeat(40));
        let jwt = format!("eyJ{}.eyJ{}.{}", "h".repeat(20), "p".repeat(20), "s".repeat(20));
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIE\n-----END RSA PRIVATE KEY-----";
        let text = format!("ANTHROPIC_API_KEY={key}\nAuthorization: Bearer {jwt}\n{pem}\nkeep this");
        let value = captured(&json!({"input":[{"content":text}],"api_key":"plain",
            "x-goog-api-key":"google-key", "thoughtSignature":"private-thought-state"}));
        let masked = value["input"][0]["content"].as_str().unwrap();
        assert!(!masked.contains(&key) && !masked.contains(&jwt) && !masked.contains("MIIE"), "{masked}");
        assert!(masked.contains("ANTHROPIC_API_KEY=[redacted]") && masked.ends_with("keep this"), "{masked}");
        assert_eq!(value["api_key"], "[redacted]");
        assert_eq!(value["x-goog-api-key"], "[redacted]");
        assert_eq!(value["thoughtSignature"], "[redacted]");
    }

    #[test]
    fn digest_hashes_conversation_items_after_the_fixed_fields() {
        let (fields, segments) =
            digest(&json!({"tools":[1,2],"input":[{"a":1},{"b":2}],"reasoning":{"effort":"high"}}));
        let names = segments.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>();
        assert_eq!(names, ["tools", "input[0]", "input[1]"]);
        assert_eq!(fields["input"]["items"], 2);
        assert_eq!(fields["tools"]["items"], 2);
        assert!(fields["reasoning"]["hash"].is_string());
    }

    #[test]
    fn gemini_envelopes_keep_the_same_prompt_evidence_as_the_public_api() {
        let body = json!({"systemInstruction":{"parts":[{"text":"instructions"}]},
            "contents":[{"role":"user","parts":[{"text":"question"}]}],
            "generationConfig":{"temperature":0.5}});
        let (fields, segments) = digest(&body);
        assert_eq!(digest(&json!({"project":"project-id","request":body})), (fields.clone(), segments.clone()));
        assert_eq!(
            segments.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
            ["systemInstruction", "contents[0]"]
        );
        assert_eq!(fields["contents"]["items"], 1);
        assert!(fields["generationConfig"]["hash"].is_string());
    }
}
