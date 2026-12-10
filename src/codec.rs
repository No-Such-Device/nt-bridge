//! disting NT SysEx codec: framing, parsing, building, and reply classes.

use std::time::Duration;

/// Expert Sleepers manufacturer ID plus the disting NT product byte.
const NT_PREFIX: [u8; 4] = [0x00, 0x21, 0x27, 0x6D];

/// The largest SysEx message the framer keeps: 100 MiB plus framing overhead
/// (room for a 50 MiB SD download encoded as nibbles).
pub(crate) const MAX_SYSEX: usize = (100 << 20) + 1024;

/// A disting NT SysEx message, borrowed from the framed bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NtSysex<'a> {
    pub id: u8,
    pub cmd: u8,
    pub payload: &'a [u8],
}

/// Parse a complete SysEx (`F0 … F7`) as a disting NT message.
pub fn parse(m: &[u8]) -> Option<NtSysex<'_>> {
    if m.len() < 8 || m[0] != 0xF0 || m[1..5] != NT_PREFIX || m[m.len() - 1] != 0xF7 {
        return None;
    }
    Some(NtSysex {
        id: m[5],
        cmd: m[6],
        payload: &m[7..m.len() - 1],
    })
}

/// Whether `m` begins with the disting NT SysEx header (`F0 00 21 27 6D`).
fn has_nt_header(m: &[u8]) -> bool {
    m.len() >= 5 && m[0] == 0xF0 && m[1..5] == NT_PREFIX
}

/// The order SysEx IDs are tried in during discovery or rescan: the preferred
/// one (if 0–126), then 0…126.
pub fn sysex_id_scan_order(preferred: Option<u8>) -> impl Iterator<Item = u8> {
    let pref = preferred.filter(|&p| p <= 126);
    pref.into_iter()
        .chain((0..=126u8).filter(move |&id| Some(id) != pref))
}

/// One complete MIDI message framed by a tunnel client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiFrame<'a> {
    /// A disting NT SysEx message (`F0 00 21 27 6D <id> <cmd> <payload> F7`).
    Nt(NtSysex<'a>),
    /// A complete short MIDI message or non-NT SysEx.
    Other,
}

/// Classify one complete MIDI frame. Returns `None` if the slice is not
/// exactly one valid MIDI message (including truncated NT SysEx or bad status
/// bytes inside a SysEx).
pub fn classify_frame(b: &[u8]) -> Option<MidiFrame<'_>> {
    match b.first() {
        Some(0xF0) => {
            if b.len() < 2 || b[b.len() - 1] != 0xF7 || b[1..b.len() - 1].iter().any(|&x| x >= 0x80)
            {
                return None;
            }
            match parse(b) {
                Some(p) => Some(MidiFrame::Nt(p)),
                None if has_nt_header(b) => None,
                None => Some(MidiFrame::Other),
            }
        }
        Some(&s) if s >= 0x80 && s != 0xF7 => {
            let data = &b[1..];
            (b.len() == short_len(s) && data.iter().all(|&x| x < 0x80)).then_some(MidiFrame::Other)
        }
        _ => None,
    }
}

/// Rewrite the SysEx ID byte in a complete disting NT SysEx message.
pub(crate) fn set_id(m: &mut [u8], id: u8) {
    if parse(m).is_some() {
        m[5] = id & 0x7F;
    }
}

pub fn build(id: u8, cmd: u8, payload: &[u8]) -> Vec<u8> {
    debug_assert!(
        payload.iter().all(|&b| b < 0x80),
        "SysEx payload bytes must be 7-bit"
    );
    let mut m = Vec::with_capacity(payload.len() + 8);
    m.push(0xF0);
    m.extend_from_slice(&NT_PREFIX);
    m.push(id & 0x7F);
    m.push(cmd & 0x7F);
    m.extend_from_slice(payload);
    m.push(0xF7);
    m
}

/// Encode a 16-bit value (parameter number or signed value) as the NT's
/// three 7-bit bytes.
pub fn encode16(v: i32) -> [u8; 3] {
    let v = (v as u32) & 0xFFFF;
    [
        ((v >> 14) & 0x03) as u8,
        ((v >> 7) & 0x7F) as u8,
        (v & 0x7F) as u8,
    ]
}

