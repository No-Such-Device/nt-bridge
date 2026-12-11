//! The NT's SD-card sub-protocol (`0x7A`): request payloads and reply
//! parsing. Requests carry a trailing 7-bit checksum; replies start
//! `00 <op>` (success) or `01 <message>` (error, handled by the session).

use serde::Serialize;

pub mod op {
    pub const LIST: u8 = 0x01;
    pub const DOWNLOAD: u8 = 0x02;
    pub const DELETE: u8 = 0x03;
    pub const UPLOAD: u8 = 0x04;
    pub const RENAME: u8 = 0x05;
    pub const REMOUNT: u8 = 0x06;
    pub const MKDIR: u8 = 0x07;
    pub const RESCAN: u8 = 0x08;
}

/// Bytes of file data per upload chunk.
pub const CHUNK: usize = 512;

/// A `0x7A` payload: the op, its data, and a checksum that makes the 7-bit
/// sum of all three zero.
pub fn request(op: u8, data: &[u8]) -> Vec<u8> {
    assert!(op < 0x80, "SD op byte must be 7-bit");
    assert!(
        data.iter().all(|&b| b < 0x80),
        "SD request payload bytes must be 7-bit"
    );
    let mut body = Vec::with_capacity(data.len() + 2);
    body.push(op);
    body.extend_from_slice(data);
    let sum = body.iter().fold(0u32, |a, &b| a.wrapping_add(b as u32));
    body.push((0u32.wrapping_sub(sum) & 0x7F) as u8);
    body
}

fn assert_sd_path(path: &str) {
    assert!(
        path.bytes().all(|b| (1..0x80).contains(&b)),
        "SD path must be 7-bit ASCII without embedded NUL"
    );
}

fn path_bytes(path: &str) -> Vec<u8> {
    assert_sd_path(path);
    let mut d = path.as_bytes().to_vec();
    d.push(0);
    d
}

/// Whether a request may change what the SD card holds: a preset save,
/// an SD delete, upload, rename, remount or new directory, or a reboot
/// (which may enter USB mass storage).
pub fn changes_card(cmd: u8, payload: &[u8]) -> bool {
    match cmd {
        0x36 | 0x7F => true,
        0x7A => matches!(
            payload.first(),
            Some(&(op::DELETE | op::UPLOAD | op::RENAME | op::REMOUNT | op::MKDIR))
        ),
        _ => false,
    }
}

pub fn list(path: &str) -> Vec<u8> {
    assert_sd_path(path);
    request(op::LIST, path.as_bytes())
}

pub fn download(path: &str) -> Vec<u8> {
    assert_sd_path(path);
    request(op::DOWNLOAD, path.as_bytes())
}

pub fn delete(path: &str) -> Vec<u8> {
    assert_sd_path(path);
    request(op::DELETE, path.as_bytes())
}

pub fn mkdir(path: &str) -> Vec<u8> {
    assert_sd_path(path);
    request(op::MKDIR, path.as_bytes())
}

pub fn rename(from: &str, to: &str) -> Vec<u8> {
    assert_sd_path(from);
    assert_sd_path(to);
    let mut d = Vec::with_capacity(from.len() + to.len() + 2);
    d.extend_from_slice(from.as_bytes());
    d.push(0);
    d.extend_from_slice(to.as_bytes());
    d.push(0);
    request(op::RENAME, &d)
}

pub fn remount() -> Vec<u8> {
    request(op::REMOUNT, &[0])
}

pub fn rescan() -> Vec<u8> {
    request(op::RESCAN, &[])
}

/// Whether `cmd`/`req_payload` was a remount request and `reply_payload`
/// confirms it (`00 06`, not a `01` error).
pub(crate) fn is_remount_ok(cmd: u8, req_payload: &[u8], reply_payload: Option<&[u8]>) -> bool {
    cmd == 0x7A
        && req_payload.first() == Some(&op::REMOUNT)
        && reply_payload.is_some_and(|p| p.starts_with(&[0x00, op::REMOUNT]))
}

/// One upload chunk: the first one (offset 0) creates the file.
pub fn upload(path: &str, offset: usize, data: &[u8]) -> Vec<u8> {
    let mut d = path_bytes(path);
    d.push((offset == 0) as u8);
    d.extend(encode_u64(offset as u64));
    d.extend(encode_u64(data.len() as u64));
    for &b in data {
        d.push(b >> 4);
        d.push(b & 0x0F);
    }
    request(op::UPLOAD, &d)
}

/// A 64-bit value as ten 7-bit groups, most significant first.
pub(crate) fn encode_u64(v: u64) -> [u8; 10] {
    let mut o = [0u8; 10];
    for (i, b) in o.iter_mut().rev().enumerate() {
        *b = ((v >> (7 * i)) & 0x7F) as u8;
    }
    o
}

pub(crate) fn decode_u64(b: &[u8]) -> Option<u64> {
    let b = b.get(..10)?;
    if b[0] > 1 {
        return None;
    }
    Some(b.iter().fold(0u64, |a, &x| (a << 7) | (x & 0x7F) as u64))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub name: String,
    pub directory: bool,
    pub size: u64,
    /// When it was last written, by the NT's clock (no time zone), to the
    /// 2 s a FAT stamp holds: `2026-12-09T14:05:32`. None when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
}

