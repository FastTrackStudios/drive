//! What the dialogs show, worked out from the documents alone: a folder's
//! rows, where each file's bytes are, which files are offered, and the
//! names a file can be saved under. Nothing here draws.

use std::collections::HashSet;

use drive_files::tree::{self, Entry};
use drive_files::{adopt, space, working};
use drive_spine::kinds::Kinds;

use crate::loro::{LoroDoc, TreeID, TreeParentId};

// ── which files ─────────────────────────────────────────────────────────

/// A file name's extension, lower case (`Kick.WAV`: `wav`). A name that is
/// only an extension (`.wav`) has none.
pub fn extension(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty()).then(|| ext.to_lowercase())
}

/// The files a dialog offers, by extension. Folders always are.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    /// Lower case, without the dot. Empty: every file.
    extensions: Vec<String>,
}

impl Filter {
    /// From what an app asks for: extensions (`wav`, `.wav`), or kinds
    /// (`audio`, with the kinds under it). Nothing asked: every file.
    pub fn new(asked: &[String], kinds: &Kinds) -> Filter {
        let mut extensions = Vec::new();
        for word in asked {
            let word = word.trim().trim_start_matches('.').to_lowercase();
            if word.is_empty() {
                continue;
            }
            let of_kind = kinds.extensions_of(&word);
            if of_kind.is_empty() {
                extensions.push(word);
            } else {
                extensions.extend(of_kind);
            }
        }
        Filter { extensions }
    }

    /// Whether a file of this name is offered.
    pub fn takes(&self, name: &str) -> bool {
        self.extensions.is_empty() || extension(name).is_some_and(|e| self.asks_for(&e))
    }

    /// Whether this extension is one of those asked for by name or kind.
    fn asks_for(&self, ext: &str) -> bool {
        self.extensions.iter().any(|e| e == ext)
    }

    /// Whether an entry of the folder at `base` is offered: pages, the
    /// Trash and files of other kinds are not.
    fn offers(&self, e: &Entry, base: &str) -> bool {
        if e.name.is_empty() || !e.page.is_empty() {
            return false;
        }
        if e.dir {
            return !(base.is_empty() && e.name == tree::TRASH);
        }
        self.takes(&e.name)
    }
}

// ── the rows ────────────────────────────────────────────────────────────

/// A folder or a file of the list.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: TreeID,
    pub name: String,
    /// From the Drive's top.
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub hash: String,
    /// Its icon in the Drive app's set.
    pub icon: String,
}

/// The rows of the folder at `base`, in the order its entries are in.
pub fn rows(entries: &[Entry], base: &str, filter: &Filter, kinds: &Kinds) -> Vec<Row> {
    entries
        .iter()
        .filter(|e| filter.offers(e, base))
        .map(|e| row(e, base, kinds))
        .collect()
}

/// The row of one entry of the folder at `base`.
pub fn row(e: &Entry, base: &str, kinds: &Kinds) -> Row {
    Row {
        id: e.id,
        name: e.name.clone(),
        path: adopt::join(base, &e.name),
        dir: e.dir,
        size: e.size,
        mtime: e.mtime,
        hash: e.hash.clone(),
        icon: kinds.of_file(&e.name, e.dir).icon.clone(),
    }
}

/// Every row at any depth under a folder: what a search looks in.
pub fn below(
    files: &LoroDoc,
    folder: Option<TreeID>,
    base: &str,
    filter: &Filter,
    kinds: &Kinds,
) -> Vec<Row> {
    let mut out = Vec::new();
    let mut open = vec![(folder, base.to_string())];
    while let Some((at, path)) = open.pop() {
        for row in rows(&tree::children(files, at), &path, filter, kinds) {
            if row.dir {
                open.push((Some(row.id), row.path.clone()));
            }
            out.push(row);
        }
    }
    out
}

/// The rows whose names hold every word of `query`: names that start with
/// it first, folders before files, then by name.
pub fn matching(all: &[Row], query: &str) -> Vec<Row> {
    let query = query.trim().to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    let mut hits: Vec<(bool, String, &Row)> = all
        .iter()
        .map(|r| (r.name.to_lowercase(), r))
        .filter(|(name, _)| words.iter().all(|w| name.contains(w)))
        .map(|(name, r)| (!name.starts_with(&query), name, r))
        .collect();
    hits.sort_by(|a, b| (a.0, !a.2.dir, &a.1, &a.2.path).cmp(&(b.0, !b.2.dir, &b.1, &b.2.path)));
    hits.into_iter().map(|(_, _, r)| r.clone()).collect()
}

