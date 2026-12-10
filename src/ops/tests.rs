use super::*;

#[test]
fn run_length_screens_decode() {
    let n = SCREEN_WIDTH * SCREEN_HEIGHT;
    // A short run (3 pixels of 5), then long runs of 0 to fill the screen.
    let mut p = vec![1, 0x25];
    let mut left = n - 3;
    while left > 0 {
        let len = left.min(127 + 8);
        p.extend([0x70, (len - 8) as u8]);
        left -= len;
    }
    let px = decode_screen(&p).unwrap();
    assert_eq!(px.len(), n);
    assert_eq!(&px[..4], &[5, 5, 5, 0]);
    // Too short or unknown format byte is refused.
    assert!(decode_screen(&[1, 0x25]).is_none());
    let mut bad_fmt = vec![2];
    bad_fmt.extend(std::iter::repeat_n(0u8, n));
    assert!(decode_screen(&bad_fmt).is_none());
    // The raw form: one byte per pixel.
    let mut raw = vec![0];
    raw.extend((0..n).map(|i| (i % 16) as u8));
    assert_eq!(decode_screen(&raw).unwrap()[17], 1);
}

#[test]
fn screens_become_pngs() {
    let px = vec![15u8; SCREEN_WIDTH * SCREEN_HEIGHT];
    let png = screen_png(&px, 2).unwrap();
    assert_eq!(&png[1..4], b"PNG");
    // Width and height in the IHDR chunk.
    assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 512);
    assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 128);
}

#[test]
fn memory_replies_parse() {
    let mut p = vec![3];
    let field = |v: u64| -> [u8; 5] {
        [
            (v >> 28) as u8 & 0x0F,
            (v >> 21) as u8 & 0x7F,
            (v >> 14) as u8 & 0x7F,
            (v >> 7) as u8 & 0x7F,
            v as u8 & 0x7F,
        ]
    };
    for v in [1000, 2000, 300, 400, 900, 100, 0, 0, 50, 50, 0, 0] {
        p.extend(field(v));
    }
    let m = parse_memory(&p).unwrap();
    assert_eq!(m["sram"]["free"], 100);
    assert_eq!(m["sram"]["fits"], true);
    assert_eq!(m["dram"]["required"], 50);
    assert_eq!(m["dram"]["free"], 1900);
    p[0] = 2;
    assert!(parse_memory(&p).is_none());
}

#[test]
fn paths() {
    assert!(check_path("/presets/a.json").is_ok());
    for bad in [
        "presets", "/a/../b", "/é", "/a\0b", "/a\\b", "/a//b", "/a/", "/./a",
    ] {
        assert!(check_path(bad).is_err(), "{bad}");
    }
    assert_eq!(split("/a.json").unwrap(), ("/", "a.json"));
    assert_eq!(
        split("/programs/plug-ins/x.o").unwrap(),
        ("/programs/plug-ins", "x.o")
    );
    assert!(split("/").is_err());
    assert!(check_path("/").is_ok());
}

// ---------------------------------------------------------------------------
// The SD flows against a fake card

use crate::session::SessionConfig;
use crate::session::tests::fake;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Card = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;
type Dirs = Arc<Mutex<Vec<String>>>;

/// A card with the directories `dirs`; files are kept by full path.
fn card(dirs: &[&str]) -> (Session, Card) {
    card_failing(dirs, usize::MAX)
}

/// The same, refusing upload chunks from offset `fail_at` on.
fn card_failing(dirs: &[&str], fail_at: usize) -> (Session, Card) {
    let (s, files, _) = card_full(dirs, fail_at);
    (s, files)
}

/// The parent directory of a path.
fn parent(path: &str) -> String {
    match path.rsplit_once('/') {
        Some(("", _)) | None => "/".into(),
        Some((d, _)) => d.into(),
    }
}

/// The stored path that is `path`, ignoring case as the NT's FAT card does.
fn find<'a>(mut keys: impl Iterator<Item = &'a String>, path: &str) -> Option<String> {
    keys.find(|k| k.eq_ignore_ascii_case(path)).cloned()
}

