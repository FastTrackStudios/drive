//! What a search or a tag finds: each file once, however many copies of it
//! there are, said so that two alike can be told apart (its folder, its
//! computer, the words that matched), and how many things a tag is on.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use dioxus::prelude::*;
use drive_dioxus::{Doc, Status, use_doc, use_docs, use_drive};
use drive_files::{files_doc, projects, space, space_doc, tree};
use drive_spine as spine;
use drive_spine::kinds::Kinds;
use drive_spine::tags::query::{self, Expr, Search, Special, Subject, Term};
use drive_spine::tags::{self, Library, OnTarget, Target};
use loro::LoroDoc;
use serde_json::Value;

use crate::browser::{
    Item, Items, Place, Src, app_label, enc, hit_item, icon, online, tree_item, use_nav,
};
use crate::common::{Failed, Nothing, Waiting, ask, counted, number};
use crate::tags::target_of;

/// Files asked for by name in one go.
const BY_NAME: usize = 500;
/// The most copies one answer holds.
const COPIES: usize = 1000;
/// Tagged files asked for in one go: room for five copies of each.
const BY_CONTENT: usize = 200;

// ── a file once ─────────────────────────────────────────────────────────

/// When two copies are one file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Same {
    /// The same bytes under the same name (a search: a file found by two
    /// names is shown by both).
    Named,
    /// The same thing a tag is on, whatever its copies are called.
    Tagged,
}

