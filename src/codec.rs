//! Minimal FIX 4.4 codec: `tag=value<SOH>` framing, BodyLength (9), CheckSum (10).
//!
//! A [`Message`] holds the body fields in wire order (MsgType 35 first).
//! BeginString (8), BodyLength (9) and CheckSum (10) are never stored: [`encode`]
//! computes them and [`decode`] checks them.

use std::fmt;

pub const SOH: u8 = 0x01;
pub const BEGIN_STRING: &str = "FIX.4.4";

/// The checksum trailer `10=NNN<SOH>` is always 7 bytes.
const TRAILER_LEN: usize = 7;
/// Refuse to buffer anything claiming to be bigger than this.
const MAX_BODY_LEN: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub fields: Vec<(u32, String)>,
}

impl Message {
    pub fn new(msg_type: &str) -> Self {
        Self { fields: vec![(35, msg_type.to_string())] }
    }

    pub fn with(mut self, tag: u32, value: impl ToString) -> Self {
        self.fields.push((tag, value.to_string()));
        self
    }

    /// First value for `tag`, if present.
    pub fn get(&self, tag: u32) -> Option<&str> {
        self.fields.iter().find(|(t, _)| *t == tag).map(|(_, v)| v.as_str())
    }

    #[allow(dead_code)] // used by tests and the handwritten-fix branch
    pub fn msg_type(&self) -> Option<&str> {
        self.get(35)
    }
}

/// Human-readable form with `|` in place of SOH, for logs.
impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (t, v) in &self.fields {
            write!(f, "{t}={v}|")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// Bytes don't follow `8=FIX.4.4<SOH>9=<len><SOH>...10=NNN<SOH>`.
    Garbled(String),
    BadChecksum { expected: u8, received: u8 },
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::Garbled(why) => write!(f, "garbled message: {why}"),
            CodecError::BadChecksum { expected, received } => {
                write!(f, "bad checksum: expected {expected:03}, received {received:03}")
            }
        }
    }
}

impl std::error::Error for CodecError {}

/// Sum of all bytes mod 256.
pub fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, b| acc.wrapping_add(*b))
}

/// Serialise a message, adding 8, 9 and 10.
#[allow(dead_code)] // QuickFIX encodes on this branch; used by tests
pub fn encode(msg: &Message) -> Vec<u8> {
    let mut body = Vec::with_capacity(128);
    for (tag, value) in &msg.fields {
        body.extend_from_slice(format!("{tag}={value}").as_bytes());
        body.push(SOH);
    }

    let mut out = Vec::with_capacity(body.len() + 32);
    out.extend_from_slice(format!("8={BEGIN_STRING}\x019={}\x01", body.len()).as_bytes());
    out.extend_from_slice(&body);
    let cs = checksum(&out);
    out.extend_from_slice(format!("10={cs:03}\x01").as_bytes());
    out
}

