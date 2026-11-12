//! Schema compatibility for the private Antigravity backend.

use serde_json::{Map, Value};

use crate::{Error, Result};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Usage {
    Tool,
    ProTool,
    Response,
}

/// Only schema locations are traversed. A tool-call argument named `default` or `title` is user data.
/// Reference: CLIProxyAPI sanitizeAntigravityDeclaration, sanitizeAntigravityGenerationSchemas,
/// and util.CleanJSONSchemaForAntigravityTool/Response, commit 9717e325.
pub(super) fn private_request(body: &mut Value, model: &str) -> Result<()> {
    let tool_usage =
        if model.contains("gemini-3-pro") || model.contains("gemini-3.1-pro") { Usage::ProTool } else { Usage::Tool };
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            let Some(tool) = tool.as_object_mut() else { continue };
            for key in ["functionDeclarations", "function_declarations"] {
                let Some(declarations) = tool.get_mut(key).and_then(Value::as_array_mut) else { continue };
                for declaration in declarations {
                    let Some(declaration) = declaration.as_object_mut() else { continue };
                    rename(declaration, "parametersJsonSchema", "parameters");
                    rename(declaration, "parameters_json_schema", "parameters");
                    rename(declaration, "responseJsonSchema", "response");
                    rename(declaration, "response_json_schema", "response");
                    for key in ["parameters", "response"] {
                        if let Some(schema) = declaration.get_mut(key).filter(|value| value.is_object()) {
                            *schema = clean(schema, if key == "parameters" { tool_usage } else { Usage::Response })?;
                        }
                    }
                }
            }
        }
    }
    if let Some(config) = body.get_mut("generationConfig").and_then(Value::as_object_mut) {
        rename(config, "responseJsonSchema", "responseSchema");
        rename(config, "response_json_schema", "responseSchema");
        if let Some(schema) = config.get_mut("responseSchema").filter(|value| value.is_object()) {
            *schema = clean(schema, Usage::Response)?;
        }
    }
    Ok(())
}

fn rename(object: &mut Map<String, Value>, from: &str, to: &str) {
    if let Some(value) = object.remove(from) {
        object.entry(to).or_insert(value);
    }
}

fn clean(schema: &Value, usage: Usage) -> Result<Value> {
    let mut count = 0;
    let mut schema = visit(schema.clone(), schema, usage, &mut Vec::new(), &mut count, 0)?;
    if usage == Usage::ProTool {
        placeholders(&mut schema, true);
    }
    Ok(schema)
}

