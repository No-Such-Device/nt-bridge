//! Operations on an NT (spec §5, "operations, not state"): the screen, CPU
//! and memory, and SD-card files. They go straight to the session; none of
//! them changes the NT model.

use crate::codec;
use crate::protocol::LibraryEntry;
use crate::sd::{self, Entry};
use crate::session::{Priority, Request, Session, SessionError};
use crate::view::{ToolError, code};
use serde_json::{Value, json};

/// The largest file the Bridge reads or writes, unless configured.
pub const DEFAULT_MAX_FILE: usize = 8 << 20;
/// The NT refuses longer requests.
const PATH_MAX: usize = 1000;

pub const SCREEN_WIDTH: usize = 256;
pub const SCREEN_HEIGHT: usize = 64;

pub fn session_error(e: SessionError) -> ToolError {
    let c = match e {
        SessionError::Timeout | SessionError::Unresponsive => code::NT_UNRESPONSIVE,
        SessionError::Closed => code::NT_ABSENT,
        _ => code::NT_ERROR,
    };
    ToolError::new(c, e.to_string())
}

fn invalid(m: impl Into<String>) -> ToolError {
    ToolError::new(code::INVALID, m)
}

async fn ask(session: &Session, cmd: u8, payload: &[u8]) -> Result<Vec<u8>, ToolError> {
    let r = session
        .request(Request::new(cmd, payload), Priority::Client)
        .await
        .map_err(session_error)?;
    r.payload()
        .map(<[u8]>::to_vec)
        .ok_or_else(|| ToolError::new(code::NT_ERROR, "empty reply"))
}

// ---------------------------------------------------------------------------
// Screen, CPU, memory

/// The screen as 4-bit pixels, row by row, from a `0x33` reply payload:
/// a format byte, then either one byte per pixel or (format 1) runs. A run
/// byte's low nibble is the pixel; below 0x70 its high nibble is the length
/// less one, else the next byte is the length less eight.
pub fn decode_screen(p: &[u8]) -> Option<Vec<u8>> {
    let n = SCREEN_WIDTH * SCREEN_HEIGHT;
    let (&format, data) = p.split_first()?;
    let mut px = Vec::with_capacity(n);
    if format == 1 {
        let mut i = 0;
        while i < data.len() && px.len() < n {
            let b = data[i];
            i += 1;
            let len = if b < 0x70 {
                (b >> 4) as usize + 1
            } else {
                let l = *data.get(i)? as usize + 8;
                i += 1;
                l
            };
            px.extend(std::iter::repeat_n(b & 0x0F, len));
        }
    } else {
        px.extend(data.iter().take(n).map(|b| b & 0x0F));
    }
    (px.len() >= n).then(|| {
        px.truncate(n);
        px
    })
}

