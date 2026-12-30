//! Whether everything that changed on a device is anywhere else yet, as the
//! device says it itself: so a person can tell whether that computer can be
//! turned off (drive#264).
//!
//! Kept in the space's registry as one short JSON text beside what it is
//! about: `working.<root>.status` for a working copy, `devices.<id>.status`
//! for files waiting outside them. Written by that device only, and only
//! when it is news ([`Status::is_news`]): every edit of the registry goes to
//! every device. What changes all the time (when the folder was last looked
//! at) is in the device's presence instead ([`Around`]).

use loro::{LoroDoc, LoroMap, LoroResult, LoroValue, ValueOrContainer};
use serde::{Deserialize, Serialize};

use crate::working::{self, WorkingCopy};

const KEY: &str = "status";

/// How often the count of what is still to send is said again while only
/// that changes (ms).
const COUNT_EVERY: i64 = 30_000;

/// The longest error kept, in characters.
const ERROR_LEN: usize = 200;

/// Files whose bytes only this device has, waiting to be sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sending {
    pub files: usize,
    pub bytes: u64,
    /// Of those, the ones whose last try failed.
    #[serde(skip_serializing_if = "is_default")]
    pub failed: usize,
}

/// Files missing on one side: how many, and the paths of the first few.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Missing {
    pub files: usize,
    pub names: Vec<String>,
}

impl Missing {
    /// How many paths are kept.
    pub const NAMES: usize = 5;

    pub fn add(&mut self, rel: &str) {
        self.files += 1;
        if self.names.len() < Self::NAMES {
            self.names.push(rel.to_string());
        }
    }
}

/// Files a pass would have sent to a trash and left alone, being more than a
/// few at once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeldBack {
    /// Gone from the folder on disk, still in the Drive.
    #[serde(skip_serializing_if = "is_default")]
    pub on_disk: Missing,
    /// Gone from the Drive, still in the folder on disk.
    #[serde(skip_serializing_if = "is_default")]
    pub in_drive: Missing,
}

impl HeldBack {
    pub fn count(&self) -> usize {
        self.on_disk.files + self.in_drive.files
    }
}

/// How a working copy stands (or, for a device, what waits outside them).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    /// The working copy it is about, by when that was made: one made again
    /// at the same folder begins without a status.
    #[serde(skip_serializing_if = "is_default")]
    pub added: i64,
    /// When it was said (ms).
    pub at: i64,
    #[serde(skip_serializing_if = "is_default")]
    pub sending: Sending,
    #[serde(skip_serializing_if = "is_default")]
    pub held_back: HeldBack,
    /// What went wrong in the last pass.
    #[serde(skip_serializing_if = "is_default")]
    pub error: Option<String>,
    /// The node runs on this same device: what it holds is on this disk.
    #[serde(skip_serializing_if = "is_default")]
    pub own_node: bool,
    /// Bytes this device is to keep and has no room for.
    #[serde(skip_serializing_if = "is_default")]
    pub no_room: u64,
    /// The last answer about files held back that a pass took up
    /// ([`working::Request::at`]).
    #[serde(skip_serializing_if = "is_default")]
    pub answered: i64,
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

impl Status {
    /// `e`, cut to what fits in a line.
    #[must_use]
    pub fn with_error(mut self, e: Option<&str>) -> Status {
        self.error = e.map(|e| e.chars().take(ERROR_LEN).collect());
        self
    }

    /// Whether to say this now, after `said`: at once when something begins,
    /// ends or goes wrong; when only the count of what is still to send
    /// changed, every half a minute.
    pub fn is_news(&self, said: Option<&Status>) -> bool {
        let Some(said) = said else { return true };
        self.without_counts() != said.without_counts()
            || (self.sending != said.sending && (self.at - said.at).abs() >= COUNT_EVERY)
    }

    fn without_counts(&self) -> Status {
        Status {
            at: 0,
            sending: Sending {
                files: self.sending.files.min(1),
                bytes: 0,
                failed: self.sending.failed.min(1),
            },
            no_room: self.no_room.min(1),
            ..self.clone()
        }
    }

