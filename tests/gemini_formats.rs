use proxi::formats::{self, End};
use proxi::ir::{Aggregate, Event, Finish, Format, Part, Sig, Upstream};
use proxi::sse::SseEvent;
use serde_json::json;

#[test]
fn claude_history_and_controls_become_native_gemini() {
    let request = json!({
        "model":"claude-test", "max_tokens":512, "temperature":0.4, "top_p":0.8,
        "stop_sequences":["END"],
        "system":[{"type":"text","text":"Be concise"}],
        "thinking":{"type":"enabled","budget_tokens":2048},
        "output_config":{"format":{"type":"json_schema","schema":{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"]}}},
        "tools":[{"name":"lookup","description":"Look up a city","input_schema":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}],
        "tool_choice":{"type":"tool","name":"lookup"},
        "messages":[
            {"role":"user","content":[{"type":"text","text":"Look here"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"aW1n"}},
                {"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"cGRm"}}]},
            {"role":"assistant","content":[{"type":"thinking","thinking":"check","signature":"cpx-gemini:sig-1"},
                {"type":"tool_use","id":"call-1","name":"lookup","input":{"city":"Paris"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":"{\"weather\":\"sunny\"}"},{"type":"text","text":"Summarize"}]}
        ]
    });
    let (body, _) = formats::translate(Format::Claude, Upstream::Gemini, &request, "gemini-2.5-pro", None).unwrap();
    assert_eq!(body["systemInstruction"]["parts"][0]["text"], "Be concise");
    assert_eq!(body["contents"][0]["parts"][1]["inlineData"]["mimeType"], "image/png");
    assert_eq!(body["contents"][0]["parts"][2]["inlineData"]["mimeType"], "application/pdf");
    assert_eq!(body["contents"][1]["parts"][0]["thoughtSignature"], "sig-1");
    assert_eq!(body["contents"][1]["parts"][1]["functionCall"]["id"], "call-1");
    assert_eq!(body["contents"][2]["parts"][0]["text"], "Summarize");
    assert_eq!(body["contents"][2]["parts"][1]["functionResponse"]["name"], "lookup");
    assert_eq!(body["contents"][2]["parts"][1]["functionResponse"]["response"]["result"], "{\"weather\":\"sunny\"}");
    assert_eq!(body["toolConfig"]["functionCallingConfig"], json!({"mode":"ANY","allowedFunctionNames":["lookup"]}));
    assert_eq!(body["generationConfig"]["responseMimeType"], "application/json");
    assert!(body["generationConfig"]["responseJsonSchema"].is_object());
    assert_eq!(body["generationConfig"]["thinkingConfig"]["thinkingBudget"], 2048);
    assert_eq!(body["generationConfig"]["stopSequences"], json!(["END"]));
}

#[test]
fn wrapped_stream_waits_for_usage_after_finish_and_replays_signature() {
    let mut parser = formats::parser(Upstream::Gemini);
    let mut events = Vec::new();
    let chunks = [
        json!({"response":{"responseId":"resp-1","modelVersion":"gemini-3-pro",
            "candidates":[{"content":{"parts":[{"text":"checking","thought":true,"thoughtSignature":"thought-sig"},
                {"functionCall":{"id":"call-1","name":"lookup","args":{"city":"Paris"}},"thoughtSignature":"call-sig"}]},"finishReason":"STOP"}]}}),
        json!({"response":{"usageMetadata":{"promptTokenCount":20,"cachedContentTokenCount":5,"candidatesTokenCount":2,"thoughtsTokenCount":3}}}),
    ];
    for (index, chunk) in chunks.into_iter().enumerate() {
        let mut wire = SseEvent { event: None, data: chunk.to_string() };
        parser.normalize(&mut wire).unwrap();
        assert_eq!(parser.end(&wire), if index == 0 { None } else { Some(End::Completed) });
        parser.feed(&wire, &mut events);
    }
    let mut answer = Aggregate::default();
    for event in &events {
        answer.push(event);
    }
    assert_eq!(answer.finish_reason(), Finish::ToolCalls);
    assert_eq!(
        (answer.usage.input, answer.usage.cache_read, answer.usage.output, answer.usage.reasoning),
        (15, 5, 5, 3)
    );
    assert!(matches!(&answer.parts[0], Part::Reasoning { text, sig: Some(Sig::Gemini(sig)) }
        if text == "checking" && sig == "thought-sig"));
    assert!(matches!(&answer.parts[1], Part::Reasoning { text, sig: Some(Sig::Gemini(sig)) }
        if text.is_empty() && sig == "call-sig"));
    assert!(matches!(&answer.parts[2], Part::ToolCall { id, name, args }
        if id == "call-1" && name == "lookup" && args == "{\"city\":\"Paris\"}"));
    let replay = proxi::ir::Request {
        messages: vec![proxi::ir::Message { role: proxi::ir::Role::Assistant, parts: answer.parts }],
        ..Default::default()
    };
    let body = formats::gemini::build_request(&replay, "gemini-3-pro");
    assert_eq!(body["contents"][0]["parts"][0]["thoughtSignature"], "thought-sig");
    assert_eq!(body["contents"][0]["parts"][1]["thoughtSignature"], "call-sig");
}

#[test]
fn partial_function_arguments_form_one_tool_call() {
    let mut parser = formats::parser(Upstream::Gemini);
    let mut events = Vec::new();
    let chunks = [
        json!({"candidates":[{"content":{"parts":[{"functionCall":{"id":"call-1","name":"lookup",
            "partialArgs":[{"jsonPath":"$.city","stringValue":"New "}],"willContinue":true},"thoughtSignature":"sig"}]}}]}),
        json!({"candidates":[{"content":{"parts":[{"functionCall":{"partialArgs":[{"jsonPath":"$.city","stringValue":"York"},
            {"jsonPath":"$.options.limit","numberValue":2}],"willContinue":false}}]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":9,"candidatesTokenCount":2}}),
    ];
    for chunk in chunks {
        parser.feed(&SseEvent { event: None, data: chunk.to_string() }, &mut events);
    }
    let mut answer = Aggregate::default();
    for event in &events {
        answer.push(event);
    }
    let tools: Vec<_> = answer
        .parts
        .iter()
        .filter_map(|part| if let Part::ToolCall { id, args, .. } = part { Some((id, args)) } else { None })
        .collect();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].0, "call-1");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(tools[0].1).unwrap(),
        json!({"city":"New York","options":{"limit":2}})
    );
    assert!(
        matches!(&answer.parts[0], Part::Reasoning { sig: Some(Sig::Gemini(signature)), .. } if signature == "sig")
    );
}

#[test]
fn a_continuation_that_brings_the_call_id_late_stays_in_the_open_call() {
    let mut parser = formats::parser(Upstream::Gemini);
    let mut events = Vec::new();
    let chunks = [
        json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"lookup",
            "partialArgs":[{"jsonPath":"$.city","stringValue":"New "}],"willContinue":true}}]}}]}),
        json!({"candidates":[{"content":{"parts":[{"functionCall":{"id":"call-late",
            "partialArgs":[{"jsonPath":"$.city","stringValue":"York"}],"willContinue":false}}]},"finishReason":"STOP"}]}),
    ];
    for chunk in chunks {
        parser.feed(&SseEvent { event: None, data: chunk.to_string() }, &mut events);
    }
    let mut answer = Aggregate::default();
    for event in &events {
        answer.push(event);
    }
    let tools: Vec<_> = answer
        .parts
        .iter()
        .filter_map(|part| if let Part::ToolCall { args, .. } = part { Some(args) } else { None })
        .collect();
    assert_eq!(tools.len(), 1);
    assert_eq!(serde_json::from_str::<serde_json::Value>(tools[0]).unwrap(), json!({"city":"New York"}));
}

#[test]
fn unsupported_remote_media_is_refused_before_translation() {
    let request = json!({"model":"m","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://example.com/a.png"}}]}]});
    let error = formats::translate(Format::Chat, Upstream::Gemini, &request, "gemini-2.5-pro", None).unwrap_err();
    assert!(error.to_string().contains("inline image and document"));

    let nested = json!({"model":"m","messages":[
        {"role":"assistant","content":null,"tool_calls":[{"id":"call-1","type":"function","function":{"name":"read","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"call-1","content":[{"type":"file","file":{"file_url":"https://example.com/report.pdf"}}]}
    ]});
    let error = formats::translate(Format::Chat, Upstream::Gemini, &nested, "gemini-3-pro", None).unwrap_err();
    assert!(error.to_string().contains("inline image and document"));
}

#[test]
fn gemini_levels_and_summary_use_supported_controls() {
    use proxi::thinking::{Level, Thinking};

    let choices = [
        ("gemini-3-pro", Thinking::Level(Level::High), json!({"thinkingLevel":"high"})),
        ("gemini-3-pro", Thinking::Level(Level::XHigh), json!({"thinkingLevel":"high"})),
        ("gemini-3-pro", Thinking::Level(Level::Max), json!({"thinkingLevel":"high"})),
        ("gemini-3-pro", Thinking::Level(Level::Medium), json!({"thinkingLevel":"low"})),
        ("gemini-3-pro", Thinking::Off, json!({"thinkingLevel":"low"})),
        ("gemini-3-pro", Thinking::Auto, json!({"thinkingBudget":-1})),
        ("gemini-3-flash", Thinking::Level(Level::Minimal), json!({"thinkingLevel":"minimal"})),
        ("gemini-4-argon", Thinking::Level(Level::Max), json!({"thinkingLevel":"high"})),
        ("gemini-4-argon", Thinking::Level(Level::XHigh), json!({"thinkingLevel":"high"})),
        ("gemini-4-hydrogen", Thinking::Level(Level::XHigh), json!({"thinkingLevel":"xhigh"})),
        ("gemini-4-hydrogen-xhigh", Thinking::Level(Level::XHigh), json!({"thinkingLevel":"xhigh"})),
        ("gemini-4-neon-xhigh", Thinking::Level(Level::XHigh), json!({"thinkingLevel":"xhigh"})),
    ];
    for (model, thinking, expected) in choices {
        let mut body = json!({});
        proxi::thinking::write(Upstream::Gemini, &mut body, thinking, model);
        assert_eq!(body["generationConfig"]["thinkingConfig"], expected, "{model} {thinking:?}");
    }

    for summary in [true, false] {
        let request =
            json!({"model":"m","input":"hi","reasoning":{"effort":"high","summary":if summary {"auto"} else {"none"}}});
        let (body, _) =
            formats::translate(Format::Responses, Upstream::Gemini, &request, "gemini-3-pro", None).unwrap();
        assert_eq!(body["generationConfig"]["thinkingConfig"]["includeThoughts"], summary);
    }

    let hidden = formats::full_to_events(
        Upstream::Gemini,
        &json!({"candidates":[{"content":{"parts":[
        {"functionCall":{"id":"call-2","name":"lookup","args":{}},"thoughtSignature":"hidden-sig"}
    ]},"finishReason":"STOP"}]}),
    );
    let mut answer = Aggregate::default();
    for event in &hidden {
        answer.push(event);
    }
    assert!(matches!(&answer.parts[0], Part::Reasoning { text, sig: Some(Sig::Gemini(signature)) }
        if text.is_empty() && signature == "hidden-sig"));
    let replay = proxi::ir::Request {
        messages: vec![proxi::ir::Message { role: proxi::ir::Role::Assistant, parts: answer.parts }],
        ..Default::default()
    };
    assert_eq!(
        formats::gemini::build_request(&replay, "gemini-3-pro")["contents"][0]["parts"][0]["thoughtSignature"],
        "hidden-sig"
    );
}

#[test]
fn trailing_assistant_prefill_is_removed_but_signed_tool_history_remains() {
    let request = json!({"model":"m","messages":[{"role":"user","content":"continue"},
        {"role":"assistant","content":"unfinished"}]});
    let (body, _) = formats::translate(Format::Chat, Upstream::Gemini, &request, "gemini-3-pro", None).unwrap();
    assert_eq!(body["contents"].as_array().unwrap().len(), 1);
    assert_eq!(body["contents"][0]["role"], "user");
}

#[test]
fn blocked_and_malformed_responses_remain_distinct() {
    let blocked = formats::full_to_events(
        Upstream::Gemini,
        &json!({"promptFeedback":{"blockReason":"SAFETY"},
        "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":0}}),
    );
    assert!(blocked.iter().any(|event| matches!(event, Event::Finish(Finish::Filter))));
    assert!(blocked.iter().any(|event| matches!(event, Event::Refusal(text) if text.contains("SAFETY"))));
    let failed =
        formats::full_to_events(Upstream::Gemini, &json!({"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}]}));
    assert!(failed.iter().any(|event| matches!(event, Event::Error { .. })));
    for reason in ["NO_IMAGE", "TOO_MANY_TOOL_CALLS", "OTHER"] {
        let wire = SseEvent {
            event: None,
            data: json!({"candidates":[{"finishReason":reason}],
            "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":0}})
            .to_string(),
        };
        let mut parser = formats::parser(Upstream::Gemini);
        assert_eq!(parser.end(&wire), Some(End::Completed), "{reason}");
        let mut events = Vec::new();
        parser.feed(&wire, &mut events);
        assert!(!events.iter().any(|event| matches!(event, Event::Error { .. })), "{reason}");
        assert!(events.iter().any(|event| matches!(event, Event::Finish(Finish::Stop))), "{reason}");
    }
}

#[test]
fn gemini_price_counts_cached_input_and_thinking_once() {
    let mut tokens = proxi::pricing::Tokens::default();
    tokens.observe(
        Upstream::Gemini,
        &json!({"usageMetadata":{"promptTokenCount":20,"cachedContentTokenCount":5,
        "candidatesTokenCount":2,"thoughtsTokenCount":3}}),
    );
    assert_eq!(
        (tokens.input, tokens.output, tokens.cache_read, tokens.reasoning),
        (Some(20), Some(5), Some(5), Some(3))
    );
    let price = proxi::pricing::Price {
        provider: "google".into(),
        model: "gemini-2.5-pro".into(),
        fetched_at: 0,
        cost: json!({"input":1.0,"output":2.0,"cache_read":0.1}),
    };
    let cost = price.estimate(&tokens, &proxi::pricing::Service::default()).unwrap();
    assert!((cost - (15.0 + 5.0 * 0.1 + 5.0 * 2.0) / 1_000_000.0).abs() < 1e-12);
}

#[test]
fn parallel_replay_preserves_signed_calls_and_leaves_siblings_and_thoughts_unsigned() {
    let upstream = json!({"candidates":[{"content":{"parts":[
        {"text":"checking","thought":true},
        {"functionCall":{"id":"call_1","name":"first","args":{}},"thoughtSignature":"signature"},
        {"functionCall":{"id":"call_2","name":"second","args":{}}}
    ]},"finishReason":"STOP"}]});
    let mut aggregate = Aggregate::default();
    for event in formats::full_to_events(Upstream::Gemini, &upstream) {
        aggregate.push(&event);
    }
    for format in [Format::Claude, Format::Responses] {
        let rendered = formats::render_full(format, &aggregate, "gemini-test", &Default::default());
        let request = if format == Format::Claude {
            json!({"messages":[{"role":"assistant","content":rendered["content"]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"one"},
                    {"type":"tool_result","tool_use_id":"call_2","content":"two"}]}]})
        } else {
            let mut input = rendered["output"].as_array().unwrap().clone();
            input.extend([
                json!({"type":"function_call_output","call_id":"call_1","output":"one"}),
                json!({"type":"function_call_output","call_id":"call_2","output":"two"}),
            ]);
            json!({"input":input})
        };
        let (wire, _) = formats::translate(format, Upstream::Gemini, &request, "gemini-test", None).unwrap();
        let parts = wire["contents"][0]["parts"].as_array().unwrap();
        assert!(parts[0].get("thoughtSignature").is_none(), "{format:?}: {wire}");
        assert_eq!(parts[1]["thoughtSignature"], "signature", "{format:?}: {wire}");
        assert!(parts[2].get("thoughtSignature").is_none(), "{format:?}: {wire}");
    }
}

#[test]
fn a_single_call_limit_does_not_turn_tools_off() {
    for (choice, expected) in [
        (json!("auto"), json!({"mode":"AUTO"})),
        (json!("required"), json!({"mode":"ANY"})),
        (
            json!({"type":"function","function":{"name":"lookup"}}),
            json!({"mode":"ANY","allowedFunctionNames":["lookup"]}),
        ),
    ] {
        let request = json!({"messages":[{"role":"user","content":"question"}],"parallel_tool_calls":false,
            "tool_choice":choice,"tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]});
        let (wire, _) = formats::translate(Format::Chat, Upstream::Gemini, &request, "gemini-test", None).unwrap();
        assert_eq!(wire["toolConfig"]["functionCallingConfig"], expected);
    }
    let request = json!({"messages":[{"role":"user","content":"question"}],
        "tool_choice":{"type":"tool","name":"lookup","disable_parallel_tool_use":true},
        "tools":[{"name":"lookup","input_schema":{"type":"object"}}]});
    let (wire, _) = formats::translate(Format::Claude, Upstream::Gemini, &request, "gemini-test", None).unwrap();
    assert_eq!(wire["toolConfig"]["functionCallingConfig"], json!({"mode":"ANY","allowedFunctionNames":["lookup"]}));
}

#[test]
fn a_wrapped_antigravity_error_is_not_mistaken_for_a_clean_tool_response() {
    let mut parser = formats::parser(Upstream::Gemini);
    let mut wire = SseEvent {
        event: None,
        data: json!({"response":{"error":{"code":503,"message":"capacity exhausted"}}}).to_string(),
    };
    parser.normalize(&mut wire).unwrap();
    assert_eq!(parser.end(&wire), Some(End::Failed));
    let mut events = Vec::new();
    parser.feed(&wire, &mut events);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::Error { status:503, message } if message == "capacity exhausted"))
    );

    // A code that is not an HTTP error still fails as a bad gateway.
    for code in [json!(200), json!("oops"), json!(700)] {
        let wire = SseEvent { event: None, data: json!({"error":{"code":code,"message":"odd"}}).to_string() };
        let mut events = Vec::new();
        formats::parser(Upstream::Gemini).feed(&wire, &mut events);
        assert!(events.iter().any(|event| matches!(event, Event::Error { status: 502, .. })), "{code}");
    }
}

#[test]
fn tool_output_stays_a_string_and_failures_go_under_error() {
    let request = json!({
        "model":"claude-test","max_tokens":64,
        "tools":[{"name":"read","input_schema":{"type":"object"}}],
        "messages":[
            {"role":"user","content":"go"},
            {"role":"assistant","content":[
                {"type":"tool_use","id":"ok","name":"read","input":{}},
                {"type":"tool_use","id":"bad","name":"read","input":{}},
                {"type":"tool_use","id":"lost","name":"read","input":{}}]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"ok","content":"{\"a\":1}"},
                {"type":"tool_result","tool_use_id":"bad","content":"no such file","is_error":true}]}
        ]
    });
    let (body, _) = formats::translate(Format::Claude, Upstream::Gemini, &request, "gemini-2.5-pro", None).unwrap();
    let responses = body["contents"][2]["parts"].as_array().unwrap();
    assert_eq!(responses[0]["functionResponse"]["response"], json!({"result":"{\"a\":1}"}));
    assert_eq!(responses[1]["functionResponse"]["response"], json!({"error":"no such file"}));
    // A call that never got a result is answered as a failure too.
    assert!(responses[2]["functionResponse"]["response"]["error"].as_str().unwrap().contains("interrupted"));
    assert!(responses.iter().all(|part| part["functionResponse"]["response"].get("isError").is_none()));
}