/// A card whose directories can change: listings show them, and make
/// directory, rename and remount work as on the NT.
fn card_full(dirs: &[&str], fail_at: usize) -> (Session, Card, Dirs) {
    let files: Card = Arc::default();
    let dirs: Dirs = Arc::new(Mutex::new(dirs.iter().map(|d| d.to_string()).collect()));
    let (f, d) = (files.clone(), dirs.clone());
    let (session, _nt) = fake(0, SessionConfig::default(), move |id, cmd, p, _| {
        if cmd != 0x7A {
            return vec![];
        }
        let sum: u32 = p.iter().map(|&b| b as u32).sum();
        let reply = |body: &[u8]| vec![(Duration::ZERO, codec::build(id, 0x7A, body))];
        let error = |m: &str| reply(&[&[1u8][..], m.as_bytes(), &[0]].concat());
        if sum & 0x7F != 0 {
            return error("Checksum error");
        }
        let (op, data) = (p[0], &p[1..p.len() - 1]);
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let mut files = f.lock().unwrap();
        let mut dirs = d.lock().unwrap();
        // Paths compare ignoring case, as on the NT's FAT card.
        let under = |k: &str, dir: &str| -> Option<String> {
            let prefix = if dir == "/" {
                "/".to_string()
            } else {
                format!("{dir}/")
            };
            (k.len() > prefix.len() && k[..prefix.len()].eq_ignore_ascii_case(&prefix))
                .then(|| k[prefix.len()..].to_string())
        };
        match op {
            sd::op::LIST => {
                let Some(dir) = find(dirs.iter(), &text(data)) else {
                    return error("Unable to open directory");
                };
                let mut body = vec![0, sd::op::LIST];
                let entries = dirs
                    .iter()
                    .map(|d| (d, 0x10u8, 0u64))
                    .chain(files.iter().map(|(f, b)| (f, 0x20, b.len() as u64)));
                for (path, attr, size) in entries {
                    if let Some(name) = under(path, &dir)
                        && !name.contains('/')
                    {
                        body.push(attr);
                        body.extend([0; 6]);
                        body.extend(sd::encode_u64(size));
                        body.extend(name.as_bytes());
                        body.push(0);
                    }
                }
                reply(&body)
            }
            sd::op::DOWNLOAD => match files.get(&text(data)) {
                Some(b) => {
                    let mut body = vec![0, sd::op::DOWNLOAD];
                    body.extend(b.iter().flat_map(|x| [x >> 4, x & 0x0F]));
                    reply(&body)
                }
                None => error("Unable to open file"),
            },
            sd::op::DELETE => {
                let path = text(data);
                if let Some(k) = find(files.keys(), &path) {
                    files.remove(&k);
                    return reply(&[0, sd::op::DELETE]);
                }
                let empty = |d: &str| {
                    !files
                        .keys()
                        .chain(dirs.iter())
                        .any(|k| under(k, d).is_some())
                };
                match find(dirs.iter(), &path) {
                    Some(d) if d != "/" && empty(&d) => {
                        dirs.retain(|x| *x != d);
                        reply(&[0, sd::op::DELETE])
                    }
                    _ => error("Unable to delete file"),
                }
            }
            sd::op::UPLOAD => {
                let end = data.iter().position(|&b| b == 0).unwrap();
                let path = text(&data[..end]);
                let create = data[end + 1] == 1;
                let off = sd::decode_u64(&data[end + 2..]).unwrap() as usize;
                let n = sd::decode_u64(&data[end + 12..]).unwrap() as usize;
                if off >= fail_at {
                    return error("Disk full");
                }
                let nib = &data[end + 22..];
                let bytes: Vec<u8> = nib.chunks(2).map(|c| (c[0] << 4) | c[1]).collect();
                assert_eq!(bytes.len(), n);
                let file = files.entry(path).or_default();
                if create {
                    file.clear();
                }
                assert_eq!(file.len(), off, "chunks arrive in order");
                file.extend(bytes);
                reply(&[0, sd::op::UPLOAD])
            }
            sd::op::MKDIR => {
                let path = text(data);
                let taken = find(files.keys().chain(dirs.iter()), &path).is_some();
                match find(dirs.iter(), &parent(&path)) {
                    Some(p) if !taken => {
                        let name = &path[path.rfind('/').unwrap() + 1..];
                        dirs.push(if p == "/" {
                            format!("/{name}")
                        } else {
                            format!("{p}/{name}")
                        });
                        reply(&[0, sd::op::MKDIR])
                    }
                    _ => error("Unable to create folder"),
                }
            }
            sd::op::RENAME => {
                assert_eq!(data.last(), Some(&0), "from\\0to\\0");
                let mut parts = data[..data.len() - 1].split(|&b| b == 0);
                let (from, to) = (text(parts.next().unwrap()), text(parts.next().unwrap()));
                assert!(parts.next().is_none());
                let Some(from_key) = find(files.keys().chain(dirs.iter()), &from) else {
                    return error("Rename error");
                };
                let Some(to_dir) = find(dirs.iter(), &parent(&to)) else {
                    return error("Rename error");
                };
                let name = &to[to.rfind('/').unwrap() + 1..];
                let to_key = if to_dir == "/" {
                    format!("/{name}")
                } else {
                    format!("{to_dir}/{name}")
                };
                let same = from_key.eq_ignore_ascii_case(&to_key);
                if !same && find(files.keys().chain(dirs.iter()), &to_key).is_some() {
                    return error("Rename error");
                }
                let moved = |k: &str| {
                    if *k == from_key {
                        Some(to_key.clone())
                    } else {
                        under(k, &from_key).map(|r| format!("{to_key}/{r}"))
                    }
                };
                *files = std::mem::take(&mut *files)
                    .into_iter()
                    .map(|(k, v)| (moved(&k).unwrap_or(k), v))
                    .collect();
                for dir in dirs.iter_mut() {
                    if let Some(n) = moved(dir) {
                        *dir = n;
                    }
                }
                reply(&[0, sd::op::RENAME])
            }
            sd::op::REMOUNT => {
                assert_eq!(data, [0], "7A 06 00");
                reply(&[0, sd::op::REMOUNT])
            }
            _ => error("Unknown operation"),
        }
    });
    (session, files, dirs)
}