/// The folder a row is in (`Songs` for `Songs/kick.wav`), or nothing at the
/// top.
pub fn folder_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// Rows drawn at once, however many there are.
pub const DRAWN: usize = 64;

/// The first row to draw of `n` when `first` is at the top of the view.
pub fn window(first: usize, n: usize) -> usize {
    first.saturating_sub(16).min(n.saturating_sub(DRAWN))
}

// ── where the bytes are ─────────────────────────────────────────────────

/// Where a file can be had from.
#[derive(Clone, Debug, PartialEq)]
pub enum Where {
    /// This computer has it.
    Here,
    /// The node or a storage has it.
    Drive,
    /// Another computer that is on has it.
    On(String),
    /// Only computers that are off have it (the first of them).
    Off(String),
    /// Its bytes have not arrived anywhere yet.
    Nowhere,
    /// The registry is not here yet, so nobody knows.
    Unknown,
}

impl Where {
    /// Whether the file can be had now.
    pub fn can_open(&self) -> bool {
        !matches!(self, Where::Off(_) | Where::Nowhere)
    }

    /// A file's caption, `size` being its size in bytes.
    pub fn caption(&self, size: u64) -> String {
        match self {
            Where::Here => "On this computer".into(),
            Where::Drive => format!("On Drive · {}", human(size)),
            Where::On(device) => format!("On {device} · {}", human(size)),
            Where::Off(device) => format!("{device} is off"),
            Where::Nowhere => "Not here yet".into(),
            Where::Unknown => human(size),
        }
    }
}

/// The computers and storages that keep files, read once from the space's
/// registry for a whole list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Places {
    /// Device id and name.
    devices: Vec<(String, String)>,
    storages: HashSet<String>,
    /// Folders a device keeps on its disk: the folder and the device.
    copies: Vec<(TreeID, String)>,
    /// The devices that are on.
    up: HashSet<String>,
    this: Option<String>,
    /// The registry has loaded, so what it does not say is not so.
    known: bool,
}

impl Places {
    pub fn read(
        registry: &LoroDoc,
        up: HashSet<String>,
        this: Option<String>,
        known: bool,
    ) -> Places {
        Places {
            devices: space::devices(registry)
                .into_iter()
                .map(|d| (d.id, d.name))
                .collect(),
            storages: space::storages(registry)
                .into_iter()
                .map(|s| s.id)
                .collect(),
            copies: working::working_copies(registry)
                .into_iter()
                .filter_map(|w| Some((tree::parse_id(&w.root)?, w.device)))
                .collect(),
            up,
            this,
            known,
        }
    }

    /// Where a file's bytes are: this computer first, then the Drive, then
    /// a computer that is on.
    pub fn find(&self, files: &LoroDoc, registry: &LoroDoc, id: TreeID, hash: &str) -> Where {
        if hash.is_empty() {
            return Where::Nowhere;
        }
        let mut holders: Vec<String> = space::holders(registry, hash)
            .into_iter()
            .map(|(holder, _)| holder)
            .collect();
        holders.extend(self.keepers(files, id));
        if holders.iter().any(|h| Some(h) == self.this.as_ref()) {
            return Where::Here;
        }
        if holders
            .iter()
            .any(|h| h == "node" || self.storages.contains(h))
        {
            return Where::Drive;
        }
        if let Some(h) = holders.iter().find(|h| self.up.contains(*h)) {
            return Where::On(self.name(h).unwrap_or("another computer").into());
        }
        match holders.first() {
            _ if !self.known => Where::Unknown,
            Some(h) => Where::Off(self.name(h).unwrap_or("Another computer").into()),
            None => Where::Nowhere,
        }
    }

    /// The devices with a working copy of a folder the file is in.
    fn keepers(&self, files: &LoroDoc, id: TreeID) -> Vec<String> {
        let mut out = Vec::new();
        if self.copies.is_empty() {
            return out;
        }
        let mut at = Some(id);
        while let Some(cur) = at {
            out.extend(
                self.copies
                    .iter()
                    .filter(|(root, _)| *root == cur)
                    .map(|(_, device)| device.clone()),
            );
            at = tree::parent_of(files, cur);
        }
        out
    }

