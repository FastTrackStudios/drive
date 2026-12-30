//! What changed between two versions of a document, in words a person
//! reads: text as what was written and taken out, values as what they were
//! and became, things (a task, an event, a file) by their names. It knows no
//! app's layout: names come from the usual keys (`title`, `name`, `label`),
//! and what has no name is counted.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use loro::event::{Diff, DiffBatch, ListDiffItem};
use loro::{
    Container, ContainerID, ContainerTrait, Frontiers, Index, LoroDoc, LoroResult, LoroValue,
    TextDelta, TreeExternalDiff, ValueOrContainer,
};

/// So many turns of writing in one sitting are told apart (two people
/// taking turns for hours); an even longer one shows its latest.
pub(super) const MAX_RUNS: usize = 240;

/// As many lines as a sitting is told in; the others are counted.
pub(super) const MAX_LINES: usize = 40;

/// As much as is shown of one text's changes: a book pasted in is not drawn
/// whole.
const MAX_CHARS: usize = 20_000;

/// The keys a thing's name is under.
const NAMES: [&str; 3] = ["title", "name", "label"];

/// Texts that are what a document is about: they need no label.
const BODIES: [&str; 3] = ["body", "text", "content"];

/// A one-line text up to this long reads better as "A to B".
const LINE_CHARS: usize = 80;

/// How much of the unchanged text is kept on each side of a change.
const AROUND_CHARS: usize = 40;

/// What one sitting did.
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    /// Empty: nothing a person would see.
    pub lines: Vec<Line>,
    /// How many lines there are besides.
    pub more: usize,
    /// `false`: a very long sitting, of which these are the latest changes.
    pub whole: bool,
}