#[tokio::test]
async fn files_are_written_read_back_and_deleted() {
    let (s, files) = card(&["/", "/presets"]);
    let data: Vec<u8> = (0..1300u32).map(|i| (i * 31 % 256) as u8).collect();
    let r = write(&s, "/presets/a.bin", &data, false, 1 << 20)
        .await
        .unwrap();
    assert_eq!(r["size"], 1300);
    assert_eq!(
        files.lock().unwrap()["/presets/a.bin"],
        data,
        "three chunks, in order"
    );
    assert_eq!(read(&s, "/presets/a.bin", 1 << 20).await.unwrap(), data);

    let e = write(&s, "/presets/a.bin", b"x", false, 1 << 20)
        .await
        .unwrap_err();
    assert!(e.message.contains("overwrite"));
    write(&s, "/presets/a.bin", b"short", true, 1 << 20)
        .await
        .unwrap();
    assert_eq!(read(&s, "/presets/a.bin", 1 << 20).await.unwrap(), b"short");
    write(&s, "/empty", b"", false, 1 << 20).await.unwrap();
    assert_eq!(read(&s, "/empty", 1 << 20).await.unwrap(), b"");

    let e = read(&s, "/presets/a.bin", 3).await.unwrap_err();
    assert_eq!(e.code, "too_large");
    let e = write(&s, "/nowhere/a", b"x", false, 1 << 20)
        .await
        .unwrap_err();
    assert_eq!(e.code, code::NOT_FOUND);

    delete(&s, "/presets/a.bin").await.unwrap();
    assert!(!files.lock().unwrap().contains_key("/presets/a.bin"));
    let e = delete(&s, "/presets/a.bin").await.unwrap_err();
    assert_eq!(e.code, code::NOT_FOUND);
    let names: Vec<String> = list(&s, "/")
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, vec!["presets", "empty"]);
}