    /// Whether every change is with the node or a storage: nothing waits to
    /// be sent or looked at, was held back, or went wrong.
    pub fn is_level(&self, around: &Around) -> bool {
        self.sending.files == 0
            && self.held_back.count() == 0
            && self.error.is_none()
            && !around.changed
            && !around.cut_off
    }

    fn and(mut self, other: Status) -> Status {
        self.at = self.at.max(other.at);
        self.sending.files += other.sending.files;
        self.sending.bytes = self.sending.bytes.saturating_add(other.sending.bytes);
        self.sending.failed += other.sending.failed;
        for (mine, theirs) in [
            (&mut self.held_back.on_disk, other.held_back.on_disk),
            (&mut self.held_back.in_drive, other.held_back.in_drive),
        ] {
            mine.files += theirs.files;
            mine.names.extend(theirs.names);
            mine.names.truncate(Missing::NAMES);
        }
        self.error = self.error.or(other.error);
        self.own_node |= other.own_node;
        self.no_room = self.no_room.saturating_add(other.no_room);
        self
    }
}

// ── In the registry ─────────────────────────────────────────────────────

fn child(m: &LoroMap, k: &str) -> Option<LoroMap> {
    match m.get(k) {
        Some(ValueOrContainer::Container(c)) => c.into_map().ok(),
        _ => None,
    }
}

fn read(entry: &LoroMap) -> Option<Status> {
    match entry.get(KEY) {
        Some(ValueOrContainer::Value(LoroValue::String(s))) => serde_json::from_str(&s).ok(),
        _ => None,
    }
}

/// (An entry that is gone is not made again.)
fn write(entry: Option<LoroMap>, now: &Status) -> LoroResult<bool> {
    let Some(entry) = entry.filter(|m| now.is_news(read(m).as_ref())) else {
        return Ok(false);
    };
    entry.insert(KEY, serde_json::to_string(now).unwrap_or_default())?;
    Ok(true)
}

/// Say how working copy `w` stands. `false`: no news, or it is no working
/// copy any more; nothing was written.
pub fn say(doc: &LoroDoc, w: &WorkingCopy, now: &Status) -> LoroResult<bool> {
    let now = Status {
        added: w.added,
        ..now.clone()
    };
    write(child(&doc.get_map("working"), &w.root), &now)
}

/// Say what waits on `device` outside its working copies. `false`: nothing
/// was written.
pub fn say_queue(doc: &LoroDoc, device: &str, now: &Status) -> LoroResult<bool> {
    write(child(&doc.get_map("devices"), device), now)
}

/// How working copy `w` stands; `None`: its device has not said yet, or its
/// Drive is an older one that does not.
pub fn of(doc: &LoroDoc, w: &WorkingCopy) -> Option<Status> {
    read(&child(&doc.get_map("working"), &w.root)?).filter(|s| s.added == w.added)
}

/// The answer about `w`'s held-back files that its device is still to take
/// up.
pub fn unanswered(doc: &LoroDoc, w: &WorkingCopy) -> Option<working::Request> {
    let used = of(doc, w).map_or(0, |s| s.answered);
    working::asked(doc, w).filter(|r| r.at != used)
}

/// What waits on `device` outside its working copies.
pub fn of_queue(doc: &LoroDoc, device: &str) -> Option<Status> {
    read(&child(&doc.get_map("devices"), device)?)
}

/// How `device` stands altogether: its queue and every working copy of its.
/// `None` when any of them is not known.
pub fn of_device(doc: &LoroDoc, device: &str) -> Option<Status> {
    working::working_copies(doc)
        .iter()
        .filter(|w| w.device == device)
        .try_fold(of_queue(doc, device)?, |all, w| Some(all.and(of(doc, w)?)))
}

// ── In words ────────────────────────────────────────────────────────────

/// What a [`Status`] does not say, because it changes without news: from the
/// device's presence, the tree, and where it is read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Around {
    /// The device is not connected: when it was last seen, in words (empty:
    /// not known).
    pub gone: Option<String>,
    /// Files there are two versions of ([`crate::versions`]).
    pub conflicts: usize,
    /// How long ago its folders were last looked through (ms).
    pub checked: Option<i64>,
    /// Something changed in them since, and was not looked at yet.
    pub changed: bool,
    /// Read on the device itself, while it cannot reach the node.
    pub cut_off: bool,
    /// Read on the device itself.
    pub here: bool,
}