/// One thing that changed.
#[derive(Clone, Debug, PartialEq)]
pub enum Line {
    /// A text: what was written and what was taken out, with a little of
    /// what stands around it. `of`: which one (empty: the document's own).
    Text { of: String, pieces: Vec<Piece> },
    /// A value: what it was and what it is now (either may be empty).
    Value { of: String, was: String, is: String },
    /// Something with a name.
    Thing { did: Did, name: String },
    /// Things without names, by the list they are in.
    Count { did: Did, n: usize, of: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Did {
    Added,
    Changed,
    Moved,
    Removed,
}

/// A stretch of text.
#[derive(Clone, Debug, PartialEq)]
pub struct Piece {
    pub mark: Mark,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// There before and after.
    Kept,
    Added,
    Removed,
}

/// What the changes made in `spans` (oldest first, each from one version to
/// a later one) come to, leaving out what happened between them. `copy` is
/// moved through them; the document it was copied from is not touched.
pub(super) fn between(copy: &LoroDoc, spans: &[(Frontiers, Frontiers)]) -> LoroResult<Vec<Line>> {
    let mut found = Found::default();
    let mut last: Option<&Frontiers> = None;
    for (from, to) in spans {
        if let Some(last) = last
            && !found.texts.is_empty()
        {
            found.meanwhile(&copy.diff(last, from)?);
        }
        copy.checkout(from)?;
        found.add(copy, &copy.diff(from, to)?);
        last = Some(to);
    }
    if let Some(last) = last {
        copy.checkout(last)?;
    }
    Ok(found.lines(copy))
}

/// A value, as far as it can be said.
#[derive(Clone, Debug, PartialEq)]
enum Shown {
    Nothing,
    Words(String),
    /// There, but nothing a person reads (a time in milliseconds, bytes).
    Unsaid,
}

impl Shown {
    fn words(self) -> Option<String> {
        match self {
            Shown::Nothing => Some(String::new()),
            Shown::Words(w) => Some(w),
            Shown::Unsaid => None,
        }
    }
}

/// A key of a map that changed.
struct Field {
    holder: ContainerID,
    key: String,
    was: Shown,
    is: Shown,
}

/// Something that came, went or moved.
struct Thing {
    did: Did,
    id: Option<ContainerID>,
    name: Option<String>,
    /// The list or map it is in.
    of: ContainerID,
}

/// Something in a list: a value, or a thing of its own.
#[derive(Clone, PartialEq)]
enum Entry {
    Thing(ContainerID),
    Value(LoroValue),
}

impl Entry {
    fn of(v: &ValueOrContainer) -> Entry {
        match v {
            ValueOrContainer::Container(c) => Entry::Thing(c.id()),
            ValueOrContainer::Value(v) => Entry::from_value(v),
        }
    }

    fn from_value(v: &LoroValue) -> Entry {
        match v {
            LoroValue::Container(id) => Entry::Thing(id.clone()),
            v => Entry::Value(v.clone()),
        }
    }
}

/// What is known so far of a sitting's changes.
#[derive(Default)]
struct Found {
    texts: Vec<(ContainerID, Vec<Piece>)>,
    /// Where in `texts` a text is.
    text_index: HashMap<ContainerID, usize>,
    fields: Vec<Field>,
    /// Where in `fields` a map's key is: an import changes tens of thousands.
    field_index: HashMap<(ContainerID, String), usize>,
    things: Vec<Thing>,
    /// Things made in the sitting: said once, by name, not key by key.
    made: HashSet<ContainerID>,
}

impl Found {
    /// Somebody else's changes: only so far as they move the texts around.
    fn meanwhile(&mut self, diff: &DiffBatch) {
        for (id, change) in diff.iter() {
            if let Diff::Text(delta) = change
                && let Some(at) = self.text_index.get(id)
            {
                apply(&mut self.texts[*at].1, delta, false);
            }
        }
    }

    /// The person's own changes, `copy` standing where they begin.
    fn add(&mut self, copy: &LoroDoc, diff: &DiffBatch) {
        for (id, change) in diff.iter() {
            self.note_made(copy, id, change);
        }
        for (id, change) in diff.iter() {
            if self.made.contains(id) {
                continue;
            }
            match change {
                Diff::Text(delta) => self.text(copy, id, delta),
                Diff::Map(map) => {
                    let mut keys: Vec<_> = map.updated.iter().collect();
                    keys.sort_by(|a, b| a.0.cmp(b.0));
                    for (key, is) in keys {
                        self.field(copy, id, key, is.as_ref());
                    }
                }
                Diff::List(items) => self.list(copy, id, items),
                Diff::Tree(tree) => {
                    for item in &tree.diff {
                        let did = match item.action {
                            TreeExternalDiff::Create { .. } => continue,
                            TreeExternalDiff::Move { .. } => Did::Moved,
                            TreeExternalDiff::Delete { .. } => Did::Removed,
                        };
                        let thing = item.target.associated_meta_container();
                        self.thing(copy, did, id, thing);
                    }
                }
                _ => {}
            }
        }
    }

    /// Remember the things a change brings into being.
    fn note_made(&mut self, copy: &LoroDoc, of: &ContainerID, change: &Diff<'_>) {
        let new: Vec<ContainerID> = match change {
            Diff::Map(map) => map
                .updated
                .values()
                .filter_map(|v| match v.as_ref().map(Entry::of) {
                    Some(Entry::Thing(id)) => Some(id),
                    _ => None,
                })
                .collect(),
            Diff::List(items) => items
                .iter()
                .flat_map(|i| match i {
                    ListDiffItem::Insert { insert, .. } => insert.as_slice(),
                    _ => &[],
                })
                .filter_map(|v| match Entry::of(v) {
                    Entry::Thing(id) => Some(id),
                    Entry::Value(_) => None,
                })
                .collect(),
            Diff::Tree(tree) => tree
                .diff
                .iter()
                .filter(|i| matches!(i.action, TreeExternalDiff::Create { .. }))
                .map(|i| i.target.associated_meta_container())
                .collect(),
            _ => Vec::new(),
        };
        for id in new {
            // One that is there already was only moved.
            if copy.get_path_to_container(&id).is_none() && self.made.insert(id.clone()) {
                self.things.push(Thing {
                    did: Did::Added,
                    id: Some(id),
                    name: None,
                    of: of.clone(),
                });
            }
        }
    }

    fn text(&mut self, copy: &LoroDoc, id: &ContainerID, delta: &[TextDelta]) {
        let next = self.texts.len();
        let at = *self.text_index.entry(id.clone()).or_insert(next);
        if at == next {
            let mut pieces = Vec::new();
            push(&mut pieces, Mark::Kept, &text_at(copy, id));
            self.texts.push((id.clone(), pieces));
        }
        apply(&mut self.texts[at].1, delta, true);
    }

    fn field(
        &mut self,
        copy: &LoroDoc,
        holder: &ContainerID,
        key: &str,
        is: Option<&ValueOrContainer>,
    ) {
        let was = match copy.get_container(holder.clone()) {
            Some(Container::Map(m)) => m.get(key).as_ref().map(Entry::of),
            _ => None,
        };
        let is = is.map(Entry::of);
        if was == is {
            return;
        }
        if let Some(Entry::Thing(gone)) = &was {
            self.thing(copy, Did::Removed, holder, gone.clone());
        }
        let say = |e: &Option<Entry>| match e {
            Some(Entry::Value(v)) => shown(v),
            _ => Shown::Nothing,
        };
        // A thing in its place, or gone from it, is said as that thing.
        if matches!(is, Some(Entry::Thing(_)))
            || (is.is_none() && matches!(was, Some(Entry::Thing(_))))
        {
            return;
        }
        let (was, is) = (say(&was), say(&is));
        let next = self.fields.len();
        let at = *self
            .field_index
            .entry((holder.clone(), key.to_string()))
            .or_insert(next);
        match self.fields.get_mut(at) {
            Some(field) => field.is = is,
            None => self.fields.push(Field {
                holder: holder.clone(),
                key: key.to_string(),
                was,
                is,
            }),
        }
    }

    fn list(&mut self, copy: &LoroDoc, id: &ContainerID, items: &[ListDiffItem]) {
        let old = match copy.get_container(id.clone()) {
            Some(Container::List(l)) => l.to_vec(),
            Some(Container::MovableList(l)) => l.to_vec(),
            _ => Vec::new(),
        };
        let (mut at, mut gone, mut came) = (0, Vec::new(), Vec::new());
        for item in items {
            match item {
                ListDiffItem::Retain { retain } => at += retain,
                ListDiffItem::Delete { delete } => {
                    gone.extend(old.iter().skip(at).take(*delete).map(Entry::from_value));
                    at += delete;
                }
                ListDiffItem::Insert { insert, .. } => came.extend(insert.iter().map(Entry::of)),
            }
        }
        for entry in came {
            // Taken out here and put back there: moved.
            let did = match gone.iter().position(|g| *g == entry) {
                Some(i) => {
                    gone.remove(i);
                    Did::Moved
                }
                None => Did::Added,
            };
            self.entry(copy, did, id, entry);
        }
        for entry in gone {
            self.entry(copy, Did::Removed, id, entry);
        }
    }

    fn entry(&mut self, copy: &LoroDoc, did: Did, of: &ContainerID, entry: Entry) {
        match entry {
            // `note_made` has it.
            Entry::Thing(_) if did == Did::Added => {}
            Entry::Thing(id) => self.thing(copy, did, of, id),
            Entry::Value(v) => self.things.push(Thing {
                did,
                id: None,
                name: match shown(&v) {
                    Shown::Words(w) => Some(w),
                    _ => None,
                },
                of: of.clone(),
            }),
        }
    }

    /// Something that was there and went or moved, by the name it had.
    fn thing(&mut self, copy: &LoroDoc, did: Did, of: &ContainerID, id: ContainerID) {
        self.things.push(Thing {
            did,
            name: name_of(copy, &id),
            id: Some(id),
            of: of.clone(),
        });
    }

    /// All of it in words, `copy` standing where the sitting ended.
    fn lines(self, copy: &LoroDoc) -> Vec<Line> {
        let Found {
            texts,
            fields,
            things,
            made,
            ..
        } = self;
        let mut out = Vec::new();
        let mut counts: BTreeMap<(String, Did), usize> = BTreeMap::new();
        for f in fields {
            let (Some(was), Some(is)) = (f.was.words(), f.is.words()) else {
                continue;
            };
            if was == is {
                continue;
            }
            let Some(path) = copy.get_path_to_container(&f.holder) else {
                continue;
            };
            let thing = named(copy, &path);
            let of = if opaque(&f.key) || (thing.is_none() && path.len() > 1) {
                *counts.entry((root_of(&path), Did::Changed)).or_default() += 1;
                continue;
            } else if NAMES.contains(&f.key.as_str()) {
                label(None, &f.key)
            } else {
                label(thing, &f.key)
            };
            out.push(Line::Value { of, was, is });
        }
        for (id, pieces) in texts {
            let Some(path) = copy.get_path_to_container(&id) else {
                continue;
            };
            if pieces.iter().all(|p| p.mark == Mark::Kept) {
                continue;
            }
            let key = path
                .iter()
                .rev()
                .find_map(|(_, i)| match i {
                    Index::Key(k) => Some(k.to_string()),
                    _ => None,
                })
                .unwrap_or_default();
            let thing = named(copy, &path[..path.len().saturating_sub(1)]);
            let body = BODIES.contains(&key.as_str());
            let of = match (body, NAMES.contains(&key.as_str())) {
                (true, _) => label(thing, ""),
                (_, true) => label(None, &key),
                _ => label(thing, &key),
            };
            let (was, is) = (
                without(&pieces, Mark::Added),
                without(&pieces, Mark::Removed),
            );
            if !body && one_line(&was) && one_line(&is) {
                out.push(Line::Value { of, was, is });
            } else {
                out.push(Line::Text {
                    of,
                    pieces: at_most(condensed(pieces), MAX_CHARS),
                });
            }
        }
        for t in things {
            // Part of something new, or gone again before the sitting ended.
            let new = t.id.as_ref().is_some_and(|id| made.contains(id));
            if made.contains(&t.of) || (new && t.did != Did::Added) {
                continue;
            }
            let name = if t.did == Did::Added {
                match &t.id {
                    Some(id) if copy.get_path_to_container(id).is_none() => continue,
                    Some(id) => name_of(copy, id),
                    None => t.name,
                }
            } else {
                t.name
            };
            match name {
                Some(name) => out.push(Line::Thing { did: t.did, name }),
                None => {
                    let of = copy
                        .get_path_to_container(&t.of)
                        .map(|p| root_of(&p))
                        .unwrap_or_default();
                    *counts.entry((of, t.did)).or_default() += 1;
                }
            }
        }
        out.extend(
            counts
                .into_iter()
                .map(|((of, did), n)| Line::Count { did, n, of }),
        );
        out
    }
}

/// A text as it is where `copy` stands; empty before it was made.
fn text_at(copy: &LoroDoc, id: &ContainerID) -> String {
    if copy.get_path_to_container(id).is_none() {
        return String::new();
    }
    match copy.get_container(id.clone()) {
        Some(Container::Text(t)) => t.to_string(),
        _ => String::new(),
    }
}

/// What a thing is called, if it says.
fn name_of(copy: &LoroDoc, id: &ContainerID) -> Option<String> {
    let Some(Container::Map(map)) = copy.get_container(id.clone()) else {
        return None;
    };
    NAMES.iter().find_map(|key| {
        let name = match map.get(key)? {
            ValueOrContainer::Value(LoroValue::String(s)) => s.to_string(),
            ValueOrContainer::Container(Container::Text(t)) => t.to_string(),
            _ => return None,
        };
        let name = short(&name, LINE_CHARS);
        (!name.is_empty()).then_some(name)
    })
}

/// The name of the nearest thing on a path that has one, from its end up.
fn named(copy: &LoroDoc, path: &[(ContainerID, Index)]) -> Option<String> {
    path.iter()
        .skip(1)
        .rev()
        .find_map(|(id, _)| name_of(copy, id))
}

/// The part of the document a path is in, in words.
fn root_of(path: &[(ContainerID, Index)]) -> String {
    match path.first() {
        Some((_, Index::Key(k))) => plain(k),
        _ => String::new(),
    }
}

fn label(thing: Option<String>, key: &str) -> String {
    match thing {
        Some(t) if key.is_empty() => t,
        Some(t) => format!("{t} · {}", plain(key)),
        None => plain(key),
    }
}

/// `due_date` as a person writes it.
fn plain(key: &str) -> String {
    key.replace(['_', '-'], " ")
}

/// A key that is an id, not a word.
fn opaque(key: &str) -> bool {
    let digits = key.chars().filter(char::is_ascii_digit).count();
    key.contains(':') || key.len() > 24 || digits == key.len() || (digits > 0 && key.len() > 8)
}

/// A value that is an id or a hash, not words: long, in one piece, with
/// digits in it.
fn id_like(s: &str) -> bool {
    s.len() >= 20
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '@'))
        && s.chars().any(|c| c.is_ascii_digit())
}

