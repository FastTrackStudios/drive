//! Links: everything an org has sent out (`drive_files::links`): what each
//! offers and to whom, who opened it, and taking it back. One place lists
//! them all, live; a project's page lists its own, and a file's inspector
//! says in a line that it is out. Making and changing one is
//! `crate::send`.

use std::cmp::Reverse;

use app_shell::ui::{Icon, IconView, icons};
use dioxus::prelude::*;
use drive_dioxus::comments::CommentsPanel;
use drive_dioxus::{Doc, Status, use_doc, use_drive};
use drive_files::links::{self, Activity, Link, Scope, Spot, State, Visit, What, links_doc};
use drive_files::projects::{self, Project};
use drive_files::space::{self, Location};
use drive_files::{files_doc, space_doc, tree};
use drive_spine as spine;
use drive_spine::comments::Target;
use drive_spine::kinds::Kinds;
use loro::LoroDoc;

use crate::browser::{Item, Place, enc, icon, project_icon, use_nav};
use crate::send::{Ask, CopyLink, Offer, SendOffer, use_sender, use_sending};

pub const STYLE: Asset = asset!("/assets/links.css");

const LOCK: Icon = Icon(&[
    "M5 11h14a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-7a2 2 0 0 1 2-2z",
    "M7 11V7a5 5 0 0 1 10 0v4",
]);

/// How many rows are drawn at first, and with each "Show more".
const PAGE: usize = 50;

/// From how many links on there is a field to search them.
const SEARCH_FROM: usize = 9;

// ── times ───────────────────────────────────────────────────────────────

const DAY: i64 = 86_400_000;

/// Now, and where the person is from UTC: what times are said by.
#[derive(Clone, Copy)]
pub struct Clock {
    /// Milliseconds since the epoch.
    pub now: i64,
    /// What to add to a local time to have UTC, at a moment.
    pub west: fn(i64) -> i64,
}

/// The page's own time zone (UTC natively, as `host::date_parts`).
fn west_of_utc(ms: i64) -> i64 {
    drive_dioxus::env::eval_f64(&format!("new Date({ms}).getTimezoneOffset()"))
        .map_or(0, |minutes| (minutes * 60_000.0) as i64)
}

impl Clock {
    pub fn here() -> Clock {
        Clock {
            now: crate::host::now_ms() as i64,
            west: west_of_utc,
        }
    }

    fn local(&self, ms: i64) -> i64 {
        ms - (self.west)(ms)
    }

    /// The day a moment is in, as a number of days since 1970-01-01.
    pub fn day(&self, ms: i64) -> i64 {
        self.local(ms).div_euclid(DAY)
    }

    /// The last moment of a day.
    pub fn day_end(&self, day: i64) -> i64 {
        let last = day * DAY + DAY - 1;
        last + (self.west)(last)
    }

    /// `12 Jan`; with its year when that could be mistaken.
    pub fn date(&self, ms: i64) -> String {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let (month, day, year) = drive_dioxus::env::date_parts_utc(self.local(ms) as f64);
        let month = MONTHS[month as usize % 12];
        if (ms - self.now).abs() < 300 * DAY {
            format!("{day} {month}")
        } else {
            format!("{day} {month} {year}")
        }
    }

    /// `today`, `yesterday`, `3 Dec`.
    pub fn day_word(&self, ms: i64) -> String {
        match self.day(self.now) - self.day(ms) {
            0 => "today".into(),
            1 => "yesterday".into(),
            _ => self.date(ms),
        }
    }

    /// `today 14:02`, `3 Dec 14:02`.
    pub fn at(&self, ms: i64) -> String {
        let minutes = self.local(ms).rem_euclid(DAY) / 60_000;
        format!(
            "{} {:02}:{:02}",
            self.day_word(ms),
            minutes / 60,
            minutes % 60
        )
    }
}

// ── a link in words ─────────────────────────────────────────────────────

fn times(n: i64) -> String {
    match n {
        1 => "once".into(),
        n => format!("{n} times"),
    }
}

/// What came of it: `Opened 3 times · today 14:02 · Dana`, `Downloaded
/// once · 3 Dec 14:02`, or `Not opened yet`.
fn came_of(a: &Activity, clock: Clock) -> Vec<String> {
    let mut out = Vec::new();
    if a.opens > 0 {
        let mut s = format!("Opened {} · {}", times(a.opens), clock.at(a.last_open));
        if !a.last_by.is_empty() {
            s.push_str(&format!(" · {}", a.last_by));
        }
        out.push(s);
    }
    if a.downloads > 0 {
        out.push(format!(
            "Downloaded {} · {}",
            times(a.downloads),
            clock.at(a.last_download)
        ));
    }
    if out.is_empty() {
        out.push("Not opened yet".into());
    }
    out
}

