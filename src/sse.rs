//! Minimal incremental Server-Sent-Events decoder / encoder.

#[derive(Debug, Clone, Default)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Default)]
pub struct SseDecoder {
    buf: Vec<u8>,
    /// How much of `buf` is known to hold no line ending, so a long line arriving in many chunks is scanned once.
    scanned: usize,
    /// The last line ended with a carriage return, so a line feed right after it belongs to the same ending.
    after_cr: bool,
    /// A line has been read, so a byte order mark can no longer start the stream.
    started: bool,
    event: Option<String>,
    data: Vec<String>,
}

impl SseDecoder {
    pub fn pending_len(&self) -> usize {
        self.buf.len() + self.data.iter().map(String::len).sum::<usize>()
    }

    /// Lines end with a line feed, a carriage return, or both, as the SSE specification allows.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut start = 0;
        let mut from = self.scanned;
        while let Some(pos) = self.buf[from..].iter().position(|&b| b == b'\n' || b == b'\r') {
            let end = from + pos;
            let ending = self.buf[end];
            if std::mem::take(&mut self.after_cr) && ending == b'\n' && end == start {
                start = end + 1;
                from = start;
                continue;
            }
            self.after_cr = ending == b'\r';
            let slice = &self.buf[start..end];
            let line = String::from_utf8_lossy(slice);
            let started = std::mem::replace(&mut self.started, true);
            process_line(&line, started, &mut self.event, &mut self.data, &mut out);
            start = end + 1;
            from = start;
        }
        if start < self.buf.len() {
            self.after_cr = false;
        }
        self.buf.drain(..start);
        self.scanned = self.buf.len();
        out
    }

    /// Flush a trailing event without a terminating blank line.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let bytes = std::mem::take(&mut self.buf);
            let line = String::from_utf8_lossy(&bytes);
            let started = std::mem::replace(&mut self.started, true);
            process_line(&line, started, &mut self.event, &mut self.data, &mut out);
        }
        self.scanned = 0;
        dispatch(&mut self.event, &mut self.data, &mut out);
        out
    }
}

fn process_line(
    line: &str,
    started: bool,
    event: &mut Option<String>,
    data: &mut Vec<String>,
    out: &mut Vec<SseEvent>,
) {
    let line = if started { line } else { line.trim_start_matches('\u{feff}') };
    if line.is_empty() {
        dispatch(event, data, out);
        return;
    }
    if line.starts_with(':') {
        return;
    }
    let (field, value) = match line.split_once(':') {
        Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
        None => (line, ""),
    };
    match field {
        "event" => *event = Some(value.to_string()),
        "data" => data.push(value.to_string()),
        _ => {}
    }
}

fn dispatch(event: &mut Option<String>, data: &mut Vec<String>, out: &mut Vec<SseEvent>) {
    if data.is_empty() {
        *event = None;
        return;
    }
    let payload = if data.len() == 1 {
        data.pop().expect("one data line")
    } else {
        let joined = data.join("\n");
        data.clear();
        joined
    };
    out.push(SseEvent { event: event.take(), data: payload });
}

pub fn frame(event: Option<&str>, data: &str) -> String {
    let extra = event.map_or(0, |name| name.len() + 8);
    let mut frame = String::with_capacity(extra + data.len() + 8);
    if let Some(event) = event {
        frame.push_str("event: ");
        frame.push_str(event);
        frame.push('\n');
    }
    for line in data.split('\n') {
        frame.push_str("data: ");
        frame.push_str(line);
        frame.push('\n');
    }
    frame.push('\n');
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_split_chunks() {
        let mut d = SseDecoder::default();
        assert!(d.push(b"event: a\nda").is_empty());
        let evs = d.push(b"ta: {\"x\":1}\n\ndata: two\r\n\r\n");
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].event.as_deref(), Some("a"));
        assert_eq!(evs[0].data, "{\"x\":1}");
        assert_eq!(evs[1].event, None);
        assert_eq!(evs[1].data, "two");
    }

    #[test]
    fn any_line_ending_and_a_byte_order_mark_are_accepted() {
        let mut d = SseDecoder::default();
        let mut evs = d.push("\u{feff}data: one\r\r".as_bytes());
        // A CRLF split across chunks is one line ending, not an extra blank line.
        evs.extend(d.push(b"data: two\r"));
        evs.extend(d.push(b"\ndata: three\r\n\r\n"));
        let data: Vec<_> = evs.iter().map(|event| event.data.as_str()).collect();
        assert_eq!(data, ["one", "two\nthree"]);
    }

    #[test]
    fn a_long_line_in_many_chunks_is_decoded_whole() {
        let mut d = SseDecoder::default();
        assert!(d.push(b"data: ").is_empty());
        for _ in 0..1000 {
            assert!(d.push(b"abcd").is_empty());
        }
        let evs = d.push(b"\n\n");
        assert_eq!(evs[0].data.len(), 4000);
    }

    #[test]
    fn flushes_trailing_event() {
        let mut d = SseDecoder::default();
        assert!(d.push(b"data: tail").is_empty());
        let evs = d.finish();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "tail");
    }
}