    fn name(&self, id: &str) -> Option<&str> {
        self.devices
            .iter()
            .find(|(d, name)| d == id && !name.is_empty())
            .map(|(_, name)| name.as_str())
    }
}

/// A row as it is drawn.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub row: Row,
    pub caption: String,
    /// It cannot be had now: dimmed, and not to be picked.
    pub away: bool,
}

/// A row with its caption: where a file is, or how many things are in a
/// folder.
pub fn see(
    row: &Row,
    files: &LoroDoc,
    registry: &LoroDoc,
    places: &Places,
    filter: &Filter,
) -> Seen {
    if row.dir {
        return Seen {
            caption: items(things(files, row.id, filter)),
            away: false,
            row: row.clone(),
        };
    }
    let place = places.find(files, registry, row.id, &row.hash);
    Seen {
        caption: place.caption(row.size),
        away: !place.can_open(),
        row: row.clone(),
    }
}

/// Past this many things a folder's caption stops counting.
const MANY: usize = 1000;

/// How many things of a folder are offered, up to [`MANY`].
fn things(files: &LoroDoc, folder: TreeID, filter: &Filter) -> usize {
    files
        .get_tree("files")
        .children(TreeParentId::Node(folder))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|id| tree::entry(files, id))
        // Never the top, so a folder called Trash is an ordinary one.
        .filter(|e| filter.offers(e, "-"))
        .take(MANY)
        .count()
}

fn items(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => "1 item".into(),
        MANY.. => "1,000+ items".into(),
        n => format!("{n} items"),
    }
}

/// A size in words: `98 MB`, `1.2 GB`.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut n = bytes as f64;
    let mut unit = 0;
    while n >= 999.5 && unit < UNITS.len() - 1 {
        n /= 1024.0;
        unit += 1;
    }
    if unit == 0 || n >= 9.95 {
        format!("{n:.0} {}", UNITS[unit])
    } else {
        format!("{n:.1} {}", UNITS[unit])
    }
}

/// A stretch of time in words: `40 s`, `3 min`, `2 h 10 min`.
pub fn stretch(s: u64) -> String {
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s.div_ceil(60)),
        _ => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

/// A name in two parts, for a line that cuts its middle: the second is the
/// ending, extension included, and always shows. A short name is one part.
pub fn halves(name: &str) -> (&str, &str) {
    const SHORT: usize = 16;
    const LEAD: usize = 4;
    let ends: Vec<(usize, char)> = name.char_indices().collect();
    if ends.len() <= SHORT {
        return (name, "");
    }
    let ext = extension(name).map_or(0, |e| e.chars().count() + 1);
    let tail = if ext <= 9 { ext + LEAD } else { LEAD };
    let mut cut = ends.len() - tail;
    // A mark stays with the letter it sits on.
    while cut > 0 && joins(ends[cut].1) {
        cut -= 1;
    }
    name.split_at(ends[cut].0)
}

/// Whether a character belongs to the one before it.
fn joins(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}' | '\u{200d}' | '\u{fe0f}' | '\u{1f3fb}'..='\u{1f3ff}')
}

// ── names to save under ─────────────────────────────────────────────────

/// What a typed name comes to in a folder.
#[derive(Clone, Debug, PartialEq)]
pub enum Named {
    /// Not a name a file can have.
    No,
    New(String),
    /// A file has it already.
    Replaces(Box<Entry>),
    /// Something that is not a file has it already: what to say of it.
    Taken(&'static str),
}

impl Named {
    /// The line under the field.
    pub fn note(&self) -> &'static str {
        match self {
            Named::No | Named::New(_) => "",
            Named::Replaces(_) => "A file with this name is here",
            Named::Taken(what) => what,
        }
    }
}

