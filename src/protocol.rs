//! Framed TCP protocol with strict validation and optional pre-shared token auth.
//!
//! Every TCP payload sent to the injector must be wrapped in one or more frames:
//!
//! ```text
//! Offset           Size         Field        Description
//! 0..4             4            magic        ASCII "T3IN"
//! 4                1            version      Protocol version (1)
//! 5                1            flags        Reserved, must be 0
//! 6..8             2            token_len    u16 LE, pre-shared token length (0..=64)
//! 8..12            4            payload_len  u32 LE, 2B1T payload bytes (1..=MAX_FRAME_BYTES)
//! 12..12+tlen      token_len    token        Pre-shared token bytes
//! 12+tlen..        payload_len  payload      2B1T bytes forwarded verbatim to PIO
//! ```
//!
//! When the server's configured `AUTH_TOKEN` is empty (the default for isolated
//! bench LANs), any well-formed frame is accepted. When `AUTH_TOKEN` is
//! non-empty, each frame's token must match it in constant time before any
//! payload byte is emitted to the FPGA.

use core::hint::black_box;

/// 4-byte ASCII magic identifying a ternary-injector frame (`"T3IN"`).
pub const FRAME_MAGIC: [u8; 4] = *b"T3IN";
/// Current framing protocol version.
pub const FRAME_VERSION: u8 = 1;
/// Fixed size of the frame header in bytes.
pub const FRAME_HEADER_LEN: usize = 12;
/// Maximum pre-shared token length in bytes.
pub const MAX_TOKEN_LEN: usize = 64;
/// Maximum payload length per frame in bytes (64 KiB = 262,144 trits).
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

/// Validation error returned when a frame is malformed, oversized, or unauthorized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(target_arch = "arm", derive(defmt::Format))]
pub enum FrameError {
    /// Leading 4 bytes did not match [`FRAME_MAGIC`].
    InvalidMagic,
    /// Protocol version byte is not [`FRAME_VERSION`].
    UnsupportedVersion(u8),
    /// Reserved flags byte was non-zero.
    InvalidFlags(u8),
    /// Declared token length exceeds [`MAX_TOKEN_LEN`].
    TokenTooLong(u16),
    /// Declared payload length is zero.
    EmptyPayload,
    /// Declared payload length exceeds the configured maximum.
    PayloadTooLarge(u32),
    /// Pre-shared token missing or did not match the configured `AUTH_TOKEN`.
    Unauthorized,
    /// Connection ended in the middle of a header, token, or payload.
    TruncatedFrame,
}

/// Decoded and validated frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub token_len: u16,
    pub payload_len: u32,
}

impl FrameHeader {
    /// Encode a header into its 12-byte little-endian wire representation.
    pub const fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        let tlen = self.token_len.to_le_bytes();
        let plen = self.payload_len.to_le_bytes();
        [
            FRAME_MAGIC[0],
            FRAME_MAGIC[1],
            FRAME_MAGIC[2],
            FRAME_MAGIC[3],
            FRAME_VERSION,
            0,
            tlen[0],
            tlen[1],
            plen[0],
            plen[1],
            plen[2],
            plen[3],
        ]
    }

    /// Decode and strictly validate a 12-byte wire header.
    pub const fn decode(raw: &[u8; FRAME_HEADER_LEN], max_frame_bytes: u32) -> Result<Self, FrameError> {
        if raw[0] != FRAME_MAGIC[0]
            || raw[1] != FRAME_MAGIC[1]
            || raw[2] != FRAME_MAGIC[2]
            || raw[3] != FRAME_MAGIC[3]
        {
            return Err(FrameError::InvalidMagic);
        }
        if raw[4] != FRAME_VERSION {
            return Err(FrameError::UnsupportedVersion(raw[4]));
        }
        if raw[5] != 0 {
            return Err(FrameError::InvalidFlags(raw[5]));
        }
        let token_len = u16::from_le_bytes([raw[6], raw[7]]);
        if token_len as usize > MAX_TOKEN_LEN {
            return Err(FrameError::TokenTooLong(token_len));
        }
        let payload_len = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        if payload_len == 0 {
            return Err(FrameError::EmptyPayload);
        }
        if payload_len > max_frame_bytes {
            return Err(FrameError::PayloadTooLarge(payload_len));
        }
        Ok(Self { token_len, payload_len })
    }
}

