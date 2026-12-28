//! What a finished stream returns to each client, and which upstream failures may still move a request to another
//! account.

mod common;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use common::{
    call, chatgpt, claude, claude_block, claude_text, events, gateway, reply, responses_hello, responses_hello_events,
    responses_text, split, sse, sse_body, start, status,
};
use futures_util::StreamExt;
use serde_json::{Value, json};

#[tokio::test]
async fn completed_output_is_rebuilt_from_items_for_buffered_and_streamed_responses() {
    let upstream = start(vec![(
        "ready",
        reply(|_, body| {
            // The output arrives only as an item, and the completion lists none.
            let mut events = responses_hello_events(&body);
            let item = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]});
            events.insert(2, json!({"type":"response.output_item.done","output_index":0,"item":item}));
            events[3]["response"]["output"] = json!([]);
            split(sse_body(&events))
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    for stream in [false, true] {
        let (status, _, text) =
            call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question","stream":stream})).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let response: Value = if stream {
            events(&text).into_iter().find(|event| event["type"] == "response.completed").unwrap()["response"].clone()
        } else {
            serde_json::from_str(&text).unwrap()
        };
        assert_eq!(response["output"][0]["content"][0]["text"], "hello");
        assert_eq!(response["native_extension"]["retained"], true);
    }
}

#[tokio::test]
async fn responses_without_content_type_use_the_requested_upstream_stream() {
    let upstream = start(vec![(
        "ready",
        reply(|_, body| {
            let mut response = responses_hello(&body);
            response.headers_mut().remove("content-type");
            response
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    for stream in [false, true] {
        let (status, _, text) =
            call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question","stream":stream})).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        if stream {
            assert!(text.contains("response.completed"), "{text}");
            assert!(text.contains("hello"), "{text}");
        } else {
            let value: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["output"][0]["content"][0]["text"], "hello");
        }
    }
}

#[tokio::test]
async fn truncated_and_failed_streams_never_become_successful_responses() {
    for failed in [false, true] {
        let upstream = start(vec![(
            "ready",
            reply(move |_, body| {
                let mut events = responses_hello_events(&body);
                events.pop();
                if failed {
                    events.push(json!({"type":"response.failed","response":{"error":{"message":"failed"}}}));
                }
                split(sse_body(&events))
            }),
        )])
        .await;
        let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
        let (status, _, _) = call(
            &gateway,
            "/v1/chat/completions",
            json!({"model":"gpt-5.4","messages":[{"role":"user","content":"question"}]}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let (status, _, text) = call(
            &gateway,
            "/v1/chat/completions",
            json!({"model":"gpt-5.4","stream":true,"messages":[{"role":"user","content":"question"}]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(text.contains("error"));
        assert!(!text.contains("[DONE]"));
    }
}

#[tokio::test]
async fn final_sse_event_without_a_blank_line_is_not_lost() {
    let upstream = start(vec![(
        "ready",
        reply(|_, body| {
            let mut stream = sse_body(&responses_hello_events(&body));
            stream.truncate(stream.len() - 2);
            split(stream)
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("native_extension"));
}

#[tokio::test]
async fn an_incomplete_response_with_output_is_a_length_stop_for_translated_clients() {
    let upstream = start(vec![(
        "ready",
        reply(|_, body| {
            let mut events = responses_hello_events(&body);
            *events.last_mut().unwrap() = json!({"type":"response.incomplete","response":{"id":"resp-1","status":"incomplete",
                "incomplete_details":{"reason":"max_output_tokens"},"output":[],"usage":{"input_tokens":10,"output_tokens":1}}});
            split(sse_body(&events))
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let body = json!({"model":"gpt-5.4","max_tokens":16,"messages":[{"role":"user","content":"question"}]});
    let (status, _, text) = call(&gateway, "/v1/messages", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let message: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(message["stop_reason"], "max_tokens");
    assert_eq!(message["content"][0]["text"], "hello");
    let mut stream = body;
    stream["stream"] = true.into();
    let (status, _, text) = call(&gateway, "/v1/messages", stream).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("\"stop_reason\":\"max_tokens\"") && text.contains("message_stop"), "{text}");
    assert!(!text.contains("event: error"), "{text}");
}

#[tokio::test]
async fn an_error_before_stream_output_fails_over_or_becomes_an_http_error() {
    let overloaded = reply(|_, body| {
        if body["stream"] == true {
            sse(&[json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}})])
        } else {
            common::claude_hello(&body)
        }
    });
    let upstream = start(vec![("overloaded", overloaded), ("ready", claude())]).await;
    let (failover, _dir) = gateway(&upstream, &[("anthropic-oauth", "overloaded"), ("anthropic-oauth", "ready")], "");
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"question"}]});
    for path in ["/v1/messages", "/v1/chat/completions"] {
        let (status, _, text) = call(&failover, path, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(text.contains("hello") && !text.contains("Overloaded"), "{path}: {text}");
    }
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "overloaded")], "");
    let (status, _, text) = call(&gateway, "/v1/messages", body).await;
    assert_eq!(status.as_u16(), 529);
    assert!(text.contains("Overloaded"));
}

#[tokio::test]
async fn a_stream_that_ends_before_any_output_fails_over() {
    let dropped = reply(|_, _| split(sse_body(&[json!({"type":"response.created","response":{"id":"resp-0"}})])));
    let upstream = start(vec![("dropped", dropped), ("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "dropped"), ("openai-oauth", "ready")], "");
    for stream in [true, false] {
        let body = json!({"model":"gpt-5.4","input":"question","stream":stream});
        let (status, _, text) = call(&gateway, "/v1/responses", body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("hello"), "{text}");
    }
    let calls = upstream.calls();
    assert_eq!(calls[0], "dropped");
    assert_eq!(calls.last().unwrap(), "ready");
}

#[tokio::test]
async fn an_oversized_frame_before_any_output_fails_over_for_a_buffered_client() {
    let huge = reply(|_, _| {
        let created = sse_body(&[json!({"type":"response.created","response":{"id":"resp-0"}})]);
        let body = format!("{created}data: {}", "x".repeat(33 * 1024 * 1024));
        ([("content-type", "text/event-stream")], body).into_response()
    });
    let upstream = start(vec![("huge", huge), ("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "huge"), ("openai-oauth", "ready")], "");
    let (status, _, text) =
        call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question","stream":false})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("hello"), "{text}");
    assert_eq!(upstream.calls(), ["huge", "ready"]);
}

/// The tool the request declares, by the name the upstream sees.
fn declared_tool(body: &Value) -> Value {
    let tools = body["tools"].as_array().unwrap();
    let tool = tools.iter().find(|tool| tool["name"].as_str().unwrap_or_default().contains("lookup")).unwrap();
    tool["name"].clone()
}

/// ChatGPT answering with text and a tool call, both in several deltas.
fn chatgpt_text_and_tool(body: &Value) -> axum::response::Response {
    let name = declared_tool(body);
    let message = json!({"id":"msg_1","type":"message","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"Hello","annotations":[]}]});
    let call = json!({"id":"fc_1","type":"function_call","status":"completed","call_id":"call_1","name":name,
        "arguments":"{\"q\":\"x\"}"});
    split(sse_body(&[
        json!({"type":"response.created","response":{"id":"resp-1","model":body["model"],"status":"in_progress","output":[]}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}),
        json!({"type":"response.content_part.added","output_index":0,"item_id":"msg_1","content_index":0,"part":{"type":"output_text","text":""}}),
        json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_1","content_index":0,"delta":"Hel"}),
        json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_1","content_index":0,"delta":"lo"}),
        json!({"type":"response.output_item.done","output_index":0,"item":message}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":name,"arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_1","delta":"{\"q\":"}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_1","delta":"\"x\"}"}),
        json!({"type":"response.output_item.done","output_index":1,"item":call}),
        json!({"type":"response.completed","response":{"id":"resp-1","object":"response","status":"completed",
            "model":body["model"],"output":[message,call],"usage":{"input_tokens":10,"output_tokens":5}}}),
    ]))
}

/// Claude answering with text and a tool call: the whole message when asked for one, and otherwise a stream with
/// several deltas for each block.
fn claude_text_and_tool(body: &Value) -> axum::response::Response {
    let name = declared_tool(body);
    if body["stream"] != true {
        return axum::response::IntoResponse::into_response(axum::Json(json!({
            "id":"msg-1","type":"message","role":"assistant","model":body["model"],
            "content":[{"type":"text","text":"Hello"},{"type":"tool_use","id":"toolu_1","name":name,"input":{"q":"x"}}],
            "stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":5}})));
    }
    split(sse_body(&[
        json!({"type":"message_start","message":{"id":"msg-1","type":"message","role":"assistant","model":body["model"],
            "content":[],"usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":name,"input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"q\":"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"x\"}"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":10,"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ]))
}

/// A request in the client's format that offers one tool, `lookup`.
fn request(path: &str, model: &str, stream: bool) -> Value {
    let schema = json!({"type":"object","properties":{"q":{"type":"string"}}});
    let mut body = match path {
        "/v1/chat/completions" => json!({"model":model,"messages":[{"role":"user","content":"question"}],
            "tools":[{"type":"function","function":{"name":"lookup","parameters":schema}}]}),
        "/v1/responses" => {
            json!({"model":model,"input":"question","tools":[{"type":"function","name":"lookup","parameters":schema}]})
        }
        _ => json!({"model":model,"max_tokens":64,"messages":[{"role":"user","content":"question"}],
            "tools":[{"name":"lookup","input_schema":schema}]}),
    };
    if stream {
        body["stream"] = true.into();
        if path == "/v1/chat/completions" {
            body["stream_options"] = json!({"include_usage": true});
        }
    }
    body
}

/// What a client ends up with, whether it read a full response or a stream: the text, the tool calls with their
/// parsed arguments, why the turn ended, and the input and output tokens.
fn outcome(path: &str, stream: bool, text: &str) -> Value {
    let arguments = |value: &Value| match value.as_str() {
        Some(text) => serde_json::from_str::<Value>(text).unwrap_or_else(|_| json!(text)),
        None => value.clone(),
    };
    let (mut said, mut tools, mut finish, mut usage) =
        (String::new(), Vec::<(Value, String)>::new(), json!(null), json!([]));
    match (path, stream) {
        ("/v1/chat/completions", false) => {
            let value: Value = serde_json::from_str(text).unwrap();
            let message = &value["choices"][0]["message"];
            said = message["content"].as_str().unwrap_or_default().into();
            for call in message["tool_calls"].as_array().into_iter().flatten() {
                tools.push((call["function"]["name"].clone(), call["function"]["arguments"].as_str().unwrap().into()));
            }
            finish = value["choices"][0]["finish_reason"].clone();
            usage = json!([value["usage"]["prompt_tokens"], value["usage"]["completion_tokens"]]);
        }
        ("/v1/chat/completions", true) => {
            for chunk in events(text) {
                let choice = &chunk["choices"][0];
                said += choice["delta"]["content"].as_str().unwrap_or_default();
                for call in choice["delta"]["tool_calls"].as_array().into_iter().flatten() {
                    let index = call["index"].as_u64().unwrap() as usize;
                    if index == tools.len() {
                        tools.push((json!(null), String::new()));
                    }
                    if call["function"]["name"].is_string() {
                        tools[index].0 = call["function"]["name"].clone();
                    }
                    tools[index].1 += call["function"]["arguments"].as_str().unwrap_or_default();
                }
                if !choice["finish_reason"].is_null() {
                    finish = choice["finish_reason"].clone();
                }
                if chunk["usage"].is_object() {
                    usage = json!([chunk["usage"]["prompt_tokens"], chunk["usage"]["completion_tokens"]]);
                }
            }
        }
        ("/v1/responses", false) => return responses_outcome(&serde_json::from_str(text).unwrap()),
        ("/v1/responses", true) => {
            let mut completed = json!(null);
            for event in events(text) {
                match event["type"].as_str().unwrap() {
                    "response.output_text.delta" => said += event["delta"].as_str().unwrap(),
                    "response.output_item.done" if event["item"]["type"] == "function_call" => {
                        tools.push((event["item"]["name"].clone(), event["item"]["arguments"].as_str().unwrap().into()))
                    }
                    "response.completed" => completed = event["response"].clone(),
                    _ => {}
                }
            }
            // The completion repeats the whole response, and must agree with the deltas before it.
            let whole = responses_outcome(&completed);
            finish = completed["status"].clone();
            usage = json!([completed["usage"]["input_tokens"], completed["usage"]["output_tokens"]]);
            let streamed = json!({"text":said,"tools":tools.iter().map(|(name, args)| json!([name, arguments(&json!(args))])).collect::<Vec<_>>(),"finish":finish,"usage":usage});
            assert_eq!(streamed, whole, "deltas and completion disagree: {text}");
            return whole;
        }
        (_, false) => {
            let value: Value = serde_json::from_str(text).unwrap();
            for block in value["content"].as_array().unwrap() {
                match block["type"].as_str().unwrap() {
                    "text" => said += block["text"].as_str().unwrap(),
                    "tool_use" => tools.push((block["name"].clone(), block["input"].to_string())),
                    _ => {}
                }
            }
            finish = value["stop_reason"].clone();
            usage = json!([value["usage"]["input_tokens"], value["usage"]["output_tokens"]]);
        }
        (_, true) => {
            let (mut input, mut output) = (json!(null), json!(null));
            for event in events(text) {
                match event["type"].as_str().unwrap() {
                    "message_start" => {
                        input = event["message"]["usage"]["input_tokens"].clone();
                        output = event["message"]["usage"]["output_tokens"].clone();
                    }
                    "content_block_start" if event["content_block"]["type"] == "tool_use" => {
                        tools.push((event["content_block"]["name"].clone(), String::new()))
                    }
                    "content_block_delta" => match event["delta"]["type"].as_str().unwrap() {
                        "text_delta" => said += event["delta"]["text"].as_str().unwrap(),
                        "input_json_delta" => {
                            tools.last_mut().unwrap().1 += event["delta"]["partial_json"].as_str().unwrap()
                        }
                        _ => {}
                    },
                    "message_delta" => {
                        finish = event["delta"]["stop_reason"].clone();
                        if !event["usage"]["input_tokens"].is_null() {
                            input = event["usage"]["input_tokens"].clone();
                        }
                        output = event["usage"]["output_tokens"].clone();
                    }
                    _ => {}
                }
            }
            usage = json!([input, output]);
        }
    }
    let tools = tools.iter().map(|(name, args)| json!([name, arguments(&json!(args))])).collect::<Vec<_>>();
    json!({"text":said,"tools":tools,"finish":finish,"usage":usage})
}

fn responses_outcome(response: &Value) -> Value {
    let (mut said, mut tools) = (String::new(), Vec::new());
    for item in response["output"].as_array().unwrap() {
        match item["type"].as_str().unwrap() {
            "message" => {
                for part in item["content"].as_array().unwrap() {
                    said += part["text"].as_str().unwrap_or_default();
                }
            }
            "function_call" => tools.push(json!([
                item["name"],
                serde_json::from_str::<Value>(item["arguments"].as_str().unwrap()).unwrap()
            ])),
            _ => {}
        }
    }
    let usage = json!([response["usage"]["input_tokens"], response["usage"]["output_tokens"]]);
    json!({"text":said,"tools":tools,"finish":response["status"],"usage":usage})
}

#[tokio::test]
async fn buffered_and_streamed_clients_end_up_with_the_same_answer() {
    let upstream = start(vec![
        ("ready", reply(|_, body| chatgpt_text_and_tool(&body))),
        ("claude", reply(|_, body| claude_text_and_tool(&body))),
    ])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready"), ("anthropic-oauth", "claude")], "");
    for model in ["gpt-5.4", "claude-sonnet-4-6"] {
        for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
            let mut outcomes = Vec::new();
            for stream in [false, true] {
                let (status, _, text) = call(&gateway, path, request(path, model, stream)).await;
                assert_eq!(status, StatusCode::OK, "{model} {path} stream {stream}: {text}");
                outcomes.push(outcome(path, stream, &text));
            }
            assert_eq!(outcomes[0], outcomes[1], "{model} {path}: buffered, then streamed");
            let answer = &outcomes[0];
            assert_eq!(answer["text"], "Hello", "{model} {path}: {answer}");
            assert_eq!(answer["tools"], json!([["lookup", {"q":"x"}]]), "{model} {path}: {answer}");
            assert_eq!(answer["usage"], json!([10, 5]), "{model} {path}: {answer}");
        }
    }
}

fn overloaded() -> Value {
    json!({"type":"error","error":{"type":"server_error","code":"server_is_overloaded","message":"overloaded"}})
}

#[tokio::test]
async fn server_tool_activity_ends_failover_even_before_any_text() {
    let search = || {
        sse(&[
            json!({"type":"response.created","response":{"id":"resp-0"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"ws_1","type":"web_search_call","status":"in_progress"}}),
            json!({"type":"response.web_search_call.searching","output_index":0,"item_id":"ws_1"}),
            overloaded(),
        ])
    };
    let upstream =
        start(vec![("a-search", reply(move |_, _| search())), ("ready", reply(|_, _| responses_text("hello")))]).await;
    let accounts = [("openai-oauth", "a-search"), ("openai-oauth", "ready")];
    let fill_first = "[routing]\nstrategy = \"fill-first\"\n";
    let (streamed, _dir) = gateway(&upstream, &accounts, fill_first);
    let (status, _, text) =
        call(&streamed, "/v1/responses", json!({"model":"gpt-5.4","input":"question","stream":true})).await;
    // The search already ran upstream, so the error reaches the client instead of running it again elsewhere.
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("web_search_call") && text.contains("overloaded"), "{text}");
    // A buffered response follows the same rule, though the client has seen nothing yet.
    let (buffered, _dir) = gateway(&upstream, &accounts, fill_first);
    let (status, _, text) = call(&buffered, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    assert_eq!(upstream.calls(), ["a-search", "a-search"]);
}

#[tokio::test]
async fn empty_announcements_are_held_and_a_later_error_still_fails_over() {
    let announced = || {
        sse(&[
            json!({"type":"response.created","response":{"id":"resp-0"}}),
            json!({"type":"response.in_progress","response":{"id":"resp-0"}}),
            json!({"type":"codex.rate_limits","rate_limits":{}}),
            // ChatGPT sends prompt moderation results right before rejecting an overloaded request.
            json!({"type":"response.metadata","metadata":{}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","summary":[]}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"message","role":"assistant","content":[]}}),
            json!({"type":"response.content_part.added","output_index":1,"part":{"type":"output_text","text":""}}),
            overloaded(),
        ])
    };
    let upstream =
        start(vec![("announced", reply(move |_, _| announced())), ("ready", reply(|_, _| responses_text("hello")))])
            .await;
    let (gateway, _dir) = gateway(
        &upstream,
        &[("openai-oauth", "announced"), ("openai-oauth", "ready")],
        "[routing]\nstrategy = \"fill-first\"\n",
    );
    let (status, _, text) =
        call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question","stream":true})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("hello") && !text.contains("overloaded"), "{text}");
    assert_eq!(upstream.calls(), ["announced", "ready"]);
}

#[tokio::test]
async fn claude_server_tools_end_failover_but_empty_blocks_do_not() {
    let error = json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}});
    let start_message = json!({"type":"message_start","message":{"id":"msg-0","type":"message","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":0}}});
    let (server_tool, empty) = (
        sse(&[
            start_message.clone(),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{}}}),
            error.clone(),
        ]),
        sse(&[
            start_message,
            json!({"type":"ping"}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            error,
        ]),
    );
    let (server_tool, empty) = (std::sync::Mutex::new(Some(server_tool)), std::sync::Mutex::new(Some(empty)));
    let upstream = start(vec![
        ("a-searching", reply(move |_, _| server_tool.lock().unwrap().take().unwrap())),
        ("a-thinking", reply(move |_, _| empty.lock().unwrap().take().unwrap())),
        ("ready", reply(|_, _| claude_text("hello"))),
    ])
    .await;
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"question"}]});
    let fill_first = "[routing]\nstrategy = \"fill-first\"\n";
    let (searching, _dir) =
        gateway(&upstream, &[("anthropic-oauth", "a-searching"), ("anthropic-oauth", "ready")], fill_first);
    let (status, _, text) = call(&searching, "/v1/messages", body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("server_tool_use") && text.contains("Overloaded"), "{text}");
    let (thinking, _dir) =
        gateway(&upstream, &[("anthropic-oauth", "a-thinking"), ("anthropic-oauth", "ready")], fill_first);
    let (status, _, text) = call(&thinking, "/v1/messages", body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("hello") && !text.contains("Overloaded"), "{text}");
    assert_eq!(upstream.calls(), ["a-searching", "a-thinking", "ready"]);
}

#[tokio::test]
async fn held_bootstrap_events_are_bounded_by_size() {
    let padded = || {
        sse(&[
            json!({"type":"response.created","response":{"id":"resp-0","instructions":"x".repeat(1536 * 1024)}}),
            overloaded(),
        ])
    };
    let upstream =
        start(vec![("padded", reply(move |_, _| padded())), ("ready", reply(|_, _| responses_text("hello")))]).await;
    let (gateway, _dir) = gateway(
        &upstream,
        &[("openai-oauth", "padded"), ("openai-oauth", "ready")],
        "[routing]\nstrategy = \"fill-first\"\n",
    );
    let (status, _, text) =
        call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question","stream":true})).await;
    // More than 1 MiB was held, so the stream was released and the error arrives in it.
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("overloaded"), "{}", &text[text.len().saturating_sub(300)..]);
    assert_eq!(upstream.calls(), ["padded"]);
}

#[tokio::test]
async fn a_native_incomplete_response_keeps_the_upstream_object() {
    let upstream = start(vec![(
        "ready",
        reply(|_, _| {
            sse(&[
                json!({"type":"response.created","response":{"id":"resp-native"}}),
                json!({"type":"response.output_text.delta","output_index":0,"delta":"hello"}),
                json!({"type":"response.output_item.done","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}}),
                json!({"type":"response.incomplete","response":{"id":"resp-native","object":"response","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[],"usage":{"input_tokens":1,"output_tokens":1},"native_extension":{"retained":true}}}),
            ])
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["id"], "resp-native");
    assert_eq!(value["status"], "incomplete");
    assert_eq!(value["native_extension"]["retained"], true);
    assert_eq!(value["output"][0]["id"], "msg_1");
}

#[tokio::test]
async fn a_failed_full_response_is_an_error_and_fails_over_when_it_has_no_output() {
    let failed = json!({"id":"resp-0","object":"response","status":"failed","output":[],
        "error":{"code":"server_error","message":"the server had an error"}});
    let upstream = start(vec![
        ("sk-failed", reply(move |_, _| status(200, failed.clone()))),
        (
            "sk-ready",
            reply(|_, _| {
                status(
                    200,
                    json!({"id":"resp-1","object":"response","status":"completed","output":[
                    {"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}]}),
                )
            }),
        ),
    ])
    .await;
    let fill_first = "[routing]\nstrategy = \"fill-first\"\n";
    let (gateway_alone, _dir) = gateway(&upstream, &[("openai-api", "sk-failed")], fill_first);
    for (path, body) in [
        ("/v1/responses", json!({"model":"gpt-5.4","input":"question"})),
        ("/v1/chat/completions", json!({"model":"gpt-5.4","messages":[{"role":"user","content":"question"}]})),
    ] {
        let (status, _, text) = call(&gateway_alone, path, body).await;
        assert!(status.is_server_error(), "{path}: {status} {text}");
        assert!(text.contains("the server had an error"), "{path}: {text}");
    }
    let (gateway, _dir) = gateway(&upstream, &[("openai-api", "sk-failed"), ("openai-api", "sk-ready")], fill_first);
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("hello"), "{text}");
    assert_eq!(upstream.calls().last().unwrap(), "sk-ready");
}

#[tokio::test]
async fn claude_code_searches_the_web_on_gpt_and_sees_what_was_found() {
    let upstream = start(vec![(
        "ready",
        reply(|_, _| {
            let search = json!({"id":"ws_1","type":"web_search_call","status":"completed","action":{"type":"search",
                "query":"rust 2027 edition","sources":[{"type":"url","url":"https://blog.rust-lang.org/"}]}});
            let message = json!({"id":"msg_1","type":"message","role":"assistant","content":[
                {"type":"output_text","text":"It ships in May.","annotations":[]}]});
            sse(&[
                json!({"type":"response.created","response":{"id":"resp-0"}}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"id":"ws_1","type":"web_search_call","status":"in_progress"}}),
                json!({"type":"response.output_item.done","output_index":0,"item":search}),
                json!({"type":"response.output_text.delta","output_index":1,"delta":"It ships in May."}),
                json!({"type":"response.output_item.done","output_index":1,"item":message}),
                json!({"type":"response.completed","response":{"id":"resp-0","output":[search, message],
                    "usage":{"input_tokens":10,"output_tokens":5}}}),
            ])
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    // Claude Code's WebSearch tool asks the model with nothing but Claude's hosted search.
    let body = json!({"model":"gpt-5.4","max_tokens":1024,"stream":true,
        "tools":[{"type":"web_search_20250305","name":"web_search","max_uses":8,"allowed_domains":["rust-lang.org"]}],
        "messages":[{"role":"user","content":"Perform a web search for the query: rust 2027 edition"}]});
    let (status, _, text) = call(&gateway, "/v1/messages", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = &upstream.received()[0].body;
    assert_eq!(sent["tools"][0], json!({"type":"web_search","filters":{"allowed_domains":["rust-lang.org"]}}));
    assert!(sent["include"].as_array().unwrap().contains(&json!("web_search_call.action.sources")), "{sent}");

    let events = events(&text);
    let blocks: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "content_block_start")
        .map(|event| &event["content_block"])
        .collect();
    assert_eq!(blocks[0]["type"], "server_tool_use");
    assert_eq!(blocks[0]["name"], "web_search");
    assert!(events.iter().any(|event| event["delta"]["partial_json"] == r#"{"query":"rust 2027 edition"}"#));
    assert_eq!(blocks[1]["type"], "web_search_tool_result");
    assert_eq!(blocks[1]["tool_use_id"], blocks[0]["id"]);
    assert_eq!(blocks[1]["content"][0]["url"], "https://blog.rust-lang.org/");
    assert_eq!(blocks[2]["type"], "text");
    assert!(text.contains("It ships in May."));
}

#[tokio::test]
async fn codex_searches_the_web_on_claude_and_keeps_the_search_in_its_history() {
    let upstream = start(vec![(
        "ready",
        reply(|_, _| {
            sse(&[
                json!({"type":"message_start","message":{"id":"msg-0","type":"message","role":"assistant","content":[],
                    "usage":{"input_tokens":10,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"tokio "}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"release\"}"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":"srvtoolu_1",
                    "content":[{"type":"web_search_result","url":"https://tokio.rs/blog","title":"Tokio blog","encrypted_content":"sealed"}]}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"1.50 is out."}}),
                json!({"type":"content_block_stop","index":2}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
                json!({"type":"message_stop"}),
            ])
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let body =
        json!({"model":"claude-sonnet-4-6","stream":true,"input":"latest tokio?","tools":[{"type":"web_search"}]});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = &upstream.received()[0].body;
    assert!(sent["tools"].as_array().unwrap().iter().any(|tool| tool["type"] == "web_search_20250305"), "{sent}");

    let done = events(&text).into_iter().find(|event| event["type"] == "response.completed").unwrap();
    let output = done["response"]["output"].as_array().unwrap().clone();
    assert_eq!(output[0]["type"], "web_search_call");
    assert_eq!(output[0]["action"]["query"], "tokio release");
    assert_eq!(output[0]["action"]["sources"][0]["url"], "https://tokio.rs/blog");
    assert_eq!(output[1]["content"][0]["text"], "1.50 is out.");

    // Codex sends the search back on its next turn. Claude can't take another vendor's sealed results, so the
    // search reaches it as what it searched and found.
    let mut input = vec![json!({"role":"user","content":"latest tokio?"})];
    input.extend(output);
    input.push(json!({"role":"user","content":"and the one before?"}));
    let body = json!({"model":"claude-sonnet-4-6","stream":true,"input":input,"tools":[{"type":"web_search"}]});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = &upstream.received()[1].body;
    let history = sent["messages"][1]["content"][0]["text"].as_str().unwrap();
    assert!(history.contains("tokio release") && history.contains("https://tokio.rs/blog"), "{sent}");
}

#[tokio::test]
async fn a_tool_call_cut_off_by_the_token_limit_reaches_codex_as_incomplete() {
    let upstream = start(vec![(
        "ready",
        reply(|_, _| {
            sse(&[
                json!({"type":"message_start","message":{"id":"msg-0","type":"message","role":"assistant","content":[],
                    "usage":{"input_tokens":10,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"q\":\"a\"}"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_2","name":"lookup","input":{}}}),
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"q\":\"b"}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":16}}),
                json!({"type":"message_stop"}),
            ])
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let tools = json!([{"type":"function","name":"lookup","parameters":{"type":"object","properties":{"q":{"type":"string"}}}}]);
    for stream in [true, false] {
        let body = json!({"model":"claude-sonnet-4-6","stream":stream,"input":"look up a and b","tools":tools});
        let (status, _, text) = call(&gateway, "/v1/responses", body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let response = if stream {
            let events = events(&text);
            let done: Vec<_> = events.iter().filter(|event| event["type"] == "response.output_item.done").collect();
            assert_eq!(done[0]["item"]["status"], "completed");
            assert_eq!(done[1]["item"]["status"], "incomplete");
            events.into_iter().find(|event| event["type"] == "response.incomplete").unwrap()["response"].clone()
        } else {
            serde_json::from_str(&text).unwrap()
        };
        assert_eq!(response["status"], "incomplete");
        assert_eq!(response["output"][0]["status"], "completed", "{response}");
        assert_eq!(response["output"][1]["status"], "incomplete", "{response}");
    }
}

#[tokio::test]
async fn an_upstream_that_ends_without_sending_output_fails_over() {
    for stream in [true, false] {
        let silent = reply(|_, _| {
            let body = futures_util::stream::empty::<Result<axum::body::Bytes, std::io::Error>>();
            ([("content-type", "text/event-stream")], axum::body::Body::from_stream(body)).into_response()
        });
        let upstream = start(vec![("a-silent", silent), ("b-ready", reply(|_, _| responses_text("hello")))]).await;
        let accounts = [("openai-oauth", "a-silent"), ("openai-oauth", "b-ready")];
        let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
        let body = json!({"model":"gpt-5.4","input":"question","stream":stream});
        let (status, _, text) = call(&gateway, "/v1/responses", body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("hello"), "{text}");
        assert_eq!(upstream.calls(), ["a-silent", "b-ready"]);
    }
}

#[tokio::test]
async fn an_mcp_tool_name_too_long_for_gpt_is_shortened_and_given_back() {
    let long = "mcp__claude_ai_Workspace_Search_Connector__lookup_documents_in_shared_drive";
    let upstream = start(vec![("ready", reply(|_, body| chatgpt_text_and_tool(&body)))]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    for stream in [true, false] {
        let body = json!({"model":"gpt-5.4","max_tokens":100,"stream":stream,
            "tools":[{"name":long,"input_schema":{"type":"object","properties":{"q":{"type":"string"}}}}],
            "tool_choice":{"type":"tool","name":long},
            "messages":[{"role":"user","content":"find it"},
                {"role":"assistant","content":[{"type":"tool_use","id":"toolu_0","name":long,"input":{"q":"a"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_0","content":"nothing"}]}]});
        let (status, _, text) = call(&gateway, "/v1/messages", body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let sent = upstream.received().last().unwrap().body.clone();
        let wire = "mcp__lookup_documents_in_shared_drive";
        assert_eq!(sent["tools"][0]["name"], wire, "{sent}");
        assert_eq!(sent["tool_choice"]["name"], wire);
        assert!(sent["input"].as_array().unwrap().iter().any(|item| item["name"] == wire), "{sent}");
        assert!(text.contains(&format!("\"name\":\"{long}\"")) && !text.contains(&format!("\"{wire}\"")), "{text}");
    }
}

#[tokio::test]
async fn claude_code_can_force_its_web_search_on_gpt() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let body = json!({"model":"gpt-5.4","max_tokens":100,
        "tools":[{"type":"web_search_20250305","name":"web_search"}],"tool_choice":{"type":"tool","name":"web_search"},
        "messages":[{"role":"user","content":"latest tokio?"}]});
    let (status, _, text) = call(&gateway, "/v1/messages", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.received()[0].body["tool_choice"], json!({"type":"web_search"}));
}

#[tokio::test]
async fn a_request_the_upstream_refuses_in_its_stream_is_not_replayed_on_other_accounts() {
    let refuse = || {
        reply(|_, _| {
            sse(&[
                json!({"type":"response.created","response":{"id":"resp-0","status":"in_progress"}}),
                json!({"type":"response.failed","response":{"id":"resp-0","status":"failed",
                    "error":{"code":"cyber_policy","message":"This request was flagged."}}}),
            ])
        })
    };
    let upstream = start(vec![("a", refuse()), ("b", refuse())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "a"), ("openai-oauth", "b")], "");
    for stream in [true, false] {
        let body = json!({"model":"gpt-5.4","input":"question","stream":stream});
        let (status, _, text) = call(&gateway, "/v1/responses", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert!(text.contains("flagged"), "{text}");
    }
    assert_eq!(upstream.calls().len(), 2);
}

#[tokio::test]
async fn gpt_commentary_shown_to_claude_code_as_thinking_goes_back_as_commentary() {
    let upstream = start(vec![(
        "ready",
        reply(|_, body| {
            let commentary = json!({"id":"msg_0","type":"message","role":"assistant","phase":"commentary","status":"completed",
                "content":[{"type":"output_text","text":"I'll check the tests first."}]});
            let answer = json!({"id":"msg_1","type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":"Done."}]});
            sse(&[
                json!({"type":"response.created","response":{"id":"resp-1","model":body["model"],"status":"in_progress","output":[]}}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_0","type":"message","role":"assistant","phase":"commentary","content":[]}}),
                json!({"type":"response.output_item.done","output_index":0,"item":commentary}),
                json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}),
                json!({"type":"response.output_item.done","output_index":1,"item":answer}),
                json!({"type":"response.completed","response":{"id":"resp-1","status":"completed","model":body["model"],
                    "output":[commentary,answer],"usage":{"input_tokens":10,"output_tokens":5}}}),
            ])
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let body = json!({"model":"gpt-5.4","max_tokens":100,"messages":[{"role":"user","content":"fix it"}]});
    let (status, _, text) = call(&gateway, "/v1/messages", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let message: Value = serde_json::from_str(&text).unwrap();
    let thinking = &message["content"][0];
    assert_eq!(thinking["type"], "thinking", "{message}");
    assert_eq!(thinking["thinking"], "I'll check the tests first.");

    let history = json!({"model":"gpt-5.4","max_tokens":100,"messages":[
        {"role":"user","content":"fix it"},{"role":"assistant","content":message["content"]},
        {"role":"user","content":"and now?"}]});
    let (status, _, text) = call(&gateway, "/v1/messages", history).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = upstream.received()[1].body.clone();
    let replayed = sent["input"].as_array().unwrap().iter().find(|item| item["phase"] == "commentary").cloned();
    assert_eq!(replayed.unwrap()["content"][0]["text"], "I'll check the tests first.", "{sent}");
    let answer = sent["input"].as_array().unwrap().iter().find(|item| item["phase"] == "final_answer").cloned();
    assert_eq!(answer.unwrap()["content"][0]["text"], "Done.", "{sent}");
}

#[tokio::test]
async fn claude_redacted_thinking_survives_a_codex_turn() {
    let upstream = start(vec![(
        "ready",
        reply(|_, _| {
            sse(&[
                json!({"type":"message_start","message":{"id":"msg-0","type":"message","role":"assistant","content":[],
                    "usage":{"input_tokens":10,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"SEALED"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}}),
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"q\":\"a\"}"}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
                json!({"type":"message_stop"}),
            ])
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let tools = json!([{"type":"function","name":"lookup","parameters":{"type":"object","properties":{"q":{"type":"string"}}}}]);
    let body = json!({"model":"claude-sonnet-4-6","stream":true,"input":"look up a","tools":tools,"reasoning":{"effort":"high"}});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let done = events(&text).into_iter().find(|event| event["type"] == "response.completed").unwrap();
    let output = done["response"]["output"].as_array().unwrap().clone();
    assert_eq!(output[0]["type"], "reasoning", "{output:?}");

    let mut input = vec![json!({"role":"user","content":"look up a"})];
    input.extend(output);
    input.push(json!({"type":"function_call_output","call_id":"toolu_1","output":"found"}));
    let body =
        json!({"model":"claude-sonnet-4-6","stream":true,"input":input,"tools":tools,"reasoning":{"effort":"high"}});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = upstream.received()[1].body.clone();
    let assistant = &sent["messages"][1]["content"];
    assert_eq!(assistant[0], json!({"type":"redacted_thinking","data":"SEALED"}), "{sent}");
}

/// Claude answering with `deltas` as its text.
fn claude_deltas(deltas: &[&str]) -> axum::response::Response {
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg-0","type":"message","role":"assistant","content":[],
            "usage":{"input_tokens":10,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
    ];
    for delta in deltas {
        events.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":delta}}));
    }
    events.push(json!({"type":"content_block_stop","index":0}));
    events.push(json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}));
    events.push(json!({"type":"message_stop"}));
    sse(&events)
}

#[tokio::test]
async fn json_mode_on_claude_answers_without_a_code_block_around_the_object() {
    let upstream = start(vec![(
        "ready",
        reply(|count, _| {
            if count % 2 == 0 {
                claude_deltas(&["``", "`js", "on\n{\"color\":", " \"blue ```\"}", "\n`", "``", "\n"])
            } else {
                claude_deltas(&["{\"color\":", " \"red\"}"])
            }
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    for stream in [false, true] {
        for expected in ["{\"color\": \"blue ```\"}", "{\"color\": \"red\"}"] {
            let body = json!({"model":"claude-haiku-4-5","stream":stream,"response_format":{"type":"json_object"},
                "messages":[{"role":"user","content":"a color as JSON"}]});
            let (status, _, text) = call(&gateway, "/v1/chat/completions", body).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            let content = if stream {
                events(&text)
                    .iter()
                    .filter_map(|event| event["choices"][0]["delta"]["content"].as_str())
                    .collect::<String>()
            } else {
                serde_json::from_str::<Value>(&text).unwrap()["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap()
                    .to_string()
            };
            assert_eq!(content, expected, "{text}");
        }
    }
}

#[tokio::test]
async fn codex_tools_reach_a_claude_subscription_as_mcp_tools_and_come_back_by_their_names() {
    // Claude calls the first tool by the name it was given, streamed or whole.
    let upstream = start(vec![
        (
            "ready",
            reply(|_, body| {
                let name = body["tools"][0]["name"].clone();
                claude_block(&body, json!({"type":"tool_use","id":"toolu_1","name":name,"input":{"command":"ls"}}))
            }),
        ),
        ("sk-ant-key", reply(|_, body| claude_block(&body, json!({"type":"text","text":"ok"})))),
    ])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready"), ("anthropic-api", "sk-ant-key")], "");
    let tools = json!([{"type":"function","name":"shell","parameters":{"type":"object","properties":{"command":{"type":"string"}}}}]);
    for stream in [true, false] {
        let body = json!({"model":"claude-sonnet-4-6","stream":stream,"input":"list files","tools":tools});
        let (status, _, text) = call(&gateway, "/v1/responses", body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let sent = upstream.received().last().unwrap().body.clone();
        let alias = sent["tools"][0]["name"].as_str().unwrap().to_string();
        assert!(alias.starts_with("mcp__") && alias.ends_with("_shell"), "{alias}");
        assert!(text.contains("\"name\":\"shell\"") && !text.contains(&alias), "{text}");
    }
    // Claude Code's own requests, and API keys, keep their tool names.
    let native = json!({"model":"claude-sonnet-4-6","max_tokens":100,
        "tools":[{"name":"Bash","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"ls"}]});
    let request = common::request("/v1/messages")
        .header("user-agent", "claude-cli/2.1.280 (external, cli)")
        .body(axum::body::Body::from(native.to_string()))
        .unwrap();
    let (status, _, _) = common::send(&gateway, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.received().last().unwrap().body["tools"][0]["name"], "Bash");
    let key = json!({"model":"anthropic-api/claude-sonnet-4-6","max_tokens":100,
        "tools":[{"name":"shell","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"ls"}]});
    let (status, _, text) = call(&gateway, "/v1/messages", key).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.received().last().unwrap().body["tools"][0]["name"], "shell");
}

#[tokio::test]
async fn private_codex_events_reach_only_codex_clients() {
    let private = ["codex.rate_limits", "codex.response.metadata", "response.metadata"];
    let never = ["responsesapi.websocket_timing", "response.subscription_usage"];
    let upstream = start(vec![(
        "ready",
        reply(move |_, body| {
            let mut events = responses_hello_events(&body);
            for (position, kind) in private.iter().chain(&never).enumerate() {
                events.insert(1 + position, json!({"type":kind,"metadata":{}}));
            }
            sse(&events)
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let question = json!({"model":"gpt-5.4","input":"question","stream":true}).to_string();
    for (client, header, codex) in [
        ("a generic client", None, false),
        ("Codex by originator", Some(("originator", "codex_cli_rs")), true),
        ("Codex by user agent", Some(("user-agent", "codex-tui/0.1 (Mac OS)")), true),
        ("Codex ACP by user agent", Some(("user-agent", "@agentclientprotocol/codex-acp/0.1.0")), true),
        ("Codex ACP by originator", Some(("originator", "codex_acp")), true),
        ("another originator", Some(("originator", "my_agent")), false),
        ("Codex with a custom originator, by its window", Some(("x-codex-window-id", "window-1")), true),
        ("Codex with a custom originator, by its turn", Some(("x-codex-turn-metadata", "{}")), true),
    ] {
        let mut request = common::request("/v1/responses");
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        let (status, _, text) = common::send(&gateway, request.body(question.clone().into()).unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{client}: {text}");
        let kinds = events(&text).iter().map(|event| event["type"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert!(kinds.contains(&"response.completed".to_string()), "{client}: {kinds:?}");
        for kind in never {
            assert!(!kinds.contains(&kind.to_string()), "{client} got {kind}: {kinds:?}");
        }
        for kind in private {
            assert_eq!(kinds.contains(&kind.to_string()), codex, "{client} and {kind}: {kinds:?}");
        }
    }
}

#[tokio::test]
async fn transient_capacity_inside_a_stream_is_a_rate_limit_that_fails_over() {
    for error in [
        json!({"code":"turn_rate_limit_exceeded","message":"The service is at capacity for this turn."}),
        json!({"code":"model_at_capacity","message":"Selected model is at capacity."}),
    ] {
        let full = reply(move |_, _| {
            sse(&[
                json!({"type":"response.created","response":{"id":"resp-0"}}),
                json!({"type":"response.failed","response":{"id":"resp-0","status":"failed","error":error.clone()}}),
            ])
        });
        let upstream = start(vec![("full", full), ("ready", reply(|_, _| responses_text("hello")))]).await;
        let question = json!({"model":"gpt-5.4","input":"question","stream":true});

        // Another account takes the request, and the full one rests for later requests.
        let accounts = [("openai-oauth", "full"), ("openai-oauth", "ready")];
        let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
        for _ in 0..2 {
            let (status, _, text) = call(&gateway, "/v1/responses", question.clone()).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            assert!(text.contains("hello"), "{text}");
        }
        assert_eq!(upstream.calls(), ["full", "ready", "ready"]);

        // With no other account, the client sees a rate limit it can retry, not a server failure.
        let (alone, _dir) = common::gateway(&upstream, &[("openai-oauth", "full")], "");
        let (status, _, text) = call(&alone, "/v1/responses", question).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
    }
}

/// Strict SSE readers such as the Go genai SDK reject comment lines, so a quiet upstream must not produce any.
#[tokio::test]
async fn a_quiet_upstream_sends_the_client_only_events() {
    let quiet = reply(|_, body| {
        let events = responses_hello_events(&body);
        let (first, rest) = (sse_body(&events[..2]), sse_body(&events[2..]));
        let body = futures_util::stream::once(async move { Ok::<_, std::io::Error>(axum::body::Bytes::from(first)) })
            .chain(futures_util::stream::once(async move {
                tokio::time::sleep(std::time::Duration::from_secs(16)).await;
                Ok(axum::body::Bytes::from(rest))
            }));
        ([("content-type", "text/event-stream")], axum::body::Body::from_stream(body)).into_response()
    });
    let upstream = start(vec![("a-quiet", quiet)]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "a-quiet")], "");
    let body = json!({"model":"gpt-5.4","input":"question","stream":true});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("hello"), "{text}");
    assert!(text.lines().all(|line| !line.starts_with(':')), "{text}");
}

#[tokio::test]
async fn claude_main_requests_keep_the_entrypoint_and_drop_only_empty_text_blocks() {
    let upstream = start(vec![("ready", claude())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let body = json!({"model":"claude-sonnet-4-6","stream":true,"max_tokens":1024,"system":"be helpful",
        "metadata":{"user_id":json!({"session_id":"s","cc_entrypoint":"sdk-cli","extra":"drop"}).to_string()},
        "messages":[{"role":"user","content":"hi"},{"role":"assistant","content":[{"type":"text","text":""}]},
            {"role":"user","content":[{"type":"text","text":""},{"type":"text","text":" "},{"type":"text","text":"go"}]}]});
    for patch in [344, 345, 351] {
        let request = common::request("/v1/messages")
            .header("user-agent", format!("claude-cli/2.1.{patch} (external, sdk-cli)"))
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let (status, _, text) = common::send(&gateway, request).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let sent = upstream.received().pop().unwrap();
        assert_eq!(sent.headers.contains_key("x-claude-1p-request-class"), patch >= 345);
        assert_eq!(sent.body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(
            sent.body["messages"][1]["content"],
            json!([{"type":"text","text":" "},{"type":"text","text":"go"}])
        );
        assert!(sent.body["system"][0]["text"].as_str().unwrap().contains("cc_entrypoint=sdk-cli;"));
        let metadata: Value = serde_json::from_str(sent.body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(metadata.as_object().unwrap().len(), 3);
    }
    let _ = call(&gateway, "/v1/messages", body).await;
    let sent = upstream.received().pop().unwrap();
    assert_eq!(sent.headers["user-agent"], "claude-cli/2.1.354 (external, cli)");
    assert_eq!(sent.headers["x-claude-1p-request-class"], "main");
}

#[tokio::test]
async fn withheld_private_events_leave_no_gap_in_the_sequence_numbers() {
    let upstream = start(vec![(
        "ready",
        reply(|_, body| {
            let mut events = responses_hello_events(&body);
            events.insert(1, json!({"type":"codex.rate_limits"}));
            events.insert(3, json!({"type":"response.metadata","metadata":{}}));
            for (number, event) in events.iter_mut().enumerate() {
                event["sequence_number"] = number.into();
            }
            // An event without a number takes no place in the count.
            events.insert(2, json!({"type":"responsesapi.websocket_timing"}));
            sse(&events)
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let question = json!({"model":"gpt-5.4","input":"question","stream":true}).to_string();
    for (originator, expected) in [("another", vec![0, 1, 2]), ("codex_cli_rs", vec![0, 1, 2, 3, 4])] {
        let request = common::request("/v1/responses").header("originator", originator);
        let (_, _, text) = common::send(&gateway, request.body(question.clone().into()).unwrap()).await;
        let numbers = events(&text).iter().filter_map(|event| event["sequence_number"].as_u64()).collect::<Vec<_>>();
        assert_eq!(numbers, expected, "{originator}: {text}");
    }
}