/// What saving as `typed` does in a folder with these `entries` (`top`: the
/// Drive's top). The extension of `suggested` is kept.
pub fn named(typed: &str, suggested: &str, filter: &Filter, entries: &[Entry], top: bool) -> Named {
    let Some(name) = file_name(typed, suggested, filter) else {
        return Named::No;
    };
    match entries.iter().find(|e| e.name == name) {
        _ if top && reserved(&name) => Named::No,
        None => Named::New(name),
        Some(e) if e.dir => Named::Taken("A folder with this name is here"),
        Some(e) if !e.page.is_empty() => Named::Taken("A page with this name is here"),
        Some(e) => Named::Replaces(Box::new(e.clone())),
    }
}

/// The file name typed text stands for: with the extension of `suggested`,
/// unless it already ends in one the app asked for.
pub fn file_name(typed: &str, suggested: &str, filter: &Filter) -> Option<String> {
    let name = clean(typed)?;
    let Some(kept) = extension(suggested) else {
        return Some(name);
    };
    if name
        .strip_prefix('.')
        .is_some_and(|rest| rest.to_lowercase() == kept)
    {
        return None;
    }
    if extension(&name).is_some_and(|e| e == kept || filter.asks_for(&e)) {
        return Some(name);
    }
    let ext = suggested.rsplit_once('.').map_or("", |(_, ext)| ext);
    clean(&format!("{name}.{ext}"))
}

/// The folder name typed text stands for, when nothing in the folder has
/// it yet.
pub fn folder_name(typed: &str, entries: &[Entry], top: bool) -> Option<String> {
    let name = clean(typed)?;
    let free = !entries.iter().any(|e| e.name == name) && !(top && reserved(&name));
    free.then_some(name)
}

/// The names the Drive keeps for itself at its top.
fn reserved(name: &str) -> bool {
    name == tree::TRASH || name == adopt::DEVICES
}

/// A name without the spaces around it and the dots after it. `None`: not a
/// name (empty, with a `/`, or too long for a disk).
fn clean(typed: &str) -> Option<String> {
    let name = typed
        .trim()
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    let good = !name.is_empty()
        && name.len() <= 255
        && !name.contains('/')
        && !name.chars().any(char::is_control);
    good.then(|| name.to_string())
}

/// How much of a name to select so typing keeps its extension, counted the
/// way a browser counts (UTF-16).
pub fn stem_units(name: &str) -> usize {
    let stem = match extension(name) {
        Some(_) => name.rsplit_once('.').map_or(name, |(stem, _)| stem),
        None => name,
    };
    stem.encode_utf16().count()
}

// ── the way there ───────────────────────────────────────────────────────

/// Go down `path` as far as it leads: the folder reached (`None`: the top)
/// and whether that is all of it. Never into the Trash.
pub fn reach(files: &LoroDoc, path: &str) -> (Option<TreeID>, bool) {
    let mut at = None;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        if at.is_none() && part == tree::TRASH {
            return (None, false);
        }
        match tree::lookup(files, at, part) {
            Some(e) if e.dir => at = Some(e.id),
            _ => return (at, false),
        }
    }
    (at, true)
}

/// The folders from the top down to `folder`, itself included, by the names
/// they are listed under. `None`: it is gone, or in the Trash.
pub fn trail(files: &LoroDoc, folder: Option<TreeID>) -> Option<Vec<(TreeID, String)>> {
    let mut out = Vec::new();
    let mut at = folder;
    while let Some(id) = at {
        tree::entry(files, id)?;
        at = tree::parent_of(files, id);
        let listed = tree::children(files, at).into_iter().find(|e| e.id == id)?;
        out.push((id, listed.name));
    }
    out.reverse();
    let gone = out.first().is_some_and(|(_, name)| name == tree::TRASH);
    (!gone).then_some(out)
}

/// A trail as a path from the top.
pub fn path(trail: &[(TreeID, String)]) -> String {
    let names: Vec<&str> = trail.iter().map(|(_, name)| name.as_str()).collect();
    names.join("/")
}

/// The steps to show on the way to a folder: all of them, or with a long
/// way the top, "…" (which opens the folder it hides) and the last two.
pub fn steps(trail: Vec<(TreeID, String)>) -> Vec<(Option<TreeID>, String)> {
    let hidden = if trail.len() > 3 { trail.len() - 2 } else { 0 };
    let mut steps = vec![(None, "Drive".to_string())];
    if hidden > 0 {
        steps.push((Some(trail[hidden - 1].0), "…".to_string()));
    }
    let shown = trail.into_iter().skip(hidden);
    steps.extend(shown.map(|(id, name)| (Some(id), name)));
    steps
}