fn shown(v: &LoroValue) -> Shown {
    // Milliseconds since the epoch, from 2001 on.
    let time = |n: i64| (1_000_000_000_000..10_000_000_000_000).contains(&n);
    match v {
        LoroValue::Null => Shown::Nothing,
        LoroValue::Bool(b) => Shown::Words(if *b { "yes" } else { "no" }.to_string()),
        LoroValue::I64(n) if time(*n) => Shown::Unsaid,
        LoroValue::I64(n) => Shown::Words(n.to_string()),
        LoroValue::Double(n) if time(*n as i64) => Shown::Unsaid,
        LoroValue::Double(n) => Shown::Words(((n * 100.0).round() / 100.0).to_string()),
        LoroValue::String(s) if id_like(s) => Shown::Unsaid,
        LoroValue::String(s) => match short(s, LINE_CHARS) {
            s if s.is_empty() => Shown::Nothing,
            s => Shown::Words(s),
        },
        LoroValue::List(items) => match items.len() {
            0 => Shown::Nothing,
            1 => Shown::Words("1 item".to_string()),
            n => Shown::Words(format!("{n} items")),
        },
        LoroValue::Map(_) | LoroValue::Binary(_) | LoroValue::Container(_) => Shown::Unsaid,
    }
}

/// On one line, at most `n` characters.
fn short(s: &str, n: usize) -> String {
    let line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= n {
        return line;
    }
    let cut: String = line.chars().take(n).collect();
    format!("{}…", cut.trim_end())
}

