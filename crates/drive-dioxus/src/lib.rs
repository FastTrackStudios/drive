//! Drive for Dioxus apps.
//!
//! ```ignore
//! rsx! { DriveProvider { App {} } }
//!
//! fn Board() -> Element {
//!     let doc = use_doc("canvas:board-1");
//!     let shapes = doc.loro().get_map("shapes");   // re-renders on any change
//!     doc.edit(|d| d.get_map("shapes").insert("a", 1).unwrap()); // commit + send
//!     doc.set_presence(&json!({ "cursor": [x, y] }));
//!     for p in doc.others() { /* p.name, p.hue, p.data["cursor"] */ }
//! }
//! ```
//!
//! Every document is live (edits and presence from others arrive as they
//! are made) and local-first (this browser keeps a copy; edits made offline
//! are sent on reconnect).
//!
//! Documents belong to an org: `use_doc("studio:library")` opens
//! `<org>/studio:library` in the org this browser is in (the page's
//! `?org=`, then the last one used here, then the node's default), and
//! `use_docs` lists within it, ids without the org. An id that already
//! names an org (`other/studio:library`) is used as it is.
//!
//! What an app keeps shows in Drive under its own name and opens in the
//! app when it says two things: what its documents are
//! (`DriveProvider { kinds: vec![…], App {} }`), and what each is called
//! (`doc.edit(|d| set_title(d, "Friday's dinner"))`, with
//! `drive_spine::schema::set_title`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;
pub use drive_client::{DocState, Drive, Event, Me, Status, loro, sleep};
pub use drive_proto::{DocInfo, OrgMember, Peer};
pub use drive_spine::kinds::Kind;
use futures_util::StreamExt;
use serde::Serialize;

pub mod auth;
pub mod comments;
pub mod env;
#[cfg(feature = "files")]
pub mod files;
pub mod history;
#[cfg(target_os = "ios")]
mod ios;
mod keyed;
mod kinds;
#[cfg(all(feature = "local", not(target_arch = "wasm32")))]
pub mod local;
pub mod mount;
mod names;
mod nesting;
pub use names::doc_name;
#[cfg(all(feature = "p2p", not(target_arch = "wasm32")))]
pub mod p2p;
#[cfg(all(feature = "p2p", not(target_arch = "wasm32")))]
pub use p2p::{peer_to_peer, peers};
pub mod tags;
pub mod text;
pub mod ui;

/// Another peer in a document.
#[derive(Clone, Debug, PartialEq)]
pub struct Presence {
    pub peer: Peer,
    pub name: String,
    pub hue: u32,
    /// What the app put there (a cursor, a selection, …).
    pub data: serde_json::Value,
}

#[derive(Clone, Copy)]
struct DocSignals {
    rev: Signal<u64>,
    presence: Signal<Vec<Presence>>,
    /// Bumped when whether its changes are on the node changes.
    state: Signal<u64>,
}

/// The app-wide Drive state, in context.
#[derive(Clone)]
pub struct DriveCtx {
    pub drive: Drive,
    /// The org every document opened here belongs to.
    pub org: String,
    /// Who is signed in (their email), when the node has an issuer.
    pub who: String,
    /// Signed in through the issuer (the node asks for it).
    pub signed_in: bool,
    pub status: Signal<Status>,
    pub me: Signal<Me>,
    docs: Rc<RefCell<HashMap<String, DocSignals>>>,
    lists: Rc<RefCell<HashMap<String, Signal<Vec<DocInfo>>>>>,
}

impl DriveCtx {
    fn signals(&self, id: &str) -> DocSignals {
        *self
            .docs
            .borrow_mut()
            .entry(id.to_string())
            .or_insert_with(|| DocSignals {
                rev: Signal::new_in_scope(0, ScopeId::ROOT),
                presence: Signal::new_in_scope(Vec::new(), ScopeId::ROOT),
                state: Signal::new_in_scope(0, ScopeId::ROOT),
            })
    }

    /// A document's full id in this org.
    pub fn qualify(&self, id: &str) -> String {
        drive_proto::qualify(&self.org, id)
    }

    /// Move to another org: every app on this address follows (reloads).
    pub fn set_org(&self, org: &str) {
        env::set(ORG_KEY, org);
        env::reload_without_query();
    }

