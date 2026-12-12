//! Bidirectional plain-text clipboard protocol and Windows sync backend.

#[cfg(windows)]
mod win32;

use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use thiserror::Error;

#[cfg(windows)]
pub use crate::win32::spawn_sync;

pub const HEADER_SIZE: usize = 5;
pub const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;

const FORMAT_TEXT: u8 = 0x01;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClipboardError {
    #[error("clipboard payload too large: len={len}, max={max}")]
    PayloadTooLarge { len: usize, max: usize },
    #[error("unsupported clipboard format: 0x{0:02x}")]
    UnsupportedFormat(u8),
    #[error("invalid utf-8 clipboard text")]
    InvalidUtf8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardItem {
    Text(String),
}

impl ClipboardItem {
    /// Encodes as `[format: u8][len: u32 LE][payload...]`.
    pub fn encode(&self) -> Result<Bytes, ClipboardError> {
        match self {
            Self::Text(text) => {
                let raw = text.as_bytes();
                if raw.len() > MAX_CLIPBOARD_BYTES {
                    return Err(ClipboardError::PayloadTooLarge {
                        len: raw.len(),
                        max: MAX_CLIPBOARD_BYTES,
                    });
                }

                let mut buf = BytesMut::with_capacity(HEADER_SIZE + raw.len());
                buf.put_u8(FORMAT_TEXT);
                buf.put_u32_le(raw.len() as u32);
                buf.put_slice(raw);
                Ok(buf.freeze())
            }
        }
    }
}

/// Incremental reassembler for clipboard messages arriving over the control stream.
#[derive(Debug)]
pub struct ClipboardDecoder {
    buf: BytesMut,
    max_bytes: usize,
}

impl Default for ClipboardDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardDecoder {
    pub fn new() -> Self {
        Self::with_max_bytes(MAX_CLIPBOARD_BYTES)
    }

    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            buf: BytesMut::new(),
            max_bytes,
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn next_item(&mut self) -> Result<Option<ClipboardItem>, ClipboardError> {
        if self.buf.len() < HEADER_SIZE {
            return Ok(None);
        }

        let format = self.buf[0];
        let payload_len =
            u32::from_le_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;

        if format != FORMAT_TEXT {
            return Err(ClipboardError::UnsupportedFormat(format));
        }

        if payload_len > self.max_bytes {
            return Err(ClipboardError::PayloadTooLarge {
                len: payload_len,
                max: self.max_bytes,
            });
        }

        let msg_len = HEADER_SIZE + payload_len;
        if self.buf.len() < msg_len {
            return Ok(None);
        }

        self.buf.advance(HEADER_SIZE);
        let payload = self.buf.split_to(payload_len);
        let text = String::from_utf8(payload.to_vec()).map_err(|_| ClipboardError::InvalidUtf8)?;
        Ok(Some(ClipboardItem::Text(text)))
    }
}

/// Tracks the last synchronized clipboard text to suppress ping-pong feedback loops.
#[derive(Debug, Default)]
pub struct EchoGuard {
    last_text: Option<String>,
}

impl EchoGuard {
    pub fn new() -> Self {
        Self { last_text: None }
    }

    /// Returns `true` if a local clipboard change should be sent to the peer.
    pub fn accept_local(&mut self, text: &str) -> bool {
        if self.last_text.as_deref() == Some(text) {
            return false;
        }
        self.last_text = Some(text.to_owned());
        true
    }

    /// Returns `true` if a peer clipboard update should be applied locally.
    pub fn accept_remote(&mut self, text: &str) -> bool {
        if self.last_text.as_deref() == Some(text) {
            return false;
        }
        self.last_text = Some(text.to_owned());
        true
    }

    /// Clears cached state if applying a remote update failed so future retries are not skipped.
    pub fn clear(&mut self) {
        self.last_text = None;
    }
}

#[cfg(test)]
mod tests {
    use super::ClipboardDecoder;
    use super::ClipboardError;
    use super::ClipboardItem;
    use super::EchoGuard;
    use super::HEADER_SIZE;
    use super::MAX_CLIPBOARD_BYTES;

    #[test]
    fn roundtrip_text_item() {
        let item = ClipboardItem::Text("hello 世界\r\nline2".to_owned());
        let raw = item.encode().unwrap();
        assert_eq!(raw[0], 0x01);

        let mut decoder = ClipboardDecoder::new();
        decoder.push(&raw);
        assert_eq!(decoder.next_item(), Ok(Some(item)));
        assert_eq!(decoder.next_item(), Ok(None));
    }

    #[test]
    fn decodes_fragmented_stream() {
        let a = ClipboardItem::Text("first message".to_owned());
        let b = ClipboardItem::Text("second 中文 message".to_owned());

        let mut stream = Vec::new();
        stream.extend_from_slice(&a.encode().unwrap());
        stream.extend_from_slice(&b.encode().unwrap());

        let mut decoder = ClipboardDecoder::new();
        let mut out = Vec::new();
        for chunk in stream.chunks(4) {
            decoder.push(chunk);
            while let Some(item) = decoder.next_item().unwrap() {
                out.push(item);
            }
        }

        assert_eq!(out, vec![a, b]);
    }

    #[test]
    fn rejects_invalid_format_and_oversized_payload() {
        let mut bad_fmt = [0u8; HEADER_SIZE];
        bad_fmt[0] = 0x09;
        let mut decoder = ClipboardDecoder::new();
        decoder.push(&bad_fmt);
        assert_eq!(
            decoder.next_item(),
            Err(ClipboardError::UnsupportedFormat(0x09))
        );

        let oversized = ClipboardItem::Text("a".repeat(MAX_CLIPBOARD_BYTES + 1));
        assert_eq!(
            oversized.encode(),
            Err(ClipboardError::PayloadTooLarge {
                len: MAX_CLIPBOARD_BYTES + 1,
                max: MAX_CLIPBOARD_BYTES,
            })
        );
    }

    #[test]
    fn echo_guard_suppresses_loops() {
        let mut guard = EchoGuard::new();
        assert!(guard.accept_remote("from_peer"));
        assert!(!guard.accept_local("from_peer"));
        assert!(guard.accept_local("from_local"));
        assert!(!guard.accept_local("from_local"));
        assert!(guard.accept_remote("from_peer_2"));
    }
}
