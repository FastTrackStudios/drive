//! In a browser: the page's WebSocket, its timers, `localStorage` for who
//! this is and IndexedDB for the documents' copies.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;

use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::Closure;
use web_sys::{BinaryType, MessageEvent, WebSocket};

use crate::owner::Owner;
use crate::{Drive, idb};

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

pub(crate) fn random() -> f64 {
    js_sys::Math::random()
}

pub(crate) async fn sleep(ms: u32) {
    gloo_timers::future::TimeoutFuture::new(ms).await;
}

pub(crate) fn spawn(fut: impl Future<Output = ()> + 'static) {
    wasm_bindgen_futures::spawn_local(fut);
}

pub(crate) fn after(ms: u32, f: impl FnOnce() + 'static) {
    gloo_timers::callback::Timeout::new(ms, f).forget();
}

/// The page's own host.
pub(crate) fn default_url() -> String {
    let loc = web_sys::window().expect("a window").location();
    let proto = if loc.protocol().unwrap_or_default() == "https:" {
        "wss"
    } else {
        "ws"
    };
    format!("{proto}://{}/sync", loc.host().unwrap_or_default())
}

pub(crate) fn load_me() -> Option<String> {
    storage()?.get_item("drive:me").ok().flatten()
}

pub(crate) fn save_me(json: &str) {
    if let Some(s) = storage() {
        let _ = s.set_item("drive:me", json);
    }
}

/// Where one client's copies are.
#[derive(Clone, Debug)]
pub(crate) enum Copies {
    /// The page's one database, whoever is signed in.
    App,
    /// One owner's own database. Its name is the owner's, so it says whose
    /// the copies in it are.
    In(String),
    /// Nowhere: what is there is not this client's to read or write.
    Nowhere,
}

impl Copies {
    /// `owner`'s place.
    pub(crate) fn of(owner: &Owner) -> Result<Copies, String> {
        Ok(Copies::In(format!("drive/{}", owner.place().join("/"))))
    }

    /// `owner`'s place, if there is one: nothing is made. A browser that
    /// doesn't list its databases can't say, and an empty one is made.
    pub(crate) async fn existing(owner: &Owner) -> Result<Option<Copies>, String> {
        let Copies::In(name) = Copies::of(owner)? else {
            return Ok(None);
        };
        let there = idb::names().await.is_none_or(|names| names.contains(&name));
        Ok(there.then_some(Copies::In(name)))
    }

    fn database(&self) -> Option<&str> {
        match self {
            Copies::App => Some(idb::DB),
            Copies::In(name) => Some(name),
            Copies::Nowhere => None,
        }
    }
}

/// Whoever has a database of their own here.
pub(crate) async fn owners() -> Vec<Owner> {
    let names = idb::names().await.unwrap_or_default();
    let place = |name: &str| {
        let (server, account) = name.strip_prefix("drive/")?.split_once('/')?;
        Owner::at(server, account)
    };
    names.iter().filter_map(|name| place(name)).collect()
}

/// The documents with a copy there.
pub(crate) async fn list_docs(copies: &Copies) -> Result<Vec<String>, String> {
    match copies.database() {
        Some(db) => idb::list(db).await,
        None => Ok(Vec::new()),
    }
}

/// This device's copy of `id`, one snapshot (IndexedDB keeps it whole).
/// `None` only when there is no copy: IndexedDB answers after
/// every save asked before.
pub(crate) async fn load_saved(copies: &Copies, id: &str) -> Result<Option<Vec<Vec<u8>>>, String> {
    let Some(db) = copies.database() else {
        return Ok(None);
    };
    Ok(idb::load(db, id).await?.map(|b| vec![b]))
}

/// Write what `change` makes of the copy of `id` (`None`: there is none), in
/// one transaction: no other tab writes it in between.
pub(crate) async fn change_doc(
    copies: &Copies,
    id: &str,
    change: impl FnOnce(Option<Vec<Vec<u8>>>) -> Result<Vec<u8>, String> + 'static,
) -> Result<(), String> {
    let db = copies
        .database()
        .ok_or("this page has no place for its copies")?;
    let (db, id) = (db.to_string(), id.to_string());
    // On the page's own tasks: the transaction ends when nothing is asked of
    // it in the turn it answers, and an app's executor may come later.
    let (tell, told) = futures_channel::oneshot::channel();
    spawn(async move {
        let _ = tell.send(idb::change(&db, &id, |old| change(old.map(|b| vec![b]))).await);
    });
    told.await.map_err(|_| "the copy was not written")?
}

/// Save a snapshot of a document whose copy was not read: merged with what
/// is there, which stays as it is when it still can't be read.
pub(crate) fn merge_doc(copies: &Copies, id: &str, bytes: Vec<u8>, kept: Kept) {
    let (copies, id) = (copies.clone(), id.to_string());
    spawn(async move {
        let name = id.clone();
        kept(
            change_doc(&copies, &id, move |old| {
                crate::kept::merged(&name, old, &bytes)
            })
            .await,
        );
    });
}

/// A copy here is always saved whole.
pub(crate) const APPENDS: bool = false;

pub(crate) fn wants_snapshot(_copies: &Copies, _id: &str) -> bool {
    true
}

/// Told whether a save was written (why not).
pub(crate) type Kept = Box<dyn FnOnce(Result<(), String>)>;

/// Never asked for here ([`APPENDS`]): kept whole instead.
pub(crate) fn append_doc(_copies: &Copies, _id: &str, _bytes: Vec<u8>, kept: Kept) {
    kept(Err("this browser keeps copies whole".into()));
}