    /// Sign out of every app on this address.
    pub fn sign_out(&self) {
        auth::sign_out();
        env::reload();
    }

    /// Change your name and colour, in every app on this address.
    pub fn set_me(&self, me: Me) {
        self.drive.set_me(me.clone());
        let mut s = self.me;
        s.set(me);
    }
}

const ORG_KEY: &str = "drive:org";

/// The org named by the page (`?org=`) or last used here.
fn known_org() -> Option<String> {
    let from_url = env::query_param(&env::search(), "org").filter(|v| !v.is_empty());
    if let Some(o) = &from_url {
        env::set(ORG_KEY, o);
    }
    from_url
        .or_else(|| env::get(ORG_KEY))
        .filter(|v| !v.is_empty())
}

/// What the provider is doing before the apps can run.
#[derive(Clone, Debug, PartialEq)]
enum Boot {
    Loading,
    /// The node needs a sign-in: through this issuer.
    SignIn(auth::Issuer),
    Failed(String),
    Ready {
        org: String,
        token: Option<String>,
        who: String,
        issuer: bool,
        /// No node answered and this device had used no org before: the
        /// org was guessed (`home`), and the apps say so.
        guessed: bool,
    },
}

/// Where the provider starts: finish a sign-in coming back from the
/// issuer, refresh the token, ask the node who this is and which orgs they
/// are in, and pick the org.
#[tracing::instrument(name = "drive.app.boot", skip_all, fields(boot.outcome = tracing::field::Empty, boot.offline = tracing::field::Empty, boot.org = tracing::field::Empty, boot.orgs = tracing::field::Empty))]
async fn boot() -> Boot {
    let b = boot_inner().await;
    let span = tracing::Span::current();
    match &b {
        Boot::Ready { org, .. } => {
            span.record("boot.outcome", "ready");
            span.record("boot.org", org.as_str());
        }
        Boot::SignIn(_) => {
            span.record("boot.outcome", "sign-in");
        }
        Boot::Failed(why) => {
            span.record("boot.outcome", "failed");
            tracing::warn!(boot.error = %why, "Drive could not start");
        }
        Boot::Loading => {
            span.record("boot.outcome", "loading");
        }
    }
    b
}

