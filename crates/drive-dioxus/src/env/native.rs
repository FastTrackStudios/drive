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

/// While it is there, no other app with this store has the one of its name.
pub struct Alone(#[allow(dead_code)] Option<std::fs::File>);

/// Wait at most `wait_ms` to be the only app at `name`. (A phone's app is
/// the only one with its store, and one that sleeps with a lock is ended.)
pub async fn alone(name: &str, wait_ms: u32) -> Option<Alone> {
    let file = drive_client::data_dir()
        .filter(|_| !cfg!(target_os = "ios"))
        .and_then(|dir| {
            let _ = std::fs::create_dir_all(&dir);
            std::fs::File::create(dir.join(format!("{name}.lock"))).ok()
        });
    let until = now_ms() + f64::from(wait_ms);
    while let Some(Err(std::fs::TryLockError::WouldBlock)) =
        file.as_ref().map(std::fs::File::try_lock)
    {
        if now_ms() > until {
            return None;
        }
        drive_client::sleep(50).await;
    }
    Some(Alone(file))
}

/// The folder this app keeps the files it opened in, one per content hash
/// (a phone opens them again with no connection).
pub fn blob_cache() -> Option<PathBuf> {
    Some(drive_client::data_dir()?.join("blobs"))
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

/// How an app that cannot start itself again (a phone's: iOS runs no second
/// copy of the program) starts over in place.
type Restart = std::sync::Arc<dyn Fn() + Send + Sync>;

static RESTART: Mutex<Option<Restart>> = Mutex::new(None);

/// Say how this app starts over without a new process: [`reload`] calls
/// `restart` instead of running the program again. The app remounts what
/// it drew, so every provider boots as it did on launch.
pub fn set_restart(restart: impl Fn() + Send + Sync + 'static) {
    *RESTART.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(restart));
}

/// A page reloads to start over (another org, signed out): the app starts
/// itself again, or in place when it said how ([`set_restart`]).
pub fn reload() {
    let restart = RESTART.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(restart) = restart {
        restart();
        return;
    }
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

/// No page scripts natively: nothing answers one with a number.
pub fn eval_f64(_js: &str) -> Option<f64> {
    None
}

/// A page script: a phone's web view runs it (the file picker, focus); a
/// native window has no page.
pub fn eval(js: &str) {
    #[cfg(target_os = "ios")]
    {
        // Fire and forget: nothing here waits for an answer.
        let _ = dioxus::document::eval(js);
    }
    #[cfg(not(target_os = "ios"))]
    let _ = js;
}

fn open_in_browser(url: &str) {
    #[cfg(target_os = "ios")]
    crate::ios::open_url(url);
    #[cfg(not(target_os = "ios"))]
    {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let _ = std::process::Command::new(opener).arg(url).spawn();
    }
}

/// Open a link in the app installed here that it belongs to
/// (`super::app_link`). `false`, and nothing opened, for any other link or
/// when no app here takes it, so a caller can open the page instead.
pub fn open_app(url: &str) -> bool {
    let Some(url) = super::app_link(url) else {
        return false;
    };
    if cfg!(target_os = "ios") {
        // A phone does not say whether an app took it: the page it is.
        return false;
    }
    if cfg!(target_os = "macos") {
        // `open` says at once when no app takes the link.
        return std::process::Command::new("open")
            .arg(url)
            .status()
            .is_ok_and(|s| s.success());
    }
    let scheme = url.split(':').next().unwrap_or_default();
    taken_here(scheme)
        && std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .is_ok()
}

/// Whether an app here opens links of `scheme`, by the lists a Linux
/// desktop keeps of what opens what. Read rather than asked for: `xdg-open`
/// hands a link nobody takes to a browser or shows an error, and
/// `xdg-mime` can take seconds to answer.
fn taken_here(scheme: &str) -> bool {
    let named = |var: &str| std::env::var_os(var).filter(|v| !v.is_empty());
    let home = |var: &str, usual: &str| {
        named(var)
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(named("HOME")?).join(usual)))
    };
    let dirs = |var: &str, usual: &str| -> Vec<PathBuf> {
        let list = named(var).unwrap_or_else(|| usual.into());
        std::env::split_paths(&list).collect()
    };
    let config = home("XDG_CONFIG_HOME", ".config")
        .into_iter()
        .chain(dirs("XDG_CONFIG_DIRS", "/etc/xdg"))
        .map(|d| d.join("mimeapps.list"));
    let data = home("XDG_DATA_HOME", ".local/share")
        .into_iter()
        .chain(dirs("XDG_DATA_DIRS", "/usr/local/share:/usr/share"))
        .flat_map(|d| ["mimeapps.list", "mimeinfo.cache"].map(|f| d.join("applications").join(f)));
    config
        .chain(data)
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .any(|list| names_an_app(&list, scheme))
}

