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
    structured_output(body, model)?;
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
    for config_key in ["generationConfig", "generation_config"] {
        if let Some(config) = body.get_mut(config_key).and_then(Value::as_object_mut) {
            // A null schema under one spelling must not shadow a real one under another. Reference: CLIProxyAPI
            // fa297351.
            config.retain(|key, value| {
                value.is_object()
                    || !matches!(
                        key.as_str(),
                        "responseSchema" | "response_schema" | "responseJsonSchema" | "response_json_schema"
                    )
            });
            // Skip writing `responseSchema` when snake_case `response_schema` already exists so proto-JSON never sees
            // duplicate schema keys. Reference: CLIProxyAPI 9b7bbcc5.
            if config.contains_key("response_schema") {
                config.remove("responseJsonSchema");
                config.remove("response_json_schema");
            } else {
                rename(config, "responseJsonSchema", "responseSchema");
                rename(config, "response_json_schema", "responseSchema");
            }
            for schema_key in ["responseSchema", "response_schema"] {
                if let Some(schema) = config.get_mut(schema_key).filter(|value| value.is_object()) {
                    *schema = clean(schema, Usage::Response)?;
                }
            }
        }
    }
    Ok(())
}

// Reference: CLIProxyAPI 0a50e349, PrepareAntigravityClaudeStructuredOutputDoc. These models refuse forced tools.
fn structured_output(body: &mut Value, model: &str) -> Result<()> {
    static MODEL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:claude-)?(?:(?:opus|sonnet)-5-[56](?:-(?:low|medium|high|xhigh|max|reasoning))?(?:-[0-9]{8})?|fable-[a-z0-9][a-z0-9._-]*)(?:\[[^\[\]]+\])?$").unwrap()
    });
    if !MODEL.is_match(model) {
        return Ok(());
    }
    let Some(config) = body.get_mut("generationConfig").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    let keys = ["responseSchema", "responseJsonSchema", "response_schema", "response_json_schema"];
    let Some(schema) = keys.iter().find_map(|key| config.get(*key).filter(|v| v.is_object())) else {
        return Ok(());
    };
    let instruction = format!("Return only valid JSON matching this JSON schema:\n{schema}");
    for key in keys.into_iter().chain(["responseMimeType", "response_mime_type"]) {
        config.remove(key);
    }
    let key = if body.get("systemInstruction").is_none() && body.get("system_instruction").is_some() {
        "system_instruction"
    } else {
        "systemInstruction"
    };
    if body[key].is_null() {
        body[key] = serde_json::json!({});
    }
    let parts = body[key]
        .as_object_mut()
        .ok_or_else(|| Error::InvalidRequest("systemInstruction must be an object".into()))?
        .entry("parts")
        .or_insert(Value::Null);
    if parts.is_null() {
        *parts = Value::Array(Vec::new());
    }
    parts
        .as_array_mut()
        .ok_or_else(|| Error::InvalidRequest("systemInstruction.parts must be an array".into()))?
        .push(serde_json::json!({"text":instruction}));
    for key in ["toolConfig", "tool_config"] {
        for calling in ["functionCallingConfig", "function_calling_config"] {
            if let Some(tool) = body.get_mut(key).and_then(|v| v.get_mut(calling)).and_then(Value::as_object_mut)
                && tool.get("mode").is_some_and(|v| {
                    matches!(
                        v.as_str().unwrap_or_default().to_ascii_uppercase().as_str(),
                        "ANY" | "VALIDATED" | "2" | "4"
                    ) || matches!(v.as_u64(), Some(2 | 4))
                })
            {
                tool.insert("mode".into(), "AUTO".into());
                tool.remove("allowedFunctionNames");
                tool.remove("allowed_function_names");
            }
        }
    }
    Ok(())
}