/// What a copy has in common with the others of its file (nothing: it is
/// on its own).
fn sameness(i: &Item, same: Same) -> Vec<String> {
    if i.dir {
        return Vec::new();
    }
    let name = match same {
        Same::Named => i.name.to_lowercase(),
        Same::Tagged => String::new(),
    };
    match &i.src {
        Src::Tree { hash, .. } if !hash.is_empty() => vec![format!("h{hash}/{name}")],
        Src::Index { sampled, .. } if !sampled.is_empty() => {
            // A copy the server keeps is known by the Drive's own hash too.
            let kept = i.available.iter().filter(|_| same == Same::Named);
            std::iter::once(format!("c{sampled}/{name}"))
                .chain(kept.map(|h| format!("h{h}/{name}")))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Which copy stands for the file: one that can be opened now, then the
/// Drive's own, then always the same one.
fn stands_for(a: &Item, b: &Item) -> bool {
    let rank = |i: &Item| {
        (
            !(i.online || i.available.is_some()),
            !matches!(i.src, Src::Tree { .. }),
        )
    };
    (rank(a), &a.at) < (rank(b), &b.at)
}

/// Each file once: its copies become one item that counts its places.
pub fn once(items: Vec<Item>, same: Same) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::new();
    let mut places: Vec<usize> = Vec::new();
    let mut found: HashMap<String, usize> = HashMap::new();
    // Copies known both by what they hold and by the Drive's hash go
    // first: they tie the others together.
    let (ties, rest): (Vec<Item>, Vec<Item>) =
        items.into_iter().partition(|i| sameness(i, same).len() > 1);
    for i in ties.into_iter().chain(rest) {
        let keys = sameness(&i, same);
        let n = match keys.iter().find_map(|k| found.get(k).copied()) {
            Some(n) => {
                let copies = out[n].copies.max(i.copies);
                if stands_for(&i, &out[n]) {
                    out[n] = i;
                }
                out[n].copies = copies;
                places[n] += 1;
                n
            }
            None => {
                out.push(i);
                places.push(1);
                out.len() - 1
            }
        };
        for k in keys {
            found.insert(k, n);
        }
    }
    for (i, places) in out.iter_mut().zip(places) {
        // One found once keeps what it says of itself: a file still on its
        // way to the Drive has no copy yet.
        if places > 1 {
            i.copies = i.copies.max(places);
        }
    }
    out
}

/// Where an item is, the part that tells it from its likes first: its
/// folder, its computer, and in how many places the file is.
pub fn place_line(i: &Item) -> String {
    let mut at = i.at.split(" · ").flat_map(|p| p.split(" › "));
    let holder = at.next().unwrap_or_default().to_string();
    let folder = match &i.src {
        Src::Index { path, .. } => match path.rsplit_once('/') {
            Some((up, _)) => up.rsplit('/').next().unwrap_or(up).to_string(),
            // At the top of what is shared: what that is called.
            None => at.next().unwrap_or_default().to_string(),
        },
        // `Drive · /Songs/Harbor`; nothing for the top of the Drive.
        Src::Tree { .. } => {
            let way = i.at.split_once(" · ").map_or("", |(_, way)| way);
            way.rsplit(['/', '›'])
                .next()
                .unwrap_or(way)
                .trim()
                .to_string()
        }
        _ => return i.at.clone(),
    };
    let mut parts = Vec::new();
    if !folder.is_empty() && folder != holder {
        parts.push(folder);
    }
    parts.push(holder);
    if i.copies > 1 && !i.dir {
        parts.push(format!("{} places", i.copies));
    }
    parts.join(" · ")
}

// ── the words that matched ──────────────────────────────────────────────

/// The words looked for, for the names under a results page.
#[derive(Clone, Copy)]
struct Looked(Signal<Vec<String>>);

/// What was looked for on this page (nothing on any other).
fn looked() -> Vec<String> {
    try_consume_context::<Looked>()
        .map(|w| (w.0)())
        .unwrap_or_default()
}

/// Whether what was looked for is in `text`.
pub fn hits(text: &str) -> bool {
    marked(text, &looked()).iter().any(|(hit, _)| *hit)
}

/// A name with what was looked for marked in it.
#[component]
pub fn Marked(text: String) -> Element {
    let words = looked();
    let parts = marked(&text, &words);
    if parts.len() < 2 && parts.first().is_none_or(|(hit, _)| !hit) {
        return rsx! { "{text}" };
    }
    rsx! {
        for (i , (hit , part)) in parts.into_iter().enumerate() {
            span { key: "{i}", class: if hit { "hit" } else { "" }, "{part}" }
        }
    }
}

/// `text` cut where `words` begin and end in it (any case), each piece with
/// whether it matched. A match far into a long name is brought forward, the
/// middle before it left out, so it is seen.
fn marked(text: &str, words: &[String]) -> Vec<(bool, String)> {
    const SEEN: usize = 26;
    const KEPT: usize = 12;
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let mut chars: Vec<(bool, char)> = text.chars().map(|c| (false, c)).collect();
    let folded: Vec<char> = text.chars().map(lower).collect();
    for w in words {
        let w: Vec<char> = w.chars().map(lower).collect();
        if w.is_empty() || w.len() > folded.len() {
            continue;
        }
        for at in 0..=folded.len() - w.len() {
            if folded[at..at + w.len()] == w[..] {
                chars[at..at + w.len()].iter_mut().for_each(|c| c.0 = true);
            }
        }
    }
    if let Some(first) = chars.iter().position(|c| c.0).filter(|at| *at > SEEN) {
        drop(chars.splice(KEPT..first - 4, [(false, '…')]));
    }
    let mut parts: Vec<(bool, String)> = Vec::new();
    for (hit, c) in chars {
        match parts.last_mut() {
            Some((h, s)) if *h == hit => s.push(c),
            _ => parts.push((hit, c.to_string())),
        }
    }
    parts
}

// ── how many a tag is on ────────────────────────────────────────────────

/// What tells whether a tagged thing is still there.
struct There {
    files: Option<LoroDoc>,
    locations: Option<Vec<String>>,
    projects: Option<Vec<String>>,
}

impl There {
    /// The documents as they are; one that has not come in yet hides
    /// nothing.
    fn of(files: &Doc, reg: &Doc, offline: bool) -> There {
        let r = arrived(reg, offline).then(|| reg.loro());
        There {
            files: arrived(files, offline).then(|| files.loro()),
            locations: r
                .as_ref()
                .map(|r| space::locations(r).into_iter().map(|l| l.id).collect()),
            projects: r
                .as_ref()
                .map(|r| projects::projects(r).into_iter().map(|p| p.id).collect()),
        }
    }

    /// The one thing a tag's page lists for `target`; `None`: it is gone.
    /// Two entries of the Drive with the same bytes are one.
    fn thing(&self, target: &Target) -> Option<String> {
        let in_list = |all: &Option<Vec<String>>, id: &String| {
            all.as_ref().is_none_or(|all| all.contains(id))
        };
        let there = match target {
            Target::File(id) => {
                let Some(f) = &self.files else {
                    return Some(target.key());
                };
                let e = tree::entry(f, tree::parse_id(id)?)?;
                if tree::in_trash(f, e.id) {
                    return None;
                }
                if !e.dir && !e.hash.is_empty() {
                    return Some(format!("h{}", e.hash));
                }
                true
            }
            Target::Folder { location, .. } => in_list(&self.locations, location),
            Target::Project(id) => in_list(&self.projects, id),
            Target::Content(_) | Target::Doc(_) => true,
        };
        there.then(|| target.key())
    }
}

/// How many things carry each tag, or one under it: as many as its page
/// lists, so the page, the tag list and the sidebar say one number.
fn counts(lib: &Library, there: &There) -> HashMap<String, usize> {
    let hidden: HashSet<String> = lib
        .all()
        .into_iter()
        .filter(|t| t.hidden)
        .flat_map(|t| lib.descendants(&t.id))
        .collect();
    let mut on: HashMap<String, HashSet<String>> = HashMap::new();
    for (target, tagged) in lib.targets() {
        let Some(thing) = there.thing(&target) else {
            continue;
        };
        let above: Vec<(bool, BTreeSet<String>)> = tagged
            .tags
            .iter()
            .map(|a| (hidden.contains(&a.tag), lib.ancestors(&a.tag)))
            .collect();
        for tag in above.iter().flat_map(|(_, up)| up) {
            // A hidden tag keeps a thing off the pages of its other tags.
            if above.iter().all(|(hides, up)| !hides || up.contains(tag)) {
                on.entry(tag.clone()).or_default().insert(thing.clone());
            }
        }
    }
    on.into_iter()
        .map(|(t, things)| (t, things.len()))
        .collect()
}

/// What tag counts were made from: the space, whether the server was out of
/// reach, and the documents as they were.
type CountedFrom = (String, bool, [u64; 3]);

/// How many things carry each tag, by its id.
pub type Counts = Rc<HashMap<String, usize>>;

/// [`counts`] of a space's tags, live. Made again only when what they come
/// from changed, not at every key typed beside them.
pub fn use_tag_counts(space: &str, lib: &Library) -> Counts {
    let doc = use_doc(tags::tags_doc(space));
    let files = use_doc(files_doc(space));
    let reg = use_doc(space_doc(space));
    let offline = use_offline();
    let last = use_hook(|| Rc::new(RefCell::new(None::<(CountedFrom, Counts)>)));
    let from: CountedFrom = (
        space.to_string(),
        offline,
        [doc.rev(), files.rev(), reg.rev()],
    );
    let kept = last.borrow().as_ref().filter(|l| l.0 == from).cloned();
    if let Some((_, made)) = kept {
        return made;
    }
    let made = Rc::new(counts(lib, &There::of(&files, &reg, offline)));
    *last.borrow_mut() = Some((from, made.clone()));
    made
}

// ── the search as typed ─────────────────────────────────────────────────

/// The search in words: what cannot be read as one with operators (half
/// typed, a lone bracket in a name) is looked for word by word.
fn understood(q: &str, lib: &Library) -> Option<Search> {
    match Search::new(q, lib) {
        Ok(s) => s,
        Err(_) => {
            let bare = q.replace(['"', '(', ')'], " ");
            let is_word = |w: &&str| !matches!(w.to_lowercase().as_str(), "and" | "or" | "not");
            let mut words: Vec<&str> = bare.split_whitespace().filter(is_word).collect();
            if words.is_empty() {
                // Nothing but operators: names can hold those too.
                words = bare.split_whitespace().collect();
            }
            let quoted: Vec<String> = words.iter().map(|w| format!("\"{w}\"")).collect();
            Search::new(&quoted.join(" "), lib).ok().flatten()
        }
    }
}

/// One part of a search that is more than names, shown as a chip.
#[derive(Clone, Debug, PartialEq)]
struct Part {
    /// As it was typed (to take it out again).
    typed: String,
    says: String,
    /// The tag it names.
    tag: Option<String>,
    /// Things with it are left out.
    not: bool,
}

/// The search's parts, in order.
fn parts_of(e: &Expr, lib: &Library, not: bool, out: &mut Vec<Part>) {
    let term = match e {
        Expr::And(v) | Expr::Or(v) => {
            v.iter().for_each(|x| parts_of(x, lib, not, out));
            return;
        }
        Expr::Not(x) => return parts_of(x, lib, !not, out),
        Expr::Term(t) => t,
    };
    let mut tag = None;
    let (typed, says) = match term {
        Term::Word(w) | Term::Tag(w) => {
            let ids = lib.resolve(w);
            tag = ids.first().cloned();
            let says = match (&ids[..], term) {
                ([one], _) => lib.label(one),
                (_, Term::Word(_)) => format!("“{w}”"),
                _ => w.clone(),
            };
            let key = if matches!(term, Term::Tag(_)) {
                "tag:"
            } else {
                ""
            };
            (format!("{key}{w}"), says)
        }
        Term::Name(w) => (format!("name:{w}"), format!("“{w}”")),
        Term::Path(p) => (format!("path:{p}"), format!("in {p}")),
        Term::Kind(k) => (format!("kind:{k}"), k.clone()),
        Term::Special(Special::Untagged) => ("special:untagged".into(), "Without tags".into()),
        Term::Special(Special::Empty) => ("special:empty".into(), "Without tags or fields".into()),
        Term::Field { name, value } => (
            format!("{}:{value}", name.replace(' ', "_")),
            format!("{name}: {value}"),
        ),
    };
    out.push(Part {
        typed,
        says,
        tag,
        not,
    });
}

/// `q` without one of its parts, and without the AND, OR or NOT that was
/// about it.
fn without(q: &str, typed: &str) -> String {
    let bare = |w: &str| w.replace('"', "").to_lowercase();
    let is = |w: &str, op: &str| w.eq_ignore_ascii_case(op);
    // With a quote still open each word stands alone, as in [`understood`].
    let open = !q.matches('"').count().is_multiple_of(2);
    let q = if open {
        q.replace('"', " ")
    } else {
        q.to_string()
    };
    let mut words: Vec<String> = Vec::new();
    let (mut word, mut quoted) = (String::new(), false);
    for c in q.chars().chain([' ']) {
        if c == '"' {
            quoted = !quoted;
        }
        if !c.is_whitespace() || quoted {
            word.push(c);
        } else if !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
    }
    if let Some(n) = words.iter().position(|w| bare(w) == bare(typed)) {
        words.remove(n);
        if n > 0 && is(&words[n - 1], "not") {
            words.remove(n - 1);
        }
    }
    let joins = |w: &String| is(w, "and") || is(w, "or");
    let mut out: Vec<String> = Vec::new();
    for w in words {
        if !(joins(&w) && out.last().is_none_or(joins)) {
            out.push(w);
        }
    }
    while out.last().is_some_and(joins) {
        out.pop();
    }
    out.join(" ")
}

// ── what the server is asked ────────────────────────────────────────────

/// What to ask the server for: lists by name or kind, and the files tagged,
/// by what they hold.
#[derive(Clone, Debug, Default, PartialEq)]
struct Asked {
    space: String,
    lists: Vec<String>,
    contents: Vec<String>,
}

/// Its answer, and what to: an older one is not taken for this one's.
#[derive(Clone, Debug, PartialEq)]
struct Answer {
    to: Asked,
    /// `None`: it did not answer.
    hits: Option<Vec<Value>>,
    /// There are more than it sent.
    more: bool,
}

/// What a search or a tag needs from the server.
fn asked(space: &str, wanted: &Wanted, search: &Search, lib: &Library, kinds: &Kinds) -> Asked {
    let hints = search.hints();
    let mut asked = Asked {
        space: space.to_string(),
        ..Asked::default()
    };
    if search.is_plain() {
        // One list of the names holding every word.
        let words = enc(&hints.words.join(" "));
        asked.lists.push(format!("q={words}&limit={BY_NAME}"));
        return asked;
    }
    if hints.tagged {
        let targets = match wanted {
            Wanted::Tag(id) => lib.tagged(id),
            Wanted::Text(_) => lib.targets().map(|(target, _)| target).collect(),
        };
        asked.contents = targets
            .into_iter()
            .filter_map(|target| match target {
                Target::Content(hash)
                    if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) =>
                {
                    Some(hash)
                }
                _ => None,
            })
            .collect();
        asked.contents.sort_unstable();
        asked.contents.dedup();
    }
    for w in hints.words {
        asked.lists.push(format!("q={}&limit={BY_NAME}", enc(&w)));
    }
    for k in hints.kinds {
        let exts = query::kind_extensions(kinds, &k).join(",");
        if !exts.is_empty() {
            asked
                .lists
                .push(format!("exts={}&limit={BY_NAME}", enc(&exts)));
        }
    }
    asked
}

fn results_of(v: Value) -> Vec<Value> {
    match v {
        Value::Object(mut o) => match o.remove("results") {
            Some(Value::Array(list)) => list,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// The server's answer (`None`: it did not give all of it), and whether
/// there are more than it sent.
async fn answer(to: &Asked) -> (Option<Vec<Value>>, bool) {
    let url = format!("/search?space={}", enc(&to.space));
    let mut hits = Vec::new();
    let mut more = false;
    let mut silent = false;
    let mut wanted: Vec<&[String]> = to.contents.chunks(BY_CONTENT).collect();
    while let Some(some) = wanted.pop() {
        match post_search(&url, some).await {
            Some(v) => {
                let found = results_of(v);
                if found.len() >= COPIES && some.len() > 1 {
                    // It is full, some may be missing: fewer at a time.
                    let (a, b) = some.split_at(some.len() / 2);
                    wanted.extend([a, b]);
                } else {
                    hits.extend(found);
                }
            }
            None => silent = true,
        }
    }
    for list in &to.lists {
        match ask::<Value>(format!("{url}&{list}")).await {
            Some(v) => {
                let found = results_of(v);
                more |= found.len() >= BY_NAME;
                hits.extend(found);
            }
            None => silent = true,
        }
    }
    ((!silent).then_some(hits), more)
}

/// Every copy of these contents: they go in the body, a tag can be on more
/// files than an address can name.
async fn post_search(url: &str, sampled: &[String]) -> Option<Value> {
    let body = serde_json::json!({ "sampled": sampled, "limit": COPIES }).to_string();
    let (status, bytes) = crate::host::request(
        "POST",
        url,
        Some("application/json"),
        Some(body.into_bytes()),
    )
    .await?;
    if !(200..300).contains(&status) {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

// ── the page ────────────────────────────────────────────────────────────

/// What the results are of.
#[derive(Clone, Debug, PartialEq)]
pub enum Wanted {
    /// The search box's text.
    Text(String),
    /// A tag and everything under it.
    Tag(String),
}

/// The search box: plain words search names as always; a search that
/// names a tag or uses the language (AND/OR/NOT, brackets, path:, kind:,
/// special:, a field) runs as a tag search.
#[component]
pub fn SearchView(space: String, q: String) -> Element {
    rsx! {
        Results { space, wanted: Wanted::Text(q) }
    }
}

/// Everything tagged with a tag, or a tag under it.
#[component]
pub fn TagView(space: String, id: String) -> Element {
    rsx! {
        Results { key: "{id}", space, wanted: Wanted::Tag(id) }
    }
}

/// Whether the server is out of reach now.
pub fn use_offline() -> bool {
    (use_drive().status)() == Status::Offline
}

/// Whether a document can be believed when it holds nothing: the server's
/// is here, or the server is away and this device's own copy is all there
/// is.
pub fn arrived(doc: &Doc, offline: bool) -> bool {
    doc.synced() || (offline && doc.restored())
}

/// A folder of a computer that carries a tag.
fn folder_item(
    location: &str,
    path: &str,
    reg: &LoroDoc,
    up: &[String],
    kinds: &Kinds,
) -> Option<Item> {
    let l = space::locations(reg)
        .into_iter()
        .find(|l| l.id == location)?;
    let device = space::devices(reg).into_iter().find(|d| d.id == l.device);
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    Some(Item {
        name: if name.is_empty() {
            l.name.clone()
        } else {
            name.to_string()
        },
        dir: true,
        size: 0,
        mtime: 0,
        kind: kinds.of_file(name, true).clone(),
        src: Src::Index {
            location: location.to_string(),
            path: path.to_string(),
            sampled: String::new(),
        },
        at: format!(
            "{} · {} · /{folder}",
            match device {
                Some(d) => d.name,
                None if l.device.is_empty() => "The owner's computer".to_string(),
                None => l.device.clone(),
            },
            l.name
        ),
        online: space::location_online(reg, &l, up),
        copies: 1,
        kept: None,
        available: None,
    })
}

#[component]
fn Results(space: String, wanted: Wanted) -> Element {
    let mut nav = use_nav();
    let doc = use_doc(tags::tags_doc(&space));
    let spine_doc = use_doc(spine::SPINE);
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let docs = use_docs("");
    let offline = use_offline();
    let lib = Library::load(&doc.loro());
    let kinds = Kinds::load(&spine_doc.loro());
    let search = match &wanted {
        Wanted::Text(q) => understood(q, &lib),
        Wanted::Tag(id) => Some(Search::for_tag(id, &lib)),
    };
    let to = search
        .as_ref()
        .map(|s| asked(&space, &wanted, s, &lib, &kinds))
        .unwrap_or_default();
    let mut rows = use_resource(use_reactive!(|to| async move {
        let (hits, more) = answer(&to).await;
        Answer { to, hits, more }
    }));
    let got = rows().filter(|a| a.to == to);
    let silent = got.as_ref().is_some_and(|a| a.hits.is_none());
    let more = got.as_ref().is_some_and(|a| a.more);
    let busy = got.is_none() || [&doc, &files, &reg].iter().any(|d| !arrived(d, offline));

    // What is marked in the names below.
    let look = match (&wanted, &search) {
        (Wanted::Text(_), Some(s)) => s.hints().words,
        _ => Vec::new(),
    };
    let mut looked = use_context_provider(|| Looked(Signal::new(Vec::new()))).0;
    if *looked.peek() != look {
        looked.set(look);
    }

    let f = files.loro();
    let r = reg.loro();
    let up = online(&reg);
    let mut items: Vec<Item> = Vec::new();
    let mut in_projects: Vec<(String, String)> = Vec::new();
    if let Some(s) = &search {
        let on_item = |item: &Item| target_of(item).map(|t| lib.on(&t)).unwrap_or_default();
        let fits = |item: &Item, path: &str, on: &OnTarget| {
            let words = query::kind_words(&kinds, &item.kind);
            s.matches(&Subject {
                name: &item.name,
                path,
                kinds: &words,
                on,
            })
        };
        // A tag's page starts from what carries it; a search looks at
        // every file of the Drive too.
        if matches!(wanted, Wanted::Text(_)) {
            for (path, e) in tree::files(&f) {
                if tree::in_trash(&f, e.id) {
                    continue;
                }
                let it = tree_item(&e, &path, &r, &up, &kinds);
                if fits(&it, &path, &on_item(&it)) {
                    items.push(it);
                }
            }
        }
        // The last answer's copies stay while the next is on its way, as
        // far as they still match.
        let mut seen = HashSet::new();
        for h in rows().and_then(|a| a.hits).unwrap_or_default() {
            let it = hit_item(&h, &kinds);
            let Src::Index { location, path, .. } = &it.src else {
                continue;
            };
            let path = path.clone();
            if seen.insert(format!("{location}/{path}")) && fits(&it, &path, &on_item(&it)) {
                items.push(it);
            }
        }
        let all_projects = projects::projects(&r);
        let all_docs = docs();
        for (target, on) in lib.targets() {
            match target {
                Target::File(id) => {
                    let Some(e) = tree::parse_id(&id).and_then(|id| tree::entry(&f, id)) else {
                        continue;
                    };
                    // A search has the Drive's files already, not its folders.
                    if (!e.dir && matches!(wanted, Wanted::Text(_))) || tree::in_trash(&f, e.id) {
                        continue;
                    }
                    let path = tree::path_of(&f, e.id);
                    let it = tree_item(&e, &path, &r, &up, &kinds);
                    if fits(&it, &path, on) {
                        items.push(it);
                    }
                }
                Target::Folder { location, path } => {
                    if let Some(it) = folder_item(&location, &path, &r, &up, &kinds)
                        && fits(&it, &path, on)
                    {
                        items.retain(|i| i.key() != it.key());
                        items.push(it);
                    }
                }
                Target::Doc(id) => {
                    let kind = kinds.of_doc(&id).clone();
                    let info = all_docs.iter().find(|d| d.id == id);
                    let it = Item {
                        name: if kind.doc_prefix.is_empty() {
                            id.clone()
                        } else {
                            id.trim_start_matches(&kind.doc_prefix).replace('-', " ")
                        },
                        dir: false,
                        size: info.map_or(0, |i| i.bytes),
                        mtime: 0,
                        at: app_label(&kind.app),
                        online: true,
                        copies: 1,
                        kept: None,
                        available: None,
                        src: Src::Doc {
                            id: id.clone(),
                            peers: info.map_or(0, |i| i.peers),
                        },
                        kind,
                    };
                    if fits(&it, &id, on) {
                        items.push(it);
                    }
                }
                Target::Project(id) => {
                    if let Some(p) = all_projects.iter().find(|p| p.id == id)
                        && s.matches(&Subject {
                            name: &p.name,
                            path: &p.name,
                            kinds: &[],
                            on,
                        })
                    {
                        in_projects.push((p.id.clone(), p.name.clone()));
                    }
                }
                Target::Content(_) => {}
            }
        }
    }
    let same = match &wanted {
        Wanted::Text(_) => Same::Named,
        Wanted::Tag(_) => Same::Tagged,
    };
    let items = once(items, same);
    let n = items.len() + in_projects.len();
    let nothing = n == 0;

    // A tag says the number the sidebar and the tag list say; what of it no
    // computer has now is told below the list.
    let carried = match &wanted {
        Wanted::Tag(id) => counts(&lib, &There::of(&files, &reg, offline))
            .get(id)
            .copied()
            .unwrap_or(0),
        Wanted::Text(_) => n,
    };
    let away = carried.saturating_sub(n);
    let only_files = in_projects.is_empty()
        && items
            .iter()
            .all(|i| !i.dir && !matches!(i.src, Src::Doc { .. }));
    let count = match &wanted {
        Wanted::Tag(_) if only_files => counted(carried, "file"),
        Wanted::Tag(_) => counted(carried, "item"),
        Wanted::Text(_) => format!("{}{} found", number(n), if more { "+" } else { "" }),
    };

    if let Wanted::Tag(id) = &wanted
        && lib.get(id).is_none()
    {
        return rsx! {
            if arrived(&doc, offline) {
                Nothing { icon: "Collection", words: "This tag was deleted",
                    button { class: "primary ghost", onclick: move |_| nav.go(Place::Tags), "All tags" }
                }
            } else {
                div { class: "pane wide", Waiting {} }
            }
        };
    }
    let empty = match &wanted {
        Wanted::Text(q) if search.as_ref().is_none_or(Search::is_plain) => {
            format!("Nothing named “{}”", q.trim())
        }
        Wanted::Text(_) => "Nothing found".to_string(),
        Wanted::Tag(_) if away > 0 => format!(
            "{} with this tag, on no computer now",
            counted(away, "file")
        ),
        Wanted::Tag(_) => "No files with this tag".to_string(),
    };
    let is_search = matches!(wanted, Wanted::Text(_));
    let picture = if is_search { "Search" } else { "Collection" };
    rsx! {
        div { class: "viewhead resultshead",
            div { class: "kindtitle",
                match &wanted {
                    Wanted::Tag(id) => rsx! {
                        TagTitle { lib: lib.clone(), id: id.clone() }
                    },
                    Wanted::Text(q) => rsx! {
                        SearchTitle { q: q.clone(), lib: lib.clone() }
                    },
                }
                if !busy && !(silent && nothing) {
                    span { class: "count", role: "status", "{count}" }
                }
                if is_search {
                    button { class: "clearsearch", onclick: move |_| nav.query.set(String::new()), "Clear" }
                }
            }
            if !in_projects.is_empty() {
                div { class: "tagprojects",
                    for (id , name) in in_projects {
                        button {
                            key: "{id}",
                            class: "projectchip",
                            onclick: move |_| nav.go(Place::Project(id.clone())),
                            img { src: icon("Package"), alt: "" }
                            "{name}"
                        }
                    }
                }
            }
        }
        if silent && !nothing {
            div { class: "partial", role: "alert",
                span { "Drive isn't answering. Some files are missing here." }
                button { class: "primary ghost small", onclick: move |_| rows.restart(), "Try again" }
            }
        }
        if !items.is_empty() {
            Items { items, show_at: true, empty: "", loading: false }
            if away > 0 && !busy && !silent {
                p { class: "awayline", "{number(away)} more on no computer now" }
            }
        } else if busy {
            div { class: "pane wide", Waiting {} }
        } else if nothing && silent {
            Failed { words: "Drive isn't answering.", on_again: move |()| rows.restart() }
        } else if nothing {
            Nothing { icon: picture, words: empty,
                if is_search {
                    button { class: "primary ghost", onclick: move |_| nav.query.set(String::new()), "Clear search" }
                }
            }
        }
    }
}

/// A tag's name over its files, and the tags above and under it.
#[component]
fn TagTitle(lib: Library, id: String) -> Element {
    let nav = use_nav();
    let Some(t) = lib.get(&id).cloned() else {
        return rsx! {};
    };
    let near = |id: &str, says: String| {
        let id = id.to_string();
        let color = lib.get(&id).map(|t| t.color.hex()).unwrap_or_default();
        rsx! {
            button { key: "{id}", class: "taglink", onclick: move |_| nav.go(Place::Tag(id.clone())),
                span { class: "tagdot", style: "--tag: {color}" }
                "{says}"
            }
        }
    };
    let under: Vec<String> = lib.children(&id).iter().map(|c| c.id.clone()).collect();
    rsx! {
        span { class: "tagdot big", style: "--tag: {t.color.hex()}" }
        h1 { "{lib.label(&id)}" }
        if !t.parents.is_empty() || !under.is_empty() {
            div { class: "taghier",
                for p in t.parents.iter() {
                    {near(p, format!("in {}", lib.label(p)))}
                }
                for c in under.iter() {
                    {near(c, lib.label(c))}
                }
            }
        }
    }
}

/// What was searched for: the words, or (when it names tags) each part as
/// a chip that can be taken out.
#[component]
fn SearchTitle(q: String, lib: Library) -> Element {
    let mut nav = use_nav();
    let search = understood(&q, &lib);
    let mut parts = Vec::new();
    if let Some(s) = search.as_ref().filter(|s| !s.is_plain()) {
        parts_of(s.expr(), &lib, false, &mut parts);
    }
    // A name that is a tag's finds the tag's files: the way to files by
    // that name.
    let by_name = match &parts[..] {
        [one] if one.tag.is_some() && !one.not && !one.typed.contains(':') => {
            let w = one.typed.replace('"', "");
            Some((format!("Named “{w}”"), format!("name:\"{w}\"")))
        }
        _ => None,
    };
    let simple = !q.contains(['(', ')']);
    if parts.is_empty() {
        return rsx! {
            img { src: icon("Search"), alt: "" }
            h1 { "“{q.trim()}”" }
        };
    }
    rsx! {
        div { class: "searchparts",
            for (i , part) in parts.into_iter().enumerate() {
                {
                    let color = part.tag.as_ref().and_then(|t| lib.get(t)).map(|t| t.color.hex());
                    let (q, typed) = (q.clone(), part.typed.clone());
                    let says = part.says.clone();
                    rsx! {
                        span {
                            key: "{i}",
                            class: if color.is_some() { "tagchip" } else { "tagchip plain" },
                            style: color.map(|c| format!("--tag: {c}")).unwrap_or_default(),
                            span { class: "tagname",
                                if part.not {
                                    "not "
                                }
                                "{says}"
                            }
                            if simple {
                                button {
                                    class: "tagx",
                                    title: "Remove {says}",
                                    "aria-label": "Remove {says}",
                                    onclick: move |_| nav.query.set(without(&q, &typed)),
                                    "×"
                                }
                            }
                        }
                    }
                }
            }
            if let Some((says, q)) = by_name {
                button { class: "taglink", onclick: move |_| nav.query.set(q.clone()), "{says}" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_spine::tags::NewTag;

    fn copy(name: &str, at: &str, src: Src, online: bool) -> Item {
        Item {
            name: name.into(),
            dir: false,
            size: 1,
            mtime: 0,
            kind: Kinds::load(&LoroDoc::new()).of_file(name, false).clone(),
            src,
            at: at.into(),
            online,
            copies: 1,
            kept: None,
            available: None,
        }
    }

    fn indexed(name: &str, computer: &str, folder: &str, sampled: &str, online: bool) -> Item {
        let src = Src::Index {
            location: computer.into(),
            path: format!("{folder}/{name}"),
            sampled: sampled.into(),
        };
        copy(
            name,
            &format!("{computer} · Music · /{folder}"),
            src,
            online,
        )
    }

    fn in_drive(name: &str, id: &str, hash: &str) -> Item {
        let src = Src::Tree {
            id: id.into(),
            hash: hash.into(),
        };
        copy(name, "Drive · /Songs", src, true)
    }

    #[test]
    fn copies_are_one_file_that_counts_its_places() {
        let found = vec![
            indexed("Vox.wav", "Laptop", "Edits", "a", false),
            indexed("Vox.wav", "Studio PC", "Takes", "a", true),
            indexed("Vox.wav", "Studio PC", "Other song", "b", true),
        ];
        let files = once(found, Same::Named);
        assert_eq!(files.len(), 2);
        assert_eq!(place_line(&files[0]), "Takes · Studio PC · 2 places");
        assert_eq!(place_line(&files[1]), "Other song · Studio PC");
    }

    #[test]
    fn a_file_still_on_its_way_has_no_copy_yet() {
        let mut new = in_drive("Vox.wav", "1", "h");
        new.copies = 0;
        assert_eq!(once(vec![new], Same::Named)[0].copies, 0);
    }

    #[test]
    fn a_folder_of_any_name_is_said_whole() {
        let mut song = in_drive("Vox.wav", "1", "h");
        song.at = "Drive · /Songs/Harbor · live".into();
        assert_eq!(place_line(&song), "Harbor · live · Drive");
        song.at = "Drive · /".into();
        assert_eq!(place_line(&song), "Drive");
    }

    #[test]
    fn the_drives_own_copy_joins_the_one_the_server_keeps() {
        let mut kept = indexed("Vox.wav", "Studio PC", "Takes", "a", false);
        kept.available = Some("full".into());
        let found = vec![
            in_drive("Vox.wav", "1", "full"),
            indexed("Vox.wav", "Laptop", "Edits", "a", false),
            kept,
        ];
        let files = once(found.clone(), Same::Named);
        assert_eq!(files.len(), 1);
        assert_eq!(place_line(&files[0]), "Songs · Drive · 3 places");
        // A tag is on the two apart: its page counts them so.
        assert_eq!(once(found, Same::Tagged).len(), 2);
    }

    #[test]
    fn two_names_of_the_same_bytes_are_both_found_by_a_search() {
        let found = vec![
            indexed("Mix 3.wav", "Studio PC", "Mixes", "a", true),
            indexed("Final.wav", "Studio PC", "Masters", "a", true),
        ];
        assert_eq!(once(found.clone(), Same::Named).len(), 2);
        assert_eq!(once(found, Same::Tagged).len(), 1);
    }

    #[test]
    fn a_match_is_marked_and_brought_into_sight() {
        let words = vec!["lead".to_string()];
        assert_eq!(
            marked("Vox Lead_01.wav", &words),
            [
                (false, "Vox ".to_string()),
                (true, "Lead".to_string()),
                (false, "_01.wav".to_string())
            ]
        );
        assert_eq!(
            marked("Bass.wav", &words),
            [(false, "Bass.wav".to_string())]
        );
        assert_eq!(marked("Bass.wav", &[]), [(false, "Bass.wav".to_string())]);
        let long = marked("Harbour Lights, second evening, the Lead.wav", &words);
        assert_eq!(long[0], (false, "Harbour Ligh…the ".to_string()));
        assert_eq!(long[1], (true, "Lead".to_string()));
    }

    #[test]
    fn a_part_leaves_with_its_operator() {
        assert_eq!(without("vocals NOT final", "final"), "vocals");
        assert_eq!(without("vocals NOT final", "vocals"), "NOT final");
        assert_eq!(without("drums OR keys", "drums"), "keys");
        assert_eq!(without("drums OR keys OR bass", "keys"), "drums OR bass");
        assert_eq!(without("\"bass guitar\" take", "bass guitar"), "take");
        assert_eq!(without("tag:mix take", "tag:mix"), "take");
        assert_eq!(without("drums", "drums"), "");
        assert_eq!(without("\"drums live", "drums"), "live");
    }

    #[test]
    fn a_half_typed_search_still_looks_for_its_words() {
        let lib = Library::load(&LoroDoc::new());
        for q in ["rock (live", "rock live AND", "rock live or", "\"rock live"] {
            let s = understood(q, &lib).unwrap();
            assert!(s.is_plain(), "{q}");
            assert_eq!(s.hints().words, ["live", "rock"], "{q}");
        }
        assert_eq!(understood("and", &lib).unwrap().hints().words, ["and"]);
        assert!(understood("(", &lib).is_none());
    }

    #[test]
    fn a_tag_counts_what_its_page_lists() {
        let t = LoroDoc::new();
        let new = |name: &str, parents: &[String]| {
            let tag = NewTag {
                name,
                parents,
                ..NewTag::default()
            };
            tags::create(&t, tag, "mia", 1).unwrap()
        };
        let status = new("Status", &[]);
        let review = new("Needs review", std::slice::from_ref(&status));
        let f = LoroDoc::new();
        let song = |name: &str| {
            let id = tree::create_file(&f, None, name).unwrap();
            tree::set_content(&f, id, 9, "same bytes").unwrap();
            id
        };
        let (one, two, gone) = (song("a.wav"), song("b.wav"), song("c.wav"));
        tree::set_content(&f, gone, 9, "other bytes").unwrap();
        for id in [one, two, gone] {
            let target = Target::File(tree::id_string(id));
            tags::tag(&t, &target, &review, "mia", 2).unwrap();
        }
        let content = Target::Content("c".repeat(64));
        tags::tag(&t, &content, &review, "mia", 2).unwrap();
        // One put away: only the page of the tag that hides it has it.
        let old = Target::Content("d".repeat(64));
        tags::tag(&t, &old, &review, "mia", 2).unwrap();
        tags::tag(&t, &old, tags::ARCHIVED, "mia", 2).unwrap();
        let project = Target::Project("deleted".into());
        tags::tag(&t, &project, &review, "mia", 2).unwrap();
        tree::trash(&f, gone).unwrap();

        let there = There {
            files: Some(f),
            locations: Some(Vec::new()),
            projects: Some(Vec::new()),
        };
        let n = counts(&Library::load(&t), &there);
        // a.wav and b.wav are the same file; c.wav is in the Trash.
        assert_eq!(n.get(&review), Some(&2));
        assert_eq!(n.get(&status), Some(&2));
        assert_eq!(n.get(tags::ARCHIVED), Some(&1));
    }
}