/// The screen as a greyscale PNG, each pixel `scale` × `scale`.
pub fn screen_png(pixels: &[u8], scale: usize) -> Vec<u8> {
    let (w, h) = (SCREEN_WIDTH * scale, SCREEN_HEIGHT * scale);
    // The display's 16 levels, brightened as the NT's own panel looks.
    let level: Vec<u8> = (0..16)
        .map(|v| ((v as f64 / 15.0).powf(0.45) * 255.0).round() as u8)
        .collect();
    let mut img = Vec::with_capacity(w * h);
    for row in pixels.chunks(SCREEN_WIDTH) {
        let line: Vec<u8> = row
            .iter()
            .flat_map(|&p| std::iter::repeat_n(level[p as usize & 0x0F], scale))
            .collect();
        for _ in 0..scale {
            img.extend_from_slice(&line);
        }
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
    enc.set_color(png::ColorType::Grayscale);
    enc.set_depth(png::BitDepth::Eight);
    if let Ok(mut wr) = enc.write_header() {
        let _ = wr.write_image_data(&img);
    }
    out
}

/// `show_screen`: a PNG of the NT's display.
pub async fn screen(session: &Session, scale: usize) -> Result<Vec<u8>, ToolError> {
    // 1 asks for the run-length form (fw 1.21+).
    let p = ask(session, 0x01, &[0x01]).await?;
    let px = decode_screen(&p)
        .ok_or_else(|| ToolError::new(code::NT_ERROR, "the screenshot could not be decoded"))?;
    Ok(screen_png(&px, scale))
}

/// `show_cpu`: both cores and each slot, in percent.
pub async fn cpu(session: &Session) -> Result<Value, ToolError> {
    let p = ask(session, 0x62, &[]).await?;
    if p.len() < 2 {
        return Err(ToolError::new(code::NT_ERROR, "short CPU reply"));
    }
    Ok(json!({ "cores": [p[0], p[1]], "slots": &p[2..] }))
}

const POOLS: [&str; 4] = ["sram", "dram", "dtc", "itc"];

/// A `0x39` reply: status 3, then twelve 5-byte numbers: totals, used, and
/// what the algorithm asked about needs, each for SRAM, DRAM, DTC and ITC.
pub fn parse_memory(p: &[u8]) -> Option<Value> {
    if p.len() != 61 || p[0] != 3 {
        return None;
    }
    let n = |i: usize| -> u64 {
        p[1 + 5 * i..6 + 5 * i]
            .iter()
            .fold(0u64, |a, &b| (a << 7) | (b & 0x7F) as u64)
    };
    let mut pools = serde_json::Map::new();
    for (k, name) in POOLS.iter().enumerate() {
        let (total, used, required) = (n(k), n(4 + k), n(8 + k));
        pools.insert(
            (*name).into(),
            json!({
                "total": total, "used": used,
                "free": total.saturating_sub(used), "required": required,
                "fits": required <= total.saturating_sub(used),
            }),
        );
    }
    Some(Value::Object(pools))
}

/// The specifications to ask `0x39` about: `specs`, with any left out
/// taken from the algorithm's defaults. Refused, before anything is sent,
/// for a GUID the NT does not list, a plug-in it has not loaded (the NT
/// cannot size one), or values outside the algorithm's ranges: the NT
/// answers those with no sizes, or sizes for values it clamped.
pub fn memory_request(
    library: &[LibraryEntry],
    guid: &str,
    specs: &[i32],
) -> Result<Vec<i32>, ToolError> {
    if guid.len() != 4 || !guid.bytes().all(|b| (0x20..0x7F).contains(&b)) {
        return Err(invalid("a GUID is four characters"));
    }
    let Some(entry) = library.iter().find(|a| a.guid == guid) else {
        return Err(ToolError::new(
            code::NOT_FOUND,
            format!("no algorithm with GUID \"{guid}\"; see list_algorithms"),
        ));
    };
    if entry.is_plugin && !entry.is_loaded {
        return Err(invalid(format!(
            "{} is a plug-in the NT has not loaded, and the NT sizes only loaded algorithms; add_algorithm loads it",
            entry.name
        )));
    }
    let n = entry.specifications.len();
    if specs.len() > n.min(3) {
        return Err(invalid(match n {
            0 => format!("{} takes no specifications", entry.name),
            _ if n > 3 => "the NT takes at most three specifications here".to_string(),
            _ => format!("{} takes {n} specifications", entry.name),
        }));
    }
    let full: Vec<i32> = entry
        .specifications
        .iter()
        .take(3)
        .enumerate()
        .map(|(i, s)| specs.get(i).copied().unwrap_or(s.default))
        .collect();
    for (v, s) in full.iter().zip(&entry.specifications) {
        if !(s.min..=s.max).contains(v) {
            let what = if s.name.is_empty() {
                "specification"
            } else {
                &s.name
            };
            return Err(invalid(format!("{what} must be {}–{}", s.min, s.max)));
        }
    }
    Ok(full)
}

/// `check_memory`: would this algorithm, with these specifications, fit?
pub async fn memory(
    session: &Session,
    library: &[LibraryEntry],
    guid: &str,
    specs: &[i32],
) -> Result<Value, ToolError> {
    let specs = memory_request(library, guid, specs)?;
    let mut p = guid.as_bytes().to_vec();
    for i in 0..3 {
        p.extend(codec::encode16(specs.get(i).copied().unwrap_or(0)));
    }
    let r = ask(session, 0x39, &p).await?;
    let pools = parse_memory(&r)
        .ok_or_else(|| ToolError::new(code::NT_ERROR, "unexpected memory reply"))?;
    let fits = POOLS.iter().all(|k| pools[k]["fits"] == true);
    Ok(json!({ "guid": guid, "specifications": specs, "fits": fits, "pools": pools }))
}

// ---------------------------------------------------------------------------
// SD card

/// A path the NT can take: absolute, printable ASCII, no backslash (the
/// card takes it as a separator), no empty, `.` or `..` parts, and no
/// trailing `/` but on the root itself.
pub fn check_path(path: &str) -> Result<(), ToolError> {
    if !path.starts_with('/') {
        return Err(invalid("SD paths start with /"));
    }
    if path.len() > PATH_MAX || !path.bytes().all(|b| (0x20..0x7F).contains(&b)) {
        return Err(invalid(
            "SD paths are printable ASCII, up to 1000 characters",
        ));
    }
    if path.contains('\\') {
        return Err(invalid("SD paths use / only"));
    }
    if path != "/"
        && path[1..]
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err(invalid(
            "SD paths may not contain //, a trailing /, . or ..",
        ));
    }
    Ok(())
}

