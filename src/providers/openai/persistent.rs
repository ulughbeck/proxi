//! Responses SDK Persistent mode on Codex OAuth. Reference: CLIProxyAPI 0545bd09, f43c96fd and 56eaf797.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;
use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::providers::{Operation, Restore, header};
use crate::{Error, Result};

const TIME: &str = "%Y-%m-%d %H:%M:%S UTC";
type Key = [u8; 32];

#[derive(Default, Clone)]
pub(super) struct Clock(Arc<Mutex<HashMap<Key, DateTime<Utc>>>>);

fn setting(value: &Value) -> bool {
    value["reasoning"]["experimental"].get("persistent").is_some()
}

fn update(value: &mut Value, compact: bool, active: &mut bool) -> Result<()> {
    if !setting(value) {
        if value["reasoning"]["effort"].as_str().is_some_and(|s| !s.trim().is_empty()) {
            *active = false;
        }
        return Ok(());
    }
    let reasoning = &mut value["reasoning"];
    if !compact {
        if reasoning["experimental"]["persistent"]["deadline"] != "24h" {
            return Err(Error::InvalidRequest("reasoning.experimental.persistent.deadline must be 24h".into()));
        }
        if !reasoning["effort"].is_null() {
            return Err(Error::InvalidRequest("omit reasoning.effort when enabling persistent reasoning".into()));
        }
        reasoning["effort"] = "disabled".into();
        *active = true;
    }
    let fields = reasoning["experimental"].as_object_mut().unwrap();
    fields.remove("persistent");
    if fields.is_empty() {
        reasoning.as_object_mut().unwrap().remove("experimental");
    }
    Ok(())
}

fn strip_clock(value: &mut Value) -> bool {
    let Some(tools) = value.get_mut("tools").and_then(Value::as_array_mut) else { return false };
    let len = tools.len();
    tools.retain(|tool| tool["type"] != "clock");
    len != tools.len()
}

fn final_answer(item: &Value) -> bool {
    item["role"] == "assistant" && item["phase"] != "commentary"
}

fn call_id(items: &[Value]) -> Option<&str> {
    items.iter().find_map(|item| {
        matches!(
            item["type"].as_str(),
            Some("function_call" | "custom_tool_call" | "computer_call" | "shell_call" | "apply_patch_call")
        )
        .then(|| item["call_id"].as_str().filter(|id| !id.is_empty()))
        .flatten()
    })
}

fn single_text(item: &Value) -> Option<&str> {
    let content = &item["content"];
    if let Some(text) = content.as_str() {
        return Some(text);
    }
    let [part] = content.as_array()?.as_slice() else { return None };
    (part["type"] == "input_text").then(|| part["text"].as_str()).flatten()
}

fn reminder(item: &Value) -> bool {
    item["role"] == "developer"
        && single_text(item)
            .and_then(|s| s.strip_prefix("<current_time_reminder>It is "))
            .and_then(|s| s.strip_suffix(".</current_time_reminder>"))
            .is_some_and(|s| NaiveDateTime::parse_from_str(s, TIME).is_ok())
}

fn developer(text: String) -> Value {
    json!({"type":"message","role":"developer","content":[{"type":"input_text","text":text}]})
}

fn template(model: &str) -> Result<Value> {
    crate::models::with(model, |entry| {
        let client = &entry["client"];
        let messages = &client["model_messages"];
        let budget = &messages["persistent_turn_budget"];
        (client["supported_reasoning_levels"].as_array()?.iter().any(|level| level["effort"] == "persistent")
            && !messages["persistent_instructions"].as_str()?.trim().is_empty()
            && !budget["instructions"].as_str()?.trim().is_empty()
            && budget["deadline_template"].as_str()?.contains("{{ deadline }}"))
        .then(|| messages.clone())
    })
    .flatten()
    .ok_or_else(|| Error::InvalidRequest(format!("{model} has no complete Codex Persistent template")))
}

impl Clock {
    fn start(&self, key: Key, now: DateTime<Utc>) -> DateTime<Utc> {
        let mut starts = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(&start) = starts.get(&key)
            && now - start < Duration::hours(48)
        {
            return start;
        }
        if starts.len() >= 4096
            && let Some((&oldest, _)) = starts.iter().min_by_key(|(_, start)| **start)
        {
            starts.remove(&oldest);
        }
        starts.insert(key, now);
        now
    }

