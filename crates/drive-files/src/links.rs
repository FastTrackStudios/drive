//! Links out: what someone was sent, by which rules, and what came of it.
//!
//! A link (`/s/{space}/{token}`) offers one file, one folder, or a
//! project's files to whoever holds it. It says who it is for and from
//! whom, how long it works, whether it asks for a password, how many
//! downloads it is good for, and whether its holder may download, write
//! notes and approve.
//!
//! They live in their own document of the org, `drive:sent`. Links made
//! before it are in the org's registry ([`crate::projects::Share`]) and
//! still work; [`Link::from`] reads one.
//!
//! Layout: `links`: token → a [`Link`]'s fields; `activity`: token →
//! { opens, last_open, downloads, last_download, last_by, visits: id → a
//! [`Visit`]'s fields }; `settings`: { address }.

use loro::{LoroDoc, LoroMap, LoroValue, ValueOrContainer};
use serde::{Deserialize, Serialize};

use crate::projects::{Level, Share, TREE};

/// The document's id within an org.
pub const LINKS: &str = "drive:sent";

/// The document's full id in an org.
pub fn links_doc(space: &str) -> String {
    format!("{space}/{LINKS}")
}

/// What a link offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// A project's files (all, or only [`Link::kinds`]).
    #[default]
    Project,
    /// A file or folder of a location, on some computer.
    Path,
    /// A file or folder of the org's Drive tree.
    Tree,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Project => "project",
            Scope::Path => "path",
            Scope::Tree => "tree",
        }
    }

    fn parse(s: &str) -> Scope {
        match s {
            "path" => Scope::Path,
            "tree" => Scope::Tree,
            _ => Scope::Project,
        }
    }
}

/// A file or folder: a location (or [`TREE`]) and a path in it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spot {
    pub location: String,
    pub path: String,
}

/// One link.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Link {
    /// The secret in its address.
    pub token: String,
    pub scope: Scope,
    /// The project, for [`Scope::Project`].
    pub project: String,
    /// Where the file or folder is, for the other scopes.
    pub at: Spot,
    /// Later versions of what was sent, oldest first: each a file sent on
    /// this same link after the first ("version 2").
    pub versions: Vec<Spot>,
    /// The tree entry each path named when it was shared.
    pub tree_ids: std::collections::BTreeMap<String, String>,
    /// What the recipient sees it called.
    pub title: String,
    /// Who it is for, in the sender's words ("Dana").
    pub to: String,
    /// A line to the recipient.
    pub note: String,
    /// Only these kinds of a project's files; empty: everything.
    pub kinds: Vec<String>,
    /// Milliseconds since the epoch.
    pub created: i64,
    /// Who sent it, as the recipient reads it. Never an address.
    pub by: String,
    pub download: bool,
    pub comments: bool,
    /// "Approve" and "Ask for changes".
    pub approve: bool,
    pub keep: bool,
    /// When it stops working; 0: never.
    pub expires: i64,
    /// The password's hash; empty: none. Never leaves the org.
    pub pass: String,
    /// How many finished downloads it is good for; 0: any number.
    pub limit: i64,
    /// When it was taken back; 0: it was not.
    pub revoked: i64,
    /// What an app opened by it may do ([`Level`]).
    pub level: Option<Level>,
    /// The person whose parts an app shows.
    pub person: String,
    /// Read from the registry ([`crate::projects::Share`]).
    pub old: bool,
}

/// Where a link stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Works,
    Expired,
    /// Used as many times as it allows.
    Used,
    TakenBack,
}

impl Link {
    /// Where it stands at `now`, `downloads` of it finished.
    pub fn state(&self, now: i64, downloads: i64) -> State {
        if self.revoked > 0 {
            State::TakenBack
        } else if self.expires > 0 && now >= self.expires {
            State::Expired
        } else if self.limit > 0 && downloads >= self.limit {
            State::Used
        } else {
            State::Works
        }
    }

    pub fn locked(&self) -> bool {
        !self.pass.is_empty()
    }