/// `status` in one line; `size` writes a number of bytes.
pub fn line(status: &Status, around: &Around, size: impl Fn(u64) -> String) -> String {
    let mut parts: Vec<String> = Vec::new();
    let waiting = status.sending.files;
    if around.gone.is_some() {
        parts.push(match waiting {
            0 => "offline".into(),
            n => format!("went offline with {} only on its disk", files(n)),
        });
    } else if waiting > 0 {
        let verb = if around.cut_off {
            "waiting to send"
        } else {
            "sending"
        };
        parts.push(format!(
            "{verb} {} ({})",
            files(waiting),
            size(status.sending.bytes)
        ));
        if status.sending.failed > 0 {
            parts.push(format!("{} failed, trying again", status.sending.failed));
        }
    }
    if around.conflicts > 0 {
        parts.push(format!(
            "{} changed on two computers",
            files(around.conflicts)
        ));
    }
    match status.held_back.count() {
        0 => {}
        1 => parts.push("1 deletion held back".into()),
        n => parts.push(format!("{n} deletions held back")),
    }
    if status.no_room > 0 {
        parts.push(format!(
            "no room for {} it is to keep",
            size(status.no_room)
        ));
    }
    if let Some(e) = &status.error {
        parts.push(format!("not synced: {e}"));
    }
    match &around.gone {
        Some(seen) if seen.is_empty() => {}
        Some(seen) => parts.push(format!("last seen {seen}")),
        None => parts.extend(for_one_connected(status, around, parts.is_empty())),
    }
    with_a_capital(&parts.join(" · "))
}

/// The end of the line for a device that is there: whether it can be turned
/// off. `quiet`: nothing was said before it.
fn for_one_connected(status: &Status, around: &Around, quiet: bool) -> Vec<String> {
    let mut parts: Vec<&str> = Vec::new();
    if around.changed {
        parts.push("checking a change");
    }
    if around.cut_off {
        parts.push("not connected to the server");
    }
    if status.sending.files > 0 {
        parts.push("don't shut down yet");
    }
    if status.is_level(around) {
        if quiet {
            parts.push("up to date");
        }
        parts.push(match (status.own_node, around.here) {
            (false, _) => "safe to shut down",
            (true, true) => "the server runs on this computer",
            (true, false) => "the server runs on it",
        });
    }
    let mut parts: Vec<String> = parts.into_iter().map(String::from).collect();
    if status.sending.files == 0
        && let Some(ago) = around.checked.and_then(ago)
    {
        parts.push(format!("checked {ago}"));
    }
    parts
}

/// `3 min ago`; `None` for less than two minutes: that is now.
pub fn ago(ms: i64) -> Option<String> {
    const MIN: i64 = 60_000;
    match ms / MIN {
        ..2 => None,
        m @ 2..60 => Some(format!("{m} min ago")),
        m @ 60..1440 => Some(format!("{} h ago", m / 60)),
        m @ 1440..2880 => Some(format!("{} day ago", m / 1440)),
        m => Some(format!("{} days ago", m / 1440)),
    }
}