/// How long it goes on, or how it ended; empty: it works, without an end.
fn stands(l: &Link, downloads: i64, clock: Clock) -> String {
    match l.state(clock.now, downloads) {
        State::TakenBack => format!("Taken back {}", clock.day_word(l.revoked)),
        State::Expired => format!("Expired {}", clock.day_word(l.expires)),
        State::Used => "All downloads used".into(),
        State::Works => {
            let until = (l.expires > 0).then(|| format!("until {}", clock.date(l.expires)));
            let left = (l.limit > 0).then(|| match l.limit - downloads {
                1 => "1 download left".to_string(),
                n => format!("{n} downloads left"),
            });
            [until, left]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ")
        }
    }
}

/// Whom it is for and what it offers: `For Dana · Mix v2.wav`.
fn about(l: &Link, what: &str) -> String {
    let mut parts = Vec::new();
    if !l.to.is_empty() {
        parts.push(format!("For {}", l.to));
    }
    parts.push(what.to_string());
    if !l.versions.is_empty() {
        parts.push(format!("version {}", l.versions.len() + 1));
    }
    parts.join(" · ")
}

/// One thing its holder did: `Dana downloaded Mix v2.wav`.
fn did(v: &Visit) -> String {
    let who = if v.name.is_empty() {
        "Someone"
    } else {
        &v.name
    };
    let file = v
        .path
        .rsplit('/')
        .next()
        .filter(|f| !f.is_empty())
        .unwrap_or("it");
    match v.what {
        What::Open => format!("{who} opened it"),
        What::Play => format!("{who} played {file}"),
        What::File if v.done => format!("{who} downloaded {file}"),
        What::File => format!("{who} began to download {file}"),
        What::Zip if v.done => format!("{who} downloaded the files as a ZIP"),
        What::Zip => format!("{who} began to download the files as a ZIP"),
        What::Note => format!("{who} wrote a note on {file}"),
        What::Approved => format!("{who} approved {file}"),
        What::Changes => format!("{who} asked for changes to {file}"),
    }
}

/// A file's line about a link it is out on: `Sent to Dana · opened today`.
fn sent(l: &Link, a: &Activity, clock: Clock) -> String {
    let to = if l.to.is_empty() {
        "Sent".to_string()
    } else {
        format!("Sent to {}", l.to)
    };
    if a.opens > 0 {
        format!("{to} · opened {}", clock.day_word(a.last_open))
    } else {
        format!("{to} · not opened yet")
    }
}

/// What rows call things by, read from the org's registry once.
struct Names {
    projects: Vec<Project>,
    locations: Vec<Location>,
}

impl Names {
    fn read(reg: &LoroDoc) -> Names {
        Names {
            projects: projects::projects(reg),
            locations: space::locations(reg),
        }
    }

    /// The name of what a link offers: its project, or its latest file or
    /// folder.
    fn what(&self, l: &Link) -> String {
        if l.scope == Scope::Project {
            let name = self
                .projects
                .iter()
                .find(|p| p.id == l.project)
                .map_or("a project that is gone", |p| p.name.as_str());
            return if l.kinds.is_empty() {
                name.to_string()
            } else {
                format!("{name} · only {}", l.kinds.join(", "))
            };
        }
        let spots = l.spots();
        let Some(spot) = spots.last() else {
            return String::new();
        };
        if !spot.path.is_empty() {
            return spot.name().to_string();
        }
        self.locations
            .iter()
            .find(|x| x.id == spot.location)
            .map_or_else(|| "Drive".to_string(), |x| x.name.clone())
    }

    fn picture(&self, l: &Link, kinds: &Kinds) -> String {
        if l.scope == Scope::Project {
            let kind = self
                .projects
                .iter()
                .find(|p| p.id == l.project)
                .map_or("", |p| p.kind.as_str());
            return icon(project_icon(kind));
        }
        let spots = l.spots();
        let name = spots.last().map_or("", |s| s.name());
        icon(&kinds.of_file(name, !is_file(name)).icon)
    }
}

/// Whether a link's name reads as a file's (the link itself does not say).
fn is_file(name: &str) -> bool {
    name.trim_start_matches('.').contains('.')
}

// ── which links ─────────────────────────────────────────────────────────

/// Every link of an org, newest first: its own document's, and the ones
/// the registry has from before it.
fn outgoing(links: &LoroDoc, reg: &LoroDoc, projects: &[Project]) -> Vec<Link> {
    let mut out = links::links(links);
    for p in projects {
        out.extend(projects::shares(reg, &p.id).into_iter().map(Link::from));
    }
    out.sort_by_key(|l| Reverse(l.created));
    out
}

