//! A rule in words: the whole of it as one sentence, what it would do and
//! what it did, and the names of the places, tags and computers it means.

use drive_files::{projects, space};
use drive_rules::journal::{Preview, Row, Run};
use drive_rules::{
    Action, Cmp, Condition, Dest, DeviceInfo, Devices, LocInfo, Mode, Place, Range, Rule, Test,
    Text, TextOp, Unit,
};
use drive_spine::kinds::Kinds;
use drive_spine::tags::Library;

use crate::common::{counted, human, number};

/// The names a rule's ids stand for.
pub struct Names {
    pub devices: Vec<DeviceInfo>,
    pub locations: Vec<LocInfo>,
    pub projects: Vec<(String, String)>,
    pub tags: Vec<(String, String)>,
    kinds: Vec<(String, String)>,
    /// Whether the lists are here: what is not in a list still on its way
    /// is not gone.
    pub here: bool,
}

/// `a`, `a and b`, `a, b and c`.
fn list(parts: &[String], and: &str) -> String {
    match parts {
        [] => String::new(),
        [one] => one.clone(),
        [most @ .., last] => format!("{} {and} {last}", most.join(", ")),
    }
}

/// The name of `id`; `…` for one not picked yet, `missing` for one that is
/// gone.
fn named(names: &[(String, String)], id: &str, missing: &str) -> String {
    if id.is_empty() {
        return "…".into();
    }
    names
        .iter()
        .find(|(i, _)| i == id)
        .map_or_else(|| missing.to_string(), |(_, n)| n.clone())
}

/// A file name's template as the name it could give.
fn sample(template: &str) -> String {
    [
        ("{year}", "2026"),
        ("{month}", "01"),
        ("{day}", "31"),
        ("{name}", "name"),
        ("{ext}", "wav"),
        ("{kind}", "Audio"),
        ("{project}", "project"),
        ("{device}", "computer"),
    ]
    .iter()
    .fold(template.to_string(), |t, (k, v)| t.replace(k, v))
}

/// A path as the way to it: `Studio PC › Music › Takes`. The folders a rule
/// makes as it goes (`{year}`) at the end of it are said so: `…, by year
/// and month`.
fn way(start: String, path: &str) -> String {
    let made = |p: &str| p.starts_with('{') && p.ends_with('}');
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let fixed = parts
        .iter()
        .rposition(|p| !made(p))
        .map_or(0, |last| last + 1);
    let steps: Vec<String> = std::iter::once(start)
        .chain(parts[..fixed].iter().map(|p| sample(p)))
        .collect();
    let by: Vec<String> = parts[fixed..]
        .iter()
        .flat_map(|p| p.split('{').filter_map(|t| t.split_once('}')))
        .map(|(of, _)| match of {
            "device" => "computer".to_string(),
            of => of.to_string(),
        })
        .collect();
    let to = steps.join(" › ");
    if by.is_empty() {
        to
    } else {
        format!("{to}, by {}", list(&by, "and"))
    }
}

fn unit(n: u32, unit: Unit) -> String {
    let name = unit.id();
    if n == 1 {
        format!("1 {}", name.trim_end_matches('s'))
    } else {
        format!("{n} {name}")
    }
}

fn range(r: &Range) -> String {
    match r {
        Range::InLast { n, unit: u } => format!("in the last {}", unit(*n, *u)),
        Range::OlderThan { n, unit: u } => format!("more than {} ago", unit(*n, *u)),
        Range::Before { day } => format!("before {day}"),
        Range::After { day } => format!("on or after {day}"),
    }
}

fn text(t: &Text, not: bool) -> String {
    let op = match (t.op, not) {
        (TextOp::Contains, false) => "contains",
        (TextOp::Contains, true) => "does not contain",
        (TextOp::Is, false) => "is",
        (TextOp::Is, true) => "is not",
        (TextOp::StartsWith, false) => "starts with",
        (TextOp::StartsWith, true) => "does not start with",
        (TextOp::EndsWith, false) => "ends with",
        (TextOp::EndsWith, true) => "does not end with",
        (TextOp::Matches, false) => "matches",
        (TextOp::Matches, true) => "does not match",
    };
    format!("{op} “{}”", t.value)
}

