//! The `anthropic-beta` header: the list Claude Code would send for a subscription request, and the betas a
//! translated request needs on an API key.

use std::collections::HashSet;

use axum::http::HeaderMap;
use serde_json::Value;

use super::family::{self, legacy};
use crate::providers::header;

const CLAUDE_CODE: &str = "claude-code-20250219";
const OAUTH: &str = "oauth-2025-04-20";
const EXTENDED_CACHE_TTL: &str = "extended-cache-ttl-2025-04-11";
const BINDING: &str = "thinking-binding-controls-2026-08-01";
const MESSAGE_THREADS: &str = "message-threads-2026-08-12";

/// Betas proxi decides itself, the ones Claude Code's own list is made of. A caller's other betas belong to
/// features newer than the Claude Code version proxi presents as, and pass through. Reference: CLIProxyAPI
/// claudeManagedBetaSet.
const MANAGED: &[&str] = &[
    CLAUDE_CODE,
    OAUTH,
    "token-counting-2024-11-01",
    "context-1m-2025-08-07",
    "interleaved-thinking-2025-05-14",
    "redact-thinking-2026-02-12",
    "context-management-2025-06-27",
    "prompt-caching-scope-2026-01-05",
    "mid-conversation-system-2026-04-07",
    "per-turn-control-2026-07-01",
    "timing-2026-09-09",
    "mid-conversation-tool-changes-2026-07-01",
    "inline-tools-2026-09-15",
    "advisor-tool-2026-03-01",
    "advanced-tool-use-2025-11-20",
    "tool-provenance-2026-10-26",
    "mid-conversation-system-clear-at-2026-08-21",
    "dangerous-tool-use-2026-09-03",
    "effort-2025-11-24",
    "server-side-fallback-2026-06-01",
    "fallback-credit-2026-06-01",
    "structured-outputs-2025-12-15",
    BINDING,
    "thinking-display-updates-2026-08-18",
    "thinking-resumption-2026-07-17",
    "fast-mode-2026-02-01",
    "afk-mode-2026-01-31",
    EXTENDED_CACHE_TTL,
    "prompt-caching-evict-2026-05-12",
    "cache-diagnosis-2026-04-07",
    "thinking-token-count-2026-05-13",
    MESSAGE_THREADS,
];

/// The `anthropic-beta` list for a subscription request. Claude Code's own requests keep their list, plus the
/// OAuth beta and long cache TTL that a Claude Code signed in to the account would send. Any other request gets
/// the list Claude Code would send for its body, in Claude Code's order: a caller's managed betas only switch on
/// the ones Claude Code sends when asked, since appending them would make a list Claude Code never sends.
/// Reference: CLIProxyAPI claudeCodeCLIBetas and applyClaudeHeadersWithNativeProfile.
pub fn betas(body: &mut Value, headers: &HeaderMap, native: bool, count: bool) -> String {
    let requested = requested(body, headers);
    let asked = |name: &str| requested.iter().any(|beta| beta == name);
    let helper = probe_or_helper(body);
    let long_cache = long_cache_ttl(body);
    let subagent = header(headers, "x-claude-code-agent-id").is_some()
        || header(headers, "x-claude-code-parent-agent-id").is_some()
        || subagent(body);
    // A subagent that asks for the long cache TTL keeps it.
    let subagent_long_cache = long_cache || asked(EXTENDED_CACHE_TTL);
    // Claude Code's Haiku helpers send a short list of their own, without its main beta or the long cache TTL.
    let mut short_helper = false;
    // Anthropic requires every turn of a Thread to share one beta list, and a continuation carries no system prompt
    // or tools to derive it from. So Claude Code's own Thread turns, the creating one included, keep the caller's list,
    // with the betas a signed-in Claude Code adds and the advisor beta when the body has an advisor tool. A
    // continuation without tools lacks the advisor beta unless the caller's header names it: proxi keeps no per-thread
    // list, and accepts that. A cloaked request gets the list Claude Code would send for its body.
    // Reference: CLIProxyAPI claude_executor_request.go preserveThreadCapabilities (keyed on the `thread` object).
    let preserved = native && !count && body["thread"].is_object() && !requested.is_empty();
    let mut betas = if native && !requested.is_empty() {
        short_helper = !preserved && !count && !asked(CLAUDE_CODE);
        let mut betas = requested.clone();
        if !asked(OAUTH) {
            let at = usize::from(betas.first().is_some_and(|beta| beta == CLAUDE_CODE));
            betas.insert(at, OAUTH.into());
        }
        if preserved || (!count && !short_helper && !helper && (!subagent || subagent_long_cache)) {
            betas.push(EXTENDED_CACHE_TTL.into());
        }
        // The advisor tool is rejected without its beta, whatever list the caller sent. Reference: CLIProxyAPI
        // applyClaudeHeadersWithNativeProfile advisorNeeded.
        let advisor = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t["type"].as_str().is_some_and(|kind| kind.starts_with("advisor_")));
        if advisor {
            betas.push("advisor-tool-2026-03-01".into());
        }
        betas
    } else if count {
        let count = ["interleaved-thinking-2025-05-14", "context-management-2025-06-27", "token-counting-2024-11-01"];
        [CLAUDE_CODE, OAUTH].into_iter().chain(count).map(String::from).collect()
    } else {
        let mut betas = claude_code_betas(body, &asked, helper, long_cache, subagent);
        // Without a one-hour breakpoint left in the body, as when the caller kept five minutes, the long TTL beta
        // has nothing to do. Reference: CLIProxyAPI bb282dba.
        if !long_cache {
            betas.retain(|beta| beta != EXTENDED_CACHE_TTL);
        }
        betas.extend(requested.iter().filter(|beta| !MANAGED.contains(&beta.as_str())).cloned());
        betas
    };
    // Claude Code's rules for the body hold whoever built the list.
    let model = body["model"].as_str().unwrap_or_default();
    let thinking = body["thinking"]["type"].as_str().unwrap_or_default();
    let mut remove = |name: &str| betas.retain(|beta| beta != name);
    if !preserved {
        if !supports_effort(body, helper) {
            remove("effort-2025-11-24");
        }
        if helper && !short_helper {
            remove("server-side-fallback-2026-06-01");
            remove("thinking-display-updates-2026-08-18");
            remove(EXTENDED_CACHE_TTL);
        }
        if matches!(thinking, "disabled" | "between_tools") {
            remove("thinking-display-updates-2026-08-18");
        }
        if subagent && !subagent_long_cache {
            remove(EXTENDED_CACHE_TTL);
        }
        if model.contains("haiku") && body.get("fallbacks").is_none() && !short_helper {
            remove("server-side-fallback-2026-06-01");
        }
    }
    // A one-hour cache breakpoint needs the long TTL beta, and the thinking binding needs its own, on every path.
    if long_cache && !helper && !count {
        betas.push(EXTENDED_CACHE_TTL.into());
    }
    if body["thinking"].get("block_binding").is_some() {
        betas.push(BINDING.into());
    }
    join(betas)
}

