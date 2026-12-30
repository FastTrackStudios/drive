//! Sending: a link to a file, a folder or a project, made in one sheet
//! ("Share…", then "Copy link", everything filled in already). The same
//! sheet changes a link and sends a later version on it. The links
//! themselves, and what came of them, are `crate::links`.

use app_shell::gestures::Detent;
use app_shell::ui::{Icon, IconView, MenuItem, Sheet, icons, use_shell};
use dioxus::prelude::*;
use drive_dioxus::{Doc, use_doc, use_drive};
use drive_files::links::{Link, Scope, Spot};
use drive_files::projects::TREE;
use drive_files::{adopt, files_doc, space, space_doc, tree};
use drive_spine::recur;
use loro::LoroDoc;

use serde_json::{Value, json};

use crate::browser::{Item, Src, enc, human, s};
use crate::links::Clock;
use crate::nav::use_nav;

const SEND: Icon = Icon(&["M12 15V2m-5 5 5-5 5 5", "M6 10H4v11h16V10h-2"]);

// ── what is sent ────────────────────────────────────────────────────────

/// A file, folder or project about to be sent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Offer {
    /// The org it is in.
    pub space: String,
    pub scope: Scope,
    pub project: String,
    pub at: Spot,
    /// What the recipient sees it called, until the sender changes it.
    pub title: String,
}

impl Offer {
    /// A file or folder of a location, or (`TREE`) of the Drive tree.
    fn place(space: &str, at: Spot, title: String) -> Offer {
        Offer {
            space: space.to_string(),
            scope: if at.in_tree() {
                Scope::Tree
            } else {
                Scope::Path
            },
            project: String::new(),
            at,
            title,
        }
    }

    /// The folder on show, called `name`.
    pub fn folder(space: &str, location: &str, path: &str, name: &str) -> Offer {
        let at = Spot {
            location: location.to_string(),
            path: path.trim_matches('/').to_string(),
        };
        Offer::place(space, at, name.to_string())
    }

    pub fn project(space: &str, id: &str, name: &str) -> Offer {
        Offer {
            space: space.to_string(),
            scope: Scope::Project,
            project: id.to_string(),
            at: Spot::default(),
            title: name.to_string(),
        }
    }
}

/// A file's name without its extension.
fn stem(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => name,
    }
}

/// Where an item is, as a link names it; `None`: it is nowhere a link can
/// reach (an app's document, a file nothing indexes).
fn spot_of(item: &Item, files: &LoroDoc, reg: &LoroDoc) -> Option<Spot> {
    match &item.src {
        Src::Tree { id, .. } => {
            let id = tree::parse_id(id).filter(|id| !tree::in_trash(files, *id))?;
            let path = tree::path_of(files, id);
            (!path.is_empty()).then(|| Spot::tree(path))
        }
        Src::Index { location, path, .. } => Some(Spot {
            location: location.clone(),
            path: path.clone(),
        }),
        Src::Logical { path } => adopted(&adopt::adoptions(reg), path),
        Src::Browse { device, root, path } => indexed(&space::locations(reg), device, root, path),
        Src::Doc { .. } => None,
    }
}

/// The location folder an adopted folder of the Drive tree is.
fn adopted(all: &[adopt::Adoption], path: &str) -> Option<Spot> {
    let place = adopt::place(all, path);
    let path = place.location_path()?;
    match place {
        adopt::Place::Inside { adoption, .. } => Some(Spot {
            location: adoption.location.clone(),
            path,
        }),
        _ => None,
    }
}

/// The place in a location of a file or folder on a computer's disk, when
/// one is indexed there (the innermost).
fn indexed(locations: &[space::Location], device: &str, root: &str, path: &str) -> Option<Spot> {
    let whole = format!("{}/{path}", root.trim_end_matches('/'));
    let whole = whole.trim_end_matches('/');
    locations
        .iter()
        .filter(|l| l.device == device && l.storage.is_empty() && !l.index.is_empty())
        .filter_map(|l| {
            let base = l.path.trim_end_matches('/');
            let inside = whole.strip_prefix(base)?;
            (inside.is_empty() || inside.starts_with('/')).then(|| {
                let spot = Spot {
                    location: l.id.clone(),
                    path: inside.trim_start_matches('/').to_string(),
                };
                (base.len(), spot)
            })
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, spot)| spot)
}

// ── opening the sheet ───────────────────────────────────────────────────

/// What the sheet is asked to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    /// Make a link.
    New(Offer),
    /// Change what one says and allows.
    Change { space: String, link: Link },
    /// Send a later version on one.
    Version { space: String, link: Link },
}

/// Sending, for the whole window: what the sheet is open for, and what was
/// last done with a link.
#[derive(Clone, Copy, PartialEq)]
pub struct Sending {
    ask: Signal<Option<Ask>>,
    creating: Signal<bool>,
    /// The address last copied: its button says so.
    pub copied: Signal<Option<String>>,
    /// The link that Links opens at.
    pub shown: Signal<Option<String>>,
}

impl Sending {
    pub fn open(self, ask: Ask) {
        let mut to = self.ask;
        to.set(Some(ask));
    }

    fn close(self) {
        if *self.creating.peek() {
            return;
        }
        let mut to = self.ask;
        to.set(None);
    }
}

pub fn use_sending_provider() -> Sending {
    use_context_provider(|| Sending {
        ask: Signal::new(None),
        creating: Signal::new(false),
        copied: Signal::new(None),
        shown: Signal::new(None),
    })
}

pub fn use_sending() -> Sending {
    use_context::<Sending>()
}

/// Sends what is picked in an org's browser.
#[derive(Clone)]
pub struct Sender {
    sending: Sending,
    space: String,
    /// Looking at another org's project: nothing there is this org's to
    /// send.
    visiting: bool,
    files: Doc,
    reg: Doc,
}

