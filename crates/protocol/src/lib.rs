//! Wire framing protocol for multiplexing streams over an RDP dynamic virtual channel.

use std::ffi::CStr;

use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use thiserror::Error;

pub const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::SessionControl::v01.00";
pub const CHANNEL_NAME_CSTR: &CStr = c"Microsoft::Windows::RDS::SessionControl::v01.00";
pub const CONTROL_CONN_ID: u32 = 0;
pub const HEADER_SIZE: usize = 9;
pub const MAX_PAYLOAD_SIZE: usize = 4096;

const FLAG_DATA: u8 = 0x00;
const FLAG_CLOSE: u8 = 0x01;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtocolError {
    #[error("payload too large: len={len}, max={max}")]
    PayloadTooLarge { len: usize, max: usize },
    #[error("invalid flags: 0x{0:02x}")]
    InvalidFlags(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub conn_id: u32,
    pub close: bool,
    pub payload: Bytes,
}

impl Frame {
    pub fn data(conn_id: u32, payload: impl Into<Bytes>) -> Self {
        Self {
            conn_id,
            close: false,
            payload: payload.into(),
        }
    }

    pub fn close(conn_id: u32) -> Self {
        Self {
            conn_id,
            close: true,
            payload: Bytes::new(),
        }
    }

    pub fn data_and_close(conn_id: u32, payload: impl Into<Bytes>) -> Self {
        Self {
            conn_id,
            close: true,
            payload: payload.into(),
        }
    }

    /// Appends the wire frame `[conn_id: u32 LE][len: u32 LE][flags: u8][payload...]` to `dst`.
    pub fn encode_into(&self, dst: &mut BytesMut) -> Result<(), ProtocolError> {
        let len = self.payload.len();
        if len > MAX_PAYLOAD_SIZE {
            return Err(ProtocolError::PayloadTooLarge {
                len,
                max: MAX_PAYLOAD_SIZE,
            });
        }

        dst.reserve(HEADER_SIZE + len);
        dst.put_u32_le(self.conn_id);
        dst.put_u32_le(len as u32);
        dst.put_u8(if self.close { FLAG_CLOSE } else { FLAG_DATA });
        dst.put_slice(&self.payload);
        Ok(())
    }

    pub fn encode(&self) -> Result<Bytes, ProtocolError> {
        let mut buf = BytesMut::with_capacity(HEADER_SIZE + self.payload.len());
        self.encode_into(&mut buf)?;
        Ok(buf.freeze())
    }
}

/// Incremental reassembler for wire frames arriving across arbitrary chunk boundaries.
#[derive(Debug)]
pub struct FrameDecoder {
    buf: BytesMut,
    max_payload_size: usize,
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::with_max_payload_size(MAX_PAYLOAD_SIZE)
    }

    pub fn with_max_payload_size(max_payload_size: usize) -> Self {
        Self {
            buf: BytesMut::new(),
            max_payload_size,
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn next_frame(&mut self) -> Result<Option<Frame>, ProtocolError> {
        if self.buf.len() < HEADER_SIZE {
            return Ok(None);
        }

        let conn_id = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
        let payload_len =
            u32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) as usize;
        let close = match self.buf[8] {
            FLAG_CLOSE => true,
            FLAG_DATA => false,
            flag => return Err(ProtocolError::InvalidFlags(flag)),
        };

        if payload_len > self.max_payload_size {
            return Err(ProtocolError::PayloadTooLarge {
                len: payload_len,
                max: self.max_payload_size,
            });
        }

        let frame_len = HEADER_SIZE + payload_len;
        if self.buf.len() < frame_len {
            return Ok(None);
        }

        self.buf.advance(HEADER_SIZE);
        let payload = self.buf.split_to(payload_len).freeze();
        Ok(Some(Frame {
            conn_id,
            close,
            payload,
        }))
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::Frame;
    use super::FrameDecoder;
    use super::HEADER_SIZE;
    use super::MAX_PAYLOAD_SIZE;
    use super::ProtocolError;

    #[test]
    fn roundtrip_single_frame() {
        let frame = Frame::data(42, Bytes::from_static(b"hello"));
        let raw = frame.encode().unwrap();
        assert_eq!(raw.len(), HEADER_SIZE + 5);
        assert_eq!(&raw[0..4], &42u32.to_le_bytes());
        assert_eq!(&raw[4..8], &5u32.to_le_bytes());
        assert_eq!(raw[8], 0x00);

        let mut decoder = FrameDecoder::new();
        decoder.push(&raw);
        assert_eq!(decoder.next_frame(), Ok(Some(frame)));
        assert_eq!(decoder.next_frame(), Ok(None));
    }

    #[test]
    fn handles_split_header_and_payload() {
        let f1 = Frame::data(7, Bytes::from_static(b"abcdef"));
        let f2 = Frame::close(7);

        let mut raw = Vec::new();
        raw.extend_from_slice(&f1.encode().unwrap());
        raw.extend_from_slice(&f2.encode().unwrap());

        let mut decoder = FrameDecoder::new();
        let mut decoded = Vec::new();
        for chunk in raw.chunks(3) {
            decoder.push(chunk);
            while let Some(frame) = decoder.next_frame().unwrap() {
                decoded.push(frame);
            }
        }

        assert_eq!(decoded, vec![f1, f2]);
    }

    #[test]
    fn rejects_oversized_payload_on_encode_and_decode() {
        let oversized = Frame::data(1, vec![0u8; MAX_PAYLOAD_SIZE + 1]);
        assert_eq!(
            oversized.encode(),
            Err(ProtocolError::PayloadTooLarge {
                len: MAX_PAYLOAD_SIZE + 1,
                max: MAX_PAYLOAD_SIZE,
            })
        );

        let mut bad_header = [0u8; HEADER_SIZE];
        bad_header[4..8].copy_from_slice(&(MAX_PAYLOAD_SIZE as u32 + 1).to_le_bytes());
        let mut decoder = FrameDecoder::new();
        decoder.push(&bad_header);
        assert_eq!(
            decoder.next_frame(),
            Err(ProtocolError::PayloadTooLarge {
                len: MAX_PAYLOAD_SIZE + 1,
                max: MAX_PAYLOAD_SIZE,
            })
        );
    }

    #[test]
    fn rejects_invalid_flags() {
        let mut bad_header = [0u8; HEADER_SIZE];
        bad_header[8] = 0x02;
        let mut decoder = FrameDecoder::new();
        decoder.push(&bad_header);
        assert_eq!(decoder.next_frame(), Err(ProtocolError::InvalidFlags(0x02)));
    }
}
