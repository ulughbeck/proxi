//! OpenAI rejects tool schemas its validator cannot compile: the ChatGPT backend with HTTP 500, the public API
//! with 400. Clients such as Claude Code pass MCP schemas through unchanged, so those parts are removed. Only schema keywords are
//! visited, so tool data such as `enum` or `default` values is never changed. Reference: CLIProxyAPI
//! codex_tool_schema.go and codex_claude_request.go.

use serde_json::{Value, json};

const MAP_KEYWORDS: &[&str] = &["properties", "$defs", "definitions", "dependentSchemas", "dependencies"];
const VALUE_KEYWORDS: &[&str] = &[
    "items",
    "prefixItems",
    "contains",
    "additionalProperties",
    "propertyNames",
    "unevaluatedProperties",
    "unevaluatedItems",
    "additionalItems",
    "contentSchema",
    "anyOf",
    "oneOf",
    "allOf",
    "not",
    "if",
    "then",
    "else",
];

pub fn clean_body_tools(body: &mut Value) {
    clean_tools(&mut body["tools"]);
    for item in body["input"].as_array_mut().into_iter().flatten() {
        if item["type"] == "additional_tools" {
            clean_tools(&mut item["tools"]);
        }
    }
}

pub fn clean_tools(tools: &mut Value) {
    for tool in tools.as_array_mut().into_iter().flatten() {
        match tool["type"].as_str() {
            Some("namespace") => clean_tools(&mut tool["tools"]),
            Some("function" | "custom") if tool["parameters"].is_object() => {
                let parameters = &mut tool["parameters"];
                clean(parameters);
                let object = parameters["type"] == "object"
                    || parameters["type"].as_array().is_some_and(|types| types.iter().any(|t| t == "object"));
                if object && !parameters["properties"].is_object() {
                    parameters["properties"] = json!({});
                }
            }
            _ => {}
        }
    }
}

fn clean(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else { return };
    object.remove("$schema");
    object.remove("$id");
    // Reference: CLIProxyAPI 6faa8d20, stripIncompatiblePatterns.
    object.remove("uniqueItems");
    if object.get("pattern").and_then(Value::as_str).is_some_and(unsupported_pattern) {
        object.remove("pattern");
    }
    for bound in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
        if object.get(bound).is_some_and(outside_int64) {
            object.remove(bound);
        }
    }
    if let Some(patterns) = object.get_mut("patternProperties").and_then(Value::as_object_mut) {
        patterns.retain(|pattern, _| !unsupported_pattern(pattern));
        patterns.values_mut().for_each(clean);
    }
    for keyword in MAP_KEYWORDS {
        if let Some(map) = object.get_mut(*keyword).and_then(Value::as_object_mut) {
            map.values_mut().for_each(clean);
        }
    }
    for keyword in VALUE_KEYWORDS {
        match object.get_mut(*keyword) {
            Some(Value::Array(schemas)) => schemas.iter_mut().for_each(clean),
            Some(value) => clean(value),
            None => {}
        }
    }
}

/// `\p{...}`, `\P{...}`, and `\0` escapes, which the backend's regex engine rejects.
fn unsupported_pattern(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b'\\' {
            match bytes[index + 1] {
                b'p' | b'P' if bytes.get(index + 2) == Some(&b'{') => return true,
                b'0' => return true,
                _ => index += 1,
            }
        }
        index += 1;
    }
    false
}

/// An integral bound that does not fit a signed 64-bit integer.
fn outside_int64(value: &Value) -> bool {
    match value {
        Value::Number(number) if number.is_u64() => number.as_i64().is_none(),
        Value::Number(number) => number
            .as_f64()
            .is_some_and(|value| value.fract() == 0.0 && !((i64::MIN as f64)..(i64::MAX as f64)).contains(&value)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_schema_parts_are_removed_and_data_is_kept() {
        let mut tools = json!([{"type":"function","name":"lookup","parameters":{
            "$schema":"https://json-schema.org/draft/2020-12/schema","type":"object",
            "properties":{
                "name":{"type":"string","pattern":"^\\p{L}+$","default":"\\p{L}"},
                "count":{"type":"integer","minimum":0,"maximum":18446744073709551615u64},
                "big":{"type":"number","maximum":1e30,"minimum":-1.5},
                "$id":{"type":"string","pattern":"^[a-z]+$"},
                "tags":{"type":"array","items":{"type":"string"},"uniqueItems":true},
                "uniqueItems":{"type":"boolean","default":true}
            },
            "patternProperties":{"^\\0":{"type":"string"},"^x-":{"type":"string","pattern":"\\P{Lu}"}}
        }},{"type":"namespace","tools":[{"type":"function","name":"nested","parameters":{"type":"object"}}]}]);
        clean_tools(&mut tools);
        let parameters = &tools[0]["parameters"];
        assert!(parameters.get("$schema").is_none());
        assert!(parameters["properties"]["name"].get("pattern").is_none());
        assert_eq!(parameters["properties"]["name"]["default"], "\\p{L}");
        assert_eq!(parameters["properties"]["count"]["minimum"], 0);
        assert!(parameters["properties"]["count"].get("maximum").is_none());
        assert!(parameters["properties"]["big"].get("maximum").is_none());
        assert_eq!(parameters["properties"]["big"]["minimum"], -1.5);
        // A property named `$id` is data, not a schema keyword.
        assert_eq!(parameters["properties"]["$id"]["pattern"], "^[a-z]+$");
        assert!(parameters["properties"]["tags"].get("uniqueItems").is_none());
        assert_eq!(parameters["properties"]["uniqueItems"]["default"], true);
        assert!(parameters["patternProperties"].get("^\\0").is_none());
        assert!(parameters["patternProperties"]["^x-"].get("pattern").is_none());
        assert_eq!(tools[1]["tools"][0]["parameters"]["properties"], json!({}));
    }
}
