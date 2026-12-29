//! In a native app (a desktop or phone build of the same app): a JSON file
//! beside the client's copies for the store, the node's HTTP address for
//! calls, and a restart where a page would reload.
//!
//! There is no page, so no location: an app is always at its root, and
//! the issuer's sign-in comes back to a loopback port of the app's instead
//! of a page (`crate::auth::sign_in`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use dioxus::html::FileData;

use super::Dragged;

pub fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// (month 0–11, day, year), in UTC (no time zone database here).
pub fn date_parts(ms: f64) -> (u32, u32, i64) {
    super::date_parts_utc(ms)
}

/// (hour, minute): not known here, where the time zone is not, and a clock
/// hours off is worse than none.
pub fn clock(_ms: f64) -> Option<(u32, u32)> {
    None
}

pub fn random_hex32() -> String {
    let mut b = [0u8; 32];
    if getrandom::fill(&mut b).is_err() {
        return String::new();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The store: one JSON object in a file, read and written whole (it holds
/// a few small keys: the org, the tokens).
fn store_path() -> Option<PathBuf> {
    Some(drive_client::data_dir()?.join("app-store.json"))
}

static STORE: Mutex<()> = Mutex::new(());

fn read_store() -> BTreeMap<String, String> {
    store_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_store(m: &BTreeMap<String, String>) {
    let Some(p) = store_path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(j) = serde_json::to_string(m) {
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, j).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

pub fn get(key: &str) -> Option<String> {
    let _g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    read_store().get(key).cloned()
}

pub fn set(key: &str, value: &str) {
    let _g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    let mut m = read_store();
    m.insert(key.to_string(), value.to_string());
    write_store(&m);
}

pub fn remove(key: &str) {
    let _g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    let mut m = read_store();
    if m.remove(key).is_some() {
        write_store(&m);
    }
}

/// The node's HTTP address stands in for the page's origin.
pub fn origin() -> String {
    drive_client::node_http()
}

pub fn href() -> String {
    format!("{}{}", origin(), crate::mount::page("/"))
}

/// An app is at its root.
pub fn pathname() -> String {
    crate::mount::page("/")
}

pub fn search() -> String {
    String::new()
}

/// Leaving for another address: an https page opens in the system's
/// browser; anything else (the app's own pages) is a restart.
pub fn go(url: &str) {
    if url.starts_with("https://") || url.starts_with("http://") {
        open_in_browser(url);
    } else {
        reload();
    }
}

pub fn replace(url: &str) {
    go(url);
}

/// A page reloads to start over (another org, signed out): the app starts
/// itself again.
pub fn reload() {
    if let Ok(exe) = std::env::current_exe() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if std::process::Command::new(exe).args(args).spawn().is_ok() {
            std::process::exit(0);
        }
    }
}

pub fn reload_without_query() {
    reload();
}

/// No cookies: a native app sends its token in a header.
pub fn set_cookie(_cookie: &str) {}

/// The client connects to its configured node.
pub fn sync_url() -> Option<String> {
    None
}

/// No page scripts natively.
pub fn eval_f64(_js: &str) -> Option<f64> {
    None
}

pub fn eval(_js: &str) {}

fn open_in_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener).arg(url).spawn();
}

/// Text to the system clipboard. `false` when it did not get there: no
/// clipboard to reach (no display, as on CI; a phone) or it refused. That
/// is logged, never a panic, so a caller shows "Copied" only on `true`.
pub fn copy_text(text: &str) -> bool {
    clipboard::copy(text)
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
mod clipboard {
    use std::cell::RefCell;

    thread_local! {
        /// One handle, kept: on X11 and Wayland the copied text is served
        /// by its owner and goes when the handle does. Per thread (the UI's,
        /// in practice) because a handle is not `Send` everywhere.
        static BOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) };
    }

    pub fn copy(text: &str) -> bool {
        BOARD.with_borrow_mut(|slot| {
            super::copy_with(slot, arboard::Clipboard::new, |c, t| c.set_text(t), text)
        })
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
mod clipboard {
    pub fn copy(_text: &str) -> bool {
        tracing::warn!("no system clipboard on this platform; nothing copied");
        false
    }
}

/// `text` through the handle in `slot`, opened by `open` the first time
/// and kept after. A handle that fails to take the text is dropped, so the
/// next copy opens a fresh one (the display may have come back).
#[cfg_attr(
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )),
    allow(dead_code)
)]
fn copy_with<C, E: std::fmt::Display>(
    slot: &mut Option<C>,
    open: impl FnOnce() -> Result<C, E>,
    set: impl FnOnce(&mut C, &str) -> Result<(), E>,
    text: &str,
) -> bool {
    if slot.is_none() {
        match open() {
            Ok(c) => *slot = Some(c),
            Err(e) => {
                tracing::warn!(clipboard.why = %e, "no system clipboard to copy to");
                return false;
            }
        }
    }
    let Some(c) = slot.as_mut() else {
        return false;
    };
    match set(c, text) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(clipboard.why = %e, "the system clipboard refused the text");
            *slot = None;
            false
        }
    }
}