    pub fn level(&self) -> Level {
        self.level.unwrap_or(if self.comments {
            Level::Comment
        } else {
            Level::View
        })
    }

    /// Everything it offers by itself: the file or folder, then its later
    /// versions. Empty for a project's link.
    pub fn spots(&self) -> Vec<&Spot> {
        if self.scope == Scope::Project {
            return Vec::new();
        }
        std::iter::once(&self.at).chain(&self.versions).collect()
    }

    /// Whether `spot` can be offered: a real place, named without `..`.
    pub fn may_offer(spot: &Spot) -> bool {
        !spot.location.is_empty()
            && !spot.path.starts_with('/')
            && !spot.path.split('/').any(|p| p == "." || p == "..")
    }
}

impl From<Share> for Link {
    fn from(s: Share) -> Link {
        Link {
            token: s.token,
            scope: Scope::Project,
            project: s.project,
            kinds: s.kinds,
            created: s.created,
            by: s.by,
            download: s.download,
            comments: s.comments,
            approve: false,
            keep: s.keep,
            expires: s.expires,
            level: Some(s.level),
            person: s.person,
            old: true,
            ..Link::default()
        }
    }
}

/// What a link is called where its token must not be (a note's record).
pub fn id_of(token: &str) -> String {
    let mut h = blake3::Hasher::new_derive_key("drive link id v1");
    h.update(token.as_bytes());
    h.finalize().to_hex()[..16].to_string()
}

fn s(m: &LoroMap, k: &str) -> String {
    match m.get(k) {
        Some(ValueOrContainer::Value(LoroValue::String(v))) => v.to_string(),
        _ => String::new(),
    }
}

fn n(m: &LoroMap, k: &str) -> i64 {
    match m.get(k) {
        Some(ValueOrContainer::Value(LoroValue::I64(v))) => v,
        Some(ValueOrContainer::Value(LoroValue::Double(v))) => v as i64,
        _ => 0,
    }
}

fn b(m: &LoroMap, k: &str) -> bool {
    matches!(
        m.get(k),
        Some(ValueOrContainer::Value(LoroValue::Bool(true)))
    )
}

fn child(m: &LoroMap, k: &str) -> Option<LoroMap> {
    match m.get(k) {
        Some(ValueOrContainer::Container(c)) => c.into_map().ok(),
        _ => None,
    }
}

fn spots(json: &str) -> Vec<Spot> {
    serde_json::from_str(json).unwrap_or_default()
}

/// Write a link whole, as it is made or changed.
pub fn put(doc: &LoroDoc, l: &Link) -> loro::LoroResult<()> {
    let m = doc.get_map("links").ensure_mergeable_map(&l.token)?;
    m.insert("token", l.token.as_str())?;
    m.insert("scope", l.scope.as_str())?;
    m.insert("project", l.project.as_str())?;
    m.insert(
        "tree_ids",
        serde_json::to_string(&l.tree_ids)
            .unwrap_or_default()
            .as_str(),
    )?;
    m.insert("location", l.at.location.as_str())?;
    m.insert("path", l.at.path.trim_matches('/'))?;
    let versions = serde_json::to_string(&l.versions).unwrap_or_default();
    m.insert("versions", versions.as_str())?;
    m.insert("title", l.title.as_str())?;
    m.insert("to", l.to.as_str())?;
    m.insert("note", l.note.as_str())?;
    m.insert("kinds", l.kinds.join(" "))?;
    m.insert("created", l.created)?;
    m.insert("by", l.by.as_str())?;
    m.insert("download", l.download)?;
    m.insert("comments", l.comments)?;
    m.insert("approve", l.approve)?;
    m.insert("keep", l.keep)?;
    m.insert("expires", l.expires)?;
    m.insert("pass", l.pass.as_str())?;
    m.insert("limit", l.limit)?;
    m.insert("revoked", l.revoked)?;
    m.insert("level", l.level.map_or("", Level::as_str))?;
    m.insert("person", l.person.as_str())?;
    Ok(())
}