#[tokio::test]
async fn names_compare_without_case_as_on_the_card() {
    let (s, files) = card(&["/", "/presets"]);
    write(&s, "/presets/MyPreset.json", b"keep", false, 1 << 20)
        .await
        .unwrap();
    let e = write(&s, "/presets/mypreset.json", b"x", false, 1 << 20)
        .await
        .unwrap_err();
    assert!(e.message.contains("overwrite"), "{e:?}");
    assert_eq!(files.lock().unwrap()["/presets/MyPreset.json"], b"keep");
}

#[tokio::test]
async fn a_failed_upload_removes_a_new_file_and_reports_a_damaged_old_one() {
    let (s, files) = card_failing(&["/"], 1024);
    let data = vec![7u8; 2000];
    let e = write(&s, "/new.bin", &data, false, 1 << 20)
        .await
        .unwrap_err();
    let c = e.current.clone().unwrap();
    assert_eq!(c["bytes_written"], 1024, "{e:?}");
    assert_eq!(c["partial_file_left"], false);
    assert!(
        !files.lock().unwrap().contains_key("/new.bin"),
        "cleaned up"
    );
    assert!(e.message.contains("Disk full"));

    files.lock().unwrap().insert("/old.bin".into(), vec![1; 10]);
    let e = write(&s, "/old.bin", &data, true, 1 << 20)
        .await
        .unwrap_err();
    let c = e.current.unwrap();
    assert_eq!(c["replaced_file_damaged"], true);
    assert_eq!(c["partial_file_left"], true);
}

#[test]
fn bad_listings_and_downloads_are_caught() {
    let mut p = vec![0x00, sd::op::LIST, 0x20];
    p.extend([0; 6]);
    p.extend(sd::encode_u64(3));
    p.extend(b"a\0");
    p.push(0x20);
    p.extend([0; 16]);
    p.push(0);
    assert_eq!(
        sd::parse_list(&p).unwrap().len(),
        1,
        "an empty name ends it"
    );
    assert!(sd::parse_download(&[0x00, sd::op::DOWNLOAD, 0x10, 0x01]).is_none());
}

/// A session answering screen, CPU and memory requests.
fn panel() -> Session {
    let (session, _nt) = fake(0, SessionConfig::default(), |id, cmd, p, _| {
        let body = match cmd {
            0x01 => {
                assert_eq!(p, &[0x01], "the run-length form");
                let mut b = vec![1];
                let mut left = SCREEN_WIDTH * SCREEN_HEIGHT;
                while left > 0 {
                    let len = left.min(135);
                    b.extend([0x7F, (len - 8) as u8]);
                    left -= len;
                }
                return vec![(Duration::ZERO, codec::build(id, 0x33, &b))];
            }
            0x62 => vec![40, 60, 3, 0, 12],
            0x39 => {
                assert_eq!(&p[..4], b"clck");
                assert_eq!(p.len(), 13);
                let mut b = vec![3];
                for v in [100u32, 100, 100, 100, 90, 10, 0, 0, 20, 5, 0, 0] {
                    b.extend([0, 0, 0, (v >> 7) as u8, (v & 0x7F) as u8]);
                }
                b
            }
            _ => return vec![],
        };
        vec![(Duration::ZERO, codec::build(id, cmd, &body))]
    });
    session
}

#[tokio::test]
async fn screen_cpu_and_memory() {
    let s = panel();
    let png = screen(&s, 1).await.unwrap();
    assert_eq!(&png[1..4], b"PNG");
    let c = cpu(&s).await.unwrap();
    assert_eq!(c["cores"], json!([40, 60]));
    assert_eq!(c["slots"], json!([3, 0, 12]));
    let lib = library();
    let m = memory(&s, &lib, "clck", &[1]).await.unwrap();
    assert_eq!(m["fits"], false, "SRAM has 10 free, 20 needed");
    assert_eq!(m["pools"]["dram"]["fits"], true);
    assert_eq!(m["specifications"], json!([1]));
    assert!(memory(&s, &lib, "clck", &[70000]).await.is_err());
    assert!(memory(&s, &lib, "clc", &[]).await.is_err());
}

