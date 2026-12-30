//! In a browser: the page's own.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::task::{Poll, Waker};

use dioxus::html::FileData;
use wasm_bindgen::prelude::Closure;
use wasm_bindgen::{JsCast, JsValue};

use super::Dragged;

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

fn location() -> Option<web_sys::Location> {
    Some(web_sys::window()?.location())
}

pub fn now_ms() -> f64 {
    js_sys::Date::now()
}

/// (month 0–11, day, year) in the page's time zone.
pub fn date_parts(ms: f64) -> (u32, u32, i64) {
    let date = js_sys::Date::new(&ms.into());
    (
        date.get_month(),
        date.get_date(),
        i64::from(date.get_full_year()),
    )
}

/// (hour, minute) in the page's time zone.
pub fn clock(ms: f64) -> Option<(u32, u32)> {
    let date = js_sys::Date::new(&ms.into());
    Some((date.get_hours(), date.get_minutes()))
}

/// 32 random bytes, hex (`crypto.getRandomValues`: there on every page,
/// where `randomUUID` needs a secure one).
pub fn random_hex32() -> String {
    js_sys::eval("Array.from(crypto.getRandomValues(new Uint8Array(32)), b => b.toString(16).padStart(2, '0')).join('')")
        .ok()
        .and_then(|v| v.as_string())
        .filter(|s| s.len() == 64)
        .unwrap_or_default()
}

pub fn get(key: &str) -> Option<String> {
    storage()?.get_item(key).ok().flatten()
}

pub fn set(key: &str, value: &str) {
    if let Some(s) = storage() {
        let _ = s.set_item(key, value);
    }
}

pub fn remove(key: &str) {
    if let Some(s) = storage() {
        let _ = s.remove_item(key);
    }
}

pub fn origin() -> String {
    location().and_then(|l| l.origin().ok()).unwrap_or_default()
}

pub fn href() -> String {
    location().and_then(|l| l.href().ok()).unwrap_or_default()
}

pub fn pathname() -> String {
    location()
        .and_then(|l| l.pathname().ok())
        .unwrap_or_default()
}

pub fn search() -> String {
    location().and_then(|l| l.search().ok()).unwrap_or_default()
}

pub fn go(url: &str) {
    if let Some(l) = location() {
        let _ = l.set_href(url);
    }
}

/// Ask the browser to open a link in the app it belongs to
/// (`super::app_link`; `false`, and nothing done, for any other). The page
/// stays; whether an app took the link is not something a page is told.
pub fn open_app(url: &str) -> bool {
    super::app_link(url)
        .zip(location())
        .is_some_and(|(url, l)| l.set_href(url).is_ok())
}

/// `url` in a tab of its own.
pub fn open_beside(url: &str) {
    if let Some(w) = web_sys::window() {
        let _ = w.open_with_url_and_target(url, "_blank");
    }
}

pub fn replace(url: &str) {
    if let Some(l) = location() {
        let _ = l.replace(url);
    }
}

pub fn reload() {
    if let Some(l) = location() {
        let _ = l.reload();
    }
}

/// Reload without the page's query (`?org=` and the like).
pub fn reload_without_query() {
    if let Some(l) = location() {
        let _ = l.set_search("");
        let _ = l.reload();
    }
}

pub fn set_cookie(cookie: &str) {
    if let Some(doc) = web_sys::window().and_then(|w| w.document())
        && let Ok(html) = doc.dyn_into::<web_sys::HtmlDocument>()
    {
        let _ = html.set_cookie(cookie);
    }
}

/// The node's sync socket for an app under a mount (`None`: the page's
/// own host, at the root).
pub fn sync_url() -> Option<String> {
    if crate::mount::get().is_empty() {
        return None;
    }
    let loc = location()?;
    let proto = if loc.protocol().ok()? == "https:" {
        "wss"
    } else {
        "ws"
    };
    Some(format!(
        "{proto}://{}{}",
        loc.host().ok()?,
        crate::mount::api("/sync")
    ))
}