fn read(m: &LoroMap) -> Link {
    Link {
        token: s(m, "token"),
        scope: Scope::parse(&s(m, "scope")),
        project: s(m, "project"),
        at: Spot {
            location: s(m, "location"),
            path: s(m, "path"),
        },
        tree_ids: serde_json::from_str(&s(m, "tree_ids")).unwrap_or_default(),
        versions: spots(&s(m, "versions")),
        title: s(m, "title"),
        to: s(m, "to"),
        note: s(m, "note"),
        kinds: s(m, "kinds")
            .split_whitespace()
            .map(str::to_string)
            .collect(),
        created: n(m, "created"),
        by: s(m, "by"),
        download: b(m, "download"),
        comments: b(m, "comments"),
        approve: b(m, "approve"),
        keep: b(m, "keep"),
        expires: n(m, "expires"),
        pass: s(m, "pass"),
        limit: n(m, "limit"),
        revoked: n(m, "revoked"),
        level: Level::parse(&s(m, "level")),
        person: s(m, "person"),
        old: false,
    }
}

/// The link with this token, whatever its state.
pub fn link(doc: &LoroDoc, token: &str) -> Option<Link> {
    if token.len() < 16 {
        return None;
    }
    child(&doc.get_map("links"), token)
        .map(|m| read(&m))
        .filter(|l| l.token == token)
}

/// Every link, newest first.
pub fn links(doc: &LoroDoc) -> Vec<Link> {
    let map = doc.get_map("links");
    let mut out: Vec<Link> = map
        .keys()
        .filter_map(|k| child(&map, &k))
        .map(|m| read(&m))
        .filter(|l| !l.token.is_empty())
        .collect();
    out.sort_by(|a, b| (b.created, &a.token).cmp(&(a.created, &b.token)));
    out
}

/// Take a link back. Its record stays, so its holder reads that it was
/// taken back and the org still sees what became of it.
pub fn take_back(doc: &LoroDoc, token: &str, now: i64) -> loro::LoroResult<()> {
    if let Some(m) = child(&doc.get_map("links"), token) {
        m.insert("revoked", now)?;
    }
    Ok(())
}

/// Send a later version on the same link.
pub fn add_version(doc: &LoroDoc, token: &str, spot: &Spot) -> loro::LoroResult<()> {
    let Some(m) = child(&doc.get_map("links"), token) else {
        return Ok(());
    };
    let mut all = spots(&s(&m, "versions"));
    if all.contains(spot) || !Link::may_offer(spot) {
        return Ok(());
    }
    all.push(spot.clone());
    m.insert(
        "versions",
        serde_json::to_string(&all).unwrap_or_default().as_str(),
    )
}

/// Forget a link and everything that came of it.
pub fn forget(doc: &LoroDoc, token: &str) -> loro::LoroResult<()> {
    for map in ["links", "activity"] {
        let m = doc.get_map(map);
        if m.get(token).is_some() {
            m.delete(token)?;
        }
    }
    Ok(())
}

// ── what came of it ─────────────────────────────────────────────────────

/// What a link's holder did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum What {
    Open,
    Play,
    /// Downloaded one file.
    File,
    /// Downloaded several as one zip.
    Zip,
    Note,
    Approved,
    Changes,
}

impl What {
    pub fn as_str(self) -> &'static str {
        match self {
            What::Open => "open",
            What::Play => "play",
            What::File => "file",
            What::Zip => "zip",
            What::Note => "note",
            What::Approved => "approved",
            What::Changes => "changes",
        }
    }

    pub fn parse(s: &str) -> Option<What> {
        Some(match s {
            "open" => What::Open,
            "play" => What::Play,
            "file" => What::File,
            "zip" => What::Zip,
            "note" => What::Note,
            "approved" => What::Approved,
            "changes" => What::Changes,
            _ => return None,
        })
    }

    pub fn is_download(self) -> bool {
        matches!(self, What::File | What::Zip)
    }
}