/// Decode three 7-bit bytes as a signed 16-bit value; `None` if `b` is short.
pub fn decode_i16(b: &[u8]) -> Option<i32> {
    let &[b0, b1, b2, ..] = b else { return None };
    let v = (((b0 & 0x03) as i32) << 14) | (((b1 & 0x7F) as i32) << 7) | (b2 & 0x7F) as i32;
    Some(if v & 0x8000 != 0 { v - 0x10000 } else { v })
}

/// Decode three 7-bit bytes as an unsigned 21-bit count; `None` if `b` is short.
pub fn decode_u21(b: &[u8]) -> Option<u32> {
    let &[b0, b1, b2, ..] = b else { return None };
    Some((((b0 & 0x7F) as u32) << 14) | (((b1 & 0x7F) as u32) << 7) | (b2 & 0x7F) as u32)
}

/// Encode a 64-bit unsigned value as ten little-endian 7-bit limbs.
pub(crate) fn encode_u64_le(v: u64) -> [u8; 10] {
    std::array::from_fn(|i| ((v >> (7 * i)) & 0x7F) as u8)
}

/// Decode ten little-endian 7-bit limbs as a 64-bit unsigned value.
/// Rejects short slices or an overflowed top limb (bits 64–69 must be zero).
pub(crate) fn decode_u64_le(b: &[u8]) -> Option<u64> {
    let limbs = b.get(..10)?;
    if limbs[9] > 1 {
        return None;
    }
    Some(
        limbs
            .iter()
            .enumerate()
            .fold(0u64, |acc, (i, &x)| acc | (((x & 0x7F) as u64) << (7 * i))),
    )
}

/// A null-terminated ASCII string at the start of `b`, and the bytes consumed
/// (including the terminator, when present).
pub fn cstr(b: &[u8]) -> (String, usize) {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    (
        String::from_utf8_lossy(&b[..end]).into_owned(),
        (end + 1).min(b.len()),
    )
}

/// A null-terminated ASCII string that must end with NUL inside `b`; returns
/// the string and bytes consumed including the terminator.
pub(crate) fn cstr_strict(b: &[u8]) -> Option<(String, usize)> {
    let end = b.iter().position(|&c| c == 0)?;
    Some((String::from_utf8_lossy(&b[..end]).into_owned(), end + 1))
}

/// Firmware version as the NT reports it, e.g. `v1.21.0beta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Firmware {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Firmware {
    pub fn parse(text: &str) -> Option<Firmware> {
        let t = text.trim().trim_start_matches(['v', 'V']);
        let mut nums = t.split('.').map(|part| {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u32>().ok()
        });
        let major = nums.next()??;
        let minor = nums.next()??;
        let patch = nums.next().flatten().unwrap_or(0);
        Some(Firmware {
            major,
            minor,
            patch,
        })
    }

    /// Supported firmware is 1.21 and later.
    pub fn supported(&self) -> bool {
        (self.major, self.minor) >= (1, 21)
    }
}

/// Decode a `0x32` version reply payload: version text, then build date.
pub(crate) fn version_reply(payload: &[u8]) -> (String, String) {
    let (version, n) = cstr(payload);
    let (built, _) = cstr(&payload[n..]);
    (version, built)
}

// ---------------------------------------------------------------------------
// Framing

/// One complete MIDI message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MidiMessage {
    /// A whole SysEx, `F0 … F7` inclusive.
    Sysex(Vec<u8>),
    /// A channel, system common or real-time message.
    Short(Vec<u8>),
}

/// Something the framer had to throw away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Discard {
    /// A status byte arrived before the SysEx's closing `F7`.
    Aborted { len: usize },
    /// The SysEx grew past the size limit.
    Oversize { len: usize },
}

enum SysexBuf {
    Idle,
    Collecting(Vec<u8>),
    /// Exceeded `max_sysex`; buffer already freed while waiting for `F7` or abort.
    Oversize,
}

/// Turns raw MIDI bytes, in whatever chunks the driver delivers them, into
/// complete messages.
pub struct Framer {
    max_sysex: usize,
    sysex: SysexBuf,
    sysex_len: usize,
    sysex_bytes: u64,
    running: Option<u8>,
    short: Vec<u8>,
}

impl Default for Framer {
    fn default() -> Self {
        Framer::new(MAX_SYSEX)
    }
}

/// Bytes in a short message that starts with this status byte.
fn short_len(status: u8) -> usize {
    match status {
        0x80..=0xBF | 0xE0..=0xEF | 0xF2 => 3,
        0xC0..=0xDF | 0xF1 | 0xF3 => 2,
        _ => 1,
    }
}

