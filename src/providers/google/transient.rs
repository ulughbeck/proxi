//! Antigravity's generic 404. Now and then Google answers a model it serves with a bare "Requested entity was not
//! found.", and asking the same account again a moment later works. Reference: CLIProxyAPI 49b2593c,
//! IsAntigravityTransientNotFoundError.

use std::time::Duration;

use axum::http::HeaderMap;
use serde_json::Value;

/// How often the same account is asked again. Reference: CLIProxyAPI AntigravityMaxTPURetries.
const TRIES: u32 = 3;

/// A generic 404, and the wait it states, if it does.
#[derive(Debug, PartialEq)]
pub(super) struct Missing {
    pub stated: Option<Duration>,
}

impl Missing {
    /// Reads an HTTP answer, or an error inside a 200 whose code `formats/gemini.rs` has turned into an HTTP status.
    pub fn read(status: u16, headers: &HeaderMap, body: &Value) -> Option<Self> {
        (status == 404 && generic(body)).then(|| Self { stated: stated(headers, body) })
    }

    /// The pause before the same account is asked again, after `tried` such retries, or `None` when another account
    /// should take the request, as after an answer that states a wait. Reference: CLIProxyAPI
    /// AntigravityTPURetryBackoff and shouldAntigravitySameAuthMicroRetry.
    pub fn again(&self, tried: u32) -> Option<Duration> {
        (self.stated.is_none() && tried < TRIES).then(|| Duration::from_millis(100 << tried))
    }
}

fn generic_message(text: &str) -> bool {
    let text = text.trim();
    text.strip_suffix('.').unwrap_or(text).eq_ignore_ascii_case("Requested entity was not found")
}

/// Anything but null and blank text.
fn present(value: &Value) -> bool {
    !value.is_null() && value.as_str().is_none_or(|text| !text.trim().is_empty())
}

/// An integer written as a number or as a string holding one. Reference: CLIProxyAPI ParseExactJSONInt64.
fn integer(value: &Value) -> Option<i64> {
    let number =
        |value: &Value| value.as_i64().or_else(|| value.as_f64().filter(|n| n.fract() == 0.0).map(|n| n as i64));
    match value {
        Value::String(text) => serde_json::from_str::<Value>(text).ok().as_ref().and_then(number),
        value => number(value),
    }
}