/// Whether it still works (its downloads are read only when they count).
fn works(doc: &LoroDoc, l: &Link, now: i64) -> bool {
    let downloads = if l.limit > 0 {
        links::activity(doc, &l.token).downloads
    } else {
        0
    };
    l.state(now, downloads) == State::Works
}

/// The links that still work, and the ones that ended.
fn sorted_out(doc: &LoroDoc, all: Vec<Link>, now: i64) -> (Vec<Link>, Vec<Link>) {
    all.into_iter().partition(|l| works(doc, l, now))
}

fn found(l: &Link, what: &str, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    q.is_empty()
        || [l.title.as_str(), &l.to, &l.note, what]
            .iter()
            .any(|s| s.to_lowercase().contains(&q))
}

fn current_spot(files: &LoroDoc, link: &Link, spot: &Spot) -> Option<Spot> {
    if !spot.in_tree() {
        return Some(spot.clone());
    }
    let Some(bound) = link.tree_ids.get(&spot.path) else {
        return Some(spot.clone());
    };
    let id = tree::parse_id(bound)?;
    if tree::in_trash(files, id) {
        return None;
    }
    let path = tree::path_of(files, id);
    let entry = tree::resolve(files, &path).flatten()?;
    (entry.id == id).then(|| Spot {
        location: spot.location.clone(),
        path,
    })
}

/// Whether a link offers this file or folder: itself, a folder it is in,
/// or a project's part with it. `kind` is the file's kind and its parent's.
fn offers(files: &LoroDoc, l: &Link, at: &Spot, kind: (&str, &str), projects: &[Project]) -> bool {
    if l.scope == Scope::Project {
        let of_kind = l.kinds.is_empty() || l.kinds.iter().any(|k| k == kind.0 || k == kind.1);
        return of_kind
            && projects
                .iter()
                .filter(|p| p.id == l.project)
                .flat_map(|p| &p.parts)
                .any(|part| part.location == at.location && part.contains(&at.path));
    }
    l.spots()
        .into_iter()
        .filter_map(|s| current_spot(files, l, s))
        .any(|s| {
            let same_place = s.location == at.location || (l.scope == Scope::Tree && at.in_tree());
            same_place
                && (s.path.is_empty()
                    || at.path == s.path
                    || at.path.starts_with(&format!("{}/", s.path)))
        })
}

/// A link's address: where the org says its links open, else where this
/// app is.
fn url_of(doc: &LoroDoc, space: &str, token: &str) -> String {
    format!("{}/s/{}/{}", opens_at(doc), enc(space), enc(token))
}

fn opens_at(doc: &LoroDoc) -> String {
    let said = links::address(doc);
    if said.is_empty() {
        crate::host::origin()
    } else {
        said
    }
}

/// An address as typed, whole: `drive.example.com/x` is
/// `https://drive.example.com`. `None`: it is not one.
fn whole_address(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let (scheme, rest) = raw.split_once("://").unwrap_or(("https", raw));
    let host = rest.split('/').next().unwrap_or("");
    let good = matches!(scheme, "http" | "https")
        && !host.is_empty()
        && !host.contains(char::is_whitespace);
    good.then(|| format!("{scheme}://{host}"))
}

/// Ask the node to take a link back, or to forget one that ended.
pub(crate) async fn end(space: &str, token: &str, forget: bool) -> Result<(), String> {
    let query = if forget { "?forget=1" } else { "" };
    let url = format!("/links/{}/{}{query}", enc(space), enc(token));
    crate::send::answer(crate::host::request("DELETE", &url, None, None).await).map(|_| ())
}

// ── the place ───────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Show {
    All,
    Working,
    Ended,
}

impl Show {
    fn label(self) -> &'static str {
        match self {
            Show::All => "All",
            Show::Working => "Working",
            Show::Ended => "Ended",
        }
    }
}