pub fn use_sender(space: &str) -> Sender {
    Sender {
        sending: use_sending(),
        space: space.to_string(),
        visiting: (use_nav().within)().is_some(),
        files: use_doc(files_doc(space)),
        reg: use_doc(space_doc(space)),
    }
}

impl Sender {
    /// Where an item is, as a link names it.
    pub fn spot(&self, item: &Item) -> Option<Spot> {
        if self.visiting {
            return None;
        }
        spot_of(item, &self.files.loro(), &self.reg.loro())
    }

    fn offer(&self, item: &Item) -> Option<Offer> {
        let title = if item.dir {
            item.name.clone()
        } else {
            stem(&item.name).to_string()
        };
        Some(Offer::place(&self.space, self.spot(item)?, title))
    }

    /// "Share…" in an item's menu.
    pub fn menu_row(&self, item: &Item) -> Option<MenuItem> {
        Some(self.offer_row(self.offer(item)?))
    }

    pub fn offer_row(&self, offer: Offer) -> MenuItem {
        let sending = self.sending;
        let open = Callback::new(move |()| sending.open(Ask::New(offer.clone())));
        MenuItem::call("Share…", open).icon(SEND)
    }
}

/// "Share…" for an item; nothing for one no link can reach. `quiet`: beside
/// a page's own first action.
#[component]
pub fn SendButton(space: String, item: Item, #[props(default)] quiet: bool) -> Element {
    let sender = use_sender(&space);
    match sender.offer(&item) {
        Some(offer) => rsx! {
            SendOffer { offer, quiet }
        },
        None => rsx! {},
    }
}

/// "Share…" for a folder on show, or a project.
#[component]
pub fn SendOffer(offer: Offer, #[props(default)] quiet: bool) -> Element {
    let sending = use_sending();
    rsx! {
        button {
            class: if quiet { "primary ghost sendbtn" } else { "primary sendbtn" },
            onclick: move |_| sending.open(Ask::New(offer.clone())),
            "Share…"
        }
    }
}

/// Copies an address, and says so until another one is copied.
#[component]
pub fn CopyLink(
    url: String,
    #[props(default = "Copy link".to_string())] label: String,
    #[props(default)] strong: bool,
) -> Element {
    let mut copied = use_sending().copied;
    let mut refused = use_signal(|| false);
    let said = if copied().as_deref() == Some(url.as_str()) {
        "Copied".to_string()
    } else if refused() {
        "Not copied".to_string()
    } else {
        label
    };
    rsx! {
        button {
            class: if strong { "primary" } else { "primary ghost" },
            "aria-live": "polite",
            onclick: move |_| {
                let ok = crate::host::copy_text(&url);
                refused.set(!ok);
                if ok {
                    copied.set(Some(url.clone()));
                }
            },
            "{said}"
        }
    }
}

// ── what a link says and allows ─────────────────────────────────────────

/// How long a link works.
#[derive(Clone, Debug, Default, PartialEq)]

enum Until {
    #[default]
    Never,
    Week,
    Month,
    /// Through this day (`2027-01-12`).
    Day(String),
}

impl Until {
    /// When it stops working: the end of the day; 0: never.
    fn expires(&self, clock: Clock) -> i64 {
        let today = clock.day(clock.now);
        match self {
            Until::Never => 0,
            Until::Week => clock.day_end(today + 7),
            Until::Month => clock.day_end(today + 30),
            Until::Day(iso) => recur::days(iso).map_or(0, |day| clock.day_end(day)),
        }
    }

    /// Why it cannot be taken, if it cannot.
    fn problem(&self, clock: Clock) -> Option<&'static str> {
        let Until::Day(iso) = self else {
            return None;
        };
        match recur::days(iso) {
            None => Some("Pick a date."),
            Some(day) if day < clock.day(clock.now) => Some("That date has passed."),
            Some(_) => None,
        }
    }
}

/// A link's words and rules, as the sheet has them.
#[derive(Clone, Debug, PartialEq)]
struct Draft {
    title: String,
    to: String,
    note: String,
    /// Only a project's audio.
    audio: bool,
    download: bool,
    comments: bool,
    approve: bool,
    keep: bool,
    until: Until,
    /// `None`: as it is; empty: none.
    password: Option<String>,
    /// How many downloads it is good for; 0: any number.
    limit: i64,
}

impl Draft {
    fn new(title: &str) -> Draft {
        Draft {
            title: title.to_string(),
            to: String::new(),
            note: String::new(),
            audio: false,
            download: true,
            comments: false,
            approve: false,
            keep: false,
            until: Until::Month,
            password: None,
            limit: 0,
        }
    }

    /// A link as it is, to change.
    fn of(l: &Link, clock: Clock) -> Draft {
        Draft {
            title: l.title.clone(),
            to: l.to.clone(),
            note: l.note.clone(),
            audio: !l.kinds.is_empty(),
            download: l.download,
            comments: l.comments,
            approve: l.approve,
            keep: l.keep,
            until: if l.expires > 0 {
                Until::Day(recur::iso(clock.day(l.expires)))
            } else {
                Until::Never
            },
            password: None,
            limit: l.limit,
        }
    }

    /// The limit that holds: without downloads there is none.
    fn limit(&self) -> i64 {
        if self.download { self.limit } else { 0 }
    }
}

/// What the node is asked to make.
fn wanted(offer: &Offer, d: &Draft, by: &str, clock: Clock) -> Value {
    let kinds: &[&str] = if d.audio { &["audio"] } else { &[] };
    let mut v = json!({
        "scope": offer.scope.as_str(),
        "title": d.title.trim(),
        "to": d.to.trim(),
        "note": d.note.trim(),
        "kinds": kinds,
        "download": d.download,
        "comments": d.comments,
        "approve": d.approve,
        "expires": d.until.expires(clock),
        "password": d.password.as_deref().unwrap_or(""),
        "limit": d.limit(),
        "by": by,
    });
    if offer.scope == Scope::Project {
        v["project"] = json!(offer.project);
        if d.keep {
            v["keep"] = json!(true);
        }
    } else {
        v["location"] = json!(offer.at.location);
        v["path"] = json!(offer.at.path);
    }
    v
}