impl Framer {
    pub fn new(max_sysex: usize) -> Framer {
        Framer {
            max_sysex,
            sysex: SysexBuf::Idle,
            sysex_len: 0,
            sysex_bytes: 0,
            running: None,
            short: Vec::new(),
        }
    }

    /// Whether a SysEx is partly received.
    pub(crate) fn in_sysex(&self) -> bool {
        !matches!(self.sysex, SysexBuf::Idle)
    }

    /// Total SysEx bytes seen so far (`F0`, payload data, and closing `F7`).
    /// Real-time bytes (`F8`–`FF`) inside a SysEx do not advance this counter.
    pub(crate) fn sysex_bytes(&self) -> u64 {
        self.sysex_bytes
    }

    /// Drop any partial message (e.g. the port went away).
    pub(crate) fn reset(&mut self) -> Option<Discard> {
        self.short.clear();
        self.running = None;
        match std::mem::replace(&mut self.sysex, SysexBuf::Idle) {
            SysexBuf::Idle => None,
            SysexBuf::Collecting(_) | SysexBuf::Oversize => Some(Discard::Aborted {
                len: self.sysex_len,
            }),
        }
    }

    /// Feed raw bytes and invoke `on_msg` / `on_discard` directly with zero
    /// intermediate vector allocations.
    pub fn push_with(
        &mut self,
        bytes: &[u8],
        mut on_msg: impl FnMut(MidiMessage),
        mut on_discard: impl FnMut(Discard),
    ) {
        for &b in bytes {
            if b >= 0xF8 {
                // Real-time: may appear anywhere, even inside a SysEx.
                on_msg(MidiMessage::Short(vec![b]));
                continue;
            }
            if !matches!(self.sysex, SysexBuf::Idle) {
                if b == 0xF7 {
                    self.sysex_bytes += 1;
                    let len = self.sysex_len + 1;
                    match std::mem::replace(&mut self.sysex, SysexBuf::Idle) {
                        SysexBuf::Collecting(mut buf) if len <= self.max_sysex => {
                            buf.push(0xF7);
                            on_msg(MidiMessage::Sysex(buf));
                        }
                        _ => on_discard(Discard::Oversize { len }),
                    }
                    continue;
                }
                if b < 0x80 {
                    self.sysex_len += 1;
                    self.sysex_bytes += 1;
                    if let SysexBuf::Collecting(buf) = &mut self.sysex {
                        if self.sysex_len < self.max_sysex {
                            buf.push(b);
                        } else {
                            // Even with closing F7, this frame cannot fit; drop memory now.
                            self.sysex = SysexBuf::Oversize;
                        }
                    }
                    continue;
                }
                // Any other status byte ends the SysEx unfinished.
                self.sysex = SysexBuf::Idle;
                on_discard(Discard::Aborted {
                    len: self.sysex_len,
                });
            }
            if b == 0xF0 {
                self.sysex = if self.max_sysex >= 2 {
                    SysexBuf::Collecting(vec![0xF0])
                } else {
                    SysexBuf::Oversize
                };
                self.sysex_len = 1;
                self.sysex_bytes += 1;
                self.short.clear();
                self.running = None;
                continue;
            }
            if b >= 0x80 {
                self.short.clear();
                self.short.push(b);
                self.running = if b < 0xF0 { Some(b) } else { None };
                if b == 0xF7 {
                    // Stray end of exclusive.
                    self.short.clear();
                } else if short_len(b) == 1 {
                    on_msg(MidiMessage::Short(std::mem::take(&mut self.short)));
                }
                continue;
            }
            // Data byte outside a SysEx.
            if self.short.is_empty() {
                match self.running {
                    Some(s) => self.short.push(s),
                    None => continue,
                }
            }
            self.short.push(b);
            if self.short.len() == short_len(self.short[0]) {
                on_msg(MidiMessage::Short(std::mem::take(&mut self.short)));
            }
        }
    }

    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<MidiMessage>, discards: &mut Vec<Discard>) {
        self.push_with(bytes, |m| out.push(m), |d| discards.push(d));
    }
}

// ---------------------------------------------------------------------------
// Reply table (spec §4.2)

/// What a reply to a request looks like: its command byte, and the payload
/// must start with one of `prefixes` (an empty prefix matches anything).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expect {
    cmd: u8,
    prefixes: Vec<Vec<u8>>,
}

impl Expect {
    pub fn new(cmd: u8, prefix: &[u8]) -> Expect {
        Expect {
            cmd,
            prefixes: vec![prefix.to_vec()],
        }
    }

