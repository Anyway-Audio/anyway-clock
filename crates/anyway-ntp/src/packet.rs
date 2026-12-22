// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The NTP packet: the 48-octet header (RFC 5905 section 7.3, Figure 8),
//! then extension fields, then a MAC, both optional (section 7.5 as RFC
//! 7822 section 3 replaces it).
//!
//! # Telling extension fields from a MAC
//!
//! Neither carries a marker, so the remainder after the header is read by
//! its length, as RFC 7822's rules allow:
//!
//! * a MAC with no extension field is at most 24 octets (7.5.1.3);
//! * with no MAC, a lone extension field, or the last of several, is at
//!   least 28 octets, and every other one at least 16 (7.5.1.4).
//!
//! So while more than 24 octets remain, the next item is an extension
//! field; 4 to 24 octets left are the MAC (a key identifier, then a digest
//! of 0 to 20 octets: 0 is the crypto-NAK of section 9.2, 16 is MD5 or
//! AES-CMAC (RFC 8573), 20 is SHA-1). [`Packet::encode`] pads extension
//! fields to those lengths, so what it writes reads back the same.
//!
//! Unknown field types are kept, not refused: a host SHOULD ignore an
//! unknown extension field (7.5), and that is the caller's to do.
//!
//! Mode 6 (control) and mode 7 (private) messages have formats of their
//! own and are refused ([`DecodeError::UnsupportedMode`]).

use std::fmt;

use crate::time::{Short, Timestamp};

/// The basic header's length, octets.
pub const HEADER_LEN: usize = 48;
/// The longest MAC with no extension field before it, octets (RFC 7822
/// 7.5.1.3): a 4-octet key identifier and a 20-octet digest.
pub const MAX_MAC_LEN: usize = 24;
/// The shortest extension field, octets (RFC 7822 7.5).
pub const MIN_EXTENSION_LEN: usize = 16;
/// The shortest last extension field when no MAC follows, octets (RFC 7822
/// 7.5.1.4).
pub const MIN_LAST_EXTENSION_LEN: usize = 28;
/// The longest extension field, octets (RFC 7822 7.5: the Length field's
/// largest multiple of 4).
pub const MAX_EXTENSION_LEN: usize = 65_532;
/// The most extension fields read from one packet. RFC 7822 section 4: a
/// large number of extension fields should be flagged as a potential
/// attack; past this many the packet is refused. NTS (RFC 8915) needs
/// four, plus one per cookie placeholder.
pub const MAX_EXTENSIONS: usize = 32;

/// The leap indicator (RFC 5905 Figure 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Leap {
    /// No warning.
    None,
    /// The last minute of the day has 61 seconds.
    Insert,
    /// The last minute of the day has 59 seconds.
    Delete,
    /// Unknown: the clock is not synchronised.
    Unknown,
}

impl Leap {
    /// From the two bits.
    pub const fn from_bits(bits: u8) -> Leap {
        match bits & 3 {
            0 => Leap::None,
            1 => Leap::Insert,
            2 => Leap::Delete,
            _ => Leap::Unknown,
        }
    }

    /// The two bits.
    pub const fn to_bits(self) -> u8 {
        match self {
            Leap::None => 0,
            Leap::Insert => 1,
            Leap::Delete => 2,
            Leap::Unknown => 3,
        }
    }
}

/// The association mode (RFC 5905 Figure 10).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    /// 0, reserved.
    Reserved,
    /// 1.
    SymmetricActive,
    /// 2.
    SymmetricPassive,
    /// 3.
    Client,
    /// 4.
    Server,
    /// 5.
    Broadcast,
    /// 6, an NTP control message (a format of its own).
    Control,
    /// 7, reserved for private use (a format of its own).
    Private,
}