/// The directory and name of a file path.
fn split(path: &str) -> Result<(&str, &str), ToolError> {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    if name.is_empty() {
        return Err(invalid("give a file path, not a directory"));
    }
    Ok((if dir.is_empty() { "/" } else { dir }, name))
}

async fn sd(session: &Session, payload: Vec<u8>) -> Result<Vec<u8>, ToolError> {
    ask(session, 0x7A, &payload).await
}

/// `list_sd`: a directory's entries.
pub async fn list(session: &Session, path: &str) -> Result<Vec<Entry>, ToolError> {
    check_path(path)?;
    let p = sd(session, sd::list(path)).await?;
    sd::parse_list(&p).ok_or_else(|| ToolError::new(code::NT_ERROR, "unexpected listing reply"))
}

/// The entry for a file, from its directory's listing; None if there is
/// no such file. An error if the directory does not exist. Names compare
/// as the card does, ignoring case.
pub async fn stat(session: &Session, path: &str) -> Result<Option<Entry>, ToolError> {
    check_path(path)?;
    let (dir, name) = split(path)?;
    let entries = list(session, dir).await.map_err(|e| {
        if e.message.contains("Unable to open directory") {
            ToolError::new(code::NOT_FOUND, format!("no directory {dir}"))
        } else {
            e
        }
    })?;
    Ok(entries
        .into_iter()
        .find(|e| e.name.eq_ignore_ascii_case(name)))
}

fn too_large(what: &str, size: usize, max: usize) -> ToolError {
    ToolError::new(
        "too_large",
        format!("{what} is {size} bytes; the limit is {max} (max_file_mib in the Bridge's config)"),
    )
}

/// `read_sd_file`: the whole file, after checking its listing.
pub async fn read(session: &Session, path: &str, max: usize) -> Result<Vec<u8>, ToolError> {
    let entry = file_entry(session, path, max).await?;
    download(session, path, &entry).await
}

/// The listing of a file `read_sd_file` may read.
async fn file_entry(session: &Session, path: &str, max: usize) -> Result<Entry, ToolError> {
    check_path(path)?;
    let entry = stat(session, path)
        .await?
        .ok_or_else(|| ToolError::new(code::NOT_FOUND, format!("no file {path}")))?;
    if entry.directory {
        return Err(invalid(format!("{path} is a directory; use list_sd")));
    }
    if entry.size > max as u64 {
        return Err(too_large(path, entry.size as usize, max));
    }
    Ok(entry)
}