    // A session identifies a turn by its user history. Without one, remember the first tool call
    // so an identified caller can replay it without starting a fresh 24 hours.
    fn turn(
        &self,
        headers: &HeaderMap,
        model: &str,
        session: Option<&str>,
        items: &[Value],
        user: usize,
        now: DateTime<Utc>,
    ) -> (DateTime<Utc>, Option<Restore>) {
        let caller = header(headers, "authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .or_else(|| header(headers, "x-api-key"))
            .or_else(|| header(headers, "x-goog-api-key"))
            .unwrap_or_default();
        let scope = Sha256::new().chain_update(caller).chain_update([0]).chain_update(model).chain_update([0]);
        if let Some(session) = session {
            let mut hash = scope.chain_update(b"session").chain_update(session);
            for item in items[..=user].iter().filter(|item| item["role"] == "user") {
                hash.update([0]);
                if let Some(text) = single_text(item) {
                    hash.update(text)
                } else {
                    hash.update(item["content"].to_string())
                }
            }
            return (self.start(hash.finalize().into(), now), None);
        }
        if !caller.is_empty() {
            let key = move |id: &str| -> Key { scope.clone().chain_update(b"call").chain_update(id).finalize().into() };
            if let Some(id) = call_id(&items[user + 1..]) {
                return (self.start(key(id), now), None);
            }
            let clock = self.clone();
            return (
                now,
                Some(Arc::new(move |event| {
                    if let Some(output) = event["response"]["output"].as_array().or_else(|| event["output"].as_array())
                        && let Some(id) = call_id(output)
                    {
                        clock.start(key(id), now);
                    }
                    false
                })),
            );
        }
        (now, None)
    }

    pub(super) fn apply(
        &self,
        body: &mut Value,
        model: &str,
        operation: Operation,
        headers: &HeaderMap,
        session: Option<&str>,
    ) -> Result<Option<Restore>> {
        let compact = operation == Operation::Compact || crate::compaction::triggered(body);
        if !compact
            && !setting(body)
            && !body["input"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item["type"] == "reasoning_deadline" || (item["type"] == "configuration_update" && setting(item))
                })
            })
        {
            return Ok(None);
        }
        let mut active = false;
        update(body, compact, &mut active)?;
        let mut deadline = None;
        if let Some(items) = body["input"].as_array_mut() {
            for item in items.iter_mut() {
                match item["type"].as_str() {
                    Some("configuration_update") => update(item, compact, &mut active)?,
                    Some("reasoning_deadline") => deadline = Some(item["deadline"].clone()),
                    _ if final_answer(item) => deadline = None,
                    _ => {}
                }
            }
            items.retain(|item| {
                !matches!(item["type"].as_str(), Some("clock_call" | "clock_call_output" | "reasoning_deadline"))
            });
        }
        let clock = strip_clock(body);
        let choice = &body["tool_choice"];
        if choice["type"] == "clock"
            || (choice == "required" && body["tools"].as_array().is_some_and(Vec::is_empty))
            || (choice["type"] == "allowed_tools"
                && strip_clock(&mut body["tool_choice"])
                && body["tool_choice"]["tools"].as_array().is_some_and(Vec::is_empty))
        {
            body.as_object_mut().unwrap().remove("tool_choice");
        }
        if !active {
            return Ok(None);
        }
        if !clock {
            return Err(Error::InvalidRequest("persistent reasoning requires a clock tool".into()));
        }
        let messages = template(model)?;
        if body["generate"] == false {
            return Ok(None);
        }
        if !body["previous_response_id"].is_null() {
            return Err(Error::InvalidRequest("persistent reasoning requires full conversation input".into()));
        }
        let budget = &messages["persistent_turn_budget"];
        let deadline_template = budget["deadline_template"].as_str().unwrap();
        let (before, after) = deadline_template.split_once("{{ deadline }}").unwrap();
        let budget_marker = format!("</developer_instructions>\n\n{before}");
        let has =
            |name: &str| body["tools"].as_array().is_some_and(|tools| tools.iter().any(|tool| tool["name"] == name));
        let channel = if has("send_message_to_user_async") {
            "`send_message_to_user_async`"
        } else {
            "the client's progress channel"
        };
        let instructions = messages["persistent_instructions"]
            .as_str()
            .unwrap()
            .replace("{{ approval_request_channel }}", "")
            .replace("{{ async_message_tool }}", channel)
            .replace("`functions.send_message_to_user_async`", channel);
        let instructions = instructions.split("\n\n").filter(|p| has("update_up_next") || !p.contains("update_up_next"))
            .map(|p| if p.starts_with("The system-provided deadline refreshes") {
                "The current turn has a fixed 24-hour deadline, including time spent waiting for tools. Mid-turn instructions keep the same deadline."
            } else {p}).collect::<Vec<_>>().join("\n\n");
        let mut guidance = budget["instructions"].as_str().unwrap().to_owned();
        if !has("clock.curr_time") {
            guidance = guidance.replace("clock.curr_time", "the latest UTC time reminder")
        }
        super::input_items(body);
        let items = body["input"]
            .as_array_mut()
            .ok_or_else(|| Error::InvalidRequest("persistent reasoning requires full conversation input".into()))?;
        items.retain(|item| !reminder(item));
        let prefix = items.iter().take_while(|i| matches!(i["role"].as_str(), Some("system" | "developer"))).count();
        let mut user = None;
        let (mut mode, mut pending, mut supplied, mut new_turn, mut has_time) = (false, false, false, true, false);
        for (index, item) in items.iter().enumerate() {
            has_time = false;
            if final_answer(item) {
                new_turn = true
            }
            if item["role"] == "user" && new_turn {
                user = Some(index);
                supplied = pending;
                pending = false;
                new_turn = false;
            }
            if item["role"] != "developer" {
                continue;
            }
            for text in item["content"]
                .as_str()
                .into_iter()
                .chain(item["content"].as_array().into_iter().flatten().filter_map(|part| part["text"].as_str()))
                .map(str::trim)
            {
                mode |= text.starts_with("<persistent_mode>") && text.ends_with("</persistent_mode>");
                if text.starts_with("<developer_instructions>")
                    && text.contains(&budget_marker)
                    && text.ends_with(after)
                {
                    if new_turn { pending = true } else { supplied = true }
                }
                has_time |= text.starts_with("<current_time_reminder>") && text.ends_with("</current_time_reminder>");
            }
        }
        let now = Utc::now();
        let explicit = deadline
            .map(|v| {
                v.as_str()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .filter(|d| d.offset().local_minus_utc() == 0)
                    .map(|d| d.to_utc())
                    .ok_or_else(|| {
                        Error::InvalidRequest("reasoning_deadline.deadline must be a UTC RFC 3339 timestamp".into())
                    })
            })
            .transpose()?;
        let mut remember: Option<Restore> = None;
        if !supplied && !pending {
            let mut cutoff = explicit.unwrap_or(now + Duration::hours(24));
            if explicit.is_none()
                && operation != Operation::CountTokens
                && let Some(user) = user
            {
                let (start, observer) = self.turn(headers, model, session, items, user, now);
                cutoff = start + Duration::hours(24);
                remember = observer;
            }
            let line = deadline_template.replace("{{ deadline }}", &cutoff.format(TIME).to_string());
            items.insert(
                user.unwrap_or(prefix),
                developer(format!("<developer_instructions>{guidance}</developer_instructions>\n\n{line}")),
            );
        }
        if !mode {
            items.insert(prefix, developer(format!("<persistent_mode>\n{instructions}\n</persistent_mode>")))
        }
        if !has_time {
            items.push(developer(format!("<current_time_reminder>It is {}.</current_time_reminder>", now.format(TIME))))
        }
        Ok(remember)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_replay_recovers_the_start_even_after_the_deadline_and_keeps_callers_separate() {
        let clock = Clock::default();
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "caller-a".parse().unwrap());
        let start = Utc::now();
        let later = start + Duration::hours(25);
        let items = [
            json!({"role":"user","content":"go"}),
            json!({"type":"function_call","call_id":"call"}),
            json!({"role":"user","content":"check this too"}),
        ];
        let (_, remember) = clock.turn(&headers, "model", None, &items[..1], 0, start);
        remember.unwrap()(&mut json!({"response":{"output":[items[1]]}}));
        assert_eq!(clock.turn(&headers, "model", None, &items, 0, later).0, start);
        clock.turn(&headers, "model", Some("session"), &items[..1], 0, start);
        assert_eq!(clock.turn(&headers, "model", Some("session"), &items, 0, later).0, start);
        assert_eq!(clock.turn(&headers, "model", Some("session"), &items, 2, later).0, later);
        headers.insert("x-api-key", "caller-b".parse().unwrap());
        assert_eq!(clock.turn(&headers, "model", None, &items, 0, later).0, later);
        assert_eq!(clock.turn(&headers, "model", Some("session"), &items, 0, later).0, later);
    }
}