impl Mode {
    /// From the three bits.
    pub const fn from_bits(bits: u8) -> Mode {
        match bits & 7 {
            0 => Mode::Reserved,
            1 => Mode::SymmetricActive,
            2 => Mode::SymmetricPassive,
            3 => Mode::Client,
            4 => Mode::Server,
            5 => Mode::Broadcast,
            6 => Mode::Control,
            _ => Mode::Private,
        }
    }

    /// The three bits.
    pub const fn to_bits(self) -> u8 {
        match self {
            Mode::Reserved => 0,
            Mode::SymmetricActive => 1,
            Mode::SymmetricPassive => 2,
            Mode::Client => 3,
            Mode::Server => 4,
            Mode::Broadcast => 5,
            Mode::Control => 6,
            Mode::Private => 7,
        }
    }
}

/// The reference identifier (RFC 5905 section 7.3): at stratum 0 a kiss
/// code, at stratum 1 a reference clock's name, above that the server's
/// IPv4 address or the first four octets of the MD5 of its IPv6 address.
/// All four octets, as sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ReferenceId(pub [u8; 4]);

impl ReferenceId {
    /// A name of up to four characters, left-justified and zero-padded
    /// (section 7.3). RFC 9748 section 3 limits new codes to uppercase
    /// letters and digits; `None` for anything else, or more than four.
    pub fn from_ascii(name: &str) -> Option<Self> {
        let b = name.as_bytes();
        if b.is_empty()
            || b.len() > 4
            || !b
                .iter()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            return None;
        }
        let mut id = [0u8; 4];
        id[..b.len()].copy_from_slice(b);
        Some(ReferenceId(id))
    }

    /// An IPv4 server's identifier: its address.
    pub fn from_ipv4(addr: std::net::Ipv4Addr) -> Self {
        ReferenceId(addr.octets())
    }

    /// The text, when all four octets are printable ASCII up to the
    /// zero padding (a kiss code or a reference clock's name).
    pub fn ascii(&self) -> Option<&str> {
        let end = self.0.iter().position(|&c| c == 0).unwrap_or(4);
        if end == 0 || self.0[end..].iter().any(|&c| c != 0) {
            return None;
        }
        let text = &self.0[..end];
        text.iter()
            .all(|c| c.is_ascii_graphic())
            .then(|| std::str::from_utf8(text).ok())
            .flatten()
    }
}

impl fmt::Display for ReferenceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ascii() {
            Some(text) => f.write_str(text),
            None => write!(
                f,
                "{:02X}{:02X}{:02X}{:02X}",
                self.0[0], self.0[1], self.0[2], self.0[3]
            ),
        }
    }
}

/// The 48-octet header (RFC 5905 Figure 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Header {
    /// LI.
    pub leap: Leap,
    /// VN, 1 to 4.
    pub version: u8,
    /// Mode.
    pub mode: Mode,
    /// Stratum (Figure 11): 0 a kiss code, 1 primary, 2 to 15 secondary,
    /// 16 unsynchronised.
    pub stratum: u8,
    /// Poll exponent, log2 s.
    pub poll: i8,
    /// Precision exponent, log2 s.
    pub precision: i8,
    /// Root delay.
    pub root_delay: Short,
    /// Root dispersion.
    pub root_dispersion: Short,
    /// Reference ID.
    pub reference_id: ReferenceId,
    /// When the system clock was last set or corrected.
    pub reference_time: Timestamp,
    /// org: the client's request left (T1).
    pub origin: Timestamp,
    /// rec: the request reached the server (T2).
    pub receive: Timestamp,
    /// xmt: this packet left (T3).
    pub transmit: Timestamp,
}

impl Header {
    /// An empty header of this version and mode: everything else zero.
    pub const fn new(version: u8, mode: Mode) -> Self {
        Header {
            leap: Leap::None,
            version,
            mode,
            stratum: 0,
            poll: 0,
            precision: 0,
            root_delay: Short(0),
            root_dispersion: Short(0),
            reference_id: ReferenceId([0; 4]),
            reference_time: Timestamp::ZERO,
            origin: Timestamp::ZERO,
            receive: Timestamp::ZERO,
            transmit: Timestamp::ZERO,
        }
    }

