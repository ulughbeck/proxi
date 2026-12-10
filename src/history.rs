//! Bounded, process-local Responses history. Subscription backends use store=false.

use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(3600);
const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 512;

struct Entry {
    scope: String,
    model: String,
    input: Vec<Value>,
    bytes: usize,
    created: Instant,
}

#[derive(Default)]
pub(crate) struct History {
    entries: HashMap<String, Entry>,
    bytes: usize,
}

pub(crate) type Shared = Arc<Mutex<History>>;

pub(crate) fn input(body: &Value) -> Result<Vec<Value>> {
    match &body["input"] {
        Value::Null => Ok(vec![]),
        Value::String(s) => {
            Ok(vec![json!({"type":"message","role":"user","content":[{"type":"input_text","text":s}]})])
        }
        Value::Array(items) => Ok(items.clone()),
        _ => Err(Error::InvalidRequest("input must be a string or array".into())),
    }
}

/// Counts the serialized JSON byte length of `value` without allocating a buffer.
pub(crate) fn json_byte_len<T: serde::Serialize + ?Sized>(value: &T) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).map(|()| counter.0).unwrap_or(MAX_BYTES)
}

impl History {
    pub fn resolve(&mut self, body: &mut Value, scope: &str, model: &str) -> Result<()> {
        let Some(id) = body.get("previous_response_id").filter(|v| !v.is_null()) else { return Ok(()) };
        let id = id
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| Error::InvalidRequest("previous_response_id must be a nonempty string".into()))?;
        let entry = self
            .entries
            .get(id)
            .filter(|e| e.created.elapsed() < TTL && e.scope == scope && e.model == model)
            .ok_or_else(|| {
                Error::InvalidRequest("previous response is unavailable; resend the full conversation input".into())
            })?;
        let mut all = entry.input.clone();
        all.extend(input(body)?);
        body["input"] = all.into();
        body.as_object_mut().expect("validated body").remove("previous_response_id");
        Ok(())
    }

    fn remove(&mut self, id: &str) {
        if let Some(entry) = self.entries.remove(id) {
            self.bytes -= entry.bytes;
        }
    }

    fn insert(&mut self, id: &str, scope: &str, model: &str, conversation: Vec<Value>, bytes: usize) {
        self.remove(id);
        let now = Instant::now();
        let expired = self
            .entries
            .iter()
            .filter(|(_, e)| now.saturating_duration_since(e.created) >= TTL)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in expired {
            self.remove(&id);
        }
        while self.entries.len() >= MAX_ENTRIES || self.bytes.saturating_add(bytes) > MAX_BYTES {
            let Some(id) = self.entries.iter().min_by_key(|(_, e)| e.created).map(|(id, _)| id.clone()) else {
                break;
            };
            self.remove(&id);
        }
        self.bytes += bytes;
        self.entries.insert(
            id.into(),
            Entry { scope: scope.into(), model: model.into(), input: conversation, bytes, created: now },
        );
    }

    #[cfg(test)]
    fn save(&mut self, scope: &str, model: &str, input: &[Value], response: &Value) {
        if let Some((id, conversation, bytes)) = prepare_save(input, response) {
            self.insert(&id, scope, model, conversation, bytes);
        }
    }
}

fn prepare_save(input: &[Value], response: &Value) -> Option<(String, Vec<Value>, usize)> {
    let id = response["id"].as_str().filter(|s| !s.is_empty() && s.len() <= 256)?;
    if response["status"].as_str().is_some_and(|s| s != "completed") {
        return None;
    }
    let mut conversation = input.to_vec();
    conversation.extend(response["output"].as_array().into_iter().flatten().cloned().map(replayable));
    let bytes = json_byte_len(&conversation);
    if bytes > MAX_BYTES / 2 {
        return None;
    }
    Some((id.to_string(), conversation, bytes))
}

/// An output item as it can go back as input, perhaps on another account, which rejects the output-only token
/// count as an unknown field. Reference: CLIProxyAPI 9037d543, responsesWebsocketReplaySanitizedItem.
fn replayable(mut item: Value) -> Value {
    const PASSTHROUGH: &str = "internal_chat_message_metadata_passthrough";
    if let Some(object) = item.as_object_mut()
        && let Some(passthrough) = object.get_mut(PASSTHROUGH).and_then(Value::as_object_mut)
        && passthrough.remove("content_token_count").is_some()
        && passthrough.is_empty()
    {
        object.remove(PASSTHROUGH);
    }
    item
}

#[derive(Clone)]
pub(crate) struct Capture {
    pub history: Shared,
    pub scope: String,
    pub model: String,
    pub input: Arc<Vec<Value>>,
}

impl Capture {
    pub fn save(&self, response: &Value) {
        // Compute conversation copy and serialized byte size outside the global history mutex.
        let Some((id, conversation, bytes)) = prepare_save(&self.input, response) else { return };
        if let Ok(mut history) = self.history.lock() {
            history.insert(&id, &self.scope, &self.model, conversation, bytes);
        }
    }
    pub fn event(&self, data: &str) {
        if let Ok(value) = serde_json::from_str::<Value>(data)
            && value["type"] == "response.completed"
        {
            self.save(&value["response"]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replayed_output_drops_the_output_only_token_count() {
        let mut history = History::default();
        let response = json!({"id":"resp_1","status":"completed","output":[
            {"type":"message","role":"assistant","content":[],
                "internal_chat_message_metadata_passthrough":{"content_token_count":12}},
            {"type":"message","role":"assistant","content":[],
                "internal_chat_message_metadata_passthrough":{"content_token_count":3,"kept":true}}]});
        history.save("scope", "gpt-5.4", &[], &response);
        let mut body = json!({"previous_response_id":"resp_1","input":[]});
        history.resolve(&mut body, "scope", "gpt-5.4").unwrap();
        assert!(body["input"][0].get("internal_chat_message_metadata_passthrough").is_none());
        assert_eq!(body["input"][1]["internal_chat_message_metadata_passthrough"], json!({"kept":true}));
    }
}