#[test]
fn parallel_results_stay_in_one_turn_in_call_order_across_developer_notices() {
    let call = |id: &str| json!({"type":"function_call","call_id":id,"name":"lookup","arguments":"{}"});
    let output = |id: &str| json!({"type":"function_call_output","call_id":id,"output":format!("out-{id}")});
    let notice =
        |text: &str| json!({"type":"message","role":"developer","content":[{"type":"input_text","text":text}]});
    let request = json!({
        "model":"m",
        "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],
        "input":[
            {"type":"message","role":"user","content":[{"type":"input_text","text":"go"}]},
            call("a"), call("b"), call("c"),
            output("c"), notice("first notice"), output("a"), notice("second notice"), output("b"),
            {"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}
        ]
    });
    let (body, _) = formats::translate(Format::Responses, Upstream::Gemini, &request, "gemini-2.5-pro", None).unwrap();
    let contents = body["contents"].as_array().unwrap();
    let roles = contents.iter().map(|content| content["role"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(roles, ["user", "model", "user", "user"], "{contents:?}");
    assert_eq!(contents[1]["parts"].as_array().unwrap().len(), 3);
    let results = contents[2]["parts"].as_array().unwrap();
    let ids = results.iter().map(|part| part["functionResponse"]["id"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(ids, ["a", "b", "c"]);
    assert_eq!(results[0]["functionResponse"]["response"]["result"], "out-a");
    let texts =
        contents[3]["parts"].as_array().unwrap().iter().map(|part| part["text"].as_str().unwrap()).collect::<Vec<_>>();
    assert!(texts[0].contains("first notice"), "{texts:?}");
    assert!(texts[1].contains("second notice"), "{texts:?}");
    assert_eq!(texts[2], "next");
}

#[test]
fn tool_use_prompt_tokens_count_as_input() {
    let usage = |value| proxi::formats::gemini::usage(&value).unwrap();
    let counted = usage(json!({"usageMetadata":{"promptTokenCount":100,"toolUsePromptTokenCount":40,
        "cachedContentTokenCount":30,"candidatesTokenCount":5,"thoughtsTokenCount":2}}));
    assert_eq!((counted.input, counted.cache_read, counted.output), (110, 30, 7));
    let mut tokens = proxi::pricing::Tokens::default();
    tokens.observe(
        Upstream::Gemini,
        &json!({"usageMetadata":{"promptTokenCount":100,"toolUsePromptTokenCount":40,
        "cachedContentTokenCount":30,"candidatesTokenCount":5,"thoughtsTokenCount":2,"totalTokenCount":147}}),
    );
    assert_eq!((tokens.input, tokens.output, tokens.cache_read), (Some(140), Some(7), Some(30)));
}

#[test]
fn completed_openai_web_searches_leave_a_request_unpriced() {
    let price = proxi::pricing::Price {
        provider: "openai".into(),
        model: "m".into(),
        fetched_at: 0,
        cost: json!({"input":2,"output":10}),
    };
    let usage = json!({"input_tokens":1000,"output_tokens":100});
    let completed =
        |output: serde_json::Value| json!({"type":"response.completed","response":{"output":output,"usage":usage}});
    let mut plain = proxi::pricing::Tokens::default();
    plain.observe(Upstream::Responses, &completed(json!([{"type":"message","id":"m1"}])));
    assert!(price.estimate(&plain, &Default::default()).is_some());

    let mut searched = proxi::pricing::Tokens::default();
    searched.observe(
        Upstream::Responses,
        &completed(json!([
            {"type":"web_search_call","id":"ws_1","status":"completed"},
            {"type":"web_search_call","id":"ws_1","status":"completed"},
            {"type":"web_search_call","id":"ws_2","status":"completed"},
            {"type":"web_search_call","id":"ws_3","status":"failed"},
            {"type":"message","id":"m1"}
        ])),
    );
    assert_eq!(searched.web_search, Some(2));
    assert!(price.estimate(&searched, &Default::default()).is_none());
}

#[test]
fn empty_shells_are_not_output_but_grounding_is() {
    // Reference: CLIProxyAPI InspectGeminiZeroOutputPayload.
    let usage = json!({"promptTokenCount":3,"candidatesTokenCount":0});
    let end = |candidate: serde_json::Value| {
        let mut parser = formats::parser(Upstream::Gemini);
        let mut wire =
            SseEvent { event: None, data: json!({"candidates":[candidate],"usageMetadata":usage}).to_string() };
        parser.normalize(&mut wire).unwrap();
        (parser.end(&wire), wire.data)
    };
    for part in [
        json!({"text":" \n"}),
        json!({"functionCall":{}}),
        json!({"functionCall":{"args":{}}}),
        json!({"inlineData":{}}),
        json!({"fileData":{}}),
        json!({"executableCode":{}}),
        json!({"codeExecutionResult":{}}),
    ] {
        let (end, data) = end(json!({"content":{"parts":[part]},"finishReason":"MALFORMED_FUNCTION_CALL"}));
        assert_eq!(end, Some(End::Failed), "{part}");
        // The provider recognizes this zero-output failure by its marker.
        assert!(data.contains("PROXI_ZERO_OUTPUT"), "{part}");
    }
    for part in [
        json!({"functionCall":{"name":"run"}}),
        json!({"inlineData":{"mimeType":"image/png","data":"AA=="}}),
        json!({"text":"hi"}),
    ] {
        let (end, data) = end(json!({"content":{"parts":[part]},"finishReason":"MALFORMED_FUNCTION_CALL"}));
        assert_ne!(end, Some(End::Failed), "{part}");
        assert!(!data.contains("PROXI_ZERO_OUTPUT"), "{part}");
    }
    let (end, _) = end(json!({"groundingMetadata":{"groundingChunks":[{"web":{"uri":"https://a.test"}}]},
        "finishReason":"MALFORMED_FUNCTION_CALL"}));
    assert_ne!(end, Some(End::Failed));
}

#[test]
fn abnormal_finishes_fail_only_before_any_output() {
    // Reference: CLIProxyAPI cf07c78a.
    for reason in ["MALFORMED_FUNCTION_CALL", "UNEXPECTED_TOOL_CALL", "MALFORMED_RESPONSE"] {
        let usage = json!({"promptTokenCount":3,"candidatesTokenCount":0});
        let run = |frames: &[serde_json::Value]| {
            let mut parser = formats::parser(Upstream::Gemini);
            let mut events = Vec::new();
            let mut end = None;
            for frame in frames {
                let mut wire = SseEvent { event: None, data: frame.to_string() };
                parser.normalize(&mut wire).unwrap();
                end = parser.end(&wire);
                assert_eq!(parser.failed(&wire), matches!(end, Some(End::Failed)), "{reason}");
                parser.feed(&wire, &mut events);
            }
            (end, events)
        };
        let (end, events) = run(&[json!({"candidates":[{"finishReason":reason}],"usageMetadata":usage})]);
        assert_eq!(end, Some(End::Failed), "{reason}");
        assert!(events.iter().any(|event| matches!(event, Event::Error { status: 422, .. })), "{reason}");
        // A thought is not output.
        let (end, _) = run(&[json!({"candidates":[{"content":{"parts":[{"text":"hm","thought":true}]},
            "finishReason":reason}],"usageMetadata":usage})]);
        assert_eq!(end, Some(End::Failed), "{reason}");
        // The answer so far stays, and the turn ends like any other, even when the text came in an earlier event.
        let (end, events) = run(&[
            json!({"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}),
            json!({"candidates":[{"finishReason":reason}],"usageMetadata":usage}),
        ]);
        assert_ne!(end, Some(End::Failed), "{reason}");
        assert!(!events.iter().any(|event| matches!(event, Event::Error { .. })), "{reason}");
        assert!(events.iter().any(|event| matches!(event, Event::Finish(_))), "{reason}");
    }
}

#[test]
fn candidates_without_output_are_held_and_output_is_not() {
    let holdable = |value: serde_json::Value| {
        formats::parser(Upstream::Gemini).holdable(&SseEvent { event: None, data: value.to_string() })
    };
    assert!(holdable(json!({"candidates":[{"content":{"parts":[{"text":"","thoughtSignature":"sig"}]}}]})));
    assert!(holdable(
        json!({"candidates":[{"content":{"role":"model","parts":[]}}],"usageMetadata":{"promptTokenCount":1}})
    ));
    assert!(!holdable(json!({"candidates":[{"content":{"parts":[{"text":"hi"}]}}]})));
    assert!(!holdable(json!({"candidates":[{"content":{"parts":[{"text":"hm","thought":true}]}}]})));
    assert!(!holdable(json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"read"}}]}}]})));
    assert!(!holdable(
        json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":"x"}}]}}]})
    ));
    assert!(!holdable(json!({"candidates":[{"groundingMetadata":{"groundingChunks":[{"web":{"uri":"https://a"}}]}}]})));
    assert!(!holdable(json!({"candidates":[{"finishReason":"STOP"}]})));
}