/// One thing a link's holder did.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Visit {
    pub id: String,
    /// Milliseconds since the epoch.
    pub at: i64,
    pub what: What,
    /// The file, as the link names it; empty: the link itself.
    pub path: String,
    /// Which browser (random, kept by it; no address is kept).
    pub visitor: String,
    /// The name they gave, if any.
    pub name: String,
    /// Whether a download arrived whole.
    pub done: bool,
}

/// What came of a link.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Activity {
    pub opens: i64,
    pub last_open: i64,
    /// Finished downloads.
    pub downloads: i64,
    pub last_download: i64,
    /// The last name given on it.
    pub last_by: String,
    /// The latest, newest first (at most [`VISITS`]).
    pub visits: Vec<Visit>,
}

/// How many visits of a link are kept.
pub const VISITS: usize = 100;

fn visit(m: &LoroMap) -> Option<Visit> {
    Some(Visit {
        id: s(m, "id"),
        at: n(m, "at"),
        what: What::parse(&s(m, "what"))?,
        path: s(m, "path"),
        visitor: s(m, "visitor"),
        name: s(m, "name"),
        done: b(m, "done"),
    })
}

fn visits(of: &LoroMap) -> Vec<Visit> {
    let Some(map) = child(of, "visits") else {
        return Vec::new();
    };
    let mut out: Vec<Visit> = map
        .keys()
        .filter_map(|k| child(&map, &k))
        .filter_map(|m| visit(&m))
        .collect();
    out.sort_by(|a, b| (b.at, &b.id).cmp(&(a.at, &a.id)));
    out
}

/// What came of a link so far.
pub fn activity(doc: &LoroDoc, token: &str) -> Activity {
    let Some(m) = child(&doc.get_map("activity"), token) else {
        return Activity::default();
    };
    Activity {
        opens: n(&m, "opens"),
        last_open: n(&m, "last_open"),
        downloads: n(&m, "downloads"),
        last_download: n(&m, "last_download"),
        last_by: s(&m, "last_by"),
        visits: visits(&m),
    }
}

/// How long one browser's opens (or plays of one file) count as one.
pub const ONE_VISIT_MS: i64 = 30 * 60 * 1000;

/// Whether `v` says again what the same browser did a moment ago.
fn again(before: &[Visit], v: &Visit) -> bool {
    matches!(v.what, What::Open | What::Play)
        && before.iter().any(|x| {
            x.what == v.what
                && x.visitor == v.visitor
                && x.path == v.path
                && v.at - x.at < ONE_VISIT_MS
        })
}

/// Write down what a link's holder did. An open or a play said again within
/// [`ONE_VISIT_MS`] by the same browser is one; a download that did not
/// arrive whole is kept but not counted. False: nothing was written.
pub fn record(doc: &LoroDoc, token: &str, v: &Visit) -> loro::LoroResult<bool> {
    let m = doc.get_map("activity").ensure_mergeable_map(token)?;
    let before = visits(&m);
    if again(&before, v) {
        return Ok(false);
    }
    if v.what == What::Open {
        m.insert("opens", n(&m, "opens") + 1)?;
        m.insert("last_open", v.at)?;
    }
    if v.what.is_download() && v.done {
        m.insert("downloads", n(&m, "downloads") + 1)?;
        m.insert("last_download", v.at)?;
    }
    if !v.name.is_empty() {
        m.insert("last_by", v.name.as_str())?;
    }
    let map = m.ensure_mergeable_map("visits")?;
    for old in before.iter().skip(VISITS - 1) {
        map.delete(&old.id)?;
    }
    let x = map.ensure_mergeable_map(&v.id)?;
    x.insert("id", v.id.as_str())?;
    x.insert("at", v.at)?;
    x.insert("what", v.what.as_str())?;
    x.insert("path", v.path.as_str())?;
    x.insert("visitor", v.visitor.as_str())?;
    x.insert("name", v.name.as_str())?;
    x.insert("done", v.done)?;
    Ok(true)
}

// ── where links open ────────────────────────────────────────────────────

/// The address links open at (`https://drive.example.com`), without a
/// slash at its end; empty: not said yet.
pub fn address(doc: &LoroDoc) -> String {
    s(&doc.get_map("settings"), "address")
}

