//! Thumbnails on a phone. Its page is the app's own, and an image in it
//! can neither name the node by a path nor say who is signed in; so the app
//! asks for a thumbnail itself, keeps it on the phone (one seen once is
//! there with no connection), and hands the page the picture as it is.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

use base64::Engine as _;
use dioxus::prelude::*;

/// What is kept in memory, as the page is given it: enough for the pages one
/// goes back and forth between.
const IN_MEMORY: usize = 24 * 1024 * 1024;

/// What is kept on the phone: past `MOST`, the oldest go until `KEPT` is left.
const MOST: u64 = 200 * 1024 * 1024;
const KEPT: u64 = 150 * 1024 * 1024;

/// A row that only flies past asks for nothing.
const SETTLED_MS: u32 = 80;

/// How long a thumbnail the node could not give is not asked for again.
const MISSED_MS: f64 = 5.0 * 60_000.0;

#[derive(Default)]
struct Shelf {
    pictures: HashMap<String, Rc<str>>,
    oldest: VecDeque<String>,
    bytes: usize,
    missed: HashMap<String, f64>,
}

impl Shelf {
    fn put(&mut self, url: &str, picture: Rc<str>) {
        if self.pictures.contains_key(url) {
            return;
        }
        self.bytes += picture.len();
        self.pictures.insert(url.to_string(), picture);
        self.oldest.push_back(url.to_string());
        while self.bytes > IN_MEMORY && self.oldest.len() > 1 {
            if let Some(gone) = self
                .oldest
                .pop_front()
                .and_then(|u| self.pictures.remove(&u))
            {
                self.bytes -= gone.len();
            }
        }
    }
}

thread_local! {
    static SHELF: RefCell<Shelf> = RefCell::default();
}

/// The thumbnail at the node's path `url` as the page can show it; `None`
/// until it is here, and when there is none.
pub fn use_picture(url: Option<String>) -> Option<String> {
    let mut here = use_signal(|| None::<(String, Rc<str>)>);
    let wanted = url.clone();
    let _asks = use_resource(use_reactive!(|wanted| async move {
        let url = wanted?;
        let picture = picture(&url).await?;
        here.set(Some((url, picture)));
        Some(())
    }));
    let url = url?;
    if let Some(p) = SHELF.with_borrow(|s| s.pictures.get(&url).cloned()) {
        return Some(p.to_string());
    }
    here()
        .filter(|(of, _)| *of == url)
        .map(|(_, p)| p.to_string())
}

async fn picture(url: &str) -> Option<Rc<str>> {
    if let Some(p) = SHELF.with_borrow(|s| s.pictures.get(url).cloned()) {
        return Some(p);
    }
    let file = file_for(url);
    let bytes = match file.as_deref().and_then(|f| std::fs::read(f).ok()) {
        Some(bytes) => bytes,
        None => {
            drive_dioxus::sleep(SETTLED_MS).await;
            let now = crate::host::now_ms();
            if SHELF.with_borrow(|s| s.missed.get(url).is_some_and(|at| now - at < MISSED_MS)) {
                return None;
            }
            match crate::host::request("GET", url, None, None).await {
                Some((200, bytes)) => {
                    if let Some(f) = &file {
                        keep(f, &bytes);
                    }
                    bytes
                }
                // No connection, not signed in just now, or the node is not
                // well: it is asked for again when it is seen again.
                None | Some((401 | 403 | 408 | 429 | 502..=504, _)) => return None,
                Some(_) => {
                    SHELF.with_borrow_mut(|s| s.missed.insert(url.to_string(), now));
                    return None;
                }
            }
        }
    };
    let picture: Rc<str> = as_data(&bytes)?.into();
    SHELF.with_borrow_mut(|s| s.put(url, picture.clone()));
    Some(picture)
}

/// The bytes of a picture as an address that holds it (`None`: no picture
/// the page draws).
fn as_data(bytes: &[u8]) -> Option<String> {
    let mime = match bytes {
        [0xff, 0xd8, ..] => "image/jpeg",
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => "image/webp",
        [_, _, _, _, b'f', b't', b'y', b'p', b'a', b'v', b'i', ..] => "image/avif",
        _ => return None,
    };
    let text = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:{mime};base64,{text}"))
}

/// Its name in the folder of kept thumbnails: a sidecar's address says what
/// it is of by content (`/sidecar/<key>/<kind>`), so what is kept under it
/// is never out of date.
fn name_for(url: &str) -> Option<String> {
    let path = url.split('?').next()?.strip_prefix("/sidecar/")?;
    let (key, kind) = path.split_once('/')?;
    let plain = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    (plain(key) && plain(kind)).then(|| format!("{key}.{kind}"))
}

fn file_for(url: &str) -> Option<PathBuf> {
    let files = drive_dioxus::env::blob_cache()?;
    Some(files.with_file_name("thumbnails").join(name_for(url)?))
}

/// Keep it if it can be; showing it does not depend on it.
fn keep(file: &Path, bytes: &[u8]) {
    thread_local!(static TIDIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    let Some(dir) = file.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    if !TIDIED.replace(true) {
        tidy(dir, MOST, KEPT);
    }
    // Under another name until it is whole: the app can end at any moment.
    let part = file.with_extension("part");
    if std::fs::write(&part, bytes).is_ok() {
        let _ = std::fs::rename(&part, file);
    }
}

/// Over `most` bytes, the oldest files of `dir` go until `kept` are left.
fn tidy(dir: &Path, most: u64, kept: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            m.is_file().then(|| {
                (
                    m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    m.len(),
                    e.path(),
                )
            })
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= most {
        return;
    }
    files.sort();
    for (_, size, path) in files {
        if total <= kept {
            return;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= size;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thumbnail_is_kept_by_what_it_is_of() {
        assert_eq!(
            name_for("/sidecar/s9eaf/thumb-256?name=a.jpg&space=home").as_deref(),
            Some("s9eaf.thumb-256")
        );
        for other in [
            "/sidecar/../thumb-256",
            "/sidecar/a/b/c",
            "/blobs/a",
            "/sidecar//x",
        ] {
            assert_eq!(name_for(other), None, "{other}");
        }
    }

    #[test]
    fn only_pictures_reach_the_page() {
        assert_eq!(
            as_data(&[0xff, 0xd8, 0xff]).as_deref(),
            Some("data:image/jpeg;base64,/9j/")
        );
        assert_eq!(as_data(b"{\"state\":\"missing\"}"), None);
        assert_eq!(as_data(b""), None);
    }

    #[test]
    fn the_shelf_lets_the_oldest_go() {
        let mut shelf = Shelf::default();
        let big: Rc<str> = "x".repeat(IN_MEMORY / 2).into();
        for n in ["a", "b", "c"] {
            shelf.put(n, big.clone());
        }
        assert!(!shelf.pictures.contains_key("a") && shelf.pictures.contains_key("c"));
        assert!(shelf.bytes <= IN_MEMORY);
    }

    #[test]
    fn the_folder_lets_the_oldest_go() {
        let dir = tempfile::tempdir().unwrap();
        for (n, age) in [("old", 300), ("mid", 200), ("new", 100)] {
            let path = dir.path().join(n);
            std::fs::write(&path, [0u8; 100]).unwrap();
            let at = SystemTime::now() - std::time::Duration::from_secs(age);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(at)
                .unwrap();
        }
        tidy(dir.path(), 300, 100);
        assert!(
            dir.path().join("old").exists(),
            "within the limit nothing goes"
        );
        tidy(dir.path(), 250, 200);
        assert!(!dir.path().join("old").exists() && dir.path().join("mid").exists());
    }
}