fn library() -> Vec<LibraryEntry> {
    let entry =
        |guid: &str, name: &str, specs: Vec<(i32, i32, i32)>, plugin, loaded| LibraryEntry {
            index: 0,
            guid: guid.into(),
            name: name.into(),
            specifications: specs
                .into_iter()
                .map(|(min, max, default)| crate::protocol::SpecificationInfo {
                    name: "Channels".into(),
                    min,
                    max,
                    default,
                    kind: 0,
                })
                .collect(),
            is_plugin: plugin,
            is_loaded: loaded,
            filename: None,
        };
    vec![
        entry("clck", "Clock", vec![(1, 4, 1)], false, true),
        entry(
            "mix2",
            "Mixer Stereo",
            vec![(1, 12, 4), (0, 8, 1)],
            false,
            true,
        ),
        entry("Haar", "Haar", vec![], false, true),
        entry("SLF2", "Shape LFO", vec![], true, false),
    ]
}

#[test]
fn memory_requests_are_checked_against_the_library() {
    let lib = library();
    // Left-out specifications take the algorithm's defaults, not 0.
    assert_eq!(memory_request(&lib, "clck", &[]).unwrap(), vec![1]);
    assert_eq!(memory_request(&lib, "mix2", &[2]).unwrap(), vec![2, 1]);
    assert_eq!(
        memory_request(&lib, "Haar", &[]).unwrap(),
        Vec::<i32>::new()
    );
    // Unknown GUIDs and unloaded plug-ins are refused before the NT is asked.
    let e = memory_request(&lib, "zzzz", &[]).unwrap_err();
    assert_eq!(e.code, code::NOT_FOUND);
    let e = memory_request(&lib, "SLF2", &[]).unwrap_err();
    assert_eq!(e.code, code::INVALID);
    assert!(e.message.contains("add_algorithm"), "{}", e.message);
    // Out of range, or more than the algorithm takes.
    let e = memory_request(&lib, "clck", &[99]).unwrap_err();
    assert_eq!(e.message, "Channels must be 1–4");
    assert!(memory_request(&lib, "clck", &[1, 1]).is_err());
    assert!(memory_request(&lib, "Haar", &[1]).is_err());
}

#[tokio::test]
async fn directories_are_made_once_in_a_directory_that_exists() {
    let (s, files, dirs) = card_full(&["/"], usize::MAX);
    let r = make_directory(&s, "/scratch").await.unwrap();
    assert_eq!(r["created"], true);
    assert!(dirs.lock().unwrap().contains(&"/scratch".to_string()));
    let r = make_directory(&s, "/scratch").await.unwrap();
    assert_eq!(r["created"], false, "already there");
    let e = make_directory(&s, "/no/such").await.unwrap_err();
    assert_eq!(e.code, code::NOT_FOUND);
    files.lock().unwrap().insert("/f".into(), vec![1]);
    let e = make_directory(&s, "/f").await.unwrap_err();
    assert_eq!(e.code, code::INVALID);
    let e = make_directory(&s, "/").await.unwrap_err();
    assert_eq!(e.code, code::INVALID);
    let listed: Vec<(String, bool)> = list(&s, "/")
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.name, e.directory))
        .collect();
    assert_eq!(listed, vec![("scratch".into(), true), ("f".into(), false)]);
}