    /// The kiss code, when this is a Kiss-o'-Death packet (stratum 0,
    /// section 7.4).
    pub fn kiss_code(&self) -> Option<ReferenceId> {
        (self.stratum == 0).then_some(self.reference_id)
    }

    /// The 48 octets.
    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0] = (self.leap.to_bits() << 6) | ((self.version & 7) << 3) | self.mode.to_bits();
        b[1] = self.stratum;
        b[2] = self.poll as u8;
        b[3] = self.precision as u8;
        b[4..8].copy_from_slice(&self.root_delay.0.to_be_bytes());
        b[8..12].copy_from_slice(&self.root_dispersion.0.to_be_bytes());
        b[12..16].copy_from_slice(&self.reference_id.0);
        b[16..24].copy_from_slice(&self.reference_time.to_bits().to_be_bytes());
        b[24..32].copy_from_slice(&self.origin.to_bits().to_be_bytes());
        b[32..40].copy_from_slice(&self.receive.to_bits().to_be_bytes());
        b[40..48].copy_from_slice(&self.transmit.to_bits().to_be_bytes());
        b
    }

    /// Reads the first 48 octets. Refuses versions other than 1 to 4
    /// (section 9.2's format checks) and modes 6 and 7.
    pub fn decode(buf: &[u8]) -> Result<Header, DecodeError> {
        if buf.len() < HEADER_LEN {
            return Err(DecodeError::TooShort(buf.len()));
        }
        let version = (buf[0] >> 3) & 7;
        if !(1..=4).contains(&version) {
            return Err(DecodeError::Version(version));
        }
        let mode = Mode::from_bits(buf[0]);
        if matches!(mode, Mode::Control | Mode::Private) {
            return Err(DecodeError::UnsupportedMode(mode));
        }
        let u32_at = |i: usize| u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
        let ts_at =
            |i: usize| Timestamp::from_bits(((u32_at(i) as u64) << 32) | u32_at(i + 4) as u64);
        Ok(Header {
            leap: Leap::from_bits(buf[0] >> 6),
            version,
            mode,
            stratum: buf[1],
            poll: buf[2] as i8,
            precision: buf[3] as i8,
            root_delay: Short(u32_at(4)),
            root_dispersion: Short(u32_at(8)),
            reference_id: ReferenceId([buf[12], buf[13], buf[14], buf[15]]),
            reference_time: ts_at(16),
            origin: ts_at(24),
            receive: ts_at(32),
            transmit: ts_at(40),
        })
    }
}

/// One extension field (RFC 7822 7.5, Figure 14).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExtensionField {
    /// Field Type (the IANA registry as RFC 9748 section 4.3 revises it;
    /// 0xF000 to 0xFFFF are for experiments).
    pub field_type: u16,
    /// Value and Padding: everything after the 4-octet type and length.
    /// Where the value ends inside it is the field type's to say.
    pub body: Vec<u8>,
}

impl ExtensionField {
    /// The field's length on the wire, octets, before any padding
    /// [`Packet::encode`] adds.
    pub fn len(&self) -> usize {
        4 + self.body.len().next_multiple_of(4)
    }

    /// True when the body is empty (the field is then only its 4-octet
    /// head, and [`Packet::encode`] pads it to the 16-octet minimum).
    pub fn is_empty(&self) -> bool {
        self.body.is_empty()
    }

    /// RFC 8915 section 5.3: the Unique Identifier field type.
    pub const UNIQUE_IDENTIFIER: u16 = 0x0104;
    /// RFC 8915 section 5.4: the NTS Cookie field type.
    pub const NTS_COOKIE: u16 = 0x0204;
    /// RFC 8915 section 5.5: the NTS Cookie Placeholder field type.
    pub const NTS_COOKIE_PLACEHOLDER: u16 = 0x0304;
    /// RFC 8915 section 5.6: the NTS Authenticator and Encrypted Extension
    /// Fields field type.
    pub const NTS_AUTHENTICATOR: u16 = 0x0404;
}