/// What is different now, for the node to change; nothing: `{}`.
fn changes(before: &Draft, now: &Draft, clock: Clock) -> Value {
    let mut v = serde_json::Map::new();
    let mut put = |key: &str, changed: bool, value: Value| {
        if changed {
            v.insert(key.to_string(), value);
        }
    };
    put("title", now.title != before.title, json!(now.title.trim()));
    put("to", now.to != before.to, json!(now.to.trim()));
    put("note", now.note != before.note, json!(now.note.trim()));
    put(
        "download",
        now.download != before.download,
        json!(now.download),
    );
    put(
        "comments",
        now.comments != before.comments,
        json!(now.comments),
    );
    put("keep", now.keep != before.keep, json!(now.keep));
    put("approve", now.approve != before.approve, json!(now.approve));
    let expires = now.until.expires(clock);
    put("expires", now.until != before.until, json!(expires));
    put("password", now.password.is_some(), json!(now.password));
    put("limit", now.limit() != before.limit(), json!(now.limit()));
    Value::Object(v)
}

/// The delivery rules in a line: `Never expires · no password · any number
/// of downloads`.
fn delivery(d: &Draft, locked: bool, clock: Clock) -> String {
    let until = match d.until.expires(clock) {
        0 => "Never expires".to_string(),
        at => format!("Until {}", clock.date(at)),
    };
    let has_password = d.password.as_ref().map_or(locked, |p| !p.is_empty());
    let password = if has_password {
        "password"
    } else {
        "no password"
    };
    let downloads = match d.limit() {
        0 => "any number of downloads".to_string(),
        1 => "1 download".to_string(),
        n => format!("{n} downloads"),
    };
    if d.download {
        format!("{until} · {password} · {downloads}")
    } else {
        format!("{until} · {password}")
    }
}

// ── asking the node ─────────────────────────────────────────────────────

/// What the node answered, or why not, in its own words.
pub fn answer(got: Option<(u16, Vec<u8>)>) -> Result<Value, String> {
    let Some((status, bytes)) = got else {
        return Err("No connection to Drive.".into());
    };
    let said: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if (200..300).contains(&status) {
        return Ok(said);
    }
    let text = crate::host::text(&bytes);
    let plain = said.is_null() && text.len() < 200 && !text.contains('<');
    Err([s(&said, "error"), s(&said, "why")]
        .into_iter()
        .chain(plain.then(|| text.trim().to_string()))
        .find(|why| !why.is_empty())
        .unwrap_or_else(|| format!("The node refused ({status}).")))
}

async fn post(url: &str, body: &Value) -> Result<Value, String> {
    let body = body.to_string().into_bytes();
    answer(crate::host::request("POST", url, Some("application/json"), Some(body)).await)
}

/// A link just made.
#[derive(Clone, Debug, PartialEq)]
struct Made {
    url: String,
    /// Whether its address opens on other computers.
    elsewhere: bool,
}

fn made_of(answer: &Value) -> Result<Made, String> {
    match s(answer, "url") {
        url if url.is_empty() => Err("The node gave no address.".into()),
        url => Ok(Made {
            url,
            elsewhere: answer["elsewhere"].as_bool() == Some(true),
        }),
    }
}

// ── the sheet ───────────────────────────────────────────────────────────

/// The sheet, wherever "Share…" is pressed: a dialog on a wide window, a
/// bottom sheet on a phone. Drawn once, inside the shell.
#[component]
pub fn SendHost() -> Element {
    let sending = use_sending();
    let ask = (sending.ask)();
    let title = match &ask {
        Some(Ask::Change { .. }) => "Change link",
        Some(Ask::Version { .. }) => "New version",
        _ => "Share",
    };
    let render = Callback::new(move |()| rsx! { SendSheet {} });
    rsx! {
        Sheet {
            open: ask.is_some(),
            title,
            detent: Detent::Fit,
            detents: vec![Detent::Fit],
            render,
            on_close: move |()| sending.close(),
        }
    }
}

#[component]
fn SendSheet() -> Element {
    let sending = use_sending();
    let ask = (sending.ask)();
    match ask {
        Some(Ask::New(offer)) => rsx! {
            NewLink { offer }
        },
        Some(Ask::Change { space, link }) => rsx! {
            ChangeLink { space, link }
        },
        Some(Ask::Version { space, link }) => rsx! {
            NewVersion { space, link }
        },
        None => rsx! {},
    }
}