/// A number a page script gives back (a media element's time).
pub fn eval_f64(js: &str) -> Option<f64> {
    js_sys::eval(js).ok()?.as_f64()
}

pub fn eval(js: &str) {
    let _ = js_sys::eval(js);
}

/// One HTTP request with a body of bytes: its status and the answer's
/// bytes. A root path is the node's, reached under the app's mount.
pub async fn http_bytes(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
) -> Option<(u16, Vec<u8>)> {
    let init = web_sys::RequestInit::new();
    init.set_method(method);
    let h = web_sys::Headers::new().ok()?;
    for (k, v) in headers {
        h.set(k, v).ok()?;
    }
    init.set_headers(&h);
    if let Some(b) = body {
        init.set_body(&js_sys::Uint8Array::from(b.as_slice()).into());
    }
    let w = web_sys::window()?;
    let resp: web_sys::Response = wasm_bindgen_futures::JsFuture::from(
        w.fetch_with_str_and_init(&crate::mount::api(url), &init),
    )
    .await
    .ok()?
    .dyn_into()
    .ok()?;
    let status = resp.status();
    let buf = wasm_bindgen_futures::JsFuture::from(resp.array_buffer().ok()?)
        .await
        .ok()?;
    Some((status, js_sys::Uint8Array::new(&buf).to_vec()))
}

/// Text to the system clipboard: `false` when the page could not ask
/// for it (the browser may still refuse it later).
pub fn copy_text(text: &str) -> bool {
    match serde_json::to_string(text) {
        Ok(t) => js_sys::eval(&format!("navigator.clipboard.writeText({t})")).is_ok(),
        Err(_) => false,
    }
}