fn files(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

fn with_a_capital(s: &str) -> String {
    let mut chars = s.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{space, working::bind};

    fn copy(root: &str, added: i64) -> WorkingCopy {
        WorkingCopy {
            root: root.into(),
            device: "ws".into(),
            location: "loc".into(),
            sub: String::new(),
            added,
        }
    }

    fn device(doc: &LoroDoc, id: &str) {
        let d = space::Device {
            id: id.into(),
            name: "Studio PC".into(),
            kind: "desktop".into(),
            os: "linux".into(),
            roles: Vec::new(),
            approved_by: String::new(),
            added: 1,
        };
        space::add_device(doc, &d).unwrap();
    }

    fn sending(files: usize, at: i64) -> Status {
        Status {
            at,
            sending: Sending {
                files,
                bytes: files as u64 * 1000,
                failed: 0,
            },
            ..Default::default()
        }
    }

    fn held(on_disk: usize, in_drive: usize) -> HeldBack {
        let mut h = HeldBack::default();
        (0..on_disk).for_each(|i| h.on_disk.add(&format!("take {i}.wav")));
        (0..in_drive).for_each(|i| h.in_drive.add(&format!("mix {i}.wav")));
        h
    }

    fn words(s: &Status, a: &Around) -> String {
        line(s, a, |n| format!("{n} B"))
    }

    #[test]
    fn a_status_is_written_when_it_is_news_and_not_otherwise() {
        let doc = LoroDoc::new();
        let w = copy("1@1", 7);
        assert!(!say(&doc, &w, &Status::default()).unwrap(), "no such copy");
        assert!(working::working_copies(&doc).is_empty(), "nor made one");
        bind(&doc, &w).unwrap();
        assert_eq!(of(&doc, &w), None);
        assert!(say(&doc, &w, &sending(0, 1000)).unwrap());
        doc.commit();
        let before = doc.oplog_vv();
        // The next pass changed nothing: nothing is written.
        assert!(!say(&doc, &w, &sending(0, 900_000)).unwrap());
        doc.commit();
        assert_eq!(doc.oplog_vv(), before);
        // Something begins, and ends: at once. Its count: now and then.
        assert!(say(&doc, &w, &sending(3, 900_001)).unwrap());
        assert!(!say(&doc, &w, &sending(2, 901_000)).unwrap());
        assert!(say(&doc, &w, &sending(2, 940_000)).unwrap());
        assert!(say(&doc, &w, &sending(0, 940_001)).unwrap());
        assert_eq!(of(&doc, &w).unwrap().sending, Sending::default());
    }

    #[test]
    fn a_disk_with_no_room_for_what_it_is_to_keep_is_news_and_said() {
        let doc = LoroDoc::new();
        device(&doc, "ws");
        let full = |no_room, at| Status {
            at,
            no_room,
            ..Status::default()
        };
        assert!(say_queue(&doc, "ws", &full(0, 1)).unwrap());
        assert!(say_queue(&doc, "ws", &full(700, 2)).unwrap());
        // A little more of it is no news.
        assert!(!say_queue(&doc, "ws", &full(900, 3)).unwrap());
        let said = of_device(&doc, "ws").unwrap();
        assert_eq!(
            words(&said, &Around::default()),
            "No room for 700 B it is to keep · safe to shut down"
        );
        assert!(say_queue(&doc, "ws", &full(0, 4)).unwrap());
    }

    #[test]
    fn a_copy_made_again_does_not_stand_as_the_old_one_did() {
        let doc = LoroDoc::new();
        bind(&doc, &copy("1@1", 7)).unwrap();
        say(&doc, &copy("1@1", 7), &sending(0, 1)).unwrap();
        bind(&doc, &copy("1@1", 8)).unwrap();
        assert_eq!(of(&doc, &copy("1@1", 8)), None);
        assert!(say(&doc, &copy("1@1", 8), &sending(0, 2)).unwrap());
    }

    #[test]
    fn a_device_stands_as_all_it_has_and_is_unknown_while_a_part_is() {
        let doc = LoroDoc::new();
        device(&doc, "ws");
        assert_eq!(of_device(&doc, "ws"), None, "an older Drive says nothing");
        assert!(!say_queue(&doc, "gone", &sending(1, 1)).unwrap());
        assert_eq!(space::devices(&doc).len(), 1);
        say_queue(&doc, "ws", &sending(1, 1)).unwrap();
        let (a, b) = (copy("1@1", 7), copy("2@1", 7));
        bind(&doc, &a).unwrap();
        bind(&doc, &b).unwrap();
        let held = Status {
            held_back: held(30, 4),
            ..sending(2, 5)
        };
        say(&doc, &a, &held).unwrap();
        assert_eq!(of_device(&doc, "ws"), None, "one has not said yet");
        say(&doc, &b, &sending(4, 9)).unwrap();
        let all = of_device(&doc, "ws").unwrap();
        assert_eq!((all.sending.files, all.held_back.count()), (7, 34));
        assert_eq!(all.held_back.on_disk.names.len(), Missing::NAMES);
        assert_eq!(all.at, 9);
    }

    #[test]
    fn an_answer_waits_until_the_device_says_it_used_it() {
        let doc = LoroDoc::new();
        let w = copy("1@1", 7);
        bind(&doc, &w).unwrap();
        assert_eq!(unanswered(&doc, &w), None);
        working::ask(&doc, &w, working::Answer::Remove, 34, "Laptop").unwrap();
        let at = unanswered(&doc, &w).unwrap().at;
        say(&doc, &w, &sending(0, 1)).unwrap();
        assert!(unanswered(&doc, &w).is_some());
        let used = Status {
            answered: at,
            ..sending(0, 2)
        };
        assert!(say(&doc, &w, &used).unwrap());
        assert_eq!(unanswered(&doc, &w), None);
    }

    #[test]
    fn a_status_from_a_newer_or_older_drive_is_still_read() {
        let doc = LoroDoc::new();
        let w = copy("1@1", 7);
        bind(&doc, &w).unwrap();
        let m = child(&doc.get_map("working"), "1@1").unwrap();
        m.insert(KEY, r#"{"added":7,"sending":{"files":2},"later":[1]}"#)
            .unwrap();
        assert_eq!(of(&doc, &w).unwrap().sending.files, 2);
        m.insert(KEY, "not json").unwrap();
        assert_eq!(of(&doc, &w), None);
    }

    #[test]
    fn the_line_says_whether_the_computer_can_be_turned_off() {
        let here = Around {
            here: true,
            ..Default::default()
        };
        let level = Status::default();
        assert_eq!(words(&level, &here), "Up to date · safe to shut down");
        let own = Status {
            own_node: true,
            ..Default::default()
        };
        assert_eq!(
            words(&own, &here),
            "Up to date · the server runs on this computer"
        );
        assert_eq!(
            words(&own, &Around::default()),
            "Up to date · the server runs on it"
        );
        assert_eq!(
            words(&sending(3, 0), &here),
            "Sending 3 files (3000 B) · don't shut down yet"
        );
        let mut failed = sending(1, 0);
        failed.sending.failed = 1;
        assert_eq!(
            words(&failed, &here),
            "Sending 1 file (1000 B) · 1 failed, trying again · don't shut down yet"
        );
        let held = Status {
            held_back: held(30, 4),
            ..Default::default()
        };
        assert_eq!(words(&held, &here), "34 deletions held back");
        let wrong = Status::default().with_error(Some("Songs is not there"));
        assert_eq!(words(&wrong, &here), "Not synced: Songs is not there");
    }

    #[test]
    fn the_line_adds_what_is_known_around_it() {
        let level = Status::default();
        let around = Around {
            conflicts: 2,
            checked: Some(200_000),
            ..Default::default()
        };
        assert_eq!(
            words(&level, &around),
            "2 files changed on two computers · safe to shut down · checked 3 min ago"
        );
        // A change seen and not looked at yet: nothing is promised.
        let changed = Around {
            changed: true,
            ..Default::default()
        };
        assert_eq!(words(&level, &changed), "Checking a change");
        let cut_off = Around {
            cut_off: true,
            here: true,
            ..Default::default()
        };
        assert_eq!(words(&level, &cut_off), "Not connected to the server");
        assert_eq!(
            words(&sending(2, 0), &cut_off),
            "Waiting to send 2 files (2000 B) · not connected to the server · don't shut down yet"
        );
    }

    #[test]
    fn a_device_that_is_off_says_what_only_it_has() {
        let off = Around {
            gone: Some("14:02".into()),
            changed: true,
            checked: Some(9_000_000),
            ..Default::default()
        };
        assert_eq!(
            words(&sending(2, 0), &off),
            "Went offline with 2 files only on its disk · last seen 14:02"
        );
        assert_eq!(words(&Status::default(), &off), "Offline · last seen 14:02");
        let unknown = Around {
            gone: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(words(&Status::default(), &unknown), "Offline");
    }

    #[test]
    fn what_was_a_moment_ago_is_now() {
        assert_eq!(ago(119_000), None);
        assert_eq!(ago(-5), None);
        assert_eq!(ago(180_000).as_deref(), Some("3 min ago"));
        assert_eq!(ago(3 * 3_600_000).as_deref(), Some("3 h ago"));
        assert_eq!(ago(25 * 3_600_000).as_deref(), Some("1 day ago"));
        assert_eq!(ago(80 * 3_600_000).as_deref(), Some("3 days ago"));
    }
}