/// Download a whole file (the NT has no partial download: offset and count
/// fields after the path are ignored, checked on fw 1.21.0beta) and check
/// its length against the listing.
async fn download(session: &Session, path: &str, entry: &Entry) -> Result<Vec<u8>, ToolError> {
    let p = sd(session, sd::download(path)).await?;
    let bytes = sd::parse_download(&p)
        .ok_or_else(|| ToolError::new(code::NT_ERROR, "unexpected download reply"))?;
    if bytes.len() as u64 != entry.size {
        return Err(ToolError::new(
            code::NT_ERROR,
            format!(
                "the download held {} bytes; the file has {}",
                bytes.len(),
                entry.size
            ),
        ));
    }
    Ok(bytes)
}

/// The last file `read_sd_file` downloaded, so that reading it a piece at
/// a time downloads it once. Shared by every MCP session. A copy is used
/// only while the card lists the file unchanged and the NT's session has
/// sent nothing that may change the card since it was made.
#[derive(Default)]
pub struct FileCache(std::sync::Mutex<Option<Cached>>);

struct Cached {
    nt: String,
    path: String,
    size: u64,
    modified: Option<String>,
    card: u64,
    bytes: std::sync::Arc<Vec<u8>>,
}

impl FileCache {
    fn get(
        &self,
        nt: &str,
        path: &str,
        entry: &Entry,
        card: u64,
    ) -> Option<std::sync::Arc<Vec<u8>>> {
        let c = self.0.lock().unwrap();
        let c = c.as_ref()?;
        (c.nt == nt
            && c.path.eq_ignore_ascii_case(path)
            && c.size == entry.size
            && c.modified == entry.modified
            && c.card == card)
            .then(|| c.bytes.clone())
    }

    fn put(&self, nt: &str, path: &str, entry: &Entry, card: u64, bytes: std::sync::Arc<Vec<u8>>) {
        *self.0.lock().unwrap() = Some(Cached {
            nt: nt.to_string(),
            path: path.to_string(),
            size: entry.size,
            modified: entry.modified.clone(),
            card,
            bytes,
        });
    }
}

/// Which part of a file `read_sd_file` returns, and how.
#[derive(Debug, Clone, Copy, Default)]
pub struct Piece {
    pub offset: usize,
    pub length: Option<usize>,
    pub as_text: bool,
}

/// Most of a file one `read_sd_file` reply carries, and the default.
pub const READ_MAX: usize = 64 << 10;
pub const READ_DEFAULT: usize = 32 << 10;

/// `read_sd_file`: `length` bytes from `offset`. The file is downloaded
/// whole and kept (see [`FileCache`]), so the next piece comes from the
/// Bridge. With `as_text` the file must be UTF-8 throughout, and the piece
/// ends before a character the length would cut.
pub async fn read_range(
    session: &Session,
    cache: &FileCache,
    nt: &str,
    path: &str,
    max: usize,
    piece: Piece,
) -> Result<Value, ToolError> {
    let Piece {
        offset,
        length,
        as_text,
    } = piece;
    let length = length.unwrap_or(READ_DEFAULT);
    if !(1..=READ_MAX).contains(&length) {
        return Err(invalid(format!("length is 1 to {READ_MAX}")));
    }
    check_path(path)?;
    // The count before the listing: what this read downloads is kept only
    // if the listing and the download both came after the same count.
    let before = session.card_changes();
    let entry = file_entry(session, path, max).await?;
    let size = entry.size as usize;
    if offset > size {
        return Err(invalid(format!(
            "offset {offset} is past the end ({size} bytes)"
        )));
    }
    let mut out = json!({ "path": path, "size": size, "offset": offset });
    if let Some(m) = &entry.modified {
        out["modified"] = json!(m);
    }
    // Nothing left to send: no need to download (text must still be
    // checked, unless there is none).
    if offset == size && (!as_text || size == 0) {
        out[if as_text { "text" } else { "base64" }] = json!("");
        out["length"] = json!(0);
        return Ok(out);
    }
    // A copy counts only if nothing changed the card since it was made,
    // up to now, after the listing.
    let bytes = match cache.get(nt, path, &entry, session.card_changes()) {
        Some(b) => b,
        None => {
            let b = std::sync::Arc::new(download(session, path, &entry).await?);
            if session.card_changes() == before {
                cache.put(nt, path, &entry, before, b.clone());
            }
            b
        }
    };
    let mut end = offset.saturating_add(length).min(size);
    if as_text {
        let full = std::str::from_utf8(&bytes)
            .map_err(|_| invalid("the file is not UTF-8 text; read it without as_text"))?;
        if !full.is_char_boundary(offset) {
            return Err(invalid(format!(
                "offset {offset} is inside a character; use the next_offset a reply gave"
            )));
        }
        while !full.is_char_boundary(end) {
            end -= 1;
        }
        if end == offset && offset < size {
            return Err(invalid(format!(
                "length {length} is too short for the character at offset {offset}"
            )));
        }
        out["text"] = json!(&full[offset..end]);
    } else {
        out["base64"] = json!(b64(&bytes[offset..end]));
    }
    out["length"] = json!(end - offset);
    if end < size {
        out["next_offset"] = json!(end);
    }
    Ok(out)
}