fn visit(
    mut schema: Value,
    root: &Value,
    usage: Usage,
    refs: &mut Vec<String>,
    count: &mut usize,
    depth: usize,
) -> Result<Value> {
    *count += 1;
    // Bound reference expansion without rejecting ordinary large MCP schemas.
    if depth > 128 || *count > 65_536 {
        return Err(Error::InvalidRequest("Gemini schema is too deep or large".into()));
    }
    let Some(object) = schema.as_object_mut() else { return Ok(schema) };

    if let Some(reference) = object.remove("$ref").and_then(|value| value.as_str().map(String::from)) {
        if refs.contains(&reference) {
            // A cycle cannot be inlined, and Gemini has no `$ref`. The node keeps the target's shape and a hint, so
            // one recursive tool does not fail the whole request.
            // Reference: CLIProxyAPI cyclicRefFallback, commit 7d55d0da.
            if let Some(target) = root.pointer(&reference[1..]).and_then(Value::as_object) {
                for key in ["type", "nullable", "description"] {
                    let long = key == "description"
                        && target.get(key).and_then(Value::as_str).is_none_or(|text| text.len() > 512);
                    if let Some(value) = target.get(key).filter(|_| !long) {
                        object.entry(key).or_insert_with(|| value.clone());
                    }
                }
            }
            let name = reference.rsplit('/').next().unwrap_or(&reference).replace("~1", "/").replace("~0", "~");
            hint(object, format!("See: {name}"));
        } else {
            if reference.starts_with("#/")
                && let Some(target) = root.pointer(&reference[1..]).filter(|value| value.is_object())
            {
                refs.push(reference);
                let mut resolved = target.clone();
                if let Some(fields) = resolved.as_object_mut() {
                    fields.extend(std::mem::take(object));
                }
                let result = visit(resolved, root, usage, refs, count, depth + 1);
                refs.pop();
                return result;
            }
            hint(object, format!("$ref: {reference}"));
        }
    }

    for key in ["$defs", "definitions"] {
        object.remove(key);
    }

    // A conjunction of object fields can be projected without losing its required names.
    if let Some(branches) = object.remove("allOf").and_then(|value| value.as_array().cloned()) {
        for branch in branches {
            let branch = visit(branch, root, usage, refs, count, depth + 1)?;
            let Some(mut branch) = branch.as_object().cloned() else { continue };
            if let Some(properties) = branch.remove("properties").and_then(|value| value.as_object().cloned()) {
                let target = object.entry("properties").or_insert_with(|| Value::Object(Map::new()));
                if let Some(target) = target.as_object_mut() {
                    for (name, value) in properties {
                        target.entry(name).or_insert(value);
                    }
                }
            }
            if let Some(required) = branch.remove("required").and_then(|value| value.as_array().cloned()) {
                let target = object.entry("required").or_insert_with(|| Value::Array(Vec::new()));
                if let Some(target) = target.as_array_mut() {
                    for name in required {
                        if !target.contains(&name) {
                            target.push(name);
                        }
                    }
                }
            }
            for (key, value) in branch {
                object.entry(key).or_insert(value);
            }
        }
    }

    if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
        for value in properties.values_mut() {
            *value = visit(value.clone(), root, usage, refs, count, depth + 1)?;
        }
        object.entry("type").or_insert_with(|| Value::String("object".into()));
    }
    if let Some(items) = object.get_mut("items") {
        *items = visit(items.clone(), root, usage, refs, count, depth + 1)?;
        object.entry("type").or_insert_with(|| Value::String("array".into()));
    } else if usage != Usage::Response && object.get("type").and_then(Value::as_str) == Some("array") {
        object.insert("items".into(), serde_json::json!({"type":"string"}));
    }

    for key in ["anyOf", "oneOf"] {
        let Some(branches) = object.remove(key).and_then(|value| value.as_array().cloned()) else { continue };
        let mut variants = Vec::with_capacity(branches.len());
        let mut nullable = false;
        for branch in branches {
            if branch["type"] == "null" {
                nullable = true;
                continue;
            }
            variants.push(visit(branch, root, usage, refs, count, depth + 1)?);
        }
        if nullable {
            object.insert("nullable".into(), Value::Bool(true));
        }
        if variants.len() == 1 {
            if let Some(fields) = variants.pop().and_then(|value| value.as_object().cloned()) {
                for (name, value) in fields {
                    object.entry(name).or_insert(value);
                }
            }
        } else if !variants.is_empty() {
            object.insert(key.into(), Value::Array(variants));
        }
    }

    if let Some(types) = object.get("type").and_then(Value::as_array).cloned() {
        let mut names = types.into_iter().filter_map(|value| value.as_str().map(String::from)).collect::<Vec<_>>();
        let nullable = names.iter().any(|name| name == "null");
        names.retain(|name| name != "null");
        if nullable {
            object.insert("nullable".into(), Value::Bool(true));
        }
        if let Some(first) = names.first() {
            object.insert("type".into(), Value::String(first.clone()));
        } else {
            object.remove("type");
        }
        if names.len() > 1 {
            hint(object, format!("Also allowed types: {}", names[1..].join(", ")));
        }
    }

    if let Some(constant) = object.remove("const") {
        if usage == Usage::Response {
            object.insert("enum".into(), Value::Array(vec![constant]));
        } else {
            hint(object, format!("Allowed: {}", display(&constant)));
        }
    }
    if let Some(enumeration) = object.remove("enum") {
        if usage == Usage::Response && object.get("type").and_then(Value::as_str) != Some("boolean") {
            let converted =
                enumeration.as_array().into_iter().flatten().map(|value| Value::String(display(value))).collect();
            object.insert("enum".into(), Value::Array(converted));
        } else if let Some(values) = enumeration.as_array() {
            hint(object, format!("Allowed: {}", values.iter().map(display).collect::<Vec<_>>().join(", ")));
        }
    }

    for key in [
        "minLength",
        "maxLength",
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "pattern",
        "minItems",
        "maxItems",
        "uniqueItems",
        "format",
        "default",
        "examples",
        "not",
    ] {
        if let Some(value) = object.remove(key) {
            hint(object, format!("{key}: {}", display(&value)));
        }
    }
    if let Some(value) = object.remove("additionalProperties") {
        if usage == Usage::Response && value == false {
            object.insert("additionalProperties".into(), value);
        } else if value == false {
            hint(object, "No extra properties allowed".into());
        } else {
            hint(object, format!("additionalProperties: {}", display(&value)));
        }
    }
    for key in [
        "title",
        "$schema",
        "$id",
        "id",
        "$comment",
        "deprecated",
        "readOnly",
        "writeOnly",
        "propertyNames",
        "patternProperties",
        "dependentRequired",
        "dependentSchemas",
        "dependencies",
        "if",
        "then",
        "else",
        "contentSchema",
        "contentMediaType",
        "contentEncoding",
        "encrypted",
        "discriminator",
        "enumDescriptions",
        "enumTitles",
    ] {
        if key == "title" && usage != Usage::Tool {
            continue;
        }
        object.remove(key);
    }
    object.retain(|key, _| !key.starts_with("x-"));
    let property_names = object
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.keys().cloned().collect::<std::collections::BTreeSet<_>>());
    if let (Some(required), Some(names)) = (object.get_mut("required").and_then(Value::as_array_mut), property_names) {
        required.retain(|name| name.as_str().is_some_and(|name| names.contains(name)));
    }
    Ok(schema)
}