impl Names {
    pub fn load(reg: &loro::LoroDoc, tags: &loro::LoroDoc, kinds: &Kinds) -> Names {
        let lib = Library::load(tags);
        Names {
            devices: space::devices(reg)
                .into_iter()
                .map(|d| DeviceInfo {
                    id: d.id,
                    name: d.name,
                    roles: d.roles,
                })
                .collect(),
            locations: space::locations(reg)
                .into_iter()
                .map(|l| LocInfo {
                    id: l.id,
                    name: l.name,
                    device: l.device,
                    in_storage: !l.storage.is_empty(),
                })
                .collect(),
            projects: projects::projects(reg)
                .into_iter()
                .map(|p| (p.id, p.name))
                .collect(),
            tags: lib
                .all()
                .into_iter()
                .map(|t| (t.id.clone(), lib.label(&t.id)))
                .collect(),
            kinds: kinds
                .all()
                .iter()
                .map(|k| (k.id.clone(), k.name.clone()))
                .collect(),
            here: true,
        }
    }

    /// What to call something that is in no list.
    fn missing(&self, gone: &'static str) -> &'static str {
        if self.here { gone } else { "…" }
    }

    /// A computer's name; the server's own place is the Drive.
    pub fn device(&self, id: &str) -> String {
        match id {
            "node" => return "the Drive".into(),
            "" => return "…".into(),
            _ => {}
        }
        self.devices.iter().find(|d| d.id == id).map_or_else(
            || self.missing("a removed computer").to_string(),
            |d| d.name.clone(),
        )
    }

    /// `Studio PC › Music`.
    pub fn location(&self, id: &str) -> String {
        match self.locations.iter().find(|l| l.id == id) {
            Some(l) => format!("{} › {}", self.device(&l.device), l.name),
            None if id.is_empty() => "…".into(),
            None => self.missing("a removed folder").into(),
        }
    }

    fn project(&self, id: &str) -> String {
        named(&self.projects, id, self.missing("a removed project"))
    }

    fn tag(&self, id: &str) -> String {
        named(&self.tags, id, self.missing("a removed tag"))
    }

    fn tag_list(&self, tags: &[String]) -> String {
        if tags.is_empty() {
            return "…".into();
        }
        let names: Vec<String> = tags.iter().map(|t| self.tag(t)).collect();
        list(&names, "and")
    }

    fn place(&self, p: &Place) -> String {
        match p {
            Place::Location { location, path } => {
                format!("in {}", way(self.location(location), path))
            }
            Place::Drive { path } if path.is_empty() => "in the Drive".into(),
            Place::Drive { path } => format!("in {}", way("Drive".into(), path)),
            Place::Project { project } => format!("in the project {}", self.project(project)),
            Place::Tag { tag } => format!("tagged {}", self.tag(tag)),
        }
    }

    fn dest(&self, d: &Dest) -> String {
        match d {
            Dest::Location { location, path } => way(self.location(location), path),
            Dest::Drive { path } if path.is_empty() => "the Drive".into(),
            Dest::Drive { path } => way("Drive".into(), path),
        }
    }

    fn condition(&self, c: &Condition) -> String {
        let not = if c.not { "not " } else { "" };
        match &c.test {
            Test::Name { text: t } => format!("whose name {}", text(t, c.not)),
            Test::Path { text: t } => format!("whose path {}", text(t, c.not)),
            Test::Extension { any } => {
                let any: Vec<String> = any.iter().map(|e| format!(".{e}")).collect();
                let any = if any.is_empty() {
                    "…".into()
                } else {
                    list(&any, "or")
                };
                format!("{not}ending in {any}")
            }
            Test::Kind { kind, .. } => {
                format!("{not}of the kind {}", named(&self.kinds, kind, kind))
            }
            Test::Size { cmp, bytes } => {
                let than = match cmp {
                    Cmp::Less => "smaller than",
                    Cmp::More => "bigger than",
                    Cmp::Exactly => "of exactly",
                };
                format!("{not}{than} {}", human(*bytes))
            }
            Test::Date { of, range: r } => format!("{not}{} {}", of.id(), range(r)),
            Test::Tag { tag } => format!("{not}tagged {}", self.tag(tag)),
            Test::Field { name, text: t } => format!("whose {name} {}", text(t, c.not)),
            Test::Project { project } if project.is_empty() && c.not => "in no project".into(),
            Test::Project { project } if project.is_empty() => "in a project".into(),
            Test::Project { project } => format!("{not}in the project {}", self.project(project)),
            Test::Copies { cmp, n } => match (cmp, c.not) {
                (Cmp::Less, false) => format!("with fewer than {n} copies"),
                (Cmp::Less, true) => format!("with {n} copies or more"),
                (Cmp::More, false) => format!("with more than {n} copies"),
                (Cmp::More, true) => format!("with {n} copies or fewer"),
                (Cmp::Exactly, _) => format!("{not}with exactly {n} copies"),
            },
            Test::HeldBy { device } => format!("{not}kept on {}", self.device(device)),
        }
    }

    /// The files a rule takes: `Files in Studio PC › Music whose name
    /// contains “Mix”`.
    fn files(&self, r: &Rule) -> String {
        let places: Vec<String> = r.scope.places.iter().map(|p| self.place(p)).collect();
        let on: Vec<String> = match &r.scope.devices {
            Devices::All => Vec::new(),
            Devices::Roles(none) | Devices::Named(none) if none.is_empty() => vec!["…".into()],
            Devices::Roles(roles) => roles
                .iter()
                .map(|r| format!("{}s", r.replace('-', " ")))
                .collect(),
            Devices::Named(ids) => ids.iter().map(|id| self.device(id)).collect(),
        };
        let groups: Vec<String> = r
            .when
            .groups
            .iter()
            .filter(|g| !g.conditions.is_empty())
            .map(|g| {
                let parts: Vec<String> = g.conditions.iter().map(|c| self.condition(c)).collect();
                parts.join(if g.all { " and " } else { " or " })
            })
            .collect();
        let mut said = vec![list(&places, "or")];
        if !on.is_empty() {
            said.push(format!("on {}", list(&on, "or")));
        }
        said.push(groups.join(if r.when.all { ", and " } else { ", or " }));
        said.retain(|s| !s.is_empty());
        if said.is_empty() {
            "All files".into()
        } else {
            format!("Files {}", said.join(" "))
        }
    }

    /// What happens to them: `are tagged Needs review`.
    fn happens(&self, a: &Action) -> String {
        let renamed = |name: &String| match name.as_str() {
            "" => String::new(),
            n => format!(" as “{}”", sample(n)),
        };
        match a {
            Action::AddTags { tags } => format!("are tagged {}", self.tag_list(tags)),
            Action::RemoveTags { tags } => format!("lose the tag {}", self.tag_list(tags)),
            Action::SetField { name, value } => match value.as_str() {
                "{device}" => format!("get their computer as {name}"),
                "{project}" => format!("get their project as {name}"),
                "{kind}" => format!("get their kind as {name}"),
                v => format!("get “{}” as {name}", sample(v)),
            },
            Action::AddToProject { project } => {
                format!("go into the project {}", self.project(project))
            }
            Action::Copy { to, name } => {
                format!("are copied to {}{}", self.dest(to), renamed(name))
            }
            Action::Move { to, name } => {
                format!("are moved to {}{}", self.dest(to), renamed(name))
            }
            Action::Rename { name } => format!("are renamed like “{}”", sample(name)),
            Action::Sidecars {
                thumbnail,
                waveform,
            } => format!("get {}", made(*thumbnail, *waveform)),
            Action::HighlyAvailable => "stay reachable when their computer is off".into(),
            Action::Trash => "go to the Drive's Trash".into(),
        }
    }

    /// The whole rule as one sentence.
    pub fn sentence(&self, r: &Rule) -> String {
        let deeds: Vec<String> = r.actions.iter().map(|a| self.happens(a)).collect();
        if deeds.is_empty() {
            return format!("{}: nothing happens to them yet.", self.files(r));
        }
        format!("{} {}, {}.", self.files(r), list(&deeds, "and"), trigger(r))
    }

    /// `tag 16 files` or, done, `tagged 16 files`.
    fn deed(&self, a: &Action, what: &str, done: bool) -> String {
        let (now, past, rest) = match a {
            Action::AddTags { .. } => ("tag", "tagged", String::new()),
            Action::RemoveTags { .. } => ("untag", "untagged", String::new()),
            Action::SetField { name, .. } => {
                return format!("set {name} on {what}");
            }
            Action::AddToProject { project } => {
                ("add", "added", format!(" to {}", self.project(project)))
            }
            Action::Copy { .. } => ("copy", "copied", String::new()),
            Action::Move { .. } => ("move", "moved", String::new()),
            Action::Rename { .. } => ("rename", "renamed", String::new()),
            Action::Sidecars {
                thumbnail,
                waveform,
            } => {
                let make = if done { "made" } else { "make" };
                return format!("{make} {} for {what}", made(*thumbnail, *waveform));
            }
            Action::HighlyAvailable => ("keep", "kept", " reachable".into()),
            Action::Trash => ("move", "moved", " to the Trash".into()),
        };
        format!("{} {what}{rest}", if done { past } else { now })
    }

    /// What the rule would do to `files` (`16 files`): `Would tag 16 files`.
    fn would(&self, r: &Rule, files: &str) -> String {
        let deeds: Vec<String> = r
            .actions
            .iter()
            .enumerate()
            .map(|(i, a)| self.deed(a, if i == 0 { files } else { "them" }, false))
            .collect();
        if deeds.is_empty() {
            format!("{files} match")
        } else {
            format!("Would {}", list(&deeds, "and"))
        }
    }

    /// What it did, by the number of things done: `Tagged 3 files`.
    pub fn did(&self, r: &Rule, done: usize) -> String {
        match &r.actions[..] {
            _ if done == 0 => "Nothing to do".into(),
            // Several tags are several things done to each file.
            [Action::AddTags { tags } | Action::RemoveTags { tags }] if tags.len() > 1 => {
                format!("Made {}", counted(done, "change"))
            }
            [one] => capital(&self.deed(one, &counted(done, "file"), true)),
            _ => format!("Made {}", counted(done, "change")),
        }
    }

    /// The last a rule was heard of, over all computers, in a few words;
    /// `None`: nobody has run it yet.
    pub fn outcome(&self, r: &Rule, previews: &[Preview], runs: &[Run]) -> Option<String> {
        let live: Vec<&Run> = runs.iter().filter(|x| x.live).collect();
        if let Some(bad) = runs.iter().find(|x| !x.error.is_empty()) {
            return Some(format!("Could not run on {}", self.device(&bad.device)));
        }
        if r.mode == Mode::Live && !live.is_empty() {
            let sum = |f: fn(&Run) -> usize| live.iter().map(|x| f(x)).sum::<usize>();
            return Some(self.ran(r, sum(|x| x.done), sum(|x| x.failed), sum(|x| x.waiting)));
        }
        if previews.is_empty() {
            return None;
        }
        let on: Vec<&Preview> = previews.iter().filter(|p| p.matched > 0).collect();
        let all = on
            .iter()
            .map(|p| Tally::of(p.matched, &p.rows))
            .fold(Tally::default(), Tally::plus);
        let place = match &on[..] {
            [one] => format!(" on {}", self.device(&one.device)),
            _ => String::new(),
        };
        Some(self.adds_up(r, all, &place))
    }

    /// A live run's counts, only those above zero.
    pub fn ran(&self, r: &Rule, done: usize, failed: usize, waiting: usize) -> String {
        let mut said = Vec::new();
        if done > 0 || failed + waiting == 0 {
            said.push(self.did(r, done));
        }
        if failed > 0 {
            said.push(format!("{} failed", number(failed)));
        }
        if waiting > 0 {
            said.push(format!("{} waiting", number(waiting)));
        }
        said.join(" · ")
    }

    /// A dry run's files in words: `Would move 12 files · 3 already done`.
    pub fn adds_up(&self, r: &Rule, t: Tally, place: &str) -> String {
        if r.actions.is_empty() {
            return format!("{} match{place}", counted(t.all(), "file"));
        }
        let mut said = Vec::new();
        // When all that is told of is to be done, the rest may be too.
        let rest = t.untold > 0 && t.already + t.held == 0;
        if rest {
            let files = format!("up to {}", counted(t.all(), "file"));
            said.push(format!("{}{place}", self.would(r, &files)));
        } else if t.change > 0 {
            let files = counted(t.change, "file");
            said.push(format!("{}{place}", self.would(r, &files)));
        }
        if t.already > 0 {
            said.push(if t.change + t.held == 0 {
                format!("{} already done{place}", counted(t.already, "file"))
            } else {
                format!("{} already done", number(t.already))
            });
        }
        if t.held > 0 {
            said.push(if said.is_empty() {
                format!("{} held back{place}", counted(t.held, "file"))
            } else {
                format!("{} held back", number(t.held))
            });
        }
        if t.untold > 0 && !rest {
            said.push(format!("{} more match", number(t.untold)));
        }
        if said.is_empty() {
            "No files match".into()
        } else {
            said.join(" · ")
        }
    }
}

/// With a capital letter.
pub fn capital(words: &str) -> String {
    let mut rest = words.chars();
    match rest.next() {
        Some(first) => first.to_uppercase().chain(rest).collect(),
        None => String::new(),
    }
}

/// What a computer said about a file, in the app's words.
pub fn plain(said: &str) -> String {
    let gone = |what: &str| said.starts_with(&format!("there is no {what} "));
    match said {
        drive_rules::eval::MOVES_OFF => "this computer does not let rules move its files",
        "it has no content hash yet" => "it has not been read yet",
        "its bytes have not arrived yet" => "it has not arrived yet",
        "keep it highly available" => "keep it reachable",
        "make thumb and peaks" => "make a thumbnail and a waveform",
        "make thumb" => "make a thumbnail",
        "make peaks" => "make a waveform",
        "sidecars of Drive files are made by the node's own pass" => {
            "the Drive makes these by itself"
        }
        "projects hold folders of computers' locations, not Drive files yet" => {
            "files of the Drive cannot be added to a project yet"
        }
        "copies into a storage's location are not built yet" => {
            "rules cannot copy files into a storage yet"
        }
        "moves into a storage's location are not built yet" => {
            "rules cannot move files into a storage yet"
        }
        "moves out of a storage's location are not built yet" => {
            "rules cannot move files out of a storage yet"
        }
        "a move to another computer is not built yet: copy instead"
        | "a move to another computer is not built yet" => {
            "rules cannot move files to another computer yet, only copy them"
        }
        "a move between a computer and the Drive is not built yet: copy instead"
        | "a move between a computer and the Drive is not built yet" => {
            "rules cannot move files between a computer and the Drive yet, only copy them"
        }
        "a bundle is copied only to another folder of the same computer for now"
        | "copying a bundle to another computer is not built yet"
        | "copying a bundle into the Drive is not built yet" => {
            "it can only be copied on its own computer for now"
        }
        "copying a Drive folder is not built yet" => "folders of the Drive cannot be copied yet",
        "bundles are not kept available yet" => "it cannot be kept reachable yet",
        _ if gone("tag") => "the tag was deleted",
        _ if gone("project") => "the project was deleted",
        _ if gone("location") => "the folder it goes to was removed",
        _ if said.starts_with("the node refused the copy") => "Drive refused the copy",
        _ if said.starts_with("the node is out of reach") => "Drive could not be reached",
        _ => return said.replace(" on this device", " on this computer"),
    }
    .into()
}

fn made(thumbnail: bool, waveform: bool) -> &'static str {
    match (thumbnail, waveform) {
        (true, true) => "a thumbnail and a waveform",
        (true, false) => "a thumbnail",
        (false, true) => "a waveform",
        (false, false) => "nothing",
    }
}