    pub fn matches(&self, m: &NtSysex<'_>) -> bool {
        m.cmd == self.cmd && self.prefixes.iter().any(|p| m.payload.starts_with(p))
    }
}

/// How the NT answers a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyClass {
    /// Exactly one reply.
    Single(Expect),
    /// No reply; sent in order without waiting.
    None,
    /// At most one reply; silence is normal. `0x50` answers only for
    /// string-valued parameters and `0x55` only for output-mode parameters.
    Maybe { expect: Expect, window: Duration },
    /// Lua (`0x08`, `0x09`): any `0x09` output within `window`; never a timeout.
    Optional { cmd: u8, window: Duration },
    /// Not in the table: wait briefly for a reply with the same command byte,
    /// and do not treat silence as a failure.
    Unknown { window: Duration },
}

const UNKNOWN_WINDOW: Duration = Duration::from_millis(200);
const MAYBE_WINDOW: Duration = Duration::from_millis(200);
const LUA_WINDOW: Duration = Duration::from_millis(300);

/// The reply class of a request. `payload` is the request payload after the
/// command byte.
pub fn reply_class(cmd: u8, payload: &[u8]) -> ReplyClass {
    use ReplyClass::*;
    let echo = |n: usize| Single(Expect::new(cmd, &payload[..n.min(payload.len())]));
    match cmd {
        0x01 => Single(Expect::new(0x33, &[])), // screenshot
        0x22 => Single(Expect::new(0x32, &[])), // version
        0x30 => Single(Expect::new(0x30, &[])), // number of algorithms
        0x31 | 0x64 | 0x65 => echo(3), // algorithm info, setting info, setting value by index
        0x39 => Single(Expect::new(0x39, &[])), // memory query
        // 0x52 with no slot (an algorithm list in older docs) gets no reply on fw 1.21.
        0x40 | 0x42 | 0x44 | 0x52 if !payload.is_empty() => echo(1),
        0x41 | 0x48 | 0x56 | 0x60 | 0x62 | 0x63 => Single(Expect::new(cmd, &[])),
        0x43 | 0x45 | 0x49 | 0x4B => echo(4), // slot + parameter
        0x50 | 0x55 => Maybe {
            expect: Expect::new(cmd, &payload[..4.min(payload.len())]),
            window: MAYBE_WINDOW,
        },
        0x59 => echo(1),                        // preset data kind
        0x61 => echo(1),                        // routing info by slot
        0x57 => Single(Expect::new(0x57, &[])), // perf page item: `<version> <index> …`
        0x7A => {
            // SD card: success `7A 00 <op>`, error `7A 01 <message>`.
            let op = payload.first().copied().unwrap_or(0);
            Single(Expect {
                cmd: 0x7A,
                prefixes: vec![vec![0x00, op], vec![0x01]],
            })
        }
        0x08 | 0x09 => Optional {
            cmd: 0x09,
            window: LUA_WINDOW,
        },
        0x04 | 0x07 | 0x11 | 0x12 | 0x20 | 0x32 | 0x33 | 0x34 | 0x35 | 0x36 | 0x37 | 0x38
        | 0x3A | 0x46 | 0x47 | 0x4A | 0x4D | 0x4E | 0x4F | 0x51 | 0x53 | 0x54 | 0x58 | 0x5A
        | 0x66 | 0x67 | 0x78 | 0x7F => None,
        _ => Unknown {
            window: UNKNOWN_WINDOW,
        },
    }
}

/// How long nt_helper waits for replies that may not come: it treats these
/// as optional, so the tunnel does too (nt_helper `disting_midi_manager.dart`
/// at 024c4dc0).
const TUNNEL_ENUM_STRINGS: Duration = Duration::from_millis(100);
const TUNNEL_MAPPING: Duration = Duration::from_millis(100);
const TUNNEL_PRESET_DATA: Duration = Duration::from_secs(1);
const TUNNEL_ROUTING: Duration = Duration::from_millis(500);
const TUNNEL_VALUE_STRING: Duration = Duration::from_millis(20);
const TUNNEL_SD_REMOUNT: Duration = Duration::from_secs(10);