#[test]
fn draft_images_in_thoughts_are_not_output() {
    // Reference: CLIProxyAPI 6684f3b5.
    let events = formats::full_to_events(
        Upstream::Gemini,
        &json!({"candidates":[{"content":{"parts":[
            {"inlineData":{"mimeType":"image/png","data":"draft"},"thought":true},
            {"inlineData":{"mimeType":"image/png","data":"final"}}
        ]},"finishReason":"STOP"}]}),
    );
    let images = events
        .iter()
        .filter_map(|event| match event {
            Event::Image { data, .. } => Some(data.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(images, ["final"]);
}

#[test]
fn tool_result_media_rides_inside_the_function_response() {
    // Reference: CLIProxyAPI be864305, 728ea8b8, 4e26182d.
    let request = json!({
        "model":"claude-test","max_tokens":64,
        "tools":[{"name":"read","input_schema":{"type":"object"}}],
        "messages":[
            {"role":"user","content":"go"},
            {"role":"assistant","content":[{"type":"tool_use","id":"one","name":"read","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"one","content":[
                {"type":"text","text":"a picture"},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}]}]}
        ]
    });
    let (body, _) = formats::translate(Format::Claude, Upstream::Gemini, &request, "gemini-2.5-pro", None).unwrap();
    let parts = body["contents"][2]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1, "{parts:?}");
    assert_eq!(parts[0]["functionResponse"]["response"], json!({"result":"a picture"}));
    assert_eq!(parts[0]["functionResponse"]["parts"], json!([{"inlineData":{"mimeType":"image/png","data":"AAAA"}}]));
}