/// When a rule runs, as the end of its sentence.
fn trigger(r: &Rule) -> String {
    let every = match r.trigger.every_minutes {
        0 => None,
        60 => Some("every hour".to_string()),
        1440 => Some("every day".to_string()),
        n if n.is_multiple_of(60) => Some(format!("every {} hours", n / 60)),
        1 => Some("every minute".to_string()),
        n => Some(format!("every {n} minutes")),
    };
    match (r.trigger.on_change, every) {
        (true, None) => "as soon as they change".into(),
        (true, Some(e)) => format!("as soon as they change and {e}"),
        (false, Some(e)) => e,
        (false, None) => "when you run it".into(),
    }
}

/// How a dry run's files come out. It tells the first of them row by row.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tally {
    /// Something would happen to them.
    pub change: usize,
    /// They are as the rule wants already.
    pub already: usize,
    /// Something keeps the rule off them.
    pub held: usize,
    /// They match too, but are not told of.
    pub untold: usize,
}

impl Tally {
    /// Of `matched` files, the first of which are `rows`.
    pub fn of(matched: usize, rows: &[Row]) -> Tally {
        let mut t = Tally {
            untold: matched.saturating_sub(rows.len()),
            ..Tally::default()
        };
        for r in rows {
            if r.steps.iter().any(|s| !s.noop && s.blocked.is_none()) {
                t.change += 1;
            } else if r.steps.iter().any(|s| s.blocked.is_some()) {
                t.held += 1;
            } else {
                t.already += 1;
            }
        }
        t
    }

