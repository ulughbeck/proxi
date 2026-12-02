use proxi::formats;
use proxi::ir::{Aggregate, Event, Format, Part, Role, Upstream};
use serde_json::{Value, json};

#[test]
fn client_tool_search_round_trips_discoveries_and_calls() {
    let body = json!({"tools":[{"type":"tool_search","execution":"client"}],"input":[
        {"role":"user","content":"find the right tool"},
        {"type":"tool_search_call","execution":"client","call_id":"search1","arguments":{"query":"files"}},
        {"type":"tool_search_output","call_id":"search1","tools":[{"type":"function","name":"read_file","parameters":{"type":"object"}}]}
    ]});
    let (translated, request) =
        formats::translate(Format::Responses, Upstream::Claude, &body, "claude-sonnet-4-6", None).unwrap();
    assert!(translated["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "read_file"));
    assert!(request.messages.iter().any(|message| message.role == Role::Assistant
        && message.parts.iter().any(|part| matches!(part,Part::ToolCall{name,..} if name=="tool_search"))));
    let mut renderer = formats::renderer(Format::Responses, "claude-sonnet-4-6", &request);
    let mut frames = Vec::new();
    renderer.push(&Event::ToolStart { key: 0, id: "search2".into(), name: "tool_search".into() }, &mut frames);
    renderer.push(&Event::ToolArgs { key: 0, delta: "{\"query\":\"files\"}".into() }, &mut frames);
    renderer.finish(&mut frames);
    let values = frames.iter().map(|frame| serde_json::from_str::<Value>(&frame.data).unwrap()).collect::<Vec<_>>();
    let done = values.iter().find(|value| value["type"] == "response.output_item.done").unwrap();
    assert_eq!(done["item"]["type"], "tool_search_call");
    assert_eq!(done["item"]["execution"], "client");
    assert_eq!(done["item"]["id"], "tsc_search2");
    assert_eq!(done["item"]["arguments"]["query"], "files");
    assert!(!values.iter().any(|value| value["type"] == "response.function_call_arguments.delta"));
    let mut aggregate = Aggregate::default();
    aggregate.push(&Event::ToolStart { key: 0, id: "search2".into(), name: "tool_search".into() });
    aggregate.push(&Event::ToolArgs { key: 0, delta: "{\"query\":\"files\"}".into() });
    let full = formats::render_full(Format::Responses, &aggregate, "claude-sonnet-4-6", &request);
    assert_eq!(full["output"][0]["type"], "tool_search_call");
}

#[test]
fn long_and_nonstandard_tool_names_have_stable_reversible_wire_names() {
    let name = format!("mcp.server.{}", "long-tool-name-".repeat(10));
    let body = json!({"tools":[{"type":"function","name":name,"parameters":{"type":"object"}}],"input":[{"role":"user","content":"question"}]});
    let (first, request) =
        formats::translate(Format::Responses, Upstream::Claude, &body, "claude-sonnet-4-6", None).unwrap();
    let (second, _) =
        formats::translate(Format::Responses, Upstream::Claude, &body, "claude-sonnet-4-6", None).unwrap();
    let wire = first["tools"][0]["name"].as_str().unwrap();
    assert!(wire.len() <= 64);
    assert_eq!(first["tools"], second["tools"]);
    let mut aggregate = Aggregate::default();
    aggregate.push(&Event::ToolStart { key: 0, id: "call".into(), name: wire.into() });
    let full = formats::render_full(Format::Responses, &aggregate, "claude-sonnet-4-6", &request);
    assert_eq!(full["output"][0]["name"], name);
}

#[test]
fn unsupported_hosted_tools_and_content_fail_before_translation() {
    for body in [
        json!({"tools":[{"type":"tool_search","execution":"server"}],"input":"question"}),
        json!({"input":[{"role":"user","content":[{"type":"input_file","file_id":"private-file"}]}]}),
        // Only OpenAI can read stored items, and dropping a reference would lose the conversation it stands for.
        json!({"input":[{"type":"item_reference","id":"msg_1"},{"role":"user","content":"go on"}]}),
    ] {
        assert!(formats::translate(Format::Responses, Upstream::Claude, &body, "claude-sonnet-4-6", None).is_err());
    }
}

#[test]
fn codex_history_from_gpt_tools_reaches_claude_without_them() {
    // Codex offers image generation on every turn and replays the images GPT made.
    let body = json!({"tools":[
        {"type":"image_generation","output_format":"png"},{"type":"file_search","vector_store_ids":["store"]},
        {"type":"function","name":"lookup","parameters":{"type":"object"}}
    ],"input":[
        {"role":"user","content":"draw a cat"},
        {"type":"image_generation_call","id":"ig_1","status":"completed","result":"aGVsbG8=","revised_prompt":"a tabby cat"},
        {"type":"code_interpreter_call","id":"ci_1","code":"1+1","outputs":[]},
        {"role":"user","content":"now a dog"}
    ]});
    let (sent, _) = formats::translate(Format::Responses, Upstream::Claude, &body, "claude-sonnet-4-6", None).unwrap();
    let tools: Vec<_> = sent["tools"].as_array().unwrap().iter().map(|tool| tool["name"].clone()).collect();
    assert_eq!(tools, [json!("lookup")]);
    let messages = sent["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "{sent}");
    assert_eq!(messages[1]["role"], "assistant");
    assert!(messages[1]["content"].to_string().contains("a tabby cat"), "{sent}");
    assert!(!sent.to_string().contains("aGVsbG8="), "{sent}");
}

#[test]
fn multiline_sse_data_survives_decode_and_encode() {
    let data = "{\n\"text\":\"hello\"\n}";
    let encoded = proxi::sse::frame(Some("event"), data);
    let mut decoder = proxi::sse::SseDecoder::default();
    let decoded = decoder.push(encoded.as_bytes());
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].data, data);
}

#[test]
fn a_tool_search_result_names_only_the_tools_it_found() {
    let body = json!({"tools":[{"type":"tool_search","execution":"client"},
        {"type":"function","name":"write_file","defer_loading":true,"parameters":{"type":"object"}},
        {"type":"function","name":"read_file","defer_loading":true,"parameters":{"type":"object"}}],"input":[
        {"role":"user","content":"find the right tool"},
        {"type":"tool_search_call","execution":"client","call_id":"search1","arguments":{"query":"read"}},
        {"type":"tool_search_output","call_id":"search1","tools":[{"type":"function","name":"read_file","parameters":{"type":"object"}}]}
    ]});
    let (_, request) =
        formats::translate(Format::Responses, Upstream::Claude, &body, "claude-sonnet-4-6", None).unwrap();
    let result = request
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .find_map(|part| match part {
            Part::ToolResult { content, .. } => Some(format!("{content:?}")),
            _ => None,
        })
        .unwrap();
    assert!(result.contains("read_file") && !result.contains("write_file"), "{result}");
}

#[test]
fn shortened_gateway_mcp_tools_stay_readable_and_distinct() {
    let prefix = "mcp__gateway__mcp_github-12345678-9abc-def0-1234-56789abcdef0-12345678_";
    let tools = [
        format!("{prefix}add-comment-to-pending-review"),
        format!("{prefix}create-branch"),
        format!("{prefix}get_file_contents"),
        // Another instance of the same server, with the same tool.
        "mcp__gateway__mcp_github-0b9e7c1d-1111-2222-3333-444455556666-89abcdef_create-branch".to_string(),
    ];
    let declared: Vec<_> =
        tools.iter().map(|name| json!({"name":name,"input_schema":{"type":"object","properties":{}}})).collect();
    let body = json!({"model":"m","max_tokens":100,"tools":declared,"messages":[{"role":"user","content":"q"}]});
    let (sent, request) = formats::translate(Format::Claude, Upstream::Responses, &body, "gpt-5.4", None).unwrap();
    let wire: Vec<_> = sent["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    assert_eq!(
        wire,
        [
            "mcp__github_add-comment-to-pending-review",
            "mcp__github_create-branch",
            "mcp__github_get_file_contents",
            "mcp__github_create-branch_1",
        ]
    );
    // The model's call for either instance comes back under the name the client declared.
    for (short, name) in wire.iter().zip(&tools) {
        let mut aggregate = Aggregate::default();
        aggregate.push(&Event::ToolStart { key: 0, id: "call".into(), name: (*short).into() });
        let full = formats::render_full(Format::Claude, &aggregate, "gpt-5.4", &request);
        assert_eq!(full["content"][0]["name"], *name);
    }
}

#[test]
fn a_short_mcp_name_keeps_its_server_after_cleaning() {
    let tools = ["mcp__my.server__search", "mcp__other.server__search"];
    let declared: Vec<_> =
        tools.iter().map(|name| json!({"name":name,"input_schema":{"type":"object","properties":{}}})).collect();
    let body = json!({"model":"m","max_tokens":100,"tools":declared,"messages":[{"role":"user","content":"q"}]});
    let (sent, request) = formats::translate(Format::Claude, Upstream::Responses, &body, "gpt-5.4", None).unwrap();
    let wire: Vec<_> = sent["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    assert_eq!(wire, ["mcp__my_server__search", "mcp__other_server__search"]);
    assert_eq!(request.tool_names["mcp__my_server__search"], tools[0]);
}

#[test]
fn claude_thinking_display_decides_whether_another_model_shows_its_thoughts() {
    let request = |display: &str| {
        json!({"model":"m","max_tokens":4096,"thinking":{"type":"adaptive","display":display},
            "messages":[{"role":"user","content":"question"}]})
    };
    for (display, include) in [("summarized", true), ("updates", true), ("omitted", false)] {
        let (wire, _) =
            formats::translate(Format::Claude, Upstream::Gemini, &request(display), "gemini-3-flash", None).unwrap();
        assert_eq!(wire["generationConfig"]["thinkingConfig"]["includeThoughts"], include, "{display}");
    }
    let (wire, _) =
        formats::translate(Format::Claude, Upstream::Responses, &request("updates"), "gpt-5.4", None).unwrap();
    assert_eq!(wire["reasoning"]["summary"], "auto");
    // Display without thinking turned on means nothing.
    let off = json!({"model":"m","max_tokens":4096,"thinking":{"type":"disabled","display":"summarized"},
        "messages":[{"role":"user","content":"question"}]});
    let (wire, _) = formats::translate(Format::Claude, Upstream::Gemini, &off, "gemini-3-flash", None).unwrap();
    assert!(wire["generationConfig"]["thinkingConfig"].get("includeThoughts").is_none(), "{wire}");
}