#[test]
fn signatures_on_answer_text_and_empty_parts_replay_in_place() {
    let mut parser = formats::parser(Upstream::Gemini);
    let mut events = Vec::new();
    let chunks = [
        json!({"responseId":"resp-1","candidates":[{"content":{"parts":[{"text":"Answer","thoughtSignature":"text-sig"}]}}]}),
        json!({"candidates":[{"content":{"parts":[{"text":" continues"}]}}]}),
        json!({"candidates":[{"content":{"parts":[{"text":"","thoughtSignature":"tail-sig"}]},"finishReason":"STOP"}]}),
    ];
    for chunk in chunks {
        let mut wire = SseEvent { event: None, data: chunk.to_string() };
        parser.normalize(&mut wire).unwrap();
        parser.feed(&wire, &mut events);
    }
    let mut answer = Aggregate::default();
    for event in &events {
        answer.push(event);
    }
    assert_eq!(answer.text(), "Answer continues");
    let replay = proxi::ir::Request {
        messages: vec![proxi::ir::Message { role: proxi::ir::Role::Assistant, parts: answer.parts }],
        ..Default::default()
    };
    let body = formats::gemini::build_request(&replay, "gemini-3-pro");
    assert_eq!(
        body["contents"][0]["parts"],
        json!([{"text":"Answer continues","thoughtSignature":"text-sig"},{"text":"","thoughtSignature":"tail-sig"}])
    );
}

