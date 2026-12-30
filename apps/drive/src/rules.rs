//! Rules in the browser (docs/rules.md): the list (each rule as a
//! sentence, with its switch), a rule's page (what it would do on each
//! computer, what it did, with Undo) and the editor (scope, trigger,
//! conditions, actions), beside the rest where there is room and in a
//! sheet where there is not. The model and the evaluator are
//! `drive_rules`: the Drive tree's dry run is worked out here, in the
//! browser, with the same code the node runs; each device's comes from
//! its agent through the journal. The words are `rule_words`'.

use app_shell::gestures::Detent;
use app_shell::ui::{Sheet, use_shell};
use dioxus::prelude::*;
use drive_dioxus::{Doc, use_doc, use_drive};
use drive_files::{files_doc, projects, space, space_doc, tree};
use drive_rules::eval::{self, Facts, Item, Matcher};
use drive_rules::journal::{self, Row, Status};
use drive_rules::{
    Action, Cmp, Condition, DateOf, Dest, Devices, Group, Mode, Place as RulePlace, Range, Rule,
    Runner, Test, Text, TextOp, Unit, World, doc,
};
use drive_spine::kinds::Kinds;
use drive_spine::tags::Library;

use crate::browser::Place;
use crate::common::{Nothing, Waiting, counted, number};
use crate::nav::use_nav;
use crate::results::{arrived, use_offline};
use crate::rule_words::{Names, Tally, capital, plain};

pub const STYLE: Asset = asset!("/assets/rules.css");

/// From this width on a rule is edited in its page, else in a sheet.
const BESIDE: f64 = 1024.0;

/// How far (ms) the clocks of two computers may be apart: an answer dated
/// this little before its question is still its answer.
const CLOCKS_APART: i64 = 10_000;

/// The rows of a dry run shown before "Show more".
const FIRST_ROWS: usize = 8;

fn now() -> i64 {
    crate::host::now_ms() as i64
}

/// Who edits here, by name.
pub fn me() -> String {
    let ctx = use_drive();
    if ctx.who.is_empty() {
        ctx.me.peek().name.clone()
    } else {
        ctx.who.clone()
    }
}

fn ago(ms: i64) -> String {
    let s = ((now() - ms) / 1000).max(0);
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86400 => format!("{} h ago", s / 3600),
        86400..172_800 => "yesterday".into(),
        _ => format!("{} days ago", s / 86400),
    }
}

/// The names the rules of a space speak of.
fn use_names(space: &str) -> Names {
    let reg = use_doc(space_doc(space));
    let tags = use_doc(drive_spine::tags::tags_doc(space));
    let spine = use_doc(drive_spine::spine_doc(space));
    let offline = use_offline();
    let mut names = Names::load(&reg.loro(), &tags.loro(), &Kinds::load(&spine.loro()));
    names.here = arrived(&reg, offline) && arrived(&tags, offline);
    names
}

// ── the list ────────────────────────────────────────────────────────────