    fn plus(self, o: Tally) -> Tally {
        Tally {
            change: self.change + o.change,
            already: self.already + o.already,
            held: self.held + o.held,
            untold: self.untold + o.untold,
        }
    }

    fn all(self) -> usize {
        self.change + self.already + self.held + self.untold
    }
}

#[cfg(test)]
mod tests {
    use drive_rules::journal::RowStep;
    use drive_rules::{Group, Item, Scope, Trigger, When};

    use super::*;

    fn names() -> Names {
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        Names {
            devices: vec![DeviceInfo {
                id: "d1".into(),
                name: "Studio PC".into(),
                roles: vec!["workstation".into()],
            }],
            locations: vec![LocInfo {
                id: "l1".into(),
                name: "Music".into(),
                device: "d1".into(),
                in_storage: false,
            }],
            projects: vec![pair("p1", "Harbor Lights")],
            tags: vec![pair("t1", "Needs review"), pair("t2", "Final")],
            kinds: vec![pair("audio", "Audio")],
            here: true,
        }
    }

    fn tag(tags: &[&str]) -> Action {
        Action::AddTags {
            tags: tags.iter().map(|t| t.to_string()).collect(),
        }
    }

    fn rough_mixes(actions: Vec<Action>) -> Rule {
        Rule {
            scope: Scope {
                devices: Devices::All,
                places: vec![Place::Location {
                    location: "l1".into(),
                    path: "Bounces".into(),
                }],
            },
            when: When {
                all: true,
                groups: vec![Group {
                    all: true,
                    conditions: vec![Condition::is(Test::Name {
                        text: Text {
                            op: TextOp::Contains,
                            value: "Rough Mix".into(),
                        },
                    })],
                }],
            },
            actions,
            ..Rule::default()
        }
    }