/// A new link: its words and rules, then its address.
#[component]
fn NewLink(offer: Offer) -> Element {
    let me = use_drive().me;
    let mut draft = use_signal(|| Draft::new(&offer.title));
    let mut made = use_signal(|| None::<Made>);
    let mut busy = use_sending().creating;
    let mut failed = use_signal(String::new);
    let project = offer.scope == Scope::Project;
    let file = if project || offer.at.path.is_empty() {
        offer.title.clone()
    } else {
        offer.at.name().to_string()
    };
    let existing = crate::links::use_existing(&offer);
    let mut fresh = use_signal(|| false);
    let mut more = use_signal(|| false);
    let mut dates = use_signal(|| false);

    let mut copied = use_sending().copied;
    let owner = offer.space.clone();
    let create = use_callback(move |share: bool| {
        let (d, clock) = (draft.peek().clone(), Clock::here());
        if *busy.peek() {
            return;
        }
        if let Some(why) = d.until.problem(clock) {
            failed.set(why.into());
            return;
        }
        let url = format!("/links/{}", enc(&offer.space));
        let body = wanted(&offer, &d, &me.peek().name, clock);
        let copy = (!share).then(drive_dioxus::env::prepare_copy);
        busy.set(true);
        failed.set(String::new());
        spawn(async move {
            match post(&url, &body).await.and_then(|v| made_of(&v)) {
                Ok(m) => {
                    if let Some(copy) = copy {
                        if copy(Some(m.url.clone())).await {
                            copied.set(Some(m.url.clone()));
                        }
                    } else {
                        drive_dioxus::env::share_url(&m.url);
                    }
                    made.set(Some(m));
                }
                Err(why) => {
                    if let Some(copy) = copy {
                        copy(None).await;
                    }
                    failed.set(why);
                }
            }
            busy.set(false);
        });
    });
    if let Some(made) = made() {
        return rsx! { MadeLink { made } };
    }
    if !fresh()
        && !busy()
        && let Some((link, url, info)) = existing
    {
        return rsx! {
            Existing { file, space: owner, link, url, info, another: move |_| fresh.set(true) }
        };
    }
    let d = draft();
    let clock = Clock::here();
    let date = match d.until.expires(clock) {
        0 => "Never expires".to_string(),
        at => format!("Until {}", clock.date(at)),
    };
    rsx! {
        div { class: "send compact",
            strong { class: "sharefile", title: "{file}", "{file}" }
            div { class: "shareaccess",
                span { "Anyone with the link can" }
                button { class: "sharechoice", role: "switch", "aria-label": "Allow downloads",
                    "aria-checked": "{d.download}",
                    onclick: move |_| draft.with_mut(|d| d.download = !d.download),
                    span { class: if d.download { "" } else { "active" }, "View" }
                    span { class: if d.download { "active" } else { "" }, "Download" }
                }
            }
            button { class: "sendmore", "aria-expanded": "{dates}", onclick: move |_| dates.toggle(),
                "{date}" IconView { icon: if dates() { icons::CHEVRON_DOWN } else { icons::CHEVRON_RIGHT }, size: 16.0 }
            }
            if dates() { UntilField { draft } }
            button { class: "sendmore", "aria-expanded": "{more}", onclick: move |_| more.toggle(),
                "More" IconView { icon: if more() { icons::CHEVRON_DOWN } else { icons::CHEVRON_RIGHT }, size: 16.0 }
            }
            if more() {
                div { class: "sendrules",
                    Fields { draft, project, locked: false, compact: true, on_go: move |_| create.call(false) }
                    PasswordField { draft, locked: false }
                    if d.download { LimitField { draft } }
                }
            }
            if !failed().is_empty() { p { class: "senderr", role: "alert", "{failed}" } }
            div { class: "sendfoot",
                button { class: "primary", disabled: busy(), onclick: move |_| create.call(false),
                    if busy() { "Creating…" } else { "Copy link" }
                }
                if drive_dioxus::env::can_share_url() {
                    button { class: "primary ghost shareicon", "aria-label": "Share link", disabled: busy(),
                        onclick: move |_| create.call(true), IconView { icon: SEND, size: 22.0 }
                    }
                }
            }
        }
    }
}

#[component]
fn Existing(
    file: String,
    space: String,
    link: Link,
    url: String,
    info: String,
    another: EventHandler<()>,
) -> Element {
    let mut confirm = use_signal(|| false);
    let mut failed = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let sending = use_sending();
    let (sp, tok) = (space.clone(), link.token.clone());
    rsx! {
        div { class: "send compact",
            strong { class: "sharefile", "{file}" }
            span { class: "shareactivity", "{info}" }
            if !link.old {
                button { class: "sendmore", onclick: move |_| sending.open(Ask::Change {space:space.clone(),link:link.clone()}), "Change link" }
            }
            button { class: "sendmore", onclick: move |_| another.call(()), "New link" }
            if !failed().is_empty() { p { class: "senderr", role: "alert", "{failed}" } }
            div { class: "sendfoot",
                CopyLink { url: url.clone(), strong: true, label: "Copy" }
                button { class: "primary ghost bad", disabled: busy(), onclick: move |_| {
                    if !confirm() { confirm.set(true); return; }
                    let (space,token)=(sp.clone(),tok.clone());
                    busy.set(true);
                    spawn(async move {
                        if let Err(why) = crate::links::end(&space,&token,false).await { failed.set(why); }
                        else { sending.close(); }
                        busy.set(false);
                    });
                }, if confirm() { "End now?" } else { "End link" } }
                if drive_dioxus::env::can_share_url() {
                    button { class: "primary ghost shareicon", "aria-label": "Share link", onclick: move |_| { drive_dioxus::env::share_url(&url); },
                        IconView { icon: SEND, size: 22.0 }
                    }
                }
            }
        }
    }
}

/// The address of a link just made, to copy or hand to another app.
#[component]
fn MadeLink(made: Made) -> Element {
    let sending = use_sending();
    let can_share = drive_dioxus::env::can_share_url();
    let address = made.url.clone();
    rsx! {
        div { class: "send",
            input {
                class: "madeurl",
                readonly: true,
                value: "{made.url}",
                "aria-label": "Address",
                onfocus: move |_| crate::host::eval("document.activeElement.select && document.activeElement.select()"),
            }
            if !made.elsewhere {
                p { class: "madehere", "This link only works on this computer" }
            }
            div { class: "sendfoot",
                CopyLink { url: made.url.clone(), strong: true }
                if can_share {
                    button { class: "primary ghost", "aria-label": "Share link", onclick: move |_| { drive_dioxus::env::share_url(&address); }, IconView { icon: SEND, size: 22.0 } }
                }
                button { class: "primary ghost", onclick: move |_| sending.close(), "Done" }
            }
        }
    }
}