async fn boot_inner() -> Boot {
    auth::anybody();
    // Peer to peer with no node: nothing to ask; this device's copies.
    #[cfg(all(feature = "p2p", not(target_arch = "wasm32")))]
    if p2p::standalone() && !auth::is_callback() {
        return offline(None, false);
    }
    if auth::is_callback() {
        return match auth::finish().await {
            Ok(()) => Boot::Loading, // going back to where the sign-in began
            Err(e) => Boot::Failed(e),
        };
    }
    let token = match auth::refresh(60_000.0).await {
        auth::Refresh::Ready(token) => Some(token),
        auth::Refresh::SignedOut => None,
        // Still signed in, only not renewed: `Connected` goes on trying.
        auth::Refresh::Retry if !cfg!(target_arch = "wasm32") => return offline(None, true),
        auth::Refresh::Retry => {
            return Boot::Failed(
                "The sign-in server could not refresh your session. Try again shortly.".into(),
            );
        }
    };
    let bearer = token.as_ref().map(|t| format!("Bearer {t}"));
    let headers: Vec<(&str, &str)> = bearer
        .iter()
        .map(|b| ("authorization", b.as_str()))
        .collect();
    let Some((_, v)) = auth::fetch("GET", "/orgs", &headers, None).await else {
        let signed_in = token.is_some();
        return offline(token, signed_in);
    };
    let issuer: Option<auth::Issuer> = serde_json::from_value(v["auth"].clone()).ok();
    if v["signed_in"] == serde_json::Value::Bool(false) {
        return match issuer {
            Some(i) => Boot::SignIn(i),
            None => Boot::Failed("the node refused this browser".into()),
        };
    }
    tracing::Span::current().record("boot.orgs", v["orgs"].as_array().map_or(0, Vec::len));
    let orgs: Vec<String> = v["orgs"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|o| o.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let default = v["default"]
        .as_str()
        .map(str::to_string)
        .filter(|s| !s.is_empty());
    // The org asked for (or last used), when this person is in it.
    let org = known_org()
        .filter(|o| orgs.is_empty() || orgs.contains(o))
        .or(default)
        .or_else(|| orgs.first().cloned())
        .unwrap_or_else(|| "home".to_string());
    env::set(ORG_KEY, &org);
    Boot::Ready {
        org,
        token: if issuer.is_some() { token } else { None },
        // Who is signed in; without an issuer the node says "anyone", and
        // the browser's own name is the author instead.
        who: if issuer.is_some() {
            v["who"].as_str().unwrap_or_default().to_string()
        } else {
            String::new()
        },
        issuer: issuer.is_some(),
        guessed: false,
    }
}

/// No node answered. A native app opens anyway, on this device's copies
/// of the org it used last (its first start: `home`), and the client
/// connects when a node appears; edits made meanwhile are sent then.
/// `signed_in`: this device has a sign-in, to keep fresh meanwhile. A
/// page, served by the node, has nothing to fall back on.
#[cfg(not(target_arch = "wasm32"))]
fn offline(token: Option<String>, signed_in: bool) -> Boot {
    tracing::Span::current().record("boot.offline", true);
    let known = known_org();
    let guessed = known.is_none();
    let org = known.unwrap_or_else(|| "home".to_string());
    env::set(ORG_KEY, &org);
    Boot::Ready {
        org,
        token,
        // (Who that is was said by the node last time; it is kept, or
        // what is written here would be the device's and not theirs.)
        who: signed_in.then(remembered_who).unwrap_or_default(),
        issuer: signed_in,
        guessed,
    }
}

#[cfg(target_arch = "wasm32")]
fn offline(_token: Option<String>, _signed_in: bool) -> Boot {
    Boot::Failed("the node did not answer".into())
}

/// Connects to the Drive node this page was served from, and provides it,
/// once the org is known; signs in first when the node asks for it.
///
/// `kinds`: what the app's documents are, so Drive shows them with the
/// right name and icon and opens them in the app. They are registered in
/// the org's spine when the app starts, and nothing is written when they
/// are there already:
///
/// ```ignore
/// let dinner = Kind {
///     id: "meals.dinner".into(),
///     name: "Dinner".into(),
///     app: "meals".into(),
///     doc_prefix: "meals:dinner:".into(),
///     open: "/meals/dinner/{id}".into(),
///     open_native: "meals://open/{org}/{id}".into(),
///     ..Kind::default()
/// };
/// rsx! { DriveProvider { kinds: vec![dinner], App {} } }
/// ```
#[component]
pub fn DriveProvider(#[props(default)] kinds: Vec<Kind>, children: Element) -> Element {
    // The last boot when it still holds, so the apps draw at once; the
    // node's answer follows and replaces it only when it differs.
    let mut state = use_signal(|| remembered().unwrap_or(Boot::Loading));
    let mut booting = use_future(move || async move {
        let b = boot().await;
        match &b {
            Boot::Ready { .. } => remember(&b),
            Boot::SignIn(_) => env::remove(BOOT_KEY),
            _ => {}
        }
        // A node that does not answer now leaves a remembered boot running:
        // the apps show it offline, and catch up when it comes back.
        let keep = matches!(b, Boot::Failed(_) | Boot::Loading)
            && matches!(*state.peek(), Boot::Ready { .. });
        if !keep && *state.peek() != b {
            state.set(b);
        }
    });
    match state() {
        Boot::Ready {
            org,
            token,
            who,
            issuer,
            guessed,
        } => rsx! {
            Connected { key: "{org}", org, token, who, issuer, guessed, kinds, {children} }
        },
        Boot::SignIn(i) => rsx! {
            SignInScreen { issuer: i, on_signed_in: move |()| booting.restart() }
        },
        Boot::Failed(why) => rsx! {
            BootMessage { why }
        },
        Boot::Loading => rsx! {
            div { style: CARD,
                span { style: "color:#a1a1aa;font-size:14px;", "Opening Drive…" }
            }
        },
    }
}

const BOOT_KEY: &str = "drive:boot";

/// Who was signed in at the last boot.
#[cfg(not(target_arch = "wasm32"))]
fn remembered_who() -> String {
    env::get(BOOT_KEY)
        .and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok())
        .and_then(|v| v["who"].as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The last boot that reached the node, when it can stand again without
/// asking: the same org is wanted and, on a node with an issuer, the
/// token boot would send is known without a refresh (boot then gives the
/// same one, so its answer changes nothing).
fn remembered() -> Option<Boot> {
    let v: serde_json::Value = serde_json::from_str(&env::get(BOOT_KEY)?).ok()?;
    let org = v["org"].as_str().filter(|o| !o.is_empty())?.to_string();
    if known_org().is_some_and(|o| o != org) {
        return None;
    }
    let issuer = v["issuer"].as_bool()?;
    let token = if issuer {
        auth::settled_token(60_000.0)?
    } else {
        None
    };
    Some(Boot::Ready {
        org,
        token,
        who: v["who"].as_str().unwrap_or_default().to_string(),
        issuer,
        guessed: false,
    })
}

fn remember(b: &Boot) {
    if let Boot::Ready {
        org, who, issuer, ..
    } = b
    {
        let v = serde_json::json!({ "org": org, "who": who, "issuer": issuer });
        env::set(BOOT_KEY, &v.to_string());
    }
}

const CARD: &str = "min-height:100vh;display:grid;place-items:center;background:#000;color:#f4f4f5;font:15px/1.5 -apple-system,system-ui,sans-serif;padding:24px;";
const PANEL: &str = "max-width:360px;width:100%;display:flex;flex-direction:column;gap:12px;padding:28px;background:#141417;border:1px solid #2b2b31;border-radius:18px;text-align:center;";
const BUTTON: &str = "height:44px;border-radius:12px;border:0;background:#f4f4f5;color:#000;font-weight:650;font-size:15px;cursor:pointer;";

/// Asks to sign in. A page goes to the issuer and comes back reloaded; a
/// native app waits here for the browser (`auth::sign_in`), then
/// `on_signed_in` boots again with the tokens it kept.
#[component]
fn SignInScreen(issuer: auth::Issuer, on_signed_in: EventHandler<()>) -> Element {
    let host = issuer
        .issuer
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .to_string();
    let mut waiting = use_signal(|| false);
    let mut failed = use_signal(|| None::<String>);
    let start = move |_| {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (&mut waiting, &mut failed, &on_signed_in);
            auth::begin(&issuer);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if waiting() {
                return;
            }
            let issuer = issuer.clone();
            waiting.set(true);
            failed.set(None);
            spawn(async move {
                let result = auth::sign_in(&issuer).await;
                waiting.set(false);
                match result {
                    Ok(()) => on_signed_in.call(()),
                    Err(why) => failed.set(Some(why)),
                }
            });
        }
    };
    rsx! {
        div { style: CARD,
            div { style: PANEL,
                b { style: "font-size:22px;letter-spacing:-0.02em;", "Sign in" }
                span { style: "color:#a1a1aa;font-size:14px;",
                    "Use your account at {host}."
                }
                if waiting() {
                    span { style: "color:#a1a1aa;font-size:14px;",
                        "Finish signing in in your browser, then come back here."
                    }
                }
                if let Some(why) = failed() {
                    span { style: "color:#f87171;font-size:14px;", "{why}" }
                }
                button { style: BUTTON, disabled: waiting(), onclick: start,
                    if waiting() { "Waiting for the browser…" } else { "Continue" }
                }
            }
        }
    }
}

/// The node's sync socket for an app under a mount (`None`: the page's
/// own host, at the root; natively, the node the client is configured for).
fn sync_url() -> Option<String> {
    env::sync_url()
}

#[component]
fn BootMessage(why: String) -> Element {
    rsx! {
        div { style: CARD,
            div { style: PANEL,
                b { style: "font-size:18px;", "Could not open Drive" }
                span { style: "color:#a1a1aa;font-size:14px;", "{why}" }
                button {
                    style: BUTTON,
                    onclick: move |_| {
                        env::go(&mount::page("/"));
                    },
                    "Try again"
                }
            }
        }
    }
}

/// This app's connection: its own peer when it syncs peer to peer, else
/// the node.
fn connect(token: Option<String>) -> (Drive, drive_client::EventStream) {
    #[cfg(all(feature = "p2p", not(target_arch = "wasm32")))]
    if let Some(c) = p2p::connect(token.clone()) {
        return c;
    }
    Drive::connect_with(sync_url(), token)
}

#[component]
fn Connected(
    org: String,
    token: Option<String>,
    who: String,
    issuer: bool,
    guessed: bool,
    kinds: Vec<Kind>,
    children: Element,
) -> Element {
    let ctx = use_context_provider(|| {
        let (drive, rx) = connect(token.clone());
        let ctx = DriveCtx {
            status: Signal::new(drive.status()),
            me: Signal::new(drive.me()),
            drive,
            org: org.clone(),
            who: who.clone(),
            signed_in: issuer,
            docs: Rc::new(RefCell::new(HashMap::new())),
            lists: Rc::new(RefCell::new(HashMap::new())),
        };
        // Every change made here is by the signed-in person (or this
        // browser's name).
        let author = if who.is_empty() {
            ctx.me.peek().name.clone()
        } else {
            who.clone()
        };
        ctx.drive.set_author(&author);
        pump(ctx.clone(), rx);
        ctx
    });
    // Keep the token fresh: a new one reconnects with it; a refused
    // refresh (signed out at the issuer) asks for a sign-in again.
    // Without a sign-in of its own (a native app the node lets in), there
    // is nothing to refresh: a refresh would fail and restart the app. One
    // the issuer did not answer for at the start has no good token yet.
    let has_token = token.is_some();
    use_hook(|| auth::begin_as(token.as_deref()));
    let mut gone = use_signal(|| None::<Gone>);
    use_future(move || {
        let ctx = ctx.clone();
        async move {
            if !ctx.signed_in || !(has_token || auth::is_renewable()) {
                return;
            }
            loop {
                // Often enough that a computer that slept is signed in again
                // before anybody has looked for a file.
                drive_client::sleep(15_000).await;
                match auth::refresh(5.0 * 60_000.0).await {
                    auth::Refresh::Ready(t) => {
                        ctx.drive.set_token(Some(t));
                        if gone.peek().is_some() {
                            gone.set(None);
                        }
                    }
                    // Starting over asks for the sign-in, and forgets what
                    // is on its way: then it is asked for here.
                    auth::Refresh::SignedOut if env::is_unfinished() => {
                        let now = Gone::now();
                        if *gone.peek() != now {
                            gone.set(now);
                        }
                    }
                    auth::Refresh::SignedOut => start_over(),
                    auth::Refresh::Retry => {}
                }
            }
        }
    });
    rsx! {
        {children}
        if !kinds.is_empty() {
            kinds::AppKinds { kinds: kinds.clone() }
        }
        if guessed {
            FirstRun { org: org.clone() }
        }
        if let Some(why) = gone() {
            SignedOut { why, on_signed_in: move |()| gone.set(Gone::now()) }
        }
    }
}

const NOTICE: &str = "position:fixed;left:50%;bottom:calc(16px + env(safe-area-inset-bottom,0px));transform:translateX(-50%);z-index:1000;max-width:min(520px,calc(100vw - 32px));display:flex;align-items:center;gap:12px;padding:10px 14px;background:#141417;border:1px solid #2b2b31;border-radius:12px;color:#f4f4f5;font:14px/1.4 -apple-system,system-ui,sans-serif;";

/// Why this app has no sign-in any more.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gone {
    SignedOut,
    /// Somebody else signed in where this app keeps it.
    Another,
}