    fn row(noop: bool, blocked: Option<&str>) -> Row {
        Row {
            item: Item::Drive {
                id: "1@1".into(),
                path: "Music/a.wav".into(),
            },
            steps: vec![RowStep {
                kind: "tag".into(),
                says: "tag Final".into(),
                blocked: blocked.map(str::to_string),
                noop,
            }],
        }
    }

    #[test]
    fn a_rule_is_one_sentence() {
        let n = names();
        assert_eq!(
            n.sentence(&rough_mixes(vec![tag(&["t1"])])),
            "Files in Studio PC › Music › Bounces whose name contains “Rough Mix” \
             are tagged Needs review, as soon as they change."
        );
        let r = Rule {
            trigger: Trigger {
                on_change: false,
                every_minutes: 30,
            },
            actions: vec![
                tag(&["t1", "t2"]),
                Action::Move {
                    to: Dest::Drive {
                        path: "Sorted/{year}/{month}".into(),
                    },
                    name: String::new(),
                },
            ],
            ..Rule::default()
        };
        assert_eq!(
            n.sentence(&r),
            "All files are tagged Needs review and Final and are moved to \
             Drive › Sorted, by year and month, every 30 minutes."
        );
        assert_eq!(
            n.sentence(&Rule::default()),
            "All files: nothing happens to them yet."
        );
    }

