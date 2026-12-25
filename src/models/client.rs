//! How the model list is shown to each client. Codex and Claude Code each expect their own vendor's entries, so
//! other vendors' models are dressed as theirs.

use std::collections::HashMap;

use axum::http::HeaderMap;
use serde_json::{Value, json};

/// Anthropic model lists name every other model with this prefix and its ID reversed, so Claude Code offers it.
/// Requests for such a name go to the original model. Reference: CLIProxyAPI EnsureClaudeModelIDPrefix.
const CLAUDE_ALIAS: &str = "claude-fable-5-dd-";

/// Short instructions for a model Codex does not know. Codex caps a model list at 1 MiB, and copying a real entry's
/// full instructions onto every such model can exceed it.
const CODEX_FALLBACK_INSTRUCTIONS: &str = "You are Codex, a coding agent. You and the user share one workspace.";

/// The model a Claude-shaped alias stands for, or `None` when `id` is not one.
pub(crate) fn unalias(id: &str) -> Option<String> {
    id.strip_prefix(CLAUDE_ALIAS).map(|encoded| encoded.chars().rev().collect())
}

/// The model list in the shape the requesting client expects.
pub(crate) fn list(models: Vec<Value>, headers: &HeaderMap, query: &HashMap<String, String>) -> Value {
    if query.contains_key("client_version") || user_agent_starts_with(headers, "codex-") {
        // A listed model's own entry is the template, preferring one Codex shows in its picker.
        let clients = models.iter().map(|model| &model["client"]).filter(|client| client.is_object());
        let template = clients.clone().find(|client| client["visibility"] == "list").or_else(|| clients.clone().next());
        let version = query.get("client_version").map(String::as_str).or_else(|| codex_version(headers));
        let entries = models.iter().map(|model| {
            let mut entry = codex_model(model, template);
            fit_reasoning_levels(&mut entry, version);
            entry
        });
        return json!({"models": entries.collect::<Vec<_>>()});
    }
    if headers.contains_key("anthropic-version") || user_agent_starts_with(headers, "claude-cli/") {
        let data = models.into_iter().map(|model| anthropic_model(model, None)).collect::<Vec<_>>();
        return json!({
            "first_id": data.first().map(|model| &model["id"]), "last_id": data.last().map(|model| &model["id"]),
            "has_more": false, "data": data,
        });
    }
    json!({"object": "list", "data": models.into_iter().map(public).collect::<Vec<_>>()})
}

/// One model's entry, looked up by the ID the client knows it by.
pub(crate) fn detail(models: Vec<Value>, id: &str, headers: &HeaderMap) -> Option<Value> {
    let native = unalias(id).unwrap_or_else(|| id.to_string());
    let model = models.into_iter().find(|model| model["id"] == native)?;
    Some(
        if headers.contains_key("anthropic-version") || user_agent_starts_with(headers, "claude-cli/") || id != native {
            anthropic_model(model, Some(id.to_string()))
        } else {
            public(model)
        },
    )
}

/// A model entry for any client other than the upstream's own.
fn public(mut model: Value) -> Value {
    if let Some(object) = model.as_object_mut() {
        object.remove("client");
    }
    model
}

