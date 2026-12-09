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
    // Too short is refused.
    assert!(decode_screen(&[1, 0x25]).is_none());
    // The raw form: one byte per pixel.
    let mut raw = vec![0];
    raw.extend((0..n).map(|i| (i % 16) as u8));
    assert_eq!(decode_screen(&raw).unwrap()[17], 1);
}

#[test]
fn screens_become_pngs() {
    let px = vec![15u8; SCREEN_WIDTH * SCREEN_HEIGHT];
    let png = screen_png(&px, 2);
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
        let exists = |files: &BTreeMap<String, Vec<u8>>, dirs: &[String], path: &str| {
            let l = path.to_ascii_lowercase();
            files
                .keys()
                .chain(dirs.iter())
                .any(|k| k.to_ascii_lowercase() == l)
        };
        match op {
            sd::op::LIST => {
                let dir = text(data);
                if !dirs.contains(&dir) {
                    return error("Unable to open directory");
                }
                let prefix = if dir == "/" {
                    "/".to_string()
                } else {
                    format!("{dir}/")
                };
                let mut body = vec![0, sd::op::LIST];
                for sub in dirs.iter() {
                    if let Some(name) = sub.strip_prefix(&prefix)
                        && !name.is_empty()
                        && !name.contains('/')
                    {
                        body.push(0x10);
                        body.extend([0; 6]);
                        body.extend(sd::encode_u64(0));
                        body.extend(name.as_bytes());
                        body.push(0);
                    }
                }
                for (path, bytes) in files.iter() {
                    if let Some(name) = path.strip_prefix(&prefix)
                        && !name.contains('/')
                    {
                        body.push(0x20);
                        body.extend([0; 6]);
                        body.extend(sd::encode_u64(bytes.len() as u64));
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
                let prefix = format!("{path}/");
                let empty = !files
                    .keys()
                    .chain(dirs.iter())
                    .any(|k| k.starts_with(&prefix));
                if files.remove(&path).is_some() {
                    reply(&[0, sd::op::DELETE])
                } else if empty && let Some(i) = dirs.iter().position(|d| *d == path) {
                    dirs.remove(i);
                    reply(&[0, sd::op::DELETE])
                } else {
                    error("Unable to delete file")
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
                if exists(&files, &dirs, &path) || !dirs.contains(&parent(&path)) {
                    return error("Unable to create folder");
                }
                dirs.push(path);
                reply(&[0, sd::op::MKDIR])
            }
            sd::op::RENAME => {
                let mut parts = data.split(|&b| b == 0);
                let (from, to) = (text(parts.next().unwrap()), text(parts.next().unwrap()));
                let case_only = from.eq_ignore_ascii_case(&to);
                if !exists(&files, &dirs, &from)
                    || (!case_only && exists(&files, &dirs, &to))
                    || !dirs.contains(&parent(&to))
                {
                    return error("Rename error");
                }
                let moved = |p: &str| {
                    (p == from).then(|| to.clone()).or_else(|| {
                        p.strip_prefix(&format!("{from}/"))
                            .map(|r| format!("{to}/{r}"))
                    })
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
            sd::op::REMOUNT => reply(&[0, sd::op::REMOUNT]),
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
    let m = memory(&s, "clck", &[1]).await.unwrap();
    assert_eq!(m["fits"], false, "SRAM has 10 free, 20 needed");
    assert_eq!(m["pools"]["dram"]["fits"], true);
    assert!(memory(&s, "clck", &[70000]).await.is_err());
    assert!(memory(&s, "clc", &[]).await.is_err());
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
