//! Layer 1: disting NT SysEx codec. Bytes in, typed messages out; no state
//! beyond the byte framer.
//!
//! Sources: the 1.20 manual's "MIDI SysEx reference" and nt_helper's
//! `docs/SYSEX_REFERENCE.md`. Where they disagree, hardware wins.

use std::time::Duration;

/// Expert Sleepers manufacturer ID plus the disting NT product byte.
pub const NT_PREFIX: [u8; 4] = [0x00, 0x21, 0x27, 0x6D];

/// The largest SysEx message the framer keeps: nt_helper's 100 MiB, plus
/// room for the framing of the largest file download (50 MiB as nibbles).
pub const MAX_SYSEX: usize = (100 << 20) + 1024;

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

/// Build a disting NT SysEx message.
pub fn build(id: u8, cmd: u8, payload: &[u8]) -> Vec<u8> {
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

/// A null-terminated ASCII string at the start of `b`, and the bytes consumed
/// (including the terminator, when present).
pub fn cstr(b: &[u8]) -> (String, usize) {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    (
        String::from_utf8_lossy(&b[..end]).into_owned(),
        (end + 1).min(b.len()),
    )
}

/// Firmware version as the NT reports it, e.g. `v1.21.0beta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Firmware {
    pub text: String,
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
            text: text.trim().to_string(),
            major,
            minor,
            patch,
        })
    }

    /// v1 supports firmware 1.21 and later (spec §1).
    pub fn supported(&self) -> bool {
        (self.major, self.minor) >= (1, 21)
    }
}

/// Decode a `0x32` version reply payload: version text, then build date.
pub fn version_reply(payload: &[u8]) -> (String, String) {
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

/// Turns raw MIDI bytes, in whatever chunks the driver delivers them, into
/// complete messages (spec §3).
pub struct Framer {
    max_sysex: usize,
    sysex: Option<Vec<u8>>,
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
pub fn short_len(status: u8) -> usize {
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
            sysex: None,
            sysex_len: 0,
            sysex_bytes: 0,
            running: None,
            short: Vec::new(),
        }
    }

    /// Whether a SysEx is partly received.
    pub fn in_sysex(&self) -> bool {
        self.sysex.is_some()
    }

    /// Total SysEx bytes seen so far (`F0`, payload data, and closing `F7`).
    /// Real-time bytes (`F8`–`FF`) inside a SysEx do not advance this counter.
    pub fn sysex_bytes(&self) -> u64 {
        self.sysex_bytes
    }

    /// Drop any partial message (e.g. the port went away).
    pub fn reset(&mut self) -> Option<Discard> {
        self.short.clear();
        self.running = None;
        self.sysex.take().map(|_| Discard::Aborted {
            len: self.sysex_len,
        })
    }

    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<MidiMessage>, discards: &mut Vec<Discard>) {
        for &b in bytes {
            if b >= 0xF8 {
                // Real-time: may appear anywhere, even inside a SysEx.
                out.push(MidiMessage::Short(vec![b]));
                continue;
            }
            if let Some(buf) = self.sysex.as_mut() {
                if b == 0xF7 {
                    self.sysex_bytes += 1;
                    let len = self.sysex_len + 1;
                    let mut buf = self.sysex.take().unwrap_or_default();
                    if len > self.max_sysex {
                        discards.push(Discard::Oversize { len });
                    } else {
                        buf.push(0xF7);
                        out.push(MidiMessage::Sysex(buf));
                    }
                    continue;
                }
                if b < 0x80 {
                    self.sysex_len += 1;
                    self.sysex_bytes += 1;
                    if self.sysex_len <= self.max_sysex {
                        buf.push(b);
                    }
                    continue;
                }
                // Any other status byte ends the SysEx unfinished.
                self.sysex = None;
                discards.push(Discard::Aborted {
                    len: self.sysex_len,
                });
            }
            if b == 0xF0 {
                self.sysex = Some(vec![0xF0]);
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
                    out.push(MidiMessage::Short(std::mem::take(&mut self.short)));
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
                out.push(MidiMessage::Short(std::mem::take(&mut self.short)));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Reply table (spec §4.2)

/// What a reply to a request looks like: its command byte, and the payload
/// must start with one of `prefixes` (an empty prefix matches anything).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expect {
    pub cmd: u8,
    pub prefixes: Vec<Vec<u8>>,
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
    /// string-valued parameters and `0x55` only for output-mode parameters
    /// (checked on fw 1.21.0beta).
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
/// command byte. The read entries were checked on fw 1.21.0beta with
/// `examples/reply_check.rs`, and the "no reply" writes drew none (spec §12,
/// §15).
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
pub fn tunnel_reply_class(cmd: u8, payload: &[u8]) -> ReplyClass {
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

/// Reads that can safely be sent twice (spec §4.3).
pub fn is_idempotent_read(cmd: u8, payload: &[u8]) -> bool {
    matches!(reply_class(cmd, payload), ReplyClass::Single(_)) && cmd != 0x7A
}

/// Writes after which the NT may take a while to answer the next request.
pub fn is_structural_write(cmd: u8) -> bool {
    matches!(cmd, 0x32 | 0x33 | 0x34 | 0x35 | 0x36 | 0x38 | 0x3A)
}

/// Commands no client may send (spec §4.4): reboot to bootloader.
pub fn is_forbidden(cmd: u8, payload: &[u8]) -> bool {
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