fn one_line(s: &str) -> bool {
    !s.contains('\n') && s.chars().count() <= LINE_CHARS
}

/// The text without the pieces marked `mark`.
fn without(pieces: &[Piece], mark: Mark) -> String {
    pieces
        .iter()
        .filter(|p| p.mark != mark)
        .map(|p| p.text.as_str())
        .collect()
}

fn push(pieces: &mut Vec<Piece>, mark: Mark, text: &str) {
    if text.is_empty() {
        return;
    }
    match pieces.last_mut() {
        Some(p) if p.mark == mark => p.text.push_str(text),
        _ => pieces.push(Piece {
            mark,
            text: text.to_string(),
        }),
    }
}

/// Take the next `n` characters that are in the text now off its front,
/// each stretch to `each`; what was taken out earlier goes to it as it is.
fn take(rest: &mut VecDeque<Piece>, mut n: usize, mut each: impl FnMut(Mark, &str)) {
    while n > 0 {
        let Some(mut piece) = rest.pop_front() else {
            return;
        };
        if piece.mark == Mark::Removed {
            each(piece.mark, &piece.text);
            continue;
        }
        let cut = piece.text.char_indices().nth(n).map(|(i, _)| i);
        match cut {
            Some(cut) => {
                let later = piece.text.split_off(cut);
                rest.push_front(Piece {
                    mark: piece.mark,
                    text: later,
                });
                n = 0;
            }
            None => n -= piece.text.chars().count(),
        }
        each(piece.mark, &piece.text);
    }
}

