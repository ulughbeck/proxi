//! Gzip request bodies, as Claude Code sends them. Anthropic accepts only gzip: it answers zstd with 400 and br with
//! 415. Reference: CLIProxyAPI 57bf1812, `helps/claude_request_gzip.go`.

use std::io::Write;

use serde_json::Value;

/// Claude Code compresses bodies from this size on.
const MIN_BYTES: usize = 4096;

/// The body gzipped, or `None` when it is too small or does not shrink.
pub(super) fn gzip(body: &[u8]) -> Option<Vec<u8>> {
    if body.len() < MIN_BYTES {
        return None;
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::with_capacity(body.len() / 4), flate2::Compression::default());
    encoder.write_all(body).ok()?;
    let compressed = encoder.finish().ok()?;
    (compressed.len() < body.len()).then_some(compressed)
}

/// Whether an error answer refuses the request body's encoding. A 415 always does. A 400 does only when its error
/// type, code, or message names the encoding, so an ordinary invalid request is not uploaded twice. Reference:
/// CLIProxyAPI 57bf1812, `claudeRejectedRequestEncoding` and `isClaudeEncodingRejectionBody`.
pub(super) fn refused(status: u16, error: &Value) -> bool {
    match status {
        415 => true,
        400 => error.as_str().map_or_else(|| refused_body(error), |text| refused_message(&text.to_lowercase())),
        _ => false,
    }
}

fn refused_body(body: &Value) -> bool {
    let field = |value: &Value| value.as_str().map(|text| text.trim().to_lowercase()).unwrap_or_default();
    let mut kind = field(&body["error"]["type"]);
    if kind.is_empty() {
        kind = Some(field(&body["type"])).filter(|kind| kind != "error").unwrap_or_default();
    }
    let mut code = field(&body["error"]["code"]);
    if code.is_empty() {
        code = field(&body["code"]);
    }
    let mut message = field(&body["error"]["message"]);
    if message.is_empty() {
        message = field(&body["message"]);
    }
    if kind.starts_with("request_body_encoding_") || code.starts_with("request_body_encoding_") {
        return true;
    }
    !message.is_empty() && refused_message(&message)
}

/// `message` is lowercase.
fn refused_message(message: &str) -> bool {
    let codes =
        ["request_body_encoding_unsupported", "request_body_encoding_invalid", "request_body_encoding_malformed"];
    if codes.iter().any(|code| standalone(message, code).next().is_some()) {
        return true;
    }
    if !names_header(message) {
        return false;
    }
    [
        "unsupported",
        "not supported",
        "not accepted",
        "not allowed",
        "unrecognized",
        "unknown content-encoding",
        "unknown content encoding",
        "unknown encoding",
        "invalid content-encoding",
        "invalid content encoding",
        "invalid encoding",
        "invalid header",
        "bad content-encoding",
        "bad content encoding",
        "disallowed content-encoding",
        "disallowed content encoding",
        "failed to decode",
        "failed to decompress",
        "cannot decode",
        "cannot decompress",
        "decompression",
        "corrupt",
        "malformed",
        "rejected",
    ]
    .iter()
    .any(|phrase| message.contains(phrase))
}

fn ident(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-' | b'/')
}

fn quote(byte: u8) -> bool {
    matches!(byte, b'\'' | b'"' | b'`')
}

/// Each place `token` stands alone in `message`, not as part of a longer name or a dotted path, as its start and end.
fn standalone<'a>(message: &'a str, token: &'a str) -> impl Iterator<Item = (usize, usize)> + 'a {
    let bytes = message.as_bytes();
    message.match_indices(token).map(|(start, _)| (start, start + token.len())).filter(move |&(start, end)| {
        let left = start == 0 || (!ident(bytes[start - 1]) && bytes[start - 1] != b'.');
        let right = end == bytes.len()
            || (!ident(bytes[end]) && !(bytes[end] == b'.' && end + 1 < bytes.len() && ident(bytes[end + 1])));
        left && right
    })
}

/// Whether `message` names the HTTP Content-Encoding header itself, rather than a tool parameter or schema property
/// of that name.
fn names_header(message: &str) -> bool {
    let bytes = message.as_bytes();
    ["content-encoding", "content encoding"].iter().any(|needle| {
        standalone(message, needle).any(|(start, end)| {
            let quoted = (start > 0 && quote(bytes[start - 1])) || (end < bytes.len() && quote(bytes[end]));
            !after_other_noun(&message[..start]) && (!quoted || beside_header(message, start, end))
        })
    })
}

fn beside_header(message: &str, start: usize, end: usize) -> bool {
    let before = message[..start].trim_end_matches([' ', '\t', '\'', '"', ':']);
    let after = message[end..].trim_start_matches([' ', '\t', '\'', '"', ':']);
    before.ends_with("header") || after.starts_with("header")
}

fn after_other_noun(prefix: &str) -> bool {
    let trimmed = prefix.trim_end_matches([' ', '\t', '\'', '"', ':', '(', '[']);
    [
        "parameter",
        "param",
        "property",
        "field",
        "argument",
        "arg",
        "attribute",
        "key",
        "column",
        "tool",
        "tools",
        "schema",
        "input",
        "name",
    ]
    .iter()
    .any(|noun| trimmed.strip_suffix(noun).is_some_and(|rest| rest.as_bytes().last().is_none_or(|&byte| !ident(byte))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn error(kind: &str, message: &str) -> Value {
        json!({"type":"error","error":{"type":kind,"message":message}})
    }

    #[test]
    fn only_large_bodies_that_shrink_are_compressed() {
        assert!(gzip(&[b'a'; MIN_BYTES - 1]).is_none());
        let body = "compressible input ".repeat(400).into_bytes();
        let compressed = gzip(&body).unwrap();
        let mut plain = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(compressed.as_slice()), &mut plain).unwrap();
        assert_eq!(plain, body);
        // Bytes with no repetition grow under gzip.
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let noise: Vec<u8> = (0..MIN_BYTES * 2)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        assert!(gzip(&noise).is_none());
    }

    #[test]
    fn only_refusals_of_the_encoding_are_retried() {
        let invalid = "invalid_request_error";
        assert!(refused(415, &Value::Null));
        assert!(refused(400, &error(invalid, "Unsupported Content-Encoding \"gzip\"")));
        assert!(refused(400, &error("request_body_encoding_unsupported", "unsupported encoding")));
        assert!(refused(400, &json!({"code":"request_body_encoding_invalid"})));
        assert!(refused(400, &error(invalid, "header 'content-encoding' is not accepted")));
        assert!(!refused(400, &error(invalid, "prompt is too long")));
        assert!(!refused(400, &error(invalid, "tools.0.input_schema.properties.content-encoding: invalid schema")));
        assert!(!refused(400, &error(invalid, "Tool parameter 'content-encoding' is not supported")));
        assert!(!refused(
            400,
            &error(invalid, "tools.0.input_schema.properties.request_body_encoding: invalid schema")
        ));
        assert!(!refused(400, &Value::Null));
        assert!(!refused(413, &error(invalid, "Unsupported Content-Encoding")));
    }
}