/// A FAT date and time as ISO 8601; `None` for a zero or impossible date.
fn fat_stamp(date: u32, time: u32) -> Option<String> {
    let (day, month, year) = (date & 0x1F, (date >> 5) & 0x0F, 1980 + ((date >> 9) & 0x7F));
    let (hour, minute, second) = ((time >> 11) & 0x1F, (time >> 5) & 0x3F, 2 * (time & 0x1F));
    if !(1..=12).contains(&month) || day == 0 || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}"
    ))
}

/// FAT attribute bit for a directory.
const DIRECTORY: u8 = 0x10;

/// A listing reply's payload (after `7A`): `00 01`, then per entry an
/// attribute byte, six bytes of date and time, a 10-byte size and a
/// NUL-terminated name.
pub fn parse_list(p: &[u8]) -> Option<Vec<Entry>> {
    let mut rest = p.strip_prefix(&[0x00, op::LIST])?;
    let mut out = Vec::new();
    while rest.len() > 17 {
        let attr = rest[0] & 0x3F;
        let date = crate::codec::decode_u21(&rest[1..4])?;
        let time = crate::codec::decode_u21(&rest[4..7])?;
        let modified = fat_stamp(date, time);
        let size = decode_u64(&rest[7..17])?;
        let (name, used) = crate::codec::cstr_strict(&rest[17..])?;
        if name.is_empty() {
            break;
        }
        out.push(Entry {
            name,
            directory: attr & DIRECTORY != 0,
            size,
            modified,
        });
        rest = &rest[17 + used..];
    }
    Some(out)
}

/// A download reply's payload (after `7A`): `00 02`, then the file as
/// nibble pairs, high nibble first. A trailing odd byte (a checksum) is not
/// file data.
pub fn parse_download(p: &[u8]) -> Option<Vec<u8>> {
    let data = p.strip_prefix(&[0x00, op::DOWNLOAD])?;
    let (pairs, _checksum) = data.as_chunks::<2>();
    pairs
        .iter()
        .map(|&[hi, lo]| (hi <= 0x0F && lo <= 0x0F).then_some((hi << 4) | lo))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_zeroes_the_7_bit_sum() {
        for data in [&b"/"[..], b"/programs/plug-ins", &[0x7F; 300]] {
            let r = request(op::LIST, data);
            let sum: u32 = r.iter().map(|&b| b as u32).sum();
            assert_eq!(sum & 0x7F, 0);
            assert!(r.iter().all(|&b| b < 0x80));
        }
    }

    #[test]
    fn u64_round_trip() {
        for v in [0, 1, 127, 128, 512, 1 << 40, u64::MAX >> 1] {
            assert_eq!(decode_u64(&encode_u64(v)), Some(v));
        }
    }

    #[test]
    fn upload_chunks_carry_offset_length_and_nibbles() {
        let c = upload("/a", 0, &[0xAB, 0x01]);
        assert_eq!(&c[..4], &[op::UPLOAD, b'/', b'a', 0]);
        assert_eq!(c[4], 1, "the first chunk creates the file");
        assert_eq!(decode_u64(&c[5..15]), Some(0));
        assert_eq!(decode_u64(&c[15..25]), Some(2));
        assert_eq!(&c[25..29], &[0x0A, 0x0B, 0x00, 0x01]);
        assert_eq!(c.len(), 30);
        assert_eq!(upload("/a", 512, &[1])[4], 0);
    }

    #[test]
    fn listing_and_download_parse() {
        let mut p = vec![0x00, op::LIST];
        for (attr, size, name) in [(0x10u8, 0u64, "presets"), (0x20, 1234, "a.json")] {
            p.push(attr);
            if size == 0 {
                p.extend([0; 6]);
            } else {
                // 2026-12-09 14:05:32: date 0x5D89, time 0x70B0.
                let (d, t) = (0x5D89u32, 0x70B0u32);
                p.extend([(d >> 14) as u8, (d >> 7 & 0x7F) as u8, (d & 0x7F) as u8]);
                p.extend([(t >> 14) as u8, (t >> 7 & 0x7F) as u8, (t & 0x7F) as u8]);
            }
            p.extend(encode_u64(size));
            p.extend(name.as_bytes());
            p.push(0);
        }
        assert_eq!(
            parse_list(&p).unwrap(),
            vec![
                Entry {
                    name: "presets".into(),
                    directory: true,
                    size: 0,
                    modified: None,
                },
                Entry {
                    name: "a.json".into(),
                    directory: false,
                    size: 1234,
                    modified: Some("2026-12-09T14:05:32".into()),
                },
            ]
        );
        assert_eq!(
            parse_download(&[0x00, op::DOWNLOAD, 0x0A, 0x0B, 0x00, 0x01, 0x55]).unwrap(),
            vec![0xAB, 0x01]
        );
        assert!(parse_list(&[0x01, b'x']).is_none());
        // Truncated entry without NUL terminator is rejected.
        let mut trunc = vec![0x00, op::LIST, 0x20];
        trunc.extend([0; 6]);
        trunc.extend(encode_u64(5));
        trunc.extend(b"cut");
        assert!(parse_list(&trunc).is_none());
        // 70-bit overflow in decode_u64 is rejected.
        assert!(decode_u64(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_none());
    }
}