/// Save a document's copy soon (IndexedDB keeps the saves in order);
/// `kept` is told whether it was written.
pub(crate) fn save_doc(copies: &Copies, id: &str, bytes: Vec<u8>, kept: Kept) {
    let Some(db) = copies.database().map(str::to_string) else {
        kept(Err("this page has no place for its copies".into()));
        return;
    };
    let id = id.to_string();
    spawn(async move { kept(idb::save(&db, &id, &bytes).await) });
}

/// Call `f` whenever the page is hidden or put away (`visibilitychange` to
/// hidden, `pagehide`): it may not come back.
pub(crate) fn on_hide(f: impl Fn() + 'static) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let document = window.document();
    let f = std::rc::Rc::new(f);
    let hidden = {
        let f = f.clone();
        let document = document.clone();
        Closure::<dyn FnMut()>::new(move || {
            if document
                .as_ref()
                .is_some_and(|d| d.visibility_state() == web_sys::VisibilityState::Hidden)
            {
                f();
            }
        })
    };
    if let Some(d) = &document {
        let _ =
            d.add_event_listener_with_callback("visibilitychange", hidden.as_ref().unchecked_ref());
    }
    // Once per connection, kept for the page's life.
    hidden.forget();
    let pagehide = Closure::<dyn FnMut()>::new(move || f());
    let _ = window.add_event_listener_with_callback("pagehide", pagehide.as_ref().unchecked_ref());
    pagehide.forget();
}

/// Call `f` when the browser says the network went (`false`) or came back
/// (`true`), and with `true` when the page is looked at again: a socket
/// left behind by a network that went, or by a phone that slept, can take
/// minutes to notice by itself.
pub(crate) fn on_network(f: impl Fn(bool) + 'static) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let f = std::rc::Rc::new(f);
    for (event, up) in [("offline", false), ("online", true)] {
        let f = f.clone();
        let said = Closure::<dyn FnMut()>::new(move || f(up));
        let _ = window.add_event_listener_with_callback(event, said.as_ref().unchecked_ref());
        // Once per connection, kept for the page's life.
        said.forget();
    }
    let Some(document) = window.document() else {
        return;
    };
    let looked = {
        let document = document.clone();
        Closure::<dyn FnMut()>::new(move || {
            if document.visibility_state() == web_sys::VisibilityState::Visible {
                f(true);
            }
        })
    };
    let _ = document
        .add_event_listener_with_callback("visibilitychange", looked.as_ref().unchecked_ref());
    looked.forget();
}

/// Copies kept in `localStorage` before IndexedDB: dropped (they were
/// under ids from before orgs, and the node has every one of them).
pub(crate) fn drop_old_copies() {
    let Some(s) = storage() else { return };
    let n = s.length().unwrap_or(0);
    let old: Vec<String> = (0..n)
        .filter_map(|i| s.key(i).ok().flatten())
        .filter(|k| k.starts_with("drive:doc:"))
        .collect();
    for k in old {
        let _ = s.remove_item(&k);
    }
}

/// A socket's handlers, which live as long as it does (dropped, it stops
/// calling them). Kept here rather than in the socket, so that the client
/// stays `Send` (a closure is not).
struct Handlers {
    _onopen: Closure<dyn FnMut()>,
    _onmessage: Closure<dyn FnMut(MessageEvent)>,
    _onclose: Closure<dyn FnMut()>,
}

thread_local! {
    static HANDLERS: RefCell<HashMap<u32, Handlers>> = RefCell::new(HashMap::new());
}

/// The page's WebSocket to the node (its handlers under its generation).
pub(crate) struct Socket {
    ws: WebSocket,
    generation: u32,
}

impl Socket {
    /// Open it, its events going to `drive`.
    pub(crate) fn open(url: &str, drive: Drive, generation: u32) -> Option<Socket> {
        let ws = WebSocket::new(url).ok()?;
        ws.set_binary_type(BinaryType::Arraybuffer);

        let me = drive.clone();
        let onopen = Closure::<dyn FnMut()>::new(move || me.socket_opened(generation));
        ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));

        let me = drive.clone();
        let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
            if let Ok(buf) = e.data().dyn_into::<js_sys::ArrayBuffer>() {
                me.socket_message(generation, &js_sys::Uint8Array::new(&buf).to_vec());
            }
        });
        ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));

        let me = drive;
        let onclose = Closure::<dyn FnMut()>::new(move || me.socket_closed(generation));
        ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));

        let handlers = Handlers {
            _onopen: onopen,
            _onmessage: onmessage,
            _onclose: onclose,
        };
        HANDLERS.with(|h| h.borrow_mut().insert(generation, handlers));
        Some(Socket { ws, generation })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.ws.ready_state() == WebSocket::OPEN
    }

    pub(crate) fn send(&self, bytes: Vec<u8>) -> bool {
        self.ws.send_with_u8_array(&bytes).is_ok()
    }

    pub(crate) fn close(&self) {
        let _ = self.ws.close();
    }
}

impl Drop for Socket {
    /// A socket is dropped when another replaces it (it was closed then):
    /// the browser must not call its handlers once they are gone.
    fn drop(&mut self) {
        self.ws.set_onopen(None);
        self.ws.set_onmessage(None);
        self.ws.set_onclose(None);
        let _ = self.ws.close();
        let gone = HANDLERS.with(|h| h.borrow_mut().remove(&self.generation));
        drop(gone);
    }
}