impl Gone {
    fn now() -> Option<Self> {
        if auth::is_another() {
            return Some(Gone::Another);
        }
        auth::token().is_none().then_some(Gone::SignedOut)
    }
}

/// Open the app anew, with whoever is signed in now.
fn start_over() {
    // (A page is gone in a moment, and sends nothing as anybody else until
    // then. A phone's app goes on in the same process.)
    if !cfg!(target_arch = "wasm32") {
        auth::anybody();
    }
    env::reload();
}

/// Signed out while something is not saved or sent yet: signing in goes on
/// from here, with all of it still there. A page does it in another tab,
/// which leaves the sign-in where this one finds it.
#[component]
fn SignedOut(why: Gone, on_signed_in: EventHandler<()>) -> Element {
    let mut waiting = use_signal(|| false);
    let mut failed = use_signal(|| None::<String>);
    let start = move |_| {
        if why == Gone::Another {
            start_over();
            return;
        }
        if cfg!(target_arch = "wasm32") {
            env::open_beside(&mount::page("/"));
            return;
        }
        waiting.set(true);
        spawn(async move {
            let result = auth::sign_in_again().await;
            waiting.set(false);
            match result {
                Ok(()) => on_signed_in.call(()),
                Err(why) => failed.set(Some(why)),
            }
        });
    };
    rsx! {
        div { role: "status", style: NOTICE,
            if let Some(why) = failed() {
                span { "{why}" }
            } else {
                span {
                    if why == Gone::Another { "Somebody else signed in" } else { "You're signed out" }
                }
            }
            button {
                style: "flex:none;height:44px;padding:0 14px;border-radius:10px;border:0;background:#f4f4f5;color:#000;font-weight:600;cursor:pointer;",
                disabled: waiting(),
                onclick: start,
                if waiting() {
                    "Waiting for the browser…"
                } else if why == Gone::Another {
                    "Start over"
                } else {
                    "Sign in again"
                }
            }
        }
    }
}