pub fn set_address(doc: &LoroDoc, address: &str) -> loro::LoroResult<()> {
    doc.get_map("settings")
        .insert("address", address.trim().trim_end_matches('/'))
}

/// Whether someone elsewhere can open an address: not this computer's
/// own, nor one of a home network's.
pub fn opens_elsewhere(address: &str) -> bool {
    let Some((scheme, rest)) = address.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    let named = host.contains('.')
        && !host.ends_with(".local")
        && !host.ends_with(".localhost")
        && !host.ends_with(".ts.net")
        && !host.ends_with(".internal");
    let number = match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            let tailnet = a == 100 && (64..128).contains(&b);
            Some(
                !(ip.is_loopback()
                    || ip.is_private()
                    || ip.is_link_local()
                    || ip.is_unspecified()
                    || tailnet),
            )
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            let first = ip.segments()[0];
            Some(
                !(ip.is_loopback()
                    || ip.is_unspecified()
                    || first & 0xfe00 == 0xfc00
                    || first & 0xffc0 == 0xfe80),
            )
        }
        Err(_) => None,
    };
    matches!(scheme, "http" | "https") && number.unwrap_or(named)
}

impl Spot {
    /// A file or folder of the org's Drive tree.
    pub fn tree(path: impl Into<String>) -> Spot {
        Spot {
            location: TREE.into(),
            path: path.into(),
        }
    }

    pub fn in_tree(&self) -> bool {
        self.location == TREE
    }

    /// Its own name (`Mix v2.wav`).
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn mix() -> Link {
        Link {
            token: TOKEN.into(),
            scope: Scope::Path,
            at: Spot {
                location: "desk".into(),
                path: "Songs/Mix v1.wav".into(),
            },
            title: "Mix v1".into(),
            to: "Dana".into(),
            by: "Sam".into(),
            created: 5,
            download: true,
            comments: true,
            approve: true,
            ..Link::default()
        }
    }

    fn visit(id: &str, what: What, at: i64, done: bool) -> Visit {
        Visit {
            id: id.into(),
            at,
            what,
            path: String::new(),
            visitor: "phone".into(),
            name: String::new(),
            done,
        }
    }

    #[test]
    fn a_link_reads_back_as_written() {
        let doc = LoroDoc::new();
        put(&doc, &mix()).unwrap();
        assert_eq!(link(&doc, TOKEN), Some(mix()));
        assert_eq!(links(&doc), [mix()]);
        assert_eq!(link(&doc, "0123456789abcdef"), None);
        assert_eq!(link(&doc, ""), None);
    }

    #[test]
    fn it_works_until_it_runs_out_is_used_up_or_is_taken_back() {
        let mut l = mix();
        assert_eq!(l.state(1_000, 99), State::Works);
        l.limit = 2;
        assert_eq!(l.state(1_000, 1), State::Works);
        assert_eq!(l.state(1_000, 2), State::Used);
        l.expires = 1_000;
        assert_eq!(l.state(999, 0), State::Works);
        assert_eq!(l.state(1_000, 0), State::Expired);
        l.revoked = 500;
        assert_eq!(l.state(1_000, 2), State::TakenBack);
    }

    #[test]
    fn a_link_taken_back_stays_as_a_mark_until_forgotten() {
        let doc = LoroDoc::new();
        put(&doc, &mix()).unwrap();
        record(&doc, TOKEN, &visit("a", What::Open, 1, true)).unwrap();
        take_back(&doc, TOKEN, 77).unwrap();
        let l = link(&doc, TOKEN).unwrap();
        assert_eq!((l.revoked, l.title.as_str()), (77, "Mix v1"));
        assert_eq!(activity(&doc, TOKEN).opens, 1);
        forget(&doc, TOKEN).unwrap();
        assert_eq!(link(&doc, TOKEN), None);
        assert_eq!(activity(&doc, TOKEN), Activity::default());
    }