#[component]
pub fn RulesPage(space: String) -> Element {
    let rules_doc = use_doc(doc::rules_doc(&space));
    let journal = use_doc(journal::journal_doc(&space));
    let names = use_names(&space);
    let nav = use_nav();
    let by = me();
    let offline = use_offline();
    let here = arrived(&rules_doc, offline);
    let heard = arrived(&journal, offline);
    let rules = doc::rules(&rules_doc.loro());
    let jd = journal.loro();
    let new_rule = {
        let rules_doc = rules_doc.clone();
        use_callback(move |()| {
            let r = Rule {
                name: "New rule".into(),
                ..Rule::default()
            };
            let id = rules_doc.edit(|d| doc::save(d, &r, &by, now()).ok());
            if let Some(id) = id {
                nav.go(Place::Rule(id));
            }
        })
    };
    rsx! {
        section { class: "pane wide rules",
            div { class: "panehead",
                h1 { "Rules" }
                if !rules.is_empty() {
                    button { class: "primary", onclick: move |_| new_rule.call(()), "New rule" }
                }
            }
            if rules.is_empty() && !here {
                Waiting {}
            } else if rules.is_empty() {
                Nothing { icon: "Sync", words: "No rules yet",
                    button { class: "primary", onclick: move |_| new_rule.call(()), "New rule" }
                }
            }
            div { class: "rulelist",
                for r in rules {
                    {
                        let runs = journal::runs(&jd, &r.id);
                        let previews = journal::previews(&jd, &r.id);
                        let last = runs
                            .iter()
                            .map(|x| x.at)
                            .chain(previews.iter().map(|p| p.at))
                            .max()
                            .unwrap_or(0);
                        let mut said = Vec::new();
                        if r.mode == Mode::DryRun {
                            said.push("Preview only".to_string());
                        }
                        match names.outcome(&r, &previews, &runs) {
                            Some(o) => said.extend([o, ago(last)]),
                            None if heard => said.push("Not run yet".into()),
                            None => {}
                        }
                        let outcome = said.join(" · ");
                        let sentence = names.sentence(&r);
                        let id = r.id.clone();
                        rsx! {
                            div { key: "{r.id}", class: "rulerow",
                                button { class: "rulename", onclick: move |_| nav.go(Place::Rule(id.clone())),
                                    span { class: "title", "{r.name}" }
                                    span { class: "says", "{sentence}" }
                                    span { class: "sub", "{outcome}" }
                                }
                                OnOff { space: space.clone(), rule: r.clone() }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A rule's switch.
#[component]
fn OnOff(space: String, rule: Rule) -> Element {
    let rules_doc = use_doc(doc::rules_doc(&space));
    let (id, on) = (rule.id.clone(), rule.enabled);
    rsx! {
        button {
            class: if on { "onoff on" } else { "onoff" },
            role: "switch",
            "aria-checked": if on { "true" } else { "false" },
            "aria-label": "{rule.name}",
            title: if on { "On" } else { "Off" },
            onclick: move |_| {
                rules_doc.edit(|d| doc::set_enabled(d, &id, !on).ok());
            },
            i {}
        }
    }
}

/// Whether a rule only says what it would do, or does it. Letting it
/// change files asks first.
#[component]
fn ModePick(space: String, rule: Rule) -> Element {
    let rules_doc = use_doc(doc::rules_doc(&space));
    let mut confirming = use_signal(|| false);
    let live = rule.mode == Mode::Live;
    let id = rule.id.clone();
    let set = use_callback(move |mode: Mode| {
        rules_doc.edit(|d| doc::set_mode(d, &id, mode).ok());
    });
    rsx! {
        div { class: "segmented",
            button {
                class: if live { "mode-button" } else { "mode-button on" },
                "aria-pressed": if live { "false" } else { "true" },
                onclick: move |_| {
                    confirming.set(false);
                    set.call(Mode::DryRun);
                },
                "Preview only"
            }
            button {
                class: if live { "mode-button on golive" } else { "mode-button" },
                "aria-pressed": if live { "true" } else { "false" },
                onclick: move |_| if !live { confirming.set(true) },
                "Change files"
            }
        }
        if confirming() && !live {
            div { class: "confirm",
                span { "Let “{rule.name}” change files?" }
                button {
                    class: "primary small",
                    onclick: move |_| {
                        confirming.set(false);
                        set.call(Mode::Live);
                    },
                    "Change files"
                }
                button { class: "primary ghost small", onclick: move |_| confirming.set(false), "Cancel" }
            }
        }
    }
}

// ── one rule ────────────────────────────────────────────────────────────

#[component]
pub fn RulePage(space: String, id: String) -> Element {
    let rules_doc = use_doc(doc::rules_doc(&space));
    let journal = use_doc(journal::journal_doc(&space));
    let names = use_names(&space);
    let nav = use_nav();
    let shell = use_shell();
    let offline = use_offline();
    let by = me();
    let mut editing = use_signal(|| false);
    let mut draft = use_signal(Rule::default);
    let mut removing = use_signal(|| false);
    let mut auto_opened = use_signal(|| false);
    {
        let (rd, id) = (rules_doc.clone(), id.clone());
        use_effect(move || {
            if *auto_opened.peek() {
                return;
            }
            if let Some(r) = doc::rule(&rd.loro(), &id) {
                auto_opened.set(true);
                if r.actions.is_empty() && r.when.groups.is_empty() && r.name == "New rule" {
                    draft.set(r);
                    editing.set(true);
                }
            }
        });
    }
    let save = {
        let (rd, by) = (rules_doc.clone(), by.clone());
        use_callback(move |()| {
            let r = draft.peek().clone();
            rd.edit(|d| doc::save(d, &r, &by, now()).ok());
            editing.set(false);
        })
    };
    let Some(rule) = doc::rule(&rules_doc.loro(), &id) else {
        return rsx! {
            section { class: "pane wide rules",
                if arrived(&rules_doc, offline) {
                    Nothing { icon: "Sync", words: "This rule was removed",
                        button { class: "primary ghost", onclick: move |_| nav.go(Place::Rules), "All rules" }
                    }
                } else {
                    Waiting {}
                }
            }
        };
    };
    let beside = shell.viewport().0 >= BESIDE;
    let problem = Matcher::new(&rule).err().map(|e| e.to_string());
    let feeds = eval::feeds_itself(&rule);
    let ask = {
        let (rd, id, by) = (rules_doc.clone(), id.clone(), by.clone());
        move |live: bool| {
            rd.edit(|d| doc::request_run(d, &id, live, &by, now()).ok());
        }
    };
    let ask2 = ask.clone();
    let start_edit = {
        let rule = rule.clone();
        move |_| {
            draft.set(rule.clone());
            editing.set(true);
        }
    };
    let remove = {
        let (rd, id) = (rules_doc.clone(), id.clone());
        move |_| {
            rd.edit(|d| doc::remove(d, &id).ok());
            nav.go(Place::Rules);
        }
    };
    let live = rule.enabled && rule.mode == Mode::Live;
    // Asked for a run that nobody has answered: said, or a press seems to
    // have done nothing.
    let unanswered = doc::request(&rules_doc.loro(), &id)
        .map(|r| r.at)
        .filter(|at| {
            journal::runs(&journal.loro(), &id)
                .iter()
                .all(|r| r.at + CLOCKS_APART < *at)
        });
    let sentence = names.sentence(&rule);
    rsx! {
        section { class: "pane wide rules",
            div { class: "panehead rulehead",
                button { class: "back", onclick: move |_| nav.go(Place::Rules), "‹ Rules" }
                h1 { "{rule.name}" }
                OnOff { space: space.clone(), rule: rule.clone() }
            }
            p { class: "rulesays", "{sentence}" }
            div { class: "rulebar",
                ModePick { space: space.clone(), rule: rule.clone() }
                div { class: "actions",
                    button { class: "primary ghost", onclick: move |_| ask(false), "Preview now" }
                    if live {
                        button { class: "primary", onclick: move |_| ask2(true), "Run now" }
                    }
                    if !editing() {
                        button { class: "primary ghost", onclick: start_edit, "Edit" }
                    }
                    button { class: "primary ghost ruledanger", onclick: move |_| removing.set(true), "Remove" }
                }
            }
            if removing() {
                div { class: "confirm",
                    span { "Remove “{rule.name}”? This cannot be undone." }
                    button { class: "primary small", onclick: remove, "Remove" }
                    button { class: "primary ghost small", onclick: move |_| removing.set(false), "Cancel" }
                }
            }
            if let Some(at) = unanswered {
                p { class: "ruleasked", role: "status", "Asked {ago(at)}, no answer yet" }
            }
            if let Some(p) = problem {
                p { class: "searcherr", "It cannot run: {p}" }
            }
            if feeds {
                p { class: "ruleasked warn", "It puts files in a place it takes them from" }
            }
            if editing() && beside {
                div { class: "reditor",
                    EditorForm { space: space.clone(), draft, on_save: save, on_cancel: move |()| editing.set(false) }
                }
            }
            Sheet {
                open: editing() && !beside,
                title: "Edit rule",
                detent: Detent::Large,
                detents: vec![Detent::Large],
                render: {
                    let space = space.clone();
                    Callback::new(move |()| rsx! {
                        div { class: "reditor insheet",
                            EditorForm { space: space.clone(), draft, on_save: save, on_cancel: move |()| editing.set(false) }
                        }
                    })
                },
                on_close: move |()| editing.set(false),
            }
            if !rule.actions.is_empty() {
                h2 { class: "rulesec", "What it would do" }
                Previews { space: space.clone(), rule: rule.clone() }
            }
            h2 { class: "rulesec", "What it did" }
            Journal { space: space.clone(), rule: rule.clone(), journal: journal.clone() }
        }
    }
}

/// The editor with its Save and Cancel.
#[component]
fn EditorForm(
    space: String,
    draft: Signal<Rule>,
    on_save: EventHandler<()>,
    on_cancel: EventHandler<()>,
) -> Element {
    rsx! {
        RuleEditor { space, draft }
        div { class: "editorfoot",
            button { class: "primary", onclick: move |_| on_save.call(()), "Save" }
            button { class: "primary ghost", onclick: move |_| on_cancel.call(()), "Cancel" }
        }
    }
}

/// Each place's dry run: the Drive tree's worked out here, each device's
/// from its agent. Places with nothing for the rule share one line.
#[component]
fn Previews(space: String, rule: Rule) -> Element {
    let journal = use_doc(journal::journal_doc(&space));
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let tags = use_doc(drive_spine::tags::tags_doc(&space));
    let spine = use_doc(drive_spine::spine_doc(&space));
    let names = use_names(&space);
    let offline = use_offline();
    let drive = eval::covers_drive(&rule);
    let here = arrived(&journal, offline)
        && (!drive
            || [&files, &reg, &tags, &spine]
                .iter()
                .all(|d| arrived(d, offline)));
    if !here {
        return rsx! { Waiting { rows: 3 } };
    }
    // Each place: its id, when it was worked out (0: just now), how many
    // files match, and the first of them.
    let mut found: Vec<(String, i64, usize, Vec<Row>)> =
        journal::previews(&journal.loro(), &rule.id)
            .into_iter()
            .filter(|p| p.device != "node")
            .map(|p| (p.device, p.at, p.matched, p.rows))
            .collect();
    if drive {
        let (n, rows) = drive_preview(
            &rule,
            &files.loro(),
            &reg.loro(),
            &tags.loro(),
            &spine.loro(),
        );
        found.push(("node".into(), 0, n, rows));
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.2));
    let none: Vec<String> = found
        .iter()
        .filter(|f| f.2 == 0)
        .map(|f| names.device(&f.0))
        .collect();
    let nowhere = match (found.is_empty(), none.len() == found.len()) {
        (true, _) => "Not run yet".to_string(),
        (_, true) => "No files match".to_string(),
        _ if none.is_empty() => String::new(),
        _ => format!("No files match on {}", none.join(", ")),
    };
    rsx! {
        div { class: "rprevs",
            for (device , at , matched , rows) in found.into_iter().filter(|f| f.2 > 0) {
                PreviewBlock {
                    key: "{device}",
                    title: capital(&names.device(&device)),
                    when: if at == 0 { String::new() } else { ago(at) },
                    says: names.adds_up(&rule, Tally::of(matched, &rows), ""),
                    matched,
                    rows,
                }
            }
            if !nowhere.is_empty() {
                p { class: "nowhere", "{nowhere}" }
            }
        }
    }
}

/// A file by its name, and the way to it below, which wraps at its
/// slashes.
#[component]
fn FileAt(item: Item) -> Element {
    let folder = item.folder().replace('/', "/\u{200b}");
    rsx! {
        div { class: "fileat", title: "{item.path()}",
            b { "{item.name()}" }
            if !folder.is_empty() {
                span { "{folder}" }
            }
        }
    }
}

/// How a row of a dry run comes out: to be done first, then what is held
/// back, then what is done already.
fn turn(r: &Row) -> u8 {
    if r.steps.iter().any(|s| !s.noop && s.blocked.is_none()) {
        0
    } else if r.steps.iter().any(|s| s.blocked.is_some()) {
        1
    } else {
        2
    }
}

#[component]
fn PreviewBlock(
    title: String,
    when: String,
    says: String,
    matched: usize,
    rows: Vec<Row>,
) -> Element {
    let mut all = use_signal(|| false);
    let mut rows = rows;
    rows.sort_by_key(turn);
    // One and the same for every file is said once, above.
    let same = rows
        .iter()
        .all(|r| r.steps.len() == 1 && r.steps[0].says == rows[0].steps[0].says);
    let shown = if all() {
        rows.len()
    } else {
        rows.len().min(FIRST_ROWS)
    };
    let more = rows.len() - shown;
    let untold = if more == 0 {
        matched.saturating_sub(rows.len())
    } else {
        0
    };
    rsx! {
        div { class: "preview",
            div { class: "prevhead",
                span { class: "title", "{title}" }
                span { class: "adds", "{says}" }
                if !when.is_empty() {
                    span { class: "when", "{when}" }
                }
            }
            for (i , r) in rows.iter().take(shown).enumerate() {
                div { key: "{i}", class: if turn(r) == 2 { "prevrow already" } else { "prevrow" },
                    FileAt { item: r.item.clone() }
                    for (j , s) in r.steps.iter().enumerate() {
                        if !same || s.noop || s.blocked.is_some() {
                            div {
                                key: "{j}",
                                class: if s.blocked.is_some() { "step held" } else if s.noop { "step noop" } else { "step" },
                                if !same {
                                    span { "{capital(&plain(&s.says))}" }
                                }
                                if let Some(b) = &s.blocked {
                                    span { class: "why", "Held back: {plain(b)}" }
                                } else if s.noop {
                                    span { class: "why", "Already done" }
                                }
                            }
                        }
                    }
                }
            }
            if more > 0 {
                button { class: "primary ghost small", onclick: move |_| all.set(true), "Show {number(more)} more" }
            }
            if untold > 0 {
                p { class: "nowhere", "and {counted(untold, \"file\")} more" }
            }
        }
    }
}

/// The Drive tree's dry run, with the evaluator the node uses.
fn drive_preview(
    rule: &Rule,
    files: &loro::LoroDoc,
    reg: &loro::LoroDoc,
    tags: &loro::LoroDoc,
    spine: &loro::LoroDoc,
) -> (usize, Vec<Row>) {
    let Ok(m) = Matcher::new(rule) else {
        return (0, Vec::new());
    };
    let kinds = Kinds::load(spine);
    let lib = Library::load(tags);
    let names = Names::load(reg, tags, &kinds);
    let projs = projects::projects(reg);
    let w = World {
        now: now(),
        kinds: &kinds,
        tags: &lib,
        devices: &names.devices,
        locations: &names.locations,
        projects: &projs,
        runner: Runner::Node,
    };
    let mut n = 0;
    let mut rows = Vec::new();
    for (path, e) in tree::files(files) {
        if e.dir || tree::in_trash(files, e.id) {
            continue;
        }
        let holders: Vec<String> = space::holders(reg, &e.hash)
            .into_iter()
            .map(|(w, _)| w)
            .collect();
        let f = Facts {
            item: Some(Item::Drive {
                id: tree::id_string(e.id),
                path,
            }),
            size: e.size,
            modified: e.mtime,
            content: e.hash.clone(),
            copies: holders.len().max(1) as u32,
            holders,
            ..Facts::default()
        };
        if m.matches(&f, &w) {
            n += 1;
            if rows.len() < journal::PREVIEW_ROWS {
                rows.push(Row::of(&m.plan(&f, &w)));
            }
        }
    }
    (n, rows)
}

/// A step's outcome in a word; nothing for what simply went well.
fn status_word(s: Status) -> &'static str {
    match s {
        Status::Done => "",
        Status::Failed => "Failed",
        Status::Waiting => "Waiting",
        Status::Skipped => "Held back",
        Status::Undone => "Undone",
        Status::UndoRefused => "Could not undo",
    }
}

/// What the rule did, with Undo.
#[component]
fn Journal(space: String, rule: Rule, journal: Doc) -> Element {
    let names = use_names(&space);
    let offline = use_offline();
    let entries: Vec<_> = journal::entries(&journal.loro())
        .into_iter()
        .filter(|e| e.rule == rule.id)
        .take(100)
        .collect();
    // The runs worth a line: those that changed something, or could not.
    let runs: Vec<(String, String, bool)> = journal::runs(&journal.loro(), &rule.id)
        .into_iter()
        .filter(|r| !r.error.is_empty() || (r.live && r.done + r.failed + r.waiting > 0))
        .map(|r| {
            let bad = !r.error.is_empty();
            let said = if bad {
                format!("Could not run: {}", plain(&r.error))
            } else {
                names.ran(&rule, r.done, r.failed, r.waiting)
            };
            let said = format!("{said} · {}", ago(r.at));
            (capital(&names.device(&r.device)), said, bad)
        })
        .collect();
    if entries.is_empty() && runs.is_empty() {
        return if arrived(&journal, offline) {
            rsx! { p { class: "nowhere", "Nothing changed yet" } }
        } else {
            rsx! { Waiting { rows: 3 } }
        };
    }
    rsx! {
        if !runs.is_empty() {
            div { class: "runs",
                for (device , said , bad) in runs {
                    div { key: "{device}", class: "runline",
                        span { class: "title", "{device}" }
                        span { class: if bad { "why" } else { "" }, "{said}" }
                    }
                }
            }
        }
        div { class: "journal",
            for e in entries {
                {
                    let status = e.status.unwrap_or(Status::Done);
                    let can_undo = (e.undo.possible() && matches!(status, Status::Done | Status::UndoRefused)) || status == Status::Waiting;
                    let asked = e.undo_requested > 0;
                    let id = e.id.clone();
                    let j = journal.clone();
                    let word = match status {
                        Status::Waiting if !e.for_device.is_empty() => format!("Waiting for {}", names.device(&e.for_device)),
                        s => status_word(s).to_string(),
                    };
                    let device = names.device(&e.device);
                    let at = format!("{} · {}", capital(&device), ago(e.at));
                    rsx! {
                        div { key: "{e.id}", class: "jrow",
                            div { class: "jmain",
                                if let Some(item) = e.before.clone() {
                                    FileAt { item }
                                }
                                div { class: "jsays",
                                    span { "{capital(&plain(&e.says))}" }
                                    if !word.is_empty() {
                                        span { class: "chip {status.id()}", "{word}" }
                                    }
                                }
                                if !e.error.is_empty() {
                                    div { class: "why", "{plain(&e.error)}" }
                                }
                                div { class: "jmeta", "{at}" }
                            }
                            if asked {
                                span { class: "undoing", "Undoing on {device}" }
                            } else if can_undo {
                                button {
                                    class: "primary ghost small",
                                    onclick: move |_| {
                                        j.edit(|d| journal::request_undo(d, &id, now()).ok());
                                    },
                                    "Undo"
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

// ── the editor ──────────────────────────────────────────────────────────

const TESTS: [(&str, &str); 11] = [
    ("name", "Name"),
    ("path", "Path"),
    ("extension", "Extension"),
    ("kind", "Kind"),
    ("size", "Size"),
    ("date", "Date"),
    ("tag", "Tag"),
    ("field", "Field"),
    ("project", "Project"),
    ("copies", "Copies"),
    ("held-by", "Kept on"),
];

fn test_id(t: &Test) -> &'static str {
    match t {
        Test::Name { .. } => "name",
        Test::Path { .. } => "path",
        Test::Extension { .. } => "extension",
        Test::Kind { .. } => "kind",
        Test::Size { .. } => "size",
        Test::Date { .. } => "date",
        Test::Tag { .. } => "tag",
        Test::Field { .. } => "field",
        Test::Project { .. } => "project",
        Test::Copies { .. } => "copies",
        Test::HeldBy { .. } => "held-by",
    }
}

fn new_test(id: &str) -> Test {
    let text = || Text {
        op: TextOp::Contains,
        value: String::new(),
    };
    match id {
        "path" => Test::Path { text: text() },
        "extension" => Test::Extension { any: vec![] },
        "kind" => Test::Kind {
            kind: "audio".into(),
            family: true,
        },
        "size" => Test::Size {
            cmp: Cmp::More,
            bytes: 100 * 1_048_576,
        },
        "date" => Test::Date {
            of: DateOf::Modified,
            range: Range::OlderThan {
                n: 30,
                unit: Unit::Days,
            },
        },
        "tag" => Test::Tag { tag: String::new() },
        "field" => Test::Field {
            name: String::new(),
            text: text(),
        },
        "project" => Test::Project {
            project: String::new(),
        },
        "copies" => Test::Copies {
            cmp: Cmp::Less,
            n: 2,
        },
        "held-by" => Test::HeldBy {
            device: String::new(),
        },
        _ => Test::Name { text: text() },
    }
}

const ACTIONS: [(&str, &str); 10] = [
    ("tag", "Add tags"),
    ("untag", "Remove tags"),
    ("field", "Set a field"),
    ("project", "Add to project"),
    ("copy", "Copy to"),
    ("move", "Move to"),
    ("rename", "Rename"),
    ("sidecars", "Make previews"),
    ("available", "Keep reachable"),
    ("trash", "Move to the Drive's Trash"),
];

fn new_action(id: &str) -> Action {
    let dest = || Dest::Drive {
        path: "Sorted/{year}".into(),
    };
    match id {
        "untag" => Action::RemoveTags { tags: vec![] },
        "field" => Action::SetField {
            name: "Source".into(),
            value: "{device}".into(),
        },
        "project" => Action::AddToProject {
            project: String::new(),
        },
        "copy" => Action::Copy {
            to: dest(),
            name: String::new(),
        },
        "move" => Action::Move {
            to: dest(),
            name: String::new(),
        },
        "rename" => Action::Rename {
            name: "{year}-{month}-{day} {name}.{ext}".into(),
        },
        "sidecars" => Action::Sidecars {
            thumbnail: true,
            waveform: true,
        },
        "available" => Action::HighlyAvailable,
        "trash" => Action::Trash,
        _ => Action::AddTags { tags: vec![] },
    }
}

/// The lists the editor's pickers offer.
#[derive(Clone, PartialEq)]
struct Lists {
    devices: Vec<(String, String)>,
    locations: Vec<(String, String)>,
    projects: Vec<(String, String)>,
    tags: Vec<(String, String)>,
    kinds: Vec<(String, String)>,
}

#[component]
fn RuleEditor(space: String, draft: Signal<Rule>) -> Element {
    let reg = use_doc(space_doc(&space));
    let tags = use_doc(drive_spine::tags::tags_doc(&space));
    let spine = use_doc(drive_spine::spine_doc(&space));
    let kinds = Kinds::load(&spine.loro());
    let names = Names::load(&reg.loro(), &tags.loro(), &kinds);
    let lists = Lists {
        devices: names
            .devices
            .iter()
            .map(|d| (d.id.clone(), d.name.clone()))
            .collect(),
        locations: names
            .locations
            .iter()
            .filter(|l| !l.in_storage)
            .map(|l| (l.id.clone(), names.location(&l.id)))
            .collect(),
        projects: names.projects.clone(),
        tags: names.tags.clone(),
        kinds: kinds
            .all()
            .iter()
            .filter(|k| k.doc_prefix.is_empty())
            .map(|k| (k.id.clone(), k.name.clone()))
            .collect(),
    };
    let r = draft();
    let problem = Matcher::new(&r).err().map(|e| e.to_string());
    rsx! {
        div { class: "redit",
            label { class: "field",
                span { "Name" }
                input { value: "{r.name}", oninput: move |e| draft.write().name = e.value() }
            }
            fieldset {
                legend { "Where" }
                ScopeEditor { draft, lists: lists.clone() }
            }
            fieldset {
                legend { "When" }
                div { class: "row",
                    label { class: "check",
                        input {
                            r#type: "checkbox",
                            checked: r.trigger.on_change,
                            onchange: move |e| draft.write().trigger.on_change = e.checked(),
                        }
                        "When files change"
                    }
                    label { class: "check",
                        input {
                            r#type: "checkbox",
                            checked: r.trigger.every_minutes > 0,
                            onchange: move |e| draft.write().trigger.every_minutes = if e.checked() { 60 } else { 0 },
                        }
                        "On a schedule"
                    }
                    if r.trigger.every_minutes > 0 {
                        label { class: "check",
                            "every"
                            input {
                                class: "num",
                                r#type: "number",
                                min: "1",
                                value: "{r.trigger.every_minutes}",
                                onchange: move |e| draft.write().trigger.every_minutes = e.value().parse::<u32>().unwrap_or(60).max(1),
                            }
                            "minutes"
                        }
                    }
                }
            }
            fieldset {
                legend { "Which files" }
                if r.when.groups.len() > 1 {
                    div { class: "row",
                        "Match"
                        select {
                            onchange: move |e| draft.write().when.all = e.value() == "all",
                            option { value: "all", selected: r.when.all, "all" }
                            option { value: "any", selected: !r.when.all, "any" }
                        }
                        "of these groups"
                    }
                }
                if r.when.groups.is_empty() {
                    span { class: "muted", "Every file" }
                }
                for (gi , g) in r.when.groups.iter().enumerate() {
                    div { key: "{gi}", class: "rgroup",
                        div { class: "row",
                            select {
                                onchange: move |e| {
                                    if let Some(group) = draft.write().when.groups.get_mut(gi) {
                                        group.all = e.value() == "all";
                                    }
                                },
                                option { value: "all", selected: g.all, "All of" }
                                option { value: "any", selected: !g.all, "Any of" }
                            }
                            button {
                                class: "x",
                                title: "Remove the group",
                                onclick: move |_| {
                                    let mut rule = draft.write();
                                    if gi < rule.when.groups.len() {
                                        rule.when.groups.remove(gi);
                                    }
                                },
                                "×"
                            }
                        }
                        for (ci , c) in g.conditions.iter().enumerate() {
                            ConditionRow { key: "{gi}-{ci}", draft, gi, ci, cond: c.clone(), lists: lists.clone() }
                        }
                        button {
                            class: "primary ghost small",
                            onclick: move |_| {
                                if let Some(group) = draft.write().when.groups.get_mut(gi) {
                                    group.conditions.push(Condition::is(new_test("name")));
                                }
                            },
                            "+ Condition"
                        }
                    }
                }
                button {
                    class: "primary ghost small",
                    onclick: move |_| {
                        draft
                            .write()
                            .when
                            .groups
                            .push(Group {
                                all: true,
                                conditions: vec![Condition::is(new_test("name"))],
                            })
                    },
                    "+ Group"
                }
            }
            fieldset {
                legend { "Do" }
                for (ai , a) in r.actions.iter().enumerate() {
                    ActionRow { key: "{ai}-{a.kind()}", draft, ai, action: a.clone(), lists: lists.clone() }
                }
                drive_dioxus::ui::AddPick {
                    class: "add",
                    prompt: "+ Action…",
                    on_pick: move |v: String| draft.write().actions.push(new_action(&v)),
                    for (id , label) in ACTIONS {
                        option { key: "{id}", value: "{id}", "{label}" }
                    }
                }
            }
            if let Some(p) = problem {
                p { class: "searcherr", "{p}" }
            }
        }
    }
}

fn select_opts(list: &[(String, String)], cur: &str, none: &str) -> Element {
    rsx! {
        option { value: "", selected: cur.is_empty(), "{none}" }
        for (id , name) in list.iter() {
            option { key: "{id}", value: "{id}", selected: cur == id, "{name}" }
        }
    }
}

#[component]
fn ScopeEditor(draft: Signal<Rule>, lists: Lists) -> Element {
    let r = draft();
    let mode = match &r.scope.devices {
        Devices::All => "all",
        Devices::Roles(_) => "roles",
        Devices::Named(_) => "named",
    };
    let picked: Vec<String> = match &r.scope.devices {
        Devices::Roles(v) | Devices::Named(v) => v.clone(),
        Devices::All => vec![],
    };
    rsx! {
        div { class: "row",
            "Computers"
            select {
                onchange: move |e| {
                    draft.write().scope.devices = match e.value().as_str() {
                        "roles" => Devices::Roles(vec!["workstation".into()]),
                        "named" => Devices::Named(vec![]),
                        _ => Devices::All,
                    };
                },
                option { value: "all", selected: mode == "all", "All" }
                option { value: "roles", selected: mode == "roles", "By role" }
                option { value: "named", selected: mode == "named", "Picked ones" }
            }
        }
        if mode != "all" {
            div { class: "row wrap",
                for (id , name) in if mode == "roles" { vec![("workstation".to_string(), "Workstations".to_string()), ("storage-server".to_string(), "Storage servers".to_string())] } else { lists.devices.clone() } {
                    {
                        let on = picked.contains(&id);
                        let id2 = id.clone();
                        rsx! {
                            label { key: "{id}", class: "check",
                                input {
                                    r#type: "checkbox",
                                    checked: on,
                                    onchange: move |e| {
                                        let mut w = draft.write();
                                        if let Devices::Roles(v) | Devices::Named(v) = &mut w.scope.devices {
                                            v.retain(|x| *x != id2);
                                            if e.checked() {
                                                v.push(id2.clone());
                                            }
                                        }
                                    },
                                }
                                "{name}"
                            }
                        }
                    }
                }
            }
        }
        div { class: "places",
            "Places"
            if r.scope.places.is_empty() {
                span { class: "muted", " Everywhere" }
            }
            for (pi , p) in r.scope.places.iter().enumerate() {
                div { key: "{pi}", class: "row",
                    match p.clone() {
                        RulePlace::Location { location, path } => rsx! {
                            select {
                                onchange: move |e| {
                                    if let Some(RulePlace::Location { location, .. }) = draft.write().scope.places.get_mut(pi) {
                                        *location = e.value();
                                    }
                                },
                                {select_opts(&lists.locations, &location, "a folder…")}
                            }
                            input {
                                placeholder: "folder inside (empty: all of it)",
                                value: "{path}",
                                oninput: move |e| {
                                    if let Some(RulePlace::Location { path, .. }) = draft.write().scope.places.get_mut(pi) {
                                        *path = e.value();
                                    }
                                },
                            }
                        },
                        RulePlace::Drive { path } => rsx! {
                            span { "Drive folder" }
                            input {
                                placeholder: "folder (empty: all of it)",
                                value: "{path}",
                                oninput: move |e| {
                                    if let Some(RulePlace::Drive { path }) = draft.write().scope.places.get_mut(pi) {
                                        *path = e.value();
                                    }
                                },
                            }
                        },
                        RulePlace::Project { project } => rsx! {
                            span { "Project" }
                            select {
                                onchange: move |e| {
                                    if let Some(RulePlace::Project { project }) = draft.write().scope.places.get_mut(pi) {
                                        *project = e.value();
                                    }
                                },
                                {select_opts(&lists.projects, &project, "a project…")}
                            }
                        },
                        RulePlace::Tag { tag } => rsx! {
                            span { "Tagged" }
                            select {
                                onchange: move |e| {
                                    if let Some(RulePlace::Tag { tag }) = draft.write().scope.places.get_mut(pi) {
                                        *tag = e.value();
                                    }
                                },
                                {select_opts(&lists.tags, &tag, "a tag…")}
                            }
                        },
                    }
                    button {
                        class: "x",
                        onclick: move |_| {
                            let mut rule = draft.write();
                            if pi < rule.scope.places.len() {
                                rule.scope.places.remove(pi);
                            }
                        },
                        "×"
                    }
                }
            }
            drive_dioxus::ui::AddPick {
                class: "add",
                prompt: "+ Place…",
                on_pick: move |v: String| {
                    let p = match v.as_str() {
                        "location" => Some(RulePlace::Location { location: String::new(), path: String::new() }),
                        "drive" => Some(RulePlace::Drive { path: String::new() }),
                        "project" => Some(RulePlace::Project { project: String::new() }),
                        "tag" => Some(RulePlace::Tag { tag: String::new() }),
                        _ => None,
                    };
                    if let Some(p) = p {
                        draft.write().scope.places.push(p);
                    }
                },
                option { value: "location", "A computer's folder" }
                option { value: "drive", "A Drive folder" }
                option { value: "project", "A project" }
                option { value: "tag", "Things with a tag" }
            }
        }
    }
}

fn text_editor(text: Text, mut set: impl FnMut(Text) + Clone + 'static) -> Element {
    let t2 = text.clone();
    let mut set2 = set.clone();
    rsx! {
        select {
            onchange: move |e| {
                let mut t = text.clone();
                t.op = TextOp::parse(&e.value());
                set(t);
            },
            for op in TextOp::ALL {
                option { key: "{op.id()}", value: "{op.id()}", selected: t2.op == op, "{op.label()}" }
            }
        }
        input {
            value: "{t2.value}",
            placeholder: if t2.op == TextOp::Matches { "regular expression" } else { "text" },
            oninput: {
                let t2 = t2.clone();
                move |e: FormEvent| {
                    let mut t = t2.clone();
                    t.value = e.value();
                    set2(t);
                }
            },
        }
    }
}

const BYTES_PER_MIB: u128 = 1 << 20;
const MIB_DECIMAL_PLACES: usize = 20;

fn size_in_mib(bytes: u64) -> String {
    let bytes = u128::from(bytes);
    let whole = bytes / BYTES_PER_MIB;
    let remainder = bytes % BYTES_PER_MIB;
    if remainder == 0 {
        return whole.to_string();
    }
    // A fraction with denominator 2^20 has at most 20 decimal places.
    let decimal = remainder * 5_u128.pow(MIB_DECIMAL_PLACES as u32);
    let fraction = format!("{decimal:0MIB_DECIMAL_PLACES$}");
    format!("{whole}.{}", fraction.trim_end_matches('0'))
}

fn bytes_from_mib(value: &str) -> Option<u64> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if value.is_empty()
        || value == "."
        || fraction.len() > MIB_DECIMAL_PLACES
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let whole = if whole.is_empty() {
        0
    } else {
        u128::from(whole.parse::<u64>().ok()?)
    };
    let partial = if fraction.is_empty() {
        0
    } else {
        let scale = 10_u128.pow(fraction.len() as u32);
        (fraction.parse::<u128>().ok()? * BYTES_PER_MIB + scale / 2) / scale
    };
    u64::try_from(whole * BYTES_PER_MIB + partial).ok()
}

#[component]
fn ConditionRow(
    draft: Signal<Rule>,
    gi: usize,
    ci: usize,
    cond: Condition,
    lists: Lists,
) -> Element {
    let mut put = move |t: Test| {
        if let Some(c) = draft
            .write()
            .when
            .groups
            .get_mut(gi)
            .and_then(|g| g.conditions.get_mut(ci))
        {
            c.test = t;
        }
    };
    let body = match cond.test.clone() {
        Test::Name { text } => text_editor(text, move |text| put(Test::Name { text })),
        Test::Path { text } => text_editor(text, move |text| put(Test::Path { text })),
        Test::Extension { any } => rsx! {
            input {
                placeholder: "wav, aif, mp3",
                value: "{any.join(\", \")}",
                onchange: move |e| put(Test::Extension {
                    any: e.value().split([',', ' ']).map(|s| s.trim().trim_start_matches('.').to_string()).filter(|s| !s.is_empty()).collect(),
                }),
            }
        },
        Test::Kind { kind, family } => rsx! {
            select {
                onchange: move |e| put(Test::Kind { kind: e.value(), family }),
                {select_opts(&lists.kinds, &kind, "a kind…")}
            }
            label { class: "check",
                input {
                    r#type: "checkbox",
                    checked: family,
                    onchange: {
                        let kind = kind.clone();
                        move |e: FormEvent| put(Test::Kind { kind: kind.clone(), family: e.checked() })
                    },
                }
                "or a kind of it"
            }
        },
        Test::Size { cmp, bytes } => rsx! {
            select {
                onchange: move |e| put(Test::Size { cmp: Cmp::parse(&e.value()), bytes }),
                for c in Cmp::ALL {
                    option { key: "{c.id()}", value: "{c.id()}", selected: c == cmp, "{c.label()}" }
                }
            }
            input {
                class: "num",
                r#type: "number",
                min: "0",
                step: "any",
                value: "{size_in_mib(bytes)}",
                onchange: move |e| {
                    if let Some(bytes) = bytes_from_mib(&e.value()) {
                        put(Test::Size { cmp, bytes });
                    }
                },
            }
            span { "MB" }
        },
        Test::Date { of, range } => {
            let (kind, n, unit, day) = match &range {
                Range::InLast { n, unit } => ("in-last", *n, *unit, String::new()),
                Range::OlderThan { n, unit } => ("older-than", *n, *unit, String::new()),
                Range::Before { day } => ("before", 0, Unit::Days, day.clone()),
                Range::After { day } => ("after", 0, Unit::Days, day.clone()),
            };
            let mk = move |kind: &str, n: u32, unit: Unit, day: String| match kind {
                "in-last" => Range::InLast { n, unit },
                "before" => Range::Before { day },
                "after" => Range::After { day },
                _ => Range::OlderThan { n, unit },
            };
            let day2 = day.clone();
            let day3 = day.clone();
            let kind_s = kind.to_string();
            let kind_s2 = kind.to_string();
            let kind_s3 = kind.to_string();
            rsx! {
                select {
                    onchange: {
                        let range = range.clone();
                        move |e: FormEvent| put(Test::Date { of: DateOf::parse(&e.value()), range: range.clone() })
                    },
                    for o in DateOf::ALL {
                        option { key: "{o.id()}", value: "{o.id()}", selected: o == of, "{o.id()}" }
                    }
                }
                select {
                    onchange: move |e| put(Test::Date { of, range: mk(&e.value(), n.max(1), unit, day2.clone()) }),
                    option { value: "in-last", selected: kind == "in-last", "in the last" }
                    option { value: "older-than", selected: kind == "older-than", "more than … ago" }
                    option { value: "before", selected: kind == "before", "before" }
                    option { value: "after", selected: kind == "after", "on or after" }
                }
                if kind == "in-last" || kind == "older-than" {
                    input {
                        class: "num",
                        r#type: "number",
                        min: "1",
                        value: "{n}",
                        oninput: move |e| put(Test::Date { of, range: mk(&kind_s, e.value().parse().unwrap_or(1), unit, String::new()) }),
                    }
                    select {
                        onchange: move |e| put(Test::Date { of, range: mk(&kind_s2, n, Unit::parse(&e.value()), String::new()) }),
                        for u in Unit::ALL {
                            option { key: "{u.id()}", value: "{u.id()}", selected: u == unit, "{u.id()}" }
                        }
                    }
                } else {
                    input {
                        r#type: "date",
                        value: "{day3}",
                        oninput: move |e| put(Test::Date { of, range: mk(&kind_s3, 0, unit, e.value()) }),
                    }
                }
            }
        }
        Test::Tag { tag } => rsx! {
            select {
                onchange: move |e| put(Test::Tag { tag: e.value() }),
                {select_opts(&lists.tags, &tag, "a tag…")}
            }
        },
        Test::Field { name, text } => {
            let n2 = name.clone();
            let t1 = text.clone();
            rsx! {
                input {
                    class: "short",
                    placeholder: "field",
                    value: "{name}",
                    oninput: move |e: FormEvent| put(Test::Field { name: e.value(), text: t1.clone() }),
                }
                {text_editor(text, move |text| put(Test::Field { name: n2.clone(), text }))}
            }
        }
        Test::Project { project } => rsx! {
            select {
                onchange: move |e| put(Test::Project { project: e.value() }),
                {select_opts(&lists.projects, &project, "any project")}
            }
        },
        Test::Copies { cmp, n } => rsx! {
            select {
                onchange: move |e| put(Test::Copies { cmp: Cmp::parse(&e.value()), n }),
                for c in Cmp::ALL {
                    option { key: "{c.id()}", value: "{c.id()}", selected: c == cmp, "{c.label()}" }
                }
            }
            input {
                class: "num",
                r#type: "number",
                min: "0",
                value: "{n}",
                oninput: move |e| put(Test::Copies { cmp, n: e.value().parse().unwrap_or(0) }),
            }
        },
        Test::HeldBy { device } => rsx! {
            select {
                onchange: move |e| put(Test::HeldBy { device: e.value() }),
                {select_opts(&lists.devices, &device, "a computer…")}
            }
        },
    };
    let kind = test_id(&cond.test);
    rsx! {
        div { class: "cond",
            select {
                class: "not",
                onchange: move |e| {
                    if let Some(c) = draft.write().when.groups.get_mut(gi).and_then(|g| g.conditions.get_mut(ci)) {
                        c.not = e.value() == "not";
                    }
                },
                option { value: "is", selected: !cond.not, "is" }
                option { value: "not", selected: cond.not, "not" }
            }
            select {
                onchange: move |e| put(new_test(&e.value())),
                for (id , label) in TESTS {
                    option { key: "{id}", value: "{id}", selected: kind == id, "{label}" }
                }
            }
            {body}
            button {
                class: "x",
                onclick: move |_| {
                    if let Some(g) = draft.write().when.groups.get_mut(gi)
                        && ci < g.conditions.len()
                    {
                        g.conditions.remove(ci);
                    }
                },
                "×"
            }
        }
    }
}

fn dest_editor(to: Dest, lists: &Lists, mut set: impl FnMut(Dest) + Clone + 'static) -> Element {
    let (where_, location, path) = match &to {
        Dest::Location { location, path } => ("location", location.clone(), path.clone()),
        Dest::Drive { path } => ("drive", String::new(), path.clone()),
    };
    let mut set2 = set.clone();
    let mut set3 = set.clone();
    let (l2, p2, p3) = (location.clone(), path.clone(), path.clone());
    rsx! {
        select {
            onchange: move |e| set(if e.value() == "drive" {
                Dest::Drive { path: p2.clone() }
            } else {
                Dest::Location { location: String::new(), path: p2.clone() }
            }),
            option { value: "drive", selected: where_ == "drive", "the Drive" }
            option { value: "location", selected: where_ == "location", "a computer's folder" }
        }
        if where_ == "location" {
            select {
                onchange: move |e| set2(Dest::Location { location: e.value(), path: p3.clone() }),
                {select_opts(&lists.locations, &location, "a folder…")}
            }
        }
        input {
            placeholder: "folder, e.g. Sorted/{{year}}/{{month}}",
            value: "{path}",
            oninput: move |e| set3(if where_ == "drive" {
                Dest::Drive { path: e.value() }
            } else {
                Dest::Location { location: l2.clone(), path: e.value() }
            }),
        }
    }
}

fn tag_picker(
    tags: Vec<String>,
    lists: &Lists,
    set: impl FnMut(Vec<String>) + Clone + 'static,
) -> Element {
    let mut set2 = set.clone();
    let t2 = tags.clone();
    rsx! {
        for t in tags.iter() {
            {
                let (t, tags) = (t.clone(), tags.clone());
                let mut set = set.clone();
                let label = lists.tags.iter().find(|(i, _)| *i == t).map_or(t.clone(), |(_, n)| n.clone());
                rsx! {
                    span { key: "{t}", class: "chip",
                        "{label} "
                        button { class: "x", onclick: move |_| set(tags.iter().filter(|x| **x != t).cloned().collect()), "×" }
                    }
                }
            }
        }
        drive_dioxus::ui::AddPick {
            prompt: "+ tag…",
            on_pick: move |v: String| {
                if !t2.contains(&v) {
                    let mut n = t2.clone();
                    n.push(v);
                    set2(n);
                }
            },
            for (id , name) in lists.tags.iter() {
                option { key: "{id}", value: "{id}", "{name}" }
            }
        }
    }
}

/// A picker for what a new name can be made of, put at its end.
#[component]
fn NamePart(on_pick: EventHandler<String>) -> Element {
    rsx! {
        drive_dioxus::ui::AddPick {
            class: "part",
            prompt: "+ Part…",
            on_pick,
            for (part , label) in [
                ("{name}", "The name it has"),
                (".{ext}", "Its ending"),
                ("{year}", "Year"),
                ("{month}", "Month"),
                ("{day}", "Day"),
                ("{kind}", "Kind"),
                ("{project}", "Project"),
                ("{device}", "Computer"),
            ]
            {
                option { key: "{label}", value: part, "{label}" }
            }
        }
    }
}

#[component]
fn ActionRow(draft: Signal<Rule>, ai: usize, action: Action, lists: Lists) -> Element {
    let mut put = move |a: Action| {
        if let Some(x) = draft.write().actions.get_mut(ai) {
            *x = a;
        }
    };
    let label = ACTIONS
        .iter()
        .find(|(id, _)| *id == action.kind())
        .map_or("", |(_, l)| *l);
    let body = match action.clone() {
        Action::AddTags { tags } => {
            tag_picker(tags, &lists, move |tags| put(Action::AddTags { tags }))
        }
        Action::RemoveTags { tags } => {
            tag_picker(tags, &lists, move |tags| put(Action::RemoveTags { tags }))
        }
        Action::SetField { name, value } => {
            let (n2, v2) = (name.clone(), value.clone());
            rsx! {
                input { class: "short", placeholder: "field", value: "{name}", oninput: move |e| put(Action::SetField { name: e.value(), value: v2.clone() }) }
                input { placeholder: "value", value: "{value}", oninput: move |e| put(Action::SetField { name: n2.clone(), value: e.value() }) }
            }
        }
        Action::AddToProject { project } => rsx! {
            select {
                onchange: move |e| put(Action::AddToProject { project: e.value() }),
                {select_opts(&lists.projects, &project, "a project…")}
            }
        },
        Action::Copy { to, name } | Action::Move { to, name } => {
            let copy = matches!(action, Action::Copy { .. });
            let (n2, to2) = (name.clone(), to.clone());
            let (n3, to3) = (name.clone(), to.clone());
            let mk = move |to: Dest, name: String| {
                if copy {
                    Action::Copy { to, name }
                } else {
                    Action::Move { to, name }
                }
            };
            rsx! {
                {dest_editor(to, &lists, move |to| put(mk(to, n2.clone())))}
                input {
                    placeholder: "new name (empty: keep it)",
                    value: "{name}",
                    oninput: move |e| put(mk(to2.clone(), e.value())),
                }
                NamePart { on_pick: move |part: String| put(mk(to3.clone(), format!("{n3}{part}"))) }
            }
        }
        Action::Rename { name } => {
            let n2 = name.clone();
            rsx! {
                input { value: "{name}", oninput: move |e| put(Action::Rename { name: e.value() }) }
                NamePart { on_pick: move |part: String| put(Action::Rename { name: format!("{n2}{part}") }) }
            }
        }
        Action::Sidecars {
            thumbnail,
            waveform,
        } => rsx! {
            label { class: "check",
                input { r#type: "checkbox", checked: thumbnail, onchange: move |e| put(Action::Sidecars { thumbnail: e.checked(), waveform }) }
                "thumbnail"
            }
            label { class: "check",
                input { r#type: "checkbox", checked: waveform, onchange: move |e| put(Action::Sidecars { thumbnail, waveform: e.checked() }) }
                "waveform"
            }
        },
        Action::HighlyAvailable | Action::Trash => rsx! {},
    };
    let n = draft().actions.len();
    rsx! {
        div { class: "act",
            span { class: "ord", "{ai + 1}." }
            span { class: "albl", "{label}" }
            {body}
            div { class: "moves",
                button {
                    class: "x",
                    disabled: ai == 0,
                    onclick: move |_| {
                        let mut rule = draft.write();
                        if ai > 0 && ai < rule.actions.len() {
                            rule.actions.swap(ai, ai - 1);
                        }
                    },
                    "↑"
                }
                button {
                    class: "x",
                    disabled: ai + 1 >= n,
                    onclick: move |_| {
                        let mut rule = draft.write();
                        if ai + 1 < rule.actions.len() {
                            rule.actions.swap(ai, ai + 1);
                        }
                    },
                    "↓"
                }
                button {
                    class: "x",
                    onclick: move |_| {
                        let mut w = draft.write();
                        if ai < w.actions.len() {
                            w.actions.remove(ai);
                        }
                    },
                    "×"
                }
            }
        }
    }
}

/// The sidebar's entry.
#[component]
pub fn SidebarRules() -> Element {
    let space = use_drive().org.clone();
    let rules_doc = use_doc(doc::rules_doc(&space));
    let n = doc::rules(&rules_doc.loro())
        .iter()
        .filter(|r| r.enabled)
        .count();
    rsx! {
        crate::shell::PlaceRow {
            at: crate::nav::At { place: Place::Rules, within: None },
            label: "Rules",
            icon: "Sync",
            note: if n > 0 { n.to_string() } else { String::new() },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_input_round_trips_bytes() {
        for bytes in [0, 1, 512, 524_288, 1_048_576, 1_048_577, u64::MAX] {
            assert_eq!(bytes_from_mib(&size_in_mib(bytes)), Some(bytes));
        }
        assert_eq!(size_in_mib(524_288), "0.5");
        assert_eq!(bytes_from_mib(".25"), Some(262_144));
    }

    #[test]
    fn size_input_rejects_out_of_range_or_invalid_values() {
        for value in [
            "17592186044416",
            "18446744073709551615",
            "-1",
            ".",
            "",
            "NaN",
        ] {
            assert_eq!(bytes_from_mib(value), None, "{value}");
        }
    }
}