/// One HTTP request: its status and body. A root path is the node's,
/// reached under the app's mount.
pub async fn http(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Option<(u16, String)> {
    let init = web_sys::RequestInit::new();
    init.set_method(method);
    let h = web_sys::Headers::new().ok()?;
    for (k, v) in headers {
        h.set(k, v).ok()?;
    }
    init.set_headers(&h);
    if let Some(b) = body {
        init.set_body(&wasm_bindgen::JsValue::from_str(b));
    }
    let w = web_sys::window()?;
    let resp: web_sys::Response = wasm_bindgen_futures::JsFuture::from(
        w.fetch_with_str_and_init(&crate::mount::api(url), &init),
    )
    .await
    .ok()?
    .dyn_into()
    .ok()?;
    let status = resp.status();
    let text = wasm_bindgen_futures::JsFuture::from(resp.text().ok()?)
        .await
        .ok()?
        .as_string()
        .unwrap_or_default();
    Some((status, text))
}

/// A page saves a file with a download link: there is no share sheet.
///
/// # Errors
///
/// Always: say so, and let the link do it.
pub fn share_file(_name: &str, _bytes: &[u8]) -> Result<(), String> {
    Err("a page has no share sheet; the file is a download link".to_string())
}

/// A page previews a file in its own viewers, not the system's.
///
/// # Errors
///
/// Always: say so, and let the viewers do it.
pub fn preview_file(_name: &str, _bytes: &[u8]) -> Result<(), String> {
    Err("a page has no Quick Look; its viewers show the file".to_string())
}

/// A page keeps nothing of the files it opens but what the browser caches.
pub fn blob_cache() -> Option<std::path::PathBuf> {
    None
}

// ── files on their way up ───────────────────────────────────────────────

/// What the page's events tell a future: they put, it takes. An event runs
/// outside Dioxus; the future it wakes runs inside, where signals are.
struct Post<T>(Rc<RefCell<(VecDeque<T>, Option<Waker>)>>);

impl<T> Clone for Post<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Post<T> {
    fn new() -> Self {
        Self(Rc::new(RefCell::new((VecDeque::new(), None))))
    }

    fn put(&self, told: T) {
        let waker = {
            let mut held = self.0.borrow_mut();
            held.0.push_back(told);
            held.1.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    async fn next(&self) -> T {
        std::future::poll_fn(|cx| {
            let mut held = self.0.borrow_mut();
            match held.0.pop_front() {
                Some(told) => Poll::Ready(told),
                None => {
                    held.1 = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }
}

/// A file a person picked or dropped, read from where it is: a piece at a
/// time, so a big one is never in memory whole.
#[derive(Clone)]
pub struct LocalFile(web_sys::File);

impl LocalFile {
    pub fn of(file: &FileData) -> Option<Self> {
        file.inner()
            .downcast_ref::<web_sys::File>()
            .cloned()
            .map(Self)
    }

    pub fn size(&self) -> u64 {
        self.0.size() as u64
    }

    /// Its bytes `from..to` (`None`: it could not be read).
    pub async fn piece(&self, from: u64, to: u64) -> Option<Vec<u8>> {
        let part = self.0.slice_with_f64_and_f64(from as f64, to as f64).ok()?;
        let buf = wasm_bindgen_futures::JsFuture::from(part.array_buffer())
            .await
            .ok()?;
        Some(js_sys::Uint8Array::new(&buf).to_vec())
    }
}

/// A PUT on its way: dropped, it stops (nothing happens to one that is
/// through). Its handlers live as long as it does.
struct Sending {
    xhr: web_sys::XmlHttpRequest,
    _sent: Closure<dyn FnMut(web_sys::ProgressEvent)>,
    _over: Closure<dyn FnMut()>,
}

impl Drop for Sending {
    fn drop(&mut self) {
        if let Ok(upload) = self.xhr.upload() {
            upload.set_onprogress(None);
        }
        self.xhr.set_onloadend(None);
        let _ = self.xhr.abort();
    }
}

/// PUT `file` at `url`, telling `on_sent` how many of its bytes have gone
/// (`fetch` cannot say): the answer's status, `None` when none came. The
/// browser reads the file itself as it sends it. Dropping the future stops
/// the request. A root path is the node's, reached under the app's mount.
pub async fn put_file(
    url: &str,
    headers: &[(&str, &str)],
    file: &LocalFile,
    mut on_sent: impl FnMut(u64),
) -> Option<u16> {
    enum Told {
        Sent(u64),
        Over,
    }
    let xhr = web_sys::XmlHttpRequest::new().ok()?;
    xhr.open("PUT", &crate::mount::api(url)).ok()?;
    for (k, v) in headers {
        xhr.set_request_header(k, v).ok()?;
    }
    let post = Post::new();
    let sent = {
        let post = post.clone();
        Closure::<dyn FnMut(web_sys::ProgressEvent)>::new(move |e: web_sys::ProgressEvent| {
            post.put(Told::Sent(e.loaded() as u64));
        })
    };
    let over = {
        let post = post.clone();
        Closure::<dyn FnMut()>::new(move || post.put(Told::Over))
    };
    xhr.upload()
        .ok()?
        .set_onprogress(Some(sent.as_ref().unchecked_ref()));
    xhr.set_onloadend(Some(over.as_ref().unchecked_ref()));
    let sending = Sending {
        xhr,
        _sent: sent,
        _over: over,
    };
    let blob: &web_sys::Blob = &file.0;
    sending.xhr.send_with_opt_blob(Some(blob)).ok()?;
    while let Told::Sent(n) = post.next().await {
        on_sent(n);
    }
    let status = sending.xhr.status().ok()?;
    (status != 0).then_some(status)
}

/// Gives a function that lets go, or nothing when others were at it all the
/// time. Where the browser has no locks (a plain http address) everybody
/// goes ahead.
const ALONE: &str = r#"(function (name, wait) {
  if (!navigator.locks) return Promise.resolve(() => {});
  return new Promise((got) => {
    const stop = new AbortController();
    const late = setTimeout(() => stop.abort(), wait);
    navigator.locks.request(name, { signal: stop.signal }, () => {
      clearTimeout(late);
      return new Promise((done) => got(() => done()));
    }).catch(() => got(null));
  });
})"#;

/// While it is there, no other window of this address has the one of its
/// name.
pub struct Alone(js_sys::Function);

impl Drop for Alone {
    fn drop(&mut self) {
        let _ = self.0.call0(&JsValue::NULL);
    }
}

/// Wait at most `wait_ms` to be the only window at `name`.
pub async fn alone(name: &str, wait_ms: u32) -> Option<Alone> {
    let ask: js_sys::Function = js_sys::eval(ALONE).ok()?.dyn_into().ok()?;
    let asked = ask.call2(&JsValue::NULL, &name.into(), &wait_ms.into());
    let asked: js_sys::Promise = asked.ok()?.dyn_into().ok()?;
    let let_go = wasm_bindgen_futures::JsFuture::from(asked).await.ok()?;
    Some(Alone(let_go.dyn_into().ok()?))
}

/// While `on`, the browser asks before the page goes (closed, reloaded,
/// another address).
pub fn hold_page(on: bool) {
    eval(if on {
        "window.onbeforeunload = function (e) { e.preventDefault(); return 'Files are still uploading.'; }"
    } else {
        "window.onbeforeunload = null"
    });
}

/// Listens for files dragged in from the computer, calling `tell` with
/// `true` or `false` as they come over the page and leave it, with `null`
/// when they are dropped, and then with their `[file, path]` pairs (a
/// folder's files with their folders; no file: it could not be read), for
/// every drop in turn. What the page itself drags, and what an element of
/// it has already taken, is left alone. Gives what stops it.
const DRAGS: &str = r#"(function (tell) {
  let own = false, over = false, last = 0, line = Promise.resolve();
  const say = (on) => { if (on !== over) { over = on; tell(on); } };
  const files = (e) => !own && !!e.dataTransfer && Array.from(e.dataTransfer.types).includes('Files');
  const walk = async (entry, at, out) => {
    if (entry.isFile) {
      const file = await new Promise((ok) => entry.file(ok, () => ok(null)));
      out.push([file, at + entry.name]);
    } else if (entry.isDirectory) {
      const reader = entry.createReader();
      for (;;) {
        const some = await new Promise((ok) => reader.readEntries(ok, () => ok(null)));
        if (!some) out.push([null, at + entry.name]);
        if (!some || !some.length) break;
        for (const e of some) await walk(e, at + entry.name + '/', out);
      }
    }
  };
  const take = async (data) => {
    // Read before the first wait: the list is emptied once the event ends.
    const tops = Array.from(data.items || [])
      .filter((i) => i.kind === 'file')
      .map((i) => [i.webkitGetAsEntry ? i.webkitGetAsEntry() : null, i.getAsFile()]);
    const out = [];
    for (const [entry, file] of tops) {
      if (entry) await walk(entry, '', out);
      else if (file) out.push([file, file.name]);
    }
    return out;
  };
  const on = {
    dragstart: () => { own = true; },
    dragend: () => { own = false; },
    dragover: (e) => {
      if (!files(e)) return;
      last = Date.now();
      if (e.defaultPrevented) { say(false); return; }
      e.preventDefault();
      e.dataTransfer.dropEffect = 'copy';
      say(true);
    },
    // Out of the window, or (some browsers say no more) onto an element of
    // it: then they go on being dragged over it.
    dragleave: (e) => {
      if (!e.relatedTarget) setTimeout(() => { if (Date.now() - last > 200) say(false); }, 250);
    },
    drop: (e) => {
      const given = files(e);
      // A row dropped into a folder is gone before it could tell its end.
      own = false;
      say(false);
      if (e.defaultPrevented || !given) return;
      e.preventDefault();
      tell(null);
      const taken = take(e.dataTransfer).catch(() => [[null, '']]);
      line = line.then(() => taken).then(tell);
    },
  };
  for (const k in on) window.addEventListener(k, on[k]);
  return () => { for (const k in on) window.removeEventListener(k, on[k]); };
})"#;

/// The files dragged over the page, as long as it is kept.
pub struct Drags {
    post: Post<Dragged>,
    stop: Option<js_sys::Function>,
    _tell: Closure<dyn FnMut(JsValue)>,
}

impl Drags {
    pub fn listen() -> Self {
        let post = Post::new();
        let tell = {
            let post = post.clone();
            Closure::<dyn FnMut(JsValue)>::new(move |v: JsValue| post.put(dragged(&v)))
        };
        let told: &JsValue = tell.as_ref();
        let stop = js_sys::eval(DRAGS)
            .ok()
            .and_then(|f| f.dyn_into::<js_sys::Function>().ok())
            .and_then(|f| f.call1(&JsValue::NULL, told).ok())
            .and_then(|f| f.dyn_into::<js_sys::Function>().ok());
        Self {
            post,
            stop,
            _tell: tell,
        }
    }

    /// What happens next.
    pub async fn next(&self) -> Dragged {
        self.post.next().await
    }
}

impl Drop for Drags {
    fn drop(&mut self) {
        if let Some(f) = &self.stop {
            let _ = f.call0(&JsValue::NULL);
        }
    }
}

/// What [`DRAGS`] told.
fn dragged(v: &JsValue) -> Dragged {
    if let Some(on) = v.as_bool() {
        return Dragged::Over(on);
    }
    if v.is_null() {
        return Dragged::LetGo;
    }
    let pairs = js_sys::Array::from(v);
    let files: Vec<(LocalFile, String)> = pairs
        .iter()
        .filter_map(|pair| {
            let pair = js_sys::Array::from(&pair);
            let file = pair.get(0).dyn_into::<web_sys::File>().ok()?;
            Some((LocalFile(file), pair.get(1).as_string()?))
        })
        .collect();
    let missed = (pairs.length() as usize).saturating_sub(files.len());
    Dragged::Dropped { files, missed }
}
/// Ask from inside the click. Safari requires the clipboard request to
/// start before the network round trip. A failed request never writes.
pub fn prepare_copy()
-> impl FnOnce(Option<String>) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool>>> {
    use wasm_bindgen::{JsCast, JsValue};
    let finish = js_sys::eval(r#"(() => {
      if (!navigator.clipboard) return;
      if (!window.ClipboardItem || !navigator.clipboard.write)
        return async value => value != null && navigator.clipboard.writeText(value).then(()=>true,()=>false);
      let ok, fail;
      const data = new Promise((resolve,reject)=>{ok=resolve;fail=reject});
      const done = navigator.clipboard.write([new ClipboardItem({'text/plain': data})]).then(()=>true,()=>false);
      return value => {
        if (value == null) fail(); else ok(new Blob([value], {type:'text/plain'}));
        return done;
      };
    })()"#).ok().and_then(|v| v.dyn_into::<js_sys::Function>().ok());
    move |text| {
        Box::pin(async move {
            let Some(finish) = finish else { return false };
            let value = text.map(JsValue::from).unwrap_or(JsValue::NULL);
            let Ok(result) = finish.call1(&JsValue::NULL, &value) else {
                return false;
            };
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::resolve(&result))
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        })
    }
}

pub fn can_share_url() -> bool {
    eval_f64("navigator.share ? 1 : 0").is_some_and(|yes| yes > 0.0)
}

pub fn share_url(url: &str) -> bool {
    let url = serde_json::json!(url);
    js_sys::eval(&format!("navigator.share({{url:{url}}}).catch(()=>{{}})")).is_ok()
}