/// A link's words and rules, to change.
#[component]
fn ChangeLink(space: String, link: Link) -> Element {
    let sending = use_sending();
    let before = use_hook(|| Draft::of(&link, Clock::here()));
    let draft = use_signal(|| before.clone());
    let mut busy = use_signal(|| false);
    let mut failed = use_signal(String::new);
    let project = link.scope == Scope::Project;
    let locked = link.locked();
    let save = use_callback(move |()| {
        let (d, clock) = (draft.peek().clone(), Clock::here());
        if *busy.peek() {
            return;
        }
        if d == before {
            sending.close();
            return;
        }
        if d.until != before.until
            && let Some(why) = d.until.problem(clock)
        {
            failed.set(why.into());
            return;
        }
        let url = format!("/links/{}/{}", enc(&space), enc(&link.token));
        let body = changes(&before, &d, clock);
        busy.set(true);
        failed.set(String::new());
        spawn(async move {
            let done = post(&url, &body).await;
            busy.set(false);
            match done {
                Ok(_) => sending.close(),
                Err(why) => failed.set(why),
            }
        });
    });
    rsx! {
        div { class: "send",
            Fields { draft, project, locked, on_go: save }
            Foot { label: "Save", doing: "Saving…", busy: busy(), failed: failed(), on_go: save }
        }
    }
}

/// Why it did not go, and the button that makes it go.
#[component]
fn Foot(label: String, doing: String, busy: bool, failed: String, on_go: Callback<()>) -> Element {
    rsx! {
        if !failed.is_empty() {
            p { class: "senderr", role: "alert", "{failed}" }
        }
        div { class: "sendfoot",
            button { class: "primary", disabled: busy, onclick: move |_| on_go.call(()),
                if busy { "{doing}" } else { "{label}" }
            }
        }
    }
}

// ── its fields ──────────────────────────────────────────────────────────

/// What a link says and allows. `project`: it offers a project, all of it
/// or its audio; `locked`: it has a password now.
#[component]
fn Fields(
    draft: Signal<Draft>,
    project: bool,
    locked: bool,
    #[props(default)] compact: bool,
    on_go: Callback<()>,
) -> Element {
    let d = draft();
    let enter = move |e: KeyboardEvent| {
        if e.key().to_string() == "Enter" {
            on_go.call(());
        }
    };
    rsx! {
        if project && compact {
            Choice {
                label: "What",
                options: vec![("All files".to_string(), !d.audio), ("Only the audio".to_string(), d.audio)],
                on_pick: move |i: usize| draft.with_mut(|d| d.audio = i == 1),
            }
        }
        label { class: "sfield",
            span { "Title" }
            input { value: "{d.title}", oninput: move |e| draft.with_mut(|d| d.title = e.value()), onkeydown: enter }
        }
        label { class: "sfield",
            span { "For" }
            input { value: "{d.to}", oninput: move |e| draft.with_mut(|d| d.to = e.value()), onkeydown: enter }
        }
        label { class: "sfield",
            span { "Note" }
            textarea { rows: "2", value: "{d.note}", oninput: move |e| draft.with_mut(|d| d.note = e.value()) }
        }
        div { class: "sallow",
            if !compact { Allow { label: "Download", on: d.download, on_press: move |()| draft.with_mut(|d| d.download = !d.download) } }
            Allow { label: "Comments", on: d.comments, on_press: move |()| draft.with_mut(|d| d.comments = !d.comments) }
            if project { Allow { label: "Keep on server", on:d.keep, on_press:move |()|draft.with_mut(|d|d.keep = !d.keep) } }
            Allow { label: "Approval", on: d.approve, on_press: move |()| draft.with_mut(|d| d.approve = !d.approve) }
        }
        if !compact { Delivery { draft, locked } }
    }
}

/// One of a few, side by side: each with whether it is the one.
#[component]
fn Choice(label: String, options: Vec<(String, bool)>, on_pick: EventHandler<usize>) -> Element {
    rsx! {
        div { class: "sfield", role: "group", "aria-label": "{label}",
            span { "{label}" }
            div { class: "segmented",
                for (i , (name , on)) in options.into_iter().enumerate() {
                    button {
                        key: "{i}",
                        class: if on { "mode-button on" } else { "mode-button" },
                        "aria-pressed": "{on}",
                        onclick: move |_| on_pick.call(i),
                        "{name}"
                    }
                }
            }
        }
    }
}

#[component]
fn Allow(label: String, on: bool, on_press: EventHandler<()>) -> Element {
    rsx! {
        button {
            class: if on { "toggle on" } else { "toggle" },
            role: "switch",
            "aria-checked": "{on}",
            onclick: move |_| on_press.call(()),
            span { class: "knob" }
            "{label}"
        }
    }
}

/// How it is delivered: one quiet line, which opens to its fields.
#[component]
fn Delivery(draft: Signal<Draft>, locked: bool) -> Element {
    let mut open = use_signal(|| false);
    let d = draft();
    let line = delivery(&d, locked, Clock::here());
    let arrow = if open() {
        icons::CHEVRON_DOWN
    } else {
        icons::CHEVRON_RIGHT
    };
    rsx! {
        button {
            class: "sendmore",
            "aria-expanded": "{open}",
            onclick: move |_| open.toggle(),
            span { "{line}" }
            IconView { icon: arrow, size: 16.0 }
        }
        if open() {
            div { class: "sendrules",
                UntilField { draft }
                PasswordField { draft, locked }
                if d.download {
                    LimitField { draft }
                }
            }
        }
    }
}

#[component]
fn UntilField(draft: Signal<Draft>) -> Element {
    let clock = Clock::here();
    let today = clock.day(clock.now);
    let first = recur::iso(today);
    let until = draft().until;
    let date = match &until {
        Until::Day(day) => Some(day.clone()),
        _ => None,
    };
    let day = date
        .clone()
        .filter(|day| !day.is_empty())
        .unwrap_or_else(|| recur::iso(today + 14));
    let pick = move |i: usize| {
        let until = match i {
            1 => Until::Week,
            2 => Until::Month,
            3 => Until::Day(day.clone()),
            _ => Until::Never,
        };
        draft.with_mut(|d| d.until = until);
    };
    rsx! {
        Choice {
            label: "Works until",
            options: vec![
                ("Never".to_string(), until == Until::Never),
                ("1 week".to_string(), until == Until::Week),
                ("1 month".to_string(), until == Until::Month),
                ("A date".to_string(), date.is_some()),
            ],
            on_pick: pick,
        }
        if let Some(day) = date {
            input {
                class: "sdate",
                r#type: "date",
                "aria-label": "Works until",
                min: "{first}",
                value: "{day}",
                oninput: move |e| draft.with_mut(|d| d.until = Until::Day(e.value())),
            }
        }
    }
}