/// Apply a change to a marked text. The person's own (`own`) leaves marks;
/// anybody else's only changes what the text is.
fn apply(pieces: &mut Vec<Piece>, delta: &[TextDelta], own: bool) {
    // What goes is read before what comes in its place; Loro says the
    // latter first.
    let mut steps: Vec<&TextDelta> = delta.iter().collect();
    for i in 1..steps.len() {
        if let (TextDelta::Insert { .. }, TextDelta::Delete { .. }) = (steps[i - 1], steps[i]) {
            steps.swap(i - 1, i);
        }
    }
    let mut rest: VecDeque<Piece> = std::mem::take(pieces).into();
    for d in steps {
        match d {
            TextDelta::Retain { retain, .. } => {
                take(&mut rest, *retain, |mark, text| push(pieces, mark, text));
            }
            TextDelta::Insert { insert, .. } => {
                push(pieces, if own { Mark::Added } else { Mark::Kept }, insert);
            }
            TextDelta::Delete { delete } => take(&mut rest, *delete, |mark, text| match mark {
                Mark::Removed => push(pieces, mark, text),
                Mark::Kept if own => push(pieces, Mark::Removed, text),
                // Written in this sitting and gone again, or somebody else's
                // to take out.
                _ => {}
            }),
        }
    }
    for p in rest {
        push(pieces, p.mark, &p.text);
    }
}

