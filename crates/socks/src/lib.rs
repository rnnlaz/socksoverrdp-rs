//! Sans-I/O incremental SOCKS4/4a/5 handshake state machine.

use std::fmt;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;

use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use thiserror::Error;

pub const VERSION_4: u8 = 0x04;
pub const VERSION_5: u8 = 0x05;

pub const V5_AUTH_NONE: u8 = 0x00;
pub const V5_AUTH_NO_ACCEPTABLE: u8 = 0xff;

pub const CMD_CONNECT: u8 = 0x01;

pub const ATYP_IPV4: u8 = 0x01;
pub const ATYP_DOMAIN: u8 = 0x03;
pub const ATYP_IPV6: u8 = 0x04;

pub const V5_REP_SUCCEEDED: u8 = 0x00;
pub const V5_REP_GENERAL_FAILURE: u8 = 0x01;
pub const V5_REP_CONNECTION_REFUSED: u8 = 0x05;
pub const V5_REP_COMMAND_NOT_SUPPORTED: u8 = 0x07;
pub const V5_REP_ATYP_NOT_SUPPORTED: u8 = 0x08;

pub const V4_REP_GRANTED: u8 = 0x5a;
pub const V4_REP_REJECTED: u8 = 0x5b;

pub const MAX_HANDSHAKE_BUF: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    V4,
    V5,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetAddr {
    Ipv4(Ipv4Addr, u16),
    Ipv6(Ipv6Addr, u16),
    Domain(String, u16),
}

impl TargetAddr {
    pub fn is_ipv6(&self) -> bool {
        matches!(self, Self::Ipv6(_, _))
    }
}