/// Constant-time byte-slice equality check for pre-shared tokens.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    let mut i = 0;
    while i < a.len() {
        diff |= a[i] ^ b[i];
        i += 1;
    }
    black_box(diff) == 0
}

/// Verify a frame's token against the configured pre-shared token.
///
/// An empty `expected` token disables authentication (open bench LAN default).
pub fn verify_token(provided: &[u8], expected: &[u8]) -> Result<(), FrameError> {
    if expected.is_empty() || ct_eq(provided, expected) {
        Ok(())
    } else {
        Err(FrameError::Unauthorized)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Header {
        buf: [u8; FRAME_HEADER_LEN],
        pos: usize,
    },
    Token {
        buf: [u8; MAX_TOKEN_LEN],
        pos: usize,
        token_len: usize,
        payload_len: u32,
    },
    Payload {
        remaining: u32,
    },
}

/// Zero-allocation streaming parser for one or more consecutive framed payloads.
///
/// Handles arbitrary TCP segmentation and invokes the payload callback only
/// after the frame header and pre-shared token have been validated.
pub struct FrameParser<'a> {
    expected_token: &'a [u8],
    max_frame_bytes: u32,
    state: State,
}

impl<'a> FrameParser<'a> {
    /// Create a parser with the default [`MAX_FRAME_BYTES`] limit.
    pub const fn new(expected_token: &'a [u8]) -> Self {
        Self::with_max_frame_bytes(expected_token, MAX_FRAME_BYTES as u32)
    }

    /// Create a parser with an explicit maximum payload size per frame.
    pub const fn with_max_frame_bytes(expected_token: &'a [u8], max_frame_bytes: u32) -> Self {
        Self {
            expected_token,
            max_frame_bytes,
            state: State::Header { buf: [0u8; FRAME_HEADER_LEN], pos: 0 },
        }
    }

    /// Feed an incoming byte chunk into the parser.
    ///
    /// Calls `on_payload` with validated payload slices as they arrive.
    pub fn feed<F>(&mut self, mut input: &[u8], mut on_payload: F) -> Result<(), FrameError>
    where
        F: FnMut(&[u8]),
    {
        while !input.is_empty() {
            match &mut self.state {
                State::Header { buf, pos } => {
                    let take = (FRAME_HEADER_LEN - *pos).min(input.len());
                    buf[*pos..*pos + take].copy_from_slice(&input[..take]);
                    *pos += take;
                    input = &input[take..];

                    if *pos == FRAME_HEADER_LEN {
                        let header = FrameHeader::decode(buf, self.max_frame_bytes)?;
                        if header.token_len == 0 {
                            verify_token(&[], self.expected_token)?;
                            self.state = State::Payload { remaining: header.payload_len };
                        } else {
                            self.state = State::Token {
                                buf: [0u8; MAX_TOKEN_LEN],
                                pos: 0,
                                token_len: header.token_len as usize,
                                payload_len: header.payload_len,
                            };
                        }
                    }
                }
                State::Token { buf, pos, token_len, payload_len } => {
                    let take = (*token_len - *pos).min(input.len());
                    buf[*pos..*pos + take].copy_from_slice(&input[..take]);
                    *pos += take;
                    input = &input[take..];

                    if *pos == *token_len {
                        verify_token(&buf[..*token_len], self.expected_token)?;
                        let remaining = *payload_len;
                        self.state = State::Payload { remaining };
                    }
                }
                State::Payload { remaining } => {
                    let take = (*remaining as usize).min(input.len());
                    on_payload(&input[..take]);
                    *remaining -= take as u32;
                    input = &input[take..];

                    if *remaining == 0 {
                        self.state = State::Header { buf: [0u8; FRAME_HEADER_LEN], pos: 0 };
                    }
                }
            }
        }
        Ok(())
    }

