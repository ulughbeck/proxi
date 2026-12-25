//! Anthropic reads the names of a third-party client's tools, such as `bash` or `shell`, as a sign the request is
//! not Claude Code's, and bills it as extra usage. A request proxi sends as Claude Code therefore names every client
//! tool as an MCP tool would be named, `mcp__<server>__<word>_<name>`, and answers name the tools as the client
//! declared them. Reference: CLIProxyAPI claude_mcp_alias.go and remapOAuthToolNames (e8d1b79c).

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use serde_json::Value;
use sha2::{Digest, Sha256};

/// The BIP-39 English wordlist. Ordinary words, rather than random characters, are what a model copies reliably.
fn words() -> &'static [&'static str] {
    static WORDS: OnceLock<Vec<&'static str>> = OnceLock::new();
    WORDS.get_or_init(|| include_str!("bip39.txt").split_whitespace().collect())
}

/// Anthropic's own tools, which keep their names.
fn server_tool(kind: &str) -> bool {
    let kind = kind.trim().to_ascii_lowercase();
    [
        "advisor_",
        "agent_toolset_",
        "bash_",
        "code_execution_",
        "computer_",
        "memory_",
        "text_editor_",
        "tool_search_tool_",
        "web_fetch_",
        "web_search_",
    ]
    .iter()
    .any(|prefix| kind.starts_with(prefix))
}

/// A name already shaped as Claude Code's MCP tools are: `mcp__<server>__<tool>`.
fn mcp_name(name: &str) -> bool {
    name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && name
            .strip_prefix("mcp__")
            .and_then(|rest| rest.find("__").map(|at| (rest, at)))
            .is_some_and(|(rest, at)| at > 0 && at + 2 < rest.len())
}

fn hmac(secret: &str, purpose: &str, original: &str) -> [u8; 32] {
    let mut key = [0u8; 64];
    if secret.len() > 64 {
        key[..32].copy_from_slice(&Sha256::digest(secret.as_bytes()));
    } else {
        key[..secret.len()].copy_from_slice(secret.as_bytes());
    }
    let pad = |byte: u8| key.map(|k| k ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(b"proxi-claude-mcp-alias-v1\0")
        .chain_update(purpose.as_bytes())
        .chain_update([0])
        .chain_update(original.as_bytes())
        .finalize();
    Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize().into()
}

fn word(digest: &[u8], offset: usize, step: usize) -> &'static str {
    let words = words();
    let base = usize::from(u16::from_be_bytes([digest[offset], digest[offset + 1]]));
    words[(base + step) % words.len()]
}

/// The tool's own name, cut to fit, with characters a tool name cannot hold collapsed to `_`.
fn semantic(original: &str, max: usize) -> String {
    let mut out = String::new();
    let mut separator = false;
    for c in original.chars() {
        if !(c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            separator = !out.is_empty();
            continue;
        }
        if separator && out.len() + 1 < max {
            out.push('_');
        }
        separator = false;
        if out.len() >= max {
            break;
        }
        out.push(c);
    }
    let out = out.trim_matches(['_', '-']);
    if out.is_empty() { "tool".into() } else { out.into() }
}

/// An alias not yet taken. The server's two words come from the secret alone, so one caller's tools share a server;
/// the tool's word comes from its name too, and the next word is tried on a collision.
fn allocate(secret: &str, original: &str, taken: &HashSet<String>) -> Option<String> {
    let server = hmac(secret, "server", "");
    let server = format!("{}_{}", word(&server, 0, 0), word(&server, 2, 0));
    let tool = hmac(secret, "tool", original);
    (0..words().len()).map(|step| word(&tool, 0, step)).find_map(|word| {
        let prefix = format!("mcp__{server}__{word}_");
        let alias = format!("{prefix}{}", semantic(original, 64usize.saturating_sub(prefix.len()).max(1)));
        (!taken.contains(&alias)).then_some(alias)
    })
}