/// On a first start with no node: which org this device opened, until
/// it is put away.
#[component]
fn FirstRun(org: String) -> Element {
    let mut shown = use_signal(|| true);
    if !shown() {
        return rsx! {};
    }
    rsx! {
        div {
            role: "status",
            style: "position:fixed;left:50%;bottom:16px;transform:translateX(-50%);z-index:1000;max-width:min(520px,calc(100vw - 32px));display:flex;align-items:center;gap:12px;padding:10px 14px;background:#141417;border:1px solid #2b2b31;border-radius:12px;color:#f4f4f5;font:14px/1.4 -apple-system,system-ui,sans-serif;",
            span {
                "No Drive node answered, so this opened the org "
                b { "{org}" }
                " on this device. Edits are kept here and sent to it once a node connects."
            }
            button {
                style: "flex:none;height:28px;padding:0 10px;border-radius:8px;border:0;background:#f4f4f5;color:#000;font-weight:600;cursor:pointer;",
                onclick: move |_| shown.set(false),
                "OK"
            }
        }
    }
}

/// Turn the client's events into signals.
fn pump(ctx: DriveCtx, mut rx: drive_client::EventStream) {
    spawn(async move {
        while let Some(e) = rx.next().await {
            match e {
                Event::Status(s) => {
                    let mut st = ctx.status;
                    st.set(s);
                }
                Event::Changed(id) => {
                    let mut rev = ctx.signals(&id).rev;
                    rev += 1;
                }
                Event::State { doc, .. } => {
                    let mut state = ctx.signals(&doc).state;
                    state += 1;
                }
                Event::Presence {
                    doc,
                    peer,
                    name,
                    json,
                } => {
                    let mut p = ctx.signals(&doc).presence;
                    let mut list = p.write();
                    list.retain(|x| x.peer != peer);
                    if let Some(j) = json
                        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&j)
                    {
                        let hue = v.get("hue").and_then(|h| h.as_u64()).unwrap_or(0) as u32;
                        let data = v.get("data").cloned().unwrap_or(serde_json::Value::Null);
                        list.push(Presence {
                            peer,
                            name,
                            hue,
                            data,
                        });
                        list.sort_by_key(|x| x.peer);
                    }
                }
                Event::Docs { prefix, docs } => {
                    let sig = ctx.lists.borrow().get(&prefix).copied();
                    if let Some(mut s) = sig {
                        // Ids within this org, as the app named them (a
                        // list of every org keeps them whole).
                        let everywhere = prefix.starts_with("*/");
                        let docs = docs
                            .into_iter()
                            .map(|mut d| {
                                if !everywhere {
                                    d.id = drive_proto::unqualify(&ctx.org, &d.id).to_string();
                                }
                                d
                            })
                            .collect();
                        s.set(docs);
                    }
                }
            }
        }
    });
}