/// Every link that is out, newest first, then the ones that ended.
#[component]
pub fn LinksPage(space: String) -> Element {
    let doc = use_doc(links_doc(&space));
    let reg = use_doc(space_doc(&space));
    let spine_doc = use_doc(spine::SPINE);
    let status = use_drive().status;
    let show = use_signal(|| Show::All);
    let mut query = use_signal(String::new);
    let mut room = use_signal(|| PAGE);
    // The link this was opened at, until it is left again.
    let mut shown = use_sending().shown;
    use_drop(move || shown.set(None));
    let (d, r) = (doc.loro(), reg.loro());
    let names = Names::read(&r);
    let kinds = Kinds::load(&spine_doc.loro());
    let all = outgoing(&d, &r, &names.projects);
    if all.is_empty() {
        // The node says there are none; away from it, this device's copy does.
        let known = doc.synced() || (status() == Status::Offline && doc.restored());
        return rsx! {
            section { class: "pane wide linkspage",
                div { class: "panehead", h1 { "Links" } }
                p { class: "empty", if known { "No links yet." } else { "Loading…" } }
            }
        };
    }
    let many = all.len() >= SEARCH_FROM;
    let q = if many { query() } else { String::new() };
    let (mut working, mut ended) = sorted_out(&d, all, crate::host::now_ms() as i64);
    let out = working.len();
    working.retain(|l| show() != Show::Ended && found(l, &names.what(l), &q));
    ended.retain(|l| show() != Show::Working && found(l, &names.what(l), &q));
    let total = working.len() + ended.len();
    let asked_for = working
        .iter()
        .position(|l| shown.peek().as_deref() == Some(l.token.as_str()))
        .map_or(0, |i| i + 1);
    working.truncate(room().max(asked_for));
    ended.truncate(room().saturating_sub(working.len()));
    let drawn = working.len() + ended.len();
    rsx! {
        section { class: "pane wide linkspage",
            div { class: "panehead",
                h1 { "Links" }
                span { class: "count", "{out} out" }
                ShowPick { show }
            }
            AddressLine { doc: doc.clone() }
            if many {
                input {
                    class: "lnkfind",
                    r#type: "search",
                    placeholder: "Search links",
                    "aria-label": "Search links",
                    value: "{query}",
                    oninput: move |e| query.set(e.value()),
                }
            }
            if total == 0 {
                p { class: "empty", "Nothing here." }
            }
            {rows(&space, &doc, &working, &names, &kinds)}
            if !ended.is_empty() {
                h2 { class: "sec", "Ended" }
                {rows(&space, &doc, &ended, &names, &kinds)}
            }
            if drawn < total {
                button { class: "primary ghost lnkmore", onclick: move |_| room += PAGE, "Show more" }
            }
        }
    }
}

/// Which links the page shows.
#[component]
fn ShowPick(show: Signal<Show>) -> Element {
    rsx! {
        div { class: "seg",
            for s in [Show::All, Show::Working, Show::Ended] {
                button {
                    key: "{s.label()}",
                    class: if show() == s { "on" } else { "" },
                    "aria-pressed": if show() == s { "true" } else { "false" },
                    onclick: move |_| show.set(s),
                    "{s.label()}"
                }
            }
        }
    }
}

fn rows(space: &str, doc: &Doc, links: &[Link], names: &Names, kinds: &Kinds) -> Element {
    rsx! {
        div { class: "lnks",
            for l in links.iter() {
                LinkRow {
                    key: "{l.token}",
                    space: space.to_string(),
                    doc: doc.clone(),
                    link: l.clone(),
                    what: names.what(l),
                    picture: names.picture(l, kinds),
                }
            }
        }
    }
}