    #[test]
    fn a_later_version_is_added_once_and_never_outside() {
        let doc = LoroDoc::new();
        put(&doc, &mix()).unwrap();
        let v2 = Spot {
            location: "desk".into(),
            path: "Songs/Mix v2.wav".into(),
        };
        add_version(&doc, TOKEN, &v2).unwrap();
        add_version(&doc, TOKEN, &v2).unwrap();
        let out = Spot {
            location: "desk".into(),
            path: "Songs/../Private/x.wav".into(),
        };
        add_version(&doc, TOKEN, &out).unwrap();
        let l = link(&doc, TOKEN).unwrap();
        assert_eq!(l.versions, std::slice::from_ref(&v2));
        assert_eq!(l.spots(), [&l.at, &v2]);
    }

    #[test]
    fn opens_count_once_a_visit_and_downloads_when_they_arrive() {
        let doc = LoroDoc::new();
        let half_hour = ONE_VISIT_MS;
        assert!(record(&doc, TOKEN, &visit("a", What::Open, 10, true)).unwrap());
        assert!(!record(&doc, TOKEN, &visit("b", What::Open, 20, true)).unwrap());
        assert!(record(&doc, TOKEN, &visit("c", What::Open, 10 + half_hour, true)).unwrap());
        record(&doc, TOKEN, &visit("d", What::Zip, 30, false)).unwrap();
        let mut dana = visit("e", What::Zip, 40, true);
        dana.name = "Dana".into();
        record(&doc, TOKEN, &dana).unwrap();
        let a = activity(&doc, TOKEN);
        assert_eq!((a.opens, a.last_open), (2, 10 + half_hour));
        assert_eq!((a.downloads, a.last_download), (1, 40));
        assert_eq!(a.last_by, "Dana");
        assert_eq!(a.visits.len(), 4);
        assert_eq!(a.visits[0].id, "c");
    }

    #[test]
    fn only_the_latest_visits_are_kept_and_every_one_is_counted() {
        let doc = LoroDoc::new();
        for i in 0..(VISITS as i64 + 20) {
            let v = visit(&format!("{i:04}"), What::File, i, true);
            record(&doc, TOKEN, &v).unwrap();
        }
        let a = activity(&doc, TOKEN);
        assert_eq!(a.visits.len(), VISITS);
        assert_eq!(a.downloads, VISITS as i64 + 20);
        assert_eq!(a.visits.last().unwrap().at, 20);
    }

    #[test]
    fn an_old_share_reads_as_a_link() {
        let doc = LoroDoc::new();
        let p = crate::projects::add_project(&doc, "Night Drive", "MusicRecording").unwrap();
        crate::projects::add_share(&doc, TOKEN, &p, &["audio".into()], "Sam").unwrap();
        let l = Link::from(crate::projects::share(&doc, TOKEN).unwrap());
        assert_eq!((l.scope, l.project.as_str()), (Scope::Project, p.as_str()));
        assert!(l.old && l.download && l.comments && !l.locked());
        assert!(l.spots().is_empty());
    }

    #[test]
    fn an_address_only_this_computer_or_network_opens_is_known() {
        for yes in ["https://drive.example.com", "https://203.0.113.9:8443"] {
            assert!(opens_elsewhere(yes), "{yes}");
        }
        for no in [
            "",
            "http://127.0.0.1:8096",
            "http://localhost:8096",
            "http://192.168.1.20:8096",
            "http://100.101.2.3:8096",
            "http://[::1]:8096",
            "http://[fd7a::1]:8096",
            "http://studio.local:8096",
            "https://desk.tail1234.ts.net",
        ] {
            assert!(!opens_elsewhere(no), "{no}");
        }
        let doc = LoroDoc::new();
        assert_eq!(address(&doc), "");
        set_address(&doc, "https://drive.example.com/").unwrap();
        assert_eq!(address(&doc), "https://drive.example.com");
    }

    #[test]
    fn a_links_id_is_not_its_token() {
        assert_ne!(id_of(TOKEN), TOKEN);
        assert_eq!(id_of(TOKEN).len(), 16);
        assert_ne!(id_of(TOKEN), id_of("another-token-altogether"));
    }
}