pub fn use_drive() -> DriveCtx {
    use_context::<DriveCtx>()
}

/// A live document.
#[derive(Clone)]
pub struct Doc {
    wait_for_registry: bool,
    pub id: String,
    drive: Drive,
    doc: drive_client::loro::LoroDoc,
    rev: Signal<u64>,
    presence: Signal<Vec<Presence>>,
    state: Signal<u64>,
    me: Signal<Me>,
}

impl PartialEq for Doc {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.rev == other.rev && self.drive == other.drive
    }
}

impl Doc {
    /// The Loro document; reading it subscribes the component to changes.
    pub fn loro(&self) -> drive_client::loro::LoroDoc {
        let _ = (self.rev)();
        self.peek()
    }

    /// The Loro document without subscribing (for event handlers).
    pub fn peek(&self) -> drive_client::loro::LoroDoc {
        // Another account may have been a member on this browser.
        // Wait for the node before displaying any other org's registry.
        if self.wait_for_registry && !self.drive.is_synced(&self.id) {
            drive_client::loro::LoroDoc::new()
        } else if self.id.ends_with("/drive:space") {
            self.drive.open(&self.id)
        } else {
            self.doc.clone()
        }
    }

    /// Edit, then commit and send. Editing another document inside `f`
    /// (its own `edit`) is fine: each commits and sends its own changes.
    /// Editing this same document inside `f` joins this edit: it commits
    /// once, when the outermost `edit` returns.
    pub fn edit<R>(&self, f: impl FnOnce(&drive_client::loro::LoroDoc) -> R) -> R {
        let (r, outermost) = nesting::edit(&self.id, || f(&self.peek()));
        if outermost {
            self.drive.commit(&self.id);
        }
        r
    }