    #[test]
    fn folders_made_on_the_way_are_said_as_such() {
        let to = |path: &str| way("Drive".into(), path);
        assert_eq!(to("Sorted"), "Drive › Sorted");
        assert_eq!(to("{device}"), "Drive, by computer");
        assert_eq!(
            to("Sorted/{year}-{month}"),
            "Drive › Sorted, by year and month"
        );
        assert_eq!(to("{year}/Takes"), "Drive › 2026 › Takes");
    }

    #[test]
    fn what_is_not_picked_or_gone_is_not_an_id() {
        let n = names();
        assert_eq!(n.location(""), "…");
        assert_eq!(n.location("l9"), "a removed folder");
        assert_eq!(n.device("d9"), "a removed computer");
        assert_eq!(n.tag("t9"), "a removed tag");
        // Nothing is gone while the lists are still on their way.
        let n = Names { here: false, ..n };
        assert_eq!(n.tag("t9"), "…");
    }

    #[test]
    fn a_dry_run_says_only_what_is_there() {
        let n = names();
        let r = rough_mixes(vec![tag(&["t2"])]);
        let rows = [row(false, None), row(true, None), row(false, Some("no"))];
        let t = Tally::of(3, &rows);
        assert_eq!(
            t,
            Tally {
                change: 1,
                already: 1,
                held: 1,
                untold: 0
            }
        );
        assert_eq!(
            n.adds_up(&r, t, ""),
            "Would tag 1 file · 1 already done · 1 held back"
        );
        let done = Tally::of(1, &[row(true, None)]);
        assert_eq!(
            n.adds_up(&r, done, " on Studio PC"),
            "1 file already done on Studio PC"
        );
        assert_eq!(n.adds_up(&r, Tally::default(), ""), "No files match");
    }

