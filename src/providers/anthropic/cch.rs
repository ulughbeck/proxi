//! Claude Code's request signature: five hex digits in the billing system block, an xxHash64 of the final body
//! bytes. Claude Code pointed at a proxy omits it, because the proxy is not a first-party host, so every
//! subscription request is signed here. Reference: CLIProxyAPI claude_signing.go.

use serde_json::{Value, json};

use crate::{Error, Result};

const SEED: u64 = 0x4D65_9218_E32A_3268;
const BILLING: &str = "x-anthropic-billing-header:";
/// Holds the signature's place until the body is serialized. It is not hex, so it cannot be a real signature.
const MARKER: &str = "cch=proxi;";

/// Puts the signature marker in the billing block, adding the block when the request has a system prompt but
/// no billing block. A request without a system prompt is sent unsigned, as Claude Code's own helpers are.
pub fn mark(body: &mut Value, version: &str, entrypoint: &str) {
    let billing = body["system"][0]["text"].as_str().filter(|text| text.starts_with(BILLING)).map(String::from);
    let text = match billing {
        Some(text) => text,
        None if body.get("system").is_some_and(|system| !system.is_null()) => {
            let fallback = super::cloak::billing_header(super::cloak::first_user_text(body).1, version, entrypoint);
            let block = json!({"type":"text","text":fallback});
            body["system"] = match body["system"].take() {
                Value::String(text) => json!([block, {"type":"text","text":text}]),
                Value::Array(mut blocks) => {
                    blocks.insert(0, block);
                    Value::Array(blocks)
                }
                _ => json!([block]),
            };
            fallback
        }
        None => return,
    };
    // A client signature covers a different body, so it is replaced.
    let marked = match signature(&text) {
        Some(start) => format!("{}{MARKER}{}", &text[..start], &text[start + MARKER.len()..]),
        None => {
            let Some(entrypoint) = text.find("cc_entrypoint=") else { return };
            let Some(end) = text[entrypoint..].find(';') else { return };
            let at = entrypoint + end + 1;
            format!("{} {MARKER}{}", &text[..at], &text[at..])
        }
    };
    body["system"][0]["text"] = marked.into();
}

