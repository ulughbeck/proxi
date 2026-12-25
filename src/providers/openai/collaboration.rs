//! Reference: CLIProxyAPI 04920b21. Codex can add members of the same namespace across several turns.

use serde_json::Value;

const CLIENT: &str = "collaboration";
const UPSTREAM: &str = "collaboration-optimize";

fn visit(tools: &mut Value, f: &mut impl FnMut(&mut Value)) {
    for tool in tools.as_array_mut().into_iter().flatten() {
        f(tool);
        if tool["type"] == "namespace"
            && let Some(children) = tool.get_mut("tools")
        {
            visit(children, f);
        }
    }
}

fn declarations(body: &mut Value, mut f: impl FnMut(&mut Value)) {
    if let Some(tools) = body.get_mut("tools") {
        visit(tools, &mut f);
    }
    for item in body["input"].as_array_mut().into_iter().flatten() {
        if item["type"] == "additional_tools"
            && let Some(tools) = item.get_mut("tools")
        {
            visit(tools, &mut f);
        }
    }
}

pub(super) fn rename(body: &mut Value) -> bool {
    let (mut eligible, mut conflict) = (false, false);
    declarations(body, |tool| {
        let name = tool["name"].as_str().unwrap_or_default();
        conflict |= name == UPSTREAM
            || name.starts_with("collaboration-optimize.")
            || name.starts_with("collaboration-optimize__");
        eligible |= name == CLIENT
            && tool["type"] == "namespace"
            && tool["tools"].as_array().is_some_and(|tools| {
                tools.iter().any(|child| {
                    child["type"] == "function"
                        && matches!(child["name"].as_str(), Some("spawn_agent" | "send_message" | "followup_task"))
                })
            });
    });
    if conflict || !eligible {
        return false;
    }
    declarations(body, |tool| {
        if tool["type"] == "namespace" && tool["name"] == CLIENT {
            tool["name"] = UPSTREAM.into();
        }
    });
    true
}

pub(super) fn restore(value: &mut Value) -> bool {
    let mut changed = false;
    match value {
        Value::Array(items) => {
            for item in items {
                changed |= restore(item)
            }
        }
        Value::Object(_) => {
            let call = matches!(value["type"].as_str(), Some("function_call" | "custom_tool_call"));
            if call && value["namespace"] == UPSTREAM {
                value["namespace"] = CLIENT.into();
                changed = true;
            }
            if call && let Some(name) = value["name"].as_str() {
                if let Some(name) = name.strip_prefix("collaboration-optimize.") {
                    value["name"] = name.into();
                    value["namespace"] = CLIENT.into();
                    changed = true;
                } else if let Some(name) = name.strip_prefix("collaboration-optimize__") {
                    value["name"] = format!("collaboration__{name}").into();
                    changed = true;
                }
            }
            if value["type"] == "namespace" && value["name"] == UPSTREAM {
                value["name"] = CLIENT.into();
                changed = true;
            }
            for key in ["response", "item", "output", "tools"] {
                if let Some(child) = value.get_mut(key) {
                    changed |= restore(child)
                }
            }
        }
        _ => {}
    }
    changed
}