/// Whether one of those lists names an app for links of `scheme`
/// (`x-scheme-handler/meals=meals.desktop;`), other than to say it no
/// longer opens them.
fn names_an_app(list: &str, scheme: &str) -> bool {
    let key = format!("x-scheme-handler/{scheme}");
    let mut removed = false;
    list.lines().map(str::trim).any(|line| {
        if line.starts_with('[') {
            removed = line == "[Removed Associations]";
        }
        !removed
            && line
                .split_once('=')
                .is_some_and(|(k, apps)| k.trim() == key && !apps.trim().is_empty())
    })
}

/// Hand a file to the system's share sheet (a phone: Save to Files, AirDrop,
/// Open in another app): `bytes` are written to a folder of their own in
/// the app's temporary files, named `name`, and the sheet is shown for it.
///
/// # Errors
///
/// Why there is no sheet: this is not a phone, or the file could not be
/// written, or the sheet could not be shown.
pub fn share_file(name: &str, bytes: &[u8]) -> Result<(), String> {
    #[cfg(target_os = "ios")]
    {
        crate::ios::share_file(&keep_for_the_system(name, bytes)?)
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = (name, bytes);
        Err(NO_SHEET.to_string())
    }
}

/// Show a file full screen in the system's Quick Look (a phone), written as
/// [`share_file`] writes it. A file Quick Look cannot show goes to the
/// share sheet.
///
/// # Errors
///
/// As [`share_file`].
pub fn preview_file(name: &str, bytes: &[u8]) -> Result<(), String> {
    #[cfg(target_os = "ios")]
    {
        crate::ios::preview_file(&keep_for_the_system(name, bytes)?)
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = (name, bytes);
        Err(NO_SHEET.to_string())
    }
}

#[cfg(not(target_os = "ios"))]
const NO_SHEET: &str = "there is no Quick Look or share sheet here; the file is a download link";

/// `bytes` as a file called `name` in the app's temporary files, for the
/// system to show: the path.
#[cfg(target_os = "ios")]
fn keep_for_the_system(name: &str, bytes: &[u8]) -> Result<std::path::PathBuf, String> {
    let dir = std::env::temp_dir().join("drive-share");
    // One file at a time: the last one's copy goes.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not keep the file ({e})"))?;
    let path = dir.join(file_name(name));
    std::fs::write(&path, bytes).map_err(|e| format!("could not keep the file ({e})"))?;
    Ok(path)
}

/// `name` as one file name: no folders, nothing that starts a hidden file
/// or climbs out of the folder, never empty, and no longer than a file system
/// takes (255 bytes), its ending kept: the system picks the viewer by it.
fn file_name(name: &str) -> String {
    let flat: String = name
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | '\0') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let flat = flat.trim().trim_start_matches('.');
    if flat.is_empty() {
        return "file".to_string();
    }
    if flat.len() <= NAME_BYTES {
        return flat.to_string();
    }
    let ending = flat
        .rfind('.')
        .map(|at| &flat[at..])
        .filter(|e| e.len() <= 16)
        .unwrap_or_default();
    let stem = &flat[..flat.len() - ending.len()];
    let mut end = NAME_BYTES - ending.len();
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ending}", &stem[..end])
}

/// The longest file name APFS (and most others) takes, in bytes.
const NAME_BYTES: usize = 255;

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