#[tokio::test]
async fn files_and_directories_are_renamed_and_moved() {
    let (s, files, dirs) = card_full(&["/", "/d", "/d/sub"], usize::MAX);
    {
        let mut f = files.lock().unwrap();
        f.insert("/d/a.txt".into(), b"a".to_vec());
        f.insert("/d/c.txt".into(), b"c".to_vec());
        f.insert("/d/sub/b.txt".into(), b"b".to_vec());
    }
    let r = rename(&s, "/d/a.txt", "/d/b.txt").await.unwrap();
    assert_eq!(r["directory"], false);
    // Into another directory.
    rename(&s, "/d/b.txt", "/d/sub/moved.txt").await.unwrap();
    // A directory, with what is in it.
    let r = rename(&s, "/d/sub", "/d/sub2").await.unwrap();
    assert_eq!(r["directory"], true);
    // Only the case.
    rename(&s, "/d/c.txt", "/d/C.TXT").await.unwrap();
    let f: Vec<String> = files.lock().unwrap().keys().cloned().collect();
    assert_eq!(f, vec!["/d/C.TXT", "/d/sub2/b.txt", "/d/sub2/moved.txt"]);
    assert!(dirs.lock().unwrap().contains(&"/d/sub2".to_string()));

    let e = rename(&s, "/d/missing", "/d/x").await.unwrap_err();
    assert_eq!(e.code, code::NOT_FOUND);
    let e = rename(&s, "/d/C.TXT", "/d/sub2/b.txt").await.unwrap_err();
    assert_eq!(e.code, code::INVALID, "the destination exists");
    let e = rename(&s, "/d/C.TXT", "/nowhere/c.txt").await.unwrap_err();
    assert_eq!(e.code, code::NOT_FOUND, "no such directory");
    let e = rename(&s, "/d", "/d/sub2/d").await.unwrap_err();
    assert_eq!(e.code, code::INVALID, "into itself");
    // The same entry by another case of its directory: nothing to rename.
    let e = rename(&s, "/d/C.TXT", "/D/C.TXT").await.unwrap_err();
    assert_eq!(e.code, code::INVALID);
    // Its own case changes, written with another case of its directory.
    rename(&s, "/d/C.TXT", "/D/c.txt").await.unwrap();
    assert!(files.lock().unwrap().contains_key("/d/c.txt"));
    let long = format!("/{}", "x".repeat(600));
    let e = rename(&s, &long, &format!("{long}y")).await.unwrap_err();
    assert_eq!(e.code, code::INVALID, "too long together");
    for (from, to) in [("/", "/x"), ("/d", "/"), ("/d", "/d")] {
        let e = rename(&s, from, to).await.unwrap_err();
        assert_eq!(e.code, code::INVALID, "{from} -> {to}");
    }
}

#[tokio::test]
async fn only_empty_directories_are_deleted() {
    let (s, files, dirs) = card_full(&["/", "/d", "/d/sub"], usize::MAX);
    files.lock().unwrap().insert("/d/a".into(), vec![1]);
    let e = delete(&s, "/d").await.unwrap_err();
    assert_eq!(e.code, code::INVALID, "not empty");
    delete(&s, "/d/sub").await.unwrap();
    delete(&s, "/d/a").await.unwrap();
    delete(&s, "/d").await.unwrap();
    assert_eq!(*dirs.lock().unwrap(), vec!["/".to_string()]);
    let e = delete(&s, "/").await.unwrap_err();
    assert_eq!(e.code, code::INVALID);
}

#[tokio::test]
async fn a_remount_is_confirmed_by_the_card_listing() {
    let (s, _, _) = card_full(&["/"], usize::MAX);
    assert_eq!(remount(&s).await.unwrap()["remounted"], true);
}