    /// Signal EOF and verify the stream ended cleanly on a frame boundary.
    pub const fn finish(&self) -> Result<(), FrameError> {
        match self.state {
            State::Header { pos: 0, .. } => Ok(()),
            _ => Err(FrameError::TruncatedFrame),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_frame(token: &[u8], payload: &[u8]) -> Vec<u8> {
        let hdr = FrameHeader {
            token_len: token.len() as u16,
            payload_len: payload.len() as u32,
        };
        let mut out = Vec::with_capacity(FRAME_HEADER_LEN + token.len() + payload.len());
        out.extend_from_slice(&hdr.encode());
        out.extend_from_slice(token);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn header_roundtrip_and_defaults() {
        let hdr = FrameHeader { token_len: 16, payload_len: 1024 };
        let encoded = hdr.encode();
        assert_eq!(&encoded[0..4], b"T3IN");
        assert_eq!(encoded[4], FRAME_VERSION);
        assert_eq!(encoded[5], 0);
        let decoded = FrameHeader::decode(&encoded, MAX_FRAME_BYTES as u32).unwrap();
        assert_eq!(decoded, hdr);
    }

    #[test]
    fn rejects_invalid_magic_raw_garbage_or_http() {
        let mut raw = FrameHeader { token_len: 0, payload_len: 4 }.encode();
        raw[0..4].copy_from_slice(b"GET ");
        assert_eq!(FrameHeader::decode(&raw, MAX_FRAME_BYTES as u32), Err(FrameError::InvalidMagic));
    }

    #[test]
    fn rejects_unsupported_version() {
        let mut raw = FrameHeader { token_len: 0, payload_len: 4 }.encode();
        raw[4] = 2;
        assert_eq!(
            FrameHeader::decode(&raw, MAX_FRAME_BYTES as u32),
            Err(FrameError::UnsupportedVersion(2))
        );
    }

    #[test]
    fn rejects_nonzero_flags() {
        let mut raw = FrameHeader { token_len: 0, payload_len: 4 }.encode();
        raw[5] = 0x01;
        assert_eq!(
            FrameHeader::decode(&raw, MAX_FRAME_BYTES as u32),
            Err(FrameError::InvalidFlags(0x01))
        );
    }

    #[test]
    fn rejects_empty_payload() {
        let raw = FrameHeader { token_len: 0, payload_len: 0 }.encode();
        assert_eq!(
            FrameHeader::decode(&raw, MAX_FRAME_BYTES as u32),
            Err(FrameError::EmptyPayload)
        );
    }

    #[test]
    fn rejects_oversized_payload() {
        let oversized = (MAX_FRAME_BYTES as u32) + 1;
        let raw = FrameHeader { token_len: 0, payload_len: oversized }.encode();
        assert_eq!(
            FrameHeader::decode(&raw, MAX_FRAME_BYTES as u32),
            Err(FrameError::PayloadTooLarge(oversized))
        );
    }

    #[test]
    fn rejects_oversized_token() {
        let raw = FrameHeader {
            token_len: (MAX_TOKEN_LEN + 1) as u16,
            payload_len: 4,
        }
        .encode();
        assert_eq!(
            FrameHeader::decode(&raw, MAX_FRAME_BYTES as u32),
            Err(FrameError::TokenTooLong((MAX_TOKEN_LEN + 1) as u16))
        );
    }

    #[test]
    fn open_mode_accepts_unauthenticated_valid_frame() {
        let frame = build_frame(b"", &[0xFF, 0xFF, 0x01, 0x02]);
        let mut parser = FrameParser::new(b"");
        let mut emitted = Vec::new();
        parser.feed(&frame, |chunk| emitted.extend_from_slice(chunk)).unwrap();
        parser.finish().unwrap();
        assert_eq!(emitted, &[0xFF, 0xFF, 0x01, 0x02]);
    }

    #[test]
    fn auth_mode_accepts_matching_token_and_rejects_wrong_or_missing() {
        let secret = b"bench-secret-42";

        // Matching token succeeds
        let ok_frame = build_frame(secret, &[0xAA, 0xBB, 0xCC, 0xDD]);
        let mut parser = FrameParser::new(secret);
        let mut emitted = Vec::new();
        parser.feed(&ok_frame, |c| emitted.extend_from_slice(c)).unwrap();
        parser.finish().unwrap();
        assert_eq!(emitted, &[0xAA, 0xBB, 0xCC, 0xDD]);

        // Missing token rejected before any payload byte is emitted
        let no_tok = build_frame(b"", &[0xAA, 0xBB, 0xCC, 0xDD]);
        let mut parser = FrameParser::new(secret);
        let mut emitted = Vec::new();
        assert_eq!(
            parser.feed(&no_tok, |c| emitted.extend_from_slice(c)),
            Err(FrameError::Unauthorized)
        );
        assert!(emitted.is_empty());

        // Wrong token (same length) rejected before any payload byte is emitted
        let bad_tok = build_frame(b"bench-secret-43", &[0xAA, 0xBB, 0xCC, 0xDD]);
        let mut parser = FrameParser::new(secret);
        let mut emitted = Vec::new();
        assert_eq!(
            parser.feed(&bad_tok, |c| emitted.extend_from_slice(c)),
            Err(FrameError::Unauthorized)
        );
        assert!(emitted.is_empty());

        // Wrong token (different length) rejected
        let short_tok = build_frame(b"bench", &[0xAA, 0xBB]);
        let mut parser = FrameParser::new(secret);
        assert_eq!(parser.feed(&short_tok, |_| {}), Err(FrameError::Unauthorized));
    }

    #[test]
    fn handles_byte_by_byte_fragmentation_and_multiple_frames() {
        let secret = b"tok123";
        let mut stream = build_frame(secret, &[0xFF, 0xFF, 0x01, 0x02]);
        stream.extend_from_slice(&build_frame(secret, &[0x03, 0x04, 0x05]));

        let mut parser = FrameParser::with_max_frame_bytes(secret, 16);
        let mut emitted = Vec::new();
        for byte in stream.chunks(1) {
            parser.feed(byte, |c| emitted.extend_from_slice(c)).unwrap();
        }
        parser.finish().unwrap();
        assert_eq!(emitted, &[0xFF, 0xFF, 0x01, 0x02, 0x03, 0x04, 0x05]);
    }

    #[test]
    fn detects_truncated_header_token_and_payload() {
        let frame = build_frame(b"secret", &[1, 2, 3, 4]);

        // Truncated header
        let mut p = FrameParser::new(b"secret");
        p.feed(&frame[..5], |_| {}).unwrap();
        assert_eq!(p.finish(), Err(FrameError::TruncatedFrame));

        // Truncated token
        let mut p = FrameParser::new(b"secret");
        p.feed(&frame[..FRAME_HEADER_LEN + 3], |_| {}).unwrap();
        assert_eq!(p.finish(), Err(FrameError::TruncatedFrame));

        // Truncated payload
        let mut p = FrameParser::new(b"secret");
        p.feed(&frame[..frame.len() - 1], |_| {}).unwrap();
        assert_eq!(p.finish(), Err(FrameError::TruncatedFrame));
    }

    #[test]
    fn empty_stream_finishes_cleanly() {
        let parser = FrameParser::new(b"secret");
        assert_eq!(parser.finish(), Ok(()));
    }
}