/// Where links open, asked for while only this computer or its network
/// can open them.
#[component]
fn AddressLine(doc: Doc) -> Element {
    let d = doc.loro();
    let mut draft = use_signal(|| None::<String>);
    let mut failed = use_signal(String::new);
    if links::opens_elsewhere(&opens_at(&d)) {
        return rsx! {};
    }
    let said = links::address(&d);
    let value = draft().unwrap_or_else(|| said.clone());
    let typed = value.clone();
    let mut save = move || {
        let Some(address) = whole_address(&typed) else {
            failed.set("That is not an address.".into());
            return;
        };
        match doc.edit(|d| links::set_address(d, &address)) {
            Ok(()) => {
                failed.set(String::new());
                draft.set(None);
            }
            Err(e) => failed.set(e.to_string()),
        }
    };
    let mut save_too = save.clone();
    rsx! {
        div { class: "lnkaddress",
            label { r#for: "links-address", "Links open at" }
            input {
                id: "links-address",
                r#type: "url",
                placeholder: "https://drive.example.com",
                value: "{value}",
                oninput: move |e| draft.set(Some(e.value())),
                onkeydown: move |e: KeyboardEvent| {
                    if e.key().to_string() == "Enter" {
                        save();
                    }
                },
            }
            button { class: "primary ghost", onclick: move |_| save_too(), "Save" }
            if !failed().is_empty() {
                p { class: "senderr", role: "alert", "{failed}" }
            }
        }
    }
}

/// A project's links, with "Share…".
#[component]
pub fn ProjectLinks(space: String, project: String) -> Element {
    let doc = use_doc(links_doc(&space));
    let reg = use_doc(space_doc(&space));
    let spine_doc = use_doc(spine::SPINE);
    let (d, r) = (doc.loro(), reg.loro());
    let names = Names::read(&r);
    let kinds = Kinds::load(&spine_doc.loro());
    let Some(p) = names.projects.iter().find(|p| p.id == project) else {
        return rsx! {};
    };
    let offer = Offer::project(&space, &p.id, &p.name);
    let mine = outgoing(&d, &r, std::slice::from_ref(p))
        .into_iter()
        .filter(|l| l.scope == Scope::Project && l.project == project)
        .collect();
    let (working, ended) = sorted_out(&d, mine, crate::host::now_ms() as i64);
    rsx! {
        div { class: "lnkbar", SendOffer { offer } }
        crate::share_keep::OnlyOnNotes { space:space.clone(),project:project.clone(),keeping_now:working.iter().any(|l|l.keep && l.kinds.is_empty()) }
        {rows(&space, &doc, &working, &names, &kinds)}
        {rows(&space, &doc, &ended, &names, &kinds)}
    }
}

// ── a row ───────────────────────────────────────────────────────────────

/// One link: what it is and what came of it. Pressed, it opens to what can
/// be done with it and what its holders did.
#[component]
fn LinkRow(space: String, doc: Doc, link: Link, what: String, picture: String) -> Element {
    let sending = use_sending();
    let mut open = use_signal(|| sending.shown.peek().as_deref() == Some(link.token.as_str()));
    let clock = Clock::here();
    let d = doc.loro();
    let activity = links::activity(&d, &link.token);
    let on = link.state(clock.now, activity.downloads) == State::Works;
    let url = url_of(&d, &space, &link.token);
    let title = if link.title.is_empty() {
        what.clone()
    } else {
        link.title.clone()
    };
    let mut said = came_of(&activity, clock);
    said.push(stands(&link, activity.downloads, clock));
    said.retain(|s| !s.is_empty());
    rsx! {
        div { class: if on { "lnk" } else { "lnk ended" },
            div { class: "lnkhead",
                button {
                    class: "lnkmain",
                    "aria-expanded": "{open}",
                    onclick: move |_| open.toggle(),
                    img { class: "lnkicon", src: "{picture}", alt: "" }
                    span { class: "lnktext",
                        span { class: "lnktitle",
                            span { class: "lnkname", title: "{title}", "{title}" }
                            if link.locked() {
                                span { class: "lnklock", role: "img", title: "Has a password", "aria-label": "Has a password",
                                    IconView { icon: LOCK, size: 13.0 }
                                }
                            }
                        }
                        span { class: "lnkabout", "{about(&link, &what)}" }
                        span { class: "lnkstate",
                            for s in said {
                                span { key: "{s}", "{s}" }
                            }
                        }
                    }
                }
                div { class: "lnkacts",
                    if on {
                        CopyLink { url: url.clone(), label: "Copy" }
                        a { class: "primary ghost lnkopen", href: "{url}", target: "_blank", rel: "noopener", "Open" }
                    } else {
                        Forget { space: space.clone(), token: link.token.clone() }
                    }
                    button {
                        class: "lnkdots",
                        title: "More",
                        "aria-label": "More",
                        onclick: move |_| open.toggle(),
                        IconView { icon: icons::MORE, size: 18.0 }
                    }
                }
            }
            if open() {
                LinkMore { space: space.clone(), link: link.clone(), url, on }
                Visits { visits: activity.visits }
            }
        }
    }
}

/// Lets go of a link that ended, and of what came of it.
#[component]
fn Forget(space: String, token: String) -> Element {
    let mut busy = use_signal(|| false);
    let mut failed = use_signal(String::new);
    let forget = move |_: MouseEvent| {
        let (space, token) = (space.clone(), token.clone());
        async move {
            busy.set(true);
            failed.set(String::new());
            if let Err(why) = end(&space, &token, true).await {
                failed.set(why);
            }
            busy.set(false);
        }
    };
    rsx! {
        if !failed().is_empty() {
            span { class: "senderr", role: "alert", "{failed}" }
        }
        button { class: "primary ghost", disabled: busy(), onclick: forget, "Forget" }
    }
}

/// What can be done with a link: change it, send a later version on it,
/// take it back.
#[component]
fn LinkMore(space: String, link: Link, url: String, on: bool) -> Element {
    let sending = use_sending();
    let mut asking = use_signal(|| false);
    let mut busy = use_signal(|| false);
    let mut failed = use_signal(String::new);
    let reg = use_doc(space_doc(&space));
    let legacy = (on && link.old)
        .then(|| projects::share(&reg.loro(), &link.token))
        .flatten();
    let changes = !link.old && link.revoked == 0;
    let versions = on
        && changes
        && link.scope != Scope::Project
        && link.spots().iter().all(|s| is_file(s.name()));
    let take_back = {
        let (space, token) = (space.clone(), link.token.clone());
        move |_: MouseEvent| {
            let (space, token) = (space.clone(), token.clone());
            async move {
                busy.set(true);
                failed.set(String::new());
                if let Err(why) = end(&space, &token, false).await {
                    failed.set(why);
                }
                busy.set(false);
                asking.set(false);
            }
        }
    };
    let (sp, ln) = (space.clone(), link.clone());
    rsx! {
        div { class: "lnkdo",
            if on {
                span { class: "lnkurl", "{url}" }
                a { class: "primary ghost phoneonly", href: "{url}", target: "_blank", rel: "noopener", "Open" }
            }
            if let Some(old) = legacy {
                crate::share_keep::KeepLink { reg,link:old }
            }
            if changes {
                button {
                    class: "primary ghost",
                    onclick: move |_| sending.open(Ask::Change { space: space.clone(), link: link.clone() }),
                    "Change…"
                }
            }
            if versions {
                button {
                    class: "primary ghost",
                    onclick: move |_| sending.open(Ask::Version { space: sp.clone(), link: ln.clone() }),
                    "New version…"
                }
            }
            if on && !asking() {
                button { class: "primary ghost bad", onclick: move |_| asking.set(true), "End link" }
            }
            if on && asking() {
                span { class: "lnkask", "End link?" }
                button { class: "primary ghost bad", disabled: busy(), onclick: take_back, "End link" }
                button { class: "primary ghost", onclick: move |_| asking.set(false), "Keep" }
            }
            if !failed().is_empty() {
                p { class: "senderr", role: "alert", "{failed}" }
            }
        }
    }
}

/// What a link's holders did, the latest first.
#[component]
fn Visits(visits: Vec<Visit>) -> Element {
    const FIRST: usize = 8;
    let mut all = use_signal(|| false);
    let clock = Clock::here();
    let n = if all() { visits.len() } else { FIRST };
    let more = visits.len().saturating_sub(n);
    if visits.is_empty() {
        return rsx! {};
    }
    rsx! {
        ul { class: "lnkdid",
            for v in visits.iter().take(n) {
                li { key: "{v.id}",
                    span { class: "lnkwho", "{did(v)}" }
                    span { class: "lnkwhen", "{clock.at(v.at)}" }
                }
            }
            if more > 0 {
                li {
                    button { class: "lnkrest", onclick: move |_| all.set(true), "{more} more" }
                }
            }
        }
    }
}

// ── in a file's inspector ───────────────────────────────────────────────

/// The links a file or folder is out on. An org's links are its own
/// members' to read, so a project lent by another org has none here.
#[component]
pub fn ItemLinks(space: String, item: Item) -> Element {
    if (use_nav().within)().is_some() {
        return rsx! {};
    }
    rsx! {
        OutOn { space, item }
    }
}

/// The working links an item is out on, newest first.
/// Only a link made for this item can stand in for a new one. A parent
/// folder may offer other files too.
pub fn use_existing(offer: &Offer) -> Option<(Link, String, String)> {
    let doc = use_doc(links_doc(&offer.space));
    let reg = use_doc(space_doc(&offer.space));
    let files = use_doc(files_doc(&offer.space));
    let (d, r, clock) = (doc.loro(), reg.loro(), Clock::here());
    let link = outgoing(&d, &r, &projects::projects(&r))
        .into_iter()
        .find(|l| {
            l.scope == offer.scope
                && works(&d, l, clock.now)
                && if offer.scope == Scope::Project {
                    l.project == offer.project
                } else {
                    l.spots()
                        .into_iter()
                        .any(|s| current_spot(&files.loro(), l, s).as_ref() == Some(&offer.at))
                }
        })?;
    let url = url_of(&d, &offer.space, &link.token);
    let info = came_of(&links::activity(&d, &link.token), clock).join(" · ");
    Some((link, url, info))
}

fn use_links_of(space: &str, item: &Item) -> Vec<Link> {
    let sender = use_sender(space);
    let doc = use_doc(links_doc(space));
    let reg = use_doc(space_doc(space));
    let files = use_doc(files_doc(space));
    let Some(at) = sender.spot(item) else {
        return Vec::new();
    };
    let (d, r, now) = (doc.loro(), reg.loro(), Clock::here().now);
    let projects = projects::projects(&r);
    let kind = (item.kind.id.as_str(), item.kind.parent.as_str());
    outgoing(&d, &r, &projects)
        .into_iter()
        .filter(|l| offers(&files.loro(), l, &at, kind, &projects) && works(&d, l, now))
        .collect()
}

/// A file's notes, which say once what its link leaves out. A project lent
/// by another org has no links here ([`ItemLinks`]).
#[component]
pub fn ItemNotes(
    space: String,
    item: Item,
    target: Target,
    version: String,
    player: Option<String>,
) -> Element {
    if (use_nav().within)().is_some() {
        return rsx! {
            CommentsPanel { target, version, player }
        };
    }
    rsx! {
        NotesOut { space, item, target, version, player }
    }
}

#[component]
fn NotesOut(
    space: String,
    item: Item,
    target: Target,
    version: String,
    player: Option<String>,
) -> Element {
    let on_a_link = use_links_of(&space, &item).iter().any(|l| l.comments);
    rsx! {
        CommentsPanel { target, version, player, on_a_link }
    }
}

/// The links an item is out on, a line each, leading to Links.
#[component]
fn OutOn(space: String, item: Item) -> Element {
    const LINES: usize = 5;
    let nav = use_nav();
    let sending = use_sending();
    let out = use_links_of(&space, &item);
    let (d, clock) = (use_doc(links_doc(&space)).loro(), Clock::here());
    if out.is_empty() {
        return rsx! {};
    }
    let go = move |token: Option<String>| {
        let mut shown = sending.shown;
        shown.set(token);
        nav.go(Place::Links);
    };
    let rest = out.len().saturating_sub(LINES);
    rsx! {
        section { class: "isec outs",
            for l in out.iter().take(LINES) {
                {
                    let token = l.token.clone();
                    let line = sent(l, &links::activity(&d, &l.token), clock);
                    rsx! {
                        button { key: "{l.token}", class: "outline", title: "{l.title}", onclick: move |_| go(Some(token.clone())), "{line}" }
                    }
                }
            }
            if rest > 0 {
                button { class: "outline", onclick: move |_| go(None), "{rest} more" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_spine::recur;

    const HOUR: i64 = 3_600_000;

    fn on(day: &str, hour: i64, minute: i64) -> i64 {
        recur::days(day).unwrap() * DAY + hour * HOUR + minute * 60_000
    }

    fn clock() -> Clock {
        Clock {
            now: on("2026-12-29", 15, 0),
            west: |_| 0,
        }
    }

    fn mix() -> Link {
        Link {
            token: "0123456789abcdef".into(),
            scope: Scope::Path,
            at: Spot {
                location: "desk".into(),
                path: "Songs/Mix v1.wav".into(),
            },
            title: "Mix v1".into(),
            to: "Dana".into(),
            ..Link::default()
        }
    }

    fn visit(what: What, path: &str, name: &str, done: bool) -> Visit {
        Visit {
            id: "a".into(),
            at: 1,
            what,
            path: path.into(),
            visitor: String::new(),
            name: name.into(),
            done,
        }
    }

    #[test]
    fn times_are_said_from_today() {
        let c = clock();
        assert_eq!(c.at(on("2026-12-29", 14, 2)), "today 14:02");
        assert_eq!(c.at(on("2026-12-28", 9, 5)), "yesterday 09:05");
        assert_eq!(c.at(on("2026-12-03", 14, 2)), "3 Dec 14:02");
        assert_eq!(c.date(on("2027-01-12", 23, 59)), "12 Jan");
        assert_eq!(c.date(on("2024-12-03", 1, 0)), "3 Dec 2024");
    }

    #[test]
    fn days_are_the_persons_own() {
        let c = Clock {
            now: on("2026-12-29", 15, 0),
            west: |_| 5 * HOUR,
        };
        assert_eq!(c.at(on("2026-12-29", 2, 0)), "yesterday 21:00");
        let day = recur::days("2027-01-12").unwrap();
        let end = c.day_end(day);
        assert_eq!((c.day(end), c.day(end + 1)), (day, day + 1));
        assert_eq!(c.date(end), "12 Jan");
    }

    #[test]
    fn a_row_says_what_came_of_the_link() {
        let mut a = Activity::default();
        assert_eq!(came_of(&a, clock()), ["Not opened yet"]);
        a.opens = 3;
        a.last_open = on("2026-12-29", 14, 2);
        a.last_by = "Dana".into();
        assert_eq!(
            came_of(&a, clock()),
            ["Opened 3 times · today 14:02 · Dana"]
        );
        a.downloads = 1;
        a.last_download = on("2026-12-03", 14, 2);
        assert_eq!(came_of(&a, clock())[1], "Downloaded once · 3 Dec 14:02");
        assert_eq!(sent(&mix(), &a, clock()), "Sent to Dana · opened today");
        assert_eq!(
            sent(&Link::default(), &Activity::default(), clock()),
            "Sent · not opened yet"
        );
    }

    #[test]
    fn a_row_says_how_long_it_goes_on_or_how_it_ended() {
        let c = clock();
        let mut l = mix();
        assert_eq!(stands(&l, 0, c), "");
        l.expires = on("2027-01-12", 23, 59);
        assert_eq!(stands(&l, 0, c), "until 12 Jan");
        l.limit = 5;
        assert_eq!(stands(&l, 4, c), "until 12 Jan · 1 download left");
        assert_eq!(stands(&l, 5, c), "All downloads used");
        l.expires = on("2026-12-12", 23, 59);
        assert_eq!(stands(&l, 0, c), "Expired 12 Dec");
        l.revoked = on("2026-12-28", 8, 0);
        assert_eq!(stands(&l, 0, c), "Taken back yesterday");
    }

    #[test]
    fn a_row_names_the_recipient_the_file_and_its_version() {
        let mut l = mix();
        let names = Names {
            projects: Vec::new(),
            locations: Vec::new(),
        };
        assert_eq!(about(&l, &names.what(&l)), "For Dana · Mix v1.wav");
        l.versions.push(Spot {
            location: "desk".into(),
            path: "Songs/Mix v2.wav".into(),
        });
        assert_eq!(
            about(&l, &names.what(&l)),
            "For Dana · Mix v2.wav · version 2"
        );
        l.to.clear();
        l.versions.clear();
        assert_eq!(about(&l, &names.what(&l)), "Mix v1.wav");
    }

    #[test]
    fn a_visit_says_who_did_what() {
        let file = "Mixes/Mix v2.wav";
        for (what, name, done, line) in [
            (What::Open, "", true, "Someone opened it"),
            (What::Play, "Dana", true, "Dana played Mix v2.wav"),
            (What::File, "Dana", true, "Dana downloaded Mix v2.wav"),
            (
                What::File,
                "Dana",
                false,
                "Dana began to download Mix v2.wav",
            ),
            (What::Approved, "Dana", true, "Dana approved Mix v2.wav"),
            (
                What::Changes,
                "Dana",
                true,
                "Dana asked for changes to Mix v2.wav",
            ),
        ] {
            assert_eq!(did(&visit(what, file, name, done)), line);
        }
        assert_eq!(
            did(&visit(What::Note, "", "", true)),
            "Someone wrote a note on it"
        );
    }

    #[test]
    fn a_projects_links_come_from_both_documents_newest_first() {
        let (doc, reg) = (LoroDoc::new(), LoroDoc::new());
        let p = projects::add_project(&reg, "Night Drive", "MusicRecording").unwrap();
        let old = "fedcba9876543210";
        projects::add_share(&reg, old, &p, &["audio".into()], "Sam").unwrap();
        let mut new = mix();
        new.created = i64::MAX;
        links::put(&doc, &new).unwrap();
        let names = Names::read(&reg);
        let all = outgoing(&doc, &reg, &names.projects);
        assert_eq!(all.len(), 2);
        assert_eq!(
            (all[0].token.as_str(), all[0].old),
            (new.token.as_str(), false)
        );
        assert_eq!((all[1].token.as_str(), all[1].old), (old, true));
        assert_eq!(names.what(&all[1]), "Night Drive · only audio");
        links::take_back(&doc, &new.token, 5).unwrap();
        let (working, ended) = sorted_out(&doc, outgoing(&doc, &reg, &names.projects), clock().now);
        assert_eq!((working.len(), ended.len()), (1, 1));
        assert_eq!(ended[0].token, new.token);
    }

    #[test]
    fn a_file_is_out_by_itself_by_its_folder_or_by_its_project() {
        let reg = LoroDoc::new();
        let p = projects::add_project(&reg, "Night Drive", "MusicRecording").unwrap();
        projects::add_part(&reg, &p, "Mixes", "desk", "Songs").unwrap();
        let all = projects::projects(&reg);
        let at = mix().at;
        let audio = ("audio", "");
        assert!(offers(&LoroDoc::new(), &mix(), &at, audio, &all));
        let mut folder = mix();
        folder.at.path = "Songs".into();
        assert!(offers(&LoroDoc::new(), &folder, &at, audio, &all));
        folder.at.path = "Song".into();
        assert!(!offers(&LoroDoc::new(), &folder, &at, audio, &all));
        folder.at = Spot {
            location: "laptop".into(),
            path: "Songs".into(),
        };
        assert!(!offers(&LoroDoc::new(), &folder, &at, audio, &all));
        let mut project = Link {
            project: p,
            ..Link::default()
        };
        assert!(offers(&LoroDoc::new(), &project, &at, audio, &all));
        project.kinds = vec!["video".into()];
        assert!(!offers(&LoroDoc::new(), &project, &at, audio, &all));
    }

    #[test]
    fn links_are_found_by_title_recipient_or_file() {
        let l = mix();
        for q in ["", " mix ", "dana", "V1.WAV"] {
            assert!(found(&l, "Mix v1.wav", q), "{q}");
        }
        assert!(!found(&l, "Mix v1.wav", "master"));
    }

    #[test]
    fn an_address_is_made_whole() {
        assert_eq!(
            whole_address(" drive.example.com/links ").as_deref(),
            Some("https://drive.example.com")
        );
        assert_eq!(
            whole_address("http://10.0.0.2:8096").as_deref(),
            Some("http://10.0.0.2:8096")
        );
        for bad in ["", "https://", "ftp://x.example", "not an address"] {
            assert_eq!(whole_address(bad), None, "{bad}");
        }
    }
}