impl fmt::Display for TargetAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ipv4(ip, port) => write!(f, "{ip}:{port}"),
            Self::Ipv6(ip, port) => write!(f, "[{ip}]:{port}"),
            Self::Domain(host, port) => write!(f, "{host}:{port}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SocksError {
    #[error("unsupported SOCKS version: 0x{0:02x}")]
    UnsupportedVersion(u8),
    #[error("unsupported command: 0x{0:02x}")]
    UnsupportedCommand(u8),
    #[error("unsupported address type: 0x{0:02x}")]
    UnsupportedAddressType(u8),
    #[error("no acceptable authentication method offered")]
    NoAcceptableAuth,
    #[error("domain name is not valid UTF-8")]
    InvalidDomainUtf8,
    #[error("handshake buffer exceeded limit of {0} bytes")]
    HandshakeTooLarge(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeStep {
    NeedMore,
    SendReply(Bytes),
    Connect {
        protocol: Protocol,
        target: TargetAddr,
        leftover: Bytes,
    },
    Reject {
        reply: Option<Bytes>,
        error: SocksError,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    DetectVersion,
    V4Request,
    V5Greeting,
    V5Request,
    Done,
}

/// Incremental SOCKS4/4a/5 handshake parser that handles arbitrary fragmentation and coalescing.
#[derive(Debug)]
pub struct Handshake {
    state: State,
    buf: BytesMut,
}

impl Default for Handshake {
    fn default() -> Self {
        Self::new()
    }
}

impl Handshake {
    pub fn new() -> Self {
        Self {
            state: State::DetectVersion,
            buf: BytesMut::new(),
        }
    }

    /// Feeds incoming bytes and advances the handshake state machine.
    ///
    /// After receiving `HandshakeStep::SendReply`, callers may call `feed(&[])` to check
    /// whether a pipelined request is already buffered.
    pub fn feed(&mut self, data: &[u8]) -> HandshakeStep {
        if self.buf.len().saturating_add(data.len()) > MAX_HANDSHAKE_BUF {
            self.state = State::Done;
            return HandshakeStep::Reject {
                reply: None,
                error: SocksError::HandshakeTooLarge(MAX_HANDSHAKE_BUF),
            };
        }

        self.buf.extend_from_slice(data);
        self.advance()
    }

    fn advance(&mut self) -> HandshakeStep {
        loop {
            match self.state {
                State::DetectVersion => {
                    let Some(&ver) = self.buf.first() else {
                        return HandshakeStep::NeedMore;
                    };
                    match ver {
                        VERSION_4 => self.state = State::V4Request,
                        VERSION_5 => self.state = State::V5Greeting,
                        _ => {
                            self.state = State::Done;
                            return HandshakeStep::Reject {
                                reply: None,
                                error: SocksError::UnsupportedVersion(ver),
                            };
                        }
                    }
                }
                State::V4Request => return self.parse_v4_request(),
                State::V5Greeting => return self.parse_v5_greeting(),
                State::V5Request => return self.parse_v5_request(),
                State::Done => return HandshakeStep::NeedMore,
            }
        }
    }

    fn parse_v4_request(&mut self) -> HandshakeStep {
        if self.buf.len() < 9 {
            return HandshakeStep::NeedMore;
        }
        if self.buf[1] != CMD_CONNECT {
            self.state = State::Done;
            return HandshakeStep::Reject {
                reply: Some(v4_reply(false)),
                error: SocksError::UnsupportedCommand(self.buf[1]),
            };
        }

        let Some(user_end) = self.buf[8..].iter().position(|&b| b == 0x00) else {
            return HandshakeStep::NeedMore;
        };

        let port = u16::from_be_bytes([self.buf[2], self.buf[3]]);
        let ip_bytes = [self.buf[4], self.buf[5], self.buf[6], self.buf[7]];
        let mut consumed = 8 + user_end + 1;

        // SOCKS4a uses 0.0.0.x (x != 0) to signal a null-terminated domain after userid.
        let target = if ip_bytes[0] == 0 && ip_bytes[1] == 0 && ip_bytes[2] == 0 && ip_bytes[3] != 0
        {
            let Some(domain_end) = self.buf[consumed..].iter().position(|&b| b == 0x00) else {
                return HandshakeStep::NeedMore;
            };
            let Ok(domain) = std::str::from_utf8(&self.buf[consumed..consumed + domain_end]) else {
                self.state = State::Done;
                return HandshakeStep::Reject {
                    reply: Some(v4_reply(false)),
                    error: SocksError::InvalidDomainUtf8,
                };
            };
            consumed += domain_end + 1;
            TargetAddr::Domain(domain.to_owned(), port)
        } else {
            TargetAddr::Ipv4(Ipv4Addr::from(ip_bytes), port)
        };

        self.buf.advance(consumed);
        self.state = State::Done;
        HandshakeStep::Connect {
            protocol: Protocol::V4,
            target,
            leftover: self.buf.split().freeze(),
        }
    }

    fn parse_v5_greeting(&mut self) -> HandshakeStep {
        if self.buf.len() < 2 {
            return HandshakeStep::NeedMore;
        }
        let nmethods = self.buf[1] as usize;
        let total = 2 + nmethods;
        if self.buf.len() < total {
            return HandshakeStep::NeedMore;
        }

        let accepts_no_auth = self.buf[2..total].contains(&V5_AUTH_NONE);
        self.buf.advance(total);

        if accepts_no_auth {
            self.state = State::V5Request;
            HandshakeStep::SendReply(Bytes::from_static(&[VERSION_5, V5_AUTH_NONE]))
        } else {
            self.state = State::Done;
            HandshakeStep::Reject {
                reply: Some(Bytes::from_static(&[VERSION_5, V5_AUTH_NO_ACCEPTABLE])),
                error: SocksError::NoAcceptableAuth,
            }
        }
    }

    fn parse_v5_request(&mut self) -> HandshakeStep {
        if self.buf.len() < 4 {
            return HandshakeStep::NeedMore;
        }
        if self.buf[0] != VERSION_5 {
            self.state = State::Done;
            return HandshakeStep::Reject {
                reply: Some(v5_reply(V5_REP_GENERAL_FAILURE, false)),
                error: SocksError::UnsupportedVersion(self.buf[0]),
            };
        }
        if self.buf[1] != CMD_CONNECT {
            self.state = State::Done;
            return HandshakeStep::Reject {
                reply: Some(v5_reply(V5_REP_COMMAND_NOT_SUPPORTED, false)),
                error: SocksError::UnsupportedCommand(self.buf[1]),
            };
        }

        let (target, consumed) = match self.buf[3] {
            ATYP_IPV4 => {
                if self.buf.len() < 10 {
                    return HandshakeStep::NeedMore;
                }
                let ip = Ipv4Addr::new(self.buf[4], self.buf[5], self.buf[6], self.buf[7]);
                let port = u16::from_be_bytes([self.buf[8], self.buf[9]]);
                (TargetAddr::Ipv4(ip, port), 10)
            }
            ATYP_DOMAIN => {
                if self.buf.len() < 5 {
                    return HandshakeStep::NeedMore;
                }
                let domain_len = self.buf[4] as usize;
                let total = 7 + domain_len;
                if self.buf.len() < total {
                    return HandshakeStep::NeedMore;
                }
                let Ok(domain) = std::str::from_utf8(&self.buf[5..5 + domain_len]) else {
                    self.state = State::Done;
                    return HandshakeStep::Reject {
                        reply: Some(v5_reply(V5_REP_GENERAL_FAILURE, false)),
                        error: SocksError::InvalidDomainUtf8,
                    };
                };
                let port = u16::from_be_bytes([self.buf[5 + domain_len], self.buf[6 + domain_len]]);
                (TargetAddr::Domain(domain.to_owned(), port), total)
            }
            ATYP_IPV6 => {
                if self.buf.len() < 22 {
                    return HandshakeStep::NeedMore;
                }
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&self.buf[4..20]);
                let ip = Ipv6Addr::from(octets);
                let port = u16::from_be_bytes([self.buf[20], self.buf[21]]);
                (TargetAddr::Ipv6(ip, port), 22)
            }
            atyp => {
                self.state = State::Done;
                return HandshakeStep::Reject {
                    reply: Some(v5_reply(V5_REP_ATYP_NOT_SUPPORTED, false)),
                    error: SocksError::UnsupportedAddressType(atyp),
                };
            }
        };

        self.buf.advance(consumed);
        self.state = State::Done;
        HandshakeStep::Connect {
            protocol: Protocol::V5,
            target,
            leftover: self.buf.split().freeze(),
        }
    }
}

pub fn v4_reply(granted: bool) -> Bytes {
    let code = if granted {
        V4_REP_GRANTED
    } else {
        V4_REP_REJECTED
    };
    Bytes::copy_from_slice(&[0x00, code, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00])
}

/// Encodes a SOCKS5 reply with zeroed BND.ADDR and BND.PORT to avoid leaking host addresses.
pub fn v5_reply(reply_code: u8, ipv6: bool) -> Bytes {
    if ipv6 {
        let mut out = [0u8; 22];
        out[0] = VERSION_5;
        out[1] = reply_code;
        out[3] = ATYP_IPV6;
        Bytes::copy_from_slice(&out)
    } else {
        let mut out = [0u8; 10];
        out[0] = VERSION_5;
        out[1] = reply_code;
        out[3] = ATYP_IPV4;
        Bytes::copy_from_slice(&out)
    }
}

pub fn connect_succeeded_reply(protocol: Protocol, ipv6: bool) -> Bytes {
    match protocol {
        Protocol::V4 => v4_reply(true),
        Protocol::V5 => v5_reply(V5_REP_SUCCEEDED, ipv6),
    }
}

pub fn connect_failed_reply(protocol: Protocol, ipv6: bool, refused: bool) -> Bytes {
    match protocol {
        Protocol::V4 => v4_reply(false),
        Protocol::V5 => {
            let code = if refused {
                V5_REP_CONNECTION_REFUSED
            } else {
                V5_REP_GENERAL_FAILURE
            };
            v5_reply(code, ipv6)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::net::Ipv6Addr;

    use bytes::Bytes;

    use super::Handshake;
    use super::HandshakeStep;
    use super::MAX_HANDSHAKE_BUF;
    use super::Protocol;
    use super::SocksError;
    use super::TargetAddr;
    use super::V5_AUTH_NO_ACCEPTABLE;
    use super::V5_AUTH_NONE;
    use super::VERSION_5;

    #[test]
    fn v5_fragmented_byte_by_byte_with_leftover() {
        let mut hs = Handshake::new();
        let greeting = [0x05, 0x02, 0x02, 0x00];
        for &b in &greeting[..greeting.len() - 1] {
            assert_eq!(hs.feed(&[b]), HandshakeStep::NeedMore);
        }
        assert_eq!(
            hs.feed(&greeting[greeting.len() - 1..]),
            HandshakeStep::SendReply(Bytes::from_static(&[VERSION_5, V5_AUTH_NONE]))
        );

        let mut req = vec![0x05, 0x01, 0x00, 0x03, 11];
        req.extend_from_slice(b"example.com");
        req.extend_from_slice(&443u16.to_be_bytes());
        req.extend_from_slice(b"GET /");

        let (head, tail) = req.split_at(8);
        assert_eq!(hs.feed(head), HandshakeStep::NeedMore);
        assert_eq!(
            hs.feed(tail),
            HandshakeStep::Connect {
                protocol: Protocol::V5,
                target: TargetAddr::Domain("example.com".to_owned(), 443),
                leftover: Bytes::from_static(b"GET /"),
            }
        );
    }

    #[test]
    fn v5_ipv4_and_ipv6_and_pipelined_request() {
        let mut hs = Handshake::new();
        let mut combined = vec![0x05, 0x01, 0x00];
        combined.extend_from_slice(&[0x05, 0x01, 0x00, 0x04]);
        combined.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        combined.extend_from_slice(&8080u16.to_be_bytes());

        assert_eq!(
            hs.feed(&combined),
            HandshakeStep::SendReply(Bytes::from_static(&[VERSION_5, V5_AUTH_NONE]))
        );
        assert_eq!(
            hs.feed(&[]),
            HandshakeStep::Connect {
                protocol: Protocol::V5,
                target: TargetAddr::Ipv6(Ipv6Addr::LOCALHOST, 8080),
                leftover: Bytes::new(),
            }
        );
    }

    #[test]
    fn v5_rejects_unacceptable_auth() {
        let mut hs = Handshake::new();
        assert_eq!(
            hs.feed(&[0x05, 0x01, 0x02]),
            HandshakeStep::Reject {
                reply: Some(Bytes::from_static(&[VERSION_5, V5_AUTH_NO_ACCEPTABLE])),
                error: SocksError::NoAcceptableAuth,
            }
        );
    }

    #[test]
    fn v4_and_v4a_with_fragmentation_and_leftover() {
        let mut hs4 = Handshake::new();
        let req4 = [0x04, 0x01, 0x00, 0x50, 93, 184, 216, 34, 0x00, b'H', b'i'];
        assert_eq!(
            hs4.feed(&req4),
            HandshakeStep::Connect {
                protocol: Protocol::V4,
                target: TargetAddr::Ipv4(Ipv4Addr::new(93, 184, 216, 34), 80),
                leftover: Bytes::from_static(b"Hi"),
            }
        );

        let mut hs4a = Handshake::new();
        let mut req4a = vec![0x04, 0x01, 0x01, 0xbb, 0, 0, 0, 1];
        req4a.extend_from_slice(b"user\0example.org\0");
        assert_eq!(hs4a.feed(&req4a[..12]), HandshakeStep::NeedMore);
        assert_eq!(
            hs4a.feed(&req4a[12..]),
            HandshakeStep::Connect {
                protocol: Protocol::V4,
                target: TargetAddr::Domain("example.org".to_owned(), 443),
                leftover: Bytes::new(),
            }
        );
    }

    #[test]
    fn rejects_oversized_handshake() {
        let mut hs = Handshake::new();
        let junk = vec![0x04; MAX_HANDSHAKE_BUF + 1];
        assert_eq!(
            hs.feed(&junk),
            HandshakeStep::Reject {
                reply: None,
                error: SocksError::HandshakeTooLarge(MAX_HANDSHAKE_BUF),
            }
        );
    }
}