/// Try to decode one message from the front of `buf`.
///
/// - `Ok(None)`: not enough bytes yet; read more and call again.
/// - `Ok(Some((msg, n)))`: a full message; the caller drops the first `n` bytes.
/// - `Err(_)`: the stream is broken; the caller should disconnect.
pub fn decode(buf: &[u8]) -> Result<Option<(Message, usize)>, CodecError> {
    let prefix = format!("8={BEGIN_STRING}\x019=");
    let prefix = prefix.as_bytes();

    // Check the prefix against whatever we have so far.
    let n = buf.len().min(prefix.len());
    if buf[..n] != prefix[..n] {
        return Err(CodecError::Garbled("does not start with 8=FIX.4.4|9=".into()));
    }
    if buf.len() < prefix.len() {
        return Ok(None);
    }

    // BodyLength value runs up to the next SOH.
    let len_start = prefix.len();
    let Some(len_soh) = buf[len_start..].iter().position(|&b| b == SOH) else {
        if buf.len() - len_start > 6 {
            return Err(CodecError::Garbled("BodyLength too long".into()));
        }
        return Ok(None);
    };
    let len_str = std::str::from_utf8(&buf[len_start..len_start + len_soh])
        .map_err(|_| CodecError::Garbled("BodyLength not UTF-8".into()))?;
    let body_len: usize = len_str
        .parse()
        .map_err(|_| CodecError::Garbled(format!("BodyLength not a number: {len_str:?}")))?;
    if body_len > MAX_BODY_LEN {
        return Err(CodecError::Garbled(format!("BodyLength {body_len} too large")));
    }

    let body_start = len_start + len_soh + 1;
    let body_end = body_start + body_len;
    let total = body_end + TRAILER_LEN;
    if buf.len() < total {
        return Ok(None);
    }

    // Trailer: exactly `10=NNN<SOH>`.
    let trailer = &buf[body_end..total];
    if &trailer[..3] != b"10=" || trailer[6] != SOH {
        return Err(CodecError::Garbled("BodyLength does not point at 10=NNN|".into()));
    }
    let received: u8 = std::str::from_utf8(&trailer[3..6])
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| CodecError::Garbled("CheckSum not a 3-digit number".into()))?;
    let expected = checksum(&buf[..body_end]);
    if expected != received {
        return Err(CodecError::BadChecksum { expected, received });
    }

    // Body fields.
    let body = &buf[body_start..body_end];
    if body.last() != Some(&SOH) {
        return Err(CodecError::Garbled("body does not end with SOH".into()));
    }
    let mut fields = Vec::new();
    for raw in body[..body.len() - 1].split(|&b| b == SOH) {
        let field = std::str::from_utf8(raw)
            .map_err(|_| CodecError::Garbled("field not UTF-8".into()))?;
        let (tag, value) = field
            .split_once('=')
            .ok_or_else(|| CodecError::Garbled(format!("field without '=': {field:?}")))?;
        let tag: u32 = tag
            .parse()
            .map_err(|_| CodecError::Garbled(format!("tag not a number: {tag:?}")))?;
        fields.push((tag, value.to_string()));
    }
    if fields.first().map(|(t, _)| *t) != Some(35) {
        return Err(CodecError::Garbled("first body field is not MsgType (35)".into()));
    }

    Ok(Some((Message { fields }, total)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build wire bytes from a `|`-separated string.
    fn wire(s: &str) -> Vec<u8> {
        s.replace('|', "\x01").into_bytes()
    }

    fn logon() -> Message {
        Message::new("A")
            .with(49, "CLIENT")
            .with(56, "HLGW")
            .with(34, 1)
            .with(52, "20261209-10:00:00.000")
            .with(98, 0)
            .with(108, 30)
    }

    #[test]
    fn checksum_wraps_mod_256() {
        assert_eq!(checksum(&[]), 0);
        assert_eq!(checksum(&[200, 100]), 44); // 300 % 256
        assert_eq!(checksum(b"8=FIX.4.4\x01"), (b"8=FIX.4.4\x01".iter().map(|&b| b as u32).sum::<u32>() % 256) as u8);
    }

    #[test]
    fn encode_known_message() {
        // Heartbeat body "35=0|49=A|56=B|34=2|52=X|" is 25 bytes.
        let msg = Message::new("0").with(49, "A").with(56, "B").with(34, 2).with(52, "X");
        let bytes = encode(&msg);
        let head = wire("8=FIX.4.4|9=25|35=0|49=A|56=B|34=2|52=X|");
        assert_eq!(&bytes[..head.len()], &head[..]);
        let cs = checksum(&head);
        assert_eq!(&bytes[head.len()..], format!("10={cs:03}\x01").as_bytes());
    }

    #[test]
    fn checksum_is_zero_padded() {
        // Search for a body whose checksum is < 100 and check it has 3 digits.
        for i in 0..1000 {
            let bytes = encode(&Message::new("0").with(112, i));
            let s = String::from_utf8(bytes).unwrap();
            let trailer = s.rsplit("\x0110=").next().unwrap();
            assert_eq!(trailer.len(), 4, "trailer {trailer:?}"); // NNN + SOH
        }
    }

    #[test]
    fn roundtrip() {
        let msg = logon();
        let bytes = encode(&msg);
        let (decoded, used) = decode(&bytes).unwrap().unwrap();
        assert_eq!(decoded, msg);
        assert_eq!(used, bytes.len());
        assert_eq!(decoded.msg_type(), Some("A"));
        assert_eq!(decoded.get(108), Some("30"));
    }

    #[test]
    fn partial_input_needs_more() {
        let bytes = encode(&logon());
        for cut in 0..bytes.len() {
            assert_eq!(decode(&bytes[..cut]), Ok(None), "cut at {cut}");
        }
    }

    #[test]
    fn two_messages_in_one_read() {
        let a = encode(&logon());
        let b = encode(&Message::new("0").with(34, 2));
        let mut buf = a.clone();
        buf.extend_from_slice(&b);

        let (m1, n1) = decode(&buf).unwrap().unwrap();
        assert_eq!(n1, a.len());
        assert_eq!(m1.msg_type(), Some("A"));
        let (m2, n2) = decode(&buf[n1..]).unwrap().unwrap();
        assert_eq!(n2, b.len());
        assert_eq!(m2.msg_type(), Some("0"));
    }

    #[test]
    fn bad_checksum_rejected() {
        let mut bytes = encode(&logon());
        let i = bytes.len() - 2; // last checksum digit
        bytes[i] = if bytes[i] == b'9' { b'0' } else { bytes[i] + 1 };
        assert!(matches!(decode(&bytes), Err(CodecError::BadChecksum { .. })));
    }

    #[test]
    fn corrupted_body_rejected() {
        let mut bytes = encode(&logon());
        let i = bytes.iter().position(|&b| b == b'C').unwrap(); // "CLIENT"
        bytes[i] = b'D';
        assert!(matches!(decode(&bytes), Err(CodecError::BadChecksum { .. })));
    }

    #[test]
    fn wrong_body_length_rejected() {
        let good = encode(&logon());
        let s = String::from_utf8(good).unwrap();
        let bad = s.replacen("9=", "9=1", 1); // claims 10x the bytes... or more
        // Pad so the claimed length is available, then the trailer won't line up.
        let mut bytes = bad.into_bytes();
        bytes.extend(std::iter::repeat(b'x').take(2000));
        assert!(matches!(decode(&bytes), Err(CodecError::Garbled(_))));
    }

    #[test]
    fn wrong_begin_string_rejected() {
        let bytes = wire("8=FIX.4.2|9=5|35=0|10=000|");
        assert!(matches!(decode(&bytes), Err(CodecError::Garbled(_))));
        // Detected early, before the whole message arrives.
        assert!(matches!(decode(b"8=FIX.4.2"), Err(CodecError::Garbled(_))));
    }

    #[test]
    fn garbage_rejected() {
        assert!(decode(b"hello").is_err());
    }

    #[test]
    fn body_must_start_with_msg_type() {
        let msg = Message { fields: vec![(49, "A".into()), (35, "0".into())] };
        assert!(matches!(decode(&encode(&msg)), Err(CodecError::Garbled(_))));
    }
}