/// The reply class of a tunnel client's request: `reply_class`, except for
/// the replies nt_helper treats as optional. Those are waited for once, as
/// long as nt_helper waits, with no retry and no ping: an NT that stays
/// silent is not unresponsive, and the next request is not held up.
pub(crate) fn tunnel_reply_class(cmd: u8, payload: &[u8]) -> ReplyClass {
    let window = match (cmd, payload.first()) {
        (0x49, _) => TUNNEL_ENUM_STRINGS,
        (0x4B, _) => TUNNEL_MAPPING,
        (0x59, _) => TUNNEL_PRESET_DATA,
        (0x61, _) => TUNNEL_ROUTING,
        (0x50, _) => TUNNEL_VALUE_STRING,
        (0x7A, Some(&0x06)) => TUNNEL_SD_REMOUNT,
        _ => return reply_class(cmd, payload),
    };
    match reply_class(cmd, payload) {
        ReplyClass::Single(expect) | ReplyClass::Maybe { expect, .. } => {
            ReplyClass::Maybe { expect, window }
        }
        other => other,
    }
}

/// Writes after which the NT may take a while to answer the next request.
pub(crate) fn is_structural_write(cmd: u8) -> bool {
    matches!(cmd, 0x32..=0x38 | 0x3A)
}

/// Commands no client may send: reboot to bootloader.
pub(crate) fn is_forbidden(cmd: u8, payload: &[u8]) -> bool {
    cmd == 0x7F && payload.first() == Some(&0x7F)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(chunks: &[&[u8]]) -> (Vec<MidiMessage>, Vec<Discard>) {
        let mut f = Framer::new(64);
        let (mut out, mut d) = (vec![], vec![]);
        for c in chunks {
            f.push(c, &mut out, &mut d);
        }
        (out, d)
    }

    #[test]
    fn build_and_parse_round_trip() {
        let m = build(3, 0x45, &[1, 0, 0, 5]);
        assert_eq!(
            m,
            vec![0xF0, 0, 0x21, 0x27, 0x6D, 3, 0x45, 1, 0, 0, 5, 0xF7]
        );
        let p = parse(&m).unwrap();
        assert_eq!((p.id, p.cmd, p.payload), (3, 0x45, &[1, 0, 0, 5][..]));
        assert!(parse(&[0xF0, 0x7E, 0, 0, 0, 0, 0, 0xF7]).is_none());
    }

    #[test]
    fn sixteen_bit_values() {
        for v in [-32768, -1, 0, 1, 127, 128, 1300, 32767] {
            assert_eq!(decode_i16(&encode16(v)), Some(v), "{v}");
        }
        assert_eq!(decode_u21(&[0x01, 0x00, 0x05]), Some(16384 + 5));
        assert_eq!(decode_i16(&[0x01, 0x00]), None);
        assert_eq!(decode_u21(&[]), None);
    }

    #[test]
    fn sysex_split_across_chunks() {
        let (out, d) = frame(&[&[0xF0, 0, 0x21], &[0x27, 0x6D, 0, 0x22], &[0xF7]]);
        assert_eq!(
            out,
            vec![MidiMessage::Sysex(vec![
                0xF0, 0, 0x21, 0x27, 0x6D, 0, 0x22, 0xF7
            ])]
        );
        assert!(d.is_empty());
    }

    #[test]
    fn realtime_inside_sysex_passes_through() {
        let (out, _) = frame(&[&[0xF0, 1, 0xF8, 2, 0xF7]]);
        assert_eq!(
            out,
            vec![
                MidiMessage::Short(vec![0xF8]),
                MidiMessage::Sysex(vec![0xF0, 1, 2, 0xF7])
            ]
        );
    }

    #[test]
    fn status_byte_aborts_sysex() {
        let (out, d) = frame(&[&[0xF0, 1, 2, 0xB0, 7, 100]]);
        assert_eq!(out, vec![MidiMessage::Short(vec![0xB0, 7, 100])]);
        assert_eq!(d, vec![Discard::Aborted { len: 3 }]);
        let (out, d) = frame(&[&[0xF0, 1, 0xF0, 2, 0xF7]]);
        assert_eq!(out, vec![MidiMessage::Sysex(vec![0xF0, 2, 0xF7])]);
        assert_eq!(d, vec![Discard::Aborted { len: 2 }]);
    }

    #[test]
    fn oversize_sysex_is_discarded() {
        let mut big = vec![0xF0];
        big.extend(std::iter::repeat_n(1u8, 100));
        big.push(0xF7);
        let (out, d) = frame(&[&big, &[0x90, 60, 100]]);
        assert_eq!(out, vec![MidiMessage::Short(vec![0x90, 60, 100])]);
        assert_eq!(d, vec![Discard::Oversize { len: 102 }]);

        // Exact max_sysex fits; one byte over releases the buffer immediately.
        let mut exact = vec![0xF0];
        exact.extend(std::iter::repeat_n(1u8, 62));
        exact.push(0xF7);
        let (out, d) = frame(&[&exact]);
        assert_eq!(out, vec![MidiMessage::Sysex(exact)]);
        assert!(d.is_empty());

        let mut f = Framer::new(64);
        let (mut out, mut d) = (vec![], vec![]);
        let mut over = vec![0xF0];
        over.extend(std::iter::repeat_n(1u8, 63));
        f.push(&over, &mut out, &mut d);
        assert!(matches!(f.sysex, SysexBuf::Oversize));
        assert!(f.in_sysex());
        f.push(&[0xF7], &mut out, &mut d);
        assert!(out.is_empty());
        assert_eq!(d, vec![Discard::Oversize { len: 65 }]);
        assert!(!f.in_sysex());
    }

    #[test]
    fn running_status() {
        let (out, _) = frame(&[&[0xBF, 0x76, 1, 0x76, 2], &[0xC0, 5]]);
        assert_eq!(
            out,
            vec![
                MidiMessage::Short(vec![0xBF, 0x76, 1]),
                MidiMessage::Short(vec![0xBF, 0x76, 2]),
                MidiMessage::Short(vec![0xC0, 5]),
            ]
        );
    }

    #[test]
    fn reply_table() {
        let v = reply_class(0x22, &[]);
        let ok = build(0, 0x32, b"v1.21.0beta\0");
        let ReplyClass::Single(e) = v else { panic!() };
        assert!(e.matches(&parse(&ok).unwrap()));

        let ReplyClass::Single(e) = reply_class(0x45, &[2, 0, 0, 7]) else {
            panic!()
        };
        assert!(e.matches(&parse(&build(0, 0x45, &[2, 0, 0, 7, 0, 1, 2])).unwrap()));
        assert!(!e.matches(&parse(&build(0, 0x45, &[2, 0, 0, 8, 0, 1, 2])).unwrap()));

        let ReplyClass::Single(e) = reply_class(0x7A, &[0x02, b'/', 0]) else {
            panic!()
        };
        assert!(e.matches(&parse(&build(0, 0x7A, &[0x00, 0x02, 1, 2])).unwrap()));
        assert!(e.matches(&parse(&build(0, 0x7A, b"\x01Unable to open file\0")).unwrap()));
        assert!(!e.matches(&parse(&build(0, 0x7A, &[0x00, 0x04])).unwrap()));

        assert!(matches!(reply_class(0x52, &[]), ReplyClass::Unknown { .. }));
        assert!(matches!(
            reply_class(0x50, &[0, 0, 0, 1]),
            ReplyClass::Maybe { .. }
        ));
        assert!(matches!(reply_class(0x52, &[3]), ReplyClass::Single(_)));
        assert_eq!(reply_class(0x46, &[0, 0, 0, 1, 0, 0, 5]), ReplyClass::None);
        assert!(matches!(reply_class(0x6F, &[]), ReplyClass::Unknown { .. }));
        assert!(is_forbidden(0x7F, &[0x7F]));
        assert!(!is_forbidden(0x7F, &[]));
        assert!(is_structural_write(0x37));
        assert!(!is_structural_write(0x46));
    }

    #[test]
    fn u64_le_round_trip_and_overflow() {
        for v in [0, 1, 127, 128, u64::MAX >> 1, u64::MAX] {
            assert_eq!(decode_u64_le(&encode_u64_le(v)), Some(v));
        }
        assert!(decode_u64_le(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 2]).is_none());
        assert!(decode_u64_le(&[0; 9]).is_none());
    }

    #[test]
    fn firmware_versions() {
        let f = Firmware::parse("v1.21.0beta").unwrap();
        assert_eq!((f.major, f.minor, f.patch), (1, 21, 0));
        assert!(f.supported());
        assert!(!Firmware::parse("v1.20.1").unwrap().supported());
        assert!(Firmware::parse("v2.0").unwrap().supported());
        assert!(Firmware::parse("garbage").is_none());
        assert_eq!(
            version_reply(b"v1.21.0beta\0Dec  5 2026 15:50:43\0"),
            ("v1.21.0beta".into(), "Dec  5 2026 15:50:43".into())
        );
    }
}
