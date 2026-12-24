//! Bounded metering view of a provider JSON envelope. The wire bytes are
//! forwarded separately and never modified. Keep small envelopes verbatim.
//! For large responses, the usage, error and session fields we read all live
//! outside arrays. Skip generated arrays and oversized strings incrementally,
//! then let serde_json parse the remaining envelope (including nested usage).
use serde_json::Value;

const MAX_BYTES: usize = 128 * 1024;
const MAX_STRING_BYTES: usize = 4096;

#[derive(Default)]
pub(super) struct UsageEnvelope {
    bytes: Vec<u8>,
    projection: Option<Projection>,
    overflowed: bool,
}

#[derive(Default)]
struct Projection {
    array_depth: usize,
    string_start: Option<usize>,
    escaped: bool,
    oversized: bool,
}

impl UsageEnvelope {
    pub(super) fn push(&mut self, byte: u8) {
        if self.overflowed {
            return;
        }
        if self.projection.is_none() && self.bytes.len() == MAX_BYTES {
            let mut projection = Projection::default();
            let mut compact = Vec::new();
            for &byte in &self.bytes {
                projection.push(&mut compact, byte);
            }
            self.bytes = compact;
            self.projection = Some(projection);
        }
        if let Some(projection) = &mut self.projection {
            projection.push(&mut self.bytes, byte);
            if self.bytes.len() > MAX_BYTES {
                self.overflowed = true;
                self.bytes.clear();
                tracing::warn!("provider metering metadata exceeds the envelope limit");
            }
        } else {
            self.bytes.push(byte);
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.bytes.is_empty() && !self.overflowed
    }

    pub(super) fn value(&self) -> Option<Value> {
        if self.overflowed
            || self
                .projection
                .as_ref()
                .is_some_and(|p| p.array_depth != 0 || p.string_start.is_some())
        {
            return None;
        }
        serde_json::from_slice(&self.bytes).ok()
    }
}

impl Projection {
    fn push(&mut self, out: &mut Vec<u8>, byte: u8) {
        if let Some(start) = self.string_start {
            let end = !self.escaped && byte == b'"';
            self.escaped = !self.escaped && byte == b'\\';
            if self.array_depth == 0 {
                if end || !self.oversized {
                    out.push(byte);
                }
                if !end && out.len() - start > MAX_STRING_BYTES {
                    // Never cut an escape or a multibyte character in half.
                    out.truncate(start);
                    self.oversized = true;
                }
            }
            if end {
                self.string_start = None;
                self.oversized = false;
            }
            return;
        }
        match byte {
            b'"' => {
                if self.array_depth == 0 {
                    out.push(byte);
                }
                self.string_start = Some(out.len());
            }
            b'[' => {
                if self.array_depth == 0 {
                    out.push(byte);
                }
                self.array_depth += 1;
            }
            b']' if self.array_depth > 0 => {
                self.array_depth -= 1;
                if self.array_depth == 0 {
                    out.push(byte);
                }
            }
            _ if self.array_depth == 0 && !byte.is_ascii_whitespace() => out.push(byte),
            _ => {}
        }
    }
}