/// Reference: CLIProxyAPI addEmptySchemaPlaceholder, commit 9717e325.
fn placeholders(schema: &mut Value, root: bool) {
    let Some(object) = schema.as_object_mut() else { return };
    if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
        for child in properties.values_mut() {
            placeholders(child, false);
        }
    }
    if let Some(items) = object.get_mut("items") {
        placeholders(items, false);
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = object.get_mut(key).and_then(Value::as_array_mut) {
            for branch in branches {
                placeholders(branch, false);
            }
        }
    }
    if object.get("type").and_then(Value::as_str) != Some("object")
        || object.contains_key("anyOf")
        || object.contains_key("oneOf")
    {
        return;
    }
    let empty = object.get("properties").and_then(Value::as_object).is_none_or(serde_json::Map::is_empty);
    if empty {
        object.insert("properties".into(), serde_json::json!({"reason":{"type":"string","description":"Brief explanation of why you are calling this tool"}}));
        object.insert("required".into(), serde_json::json!(["reason"]));
    } else if !root && object.get("required").and_then(Value::as_array).is_none_or(Vec::is_empty) {
        object
            .get_mut("properties")
            .and_then(Value::as_object_mut)
            .expect("properties object")
            .entry("_")
            .or_insert_with(|| serde_json::json!({"type":"boolean"}));
        object.insert("required".into(), serde_json::json!(["_"]));
    }
}

fn hint(object: &mut Map<String, Value>, text: String) {
    let description = object.get("description").and_then(Value::as_str).unwrap_or_default();
    let joined = if description.is_empty() { text } else { format!("{description}. {text}") };
    object.insert("description".into(), Value::String(joined));
}

fn display(value: &Value) -> String {
    value.as_str().map(String::from).unwrap_or_else(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_recursive_reference_becomes_a_typed_hint() {
        let schema = json!({"type":"object","$defs":{"Node":{"type":"object","description":"A tree node",
            "properties":{"value":{"type":"string"},"child":{"$ref":"#/$defs/Node"}}}},
            "properties":{"root":{"$ref":"#/$defs/Node","nullable":true}}});
        let mut body = json!({"tools":[{"functionDeclarations":[{"name":"walk","parametersJsonSchema":schema}]}]});
        private_request(&mut body, "gemini-3-flash").unwrap();
        let root = &body["tools"][0]["functionDeclarations"][0]["parameters"]["properties"]["root"];
        assert_eq!(root["description"], "A tree node");
        let child = &root["properties"]["child"];
        assert_eq!(child["type"], "object");
        assert_eq!(child["description"], "A tree node. See: Node");
        assert!(child.get("properties").is_none() && child.get("$ref").is_none());
    }

    #[test]
    fn a_recursive_reference_to_a_plain_target_gets_the_hint_alone() {
        let schema = json!({"type":"object","$defs":{"Node":{"type":"object",
            "properties":{"child":{"$ref":"#/$defs/Node"}}}},"properties":{"root":{"$ref":"#/$defs/Node"}}});
        let mut body = json!({"tools":[{"functionDeclarations":[{"name":"walk","parametersJsonSchema":schema}]}]});
        private_request(&mut body, "gemini-3-flash").unwrap();
        let child =
            &body["tools"][0]["functionDeclarations"][0]["parameters"]["properties"]["root"]["properties"]["child"];
        assert_eq!(child, &json!({"type":"object","description":"See: Node"}));
    }
}