/// The betas the caller asked for: the header's, then those in the body's `betas`, which is removed so that only the
/// header carries them.
fn requested(body: &mut Value, headers: &HeaderMap) -> Vec<String> {
    let mut requested = header(headers, "anthropic-beta")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect::<Vec<_>>();
    if let Some(betas) = body.as_object_mut().and_then(|b| b.shift_remove("betas")) {
        requested.extend(
            betas
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
        );
    }
    requested
}

/// The header value, each beta once, where it first appears.
fn join(betas: Vec<String>) -> String {
    let mut seen = HashSet::with_capacity(betas.len());
    let mut out = String::new();
    for beta in &betas {
        if seen.insert(beta.as_str()) {
            if !out.is_empty() {
                out.push(',');
            }
            out.push_str(beta);
        }
    }
    out
}

/// The betas Claude Code 2.1.321 sends for this body, in its order. `asked` says whether the caller asked for one.
/// Reference: CLIProxyAPI b4e7dbd2 claudeCodeCLIBetas.
fn claude_code_betas(
    body: &Value,
    asked: &dyn Fn(&str) -> bool,
    helper: bool,
    long_cache: bool,
    is_subagent: bool,
) -> Vec<String> {
    let model = body["model"].as_str().unwrap_or_default();
    // Quota probes omit the main beta. Haiku 5.5 sends it after the cache scope beta.
    let quota_probe = probe(body);
    let code_after_scope = family::haiku_5_5(model);
    let mut betas = Vec::new();
    if !quota_probe && !code_after_scope {
        betas.push(CLAUDE_CODE.to_string());
    }
    betas.push(OAUTH.into());
    let mut add = |name: &str, enabled: bool| {
        if enabled {
            betas.push(name.into());
        }
    };
    let modern = !legacy(model);
    let thinking = body["thinking"]["type"].as_str().unwrap_or_default();
    let messages = body["messages"].as_array().map_or(&[][..], Vec::as_slice);
    let tools = body["tools"].as_array().map_or(&[][..], Vec::as_slice);
    add("context-1m-2025-08-07", asked("context-1m-2025-08-07"));
    add("interleaved-thinking-2025-05-14", true);
    add("redact-thinking-2026-02-12", body["thinking"]["display"].as_str().is_none_or(|s| s.trim().is_empty()));
    add("context-management-2025-06-27", true);
    add("prompt-caching-scope-2026-01-05", true);
    add(CLAUDE_CODE, !quota_probe && code_after_scope);
    add("mid-conversation-system-2026-04-07", modern && asked("mid-conversation-system-2026-04-07"));
    add("per-turn-control-2026-07-01", asked("per-turn-control-2026-07-01") || family::per_turn_effort(model));
    add(
        "timing-2026-09-09",
        asked("timing-2026-09-09")
            || (family::per_turn_timing(model)
                && (body["output_config"].get("timing").is_some()
                    || messages.iter().any(|m| m["output_config"].get("timing").is_some()))),
    );
    add("mid-conversation-tool-changes-2026-07-01", modern && !family::sonnet_5(model));
    add(
        "inline-tools-2026-09-15",
        modern
            && (asked("inline-tools-2026-09-15")
                || messages.iter().any(|m| {
                    m["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|block| block["type"] == "tool_addition" && block["tool"].get("definition").is_some())
                })),
    );
    add(
        "advisor-tool-2026-03-01",
        asked("advisor-tool-2026-03-01")
            || tools.iter().any(|t| t["type"].as_str().is_some_and(|s| s.starts_with("advisor_"))),
    );
    // Native Claude Code sends it ahead of the thinking token count. Reference: CLIProxyAPI 704d76b3 and 53e6d28d.
    add("tool-provenance-2026-10-26", (!quota_probe && !helper) || asked("tool-provenance-2026-10-26"));
    add("thinking-token-count-2026-05-13", !quota_probe || asked("thinking-token-count-2026-05-13"));
    add(
        "advanced-tool-use-2025-11-20",
        asked("advanced-tool-use-2025-11-20")
            || tools.iter().any(|t| {
                t["defer_loading"] == true
                    || t.get("input_examples").is_some()
                    || t.get("allowed_callers").is_some()
                    || t["type"].as_str().is_some_and(|s| s.starts_with("tool_search_tool_"))
            }),
    );
    add(
        "mid-conversation-system-clear-at-2026-08-21",
        modern
            && (asked("mid-conversation-system-clear-at-2026-08-21")
                || family::progress_display(model)
                || messages.iter().any(|m| m.get("clear_at").is_some())),
    );
    add("effort-2025-11-24", supports_effort(body, helper));
    add("dangerous-tool-use-2026-09-03", asked("dangerous-tool-use-2026-09-03") || body.get("safeguards").is_some());
    let fallbacks = body.get("fallbacks").is_some();
    add("server-side-fallback-2026-06-01", !helper && (asked("server-side-fallback-2026-06-01") || fallbacks));
    add(
        "fallback-credit-2026-06-01",
        asked("fallback-credit-2026-06-01") || fallbacks || body.get("fallback_credit_token").is_some(),
    );
    add(
        "structured-outputs-2025-12-15",
        asked("structured-outputs-2025-12-15") || body["output_config"]["format"].is_object(),
    );
    add(
        BINDING,
        asked(BINDING)
            || body["thinking"].get("block_binding").is_some()
            || (!helper && family::progress_display(model) && thinking != "disabled"),
    );
    add(
        "thinking-display-updates-2026-08-18",
        !helper
            && !matches!(thinking, "disabled" | "between_tools")
            && (asked("thinking-display-updates-2026-08-18") || body["thinking"]["display"] == "updates"),
    );
    add("thinking-resumption-2026-07-17", asked("thinking-resumption-2026-07-17"));
    add("fast-mode-2026-02-01", asked("fast-mode-2026-02-01") || body["speed"] == "fast");
    add("afk-mode-2026-01-31", asked("afk-mode-2026-01-31"));
    add(EXTENDED_CACHE_TTL, !helper && (!is_subagent || asked(EXTENDED_CACHE_TTL) || long_cache));
    add(
        "prompt-caching-evict-2026-05-12",
        asked("prompt-caching-evict-2026-05-12") || has_key(body, "evict_on_complete"),
    );
    add("cache-diagnosis-2026-04-07", body["diagnostics"].is_object());
    add(MESSAGE_THREADS, asked(MESSAGE_THREADS) || body["thread"].is_object());
    betas
}

/// Whether any object in the body has this member. The body can hold megabytes of images, so it is walked
/// instead of serialized.
fn has_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(members) => members.contains_key(key) || members.values().any(|value| has_key(value, key)),
        Value::Array(items) => items.iter().any(|item| has_key(item, key)),
        _ => false,
    }
}