#[test]
fn signatures_of_googles_own_tool_calls_do_not_reach_a_function_call() {
    let call = json!({"functionCall":{"id":"c1","name":"lookup","args":{}}});
    let search = json!({"toolCall":{"toolType":"GOOGLE_SEARCH","id":"s1"},"thoughtSignature":"search-sig"});
    let carrier = |signature: &str| json!({"text":"","thoughtSignature":signature});
    let skipped = "skip_thought_signature_validator";
    for (name, parts, expected) in [
        ("after the tool", vec![search.clone(), carrier("other-sig"), call.clone()], skipped),
        ("ahead of the tool", vec![carrier("other-sig"), search.clone(), call.clone()], skipped),
        ("repeated later", vec![search.clone(), json!({"text":"Hi"}), carrier("search-sig"), call.clone()], skipped),
        ("the call's own", vec![search.clone(), json!({"text":"Hi"}), carrier("call-sig"), call.clone()], "call-sig"),
    ] {
        // Each part comes in a frame of its own.
        let mut parser = formats::parser(Upstream::Gemini);
        let mut answer = Aggregate::default();
        let mut frames =
            parts.iter().map(|part| json!({"candidates":[{"content":{"parts":[part]}}]})).collect::<Vec<_>>();
        frames.push(json!({"candidates":[{"content":{"parts":[]},"finishReason":"STOP"}]}));
        for frame in frames {
            let mut wire = SseEvent { event: None, data: frame.to_string() };
            parser.normalize(&mut wire).unwrap();
            let mut events = Vec::new();
            parser.feed(&wire, &mut events);
            events.iter().for_each(|event| answer.push(event));
        }
        let replay = proxi::ir::Request {
            messages: vec![proxi::ir::Message { role: proxi::ir::Role::Assistant, parts: answer.parts }],
            ..Default::default()
        };
        let body = formats::gemini::build_request(&replay, "gemini-3-pro");
        let parts = body["contents"][0]["parts"].as_array().unwrap();
        let sent = parts.iter().find(|part| part["functionCall"].is_object()).unwrap();
        assert_eq!(sent["thoughtSignature"], expected, "{name}: {parts:?}");
    }
}