#[component]
fn PasswordField(draft: Signal<Draft>, locked: bool) -> Element {
    let mut plain = use_signal(|| false);
    let password = draft().password;
    let taken_off = locked && password.as_deref() == Some("");
    let typed = password.unwrap_or_default();
    let none = if locked && !taken_off { "Set" } else { "None" };
    rsx! {
        div { class: "sfield",
            label { r#for: "send-password", "Password" }
            div { class: "spass",
                input {
                    id: "send-password",
                    r#type: if plain() { "text" } else { "password" },
                    autocomplete: "new-password",
                    placeholder: "{none}",
                    value: "{typed}",
                    oninput: move |e| draft.with_mut(|d| d.password = Some(e.value()).filter(|p| !p.is_empty())),
                }
                if !typed.is_empty() {
                    button { class: "primary ghost", onclick: move |_| plain.toggle(),
                        if plain() { "Hide" } else { "Show" }
                    }
                } else if locked {
                    button {
                        class: "primary ghost",
                        onclick: move |_| draft.with_mut(|d| d.password = (!taken_off).then(String::new)),
                        if taken_off { "Keep" } else { "Remove" }
                    }
                }
            }
        }
    }
}

#[component]
fn LimitField(draft: Signal<Draft>) -> Element {
    const COMMON: [i64; 4] = [0, 1, 5, 10];
    let limit = draft().limit;
    // What is typed, while it is not one of the common ones picked.
    let mut other = use_signal(|| {
        if COMMON.contains(&limit) {
            String::new()
        } else {
            limit.to_string()
        }
    });
    let options = COMMON
        .iter()
        .map(|n| {
            let name = if *n == 0 {
                "Any".to_string()
            } else {
                n.to_string()
            };
            (name, other().is_empty() && *n == limit)
        })
        .collect::<Vec<_>>();
    rsx! {
        if limit > 0 { p { class: "hint", "With a limit, recipients download audio, video and text to open them." } }
        div { class: "slimit",
            Choice {
                label: "Downloads",
                options,
                on_pick: move |i: usize| {
                    other.set(String::new());
                    draft.with_mut(|d| d.limit = COMMON[i]);
                },
            }
            input {
                r#type: "number",
                min: "1",
                placeholder: "Other",
                "aria-label": "Number of downloads",
                value: "{other}",
                oninput: move |e| {
                    let n = e.value().parse::<i64>().unwrap_or(0).clamp(0, 100_000);
                    other.set(e.value());
                    draft.with_mut(|d| d.limit = n);
                },
            }
        }
    }
}

// ── a later version ─────────────────────────────────────────────────────

/// A file beside the one a link offers.
#[derive(Clone, Debug, PartialEq)]
struct Near {
    path: String,
    name: String,
    size: u64,
    mtime: i64,
}

/// The files that can be sent next: not the ones sent, newest first.
fn newest(mut files: Vec<Near>, sent: &[String]) -> Vec<Near> {
    files.retain(|f| !sent.contains(&f.path));
    files.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.name.cmp(&b.name)));
    files.truncate(100);
    files
}

fn folder_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// The files of a folder of the Drive tree.
fn in_tree(files: &LoroDoc, folder: &str) -> Vec<Near> {
    let Some(at) = tree::resolve(files, folder) else {
        return Vec::new();
    };
    tree::children(files, at.map(|e| e.id))
        .into_iter()
        .filter(|e| !e.dir)
        .map(|e| Near {
            path: adopt::join(folder, &e.name),
            name: e.name,
            size: e.size,
            mtime: e.mtime,
        })
        .collect()
}

/// The files of a location's folder, from its index.
async fn in_location(space: &str, location: &str, folder: &str) -> Result<Vec<Near>, String> {
    let url = format!(
        "/list?space={}&location={}&path={}",
        enc(space),
        enc(location),
        enc(folder)
    );
    let v = answer(crate::host::request("GET", &url, None, None).await)?;
    let entries = v["entries"].as_array().cloned().unwrap_or_default();
    Ok(entries
        .iter()
        .filter(|e| e["dir"].as_bool() != Some(true))
        .map(|e| Near {
            path: s(e, "path"),
            name: s(e, "name"),
            size: e["size"].as_u64().unwrap_or(0),
            mtime: e["mtime"].as_i64().unwrap_or(0),
        })
        .collect())
}

/// What can be sent next on a link: the files beside the one sent last.
/// `None`: still being read.
fn use_next(space: &str, link: &Link) -> Option<Result<Vec<Near>, String>> {
    let files = use_doc(files_doc(space));
    let sent: Vec<String> = link.spots().iter().map(|s| s.path.clone()).collect();
    let folder = sent.last().map_or("", |p| folder_of(p)).to_string();
    let of_tree = link.scope == Scope::Tree;
    let (sp, at, dir) = (space.to_string(), last_location(link), folder.clone());
    let listed = use_resource(use_reactive!(|(sp, at, dir, of_tree)| async move {
        if of_tree {
            Ok(Vec::new())
        } else {
            in_location(&sp, &at, &dir).await
        }
    }));
    let found = if of_tree {
        Some(Ok(in_tree(&files.loro(), &folder)))
    } else {
        listed()
    };
    found.map(|files| files.map(|files| newest(files, &sent)))
}

/// Where the file a link was last sent with is.
fn last_location(link: &Link) -> String {
    if link.scope == Scope::Tree {
        return TREE.to_string();
    }
    link.spots()
        .last()
        .map_or_else(String::new, |s| s.location.clone())
}