/// The MAC (RFC 5905 section 7.3): a key identifier and a digest.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Mac {
    /// Key Identifier.
    pub key_id: u32,
    /// The digest, 0 to 20 octets, a multiple of 4. Empty with key 0 is the
    /// crypto-NAK (section 9.2).
    pub digest: Vec<u8>,
}

impl Mac {
    /// True for the crypto-NAK: four octets of zeros (section 9.2).
    pub fn is_crypto_nak(&self) -> bool {
        self.key_id == 0 && self.digest.is_empty()
    }
}

/// A whole NTP packet.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Packet {
    /// The header.
    pub header: Header,
    /// The extension fields, in order.
    pub extensions: Vec<ExtensionField>,
    /// The MAC, if any.
    pub mac: Option<Mac>,
}

impl Packet {
    /// A packet with only a header.
    pub fn new(header: Header) -> Self {
        Packet {
            header,
            extensions: Vec::new(),
            mac: None,
        }
    }

    /// Reads a datagram: the header, then extension fields and a MAC by
    /// the rule in the module's documentation.
    pub fn decode(buf: &[u8]) -> Result<Packet, DecodeError> {
        let header = Header::decode(buf)?;
        if !buf.len().is_multiple_of(4) {
            return Err(DecodeError::Misaligned(buf.len()));
        }
        let mut extensions = Vec::new();
        let mut at = HEADER_LEN;
        while buf.len() - at > MAX_MAC_LEN {
            if extensions.len() == MAX_EXTENSIONS {
                return Err(DecodeError::TooManyExtensions);
            }
            let field_type = u16::from_be_bytes([buf[at], buf[at + 1]]);
            let len = u16::from_be_bytes([buf[at + 2], buf[at + 3]]) as usize;
            if len < MIN_EXTENSION_LEN || !len.is_multiple_of(4) {
                return Err(DecodeError::ExtensionLength { offset: at, len });
            }
            if len > buf.len() - at {
                return Err(DecodeError::ExtensionTruncated { offset: at, len });
            }
            extensions.push(ExtensionField {
                field_type,
                body: buf[at + 4..at + len].to_vec(),
            });
            at += len;
        }
        let mac = (at < buf.len()).then(|| Mac {
            key_id: u32::from_be_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]),
            digest: buf[at + 4..].to_vec(),
        });
        Ok(Packet {
            header,
            extensions,
            mac,
        })
    }

    /// Writes the datagram. Each extension field's body is zero-padded to
    /// a multiple of 4 and to RFC 7822's least lengths (16 octets, and 28
    /// for the last when there is no MAC), so the packet reads back the
    /// same way; a body the field type defines must therefore end where
    /// its own length says, not at the end of the field.
    pub fn encode(&self) -> Result<Vec<u8>, EncodeError> {
        if let Some(mac) = &self.mac
            && (mac.digest.len() > MAX_MAC_LEN - 4 || !mac.digest.len().is_multiple_of(4))
        {
            return Err(EncodeError::MacLength(mac.digest.len()));
        }
        let mut out = Vec::with_capacity(HEADER_LEN + 64);
        out.extend_from_slice(&self.header.to_bytes());
        let last = self.extensions.len().checked_sub(1);
        for (i, ef) in self.extensions.iter().enumerate() {
            let least = if Some(i) == last && self.mac.is_none() {
                MIN_LAST_EXTENSION_LEN
            } else {
                MIN_EXTENSION_LEN
            };
            let len = ef.len().max(least);
            if len > MAX_EXTENSION_LEN {
                return Err(EncodeError::ExtensionTooLong(len));
            }
            out.extend_from_slice(&ef.field_type.to_be_bytes());
            out.extend_from_slice(&(len as u16).to_be_bytes());
            out.extend_from_slice(&ef.body);
            out.resize(out.len() + (len - 4 - ef.body.len()), 0);
        }
        if let Some(mac) = &self.mac {
            out.extend_from_slice(&mac.key_id.to_be_bytes());
            out.extend_from_slice(&mac.digest);
        }
        Ok(out)
    }
}