/// A Codex model entry: the upstream's own when an account listed it, or one built from the model's metadata. A built
/// entry starts from `template`, a real entry, since Codex rejects the whole list when an entry lacks a key it
/// requires. Reference: CLIProxyAPI applyCodexClientModelMetadata.
fn codex_model(model: &Value, template: Option<&Value>) -> Value {
    if model["client"].is_object() {
        return model["client"].clone();
    }
    let id = model["id"].as_str().unwrap_or_default();
    let mut entry = template.cloned().unwrap_or_else(|| {
        json!({
            "visibility": "list", "supported_in_api": true, "priority": 100, "shell_type": "shell_command",
            "supports_reasoning_summaries": true, "support_verbosity": false, "supports_parallel_tool_calls": true,
            "input_modalities": ["text", "image"],
        })
    });
    let text = |field: &str| model[field].as_str().filter(|text| !text.is_empty()).unwrap_or(id).to_string();
    let levels = match &model["thinking"] {
        Value::Bool(false) => Vec::new(),
        thinking => thinking["levels"]
            .as_array()
            .map_or_else(|| vec!["low", "medium", "high"], |levels| levels.iter().filter_map(Value::as_str).collect()),
    };
    // Reference: CLIProxyAPI c39b20d4 forces supported_in_api=true and visibility=list on fallback entries.
    let fields = json!({
        "slug": id, "display_name": text("display_name"), "description": text("description"),
        "visibility": "list", "supported_in_api": true, "prefer_websockets": false, "service_tiers": [],
        // These describe Codex's own tools and upgrades, which another vendor's model does not have.
        "apply_patch_tool_type": null, "tool_mode": "direct", "use_responses_lite": false,
        // Reference: CLIProxyAPI a1eeb60e. Only Codex's own models take original-detail images.
        "supports_image_detail_original": false,
        "supports_reasoning_effort_updates": false, "upgrade": null, "availability_nux": null,
        "supported_reasoning_levels": levels.iter().map(|level| json!({"effort": level, "description": level})).collect::<Vec<_>>(),
        "base_instructions": CODEX_FALLBACK_INSTRUCTIONS,
        "model_messages": {
            "instructions_template": CODEX_FALLBACK_INSTRUCTIONS, "instructions_variables": null, "approvals": null,
            "collaboration_modes": null, "auto_review": null, "permissions": null, "multi_agent": null,
        },
    });
    let object = entry.as_object_mut().expect("model entry object");
    object.extend(fields.as_object().expect("fields object").clone());
    match levels.iter().find(|level| **level == "medium").or(levels.first()) {
        Some(level) => {
            object.insert("default_reasoning_level".into(), (*level).into());
        }
        None => {
            object.remove("default_reasoning_level");
        }
    }
    if let Some(context) = model["context_length"].as_u64().filter(|context| *context > 0) {
        object.insert("context_window".into(), context.into());
        object.insert("max_context_window".into(), context.into());
    }
    // A model's own list decides what it reads, among the inputs Codex knows. Without one, the template's inputs are
    // a guess, so audio is left out of it. Reference: CLIProxyAPI 4c9f73cd, filterCodexInputModalities and
    // filterCodexTemplateInputModalities.
    let (inputs, known) = match &model["input_modalities"] {
        Value::Array(declared) => (Some(declared.clone()), ["text", "image", "audio"].as_slice()),
        _ => (object.get("input_modalities").and_then(Value::as_array).cloned(), ["text", "image"].as_slice()),
    };
    if let Some(inputs) = inputs {
        let mut modalities = Vec::<String>::new();
        for modality in inputs.iter().filter_map(Value::as_str).map(|modality| modality.trim().to_ascii_lowercase()) {
            if known.contains(&modality.as_str()) && !modalities.contains(&modality) {
                modalities.push(modality);
            }
        }
        object.insert("input_modalities".into(), modalities.into());
    }
    entry
}

/// An Anthropic model entry. Other vendors' models get Claude-shaped names.
fn anthropic_model(model: Value, id: Option<String>) -> Value {
    let mut model = public(model);
    let original = model["id"].as_str().unwrap_or_default().to_string();
    model["id"] = id
        .unwrap_or_else(|| {
            if original.starts_with("claude-") {
                original
            } else {
                format!("{CLAUDE_ALIAS}{}", original.chars().rev().collect::<String>())
            }
        })
        .into();
    model["type"] = "model".into();
    if model["display_name"].is_null() {
        model["display_name"] = model["id"].clone();
    }
    model["created_at"] = chrono::DateTime::from_timestamp(model["created"].as_i64().unwrap_or(0), 0)
        .map(|date| date.to_rfc3339())
        .unwrap_or_default()
        .into();
    model
}

/// The Gemini models in the Gemini API's list shape. The Gemini route serves no other vendor's models, so they are
/// left out.
pub(crate) fn gemini_list(models: Vec<Value>) -> Value {
    json!({"models": models.iter().filter_map(gemini_model).collect::<Vec<_>>()})
}

/// One Gemini model's entry, by the ID in its `models/` name.
pub(crate) fn gemini_detail(models: Vec<Value>, id: &str) -> Option<Value> {
    models.iter().filter(|model| model["id"] == id).find_map(gemini_model)
}