/// Picks the file to send next on a link, from the folder of the last one.
#[component]
fn NewVersion(space: String, link: Link) -> Element {
    let sending = use_sending();
    let shell = use_shell();
    let mut busy = use_signal(|| None::<String>);
    let mut failed = use_signal(String::new);
    let next = use_next(&space, &link);
    let send = use_callback(move |f: Near| {
        if busy.peek().is_some() {
            return;
        }
        let url = format!("/links/{}/{}/version", enc(&space), enc(&link.token));
        let body = json!({ "location": last_location(&link), "path": f.path });
        busy.set(Some(f.path.clone()));
        failed.set(String::new());
        spawn(async move {
            let done = post(&url, &body).await;
            busy.set(None);
            match done {
                Ok(_) => {
                    shell.toast(format!("{} is on the link", f.name));
                    sending.close();
                }
                Err(why) => failed.set(why),
            }
        });
    });
    rsx! {
        div { class: "send",
            match next {
                None => rsx! {
                    p { class: "empty", "Loading…" }
                },
                Some(Err(why)) => rsx! {
                    p { class: "senderr", role: "alert", "{why}" }
                },
                Some(Ok(files)) => rsx! {
                    NearList { files, busy: busy(), on_send: send }
                },
            }
            if !failed().is_empty() {
                p { class: "senderr", role: "alert", "{failed}" }
            }
        }
    }
}