fn b64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

/// Upload a whole file, a chunk at a time; the NT answers each chunk. On
/// failure, the bytes the NT had taken.
async fn upload(session: &Session, path: &str, bytes: &[u8]) -> Result<(), (usize, ToolError)> {
    if bytes.is_empty() {
        sd(session, sd::upload(path, 0, &[]))
            .await
            .map_err(|e| (0, e))?;
    }
    for (i, chunk) in bytes.chunks(sd::CHUNK).enumerate() {
        let at = i * sd::CHUNK;
        sd(session, sd::upload(path, at, chunk))
            .await
            .map_err(|e| (at, e))?;
    }
    Ok(())
}

/// `write_sd_file`: confirmed by the size the NT then lists.
pub async fn write(
    session: &Session,
    path: &str,
    bytes: &[u8],
    overwrite: bool,
    max: usize,
) -> Result<Value, ToolError> {
    check_path(path)?;
    if bytes.len() > max {
        return Err(too_large("the file", bytes.len(), max));
    }
    let existed = match stat(session, path).await? {
        Some(e) if e.directory => return Err(invalid(format!("{path} is a directory"))),
        Some(_) if !overwrite => {
            return Err(invalid(format!(
                "{path} exists; pass overwrite to replace it"
            )));
        }
        found => found.is_some(),
    };
    if let Err((written, e)) = upload(session, path, bytes).await {
        // The first chunk created (or emptied) the file: do not leave a new
        // file half written; say so when an old one was cut short.
        let removed = !existed && written > 0 && sd(session, sd::delete(path)).await.is_ok();
        return Err(ToolError {
            current: Some(json!({
                "path": path,
                "bytes_written": written,
                "partial_file_left": written > 0 && !removed,
                "replaced_file_damaged": existed,
            })),
            message: format!("{} (after {written} of {} bytes)", e.message, bytes.len()),
            ..e
        });
    }
    let held = stat(session, path).await?.map(|e| e.size);
    if held != Some(bytes.len() as u64) {
        return Err(ToolError {
            current: Some(json!({ "size": held })),
            ..ToolError::new(
                code::NOT_CONFIRMED,
                format!("the NT lists {path} with a different size"),
            )
        });
    }
    Ok(json!({ "path": path, "size": bytes.len() }))
}

/// `delete_sd_file`: a file, or an empty directory. Confirmed by it no
/// longer being listed.
pub async fn delete(session: &Session, path: &str) -> Result<Value, ToolError> {
    check_path(path)?;
    if path == "/" {
        return Err(invalid("the root cannot be deleted"));
    }
    match stat(session, path).await? {
        None => {
            return Err(ToolError::new(
                code::NOT_FOUND,
                format!("no file or directory {path}"),
            ));
        }
        Some(e) if e.directory && !list(session, path).await?.is_empty() => {
            return Err(invalid(format!(
                "{path} is a directory and not empty; delete what is in it first"
            )));
        }
        Some(_) => {}
    }
    sd(session, sd::delete(path)).await?;
    if stat(session, path).await?.is_some() {
        return Err(ToolError::new(
            code::NOT_CONFIRMED,
            format!("{path} is still listed"),
        ));
    }
    Ok(json!({ "path": path, "deleted": true }))
}

