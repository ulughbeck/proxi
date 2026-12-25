//! Chat array content, Gemini finish reasons after a refusal, and nested custom Chat tools.

use proxi::formats::{self, End};
use proxi::ir::{Aggregate, Event, Finish, Format, Part, Upstream};
use proxi::sse::SseEvent;
use serde_json::json;

fn aggregate(events: &[Event]) -> Aggregate {
    let mut aggregate = Aggregate::default();
    for event in events {
        aggregate.push(event);
    }
    aggregate
}

#[test]
fn chat_array_content_keeps_thinking_and_text_in_order() {
    let parts = json!([
        {"type":"thinking","thinking":"plan"},
        {"type":"text","text":"Hello"},
        {"type":"reasoning","text":" more"},
        {"type":"image_url","image_url":{"url":"x"}},
        {"type":"text","text":" world"}
    ]);
    let full = json!({"choices":[{"message":{"content":parts},"finish_reason":"stop"}]});
    let mut streamed = Vec::new();
    let mut parser = formats::parser(Upstream::Chat);
    parser.feed(
        &SseEvent {
            event: None,
            data: json!({"choices":[{"delta":{"content":parts},"finish_reason":null}]}).to_string(),
        },
        &mut streamed,
    );
    for events in [formats::full_to_events(Upstream::Chat, &full), streamed] {
        let sequence: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Reasoning(text) => Some(format!("r:{text}")),
                Event::Text(text) => Some(format!("t:{text}")),
                _ => None,
            })
            .collect();
        assert_eq!(sequence, ["r:plan", "t:Hello", "r: more", "t: world"]);
    }
    let answer = aggregate(&formats::full_to_events(Upstream::Chat, &full));
    assert_eq!(answer.text(), "Hello world");
}

#[test]
fn trailing_empty_gemini_finish_reason_keeps_the_refusal() {
    let usage = json!({"promptTokenCount":3,"candidatesTokenCount":1});
    let first = SseEvent {
        event: None,
        data: json!({"candidates":[{"finishReason":"SAFETY"}],"usageMetadata":usage}).to_string(),
    };
    let trailing =
        SseEvent { event: None, data: json!({"candidates":[{"finishReason":" "}],"usageMetadata":usage}).to_string() };
    let mut parser = formats::parser(Upstream::Gemini);
    let mut events = Vec::new();
    parser.feed(&first, &mut events);
    parser.feed(&trailing, &mut events);
    assert_eq!(parser.end(&trailing), Some(End::Incomplete));
    let finishes: Vec<_> = events.iter().filter(|event| matches!(event, Event::Finish(_))).collect();
    assert_eq!(finishes.len(), 1);
    assert!(matches!(finishes[0], Event::Finish(Finish::Filter)));
}

#[test]
fn an_unspecified_gemini_finish_reason_does_not_end_the_turn() {
    let usage = json!({"promptTokenCount":3,"candidatesTokenCount":1});
    let placeholder = SseEvent {
        event: None,
        data: json!({"candidates":[{"content":{"parts":[{"text":"Hel"}]},"finishReason":"FINISH_REASON_UNSPECIFIED"}],
            "usageMetadata":usage})
        .to_string(),
    };
    let mut parser = formats::parser(Upstream::Gemini);
    let mut events = Vec::new();
    parser.feed(&placeholder, &mut events);
    assert_eq!(parser.end(&placeholder), None);
    assert!(!events.iter().any(|event| matches!(event, Event::Finish(_))));
}

#[test]
fn response_done_ends_a_responses_stream_by_its_status() {
    let parser = formats::parser(Upstream::Responses);
    for (status, end) in [("completed", End::Completed), ("incomplete", End::Incomplete), ("failed", End::Failed)] {
        let done = SseEvent {
            event: None,
            data: json!({"type":"response.done","response":{"status":status,"output":[]}}).to_string(),
        };
        assert_eq!(parser.end(&done), Some(end), "{status}");
        assert!(parser.response(&done).is_some(), "{status}");
    }
}

#[test]
fn nested_custom_chat_tool_round_trips_as_a_custom_tool() {
    let request = json!({
        "model":"m",
        "tools":[{"type":"custom","custom":{"name":"apply_patch","description":"Patch files",
            "format":{"type":"grammar","grammar":{"syntax":"lark","definition":"start: x"}}}}],
        "tool_choice":{"type":"custom","custom":{"name":"apply_patch"}},
        "messages":[
            {"role":"user","content":"go"},
            {"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"custom","custom":{"name":"apply_patch","input":"*** Begin"}}]},
            {"role":"tool","tool_call_id":"call_1","content":"ok"}
        ]
    });
    let (body, sent) = formats::translate(Format::Chat, Upstream::Responses, &request, "gpt-test", None).unwrap();
    assert_eq!(body["tools"][0]["type"], "custom");
    assert_eq!(body["tools"][0]["name"], "apply_patch");
    // The model writes raw input, so it reads the client's own description and the grammar, in the Responses shape.
    assert_eq!(body["tools"][0]["description"], "Patch files");
    assert_eq!(body["tools"][0]["format"], json!({"type":"grammar","syntax":"lark","definition":"start: x"}));
    assert_eq!(body["tool_choice"]["name"], "apply_patch");
    // Claude has no freeform tools, so its function describes the grammar.
    let (claude, _) = formats::translate(Format::Chat, Upstream::Claude, &request, "claude-test", None).unwrap();
    let description = claude["tools"][0]["description"].as_str().unwrap();
    assert!(description.contains("must follow this lark grammar:\nstart: x"), "{description}");
    let call = body["input"].as_array().unwrap().iter().find(|item| item["type"] == "custom_tool_call").unwrap();
    assert_eq!(call["name"], "apply_patch");
    assert!(call["input"].as_str().unwrap().contains("*** Begin"));
    let parsed = formats::parse_request(Format::Chat, &request).unwrap();
    assert!(parsed.custom_tools.keys().eq(["apply_patch"]));
    assert!(parsed.messages.iter().flat_map(|message| &message.parts).any(
        |part| matches!(part, Part::ToolCall { name, args, .. } if name == "apply_patch" && args.contains("*** Begin"))
    ));

    // The model's next call comes back in Chat's custom shape, with its raw input.
    let answer = json!({"id":"resp_1","status":"completed","output":[
        {"type":"custom_tool_call","call_id":"call_2","name":"apply_patch","input":"*** End"}]});
    let answer = aggregate(&formats::full_to_events(Upstream::Responses, &answer));
    let rendered = formats::render_full(Format::Chat, &answer, "m", &sent);
    assert_eq!(
        rendered["choices"][0]["message"]["tool_calls"][0],
        json!({"id":"call_2","type":"custom","custom":{"name":"apply_patch","input":"*** End"}})
    );

    let nameless = json!({"model":"m","tools":[{"type":"custom","custom":{}}],"messages":[]});
    assert!(formats::translate(Format::Chat, Upstream::Responses, &nameless, "gpt-test", None).is_err());
}