/// The files to pick from; `busy`: the one being sent.
#[component]
fn NearList(files: Vec<Near>, busy: Option<String>, on_send: Callback<Near>) -> Element {
    let clock = Clock::here();
    if files.is_empty() {
        return rsx! {
            p { class: "empty", "No other files here." }
        };
    }
    rsx! {
        div { class: "nears",
            for f in files {
                button {
                    key: "{f.path}",
                    class: "near",
                    disabled: busy.is_some(),
                    onclick: {
                        let f = f.clone();
                        move |_| on_send.call(f.clone())
                    },
                    span { class: "lnkname", "{f.name}" }
                    span { class: "lnkwhen",
                        if busy.as_deref() == Some(f.path.as_str()) {
                            "Sharing…"
                        } else {
                            "{clock.at(f.mtime)} · {human(f.size)}"
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_spine::kinds::Kinds;

    const DAY: i64 = 86_400_000;

    fn on(day: &str) -> i64 {
        recur::days(day).unwrap() * DAY + DAY / 2
    }

    fn clock() -> Clock {
        Clock {
            now: on("2026-12-29"),
            west: |_| 0,
        }
    }

    fn draft() -> Draft {
        Draft::new("Mix v2")
    }

    fn item(name: &str, dir: bool, src: Src) -> Item {
        Item {
            name: name.into(),
            dir,
            size: 1,
            mtime: 1,
            kind: Kinds::from(Vec::new()).of_file(name, dir).clone(),
            src,
            at: String::new(),
            online: true,
            copies: 1,
            kept: None,
            available: None,
        }
    }

    fn location(id: &str, path: &str) -> space::Location {
        space::Location {
            id: id.into(),
            name: id.into(),
            device: "pc".into(),
            path: path.into(),
            volume: String::new(),
            storage: String::new(),
            mirror_of: String::new(),
            index: "an index".into(),
            files: 1,
            bytes: 1,
            built: 1,
        }
    }

    #[test]
    fn a_title_is_the_name_without_its_extension() {
        assert_eq!(stem("Mix v2.wav"), "Mix v2");
        assert_eq!(stem("Mix v2.1.wav"), "Mix v2.1");
        assert_eq!(stem("README"), "README");
        assert_eq!(stem(".env"), ".env");
    }

    #[test]
    fn a_link_names_the_place_of_an_item() {
        let (files, reg) = (LoroDoc::new(), LoroDoc::new());
        let songs = tree::mkdir(&files, None, "Songs").unwrap();
        let mix = tree::create_file(&files, Some(songs), "Mix.wav").unwrap();
        let src = Src::Tree {
            id: tree::id_string(mix),
            hash: String::new(),
        };
        assert_eq!(
            spot_of(&item("Mix.wav", false, src), &files, &reg),
            Some(Spot::tree("Songs/Mix.wav"))
        );
        let doc = Src::Doc {
            id: "studio:song:one".into(),
            peers: 0,
        };
        assert_eq!(spot_of(&item("one", false, doc), &files, &reg), None);
    }

    #[test]
    fn an_adopted_folder_is_its_locations() {
        let reg = LoroDoc::new();
        let a = adopt::Adoption {
            at: "Studio/Songs".into(),
            location: "desk".into(),
            sub: "Music".into(),
            by: String::new(),
            added: 0,
        };
        adopt::adopt(&reg, &a).unwrap();
        let of = |path: &str| {
            let src = Src::Logical { path: path.into() };
            spot_of(&item("x", true, src), &LoroDoc::new(), &reg)
        };
        assert_eq!(
            of("Studio/Songs/Night Drive"),
            Some(Spot {
                location: "desk".into(),
                path: "Music/Night Drive".into(),
            })
        );
        assert_eq!(of("Studio"), None);
    }

    #[test]
    fn a_file_on_a_disk_is_sent_from_the_location_it_is_indexed_in() {
        let all = [
            location("home", "/home/sam"),
            location("music", "/home/sam/Music"),
        ];
        let spot = |location: &str, path: &str| {
            Some(Spot {
                location: location.into(),
                path: path.into(),
            })
        };
        assert_eq!(
            indexed(&all, "pc", "/", "home/sam/Music/Mix.wav"),
            spot("music", "Mix.wav")
        );
        assert_eq!(
            indexed(&all, "pc", "/home/sam", "Musical/a.wav"),
            spot("home", "Musical/a.wav")
        );
        assert_eq!(indexed(&all, "pc", "/home/sam", ""), spot("home", ""));
        assert_eq!(indexed(&all, "pc", "/mnt", "Mix.wav"), None);
        assert_eq!(indexed(&all, "laptop", "/home/sam", "Mix.wav"), None);
    }

    #[test]
    fn a_new_link_asks_for_everything_the_sheet_says() {
        let offer = Offer::folder("home", TREE, "/Songs/Mixes", "Mixes");
        let mut d = draft();
        d.to = " Dana ".into();
        let v = wanted(&offer, &d, "Sam", clock());
        assert_eq!(
            v,
            json!({
                "scope": "tree", "location": "drive", "path": "Songs/Mixes",
                "title": "Mix v2", "to": "Dana", "note": "", "kinds": [],
                "download": true, "comments": false, "approve": false,
                "expires": Until::Month.expires(clock()), "password": "", "limit": 0, "by": "Sam",
            })
        );
        d.audio = true;
        d.limit = 5;
        d.password = Some("night".into());
        let v = wanted(
            &Offer::project("home", "p1", "Night Drive"),
            &d,
            "Sam",
            clock(),
        );
        assert_eq!(v["scope"], "project");
        assert_eq!(v["project"], "p1");
        assert_eq!(v["kinds"], json!(["audio"]));
        assert_eq!((&v["limit"], &v["password"]), (&json!(5), &json!("night")));
        assert!(v.get("path").is_none());
        d.download = false;
        assert_eq!(wanted(&offer, &d, "Sam", clock())["limit"], 0);
    }

    #[test]
    fn a_change_says_only_what_is_different() {
        let link = Link {
            title: "Mix v2".into(),
            download: true,
            expires: on("2027-01-12"),
            pass: "a hash".into(),
            ..Link::default()
        };
        let before = Draft::of(&link, clock());
        assert_eq!(before.until, Until::Day("2027-01-12".into()));
        assert_eq!(changes(&before, &before, clock()), json!({}));
        let mut d = before.clone();
        d.to = "Dana".into();
        d.approve = true;
        assert_eq!(
            changes(&before, &d, clock()),
            json!({ "to": "Dana", "approve": true })
        );
        d = before.clone();
        d.until = Until::Never;
        d.password = Some(String::new());
        assert_eq!(
            changes(&before, &d, clock()),
            json!({ "expires": 0, "password": "" })
        );
    }

    #[test]
    fn a_link_works_through_its_last_day() {
        let c = clock();
        assert_eq!(Until::Never.expires(c), 0);
        assert_eq!(c.date(Until::Week.expires(c)), "5 Jan");
        assert_eq!(c.date(Until::Month.expires(c)), "28 Jan");
        let day = Until::Day("2027-01-12".into());
        assert_eq!(c.date(day.expires(c)), "12 Jan");
        assert_eq!(c.date(day.expires(c) + 1), "13 Jan");
        assert_eq!(day.problem(c), None);
        assert_eq!(Until::Day("2026-12-29".into()).problem(c), None);
        assert!(Until::Day("2026-12-28".into()).problem(c).is_some());
        assert!(Until::Day(String::new()).problem(c).is_some());
    }

    #[test]
    fn the_delivery_rules_are_one_line() {
        let mut d = draft();
        assert_eq!(
            delivery(&d, false, clock()),
            "Until 28 Jan · no password · any number of downloads"
        );
        assert_eq!(
            delivery(&d, true, clock()),
            "Until 28 Jan · password · any number of downloads"
        );
        d.password = Some(String::new());
        d.until = Until::Week;
        d.limit = 1;
        assert_eq!(
            delivery(&d, true, clock()),
            "Until 5 Jan · no password · 1 download"
        );
        d.download = false;
        assert_eq!(delivery(&d, true, clock()), "Until 5 Jan · no password");
    }

    #[test]
    fn a_new_link_starts_with_defaults() {
        let d = draft();
        assert!(d.download && !d.comments && !d.approve);
        assert_eq!(d.until, Until::Month);
    }

    #[test]
    fn a_refusal_is_said_in_the_nodes_words() {
        let no = |status: u16, body: &str| answer(Some((status, body.into()))).unwrap_err();
        assert_eq!(no(404, r#"{"error":"No such file."}"#), "No such file.");
        assert_eq!(no(409, r#"{"why":"It is offline."}"#), "It is offline.");
        assert_eq!(no(403, "not one of your orgs"), "not one of your orgs");
        assert_eq!(
            no(502, "<html>Bad gateway</html>"),
            "The node refused (502)."
        );
        assert_eq!(no(500, ""), "The node refused (500).");
        assert_eq!(answer(None).unwrap_err(), "No connection to Drive.");
        let made = answer(Some((201, br#"{"url":"https://a.example/s/x"}"#.to_vec())));
        assert_eq!(
            made_of(&made.unwrap()),
            Ok(Made {
                url: "https://a.example/s/x".into(),
                elsewhere: false,
            })
        );
        assert!(made_of(&Value::Null).is_err());
    }

    #[test]
    fn the_newest_file_not_sent_yet_comes_first() {
        let near = |path: &str, mtime: i64| Near {
            path: path.into(),
            name: path.into(),
            size: 1,
            mtime,
        };
        let files = vec![near("v1.wav", 1), near("v3.wav", 3), near("v2.wav", 2)];
        let next: Vec<String> = newest(files, &["v1.wav".to_string()])
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(next, ["v3.wav", "v2.wav"]);
    }

    #[test]
    fn the_files_beside_one_in_the_drive_tree_are_listed() {
        let files = LoroDoc::new();
        let songs = tree::mkdir(&files, None, "Songs").unwrap();
        tree::mkdir(&files, Some(songs), "Stems").unwrap();
        tree::create_file(&files, Some(songs), "Mix v2.wav").unwrap();
        tree::create_file(&files, None, "Notes.txt").unwrap();
        let paths = |folder: &str| -> Vec<String> {
            in_tree(&files, folder)
                .into_iter()
                .map(|f| f.path)
                .collect()
        };
        assert_eq!(paths("Songs"), ["Songs/Mix v2.wav"]);
        assert_eq!(paths(""), ["Notes.txt"]);
        assert!(paths("Gone").is_empty());
    }
}
