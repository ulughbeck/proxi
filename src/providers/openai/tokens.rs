//! Same text segments and BPE families as CLIProxyAPI's Codex token counter.

use serde_json::Value;

pub fn count(body: &Value, model: &str) -> usize {
    let mut segments = Vec::new();
    let mut push = |value: &Value| {
        let text = value
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| if value.is_null() { String::new() } else { value.to_string() });
        let text = text.trim();
        if !text.is_empty() {
            segments.push(text.to_string());
        }
    };
    push(&body["instructions"]);
    if body["input"].is_string() {
        push(&body["input"]);
    }
    for item in body["input"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("message") | None => {
                if item["content"].is_string() {
                    push(&item["content"]);
                } else {
                    for part in item["content"].as_array().into_iter().flatten() {
                        push(&part["text"]);
                    }
                }
            }
            Some("function_call" | "custom_tool_call") => {
                push(&item["name"]);
                push(&item["arguments"]);
                push(&item["input"]);
            }
            Some("function_call_output" | "custom_tool_call_output") => push(&item["output"]),
            _ => push(&item["text"]),
        }
    }
    for tool in body["tools"].as_array().into_iter().flatten() {
        push(&tool["name"]);
        push(&tool["description"]);
        push(&tool["parameters"]);
    }
    push(&body["text"]["format"]["name"]);
    push(&body["text"]["format"]["schema"]);
    let text = segments.join("\n");
    let encoder = if model.starts_with("gpt-5")
        || model.starts_with("gpt-6")
        || model.starts_with("gpt-4o")
        || model.starts_with("gpt-4.1")
        || model.starts_with("o3")
        || model == "o4-mini"
    {
        tiktoken_rs::o200k_base_singleton()
    } else {
        tiktoken_rs::cl100k_base_singleton()
    };
    encoder.encode_ordinary(&text).len()
}