/// Why a datagram could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Shorter than the 48-octet header (its length).
    TooShort(usize),
    /// A version other than 1 to 4.
    Version(u8),
    /// Mode 6 or 7, whose formats this crate does not read.
    UnsupportedMode(Mode),
    /// Not a whole number of 32-bit words (its length).
    Misaligned(usize),
    /// An extension field's length is under 16 or not a multiple of 4.
    ExtensionLength {
        /// Where the field starts.
        offset: usize,
        /// Its Length field.
        len: usize,
    },
    /// An extension field runs past the end of the datagram.
    ExtensionTruncated {
        /// Where the field starts.
        offset: usize,
        /// Its Length field.
        len: usize,
    },
    /// More than [`MAX_EXTENSIONS`] extension fields.
    TooManyExtensions,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::TooShort(n) => write!(f, "{n} octets, shorter than the 48-octet header"),
            DecodeError::Version(v) => write!(f, "version {v} (1 to 4 are read)"),
            DecodeError::UnsupportedMode(m) => write!(f, "mode {} is not read", m.to_bits()),
            DecodeError::Misaligned(n) => write!(f, "{n} octets, not a whole number of words"),
            DecodeError::ExtensionLength { offset, len } => {
                write!(
                    f,
                    "extension field at {offset}: length {len} (16 or more, a multiple of 4)"
                )
            }
            DecodeError::ExtensionTruncated { offset, len } => {
                write!(
                    f,
                    "extension field at {offset}: length {len} runs past the end"
                )
            }
            DecodeError::TooManyExtensions => {
                write!(f, "more than {MAX_EXTENSIONS} extension fields")
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// Why a packet could not be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// A MAC digest longer than 20 octets or not a multiple of 4.
    MacLength(usize),
    /// An extension field longer than 65 532 octets.
    ExtensionTooLong(usize),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::MacLength(n) => {
                write!(f, "a {n}-octet MAC digest (0 to 20, a multiple of 4)")
            }
            EncodeError::ExtensionTooLong(n) => {
                write!(
                    f,
                    "a {n}-octet extension field (at most {MAX_EXTENSION_LEN})"
                )
            }
        }
    }
}

