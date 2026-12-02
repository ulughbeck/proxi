use proxi::formats::{self, End, StreamParser};
use proxi::ir::{Aggregate, Event, Format, Sig, Upstream};
use proxi::sse::SseEvent;
use serde_json::{Value, json};

fn feed(parser: &mut formats::chat::Parser, value: Value, events: &mut Vec<Event>) -> SseEvent {
    let event = SseEvent { event: None, data: value.to_string() };
    parser.feed(&event, events);
    event
}

#[test]
fn usage_after_finish_and_clean_eof() {
    let mut parser = formats::chat::Parser::default();
    let mut events = Vec::new();
    feed(&mut parser, json!({"choices":[{"delta":{"content":"hello"},"finish_reason":null}]}), &mut events);
    let finish = feed(&mut parser, json!({"choices":[{"delta":{},"finish_reason":"stop"}]}), &mut events);
    assert_eq!(parser.end(&finish), None);
    feed(
        &mut parser,
        json!({"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":5},"completion_tokens_details":{"reasoning_tokens":3}}}),
        &mut events,
    );
    assert_eq!(parser.eof(), Some(End::Completed));
    let done = SseEvent { event: None, data: "[DONE]".into() };
    assert_eq!(parser.end(&done), Some(End::Completed));
    let mut aggregate = Aggregate::default();
    for event in &events {
        aggregate.push(event);
    }
    assert_eq!(aggregate.text(), "hello");
    assert_eq!(aggregate.usage.input, 15);
    assert_eq!(aggregate.usage.reasoning, 3);
    assert_eq!(aggregate.usage.output, 7);
}

#[test]
fn empty_dangling_and_errors_do_not_complete() {
    let mut parser = formats::chat::Parser::default();
    let mut events = Vec::new();
    assert_eq!(parser.eof(), None);
    let done = SseEvent { event: None, data: "[DONE]".into() };
    assert_eq!(parser.end(&done), Some(End::Failed));
    feed(
        &mut parser,
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{"}}]},"finish_reason":"tool_calls"}]}),
        &mut events,
    );
    assert_eq!(parser.eof(), None);
    assert!(events.iter().any(|event| matches!(event, Event::Error { status: 502, .. })));
    let error = feed(&mut parser, json!({"error":{"code":429,"message":"quota"}}), &mut events);
    assert_eq!(parser.end(&error), Some(End::Failed));
    assert!(matches!(events.last(), Some(Event::Error { status: 429, .. })));
}

#[test]
fn reasoning_and_tools_survive_all_clients() {
    let details = json!([{"index":0,"type":"reasoning.encrypted","data":"opaque","format":"anthropic-claude-v1"}]);
    let response = json!({"choices":[{"message":{"content":null,"reasoning_details":details,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"search","arguments":"{\"q\":1}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":2}});
    let mut aggregate = Aggregate::default();
    for event in formats::full_to_events(Upstream::Chat, &response) {
        aggregate.push(&event);
    }
    for format in [Format::Chat, Format::Claude, Format::Responses] {
        let rendered = formats::render_full(format, &aggregate, "anthropic/test", &Default::default());
        let body = match format {
            Format::Chat => json!({"messages":[rendered["choices"][0]["message"].clone()]}),
            Format::Claude => json!({"messages":[{"role":"assistant","content":rendered["content"]}]}),
            Format::Responses => json!({"input":rendered["output"]}),
            Format::Gemini => unreachable!("Gemini clients are not in this list"),
        };
        let request = formats::parse_request(format, &body).unwrap();
        let replay = formats::chat::build_request(&request, "anthropic/test");
        assert_eq!(replay["messages"][0]["reasoning_details"], details, "{format:?}: {replay}");
        assert_eq!(replay["messages"][0]["tool_calls"][0]["function"]["arguments"], "{\"q\":1}");
        assert!(!formats::claude::build_request(&request, "claude-test").to_string().contains("cpx-chat:"));
        assert!(!formats::responses::build_request(&request, "gpt-test").to_string().contains("cpx-chat:"));
    }
}

#[test]
fn streamed_reasoning_and_argument_fragments_merge() {
    let mut parser = formats::chat::Parser::default();
    let mut events = Vec::new();
    for (data, args) in [("abc", "{\"q\":"), ("def", "1}")] {
        feed(
            &mut parser,
            json!({"choices":[{"delta":{"reasoning_details":[{"index":0,"type":"reasoning.encrypted","data":data}],"tool_calls":[{"index":0,"id":if data=="abc" {"call_1"} else {""},"function":{"name":if data=="abc" {"search"} else {""},"arguments":args}}]},"finish_reason":null}]}),
            &mut events,
        );
    }
    feed(&mut parser, json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}), &mut events);
    assert!(
        events
            .iter()
            .any(|event| matches!(event,Event::ReasoningSig(Sig::Chat(details)) if details[0]["data"]=="abcdef"))
    );
    let mut aggregate = Aggregate::default();
    for event in &events {
        aggregate.push(event);
    }
    let rendered = formats::chat::render_full(&aggregate, "test", &Default::default());
    assert_eq!(rendered["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"], "{\"q\":1}");
}

#[test]
fn translated_media_tools_and_budget_keep_their_content() {
    let body = json!({"system":"instructions","thinking":{"type":"enabled","budget_tokens":4096},"messages":[{"role":"user","content":[{"type":"text","text":"inspect"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"aW1n"}},{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"cGRm"}}]}],"tools":[{"name":"inspect","input_schema":{"type":"object"}}],"tool_choice":{"type":"tool","name":"inspect"}});
    let (request, _) = formats::translate(Format::Claude, Upstream::Chat, &body, "anthropic/test", None).unwrap();
    assert_eq!(request["messages"][0]["content"], "instructions");
    assert_eq!(request["messages"][1]["content"][1]["image_url"]["url"], "data:image/png;base64,aW1n");
    assert_eq!(request["messages"][1]["content"][2]["file"]["file_data"], "data:application/pdf;base64,cGRm");
    assert_eq!(request["reasoning"]["max_tokens"], 4096);
    assert_eq!(request["tool_choice"]["function"]["name"], "inspect");
    for part in
        [json!({"type":"input_audio","input_audio":{"data":"abc"}}), json!({"type":"file","file":{"file_id":"owned"}})]
    {
        assert!(
            formats::translate(
                Format::Chat,
                Upstream::Chat,
                &json!({"messages":[{"role":"user","content":[part]}]}),
                "test",
                None
            )
            .is_err()
        );
    }
}