/// The start of an existing `cch=<5 lowercase hex>;` in a billing block.
fn signature(text: &str) -> Option<usize> {
    text.match_indices("cch=").map(|(start, _)| start).find(|start| {
        text.as_bytes().get(start + 4..start + 10).is_some_and(|digits| {
            digits[5] == b';' && digits[..5].iter().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
    })
}

/// Replaces the marker with the signature over the body as it will be sent. Only the billing block is searched,
/// since a conversation about proxi can hold the marker's text too. Reference: CLIProxyAPI signAnthropicMessagesBody,
/// which reads and writes `system.0.text`.
pub fn sign(mut body: Vec<u8>) -> Result<Vec<u8>> {
    let marker = billing_text(&body).and_then(|text| {
        let at = body[text.clone()].windows(MARKER.len()).position(|window| window == MARKER.as_bytes())?;
        Some(text.start + at)
    });
    let Some(at) = marker else { return Ok(body) };
    let digits = at + 4..at + 9;
    body[digits.clone()].copy_from_slice(b"00000");
    let hash =
        hash_normalized(&body).ok_or_else(|| Error::InvalidRequest("cannot sign the Claude request body".into()))?;
    body[digits].copy_from_slice(format!("{:05x}", hash & 0xF_FFFF).as_bytes());
    Ok(body)
}

/// Computes Claude Code's xxHash64 over the normalized hash view without copying the request body.
fn hash_normalized(body: &[u8]) -> Option<u64> {
    use std::hash::Hasher;
    let edits = normalized_edits(body)?;
    let mut hasher = twox_hash::XxHash64::with_seed(SEED);
    let mut last = 0;
    for (start, end) in edits {
        if start < last || end > body.len() {
            return None;
        }
        hasher.write(&body[last..start]);
        last = end;
    }
    hasher.write(&body[last..]);
    Some(hasher.finish())
}

fn normalized_edits(body: &[u8]) -> Option<Vec<(usize, usize)>> {
    let mut scanner = Scanner { body, pos: 0, edits: Vec::new() };
    scanner.value(true)?;
    scanner.whitespace();
    if scanner.pos != body.len() {
        return None;
    }
    scanner.edits.sort_unstable();
    Some(scanner.edits)
}

/// Claude Code's hash view: every `model` string is emptied and the dispatch-only `max_tokens`, `fallbacks`,
/// and `fallback_credit_token` members are removed, without reserializing the JSON.
#[cfg(test)]
fn normalize(body: &[u8]) -> Option<Vec<u8>> {
    let edits = normalized_edits(body)?;
    let mut out = Vec::with_capacity(body.len());
    let mut last = 0;
    for (start, end) in edits {
        if start < last || end > body.len() {
            return None;
        }
        out.extend_from_slice(&body[last..start]);
        last = end;
    }
    out.extend_from_slice(&body[last..]);
    Some(out)
}

/// Where the top-level `system[0].text` string is in the serialized body.
fn billing_text(body: &[u8]) -> Option<std::ops::Range<usize>> {
    let mut scanner = Scanner { body, pos: 0, edits: Vec::new() };
    scanner.member(b"\"system\"")?;
    scanner.consume(b'[').then_some(())?;
    scanner.member(b"\"text\"")?;
    let (start, end) = scanner.string()?;
    Some(start..end)
}

struct Member {
    start: usize,
    end: usize,
    comma_before: Option<usize>,
    comma_after: Option<usize>,
    excluded: bool,
}

struct Scanner<'a> {
    body: &'a [u8],
    pos: usize,
    edits: Vec<(usize, usize)>,
}

impl Scanner<'_> {
    fn value(&mut self, collect: bool) -> Option<()> {
        self.whitespace();
        match self.body.get(self.pos)? {
            b'{' => self.object(collect),
            b'[' => self.array(collect),
            b'"' => self.string().map(|_| ()),
            _ => {
                let start = self.pos;
                while self.body.get(self.pos).is_some_and(|byte| !b",}] \t\r\n".contains(byte)) {
                    self.pos += 1;
                }
                (self.pos > start).then_some(())
            }
        }
    }

    /// Enters the object at the cursor and stops at the value of its member `key`.
    fn member(&mut self, key: &[u8]) -> Option<()> {
        self.whitespace();
        self.consume(b'{').then_some(())?;
        loop {
            self.whitespace();
            let (start, end) = self.string()?;
            self.whitespace();
            self.consume(b':').then_some(())?;
            self.whitespace();
            if &self.body[start..end] == key {
                return Some(());
            }
            self.value(false)?;
            self.whitespace();
            self.consume(b',').then_some(())?;
        }
    }

    fn object(&mut self, collect: bool) -> Option<()> {
        self.pos += 1;
        self.whitespace();
        if self.consume(b'}') {
            return Some(());
        }
        let mut members = Vec::new();
        let mut comma_before = None;
        loop {
            self.whitespace();
            let start = self.pos;
            let (key_start, key_end) = self.string()?;
            self.whitespace();
            if !self.consume(b':') {
                return None;
            }
            self.whitespace();
            let key = &self.body[key_start..key_end];
            let excluded =
                collect && matches!(key, b"\"max_tokens\"" | b"\"fallbacks\"" | b"\"fallback_credit_token\"");
            if collect && key == b"\"model\"" && self.body.get(self.pos) == Some(&b'"') {
                let (value_start, value_end) = self.string()?;
                self.edit(value_start + 1, value_end - 1);
            } else {
                self.value(collect && !excluded)?;
            }
            let end = self.pos;
            self.whitespace();
            let comma_after = self.consume(b',').then(|| self.pos - 1);
            if collect {
                members.push(Member { start, end, comma_before, comma_after, excluded });
            }
            if comma_after.is_some() {
                comma_before = comma_after;
                continue;
            }
            if !self.consume(b'}') {
                return None;
            }
            break;
        }
        if collect {
            self.remove_excluded(&members);
        }
        Some(())
    }

    /// Removes runs of excluded members with their separating commas, matching Claude Code 2.1.220, which
    /// keeps the preceding comma when an object ends with several excluded members.
    fn remove_excluded(&mut self, members: &[Member]) {
        let mut start = 0;
        while start < members.len() {
            if !members[start].excluded {
                start += 1;
                continue;
            }
            let mut end = start;
            while end + 1 < members.len() && members[end + 1].excluded {
                end += 1;
            }
            let (from, to) = if end + 1 < members.len() {
                (members[start].start, members[end].comma_after.map_or(members[end].end, |comma| comma + 1))
            } else if start > 0 && end > start {
                (members[start].start, members[end].end)
            } else if start > 0 {
                (members[start].comma_before.unwrap_or(members[start].start), members[end].end)
            } else {
                (members[start].start, members[end].end)
            };
            self.edit(from, to);
            start = end + 1;
        }
    }

    fn array(&mut self, collect: bool) -> Option<()> {
        self.pos += 1;
        self.whitespace();
        if self.consume(b']') {
            return Some(());
        }
        loop {
            self.value(collect)?;
            self.whitespace();
            if self.consume(b',') {
                continue;
            }
            return self.consume(b']').then_some(());
        }
    }

    fn string(&mut self) -> Option<(usize, usize)> {
        if self.body.get(self.pos) != Some(&b'"') {
            return None;
        }
        let start = self.pos;
        self.pos += 1;
        while let Some(byte) = self.body.get(self.pos) {
            match byte {
                b'\\' => self.pos += 2,
                b'"' => {
                    self.pos += 1;
                    return Some((start, self.pos));
                }
                _ => self.pos += 1,
            }
        }
        None
    }

    fn edit(&mut self, start: usize, end: usize) {
        if start < end {
            self.edits.push((start, end));
        }
    }

    fn whitespace(&mut self) {
        while self.body.get(self.pos).is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn consume(&mut self, byte: u8) -> bool {
        let found = self.body.get(self.pos) == Some(&byte);
        if found {
            self.pos += 1;
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_view_matches_claude_code() {
        let body = br#"{"model":"claude-opus-5-5","max_tokens":10,"messages":[{"role":"user","content":"{\"model\":\"x\"}"}],"metadata":{"model":"m","fallbacks":[1],"fallback_credit_token":"t"},"stream":true}"#;
        let normalized = String::from_utf8(normalize(body).unwrap()).unwrap();
        assert_eq!(
            normalized,
            r#"{"model":"","messages":[{"role":"user","content":"{\"model\":\"x\"}"}],"metadata":{"model":"",},"stream":true}"#
        );
        // A single trailing excluded member takes its preceding comma.
        assert_eq!(normalize(br#"{"a":1,"max_tokens":2}"#).unwrap(), br#"{"a":1}"#);
        assert_eq!(normalize(br#"{"max_tokens":2}"#).unwrap(), br#"{}"#);
    }

    #[test]
    fn requests_are_signed_over_their_final_bytes() {
        let billing = "x-anthropic-billing-header: cc_version=2.1.321.abc; cc_entrypoint=cli;";
        let mut body = json!({"model":"claude-opus-5-5","system":[{"type":"text","text":billing}],"messages":[]});
        mark(&mut body, super::super::CLAUDE_CODE_VERSION, "cli");
        assert_eq!(body["system"][0]["text"], format!("{billing} cch=proxi;"));
        let signed = String::from_utf8(sign(serde_json::to_vec(&body).unwrap()).unwrap()).unwrap();
        let digits = signed[signed.find("cch=").unwrap() + 4..][..5].to_string();
        assert!(digits.bytes().all(|byte| byte.is_ascii_hexdigit()), "{digits}");
        // The signature is the hash of the body with zeros in its place.
        let zeroed = signed.replace(&format!("cch={digits};"), "cch=00000;");
        let expected = twox_hash::XxHash64::oneshot(SEED, &normalize(zeroed.as_bytes()).unwrap()) & 0xF_FFFF;
        assert_eq!(digits, format!("{expected:05x}"));

        // An existing signature is replaced, and a system prompt without a billing block gets one.
        let mut body = json!({"system":[{"type":"text","text":format!("{billing} cch=0a1b2;")}]});
        mark(&mut body, super::super::CLAUDE_CODE_VERSION, "cli");
        assert_eq!(body["system"][0]["text"], format!("{billing} cch=proxi;"));
        let mut body = json!({"system":"be brief","messages":[{"role":"user","content":"hi"}]});
        mark(&mut body, super::super::CLAUDE_CODE_VERSION, "cli");
        assert!(body["system"][0]["text"].as_str().unwrap().ends_with("cc_entrypoint=cli; cch=proxi;"));
        assert_eq!(body["system"][1]["text"], "be brief");
        let mut body = json!({"messages":[]});
        mark(&mut body, super::super::CLAUDE_CODE_VERSION, "cli");
        assert!(body.get("system").is_none());
    }

    #[test]
    fn the_marker_in_a_message_is_left_alone() {
        // Claude Code sends `messages` before `system`, so a conversation about proxi holds the marker first.
        let billing = "x-anthropic-billing-header: cc_version=2.1.321.abc; cc_entrypoint=cli;";
        let mut body = json!({
            "model":"claude-opus-5-5",
            "messages":[{"role":"user","content":[{"type":"text","text":format!("const MARKER = \"{MARKER}\"")}]}],
            "system":[{"type":"text","text":billing}],
        });
        mark(&mut body, super::super::CLAUDE_CODE_VERSION, "cli");
        let signed: Value = serde_json::from_slice(&sign(serde_json::to_vec(&body).unwrap()).unwrap()).unwrap();
        assert_eq!(signed["messages"], body["messages"]);
        let text = signed["system"][0]["text"].as_str().unwrap();
        assert!(signature(text).is_some(), "{text}");
        // A body with the marker only in a message has nothing to sign.
        let unmarked = serde_json::to_vec(&json!({"messages":body["messages"],"system":"be brief"})).unwrap();
        assert_eq!(sign(unmarked.clone()).unwrap(), unmarked);
    }
}
