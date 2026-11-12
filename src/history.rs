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

    fn save(&mut self, scope: &str, model: &str, input: &[Value], response: &Value) {
        let Some(id) = response["id"].as_str().filter(|s| !s.is_empty() && s.len() <= 256) else { return };
        if response["status"].as_str().is_some_and(|s| s != "completed") {
            return;
        }
        let mut conversation = input.to_vec();
        conversation.extend(response["output"].as_array().into_iter().flatten().cloned());
        let bytes = serde_json::to_vec(&conversation).map(|v| v.len()).unwrap_or(MAX_BYTES);
        if bytes > MAX_BYTES / 2 {
            return;
        }
        self.remove(id);
        let expired = self
            .entries
            .iter()
            .filter(|(_, e)| e.created.elapsed() >= TTL)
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
            Entry { scope: scope.into(), model: model.into(), input: conversation, bytes, created: Instant::now() },
        );
    }
}

#[derive(Clone)]
pub(crate) struct Capture {
    pub history: Shared,
    pub scope: String,
    pub model: String,
    pub input: Vec<Value>,
}

impl Capture {
    pub fn save(&self, response: &Value) {
        if let Ok(mut history) = self.history.lock() {
            history.save(&self.scope, &self.model, &self.input, response);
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