/// `make_sd_directory`: one level, in a directory that exists. A directory
/// that is already there is not an error. Confirmed by the listing.
pub async fn make_directory(session: &Session, path: &str) -> Result<Value, ToolError> {
    check_path(path)?;
    if path == "/" {
        return Err(invalid("the root always exists"));
    }
    match stat(session, path).await? {
        Some(e) if e.directory => return Ok(json!({ "path": path, "created": false })),
        Some(_) => return Err(invalid(format!("{path} is a file"))),
        None => {}
    }
    sd(session, sd::request(sd::op::MKDIR, path.as_bytes())).await?;
    match stat(session, path).await? {
        Some(e) if e.directory => Ok(json!({ "path": path, "created": true })),
        _ => Err(ToolError::new(
            code::NOT_CONFIRMED,
            format!("{path} is not listed as a directory"),
        )),
    }
}

/// `rename_sd`: a file or directory, to a new name or into another
/// directory that exists. Refused if `to` exists, unless only the case of
/// the name changes. Confirmed by the listings.
pub async fn rename(session: &Session, from: &str, to: &str) -> Result<Value, ToolError> {
    check_path(from)?;
    check_path(to)?;
    if from == "/" || to == "/" {
        return Err(invalid("the root cannot be renamed"));
    }
    if from == to {
        return Err(invalid("from and to are the same path"));
    }
    if from.len() + to.len() > PATH_MAX {
        return Err(invalid(format!(
            "the two paths together are over {PATH_MAX} characters"
        )));
    }
    let (from_l, to_l) = (from.to_ascii_lowercase(), to.to_ascii_lowercase());
    if to_l.starts_with(&format!("{from_l}/")) {
        return Err(invalid("a directory cannot move into itself"));
    }
    // The same entry, ignoring case: only the case of its own name can
    // change here, not that of the directories above it.
    let case_only = from_l == to_l;
    let entry = stat(session, from)
        .await?
        .ok_or_else(|| ToolError::new(code::NOT_FOUND, format!("no file or directory {from}")))?;
    let (_, to_name) = split(to)?;
    if case_only && entry.name == to_name {
        return Err(invalid(format!(
            "{from} is already called {to_name}; the case of the directories above it is not changed by renaming it"
        )));
    }
    if !case_only && stat(session, to).await?.is_some() {
        return Err(invalid(format!("{to} exists")));
    }
    let data = [from.as_bytes(), &[0], to.as_bytes(), &[0]].concat();
    sd(session, sd::request(sd::op::RENAME, &data)).await?;
    let landed = stat(session, to)
        .await?
        .is_some_and(|e| e.name == to_name && e.directory == entry.directory);
    let left = case_only || stat(session, from).await?.is_none();
    if !(landed && left) {
        return Err(ToolError::new(
            code::NOT_CONFIRMED,
            format!("the NT does not list {from} as {to}"),
        ));
    }
    Ok(json!({ "from": from, "to": to, "directory": entry.directory }))
}

/// `remount_sd`: the NT mounts its card again, to see changes made to it
/// elsewhere. The running preset carries on. Returns once the card lists
/// its root again, which with a preset running can take over 30 s
/// (spec §4.3).
pub async fn remount(session: &Session) -> Result<Value, ToolError> {
    sd(session, sd::request(sd::op::REMOUNT, &[0])).await?;
    let t = tokio::time::Instant::now();
    list(session, "/").await?;
    Ok(json!({
        "remounted": true,
        "card_ready_after_ms": t.elapsed().as_millis() as u64,
    }))
}

/// Ask the NT to rescan its plug-ins (fw 1.13+).
pub async fn rescan(session: &Session) -> Result<(), ToolError> {
    sd(session, sd::request(sd::op::RESCAN, &[]))
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests;