/// Moves `from` onto `to` unless `to` already holds a value. A null under either name gives way to the other.
/// Reference: CLIProxyAPI sanitizeAntigravityDeclaration, commit 1e9aa8e8.
fn rename(object: &mut Map<String, Value>, from: &str, to: &str) {
    let Some(value) = object.remove(from).filter(|value| !value.is_null()) else { return };
    if object.get(to).is_none_or(Value::is_null) {
        object.insert(to.into(), value);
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

    // Decode numeric protobuf Schema.Type enums (1..7) to JSON Schema type strings. Reference: CLIProxyAPI 531aea15.
    if let Some(kind) = object.get("type").and_then(Value::as_u64).and_then(proto_schema_type) {
        object.insert("type".into(), Value::String(kind.into()));
    }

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
    if let Some(Value::Array(branches)) = object.remove("allOf") {
        for branch in branches {
            let Value::Object(mut branch) = visit(branch, root, usage, refs, count, depth + 1)? else { continue };
            if let Some(Value::Object(properties)) = branch.remove("properties") {
                let target = object.entry("properties").or_insert_with(|| Value::Object(Map::new()));
                if let Some(target) = target.as_object_mut() {
                    for (name, value) in properties {
                        target.entry(name).or_insert(value);
                    }
                }
            }
            if let Some(Value::Array(required)) = branch.remove("required") {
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
                if key == "description" {
                    if let Some(text) = value.as_str().filter(|text| !text.is_empty()) {
                        hint(object, text.to_string());
                    }
                } else {
                    object.entry(key).or_insert(value);
                }
            }
        }
    }

    if object.get("type").is_some_and(Value::is_array)
        && let Some(Value::Array(types)) = object.remove("type")
    {
        // A protobuf enum number names a type here as well, and a list of only null stays null. Reference:
        // CLIProxyAPI flattenTypeArrays and isArraySchemaTypeResult, commit 3390e40c.
        let mut names = types
            .into_iter()
            .filter_map(|value| match value {
                Value::String(name) => Some(name),
                Value::Number(code) => code.as_u64().and_then(proto_schema_type).map(String::from),
                _ => None,
            })
            .collect::<Vec<_>>();
        let nullable = names.iter().any(|name| name == "null");
        names.retain(|name| name != "null");
        names.dedup();
        // A schema with `items` or `properties` is projected onto the type they describe.
        let shaped = [("items", "array"), ("properties", "object")]
            .into_iter()
            .find(|(key, kind)| object.contains_key(*key) && names.iter().any(|name| name == kind))
            .and_then(|(_, kind)| names.iter().position(|name| name == kind));
        if let Some(at) = shaped {
            let kind = names.remove(at);
            names.insert(0, kind);
        }
        if nullable {
            object.insert("nullable".into(), Value::Bool(true));
        }
        if let Some(first) = names.first() {
            object.insert("type".into(), Value::String(first.clone()));
        } else if nullable {
            object.insert("type".into(), Value::String("null".into()));
        }
        if names.len() > 1 {
            hint(object, format!("Also allowed types: {}", names[1..].join(", ")));
        }
    }

    if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
        for value in properties.values_mut() {
            let taken = std::mem::take(value);
            *value = visit(taken, root, usage, refs, count, depth + 1)?;
        }
        object.entry("type").or_insert_with(|| Value::String("object".into()));
    }
    single_items(object, usage);
    if let Some(items) = object.get_mut("items") {
        let taken = std::mem::take(items);
        *items = visit(taken, root, usage, refs, count, depth + 1)?;
        object.entry("type").or_insert_with(|| Value::String("array".into()));
    } else if usage != Usage::Response
        && object.get("type").and_then(Value::as_str).is_some_and(|kind| kind.eq_ignore_ascii_case("array"))
    {
        object.insert("items".into(), serde_json::json!({"type":"string"}));
    }

    for key in ["anyOf", "oneOf"] {
        let Some(Value::Array(branches)) = object.remove(key) else { continue };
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
            if let Some(Value::Object(fields)) = variants.pop() {
                for (name, value) in fields {
                    if name == "description" {
                        if let Some(text) = value.as_str().filter(|text| !text.is_empty()) {
                            hint(object, text.to_string());
                        }
                    } else {
                        object.entry(name).or_insert(value);
                    }
                }
            }
        } else if !variants.is_empty() {
            object.insert(key.into(), Value::Array(variants));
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
        if usage == Usage::Response
            && !object.get("type").and_then(Value::as_str).is_some_and(|kind| kind.eq_ignore_ascii_case("boolean"))
        {
            // Google's Schema validator rejects null, empty, and whitespace-only enum members (`enum[N]: cannot be
            // empty`). Reference: CLIProxyAPI 54ed2ba2.
            let mut converted = Vec::new();
            let mut saw_empty = false;
            let mut saw_null = false;
            for value in enumeration.as_array().into_iter().flatten() {
                if value.is_null() {
                    saw_null = true;
                    continue;
                }
                let text = display(value);
                if text.trim().is_empty() {
                    saw_empty = true;
                    continue;
                }
                converted.push(Value::String(text));
            }
            if converted.is_empty() {
                if saw_empty {
                    object.entry("type").or_insert_with(|| Value::String("string".into()));
                    hint(object, "Allowed: \"\"".into());
                } else if saw_null {
                    object.entry("type").or_insert_with(|| Value::String("null".into()));
                }
                if saw_null {
                    object.insert("nullable".into(), Value::Bool(true));
                    hint(object, "(nullable)".into());
                }
            } else {
                object.insert("enum".into(), Value::Array(converted));
                if saw_empty {
                    hint(object, "Empty string \"\" allowed".into());
                }
                if saw_null {
                    object.insert("nullable".into(), Value::Bool(true));
                    hint(object, "(nullable)".into());
                }
            }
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
    // `required` keeps each name once and only names, and with `properties`, only names it defines. Reference:
    // CLIProxyAPI sanitizeJSONSchemaRequired and cleanupRequiredFields, commit 3390e40c.
    if object.get("required").is_some_and(Value::is_array)
        && let Some(Value::Array(mut required)) = object.remove("required")
    {
        let properties = object.get("properties").and_then(Value::as_object);
        let mut seen = std::collections::HashSet::new();
        required.retain(|name| {
            name.as_str().is_some_and(|name| {
                properties.is_none_or(|properties| properties.contains_key(name)) && seen.insert(name.to_string())
            })
        });
        if !required.is_empty() || properties.is_some() {
            object.insert("required".into(), Value::Array(required));
        }
    }
    Ok(schema)
}

/// Antigravity's `Schema.items` is always one schema object, so a Draft-07 tuple or a boolean `items` becomes one.
/// Reference: CLIProxyAPI normalizeNonObjectArrayItemsDoc, commit c9e6e2e3.
fn single_items(object: &mut Map<String, Value>, usage: Usage) {
    let placeholder =
        || if usage == Usage::Response { serde_json::json!({}) } else { serde_json::json!({"type":"string"}) };
    if object.get("items").is_none_or(Value::is_object) {
        return;
    }
    let items = match object.remove("items") {
        None => return,
        Some(Value::Array(branches)) => {
            let nullable = branches.iter().any(|branch| branch["type"] == "null");
            let mut unique = Vec::<Value>::new();
            for branch in branches {
                if branch["type"] != "null" && !unique.contains(&branch) {
                    unique.push(branch);
                }
            }
            let single = unique.len() == 1;
            let mut items = match unique.len() {
                0 => placeholder(),
                1 => unique.pop().expect("one branch"),
                _ => serde_json::json!({"anyOf":unique}),
            };
            if nullable && let Some(fields) = items.as_object_mut() {
                fields.insert("nullable".into(), Value::Bool(true));
                match fields.get("type").and_then(Value::as_str).filter(|_| single) {
                    Some(kind) => hint(fields, format!("Accepts: {kind} | null")),
                    None => hint(fields, "(nullable)".into()),
                }
            }
            items
        }
        Some(Value::Bool(true)) => serde_json::json!({}),
        Some(other) => {
            if other == false {
                let bounded =
                    object.get("prefixItems").and_then(Value::as_array).is_some_and(|items| !items.is_empty());
                hint(object, if bounded { "No additional items allowed" } else { "No items allowed" }.into());
            }
            placeholder()
        }
    };
    object.insert("items".into(), items);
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
    if !object.get("type").and_then(Value::as_str).is_some_and(|kind| kind.eq_ignore_ascii_case("object"))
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

fn proto_schema_type(code: u64) -> Option<&'static str> {
    match code {
        1 => Some("string"),
        2 => Some("number"),
        3 => Some("integer"),
        4 => Some("boolean"),
        5 => Some("array"),
        6 => Some("object"),
        7 => Some("null"),
        _ => None,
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
    fn claude_56_schemas_go_into_the_existing_instruction() {
        let mut body = json!({"system_instruction":{"parts":[{"text":"keep"}]},
            "generationConfig":{"responseJsonSchema":{"type":"object"},"responseMimeType":"application/json","temperature":0.2},
            "toolConfig":{"functionCallingConfig":{"mode":"VALIDATED","allowedFunctionNames":["call"]}}});
        private_request(&mut body, "claude-sonnet-5-6-high").unwrap();
        assert_eq!(body["generationConfig"], json!({"temperature":0.2}));
        assert_eq!(body["toolConfig"]["functionCallingConfig"], json!({"mode":"AUTO"}));
        assert_eq!(body["system_instruction"]["parts"][0]["text"], "keep");
        assert!(body["system_instruction"]["parts"][1]["text"].as_str().unwrap().contains("object"));
    }

    #[test]
    fn a_null_schema_does_not_shadow_the_real_one() {
        let schema = json!({"type":"object","properties":{"answer":{"type":"string"}}});
        let mut body = json!({"generationConfig":{"responseSchema":null,"responseJsonSchema":schema}});
        private_request(&mut body, "gemini-3-flash").unwrap();
        assert_eq!(body["generationConfig"]["responseSchema"]["properties"]["answer"]["type"], "string");
        assert!(body["generationConfig"].get("responseJsonSchema").is_none());
    }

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

    #[test]
    fn tuple_and_boolean_items_become_one_schema() {
        let schema = json!({"type":"object","properties":{
            "pair":{"type":"array","items":[{"type":"string"},{"type":"string"},{"type":"null"}]},
            "mixed":{"type":"array","items":[{"type":"string"},{"type":"integer"}]},
            "any":{"type":"array","items":true},
            "none":{"type":"array","items":false},
            "rest":{"type":"array","prefixItems":[{"type":"string"}],"items":false},
            "items":{"type":"string"}}});
        let mut body = json!({"tools":[{"functionDeclarations":[{"name":"t","parametersJsonSchema":schema}]}],
            "generationConfig":{"responseJsonSchema":{"type":"array","items":false}}});
        private_request(&mut body, "gemini-3-flash").unwrap();
        let properties = &body["tools"][0]["functionDeclarations"][0]["parameters"]["properties"];
        assert_eq!(
            properties["pair"]["items"],
            json!({"type":"string","nullable":true,"description":"Accepts: string | null"})
        );
        assert_eq!(properties["mixed"]["items"]["anyOf"], json!([{"type":"string"},{"type":"integer"}]));
        assert_eq!(properties["any"]["items"], json!({}));
        assert_eq!(properties["none"]["items"], json!({"type":"string"}));
        assert_eq!(properties["none"]["description"], "No items allowed");
        assert_eq!(properties["rest"]["description"], "No additional items allowed");
        // A property named `items` is user data, not a schema keyword.
        assert_eq!(properties["items"], json!({"type":"string"}));
        assert_eq!(body["generationConfig"]["responseSchema"]["items"], json!({}));
    }

    #[test]
    fn type_lists_required_names_and_parameter_spellings_are_cleaned() {
        // Reference: CLIProxyAPI 3390e40c and 1e9aa8e8.
        let schema = json!({"type":"object","properties":{
            "tags":{"type":[5,"null"],"items":{"type":1}},
            "nothing":{"type":["null"]},
            "either":{"type":["string","array"],"items":{"type":"string"}},
            "inner":{"type":"object","required":["a","a",7,null]}},
            "required":["tags","tags",3,"missing"]});
        let mut body = json!({"tools":[{"functionDeclarations":[
            {"name":"t","parameters":null,"parametersJsonSchema":schema},
            {"name":"kept","parameters":{"type":"object","properties":{"x":{"type":"string"}}},
                "parametersJsonSchema":{"type":"object","properties":{"y":{"type":"string"}}}},
            {"name":"none","parametersJsonSchema":null}]}]});
        private_request(&mut body, "gemini-3-flash").unwrap();
        let declarations = &body["tools"][0]["functionDeclarations"];
        let cleaned = &declarations[0]["parameters"];
        assert_eq!(cleaned["required"], json!(["tags"]));
        assert_eq!(cleaned["properties"]["tags"]["type"], "array");
        assert_eq!(cleaned["properties"]["tags"]["nullable"], true);
        assert_eq!(cleaned["properties"]["tags"]["items"]["type"], "string");
        assert_eq!(cleaned["properties"]["nothing"]["type"], "null");
        assert_eq!(cleaned["properties"]["either"]["type"], "array");
        assert_eq!(cleaned["properties"]["inner"]["required"], json!(["a"]));
        // The parameters a declaration already has stay, and a null schema adds nothing.
        assert!(declarations[1]["parameters"]["properties"]["x"].is_object());
        assert!(declarations[1].get("parametersJsonSchema").is_none());
        assert!(declarations[2].get("parameters").is_none() && declarations[2].get("parametersJsonSchema").is_none());
    }
}