#[tokio::test]
async fn a_file_is_read_in_pieces_from_one_download() {
    let (s, files) = card(&["/", "/presets"]);
    let data: Vec<u8> = (0..1300u32).map(|i| (i * 31 % 256) as u8).collect();
    write(&s, "/presets/a.bin", &data, false, 1 << 20)
        .await
        .unwrap();
    let cache = FileCache::default();
    let piece = |v: &Value| {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(v["base64"].as_str().unwrap())
            .unwrap()
    };

    let v = read_range(
        &s,
        &cache,
        "nt",
        "/presets/a.bin",
        1 << 20,
        Piece {
            offset: 0,
            length: Some(500),
            as_text: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (
            v["size"].clone(),
            v["length"].clone(),
            v["next_offset"].clone()
        ),
        (json!(1300), json!(500), json!(500))
    );
    assert_eq!(piece(&v), data[..500]);

    // The card changes the bytes but lists the same size and stamp: the
    // next piece comes from the file the Bridge kept, not a new download.
    files
        .lock()
        .unwrap()
        .get_mut("/presets/a.bin")
        .unwrap()
        .fill(0);
    let v = read_range(
        &s,
        &cache,
        "nt",
        "/presets/a.bin",
        1 << 20,
        Piece {
            offset: 500,
            length: None,
            as_text: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(piece(&v), data[500..]);
    assert!(v.get("next_offset").is_none(), "the rest fits");
    // Another NT, or a cleared cache, downloads again.
    let v = read_range(
        &s,
        &cache,
        "other",
        "/presets/a.bin",
        1 << 20,
        Piece {
            offset: 0,
            length: Some(4),
            as_text: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(piece(&v), [0; 4]);

    // An overwrite of the same size, sent through the NT's session (as a
    // tunnel client's or save_preset's would be), is never served stale.
    let newer: Vec<u8> = data.iter().map(|b| b ^ 0xFF).collect();
    write(&s, "/presets/a.bin", &newer, true, 1 << 20)
        .await
        .unwrap();
    let v = read_range(
        &s,
        &cache,
        "nt",
        "/presets/a.bin",
        1 << 20,
        Piece {
            offset: 0,
            length: Some(8),
            as_text: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(piece(&v), newer[..8]);

    // At the end: nothing more. Past it, or a bad length: refused.
    let v = read_range(
        &s,
        &cache,
        "nt",
        "/presets/a.bin",
        1 << 20,
        Piece {
            offset: 1300,
            length: None,
            as_text: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(v["length"], 0);
    for (offset, length) in [(1301, None), (0, Some(0)), (0, Some(READ_MAX + 1))] {
        let e = read_range(
            &s,
            &cache,
            "nt",
            "/presets/a.bin",
            1 << 20,
            Piece {
                offset,
                length,
                as_text: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, code::INVALID, "{offset} {length:?}");
    }
}

#[tokio::test]
async fn text_pieces_end_on_a_whole_character() {
    let (s, _files) = card(&["/", "/presets"]);
    write(&s, "/presets/t.txt", "hé€x".as_bytes(), false, 1 << 20)
        .await
        .unwrap();
    let cache = FileCache::default();
    let read = |offset, length| {
        let (s, cache) = (&s, &cache);
        async move {
            read_range(
                s,
                cache,
                "nt",
                "/presets/t.txt",
                1 << 20,
                Piece {
                    offset,
                    length: Some(length),
                    as_text: true,
                },
            )
            .await
        }
    };
    // "h" is 1 byte, "é" 2, "€" 3: a 2-byte piece stops before the é.
    let v = read(0, 2).await.unwrap();
    assert_eq!(
        (v["text"].clone(), v["next_offset"].clone()),
        (json!("h"), json!(1))
    );
    let v = read(1, 4).await.unwrap();
    assert_eq!(
        (v["text"].clone(), v["next_offset"].clone()),
        (json!("é"), json!(3))
    );
    let v = read(3, 100).await.unwrap();
    assert_eq!(v["text"], "€x");
    assert!(v.get("next_offset").is_none());
    let e = read(2, 10).await.unwrap_err();
    assert!(e.message.contains("inside a character"), "{}", e.message);
    let e = read(3, 2).await.unwrap_err();
    assert!(e.message.contains("too short"), "{}", e.message);

    // A file that is not UTF-8 is refused whole, whichever piece is asked
    // for: one starting with a continuation byte, or a cut-off character.
    write(&s, "/presets/c.bin", &[0x80, 0x41], false, 1 << 20)
        .await
        .unwrap();
    write(&s, "/presets/d.bin", &[0xE2, 0x82, 0xFF], false, 1 << 20)
        .await
        .unwrap();
    for (path, length) in [("/presets/c.bin", None), ("/presets/d.bin", Some(2))] {
        let e = read_range(
            &s,
            &cache,
            "nt",
            path,
            1 << 20,
            Piece {
                offset: 0,
                length,
                as_text: true,
            },
        )
        .await
        .unwrap_err();
        assert!(e.message.contains("not UTF-8"), "{path}: {}", e.message);
    }
    write(&s, "/presets/b.bin", &[0x66, 0xFF, 0x66], false, 1 << 20)
        .await
        .unwrap();
    let e = read_range(
        &s,
        &cache,
        "nt",
        "/presets/b.bin",
        1 << 20,
        Piece {
            offset: 0,
            length: None,
            as_text: true,
        },
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("not UTF-8"), "{}", e.message);
}