/// Renames the client's tools in the tool list, `tool_choice`, and the conversation, and returns each alias with the
/// name it stands for. MCP names the client already uses pass through. `secret` is the caller's, so a caller keeps
/// its names across accounts.
pub fn alias_tools(body: &mut Value, secret: &str) -> BTreeMap<String, String> {
    let tools = body["tools"].as_array().map_or(&[][..], Vec::as_slice);
    // Tools declared mid-conversation (inline-tools-2026-09-15) get aliases after the tool list's, so adding one never
    // moves an alias the cached prefix already holds. Reference: CLIProxyAPI 4f105a70,
    // collectClaudeOAuthToolForwardMap.
    let inline: Vec<&Value> = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|part| part["type"] == "tool_addition" && part["tool"]["type"] == "tool_definition")
        .map(|part| &part["tool"]["definition"])
        .filter(|definition| definition.is_object())
        .collect();
    let server = |tool: &Value| tool["type"].as_str().is_some_and(server_tool);
    let named = |tool: &Value| tool["name"].as_str().filter(|name| !name.is_empty()).map(String::from);
    // Names that pass through unchanged are never given to another tool.
    let mut taken: HashSet<String> = tools.iter().filter_map(named).collect();
    for tool in &inline {
        if let Some(name) = named(tool).filter(|name| server(tool) || mcp_name(name)) {
            taken.insert(name);
        }
    }
    let protected: HashSet<String> = tools.iter().filter(|tool| server(tool)).filter_map(named).collect();
    let mut forward = BTreeMap::new();
    let mut passthrough = Vec::new();
    for tool in tools.iter().chain(inline) {
        let Some(name) = named(tool) else { continue };
        if server(tool) || protected.contains(&name) || forward.contains_key(&name) {
            continue;
        }
        if mcp_name(&name) {
            passthrough.push(name);
            continue;
        }
        taken.insert(name.clone());
        let Some(alias) = allocate(secret, &name, &taken) else {
            tracing::warn!("no free alias left for tool {name}; it keeps its name");
            continue;
        };
        taken.insert(alias.clone());
        forward.insert(name, alias);
    }
    if forward.is_empty() {
        return BTreeMap::new();
    }
    let rename = |value: &mut Value| {
        if let Some(alias) = value.as_str().and_then(|name| forward.get(name)) {
            *value = alias.clone().into();
        }
    };
    for tool in body.get_mut("tools").and_then(Value::as_array_mut).into_iter().flatten() {
        if tool["type"].as_str().is_some_and(server_tool) {
            continue;
        }
        // A typed client tool, such as `custom`, is declared as Claude Code declares its tools: without a type.
        if let Some(object) = tool.as_object_mut() {
            object.shift_remove("type");
        }
        rename(&mut tool["name"]);
    }
    if body["tool_choice"]["type"] == "tool" {
        rename(&mut body["tool_choice"]["name"]);
    }
    for message in body.get_mut("messages").and_then(Value::as_array_mut).into_iter().flatten() {
        for part in message.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten() {
            match part["type"].as_str() {
                Some("tool_use") => rename(&mut part["name"]),
                Some("tool_reference") => rename(&mut part["tool_name"]),
                Some("tool_result") => {
                    for nested in part.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten() {
                        if nested["type"] == "tool_reference" {
                            rename(&mut nested["tool_name"]);
                        }
                    }
                }
                Some("tool_search_tool_result") => {
                    let references = part.pointer_mut("/content/tool_references").and_then(Value::as_array_mut);
                    for reference in references.into_iter().flatten() {
                        if reference["type"] == "tool_reference" {
                            rename(&mut reference["tool_name"]);
                        }
                    }
                }
                Some(kind @ ("tool_addition" | "tool_removal")) => match part["tool"]["type"].as_str() {
                    Some("tool_reference") => rename(&mut part["tool"]["name"]),
                    Some("tool_definition")
                        if kind == "tool_addition"
                            && !part["tool"]["definition"]["type"].as_str().is_some_and(server_tool) =>
                    {
                        rename(&mut part["tool"]["definition"]["name"])
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
    let mut aliases: BTreeMap<String, String> = forward.into_iter().map(|(name, alias)| (alias, name)).collect();
    for name in passthrough {
        aliases.insert(name.clone(), name);
    }
    aliases
}

/// The server, tool word, and name parts of an alias.
fn parts(name: &str) -> Option<(&str, &str)> {
    if !mcp_name(name) {
        return None;
    }
    let (server, tool) = name.strip_prefix("mcp__")?.split_once("__")?;
    let (_, semantic) = tool.split_once('_').filter(|(word, semantic)| !word.is_empty() && !semantic.is_empty())?;
    Some((server, semantic))
}

/// The client's name for a tool the model named, or `None` when the name is the client's already. A model that
/// copies an alias imperfectly, repeating its server or changing its word, still names one tool unambiguously.
pub fn restore(aliases: &BTreeMap<String, String>, name: &str) -> Option<String> {
    if let Some(original) = aliases.get(name) {
        return (original != name).then(|| original.clone());
    }
    let server = name.strip_prefix("mcp__")?.split_once("__")?.0;
    let entries: Vec<(&String, &String, &str)> = aliases
        .iter()
        .filter(|(alias, original)| alias != original)
        .filter_map(|(alias, original)| {
            parts(alias).filter(|(s, _)| *s == server).map(|(_, sem)| (alias, original, sem))
        })
        .collect();
    let mut normalized = name.to_string();
    let prefix = format!("mcp__{server}__");
    while let Some(rest) = normalized.strip_prefix(&prefix).and_then(|rest| rest.strip_prefix(&format!("{server}__"))) {
        normalized = format!("{prefix}{rest}");
        if let Some(original) = aliases.get(&normalized) {
            return Some(original.clone());
        }
    }
    let unique = |matches: Vec<&String>| (matches.len() == 1).then(|| matches[0].clone());
    unique(
        entries.iter().filter(|(alias, ..)| name.ends_with(alias.as_str())).map(|(_, original, _)| *original).collect(),
    )
    .or_else(|| {
        let (_, semantic) = parts(&normalized)?;
        unique(entries.iter().filter(|(.., sem)| *sem == semantic).map(|(_, original, _)| *original).collect())
    })
    .or_else(|| {
        unique(
            entries
                .iter()
                .filter(|(.., sem)| normalized.ends_with(&format!("_{sem}")))
                .map(|(_, original, _)| *original)
                .collect(),
        )
    })
}

/// Restores the client's tool names in a Claude response or stream event: tool calls and tool references.
pub fn restore_value(value: &mut Value, aliases: &BTreeMap<String, String>) -> bool {
    let mut changed = false;
    let mut fix = |name: &mut Value| {
        if let Some(original) = name.as_str().and_then(|name| restore(aliases, name)) {
            *name = original.into();
            changed = true;
        }
    };
    let mut block = |block: &mut Value| match block["type"].as_str() {
        Some("tool_use") => fix(&mut block["name"]),
        Some("tool_reference") => fix(&mut block["tool_name"]),
        Some("tool_search_tool_result") => {
            let references = block.pointer_mut("/content/tool_references").and_then(Value::as_array_mut);
            for reference in references.into_iter().flatten() {
                if reference["type"] == "tool_reference" {
                    fix(&mut reference["tool_name"]);
                }
            }
        }
        _ => {}
    };
    if value.get("content_block").is_some() {
        block(&mut value["content_block"]);
    }
    for part in value.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten() {
        block(part);
    }
    changed
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn client_tools_get_stable_mcp_names_and_answers_name_them_as_declared() {
        let mut body = json!({
            "tools":[{"name":"shell","input_schema":{"type":"object"}},{"type":"custom","name":"apply_patch","input_schema":{"type":"object"}},
                {"name":"mcp__github__search","input_schema":{"type":"object"}},{"type":"web_search_20250305","name":"web_search"}],
            "tool_choice":{"type":"tool","name":"shell"},
            "messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"shell","input":{}}]}]
        });
        let aliases = alias_tools(&mut body, "client-key");
        let shell = body["tools"][0]["name"].as_str().unwrap().to_string();
        assert!(mcp_name(&shell) && shell.ends_with("_shell") && shell.len() <= 64, "{shell}");
        assert!(body["tools"][1].get("type").is_none());
        assert!(body["tools"][1]["name"].as_str().unwrap().ends_with("_apply_patch"));
        assert_eq!(body["tools"][2]["name"], "mcp__github__search");
        assert_eq!(body["tools"][3]["name"], "web_search");
        assert_eq!(body["tool_choice"]["name"], shell.as_str());
        assert_eq!(body["messages"][0]["content"][0]["name"], shell.as_str());
        // The same caller gets the same names on every request; another caller gets others.
        let mut again = json!({"tools":[{"name":"shell","input_schema":{"type":"object"}}]});
        alias_tools(&mut again, "client-key");
        assert_eq!(again["tools"][0]["name"], shell.as_str());
        let mut other = again.clone();
        other["tools"][0]["name"] = "shell".into();
        alias_tools(&mut other, "another-key");
        assert_ne!(other["tools"][0]["name"], shell.as_str());

        assert_eq!(restore(&aliases, &shell).as_deref(), Some("shell"));
        assert_eq!(restore(&aliases, "mcp__github__search"), None);
        let server = shell.strip_prefix("mcp__").unwrap().split_once("__").unwrap().0;
        // A model that repeats the server or changes the word still names the tool.
        let repeated = shell.replacen(&format!("{server}__"), &format!("{server}__{server}__"), 1);
        assert_eq!(restore(&aliases, &repeated).as_deref(), Some("shell"));
        assert_eq!(restore(&aliases, &format!("mcp__{server}__other_shell")).as_deref(), Some("shell"));
        let mut event = json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t2","name":shell,"input":{}}});
        assert!(restore_value(&mut event, &aliases));
        assert_eq!(event["content_block"]["name"], "shell");
    }
}