/// Claude Code sends no effort beta for Haiku before 5.5, with thinking off, or on its probes and helpers.
fn supports_effort(body: &Value, helper: bool) -> bool {
    let model = body["model"].as_str().unwrap_or_default();
    !helper && (!model.contains("haiku") || family::haiku_5_5(model)) && body["thinking"]["type"] != "disabled"
}

/// A cache breakpoint that asks for the one-hour TTL.
fn long_cache_ttl(body: &Value) -> bool {
    let long = |block: &Value| block["cache_control"]["ttl"] == "1h";
    ["tools", "system"].iter().any(|field| body[field].as_array().into_iter().flatten().any(long))
        || body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|message| message["content"].as_array().into_iter().flatten().any(long))
}

/// A Claude Code subagent, by its session in `metadata.user_id` or its billing block.
pub(super) fn subagent(body: &Value) -> bool {
    let user = &body["metadata"]["user_id"];
    let billing = body["system"][0]["text"].as_str().or_else(|| body["system"].as_str()).unwrap_or_default();
    user.get("parent_session_id").is_some()
        || user.as_str().is_some_and(|id| id.contains("\"parent_session_id\""))
        || billing.contains("cc_is_subagent=true")
}

/// A Claude Code quota probe, which asks for one token, or session-title helper. Claude Code sends both without
/// the betas its conversations carry. Reference: CLIProxyAPI IsClaudeProbeOrHelperRequest.
pub(super) fn probe_or_helper(body: &Value) -> bool {
    probe(body) || title_helper(body)
}