    #[test]
    fn files_a_dry_run_does_not_tell_of_are_not_said_to_change() {
        let n = names();
        let r = rough_mixes(vec![tag(&["t2"])]);
        let done = Tally::of(5_000, &[row(true, None), row(true, None)]);
        assert_eq!(
            n.adds_up(&r, done, ""),
            "2 files already done · 4,998 more match"
        );
        let to_do = Tally::of(5_000, &[row(false, None)]);
        assert_eq!(n.adds_up(&r, to_do, ""), "Would tag up to 5,000 files");
    }

    #[test]
    fn what_a_computer_said_is_in_plain_words() {
        assert_eq!(
            plain("make thumb and peaks"),
            "make a thumbnail and a waveform"
        );
        assert_eq!(plain("there is no tag 01J"), "the tag was deleted");
        assert_eq!(
            plain("the node is out of reach (timed out)"),
            "Drive could not be reached"
        );
        assert_eq!(plain("tag Final"), "tag Final");
    }

    #[test]
    fn a_run_says_only_what_happened() {
        let n = names();
        let r = rough_mixes(vec![tag(&["t2"])]);
        assert_eq!(n.ran(&r, 3, 0, 0), "Tagged 3 files");
        assert_eq!(n.ran(&r, 0, 2, 0), "2 failed");
        assert_eq!(n.ran(&r, 0, 0, 0), "Nothing to do");
        // Two tags on each file: the count is of changes, not of files.
        let two = rough_mixes(vec![tag(&["t1", "t2"])]);
        assert_eq!(n.ran(&two, 4, 0, 0), "Made 4 changes");
    }

    #[test]
    fn nobody_heard_from_is_not_nothing_found() {
        let n = names();
        let r = rough_mixes(vec![tag(&["t2"])]);
        assert_eq!(n.outcome(&r, &[], &[]), None);
        let p = Preview {
            rule: r.id.clone(),
            device: "d1".into(),
            at: 1,
            matched: 2,
            rows: vec![row(false, None), row(false, None)],
        };
        assert_eq!(
            n.outcome(&r, &[p], &[]).as_deref(),
            Some("Would tag 2 files on Studio PC")
        );
    }
}