/// One HTTP request with a body of bytes: its status and the answer's
/// bytes. A root path is the node's (`DRIVE_NODE`'s HTTP address), reached
/// under the app's mount.
pub async fn http_bytes(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
) -> Option<(u16, Vec<u8>)> {
    let full = if url.starts_with('/') {
        format!("{}{}", origin(), crate::mount::api(url))
    } else {
        url.to_string()
    };
    let path = full.split('?').next().unwrap_or(&full).to_string();
    let span = tracing::info_span!(
        "drive.http",
        otel.name = %format!("{method} {}", crate::env::route_of(&path)),
        otel.kind = "client",
        http.request.method = %method,
        url.full = %path,
        http.response.status_code = tracing::field::Empty,
    );
    let method = reqwest::Method::from_bytes(method.as_bytes()).ok()?;
    let mut headers: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    // This call's span, as the node's parent.
    {
        use opentelemetry::propagation::TextMapPropagator as _;
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;
        let mut carrier = std::collections::HashMap::new();
        opentelemetry_sdk::propagation::TraceContextPropagator::new()
            .inject_context(&span.context(), &mut carrier);
        headers.extend(carrier);
    }
    let recorded = span.clone();
    drive_client::on_runtime(async move {
        static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        let client = CLIENT.get_or_init(reqwest::Client::new);
        let mut req = client.request(method, full);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        if let Some(b) = body {
            req = req.body(b);
        }
        let resp = req.send().await.ok()?;
        let status = resp.status().as_u16();
        recorded.record("http.response.status_code", status);
        let bytes = resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default();
        Some((status, bytes))
    })
    .await
    .flatten()
}

/// One HTTP request: its status and body. A root path is the node's
/// (`DRIVE_NODE`'s HTTP address), reached under the app's mount.
pub async fn http(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Option<(u16, String)> {
    let (status, bytes) =
        http_bytes(method, url, headers, body.map(|b| b.as_bytes().to_vec())).await?;
    Some((status, String::from_utf8_lossy(&bytes).into_owned()))
}

/// A file a person picked, read from the disk a piece at a time.
#[derive(Clone)]
pub struct LocalFile(FileData);

impl LocalFile {
    pub fn of(file: &FileData) -> Option<Self> {
        Some(Self(file.clone()))
    }

    pub fn size(&self) -> u64 {
        self.0.size()
    }

    /// Its bytes `from..to` (`None`: it could not be read).
    pub async fn piece(&self, from: u64, to: u64) -> Option<Vec<u8>> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut file = std::fs::File::open(self.0.path()).ok()?;
        file.seek(SeekFrom::Start(from)).ok()?;
        let mut bytes = Vec::new();
        file.take(to.saturating_sub(from))
            .read_to_end(&mut bytes)
            .ok()?;
        Some(bytes)
    }
}

/// PUT `file` at `url`: the answer's status, `None` when none came.
/// `on_sent` hears of the whole file once it is through (Blitz picks no
/// files yet, so nobody watches a bar here).
pub async fn put_file(
    url: &str,
    headers: &[(&str, &str)],
    file: &LocalFile,
    mut on_sent: impl FnMut(u64),
) -> Option<u16> {
    let bytes = file.0.read_bytes().await.ok()?.to_vec();
    let size = bytes.len() as u64;
    let (status, _) = http_bytes("PUT", url, headers, Some(bytes)).await?;
    on_sent(size);
    Some(status)
}

/// No page to hold: closing the window leaves the app running.
pub fn hold_page(_on: bool) {}

/// Blitz tells of no files dragged over its window.
pub struct Drags;

impl Drags {
    pub fn listen() -> Self {
        Self
    }

    /// What happens next: nothing, here.
    pub async fn next(&self) -> Dragged {
        std::future::pending().await
    }
}

#[cfg(test)]
mod clipboard_tests {
    use super::copy_with;

    /// A clipboard that counts how often it was opened and keeps the
    /// last text, or refuses.
    struct Fake {
        refuse: bool,
        text: String,
    }

    fn set(c: &mut Fake, t: &str) -> Result<(), String> {
        if c.refuse {
            return Err("refused".into());
        }
        c.text = t.to_string();
        Ok(())
    }

    #[test]
    fn one_handle_is_opened_and_kept_across_copies() {
        let mut slot = None;
        let mut opened = 0;
        for text in ["first", "second"] {
            let open = || {
                opened += 1;
                Ok::<_, String>(Fake {
                    refuse: false,
                    text: String::new(),
                })
            };
            assert!(copy_with(&mut slot, open, set, text));
        }
        assert_eq!(opened, 1, "the owner stays alive, not one per copy");
        assert_eq!(slot.as_ref().map(|c| c.text.as_str()), Some("second"));
    }

    #[test]
    fn no_clipboard_is_false_not_a_panic() {
        let mut slot: Option<Fake> = None;
        let open = || Err::<Fake, _>("no display".to_string());
        assert!(!copy_with(&mut slot, open, set, "link"));
        assert!(slot.is_none());
    }

    #[test]
    fn a_refusing_handle_is_dropped_and_reopened_next_time() {
        let mut slot = Some(Fake {
            refuse: true,
            text: String::new(),
        });
        let never = || -> Result<Fake, String> { unreachable!("the kept handle is tried first") };
        assert!(!copy_with(&mut slot, never, set, "link"));
        assert!(slot.is_none(), "a failed handle is not kept");
        let fresh = || {
            Ok::<_, String>(Fake {
                refuse: false,
                text: String::new(),
            })
        };
        assert!(copy_with(&mut slot, fresh, set, "link"));
    }
}