impl std::error::Error for EncodeError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server answer, written out by hand from Figure 8's layout.
    const SERVER_ANSWER: [u8; 48] = [
        0x24, // LI 0, VN 4, mode 4
        0x01, // stratum 1
        0x06, // poll 6
        0xEC, // precision -20
        0x00, 0x00, 0x00, 0x10, // root delay 16/65536 s
        0x00, 0x00, 0x00, 0x20, // root dispersion 32/65536 s
        b'G', b'N', b'S', b'S', // reference ID
        0xED, 0x2B, 0x4F, 0x00, 0x80, 0x00, 0x00, 0x00, // reference time
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // origin
        0xED, 0x2B, 0x4F, 0x10, 0x40, 0x00, 0x00, 0x00, // receive
        0xED, 0x2B, 0x4F, 0x10, 0x40, 0x00, 0x10, 0x00, // transmit
    ];

    #[test]
    fn a_header_reads_field_by_field() {
        let h = Header::decode(&SERVER_ANSWER).unwrap();
        assert_eq!(h.leap, Leap::None);
        assert_eq!(h.version, 4);
        assert_eq!(h.mode, Mode::Server);
        assert_eq!(h.stratum, 1);
        assert_eq!(h.poll, 6);
        assert_eq!(h.precision, -20);
        assert_eq!(h.root_delay, Short(16));
        assert_eq!(h.root_dispersion, Short(32));
        assert_eq!(h.reference_id.ascii(), Some("GNSS"));
        assert_eq!(
            h.reference_time,
            Timestamp::from_parts(0xED2B_4F00, 0x8000_0000)
        );
        assert_eq!(h.origin.to_bits(), 0x0102_0304_0506_0708);
        assert_eq!(h.receive, Timestamp::from_parts(0xED2B_4F10, 0x4000_0000));
        assert_eq!(h.transmit, Timestamp::from_parts(0xED2B_4F10, 0x4000_1000));
        assert_eq!(h.kiss_code(), None);
        assert_eq!(h.to_bytes(), SERVER_ANSWER);
    }

    #[test]
    fn leap_and_mode_bits() {
        let mut b = SERVER_ANSWER;
        b[0] = 0xE3; // LI 3, VN 4, mode 3
        let h = Header::decode(&b).unwrap();
        assert_eq!(
            (h.leap, h.version, h.mode),
            (Leap::Unknown, 4, Mode::Client)
        );
        b[0] = 0x5C; // LI 1, VN 3, mode 4
        let h = Header::decode(&b).unwrap();
        assert_eq!((h.leap, h.version, h.mode), (Leap::Insert, 3, Mode::Server));
        assert_eq!(h.to_bytes()[0], 0x5C);
        for bits in 0..4 {
            assert_eq!(Leap::from_bits(bits).to_bits(), bits);
        }
        for bits in 0..8 {
            assert_eq!(Mode::from_bits(bits).to_bits(), bits);
        }
    }

    #[test]
    fn short_bad_version_and_control_modes_are_refused() {
        assert_eq!(
            Header::decode(&SERVER_ANSWER[..47]),
            Err(DecodeError::TooShort(47))
        );
        let mut b = SERVER_ANSWER;
        b[0] = 0x04; // VN 0
        assert_eq!(Header::decode(&b), Err(DecodeError::Version(0)));
        b[0] = 0x2C; // VN 5
        assert_eq!(Header::decode(&b), Err(DecodeError::Version(5)));
        b[0] = 0x26; // mode 6
        assert_eq!(
            Header::decode(&b),
            Err(DecodeError::UnsupportedMode(Mode::Control))
        );
        b[0] = 0x27; // mode 7
        assert_eq!(
            Header::decode(&b),
            Err(DecodeError::UnsupportedMode(Mode::Private))
        );
        b[0] = 0x0C; // VN 1, mode 4: old, still read
        assert_eq!(Header::decode(&b).unwrap().version, 1);
    }

    #[test]
    fn a_kiss_of_death_carries_its_code() {
        let mut b = SERVER_ANSWER;
        b[1] = 0;
        b[12..16].copy_from_slice(b"RATE");
        let h = Header::decode(&b).unwrap();
        assert_eq!(h.kiss_code().unwrap().ascii(), Some("RATE"));
    }

    #[test]
    fn reference_ids() {
        assert_eq!(ReferenceId::from_ascii("PPS").unwrap().0, *b"PPS\0");
        assert_eq!(ReferenceId::from_ascii("GNSS").unwrap().to_string(), "GNSS");
        assert!(ReferenceId::from_ascii("").is_none());
        assert!(ReferenceId::from_ascii("GNSS1").is_none());
        assert!(ReferenceId::from_ascii("gps").is_none());
        let ip = ReferenceId::from_ipv4(std::net::Ipv4Addr::new(192, 0, 2, 1));
        assert_eq!(ip.0, [192, 0, 2, 1]);
        assert_eq!(ip.ascii(), None);
        assert_eq!(ip.to_string(), "C0000201");
        // Zero padding must run to the end.
        assert_eq!(ReferenceId(*b"A\0B\0").ascii(), None);
        assert_eq!(ReferenceId([0; 4]).ascii(), None);
    }

    #[test]
    fn a_bare_header_is_a_packet_with_nothing_after() {
        let p = Packet::decode(&SERVER_ANSWER).unwrap();
        assert!(p.extensions.is_empty());
        assert!(p.mac.is_none());
        assert_eq!(p.encode().unwrap(), SERVER_ANSWER);
    }

    fn with_tail(tail: &[u8]) -> Vec<u8> {
        let mut v = SERVER_ANSWER.to_vec();
        v.extend_from_slice(tail);
        v
    }

    #[test]
    fn a_mac_alone_is_up_to_24_octets() {
        // MD5: key id and 16 octets of digest (RFC 5905 7.3).
        let mut tail = vec![0, 0, 0, 7];
        tail.extend_from_slice(&[0xAB; 16]);
        let p = Packet::decode(&with_tail(&tail)).unwrap();
        assert!(p.extensions.is_empty());
        let mac = p.mac.as_ref().unwrap();
        assert_eq!(mac.key_id, 7);
        assert_eq!(mac.digest, vec![0xAB; 16]);
        assert_eq!(p.encode().unwrap(), with_tail(&tail));
        // SHA-1: 20 octets of digest, 24 in all.
        let mut tail = vec![0, 0, 0, 9];
        tail.extend_from_slice(&[0xCD; 20]);
        assert_eq!(
            Packet::decode(&with_tail(&tail))
                .unwrap()
                .mac
                .unwrap()
                .digest
                .len(),
            20
        );
        // The crypto-NAK: four octets of zeros (RFC 5905 9.2).
        let p = Packet::decode(&with_tail(&[0, 0, 0, 0])).unwrap();
        assert!(p.mac.unwrap().is_crypto_nak());
    }

    #[test]
    fn a_lone_extension_field_of_28_octets() {
        let mut tail = vec![0xF0, 0x01, 0x00, 28];
        tail.extend_from_slice(&[0x11; 24]);
        let p = Packet::decode(&with_tail(&tail)).unwrap();
        assert_eq!(p.extensions.len(), 1);
        assert_eq!(p.extensions[0].field_type, 0xF001);
        assert_eq!(p.extensions[0].body, vec![0x11; 24]);
        assert!(p.mac.is_none());
        assert_eq!(p.encode().unwrap(), with_tail(&tail));
    }

    #[test]
    fn extension_fields_then_a_mac() {
        // A 16-octet field, a 32-octet field, then an MD5 MAC: the
        // remainder after the second is 20 octets, so it is the MAC.
        let mut tail = vec![0xF0, 0x02, 0x00, 16];
        tail.extend_from_slice(&[1; 12]);
        tail.extend_from_slice(&[0x01, 0x04, 0x00, 32]);
        tail.extend_from_slice(&[2; 28]);
        tail.extend_from_slice(&[0, 0, 0, 5]);
        tail.extend_from_slice(&[3; 16]);
        let p = Packet::decode(&with_tail(&tail)).unwrap();
        assert_eq!(p.extensions.len(), 2);
        assert_eq!(p.extensions[0].body.len(), 12);
        assert_eq!(
            p.extensions[1].field_type,
            ExtensionField::UNIQUE_IDENTIFIER
        );
        assert_eq!(p.mac.as_ref().unwrap().key_id, 5);
        assert_eq!(p.encode().unwrap(), with_tail(&tail));
    }

    #[test]
    fn several_fields_without_a_mac_end_in_a_long_one() {
        let mut tail = vec![0xF0, 0x03, 0x00, 16];
        tail.extend_from_slice(&[4; 12]);
        tail.extend_from_slice(&[0xF0, 0x04, 0x00, 28]);
        tail.extend_from_slice(&[5; 24]);
        let p = Packet::decode(&with_tail(&tail)).unwrap();
        assert_eq!(p.extensions.len(), 2);
        assert!(p.mac.is_none());
    }

    #[test]
    fn bad_extension_lengths_are_refused() {
        // Length under 16.
        let mut tail = vec![0xF0, 0x01, 0x00, 12];
        tail.extend_from_slice(&[0; 24]);
        assert_eq!(
            Packet::decode(&with_tail(&tail)),
            Err(DecodeError::ExtensionLength {
                offset: 48,
                len: 12
            })
        );
        // Not a multiple of 4.
        tail[3] = 26;
        assert_eq!(
            Packet::decode(&with_tail(&tail)),
            Err(DecodeError::ExtensionLength {
                offset: 48,
                len: 26
            })
        );
        // Past the end.
        tail[3] = 32;
        assert_eq!(
            Packet::decode(&with_tail(&tail)),
            Err(DecodeError::ExtensionTruncated {
                offset: 48,
                len: 32
            })
        );
        // A datagram that is not whole words.
        assert_eq!(
            Packet::decode(&with_tail(&[0; 5])),
            Err(DecodeError::Misaligned(53))
        );
    }

    #[test]
    fn too_many_extension_fields_are_refused() {
        let mut tail = Vec::new();
        for _ in 0..=MAX_EXTENSIONS {
            tail.extend_from_slice(&[0xF0, 0x00, 0x00, 16]);
            tail.extend_from_slice(&[0; 12]);
        }
        tail.extend_from_slice(&[0xF0, 0x00, 0x00, 28]);
        tail.extend_from_slice(&[0; 24]);
        assert_eq!(
            Packet::decode(&with_tail(&tail)),
            Err(DecodeError::TooManyExtensions)
        );
    }

    #[test]
    fn encoding_pads_fields_to_rfc_7822s_least_lengths() {
        let mut p = Packet::new(Header::new(4, Mode::Client));
        p.extensions.push(ExtensionField {
            field_type: 0xF00F,
            body: vec![9; 5],
        });
        // Alone and with no MAC: padded to 28.
        let bytes = p.encode().unwrap();
        assert_eq!(bytes.len(), 48 + 28);
        assert_eq!(&bytes[48..52], &[0xF0, 0x0F, 0x00, 28]);
        assert_eq!(&bytes[52..57], &[9; 5]);
        assert!(bytes[57..].iter().all(|&b| b == 0));
        let back = Packet::decode(&bytes).unwrap();
        assert_eq!(back.extensions[0].body.len(), 24);
        assert_eq!(&back.extensions[0].body[..5], &[9; 5]);
        // With a MAC after it: 16 is enough.
        p.mac = Some(Mac {
            key_id: 1,
            digest: vec![0; 16],
        });
        let bytes = p.encode().unwrap();
        assert_eq!(bytes.len(), 48 + 16 + 20);
        let back = Packet::decode(&bytes).unwrap();
        assert_eq!(back.extensions.len(), 1);
        assert_eq!(back.mac.unwrap().key_id, 1);
    }

    #[test]
    fn encoding_refuses_what_cannot_be_read_back() {
        let mut p = Packet::new(Header::new(4, Mode::Client));
        p.mac = Some(Mac {
            key_id: 1,
            digest: vec![0; 24],
        });
        assert_eq!(p.encode(), Err(EncodeError::MacLength(24)));
        p.mac = Some(Mac {
            key_id: 1,
            digest: vec![0; 6],
        });
        assert_eq!(p.encode(), Err(EncodeError::MacLength(6)));
        p.mac = None;
        p.extensions.push(ExtensionField {
            field_type: 1,
            body: vec![0; MAX_EXTENSION_LEN],
        });
        assert!(matches!(p.encode(), Err(EncodeError::ExtensionTooLong(_))));
    }

    #[test]
    fn any_datagram_reads_or_fails_without_panicking() {
        // A cheap stand-in for the fuzzing the plan adds: every length up
        // to 200 octets, with a few fill patterns.
        for len in 0..200 {
            for fill in [0x00u8, 0x10, 0xFF, 0x24] {
                let mut b = vec![fill; len];
                if len > 0 {
                    b[0] = 0x24;
                }
                if let Ok(p) = Packet::decode(&b) {
                    let again = p.encode().unwrap();
                    assert_eq!(Packet::decode(&again).unwrap(), p);
                }
            }
        }
    }
}
