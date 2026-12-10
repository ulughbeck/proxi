//! Constraints a client sends survive translation or fail with a clear error, and streamed output keeps its
//! structure across formats.

use proxi::formats::{self, Frame};
use proxi::ir::{Aggregate, Event, Finish, Format, Request, Upstream};
use proxi::sse::SseEvent;
use serde_json::{Value, json};

fn translate(source: Format, target: Upstream, body: Value, model: &str) -> proxi::Result<(Value, Request)> {
    formats::translate(source, target, &body, model, None)
}

fn values(frames: &[Frame]) -> Vec<Value> {
    frames.iter().filter_map(|frame| serde_json::from_str(&frame.data).ok()).collect()
}

fn render(format: Format, request: &Request, events: &[Event]) -> Vec<Value> {
    let mut renderer = formats::renderer(format, "model", request);
    let mut frames = Vec::new();
    for event in events {
        renderer.push(event, &mut frames);
    }
    renderer.finish(&mut frames);
    values(&frames)
}

fn parse(format: Upstream, events: &[Value]) -> Vec<Event> {
    let mut parser = formats::parser(format);
    let mut out = Vec::new();
    for event in events {
        parser.feed(&SseEvent { event: event["type"].as_str().map(String::from), data: event.to_string() }, &mut out);
    }
    out
}