    /// Commit edits made directly on [`Doc::peek`] (or by an undo manager).
    pub fn commit(&self) {
        self.drive.commit(&self.id);
    }

    /// Where you are: any serialisable value, sent live, never stored.
    pub fn set_presence<T: Serialize>(&self, data: &T) {
        let me = self.me.peek().clone();
        let json = serde_json::json!({ "hue": me.hue, "data": data });
        self.drive.set_presence(&self.id, json.to_string());
    }

    /// Everyone else here, live.
    pub fn others(&self) -> Vec<Presence> {
        let me = self.drive.peer();
        (self.presence)()
            .into_iter()
            .filter(|p| Some(p.peer) != me)
            .collect()
    }

    /// Whether the node has answered (an empty document is really empty).
    /// Whether the edits made here are on the node is [`Doc::state`].
    pub fn synced(&self) -> bool {
        let _ = (self.rev)();
        self.drive.is_synced(&self.id)
    }

    /// Whether the edits made here are on the node
    /// ([`DocState::Saved`]), not yet ([`DocState::Pending`]: offline, or
    /// on their way), refused, with the node's reason, or not kept in this
    /// device's copy ([`DocState::NotKept`]). Live; [`ui::DocStatus`]
    /// shows it.
    pub fn state(&self) -> DocState {
        let _ = (self.state)();
        self.drive.state(&self.id)
    }

    /// Whether this device's own copy has loaded (found or not): offline,
    /// an empty document is really empty only once this is true. Live, as
    /// [`Doc::synced`].
    pub fn restored(&self) -> bool {
        let _ = (self.rev)();
        self.drive.is_restored(&self.id)
    }

    /// Merge exported Loro bytes made elsewhere (a template) and send them.
    pub fn import(&self, bytes: &[u8]) {
        self.drive.import_local(&self.id, bytes);
    }

    /// A number that changes whenever the document does.
    pub fn rev(&self) -> u64 {
        (self.rev)()
    }

    /// Keep the document open for work that goes on after the component
    /// that started it (an upload): for as long as this is kept.
    pub fn keep_open(&self) -> KeptOpen {
        self.drive.hold(&self.id);
        KeptOpen {
            _held: Held {
                drive: self.drive.clone(),
                id: self.id.clone(),
            },
        }
    }
}

/// A document kept open without a component ([`Doc::keep_open`]).
pub struct KeptOpen {
    _held: Held,
}

/// Open a document for this component, and keep it open while the
/// component shows it. When `id` changes between renders the component
/// gets the new document; edits never go on into the one it was first
/// given. Once no component shows a document it closes, a while later
/// (drive#62).
pub fn use_doc(id: impl Into<String>) -> Doc {
    let ctx = use_drive();
    let id: String = ctx.qualify(&id.into());
    let slot = use_hook(|| Rc::new(keyed::Keyed::default()));
    slot.get(&id, || {
        let doc = open_doc(&ctx, &id);
        ctx.drive.hold(&id);
        let held = Rc::new(Held {
            drive: ctx.drive.clone(),
            id: id.clone(),
        });
        (doc, held)
    })
    .0
}

/// A component's hold on a document: let go when the component goes or
/// moves on to another document (the slot keeping it is dropped or
/// replaced).
struct Held {
    drive: Drive,
    id: String,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.drive.let_go(&self.id);
    }
}