fn probe(body: &Value) -> bool {
    if body["max_tokens"] != 1 || body["tools"].as_array().is_some_and(|tools| !tools.is_empty()) {
        return false;
    }
    let messages = body["messages"].as_array().map_or(&[][..], Vec::as_slice);
    let [message] = messages else { return messages.is_empty() };
    let word = |text: &str| matches!(text.trim(), "quota" | "test" | "." | "probe");
    match &message["content"] {
        _ if message["role"] != "user" => false,
        Value::String(text) => word(text),
        Value::Array(parts) => {
            let parts = parts
                .iter()
                .filter(|part| !part["text"].as_str().unwrap_or_default().contains("<system-reminder>"))
                .collect::<Vec<_>>();
            let [part] = parts[..] else { return false };
            let text = part["text"].as_str().unwrap_or_default().trim();
            word(text) || (text == "Hi" && part.get("cache_control").is_some())
        }
        _ => false,
    }
}

fn any_text(value: &Value, mut check: impl FnMut(&str) -> bool) -> bool {
    match value {
        Value::String(text) => check(text),
        Value::Array(parts) => parts.iter().filter_map(|part| part["text"].as_str()).any(check),
        _ => false,
    }
}

fn title_helper(body: &Value) -> bool {
    let messages = body["messages"].as_array().map_or(&[][..], Vec::as_slice);
    let titles = |text: &str| {
        ["naming a coding session", "Return a short title", "Write the title in the predominant language"]
            .iter()
            .any(|phrase| text.contains(phrase))
    };
    if let Some(properties) = body["output_config"]["format"]["schema"]["properties"].as_object() {
        // A structured title request may carry its instructions in any message.
        if properties.len() != 1 || !properties.contains_key("title") {
            return false;
        }
        let matches = |text: &str| titles(text) || text.contains("<session>");
        return any_text(&body["system"], matches) || messages.iter().any(|m| any_text(&m["content"], matches));
    }
    any_text(&body["system"], titles)
        || messages.iter().filter(|m| m["role"] == "system").any(|m| any_text(&m["content"], titles))
}

/// Betas for an API key: the client's own, plus those its translated request needs.
pub fn api_betas(body: &mut Value, headers: &HeaderMap, native: bool) -> String {
    let mut betas = requested(body, headers);
    if !native {
        let thinking = matches!(body["thinking"]["type"].as_str(), Some("enabled" | "adaptive"));
        let deferred = body["tools"].as_array().into_iter().flatten().any(|tool| tool["defer_loading"] == true);
        for (name, enabled) in [
            ("interleaved-thinking-2025-05-14", thinking),
            ("effort-2025-11-24", body["output_config"]["effort"].is_string()),
            ("structured-outputs-2025-12-15", body["output_config"]["format"].is_object()),
            ("advanced-tool-use-2025-11-20", deferred),
        ] {
            if enabled {
                betas.push(name.into());
            }
        }
    }
    if body["thinking"].get("block_binding").is_some() {
        betas.push(BINDING.into());
    }
    join(betas)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn probe_with_empty_or_reminder_only_parts_does_not_panic() {
        let empty = json!({"max_tokens": 1, "messages": [{"role": "user", "content": []}]});
        assert!(!probe_or_helper(&empty));
        let reminder = json!({
            "max_tokens": 1,
            "messages": [{"role": "user", "content": [{"type": "text", "text": "<system-reminder>x</system-reminder>"}]}]
        });
        assert!(!probe_or_helper(&reminder));
    }
}