#[test]
fn tool_choice_none_keeps_tools_declared_for_claude() {
    let body = json!({"model":"m","tool_choice":"none","reasoning_effort":"high",
    "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}],
    "messages":[
        {"role":"user","content":"question"},
        {"role":"assistant","tool_calls":[{"id":"call1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"call1","content":"answer"},
        {"role":"user","content":"summarize without tools"}
    ]});
    for model in ["claude-sonnet-4-6", "claude-opus-5-5"] {
        let (claude, _) = translate(Format::Chat, Upstream::Claude, body.clone(), model).unwrap();
        assert_eq!(claude["tools"][0]["name"], "lookup", "{model}");
        assert_eq!(claude["tool_choice"], json!({"type":"none"}), "{model}");
    }
}

#[test]
fn a_forced_choice_follows_its_tool_to_the_wire_name_and_back() {
    let body = json!({"model":"m","tool_choice":{"type":"function","name":"read","namespace":"files"},
        "tools":[{"type":"namespace","name":"files","tools":[{"type":"function","name":"read","parameters":{"type":"object"}}]}],
        "input":"read it"});
    let (claude, request) = translate(Format::Responses, Upstream::Claude, body.clone(), "claude-sonnet-4-6").unwrap();
    assert_eq!(claude["tools"][0]["name"], "files__read");
    assert_eq!(claude["tool_choice"]["name"], "files__read");
    let echoed = formats::render_full(Format::Responses, &Aggregate::default(), "m", &request);
    assert_eq!(echoed["tool_choice"], json!({"type":"function","name":"read","namespace":"files"}));

    let mut undeclared = body.clone();
    undeclared["tool_choice"] = json!({"type":"function","name":"write","namespace":"files"});
    assert!(translate(Format::Responses, Upstream::Claude, undeclared, "claude-sonnet-4-6").is_err());
    // An allowed list naming a namespaced tool by its own name keeps every tool rather than losing it.
    let mut allowed = body;
    allowed["tool_choice"] = json!({"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"read"}]});
    let (claude, _) = translate(Format::Responses, Upstream::Claude, allowed, "claude-sonnet-4-6").unwrap();
    assert_eq!(claude["tools"][0]["name"], "files__read");
    assert_eq!(claude["tool_choice"]["type"], "auto");

    let custom = json!({"model":"m","tool_choice":{"type":"custom","name":"apply_patch"},
        "tools":[{"type":"custom","name":"apply_patch"}],"input":"patch"});
    let (claude, request) = translate(Format::Responses, Upstream::Claude, custom, "claude-sonnet-4-6").unwrap();
    assert_eq!(claude["tool_choice"]["name"], "apply_patch");
    let back = formats::build(Upstream::Responses, &request, "gpt-5.4");
    assert_eq!(back["tool_choice"], json!({"type":"custom","name":"apply_patch"}));
}

#[test]
fn claude_code_quota_probes_fit_the_openai_api() {
    // Claude Code checks its quota with a one-token request, below the API's minimum of 16.
    let probe = json!({"model":"m","max_tokens":1,"messages":[{"role":"user","content":"quota"}]});
    let (sent, _) = translate(Format::Claude, Upstream::Responses, probe, "gpt-5.4").unwrap();
    assert_eq!(sent["max_output_tokens"], 16);
    assert!(sent.get("service_tier").is_none());
    // Its fast mode is OpenAI's priority processing.
    let fast = json!({"model":"m","max_tokens":100,"speed":"fast","messages":[{"role":"user","content":"q"}]});
    let (sent, _) = translate(Format::Claude, Upstream::Responses, fast, "gpt-5.4").unwrap();
    assert_eq!(sent["service_tier"], "priority");
}

#[test]
fn a_codex_output_schema_is_fitted_to_what_claude_enforces() {
    let schema = json!({"type":"object","properties":{
        "name":{"type":"string","description":"Who","minLength":2,"format":"email"},
        "age":{"type":"integer","minimum":0},
        "tags":{"type":"array","items":{"type":"string","pattern":"^[a-z]+$"},"minItems":2},
        "kind":{"oneOf":[{"type":"string","enum":["a","b"]},{"type":"object","properties":{"x":{"type":"number"}}}]}
    },"required":["name"]});
    let body = json!({"model":"m","input":"q","text":{"format":{"type":"json_schema","name":"out","strict":true,"schema":schema}}});
    let (claude, _) = translate(Format::Responses, Upstream::Claude, body, "claude-sonnet-4-6").unwrap();
    let fitted = &claude["output_config"]["format"]["schema"];
    assert_eq!(fitted["additionalProperties"], false);
    assert_eq!(fitted["required"], json!(["name"]));
    let properties = &fitted["properties"];
    assert_eq!(properties["name"]["format"], "email");
    assert_eq!(properties["name"]["description"], "Who\n\n{minLength: 2}");
    assert_eq!(properties["age"], json!({"type":"integer","description":"{minimum: 0}"}));
    assert_eq!(properties["tags"]["description"], "{minItems: 2}");
    assert_eq!(properties["tags"]["items"]["description"], "{pattern: \"^[a-z]+$\"}");
    assert!(properties["kind"].get("oneOf").is_none());
    assert_eq!(properties["kind"]["anyOf"][0]["enum"], json!(["a", "b"]));
    assert_eq!(properties["kind"]["anyOf"][1]["additionalProperties"], false);
}

#[test]
fn output_constraints_survive_or_are_rejected() {
    let schema =
        json!({"type":"object","properties":{"a":{"type":"string"}},"required":["a"],"additionalProperties":false});
    let claude = json!({"model":"m","max_tokens":100,"output_config":{"format":{"type":"json_schema","schema":schema}},
        "messages":[{"role":"user","content":"q"}]});
    let (responses, _) = translate(Format::Claude, Upstream::Responses, claude, "gpt-5.4").unwrap();
    assert_eq!(responses["text"]["format"]["schema"], schema);
    assert_eq!(responses["text"]["format"]["strict"], true);
    // Claude Code's session-title schema leaves its property optional, which OpenAI's strict mode refuses.
    for loose in [
        json!({"type":"object","properties":{"title":{"type":"string"}}}),
        json!({"type":"object","properties":{"title":{"type":"string"}},"required":["title"]}),
        json!({"type":"object","properties":{"a":{"type":"array","items":{"type":"object","properties":{"b":{"type":"string"}},
            "additionalProperties":false}}},"required":["a"],"additionalProperties":false}),
    ] {
        let claude = json!({"model":"m","max_tokens":100,"output_config":{"format":{"type":"json_schema","schema":loose}},
            "messages":[{"role":"user","content":"q"}]});
        let (responses, _) = translate(Format::Claude, Upstream::Responses, claude, "gpt-5.4").unwrap();
        assert_eq!(responses["text"]["format"]["strict"], false, "{loose}");
        assert_eq!(responses["text"]["format"]["schema"], loose);
    }

    let json_object =
        json!({"model":"m","response_format":{"type":"json_object"},"messages":[{"role":"user","content":"q"}]});
    // Claude cannot ask for any JSON object, so JSON mode becomes an instruction.
    let (claude, _) = translate(Format::Chat, Upstream::Claude, json_object.clone(), "claude-sonnet-4-6").unwrap();
    assert!(claude.get("output_config").is_none());
    assert!(claude["system"].to_string().contains("valid JSON object"), "{claude}");
    assert!(translate(Format::Chat, Upstream::Responses, json_object, "gpt-5.4").is_ok());

    let strict = json!({"model":"m","messages":[{"role":"user","content":"q"}],"tools":[
        {"type":"function","function":{"name":"exact","strict":true,"parameters":schema}},
        {"type":"function","function":{"name":"loose","parameters":{"type":"object"}}}
    ]});
    let (responses, _) = translate(Format::Chat, Upstream::Responses, strict.clone(), "gpt-5.4").unwrap();
    assert_eq!(responses["tools"][0]["strict"], true);
    assert_eq!(responses["tools"][1]["strict"], false);
    let (claude, _) = translate(Format::Chat, Upstream::Claude, strict, "claude-sonnet-4-6").unwrap();
    assert_eq!(claude["tools"][0]["strict"], true);
    assert!(claude["tools"][1].get("strict").is_none());

    let many = json!({"model":"m","n":2,"messages":[{"role":"user","content":"q"}]});
    assert!(translate(Format::Chat, Upstream::Responses, many, "gpt-5.4").is_err());
    let one = json!({"model":"m","n":1,"messages":[{"role":"user","content":"q"}]});
    assert!(translate(Format::Chat, Upstream::Claude, one, "claude-sonnet-4-6").is_ok());

    let image = json!({"model":"m","messages":[
        {"role":"user","content":"draw"},
        {"role":"assistant","content":[{"type":"image_url","image_url":{"url":"https://example.invalid/a.png"}}]},
        {"role":"user","content":"again"}
    ]});
    for target in [Upstream::Claude, Upstream::Responses] {
        assert!(translate(Format::Chat, target, image.clone(), "claude-sonnet-4-6").is_err());
    }
}

#[test]
fn interleaved_tool_arguments_reach_their_own_call() {
    let events = [
        Event::ToolStart { key: 1, id: "a".into(), name: "first".into() },
        Event::ToolStart { key: 2, id: "b".into(), name: "second".into() },
        Event::ToolArgs { key: 1, delta: "{\"x\":".into() },
        Event::ToolArgs { key: 2, delta: "{\"y\":2}".into() },
        Event::ToolArgs { key: 1, delta: "1}".into() },
        Event::ToolEnd { key: 2 },
        Event::ToolEnd { key: 1 },
    ];
    let request = Request::default();

    let claude = render(Format::Claude, &request, &events);
    let mut inputs = std::collections::BTreeMap::<u64, String>::new();
    for value in &claude {
        if value["type"] == "content_block_delta" {
            inputs
                .entry(value["index"].as_u64().unwrap())
                .or_default()
                .push_str(value["delta"]["partial_json"].as_str().unwrap());
        }
    }
    assert_eq!(inputs.into_values().collect::<Vec<_>>(), ["{\"x\":1}", "{\"y\":2}"]);
    let stops = claude.iter().filter(|value| value["type"] == "content_block_stop").count();
    assert_eq!(stops, 2);

    let responses = render(Format::Responses, &request, &events);
    let output = &responses.last().unwrap()["response"]["output"];
    assert_eq!(output[0]["arguments"], "{\"x\":1}");
    assert_eq!(output[1]["arguments"], "{\"y\":2}");
    let added: Vec<u64> = responses
        .iter()
        .filter(|value| value["type"] == "response.output_item.added")
        .map(|value| value["output_index"].as_u64().unwrap())
        .collect();
    assert_eq!(added, [0, 1]);
}

#[test]
fn refusals_from_responses_reach_every_client() {
    let streamed = parse(
        Upstream::Responses,
        &[
            json!({"type":"response.created","response":{"id":"r"}}),
            json!({"type":"response.refusal.delta","output_index":0,"delta":"I can't help with that."}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","content":[{"type":"refusal","refusal":"I can't help with that."}]}}),
            json!({"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1}}}),
        ],
    );
    let full = formats::full_to_events(
        Upstream::Responses,
        &json!({"output":[{"type":"message","content":[{"type":"refusal","refusal":"I can't help with that."}]}]}),
    );
    for events in [streamed, full] {
        let mut aggregate = Aggregate::default();
        events.iter().for_each(|event| aggregate.push(event));
        assert_eq!(aggregate.refusal_text(), "I can't help with that.");
        let request = Request::default();
        let chat = formats::render_full(Format::Chat, &aggregate, "m", &request);
        assert_eq!(chat["choices"][0]["message"]["refusal"], "I can't help with that.");
        let claude = formats::render_full(Format::Claude, &aggregate, "m", &request);
        assert_eq!(claude["stop_reason"], "refusal");
        assert_eq!(claude["content"][0]["text"], "I can't help with that.");
        let responses = formats::render_full(Format::Responses, &aggregate, "m", &request);
        assert_eq!(responses["output"][0]["content"][0], json!({"type":"refusal","refusal":"I can't help with that."}));
    }
    let frames = render(Format::Chat, &Request::default(), &[Event::Refusal("no".into())]);
    assert_eq!(frames[0]["choices"][0]["delta"]["refusal"], "no");
}

#[test]
fn claude_pause_and_context_exhaustion_keep_their_meaning() {
    let stop = |reason: &str| {
        parse(
            Upstream::Claude,
            &[
                json!({"type":"message_start","message":{"id":"m","usage":{"input_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":1}}),
            ],
        )
    };
    let request = Request::default();
    let paused = render(Format::Responses, &request, &stop("pause_turn"));
    let last = &paused.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    assert_eq!(last["response"]["end_turn"], false);

    let exceeded = render(Format::Responses, &request, &stop("model_context_window_exceeded"));
    let last = &exceeded.last().unwrap();
    assert_eq!(last["type"], "response.incomplete");
    assert_eq!(last["response"]["incomplete_details"]["reason"], "max_output_tokens");
    assert_eq!(last["response"]["usage"]["output_tokens"], 1);
    assert_eq!(last["response"]["output"][0]["content"][0]["text"], "partial");

    let chat = render(Format::Chat, &request, &stop("model_context_window_exceeded"));
    let finish = chat.iter().find_map(|value| value["choices"][0]["finish_reason"].as_str().map(String::from));
    assert_eq!(finish.as_deref(), Some("length"));
    assert!(stop("refusal").iter().any(|event| matches!(event, Event::Finish(Finish::Filter))));
}

#[test]
fn an_input_too_long_for_the_model_reads_as_one_in_every_format() {
    let claude = "prompt is too long: 210000 tokens > 200000 maximum";
    let openai = "Your input exceeds the context window of this model. Please adjust your input and try again.";
    let google_paren = "The input token count (250000) exceeds the maximum number of tokens allowed (200000).";
    let google_plain = "The input token count exceeds the maximum number of tokens allowed.";
    let output_limit = "The output token count (9000) exceeds the maximum number of tokens allowed (8192).";
    for format in [Format::Chat, Format::Responses] {
        assert_eq!(formats::error_body(format, 400, claude)["error"]["code"], "context_length_exceeded");
        assert_eq!(formats::error_body(format, 400, google_paren)["error"]["code"], "context_length_exceeded");
        assert_eq!(formats::error_body(format, 400, google_plain)["error"]["code"], "context_length_exceeded");
        assert_eq!(formats::error_body(format, 400, output_limit)["error"]["code"], 400);
        assert_eq!(formats::error_body(format, 400, "bad tool")["error"]["code"], 400);
    }
    let message = formats::error_body(Format::Claude, 400, openai)["error"]["message"].as_str().unwrap().to_string();
    assert!(message.starts_with("prompt is too long: Your input"), "{message}");
    assert_eq!(formats::error_body(Format::Claude, 400, claude)["error"]["message"], claude);
    let upper = "Prompt is too long: The input token count (250000) exceeds the maximum.";
    assert_eq!(formats::error_body(Format::Claude, 400, upper)["error"]["message"], upper);
    for google in [google_paren, google_plain] {
        let message =
            formats::error_body(Format::Claude, 400, google)["error"]["message"].as_str().unwrap().to_string();
        assert_eq!(message, format!("prompt is too long: {google}"));
        // Non-4xx errors are never rewritten as context overflow.
        assert_eq!(formats::error_body(Format::Claude, 500, google)["error"]["message"], google);
    }
    assert_eq!(formats::error_body(Format::Claude, 400, output_limit)["error"]["message"], output_limit);
    let failed =
        render(Format::Responses, &Request::default(), &[Event::Error { status: 400, message: claude.into() }]);
    assert_eq!(failed.last().unwrap()["response"]["error"]["code"], "context_length_exceeded");
}

#[test]
fn translated_claude_requests_mark_the_stable_prefix_for_caching() {
    let body = json!({"model":"m","messages":[
        {"role":"system","content":"be brief"},
        {"role":"user","content":"question"},
        {"role":"assistant","content":"answer"},
        {"role":"user","content":[{"type":"text","text":"follow"},{"type":"text","text":"up"}]}
    ],"tools":[
        {"type":"function","function":{"name":"a","parameters":{"type":"object"}}},
        {"type":"function","function":{"name":"b","parameters":{"type":"object"}}}
    ]});
    let (claude, _) = translate(Format::Chat, Upstream::Claude, body, "claude-sonnet-4-6").unwrap();
    let ephemeral = json!({"type":"ephemeral"});
    assert!(claude["tools"][0].get("cache_control").is_none());
    assert_eq!(claude["tools"][1]["cache_control"], ephemeral);
    assert_eq!(claude["system"][0]["cache_control"], ephemeral);
    let last = claude["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["content"][1]["cache_control"], ephemeral);
    assert!(last["content"][0].get("cache_control").is_none());
    assert_eq!(claude.to_string().matches("cache_control").count(), 3);
}

#[test]
fn blank_text_never_reaches_claude() {
    let body = json!({"model":"m","messages":[
        {"role":"system","content":" \n "},
        {"role":"user","content":"question"},
        {"role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"run","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"c1","content":"  "}
    ]});
    let (claude, _) = translate(Format::Chat, Upstream::Claude, body, "claude-sonnet-4-6").unwrap();
    // Claude rejects blank text blocks, so a blank system prompt must not be sent to carry a cache breakpoint.
    assert!(claude.get("system").is_none() && claude.get("tools").is_none(), "{claude}");
    let result = &claude["messages"][2]["content"][0];
    assert_eq!(result["type"], "tool_result", "{claude}");
    assert!(!result.to_string().contains("\"text\""), "{claude}");
}

#[test]
fn chat_tool_calls_without_arguments_stay_well_formed() {
    let frames =
        render(Format::Chat, &Request::default(), &[Event::ToolStart { key: 0, id: "c".into(), name: "now".into() }]);
    let arguments: String = frames
        .iter()
        .filter_map(|value| value["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str())
        .collect();
    assert_eq!(arguments, "{}");
}

#[test]
fn later_system_messages_keep_their_place() {
    let body = json!({"model":"m","messages":[
        {"role":"system","content":"leading"},
        {"role":"user","content":"first"},
        {"role":"assistant","content":"reply"},
        {"role":"developer","content":"switch to French"},
        {"role":"user","content":"second"}
    ]});
    let (responses, _) = translate(Format::Chat, Upstream::Responses, body.clone(), "gpt-5.4").unwrap();
    let roles: Vec<&str> =
        responses["input"].as_array().unwrap().iter().map(|item| item["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["developer", "user", "assistant", "developer", "user"]);
    assert_eq!(responses["input"][3]["content"][0]["text"], "switch to French");

    let (claude, _) = translate(Format::Chat, Upstream::Claude, body.clone(), "claude-sonnet-4-6").unwrap();
    assert_eq!(claude["system"].as_array().unwrap().len(), 1);
    let last = &claude["messages"][2];
    assert_eq!(last["role"], "user");
    assert!(last["content"][0]["text"].as_str().unwrap().contains("switch to French"));
    assert_eq!(last["content"][1]["text"], "second");
}

#[test]
fn a_reminder_before_tool_results_leaves_them_first() {
    let body = json!({"model":"m","input":[
        {"role":"user","content":"go"},
        {"type":"function_call","call_id":"c1","name":"run","arguments":"{}"},
        {"role":"developer","content":"approval granted"},
        {"type":"function_call_output","call_id":"c1","output":"done"}
    ],"tools":[{"type":"function","name":"run","parameters":{"type":"object"}}]});
    let (claude, _) = translate(Format::Responses, Upstream::Claude, body, "claude-sonnet-4-6").unwrap();
    let last = &claude["messages"][2];
    assert_eq!(last["content"][0]["type"], "tool_result");
    assert!(last["content"][1]["text"].as_str().unwrap().contains("approval granted"));
}

#[test]
fn generated_images_survive_streamed_and_full_responses_upstreams() {
    let item = json!({"type":"image_generation_call","result":"encoded-image","output_format":"png"});
    let events = parse(
        Upstream::Responses,
        &[
            json!({"type":"response.created","response":{"id":"r"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{}}),
        ],
    );
    let mut aggregate = Aggregate::default();
    events.iter().for_each(|event| aggregate.push(event));
    let chat = formats::render_full(Format::Chat, &aggregate, "m", &Request::default());
    assert_eq!(chat["choices"][0]["message"]["images"][0]["image_url"]["url"], "data:image/png;base64,encoded-image");
    let full = formats::full_to_events(Upstream::Responses, &json!({"output":[item]}));
    assert!(full.iter().any(|event| matches!(event, Event::Image { data, .. } if data == "encoded-image")));
}

#[test]
fn a_schema_with_a_root_union_becomes_one_object_for_claude() {
    // Codex desktop's automation tool takes one of two argument shapes.
    let body = json!({"model":"m","input":"schedule it","tools":[{"type":"function","name":"automation_update",
        "parameters":{"anyOf":[
            {"type":"object","properties":{"id":{"type":"string"},"prompt":{"type":"string"}},"required":["id"]},
            {"type":"object","properties":{"name":{"type":"string"}},"required":["name"]},
            {"type":"string"}
        ]}},
        {"type":"function","name":"both","parameters":{"type":"object","properties":{"a":{"type":"string"}},
            "allOf":[{"properties":{"b":{"type":"number"}},"required":["b"]}]}}]});
    let (claude, _) = translate(Format::Responses, Upstream::Claude, body, "claude-sonnet-4-6").unwrap();
    assert_eq!(
        claude["tools"][0]["input_schema"],
        json!({"type":"object","properties":{"id":{"type":"string"},"prompt":{"type":"string"},"name":{"type":"string"}}})
    );
    assert_eq!(
        claude["tools"][1]["input_schema"],
        json!({"type":"object","properties":{"a":{"type":"string"},"b":{"type":"number"}},"required":["b"]})
    );
}

#[test]
fn tool_calls_and_results_are_paired_before_they_reach_either_upstream() {
    // A session that died while `slow` ran, then a result whose call a rewind removed, then a turn that ends in a call.
    let body = json!({"model":"m","tools":[{"type":"function","name":"slow","parameters":{"type":"object"}}],"input":[
        {"role":"user","content":"start"},
        {"type":"function_call","call_id":"call_a","name":"slow","arguments":"{}"},
        {"type":"function_call","call_id":"call_b","name":"slow","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_b","output":"b done"},
        {"role":"user","content":"never mind"},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]},
        {"type":"function_call_output","call_id":"call_gone","output":"late output"},
        {"role":"user","content":"again"},
        {"type":"function_call","call_id":"call_c","name":"slow","arguments":"{}"}
    ]});
    let (claude, _) = translate(Format::Responses, Upstream::Claude, body.clone(), "claude-sonnet-4-6").unwrap();
    let messages = claude["messages"].as_array().unwrap();
    let kinds = |message: &Value| -> Vec<String> {
        message["content"].as_array().unwrap().iter().map(|block| block["type"].as_str().unwrap().into()).collect()
    };
    assert_eq!(kinds(&messages[1]), ["tool_use", "tool_use"]);
    assert_eq!(kinds(&messages[2]), ["tool_result", "tool_result", "text"]);
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_b");
    assert_eq!(messages[2]["content"][1]["tool_use_id"], "call_a");
    assert_eq!(messages[2]["content"][1]["is_error"], true);
    assert_eq!(kinds(&messages[4]), ["text", "text"]);
    assert_eq!(messages[4]["content"][0]["text"], "late output");
    assert_eq!(messages.last().unwrap()["content"][0]["tool_use_id"], "call_c");

    let chat = json!({"model":"m","messages":[
        {"role":"user","content":"start"},
        {"role":"assistant","tool_calls":[{"id":"call_a","type":"function","function":{"name":"slow","arguments":"{}"}}]},
        {"role":"user","content":"never mind"},
        {"role":"tool","tool_call_id":"call_gone","content":"late output"}
    ]});
    let (responses, _) = translate(Format::Chat, Upstream::Responses, chat, "gpt-5.4").unwrap();
    let items = responses["input"].as_array().unwrap();
    let outputs: Vec<_> = items.iter().filter(|item| item["type"] == "function_call_output").collect();
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0]["call_id"], "call_a");
    assert!(responses["input"].to_string().contains("late output"));
}

#[test]
fn late_chat_tool_results_reach_responses_as_results_when_their_ids_are_unambiguous() {
    let lookup = |id: &str| json!({"id":id,"type":"function","function":{"name":"lookup","arguments":"{}"}});
    let chat = json!({"model":"m",
    "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}},
        {"type":"custom","custom":{"name":"apply_patch"}}],
    "messages":[
        {"role":"user","content":"start"},
        {"role":"assistant","tool_calls":[lookup("call_1"),
            {"id":"call_c","type":"custom","custom":{"name":"apply_patch","input":"*** Begin Patch"}}]},
        {"role":"user","content":"while those run"},
        {"role":"assistant","tool_calls":[lookup("call_2"), lookup("call_r")]},
        {"role":"tool","tool_call_id":"call_2","content":"two"},
        {"role":"tool","tool_call_id":"call_c","content":"patched"},
        {"role":"tool","tool_call_id":"call_1","content":"one"},
        {"role":"user","content":"go on"},
        // A reused ID is answered only within its own batch.
        {"role":"assistant","tool_calls":[lookup("call_r")]},
        {"role":"tool","tool_call_id":"call_r","content":"r"}
    ]});
    let (responses, _) = translate(Format::Chat, Upstream::Responses, chat, "gpt-5.4").unwrap();
    let outputs: Vec<(String, String, String)> = responses["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"].as_str().is_some_and(|kind| kind.ends_with("_output")))
        .map(|item| {
            let output = item["output"].as_str().map_or_else(|| item["output"].to_string(), String::from);
            (item["type"].as_str().unwrap().into(), item["call_id"].as_str().unwrap().into(), output)
        })
        .collect();
    let kinds: Vec<_> = outputs.iter().map(|(kind, id, _)| (kind.as_str(), id.as_str())).collect();
    assert_eq!(
        kinds,
        [
            ("function_call_output", "call_2"),
            ("custom_tool_call_output", "call_c"),
            ("function_call_output", "call_1"),
            ("function_call_output", "call_r"),
            ("function_call_output", "call_r"),
        ]
    );
    assert_eq!(outputs[1].2, "patched");
    assert_eq!(outputs[2].2, "one");
    // The first call_r was never answered in its batch, so it is closed as interrupted; the second keeps its result.
    assert!(outputs[3].2.contains("interrupted"), "{}", outputs[3].2);
    assert_eq!(outputs[4].2, "r");
    // No real result was flattened into user text.
    let user = responses["input"].as_array().unwrap().iter().filter(|item| item["role"] == "user").count();
    assert_eq!(user, 3, "{}", responses["input"]);
}

#[test]
fn an_assistant_turn_of_only_tool_calls_keeps_an_empty_content_string_for_chat_upstreams() {
    let body = json!({"model":"m","max_tokens":64,"tools":[{"name":"lookup","input_schema":{"type":"object"}}],"messages":[
        {"role":"user","content":"go"},
        {"role":"assistant","content":[{"type":"tool_use","id":"call_a","name":"lookup","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_a","content":"done"}]}
    ]});
    let (chat, _) = translate(Format::Claude, Upstream::Chat, body, "gpt-5.4").unwrap();
    let assistant = &chat["messages"][1];
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(assistant["content"], "");
    assert_eq!(assistant["tool_calls"][0]["id"], "call_a");
}

#[test]
fn claude_code_tool_search_history_reaches_gpt_with_every_tool_offered() {
    let body = json!({"model":"m","max_tokens":1024,"tools":[
        {"name":"ToolSearch","description":"Find tools","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},
        {"name":"mcp__docs__fetch","description":"Fetch a page","input_schema":{"type":"object","properties":{"url":{"type":"string"}}},"defer_loading":true}
    ],"messages":[
        {"role":"user","content":"read the docs"},
        {"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"ToolSearch","input":{"query":"docs"}}]},
        {"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"tool_reference","tool_name":"mcp__docs__fetch"}]},
            {"type":"tool_addition","tool":{"type":"tool_reference","name":"mcp__docs__fetch"}}
        ]},
        {"role":"assistant","content":[{"type":"tool_use","id":"toolu_2","name":"mcp__docs__fetch","input":{"url":"https://docs.rs"}}]},
        {"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_2","content":"the page"},
            {"type":"tool_removal","tool":{"type":"tool_reference","name":"mcp__docs__fetch"}}
        ]}
    ]});
    let (responses, _) = translate(Format::Claude, Upstream::Responses, body, "gpt-5.4").unwrap();
    let names: Vec<_> = responses["tools"].as_array().unwrap().iter().map(|tool| tool["name"].clone()).collect();
    assert_eq!(names, [json!("ToolSearch"), json!("mcp__docs__fetch")]);
    let outputs: Vec<_> =
        responses["input"].as_array().unwrap().iter().filter(|item| item["type"] == "function_call_output").collect();
    assert_eq!(outputs[0]["output"], "Loaded the mcp__docs__fetch tool; it can be called now.");
    assert_eq!(outputs[1]["output"], "the page");
    assert!(!responses.to_string().contains("tool_addition") && !responses.to_string().contains("tool_removal"));
}

#[test]
fn allowed_tools_and_hosted_tool_choices_reach_claude() {
    let tools = json!([
        {"type":"function","function":{"name":"read","parameters":{"type":"object"}}},
        {"type":"function","function":{"name":"write","parameters":{"type":"object"}}}
    ]);
    let body = json!({"model":"m","tools":tools,"messages":[{"role":"user","content":"q"}],
        "tool_choice":{"type":"allowed_tools","allowed_tools":{"mode":"required","tools":[{"type":"function","function":{"name":"read"}}]}}});
    let (claude, _) = translate(Format::Chat, Upstream::Claude, body, "claude-sonnet-4-6").unwrap();
    assert_eq!(claude["tools"].as_array().unwrap().len(), 1);
    assert_eq!(claude["tools"][0]["name"], "read");
    assert_eq!(claude["tool_choice"]["type"], "any");

    let body = json!({"model":"m","input":"q","tools":[{"type":"web_search_preview"}],"tool_choice":{"type":"web_search_preview"}});
    let (claude, _) = translate(Format::Responses, Upstream::Claude, body, "claude-sonnet-4-6").unwrap();
    assert_eq!(claude["tool_choice"], json!({"type":"tool","name":"web_search"}));
}

#[test]
fn claude_code_requests_reach_gpt_without_their_billing_line_and_with_named_files() {
    let body = json!({"model":"m","max_tokens":100,"system":[
        {"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.280.abc; cc_entrypoint=cli;"},
        {"type":"text","text":"You are Claude Code."}],
        "messages":[{"role":"user","content":[{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"JVBER"}},
            {"type":"text","text":"summarize"}]}]});
    let (sent, _) = translate(Format::Claude, Upstream::Responses, body, "gpt-5.4").unwrap();
    assert!(!sent.to_string().contains("billing-header"), "{sent}");
    assert!(sent.to_string().contains("You are Claude Code."));
    let file = &sent["input"][1]["content"][0];
    assert_eq!(file["type"], "input_file");
    assert_eq!(file["filename"], "document.pdf");
}

#[test]
fn tools_declared_in_the_middle_of_a_claude_code_conversation_reach_every_target() {
    let definition = json!({"name":"SubagentHandback","description":"Deliver the report",
        "input_schema":{"type":"object","properties":{"summary":{"type":"string"}},"required":["summary"]}});
    let body = json!({"model":"m","max_tokens":1024,"tools":[
        {"name":"Read","description":"Read a file","input_schema":{"type":"object","properties":{"path":{"type":"string"}}}},
        {"name":"SubagentHandback","description":"Old","input_schema":{"type":"object"}}
    ],"messages":[
        {"role":"user","content":"start"},
        {"role":"system","content":[
            {"type":"text","text":"SubagentHandback is now available"},
            {"type":"tool_addition","tool":{"type":"tool_definition","definition":definition}}
        ]},
        {"role":"user","content":"go"}
    ]});
    let (responses, _) = translate(Format::Claude, Upstream::Responses, body.clone(), "gpt-5.4").unwrap();
    let names: Vec<_> = responses["tools"].as_array().unwrap().iter().map(|tool| tool["name"].clone()).collect();
    assert_eq!(names, [json!("Read"), json!("SubagentHandback")]);
    // The later definition replaces the earlier one in place.
    assert_eq!(responses["tools"][1]["description"], "Deliver the report");
    assert_eq!(responses["tools"][1]["parameters"]["required"], json!(["summary"]));
    assert!(responses.to_string().contains("SubagentHandback is now available"));

    // A tool that was only ever declared inline is added at the end.
    let mut inline = body;
    inline["tools"] = json!([inline["tools"][0].clone()]);
    let (chat, _) = translate(Format::Claude, Upstream::Chat, inline, "gpt-5.4").unwrap();
    let tools = chat["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[1]["function"]["name"], "SubagentHandback");
    assert_eq!(tools[1]["function"]["parameters"]["properties"]["summary"]["type"], "string");
}

#[test]
fn claude_thinking_tokens_reach_chat_clients_as_reasoning_tokens() {
    let claude = [
        json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],
            "usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
            "usage":{"output_tokens":40,"output_tokens_details":{"thinking_tokens":25}}}),
        json!({"type":"message_stop"}),
    ];
    let events = parse(Upstream::Claude, &claude);
    let (_, request) = translate(
        Format::Chat,
        Upstream::Claude,
        json!({"model":"m","stream_options":{"include_usage":true},"messages":[{"role":"user","content":"q"}]}),
        "claude-sonnet-4-6",
    )
    .unwrap();
    let chunks = render(Format::Chat, &request, &events);
    let usage = chunks.iter().find(|chunk| !chunk["usage"].is_null()).expect("usage chunk");
    assert_eq!(usage["usage"]["completion_tokens"], 40);
    assert_eq!(usage["usage"]["completion_tokens_details"]["reasoning_tokens"], 25);
}

#[test]
fn gpt_commentary_in_claude_history_stays_as_text_for_claude() {
    let body = json!({"model":"m","max_tokens":100,"messages":[
        {"role":"user","content":"fix it"},
        {"role":"assistant","content":[
            {"type":"thinking","thinking":"I'll check the tests first.","signature":"cpx-commentary:"},
            {"type":"thinking","thinking":"hidden","signature":"cpx-codex:ENC"},
            {"type":"text","text":"Done."}]},
        {"role":"user","content":"and now?"}]});
    let (claude, _) = translate(Format::Claude, Upstream::Claude, body, "claude-sonnet-4-6").unwrap();
    assert_eq!(
        claude["messages"][1]["content"],
        json!([{"type":"text","text":"I'll check the tests first."},{"type":"text","text":"Done."}])
    );
    assert!(!claude.to_string().contains("cpx-"), "{claude}");
}

#[test]
fn assistant_text_from_claude_history_goes_to_gpt_with_its_phase() {
    let body = json!({"model":"gpt-5.4","max_tokens":100,"messages":[
        {"role":"user","content":"fix it"},
        {"role":"assistant","content":[{"type":"text","text":"Let me look."},
            {"type":"tool_use","id":"toolu_1","name":"read","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"file"}]},
        {"role":"assistant","content":[{"type":"text","text":"Found it."},{"type":"text","text":"Fixed."}]},
        {"role":"user","content":"thanks"}]});
    let phases = |model: &str| {
        let (sent, _) = formats::translate(Format::Claude, Upstream::Responses, &body, model, None).unwrap();
        sent["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["role"] == "assistant")
            .map(|item| (item["content"][0]["text"].as_str().unwrap().to_string(), item["phase"].clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        phases("gpt-5.4"),
        [("Let me look.".to_string(), json!("commentary")), ("Found it.".to_string(), json!("final_answer"))]
    );
    // Only GPT models read phases.
    assert!(phases("o3").iter().all(|(_, phase)| phase.is_null()));
}

#[test]
fn streaming_json_mode_strips_markdown_fences_after_reasoning() {
    let claude = [
        json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[]}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","text":"","thinking":"planning"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig1"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"```json\n"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"{\"ok\":true}\n```"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ];
    let events = parse(Upstream::Claude, &claude);
    let (_, request) = translate(
        Format::Chat,
        Upstream::Claude,
        json!({
            "model": "claude-sonnet-4-6",
            "response_format": {"type": "json_object"},
            "messages": [{"role": "user", "content": "q"}]
        }),
        "claude-sonnet-4-6",
    )
    .unwrap();
    let chunks = render(Format::Chat, &request, &events);
    let text: String = chunks.iter().filter_map(|c| c["choices"][0]["delta"]["content"].as_str()).collect();
    assert_eq!(text, "{\"ok\":true}");
}

#[test]
fn separate_codex_messages_reach_chat_clients_as_separate_paragraphs() {
    let message =
        |text: &str| json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]});
    let mut commentary = message("Checking the tests.");
    commentary["phase"] = "commentary".into();
    // The first message streams its text; the second sends it only when the item completes.
    let events = parse(
        Upstream::Responses,
        &[
            json!({"type":"response.created","response":{"id":"r"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","phase":"commentary","content":[]}}),
            json!({"type":"response.output_text.delta","output_index":0,"delta":"Checking the tests."}),
            json!({"type":"response.output_item.done","output_index":0,"item":commentary}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"message","role":"assistant","content":[]}}),
            json!({"type":"response.output_text.delta","output_index":1,"delta":"First"}),
            json!({"type":"response.output_text.delta","output_index":1,"delta":" answer."}),
            json!({"type":"response.output_item.done","output_index":1,"item":message("First answer.")}),
            json!({"type":"response.output_item.done","output_index":2,"item":message("Second answer.")}),
            json!({"type":"response.completed","response":{}}),
        ],
    );
    let streamed = render(Format::Chat, &Request::default(), &events);
    let field = |name: &str| {
        streamed.iter().filter_map(|chunk| chunk["choices"][0]["delta"][name].as_str()).collect::<String>()
    };
    assert_eq!(field("content"), "First answer.\n\nSecond answer.");
    // Commentary stays reasoning and opens no paragraph in the answer.
    assert_eq!(field("reasoning_content"), "Checking the tests.");
    let mut aggregate = Aggregate::default();
    events.iter().for_each(|event| aggregate.push(event));
    let collected = formats::render_full(Format::Chat, &aggregate, "m", &Request::default());
    assert_eq!(collected["choices"][0]["message"]["content"], "First answer.\n\nSecond answer.");

    // A full response joins its messages the same way.
    let full = formats::full_to_events(
        Upstream::Responses,
        &json!({"output":[commentary, message("First answer."), message("Second answer.")]}),
    );
    let mut aggregate = Aggregate::default();
    full.iter().for_each(|event| aggregate.push(event));
    let collected = formats::render_full(Format::Chat, &aggregate, "m", &Request::default());
    assert_eq!(collected["choices"][0]["message"]["content"], "First answer.\n\nSecond answer.");
}