fn open_doc(ctx: &DriveCtx, id: &str) -> Doc {
    let doc = ctx.drive.open(id);
    let s = ctx.signals(id);
    let d = Doc {
        wait_for_registry: id.ends_with("/drive:space") && id != format!("{}/drive:space", ctx.org),
        id: id.to_string(),
        drive: ctx.drive.clone(),
        doc,
        rev: s.rev,
        presence: s.presence,
        state: s.state,
        me: ctx.me,
    };
    // Being here is presence too: others see you as soon as you open it.
    let me = d.me.peek().clone();
    d.drive.announce(
        &d.id,
        serde_json::json!({ "hue": me.hue, "data": null }).to_string(),
    );
    d
}

/// The documents the node holds under a prefix, kept up to date as they
/// are made, change and go: the node pushes each change (drive#159). Each
/// says what it is called ([`DocInfo::title`]) once the node has read it;
/// [`doc_name`] is what to show, title or not.
pub fn use_docs(prefix: impl Into<String>) -> Signal<Vec<DocInfo>> {
    let ctx = use_drive();
    let prefix: String = ctx.qualify(&prefix.into());
    list_docs(ctx, prefix)
}

/// The documents under a prefix in every org the node keeps, with full ids
/// (`fasttrackaudio/studio:song:x`), for "All orgs" views. `use_doc`
/// opens any of them as it is.
pub fn use_docs_everywhere(prefix: impl Into<String>) -> Signal<Vec<DocInfo>> {
    let ctx = use_drive();
    list_docs(ctx, format!("*/{}", prefix.into()))
}

fn list_docs(ctx: DriveCtx, prefix: String) -> Signal<Vec<DocInfo>> {
    // The prefix may change between renders: the list follows it, and the
    // last one's listing is let go (when the component goes, too).
    let slot = use_hook(|| Rc::new(keyed::Keyed::default()));
    let (sig, _followed) = slot.get(&prefix, || {
        let sig = *ctx
            .lists
            .borrow_mut()
            .entry(prefix.clone())
            .or_insert_with(|| Signal::new_in_scope(Vec::new(), ScopeId::ROOT));
        (sig, Rc::new(Followed::new(&ctx.drive, &prefix)))
    });
    sig
}

/// A live listing a component follows, let go when it is dropped.
struct Followed {
    drive: Drive,
    prefix: String,
}

impl Followed {
    fn new(drive: &Drive, prefix: &str) -> Followed {
        drive.subscribe_list(prefix);
        Followed {
            drive: drive.clone(),
            prefix: prefix.to_string(),
        }
    }
}

impl Drop for Followed {
    fn drop(&mut self) {
        self.drive.unsubscribe_list(&self.prefix);
    }
}

/// Who is in an org (empty: the org this browser is in), as the issuer
/// knows them: account, email, name, picture and role, through the node's
/// `/orgs/{org}/members` (signed-in members of that org only). A node
/// without an issuer lists nobody. Asked again when `org` changes; the
/// node keeps the issuer's answer a minute.
pub fn use_members(org: impl Into<String>) -> Resource<Result<Vec<OrgMember>, String>> {
    let ctx = use_drive();
    let org = org.into();
    let org = if org.is_empty() { ctx.org.clone() } else { org };
    use_resource(use_reactive!(|org| async move { members(&org).await }))
}

/// [`use_members`] outside a component.
pub async fn members(org: &str) -> Result<Vec<OrgMember>, String> {
    let bearer = auth::fresh_token(60_000.0)
        .await
        .map(|t| format!("Bearer {t}"));
    let headers: Vec<(&str, &str)> = bearer
        .iter()
        .map(|b| ("authorization", b.as_str()))
        .collect();
    let org_path = env::encode_component(org);
    let url = format!("/orgs/{org_path}/members");
    match auth::fetch("GET", &url, &headers, None).await {
        Some((200, v)) => serde_json::from_value(v["members"].clone()).map_err(|e| e.to_string()),
        Some((401, _)) => Err("sign in to see who is in this org".into()),
        Some((403, _)) => Err("only this org's members see who is in it".into()),
        Some((s, _)) => Err(format!("the node answered {s}")),
        None => Err("the node did not answer".into()),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod boot_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod signed_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod kinds_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod listing_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod nested_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod status_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tags_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod titles_tests;