fn gemini_model(model: &Value) -> Option<Value> {
    let id = model["id"].as_str().filter(|id| id.starts_with("gemini-"))?;
    let mut entry = json!({
        "name": format!("models/{id}"), "baseModelId": id,
        "displayName": model["display_name"].as_str().unwrap_or(id),
        "supportedGenerationMethods": ["generateContent", "streamGenerateContent"],
    });
    for (field, limit) in [("inputTokenLimit", "context_length"), ("outputTokenLimit", "max_completion_tokens")] {
        if let Some(tokens) = model[limit].as_u64() {
            entry[field] = tokens.into();
        }
    }
    if !model["thinking"].is_null() {
        entry["thinking"] = (model["thinking"] != false).into();
    }
    Some(entry)
}

/// The version in a Codex user agent such as `codex-tui/0.177.1 (...)`.
fn codex_version(headers: &HeaderMap) -> Option<&str> {
    let agent = headers.get("user-agent")?.to_str().ok()?;
    let (client, rest) = agent.split_once('/')?;
    client.starts_with("codex").then(|| rest.split_whitespace().next()).flatten()
}

/// Keeps the reasoning levels the requesting Codex can read. ChatGPT lists them for proxi's own Codex version, and an
/// older client rejects a level it does not know: `max` and `ultra` came in 0.144, and Persistent, which also needs
/// its instructions and turn budget, in 0.177. Ultra and Persistent are modes the user picks, never the default.
/// Reference: CLIProxyAPI sanitizeCodexClientReasoningMetadata and normalizeCodexClientReasoningLevel, commit d059100f.
fn fit_reasoning_levels(entry: &mut Value, version: Option<&str>) {
    // A version that does not parse is treated as current, as CLIProxyAPI does.
    let at_least = |floor: &str| {
        let parse = |text: &str| text.trim().split('.').map(str::parse::<u64>).collect::<Result<Vec<_>, _>>().ok();
        match (version.and_then(parse), parse(floor)) {
            (Some(version), Some(floor)) => version >= floor,
            _ => true,
        }
    };
    let messages = &entry["model_messages"];
    let persistent = at_least("0.177.0")
        && messages["persistent_instructions"].as_str().is_some_and(|text| !text.is_empty())
        && messages["persistent_turn_budget"]["budget_seconds"].as_i64().is_some_and(|seconds| seconds > 0);
    let extended = at_least("0.144.0");
    let Some(levels) = entry.get_mut("supported_reasoning_levels").and_then(Value::as_array_mut) else { return };
    levels.retain_mut(|level| {
        let Some(effort) = level["effort"].as_str().map(|effort| effort.trim().to_ascii_lowercase()) else {
            return false;
        };
        let known = match effort.as_str() {
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh" => true,
            "max" | "ultra" => extended,
            "persistent" => extended && persistent,
            _ => false,
        };
        level["effort"] = effort.into();
        known
    });
    let efforts = levels.iter().filter_map(|level| level["effort"].as_str().map(String::from)).collect::<Vec<_>>();
    let object = entry.as_object_mut().expect("model entry object");
    let level = |level: &String| level != "ultra" && level != "persistent";
    let current =
        object.get("default_reasoning_level").and_then(Value::as_str).map(|level| level.trim().to_ascii_lowercase());
    let default = current
        .filter(|current| level(current) && efforts.contains(current))
        .or_else(|| efforts.iter().find(|effort| level(effort)).or(efforts.first()).cloned());
    match default {
        Some(default) => object.insert("default_reasoning_level".into(), default.into()),
        None => object.remove("default_reasoning_level"),
    };
}

fn user_agent_starts_with(headers: &HeaderMap, prefix: &str) -> bool {
    headers.get("user-agent").and_then(|agent| agent.to_str().ok()).is_some_and(|agent| agent.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_inputs_decide_a_built_codex_entry() {
        // Reference: CLIProxyAPI 4c9f73cd. A declared list may grant audio, and Codex sees only inputs it knows.
        let template = json!({"input_modalities": ["text", "image", "audio"]});
        let listen = json!({"id": "vendor/listen", "input_modalities": ["Text", "audio", "video", "audio"]});
        assert_eq!(codex_model(&listen, Some(&template))["input_modalities"], json!(["text", "audio"]));
        let plain = json!({"id": "vendor/plain", "input_modalities": ["text"]});
        assert_eq!(codex_model(&plain, Some(&template))["input_modalities"], json!(["text"]));
        let silent = json!({"id": "vendor/silent"});
        assert_eq!(codex_model(&silent, Some(&template))["input_modalities"], json!(["text", "image"]));
        assert_eq!(codex_model(&silent, None)["input_modalities"], json!(["text", "image"]));
    }
}