/// The changes with only a little of the text between them.
fn condensed(pieces: Vec<Piece>) -> Vec<Piece> {
    let last = pieces.len().saturating_sub(1);
    pieces
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            if p.mark != Mark::Kept {
                return p;
            }
            let chars: Vec<char> = p.text.chars().collect();
            let before = if i == 0 { 0 } else { AROUND_CHARS };
            let after = if i == last { 0 } else { AROUND_CHARS };
            if chars.len() <= before + after + 1 {
                return p;
            }
            let head: String = chars[..before].iter().collect();
            let tail: String = chars[chars.len() - after..].iter().collect();
            Piece {
                mark: Mark::Kept,
                text: format!("{head}…{tail}"),
            }
        })
        .collect()
}

/// The first `chars` characters, and that there are more.
fn at_most(pieces: Vec<Piece>, chars: usize) -> Vec<Piece> {
    let mut left = chars;
    let mut out = Vec::new();
    for p in pieces {
        let n = p.text.chars().count();
        if n > left {
            let start: String = p.text.chars().take(left).collect();
            push(&mut out, p.mark, &start);
            push(&mut out, Mark::Kept, "…");
            break;
        }
        left -= n;
        out.push(p);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retain(retain: usize) -> TextDelta {
        TextDelta::Retain {
            retain,
            attributes: None,
        }
    }

    fn insert(text: &str) -> TextDelta {
        TextDelta::Insert {
            insert: text.to_string(),
            attributes: None,
        }
    }

    fn marked(pieces: &[Piece]) -> String {
        pieces
            .iter()
            .map(|p| match p.mark {
                Mark::Kept => p.text.clone(),
                Mark::Added => format!("[+{}]", p.text),
                Mark::Removed => format!("[-{}]", p.text),
            })
            .collect()
    }

    #[test]
    fn a_text_keeps_marks_through_other_peoples_edits() {
        let mut t = Vec::new();
        push(&mut t, Mark::Kept, "héllo world");
        // Her own: "hello" goes, "Good morning" comes.
        apply(
            &mut t,
            &[TextDelta::Delete { delete: 5 }, insert("Good morning")],
            true,
        );
        assert_eq!(marked(&t), "[-héllo][+Good morning] world");
        // Somebody else puts a word in front and takes "world" out.
        apply(
            &mut t,
            &[
                insert("♪ "),
                retain(13),
                TextDelta::Delete { delete: 5 },
                insert("all"),
            ],
            false,
        );
        assert_eq!(marked(&t), "♪ [-héllo][+Good morning] all");
        // She takes back half of what she wrote: it was never there.
        apply(&mut t, &[retain(6), TextDelta::Delete { delete: 8 }], true);
        assert_eq!(marked(&t), "♪ [-héllo][+Good] all");
    }

    #[test]
    fn a_long_text_is_shown_around_its_changes() {
        let long = "word ".repeat(100);
        let mut t = Vec::new();
        push(&mut t, Mark::Kept, &long);
        apply(&mut t, &[retain(250), insert("NEW ")], true);
        let shown = condensed(t);
        assert_eq!(shown.len(), 3);
        assert_eq!(shown[0].text.chars().count(), AROUND_CHARS + 1);
        assert!(shown[0].text.starts_with('…') && shown[2].text.ends_with('…'));
        assert_eq!(shown[1].text, "NEW ");
    }

    #[test]
    fn what_goes_is_read_before_what_comes_in_its_place() {
        let mut t = Vec::new();
        push(&mut t, Mark::Kept, "Buy milk today");
        // As Loro says it.
        let delta = [
            retain(4),
            insert("bread"),
            TextDelta::Delete { delete: 4 },
            retain(6),
        ];
        apply(&mut t, &delta, true);
        assert_eq!(marked(&t), "Buy [-milk][+bread] today");
    }

    #[test]
    fn a_book_pasted_in_is_not_drawn_whole() {
        let mut t = Vec::new();
        push(&mut t, Mark::Removed, "é");
        push(&mut t, Mark::Added, &"é".repeat(50));
        assert_eq!(at_most(t.clone(), 51), t);
        let cut = at_most(t, 11);
        assert_eq!(marked(&cut), format!("[-é][+{}]…", "é".repeat(10)));
    }

    #[test]
    fn ids_are_not_words() {
        assert!(id_like(&"0a1b".repeat(16)));
        assert!(!id_like("Paper Boats, second mix of 2026"));
        assert!(!id_like("Untitled"));
        assert!(opaque("01928374"));
        assert!(opaque("a8f3c2d19e"));
        assert!(opaque("studio:song:x"));
        assert!(!opaque("title"));
        assert!(!opaque("due_date"));
        assert!(!opaque("verse2"));
    }
}