/// Whether an error object says anything at all. A code of 0 does not. Reference: CLIProxyAPI
/// HasNonEmptyGoogleRPCErrorFields.
fn says(error: &Value) -> bool {
    error.as_object().into_iter().flatten().any(|(key, value)| {
        present(value)
            && value.as_array().is_none_or(|items| !items.is_empty())
            && !(key == "code" && integer(value) == Some(0))
    })
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// Details with a reason describe a real refusal, and so does any ErrorInfo.
fn explained(details: &Value) -> bool {
    items(details).any(|detail| {
        detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo"
            || detail["reason"].as_str().is_some_and(|reason| !reason.trim().is_empty())
    })
}

/// Whether an error object explains itself as something other than a generic 404. Reference: CLIProxyAPI
/// inspectAntigravityNotFoundRPCEnvelope.
fn specific(error: &Value) -> bool {
    let other_message =
        |message: &Value| present(message) && message.as_str().is_some_and(|text| !generic_message(text));
    let named = |value: &Value| value.as_str().is_some_and(|text| text.trim().eq_ignore_ascii_case("NOT_FOUND"));
    says(error)
        && (explained(&error["details"])
            || present(&error["type"])
            || items(&error["errors"]).any(|entry| {
                let reason = entry["reason"].as_str().unwrap_or_default().trim();
                !(reason.is_empty() || reason.eq_ignore_ascii_case("notFound")) || other_message(&entry["message"])
            })
            || other_message(&error["message"])
            || (present(&error["status"]) && !named(&error["status"]))
            || (present(&error["code"]) && !named(&error["code"]) && !matches!(integer(&error["code"]), Some(5 | 404))))
}

/// The objects a body can hold an error in: itself, or each element of a streamed array.
fn roots(body: &Value) -> impl Iterator<Item = &Value> {
    body.as_array().map_or(std::slice::from_ref(body), Vec::as_slice).iter().filter(|root| root.is_object())
}

/// Whether a body holds the generic error and nothing else that would explain it.
fn generic(body: &Value) -> bool {
    let explains = |root: &Value| {
        [root, &root["response"]]
            .into_iter()
            .any(|object| present(&object["type"]) || explained(&object["details"]) || specific(&object["error"]))
    };
    if roots(body).any(explains) {
        return false;
    }
    // The first error that says anything must be the generic one. An error that is not an object never is.
    roots(body)
        .map(|root| if root["error"].is_null() { &root["response"]["error"] } else { &root["error"] })
        .find(|error| if error.is_object() { says(error) } else { present(error) })
        .is_some_and(|error| error["message"].as_str().is_some_and(generic_message))
}

/// The longest wait the headers or any detail state. Zero is none. Reference: CLIProxyAPI
/// MaxAntigravityNotFoundRetryDelayWithHeaders, and `retry-after-ms` before `retry-after` as
/// parseRetryAfterHeaderDuration reads them.
fn stated(headers: &HeaderMap, body: &Value) -> Option<Duration> {
    let header = |name| crate::providers::header(headers, name);
    let header = header("retry-after-ms")
        .and_then(|text| text.trim().parse().ok())
        .map(Duration::from_millis)
        .or_else(|| header("retry-after").and_then(crate::providers::retry_after));
    let details = roots(body).flat_map(|root| {
        let response = &root["response"];
        [&root["details"], &root["error"]["details"], &response["details"], &response["error"]["details"]]
    });
    let waits = details.flat_map(items).flat_map(|detail| {
        let message = (detail["@type"] == "type.googleapis.com/google.rpc.LocalizedMessage")
            .then(|| detail["message"].as_str())
            .flatten()
            .unwrap_or_default();
        super::detail_delay(detail).into_iter().chain(super::worded_delays(message))
    });
    waits.chain(header).max().filter(|wait| !wait.is_zero())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(body: &str) -> Option<Missing> {
        Missing::read(404, &HeaderMap::new(), &serde_json::from_str(body).unwrap())
    }

    const GENERIC: &str = r#"{"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}}"#;

    #[test]
    fn only_a_bare_not_found_is_transient() {
        for body in [
            GENERIC,
            r#"[{"error":{"code":404,"message":" requested entity was not found ","status":"NOT_FOUND","details":[]}}]"#,
            r#"{"response":{"error":{"code":5,"message":"Requested entity was not found."}}}"#,
            r#"{"error":{"code":"404","message":"Requested entity was not found.","errors":[{"reason":"notFound","message":"Requested entity was not found."}]}}"#,
            r#"[{"candidates":[]},{"error":{"message":"Requested entity was not found."}}]"#,
        ] {
            assert_eq!(read(body), Some(Missing { stated: None }), "{body}");
        }
        for body in [
            "null",
            "{}",
            r#"{"error":"Requested entity was not found."}"#,
            r#"{"error":{"code":404,"message":"models/gemini-x is not found","status":"NOT_FOUND"}}"#,
            r#"{"error":{"code":404,"status":"NOT_FOUND"}}"#,
            r#"{"error":{"code":404,"message":"Requested entity was not found.","type":"model_not_found"}}"#,
            r#"{"error":{"code":403,"message":"Requested entity was not found."}}"#,
            r#"{"error":{"code":404,"message":"Requested entity was not found.","status":"INTERNAL"}}"#,
            r#"{"error":{"code":404,"message":"Requested entity was not found.","details":[{"reason":"MODEL_GONE"}]}}"#,
            r#"{"error":{"code":404,"message":"Requested entity was not found.","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo"}]}}"#,
            r#"{"error":{"code":404,"message":"Requested entity was not found.","errors":[{"reason":"modelNotFound"}]}}"#,
            r#"[{"error":{"code":404,"message":"Requested entity was not found."}},{"error":{"code":500,"message":"boom"}}]"#,
            r#"{"message":"Requested entity was not found.","code":404,"details":[]}"#,
        ] {
            assert_eq!(read(body), None, "{body}");
        }
        assert_eq!(Missing::read(400, &HeaderMap::new(), &serde_json::from_str(GENERIC).unwrap()), None);
    }

    #[test]
    fn the_same_account_is_asked_again_three_times_unless_a_wait_is_stated() {
        let pauses = (0..5).map(|tried| read(GENERIC).unwrap().again(tried)).collect::<Vec<_>>();
        let ms = |ms| Some(Duration::from_millis(ms));
        assert_eq!(pauses, [ms(100), ms(200), ms(400), None, None]);

        let told = json!({"error":{"code":404,"message":"Requested entity was not found.","details":[
            {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"2s"},
            {"@type":"type.googleapis.com/google.rpc.LocalizedMessage","message":"Retry after 1s or after 7s"}]}});
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "3".parse().unwrap());
        let missing = Missing::read(404, &headers, &told).unwrap();
        assert_eq!((missing.stated, missing.again(0)), (ms(7000), None));
        // Zero states nothing, and `retry-after-ms` comes before `retry-after`.
        let bare = serde_json::from_str(GENERIC).unwrap();
        headers.insert("retry-after", "0".parse().unwrap());
        assert_eq!(Missing::read(404, &headers, &bare).unwrap().stated, None);
        headers.insert("retry-after", "9".parse().unwrap());
        headers.insert("retry-after-ms", "1500".parse().unwrap());
        assert_eq!(Missing::read(404, &headers, &bare).unwrap().stated, ms(1500));
    }
}