// ── pictures ────────────────────────────────────────────────────────────

/// Bytes as a `data:` address, so the icons need no files next to the app.
pub fn data_uri(mime: &str, bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = format!("data:{mime};base64,");
    for group in bytes.chunks(3) {
        let n = (0..3).fold(0usize, |n, i| {
            (n << 8) | usize::from(group.get(i).copied().unwrap_or(0))
        });
        for i in 0..4 {
            if i <= group.len() {
                out.push(ABC[(n >> (18 - 6 * i)) & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_files::space::{Device, Storage};
    use drive_files::working::WorkingCopy;

    fn kinds() -> Kinds {
        Kinds::from(vec![])
    }

    fn only(words: &[&str]) -> Filter {
        let asked: Vec<String> = words.iter().map(|w| w.to_string()).collect();
        Filter::new(&asked, &kinds())
    }

    fn file(doc: &LoroDoc, folder: Option<TreeID>, name: &str, size: u64, hash: &str) -> TreeID {
        let id = tree::create_file(doc, folder, name).unwrap();
        tree::set_content(doc, id, size, hash).unwrap();
        id
    }

    fn names(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.name.as_str()).collect()
    }

    /// A registry with this computer, a laptop, a phone and a storage.
    fn registry() -> LoroDoc {
        let doc = LoroDoc::new();
        for (id, name, added) in [
            ("ws", "Workstation", 1),
            ("mac", "MacBook", 2),
            ("ph", "Phone", 3),
        ] {
            let device = Device {
                id: id.into(),
                name: name.into(),
                kind: "laptop".into(),
                os: "linux".into(),
                roles: vec![],
                approved_by: String::new(),
                added,
            };
            space::add_device(&doc, &device).unwrap();
        }
        let storage = Storage {
            id: "s3".into(),
            name: "Backup".into(),
            scheme: "s3".into(),
            location: "bucket".into(),
            device: "mac".into(),
            added: 4,
        };
        space::add_storage(&doc, &storage).unwrap();
        doc
    }

    fn places(registry: &LoroDoc, up: &[&str]) -> Places {
        Places::read(
            registry,
            up.iter().map(|d| d.to_string()).collect(),
            Some("ws".into()),
            true,
        )
    }

    const MB: u64 = 1024 * 1024;

    #[test]
    fn only_the_kinds_asked_for_are_offered_and_folders_always() {
        let files = LoroDoc::new();
        tree::mkdir(&files, None, "Stems").unwrap();
        tree::mkdir(&files, None, tree::TRASH).unwrap();
        tree::create_page(&files, None, "Notes.md", "p1").unwrap();
        for name in ["kick.WAV", "chart.pdf", "groove.mid", "readme"] {
            file(&files, None, name, 1, "h");
        }
        let entries = tree::children(&files, None);
        let offered = |words: &[&str]| -> Vec<String> {
            names(&rows(&entries, "", &only(words), &kinds()))
                .into_iter()
                .map(str::to_string)
                .collect()
        };
        assert_eq!(
            offered(&[]),
            ["Stems", "chart.pdf", "groove.mid", "kick.WAV", "readme"]
        );
        assert_eq!(offered(&["wav"]), ["Stems", "kick.WAV"]);
        assert_eq!(
            offered(&[".WAV", "pdf"]),
            ["Stems", "chart.pdf", "kick.WAV"]
        );
        // A kind stands for the kinds under it.
        assert_eq!(offered(&["audio"]), ["Stems", "groove.mid", "kick.WAV"]);
        // A folder called Trash is only the Trash at the top.
        assert_eq!(
            names(&rows(&entries, "Old", &only(&["zip"]), &kinds())),
            ["Stems", "Trash"]
        );
    }

    #[test]
    fn a_caption_for_each_place_a_file_can_be() {
        let files = LoroDoc::new();
        let reg = registry();
        let id = file(&files, None, "kick.wav", 98 * MB, "h");
        let caption = |up: &[&str]| {
            places(&reg, up)
                .find(&files, &reg, id, "h")
                .caption(98 * MB)
        };

        assert_eq!(caption(&["mac"]), "Not here yet", "nobody holds it");
        space::set_held(&reg, "mac", "h", Some("local")).unwrap();
        assert_eq!(caption(&[]), "MacBook is off");
        assert_eq!(caption(&["mac"]), "On MacBook · 98 MB");
        space::set_held(&reg, "ph", "h", Some("local")).unwrap();
        assert_eq!(caption(&["ph"]), "On Phone · 98 MB", "the one that is on");
        space::set_held(&reg, "s3", "h", Some("local")).unwrap();
        assert_eq!(caption(&["ph"]), "On Drive · 98 MB");
        space::set_held(&reg, "ws", "h", Some("local")).unwrap();
        assert_eq!(caption(&[]), "On this computer");

        let empty = places(&reg, &["mac"]).find(&files, &reg, id, "");
        assert_eq!(empty, Where::Nowhere);
        assert_eq!(empty.caption(0), "Not here yet");

        space::set_held(&reg, "node", "n", Some("local")).unwrap();
        let node = places(&reg, &[]).find(&files, &reg, id, "n");
        assert_eq!(node.caption(12 * MB), "On Drive · 12 MB");
    }

    #[test]
    fn a_working_copy_has_the_files_under_its_folder() {
        let files = LoroDoc::new();
        let reg = registry();
        let songs = tree::mkdir(&files, None, "Songs").unwrap();
        let harbour = tree::mkdir(&files, Some(songs), "Harbour").unwrap();
        let inside = file(&files, Some(harbour), "kick.wav", MB, "a");
        let beside = file(&files, Some(songs), "snare.wav", MB, "b");
        let copy = |device: &str| WorkingCopy {
            root: tree::id_string(harbour),
            device: device.into(),
            location: "loc".into(),
            sub: "Harbour".into(),
            added: 1,
        };
        working::bind(&reg, &copy("ws")).unwrap();
        let at = places(&reg, &["mac"]);
        assert_eq!(at.find(&files, &reg, inside, "a"), Where::Here);
        assert_eq!(at.find(&files, &reg, beside, "b"), Where::Nowhere);

        working::bind(&reg, &copy("mac")).unwrap();
        let on = places(&reg, &["mac"]).find(&files, &reg, inside, "a");
        assert_eq!(on, Where::On("MacBook".into()));
        let off = places(&reg, &[]).find(&files, &reg, inside, "a");
        assert_eq!(off, Where::Off("MacBook".into()));
    }

    #[test]
    fn a_file_on_a_computer_that_is_off_cannot_be_picked() {
        let files = LoroDoc::new();
        let reg = registry();
        file(&files, None, "kick.wav", MB, "h");
        file(&files, None, "new.wav", 0, "");
        space::set_held(&reg, "mac", "h", Some("local")).unwrap();
        let rows = rows(&tree::children(&files, None), "", &only(&[]), &kinds());
        let seen = |up: &[&str]| -> Vec<(String, bool)> {
            rows.iter()
                .map(|r| see(r, &files, &reg, &places(&reg, up), &only(&[])))
                .map(|s| (s.caption, s.away))
                .collect()
        };
        assert_eq!(
            seen(&[]),
            [
                ("MacBook is off".to_string(), true),
                ("Not here yet".to_string(), true)
            ]
        );
        assert_eq!(
            seen(&["mac"])[0],
            ("On MacBook · 1.0 MB".to_string(), false)
        );
    }

    #[test]
    fn nothing_is_called_off_before_the_registry_is_here() {
        let files = LoroDoc::new();
        let reg = registry();
        let id = file(&files, None, "kick.wav", 98 * MB, "h");
        let early = Places::read(&reg, HashSet::new(), None, false);
        let place = early.find(&files, &reg, id, "h");
        assert_eq!(place.caption(98 * MB), "98 MB");
        assert!(place.can_open());
    }

    #[test]
    fn a_folder_says_how_many_things_are_in_it() {
        let files = LoroDoc::new();
        let reg = registry();
        let songs = tree::mkdir(&files, None, "Songs").unwrap();
        let row = rows(&tree::children(&files, None), "", &only(&[]), &kinds()).remove(0);
        let caption =
            |words: &[&str]| see(&row, &files, &reg, &places(&reg, &[]), &only(words)).caption;
        assert_eq!(caption(&[]), "");
        file(&files, Some(songs), "kick.wav", 1, "a");
        assert_eq!(caption(&[]), "1 item");
        file(&files, Some(songs), "chart.pdf", 1, "b");
        assert_eq!(caption(&[]), "2 items");
        assert_eq!(caption(&["wav"]), "1 item", "only what the dialog offers");
        assert_eq!(items(MANY), "1,000+ items");
    }

    #[test]
    fn a_search_finds_every_word_at_any_depth() {
        let files = LoroDoc::new();
        let songs = tree::mkdir(&files, None, "Songs").unwrap();
        let kicks = tree::mkdir(&files, Some(songs), "Kick samples").unwrap();
        file(&files, Some(kicks), "Deep Kick 2.wav", 1, "a");
        file(&files, Some(songs), "snare.wav", 1, "b");
        file(&files, None, "kick.wav", 1, "c");
        let bin = tree::mkdir(&files, None, tree::TRASH).unwrap();
        file(&files, Some(bin), "old kick.wav", 1, "d");
        let all = below(&files, None, "", &only(&[]), &kinds());
        assert_eq!(
            names(&matching(&all, "kick")),
            ["Kick samples", "kick.wav", "Deep Kick 2.wav"]
        );
        let hit = matching(&all, " 2 KICK ").remove(0);
        assert_eq!(hit.path, "Songs/Kick samples/Deep Kick 2.wav");
        assert_eq!(folder_of(&hit.path), "Songs/Kick samples");
        assert_eq!(folder_of("kick.wav"), "");
        assert!(matching(&all, "hat").is_empty());
        let inside = below(&files, Some(songs), "Songs", &only(&["wav"]), &kinds());
        assert_eq!(
            names(&matching(&inside, "wav")),
            ["Deep Kick 2.wav", "snare.wav"]
        );
    }

    #[test]
    fn a_saved_file_keeps_its_extension() {
        let any = only(&[]);
        let name = |typed: &str| file_name(typed, "Song.wav", &any);
        assert_eq!(name("Mix").as_deref(), Some("Mix.wav"));
        assert_eq!(name("  Mix.wav ").as_deref(), Some("Mix.wav"));
        assert_eq!(name("Mix.WAV").as_deref(), Some("Mix.WAV"));
        assert_eq!(name("Mix v1.2").as_deref(), Some("Mix v1.2.wav"));
        assert_eq!(name("Mix.").as_deref(), Some("Mix.wav"));
        // Another extension the app asked for is a choice, not a slip.
        let both = only(&["wav", "flac"]);
        assert_eq!(
            file_name("Mix.flac", "Song.wav", &both).as_deref(),
            Some("Mix.flac")
        );
        assert_eq!(
            file_name("Makefile", "notes", &any).as_deref(),
            Some("Makefile")
        );
    }

    #[test]
    fn what_is_not_a_name_is_refused() {
        for typed in ["", "   ", "a/b", "/", ".", "..", ".wav", "a\nb"] {
            assert_eq!(file_name(typed, "Song.wav", &only(&[])), None, "{typed:?}");
        }
        assert_eq!(file_name(&"a".repeat(260), "Song.wav", &only(&[])), None);
        assert_eq!(folder_name(" New ", &[], true).as_deref(), Some("New"));
        assert_eq!(folder_name("a/b", &[], true), None);
        assert_eq!(folder_name("Trash", &[], true), None);
        assert_eq!(folder_name("Trash", &[], false).as_deref(), Some("Trash"));
    }

    #[test]
    fn a_name_that_is_taken_is_found() {
        let files = LoroDoc::new();
        let song = file(&files, None, "Song.wav", 7, "h");
        tree::mkdir(&files, None, "Stems.wav").unwrap();
        tree::create_page(&files, None, "Notes.wav", "p").unwrap();
        let entries = tree::children(&files, None);
        let save = |typed: &str| named(typed, "x.wav", &only(&["wav"]), &entries, true);
        match save("Song") {
            Named::Replaces(e) => assert_eq!(e.id, song),
            other => panic!("{other:?}"),
        }
        assert_eq!(save("Song").note(), "A file with this name is here");
        assert_eq!(save("Stems").note(), "A folder with this name is here");
        assert_eq!(save("Notes").note(), "A page with this name is here");
        assert_eq!(save("Song 2"), Named::New("Song 2.wav".into()));
        assert_eq!(save("a/b"), Named::No);
        assert_eq!(folder_name("Stems.wav", &entries, true), None);
    }

    #[test]
    fn a_start_folder_is_followed_as_far_as_it_goes() {
        let files = LoroDoc::new();
        let songs = tree::mkdir(&files, None, "Songs").unwrap();
        let harbour = tree::mkdir(&files, Some(songs), "Harbour").unwrap();
        file(&files, Some(songs), "kick.wav", 1, "a");
        assert_eq!(reach(&files, ""), (None, true));
        assert_eq!(reach(&files, "/Songs/Harbour/"), (Some(harbour), true));
        assert_eq!(reach(&files, "Songs/Lake"), (Some(songs), false));
        assert_eq!(reach(&files, "Songs/kick.wav"), (Some(songs), false));

        let way = trail(&files, Some(harbour)).unwrap();
        assert_eq!(
            way,
            [
                (songs, "Songs".to_string()),
                (harbour, "Harbour".to_string())
            ]
        );
        assert_eq!(path(&way), "Songs/Harbour");
        assert_eq!(trail(&files, None), Some(vec![]));
        tree::trash(&files, songs).unwrap();
        assert_eq!(trail(&files, Some(harbour)), None);
        assert_eq!(reach(&files, "Trash/Songs"), (None, false));
    }

    #[test]
    fn a_long_way_shows_its_ends() {
        let files = LoroDoc::new();
        let mut trail = Vec::new();
        for name in ["a", "b", "c", "d"] {
            trail.push((tree::mkdir(&files, None, name).unwrap(), name.to_string()));
        }
        let names = |n: usize| -> Vec<String> {
            let steps = steps(trail[..n].to_vec());
            steps.into_iter().map(|(_, name)| name).collect()
        };
        assert_eq!(names(0), ["Drive"]);
        assert_eq!(names(3), ["Drive", "a", "b", "c"]);
        assert_eq!(names(4), ["Drive", "…", "c", "d"]);
        assert_eq!(steps(trail.clone())[1].0, Some(trail[1].0));
    }

    #[test]
    fn sizes_in_words() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(999), "999 B");
        assert_eq!(human(1536), "1.5 KB");
        assert_eq!(human(98 * MB), "98 MB");
        assert_eq!(human(1023 * MB), "1.0 GB");
        assert_eq!(human(1229 * MB), "1.2 GB");
    }

    #[test]
    fn time_in_words() {
        assert_eq!(stretch(40), "40 s");
        assert_eq!(stretch(150), "3 min");
        assert_eq!(stretch(7800), "2 h 10 min");
    }

    #[test]
    fn a_long_name_keeps_its_ending() {
        assert_eq!(halves("kick.wav"), ("kick.wav", ""));
        assert_eq!(
            halves("Sunday morning rehearsal take 12.wav"),
            ("Sunday morning rehearsal tak", "e 12.wav")
        );
        assert_eq!(
            halves("A long folder name of ours"),
            ("A long folder name of ", "ours")
        );
        // The mark stays with its letter.
        let (head, tail) = halves("Une tres longue cafe\u{301}xyz");
        assert_eq!((head, tail), ("Une tres longue caf", "e\u{301}xyz"));
        assert_eq!(stem_units("Été.wav"), 3);
        assert_eq!(stem_units("Makefile"), 8);
    }

    #[test]
    fn a_window_of_rows_stays_inside_the_list() {
        assert_eq!(window(0, 5000), 0);
        assert_eq!(window(16, 5000), 0);
        assert_eq!(window(200, 5000), 184);
        assert_eq!(window(4990, 5000), 5000 - DRAWN);
        assert_eq!(window(40, 10), 0);
    }

    #[test]
    fn bytes_as_an_address() {
        assert_eq!(data_uri("a/b", b""), "data:a/b;base64,");
        assert_eq!(data_uri("a/b", b"M"), "data:a/b;base64,TQ==");
        assert_eq!(data_uri("a/b", b"Ma"), "data:a/b;base64,TWE=");
        assert_eq!(data_uri("a/b", b"Man!"), "data:a/b;base64,TWFuIQ==");
    }
}