/// The phone's pasteboard.
#[cfg(target_os = "ios")]
mod clipboard {
    pub fn copy(text: &str) -> bool {
        crate::ios::copy_text(text)
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "ios"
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
    let path = drive_proto::route_of(&full);
    let span = tracing::info_span!(
        "drive.http",
        otel.name = %format!("{method} {path}"),
        otel.kind = "client",
        http.request.method = %method,
        url.path = %path,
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
        // Which build asks, so that a node can say who still uses what.
        let client = CLIENT.get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(format!(
                    "drive-app/{}",
                    // An iPhone build is told its version (scripts/bundle/ios.sh).
                    option_env!("DRIVE_APP_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
                ))
                .build()
                .unwrap_or_default()
        });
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

/// GET `url` into the folder this person's downloads go to, as `name` (or
/// `name (2)` beside another one): the answer's status, and where the file
/// is. It has its name only once all of it is there.
///
/// # Errors
///
/// Why there is no file: no answer, or it could not be written.
pub async fn download(
    url: &str,
    headers: &[(&str, &str)],
    name: &str,
) -> Result<(u16, Option<PathBuf>), String> {
    let folder = downloads().ok_or("there is no folder for downloads")?;
    download_into(folder, url, headers, name).await
}

async fn download_into(
    folder: PathBuf,
    url: &str,
    headers: &[(&str, &str)],
    name: &str,
) -> Result<(u16, Option<PathBuf>), String> {
    let full = if url.starts_with('/') {
        format!("{}{}", origin(), crate::mount::api(url))
    } else {
        url.to_string()
    };
    let headers: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let name = file_name(name);
    let done = drive_client::on_runtime(async move {
        let gone = |_: reqwest::Error| "the connection was lost".to_string();
        let mut req = reqwest::Client::new().get(full);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let mut resp = req.send().await.map_err(gone)?;
        let status = resp.status();
        if !status.is_success() {
            return Ok((status.as_u16(), None));
        }
        let cannot = |e: std::io::Error| format!("it could not be written ({e})");
        std::fs::create_dir_all(&folder).map_err(cannot)?;
        let mut part = Part::new(&folder).map_err(cannot)?;
        while let Some(bytes) = resp.chunk().await.map_err(gone)? {
            std::io::Write::write_all(&mut part.file, &bytes).map_err(cannot)?;
        }
        let path = part.finish(&folder, &name).map_err(cannot)?;
        Ok((status.as_u16(), Some(path)))
    });
    done.await
        .unwrap_or_else(|| Err("the download stopped".into()))
}

/// A download on its way: removed again unless it is finished.
struct Part {
    path: PathBuf,
    file: std::fs::File,
}

impl Part {
    fn new(folder: &std::path::Path) -> std::io::Result<Part> {
        let path = folder.join(format!(".drive-{}.part", random_hex32()));
        let file = std::fs::File::create_new(&path)?;
        Ok(Part { path, file })
    }

    /// All of it is there: under its name, or the first number that is free.
    fn finish(self, folder: &std::path::Path, name: &str) -> std::io::Result<PathBuf> {
        self.file.sync_all()?;
        let (stem, ending) = match name.rfind('.') {
            Some(at) if at > 0 => name.split_at(at),
            _ => (name, ""),
        };
        let mut n = 1;
        loop {
            let to = match n {
                1 => folder.join(name),
                n => folder.join(format!("{stem} ({n}){ending}")),
            };
            // Taken by an empty file first, so nothing is written over.
            match std::fs::File::create_new(&to) {
                Ok(_) => {
                    std::fs::rename(&self.path, &to)?;
                    return Ok(to);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        // Gone already when it has its name.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The folder this person's downloads go to: the one their desktop is set
/// to, else `Downloads` in their home.
fn downloads() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let home = PathBuf::from(home);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map_or_else(|| home.join(".config"), PathBuf::from)
        .join("user-dirs.dirs");
    let set = std::fs::read_to_string(config)
        .ok()
        .and_then(|dirs| download_dir(&dirs, &home));
    Some(set.unwrap_or_else(|| home.join("Downloads")))
}

/// `XDG_DOWNLOAD_DIR` in a `user-dirs.dirs`.
fn download_dir(dirs: &str, home: &std::path::Path) -> Option<PathBuf> {
    let said = dirs
        .lines()
        .find_map(|l| l.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?;
    let said = said.trim().trim_matches('"');
    let path = match said.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(said),
    };
    path.is_absolute().then_some(path)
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

/// Where a person signs in meanwhile: [`crate::auth::sign_in`] does it here.
pub fn open_beside(_url: &str) {}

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
mod app_tests {
    use super::names_an_app;

    #[test]
    fn a_desktops_lists_say_which_links_an_app_takes() {
        let list = "[Default Applications]\n\
                    x-scheme-handler/meals=meals.desktop\n\
                    x-scheme-handler/empty=\n\
                    text/plain=notes.desktop;\n\
                    \n\
                    [Removed Associations]\n\
                    x-scheme-handler/studio=studio.desktop;\n";
        assert!(names_an_app(list, "meals"));
        assert!(!names_an_app(list, "meal"));
        assert!(!names_an_app(list, "empty"));
        assert!(!names_an_app(list, "studio"), "taken away again");
        let cache = "[MIME Cache]\nx-scheme-handler/studio=studio.desktop;\n";
        assert!(names_an_app(cache, "studio"));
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

#[cfg(test)]
mod share_tests {
    use super::file_name;

    #[test]
    fn a_shared_name_is_one_plain_file_name() {
        assert_eq!(file_name("Mix v2.wav"), "Mix v2.wav");
        assert_eq!(file_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(file_name("a/b\\c"), "a_b_c");
        assert_eq!(file_name(".hidden"), "hidden");
        assert_eq!(file_name("  "), "file");
        assert_eq!(file_name(""), "file");
    }

    #[test]
    fn a_name_too_long_for_the_phone_is_cut_and_keeps_its_ending() {
        let long = format!("{}.wav", "é".repeat(200));
        let cut = file_name(&long);
        assert!(cut.len() <= 255 && cut.ends_with("é.wav"), "{cut}");
        // Only a dot far from the end: no ending to keep.
        let odd = format!("a.{}", "b".repeat(400));
        assert_eq!(file_name(&odd).len(), 255);
    }

    #[test]
    fn a_restart_replaces_running_the_program_again() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static RESTARTS: AtomicUsize = AtomicUsize::new(0);
        super::set_restart(|| {
            RESTARTS.fetch_add(1, Ordering::SeqCst);
        });
        super::reload();
        super::reload_without_query();
        assert_eq!(RESTARTS.load(Ordering::SeqCst), 2);
        *super::RESTART.lock().expect("not poisoned") = None;
    }
}

/// A link copied when the node answers.
pub fn prepare_copy() -> impl FnOnce(Option<String>) -> std::future::Ready<bool> {
    |text| std::future::ready(text.as_deref().is_some_and(copy_text))
}

pub fn can_share_url() -> bool {
    cfg!(target_os = "ios")
}

pub fn share_url(url: &str) -> bool {
    #[cfg(target_os = "ios")]
    {
        crate::ios::share_url(url).is_ok()
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = url;
        false
    }
}

#[cfg(test)]
mod download_tests {
    use std::path::Path;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    /// Answers one request with `head` and `body`.
    async fn once(head: &'static str, body: &'static str) -> String {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut to, _) = socket.accept().await.unwrap();
            let _ = to.read(&mut [0; 4096]).await;
            let _ = to
                .write_all(format!("{head}\r\n\r\n{body}").as_bytes())
                .await;
        });
        format!("http://{at}/blobs/x")
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_download_is_there_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let get = async |head, name| {
            let url = once(head, "words").await;
            download_into(dir.path().to_path_buf(), &url, &[], name).await
        };
        let whole = "HTTP/1.1 200 OK\r\ncontent-length: 5";
        for kept in ["a.txt", "a (2).txt"] {
            let (status, path) = get(whole, "a.txt").await.unwrap();
            assert_eq!((status, path), (200, Some(dir.path().join(kept))));
        }
        // Cut short, refused, and a name that climbs out.
        let cut = get("HTTP/1.1 200 OK\r\ncontent-length: 50", "b.txt").await;
        assert!(cut.is_err());
        let refused = get("HTTP/1.1 401 No\r\ncontent-length: 5", "c.txt").await;
        assert_eq!(refused, Ok((401, None)));
        get(whole, "../d.txt").await.unwrap();
        assert_eq!(names(dir.path()), ["_d.txt", "a (2).txt", "a.txt"]);
        let bytes = std::fs::read(dir.path().join("a.txt")).unwrap();
        assert_eq!(bytes, b"words");
    }

    #[test]
    fn downloads_go_where_the_desktop_says() {
        let home = Path::new("/home/sam");
        let at = |said: &str| download_dir(said, home);
        assert_eq!(
            at("# mine\nXDG_DOWNLOAD_DIR=\"$HOME/In\"\n"),
            Some("/home/sam/In".into())
        );
        assert_eq!(at("XDG_DOWNLOAD_DIR=\"/data/in\""), Some("/data/in".into()));
        assert_eq!(at("XDG_MUSIC_DIR=\"$HOME/M\""), None);
    }
}
