//! File rules over the Drive tree (docs/rules.md): the devices' agents run
//! the rules over their own locations; the node runs them over each org's
//! Drive tree, with the same evaluator (`drive_rules`). Its actions are
//! document edits only (tags, fields, moves and copies inside the tree,
//! the Trash folder), each journalled with its undo; a copy to a
//! computer's location is left in the journal for that computer's agent.
//!
//! Every 15 s the node looks at each org that has rules: "Run now"
//! requests, schedules, the tree having changed (rules that run on
//! change), and undos asked of it.
//!
//! A file's date is written by the computer that saved it, and the node's
//! own clock can be wrong too: a rule that tells files by their dates
//! counts from when the node first saw a file as it is ([`FirstSeen`]),
//! and waits while the node's clock is not steady ([`CLOCK_HOLD_MS`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use drive_files::{projects, space, tree};
use drive_rules::clock::{self, Clock};
use drive_rules::eval::{self, Effect, Facts, Item, Spot};
use drive_rules::guard::{self, Guard};
use drive_rules::journal::{self, Entry, Preview, Row, Status, Undo};
use drive_rules::names::is_temporary;
use drive_rules::{DeviceInfo, LocInfo, Matcher, Mode, Rule, Runner, World, doc};
use drive_spine::kinds::Kinds;
use drive_spine::tags::{Library, Target};
use loro::{ExportMode, LoroDoc};
use serde::{Deserialize, Serialize};

use crate::rooms::Rooms;

const SETTLE_MS: i64 = 60_000;
const NODE: &str = "node";
/// How long the node's clock must have run steadily after a jump before a
/// rule acts on a file's age: a server's clock that was wrong at its start
/// is put right (or noticed) in that time, and days are what such rules
/// count anyway.
const CLOCK_HOLD_MS: i64 = 24 * 3600 * 1000;
/// Drive did not exist before this day (2020-01-01): a time before it was
/// written by a clock that knew no better.
const BEFORE_DRIVE_MS: i64 = 1_577_836_800_000;

/// File id → its content, and when the node first saw it so by its own
/// clock (0: it was there at the first look).
type FirstSeen = BTreeMap<String, (String, i64)>;

#[derive(Default, Serialize, Deserialize)]
struct State {
    guard: Guard,
    handled: BTreeMap<String, i64>,
    scheduled: BTreeMap<String, i64>,
    /// Org → the files document's version the on-change rules last saw.
    seen_files: BTreeMap<String, Vec<u8>>,
    /// Rule → the rule as last run (switched on, made live or edited:
    /// it runs once at once).
    #[serde(default)]
    seen_rules: BTreeMap<String, String>,
    /// Org → when its journal was last compacted.
    #[serde(default)]
    compacted: BTreeMap<String, i64>,
    /// How the node's clock has run.
    #[serde(default)]
    clock: Clock,
    /// Rules to run once the clock is steady, whatever else happens.
    #[serde(default)]
    again: BTreeSet<String>,
    /// Org → its files, for the rules that tell files by their dates.
    #[serde(default)]
    first_seen: BTreeMap<String, FirstSeen>,
}

/// How often the node compacts an org's journal.
const COMPACT_EVERY_MS: i64 = 3600 * 1000;

/// What a rule is, as a string (its switches and its content).
fn sig(r: &Rule) -> String {
    serde_json::to_string(r).unwrap_or_default()
}

async fn copy_of(rooms: &Rooms, id: &str) -> LoroDoc {
    let bytes = rooms
        .read(id, |d| d.export(ExportMode::Snapshot).unwrap_or_default())
        .await;
    let d = LoroDoc::new();
    let _ = d.import(&bytes);
    d
}

/// Run until the process stops.
pub async fn run_loop(rooms: Arc<Rooms>, data: PathBuf) {
    let path = data.join("rules-state.json");
    let (mut st, mut lost) = load_state(&path);
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    loop {
        tick.tick().await;
        let orgs: Vec<String> = match rooms.store.ids().await {
            Ok(l) => l
                .into_iter()
                .filter_map(|id| {
                    id.strip_suffix(&format!("/{}", doc::RULES))
                        .map(str::to_string)
                })
                .collect(),
            Err(_) => continue,
        };
        if std::mem::take(&mut lost) {
            for org in &orgs {
                unsure_of_every_rule(&rooms, org, &mut st).await;
            }
        }
        let mut ids = Vec::new();
        let mut all_read = true;
        for org in orgs {
            // Documents that cannot be read now are not an org with no rules
            // and no files: what its rules did is remembered.
            if !rooms.is_readable(&doc::rules_doc(&org)).await
                || !rooms.is_readable(&drive_files::files_doc(&org)).await
            {
                all_read = false;
                continue;
            }
            ids.extend(pass(&rooms, &org, &mut st).await);
        }
        if all_read {
            forget_gone_rules(&mut st, &ids);
        }
        let now = drive_files::now_ms();
        if st.clock.steady(now, CLOCK_HOLD_MS) {
            st.guard.prune(now);
        }
        save_state(&path, &st);
        rooms
            .rules_tick_ms
            .store(drive_files::now_ms(), std::sync::atomic::Ordering::Relaxed);
    }
}

/// The runner's state from the last start, and whether there is one that
/// does not read: then what the rules did before is unknown, which is not
/// the same as nothing. That one is kept beside it, and stays in place
/// until the next save, so a stop before that finds it again.
fn load_state(path: &Path) -> (State, bool) {
    let read = match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).map_err(std::io::Error::from),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (State::default(), false),
        Err(e) => Err(e),
    };
    match read {
        Ok(st) => (st, false),
        Err(e) => {
            let _ = std::fs::copy(path, path.with_extension("json.unreadable"));
            tracing::warn!(error = %e, "the rules' state does not read: live rules leave the files already there alone");
            (State::default(), true)
        }
    }
}

/// After the state was lost: every rule there is only learns what is there
/// on its next live run ([`Guard::unsure`]), and does so at once, so that
/// what comes later is taken. "Run now" requests from before are answered.
async fn unsure_of_every_rule(rooms: &Rooms, org: &str, st: &mut State) {
    let rules = rooms
        .read(&doc::rules_doc(org), |d| {
            doc::rules(d)
                .into_iter()
                .map(|r| (doc::request(d, &r.id).map(|q| q.at), r))
                .collect::<Vec<_>>()
        })
        .await;
    for (asked, r) in rules {
        if let Some(at) = asked {
            st.handled.insert(r.id.clone(), at);
        }
        st.seen_rules.insert(r.id.clone(), sig(&r));
        st.again.insert(r.id.clone());
        st.guard.unsure.insert(r.id);
    }
}

/// Keep the runner's state for the next start.
fn save_state(path: &Path, st: &State) {
    if let Ok(b) = serde_json::to_vec(st)
        && let Err(e) = crate::write_atomic(path, &b)
    {
        tracing::warn!(error = %e, "the rules' state was not saved");
    }
}

/// What the runner remembers of rules that are gone (`ids`: every org's).
fn forget_gone_rules(st: &mut State, ids: &[String]) {
    st.guard.keep_rules(ids);
    let live = |k: &String| ids.contains(k);
    st.handled.retain(|k, _| live(k));
    st.scheduled.retain(|k, _| live(k));
    st.seen_rules.retain(|k, _| live(k));
    st.again.retain(live);
}

/// The files of a tree as the node sees them `now`, from what it saw at
/// its last look (`before`; `None`: this is the first). A file that is new
/// or has new content since was saved between the two, whatever time the
/// computer that saved it wrote down. At the first look there is nothing
/// to compare with: its recorded time is believed (0), unless it cannot be
/// one.
fn look_at_files(
    before: Option<&FirstSeen>,
    files: &[(String, tree::Entry)],
    now: i64,
) -> FirstSeen {
    let first_seen = |id: &str, e: &tree::Entry| match before {
        Some(b) => b
            .get(id)
            .filter(|(hash, _)| *hash == e.hash)
            // Never ahead of now: it was then the clock that was wrong.
            .map_or(now, |(_, at)| (*at).min(now)),
        None if e.mtime < BEFORE_DRIVE_MS => now,
        None => 0,
    };
    files
        .iter()
        .map(|(_, e)| {
            let id = tree::id_string(e.id);
            let at = first_seen(&id, e);
            (id, (e.hash.clone(), at))
        })
        .collect()
}

/// One org's rules, once. Returns the ids of its rules.
async fn pass(rooms: &Rooms, org: &str, st: &mut State) -> Vec<String> {
    let now = drive_files::now_ms();
    if st.clock.look(now) {
        tracing::warn!(
            "the node's clock jumped by more than a day (or it was off that long): rules by date wait"
        );
    }
    let steady = st.clock.steady(now, CLOCK_HOLD_MS);
    let rules_id = doc::rules_doc(org);
    let rules = rooms.read(&rules_id, doc::rules).await;
    if !rules.iter().any(eval::tests_dates) {
        st.first_seen.remove(org);
    }
    let files_id = drive_files::files_doc(org);
    let vv = rooms.read(&files_id, |d| d.oplog_vv().encode()).await;
    let tree_changed = st.seen_files.get(org) != Some(&vv);
    for r in rules.iter().filter(|r| eval::covers_drive(r)) {
        let req = rooms.read(&rules_id, |d| doc::request(d, &r.id)).await;
        let handled = st.handled.get(&r.id).copied().unwrap_or(0);
        let why = if let Some(q) = req.filter(|q| clock::asked_since(q.at, handled, now)) {
            st.handled.insert(r.id.clone(), q.at);
            // Asked to run now: every file again (never a second copy).
            st.guard.forget_handled(&r.id);
            let live = q.live && r.enabled && r.mode == Mode::Live;
            if live {
                st.guard.learned(&r.id);
            }
            Some(live)
        } else if r.enabled
            && r.trigger.every_minutes > 0
            && clock::due(
                st.scheduled.get(&r.id).copied().unwrap_or(0),
                i64::from(r.trigger.every_minutes) * 60_000,
                now,
            )
        {
            st.scheduled.insert(r.id.clone(), now);
            Some(r.mode == Mode::Live)
        } else if r.enabled
            && (st.seen_rules.get(&r.id) != Some(&sig(r))
                || (r.trigger.on_change && tree_changed)
                || (steady && st.again.contains(&r.id)))
        {
            // Switched on, made live or edited; or the tree changed; or
            // what held it back is over.
            Some(r.mode == Mode::Live)
        } else {
            None
        };
        if let Some(live) = why {
            if st.seen_rules.get(&r.id) != Some(&sig(r)) {
                // Edited (or switched on, made live): every file again.
                st.guard.forget_handled(&r.id);
                if live {
                    st.guard.learned(&r.id);
                }
            }
            st.seen_rules.insert(r.id.clone(), sig(r));
            run(rooms, org, r, live, st).await;
        }
    }
    // What this pass changed counts as seen (rules never feed themselves).
    let vv = rooms.read(&files_id, |d| d.oplog_vv().encode()).await;
    st.seen_files.insert(org.to_string(), vv);
    undos(rooms, org, st).await;
    let ids: Vec<String> = rules.iter().map(|r| r.id.clone()).collect();
    let compacted = st.compacted.get(org).copied().unwrap_or(0);
    if steady && clock::due(compacted, COMPACT_EVERY_MS, now) {
        st.compacted.insert(org.to_string(), now);
        compact(rooms, org, &ids, now).await;
    }
    ids
}

/// Forget an org's old journal entries (`journal::compact`): the node
/// does it for every device, once an hour.
async fn compact(rooms: &Rooms, org: &str, ids: &[String], now: i64) {
    let journal_id = journal::journal_doc(org);
    match rooms
        .edit(&journal_id, "drive rules (node)", |d| {
            journal::compact(d, ids, now).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())
        .flatten()
    {
        Ok(c) if c != journal::Compacted::default() => tracing::info!(
            rules.org = %org,
            rules.entries_forgotten = c.entries,
            rules.previews_forgotten = c.previews,
            rules.runs_forgotten = c.runs,
            "the rules' journal was compacted"
        ),
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(rules.org = %org, error = %e, "the rules' journal was not compacted")
        }
    }
}

/// A rule that did not run: why, for the app.
async fn not_run(rooms: &Rooms, journal_id: &str, run: journal::Run) -> journal::Run {
    rooms
        .edit(journal_id, "drive rules (node)", |j| {
            journal::put_run(j, &run)
        })
        .await
        .ok();
    run
}

/// One rule over an org's Drive tree.
async fn run(rooms: &Rooms, org: &str, rule: &Rule, live: bool, st: &mut State) -> journal::Run {
    let now = drive_files::now_ms();
    let journal_id = journal::journal_doc(org);
    let mut out = journal::Run {
        rule: rule.id.clone(),
        device: NODE.into(),
        at: now,
        live,
        ..journal::Run::default()
    };
    let steady = st.clock.steady(now, CLOCK_HOLD_MS);
    if steady {
        st.again.remove(&rule.id);
    }
    let matcher = match Matcher::new(rule) {
        Ok(m) => m,
        Err(e) => {
            out.error = e.to_string();
            return not_run(rooms, &journal_id, out).await;
        }
    };
    let by_date = eval::tests_dates(rule);
    if live && by_date && !steady {
        out.error = clock::UNSTEADY.into();
        // Said once, not at every change of the tree.
        if st.again.insert(rule.id.clone()) {
            return not_run(rooms, &journal_id, out).await;
        }
        return out;
    }
    // Its memory was lost: this run learns what is there, and does nothing.
    let learning = live && st.guard.unsure.contains(&rule.id);
    let files_id = drive_files::files_doc(org);
    let tags_id = drive_spine::tags::tags_doc(org);
    let files = copy_of(rooms, &files_id).await;
    let tags = copy_of(rooms, &tags_id).await;
    let reg = copy_of(rooms, &drive_files::space_doc(org)).await;
    let spine = copy_of(rooms, &drive_spine::spine_doc(org)).await;
    let kinds = Kinds::load(&spine);
    let lib = Library::load(&tags);
    let devices: Vec<DeviceInfo> = space::devices(&reg)
        .into_iter()
        .map(|d| DeviceInfo {
            id: d.id,
            name: d.name,
            roles: d.roles,
        })
        .collect();
    let locations: Vec<LocInfo> = space::locations(&reg)
        .into_iter()
        .filter(|l| !space::stays_home(&reg, &l.id))
        .map(|l| LocInfo {
            id: l.id,
            name: l.name,
            device: l.device,
            in_storage: !l.storage.is_empty(),
        })
        .collect();
    let projs = projects::projects(&reg);
    let world = World {
        now,
        kinds: &kinds,
        tags: &lib,
        devices: &devices,
        locations: &locations,
        projects: &projs,
        runner: Runner::Node,
    };
    let author = format!("rule {} (node)", rule.name);
    let run_id = format!("node-{now:x}");
    let mut rows = Vec::new();
    // The files this run matched: what the rule handled that is not among
    // them (gone, trashed, no longer matching) is forgotten after.
    let mut seen = std::collections::HashSet::new();
    let listed = tree::files(&files);
    if by_date {
        let looked = look_at_files(st.first_seen.get(org), &listed, now);
        st.first_seen.insert(org.to_string(), looked);
    }
    let first_seen = st.first_seen.get(org).filter(|_| by_date);
    for (path, e) in listed {
        if e.dir || tree::in_trash(&files, e.id) || path.split('/').any(is_temporary) {
            continue;
        }
        let id = tree::id_string(e.id);
        let seen_at = first_seen.and_then(|f| f.get(&id)).map_or(0, |(_, at)| *at);
        let modified = e.mtime.max(seen_at);
        let item = Item::Drive {
            id: id.clone(),
            path,
        };
        let holders: Vec<String> = space::holders(&reg, &e.hash)
            .into_iter()
            .map(|(w, _)| w)
            .collect();
        let facts = Facts {
            item: Some(item.clone()),
            size: e.size,
            modified,
            content: e.hash.clone(),
            copies: holders.len().max(1) as u32,
            holders,
            ..Facts::default()
        };
        if !matcher.matches(&facts, &world) {
            continue;
        }
        seen.insert(item.key());
        if e.hash.is_empty() || now - modified < SETTLE_MS {
            out.skipped += 1;
            continue;
        }
        if st
            .guard
            .holds_off(&rule.id, &item.key(), &e.hash, now)
            .is_some()
        {
            out.skipped += 1;
            continue;
        }
        let fp = guard::fingerprint(&e.hash, e.size, e.mtime);
        if st.guard.handled(&rule.id, &item.key(), &fp) {
            continue;
        }
        let plan = matcher.plan(&facts, &world);
        out.matched += 1;
        rows.push(Row::of(&plan));
        if !live || !plan.does_something() {
            continue;
        }
        st.guard.did(&rule.id, &item.key(), &fp);
        if learning {
            out.skipped += 1;
            continue;
        }
        let mut cur = item.clone();
        for step in &plan.steps {
            if step.blocked.is_some() {
                out.skipped += 1;
                continue;
            }
            if step.noop {
                continue;
            }
            if let Effect::Copy { to } = &step.effect
                && st.guard.has_copied(&rule.id, &to.key(), &fp)
            {
                // Handled again (edited, Run now): copied there already.
                continue;
            }
            let mut j = Entry {
                run: run_id.clone(),
                device: NODE.into(),
                rule: rule.id.clone(),
                rule_name: rule.name.clone(),
                at: drive_files::now_ms(),
                action: step.effect.kind().into(),
                says: step.says.clone(),
                before: Some(cur.clone()),
                content: e.hash.clone(),
                ..Entry::default()
            };
            let result: Result<Option<Item>, String> = match &step.effect {
                Effect::Tag { .. } | Effect::Field { .. } => {
                    let (t, eff, a) = (
                        Target::File(id.clone()),
                        step.effect.clone(),
                        author.clone(),
                    );
                    rooms
                        .edit(&tags_id, &author, move |d| {
                            drive_rules::tree::apply_tags(d, &t, &eff, &a, drive_files::now_ms())
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .flatten()
                        .map(|u| {
                            j.undo = u;
                            None
                        })
                }
                Effect::Move {
                    to: Spot::Drive { .. },
                }
                | Effect::Copy {
                    to: Spot::Drive { .. },
                }
                | Effect::Trash => {
                    let (c, eff) = (cur.clone(), step.effect.clone());
                    rooms
                        .edit(&files_id, &author, move |d| {
                            drive_rules::tree::apply_files(d, &c, &eff)
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .flatten()
                        .map(|(after, u)| {
                            j.undo = u;
                            Some(after)
                        })
                }
                Effect::Copy {
                    to:
                        Spot::Location {
                            device, location, ..
                        },
                } => {
                    // That computer's agent fetches the blob when it is on.
                    j.status = Some(Status::Waiting);
                    j.for_device = device.clone();
                    j.blob = e.hash.clone();
                    let to = match &step.effect {
                        Effect::Copy { to } => to.path(),
                        _ => String::new(),
                    };
                    Ok(Some(Item::Location {
                        device: device.clone(),
                        location: location.clone(),
                        path: to,
                    }))
                }
                other => Err(format!("{} is not done for Drive files", other.kind())),
            };
            match result {
                Ok(after) => {
                    st.guard.touch(&rule.id, &cur.key(), j.at);
                    if let Effect::Copy { to } = &step.effect {
                        st.guard.did_copy(&rule.id, &to.key(), &fp);
                    }
                    if let Some(a) = &after {
                        st.guard.made(&rule.id, &a.key(), &e.hash, j.at);
                        if matches!(step.effect, Effect::Move { .. }) {
                            cur = a.clone();
                        }
                    }
                    j.after = after;
                    if j.status.is_none() {
                        j.status = Some(Status::Done);
                    }
                    if j.status == Some(Status::Waiting) {
                        out.waiting += 1;
                    } else {
                        out.done += 1;
                    }
                }
                Err(err) => {
                    tracing::warn!(rule.name = %rule.name, rules.action = %j.action, error = %err, "a rule's action failed on the Drive tree");
                    j.status = Some(Status::Failed);
                    j.error = err;
                    out.failed += 1;
                }
            }
            let failed = j.status == Some(Status::Failed);
            rooms
                .edit(&journal_id, &author, |d| journal::record(d, &j))
                .await
                .ok();
            if failed {
                break;
            }
        }
    }
    st.guard.keep_handled(&rule.id, |k| seen.contains(k));
    if learning {
        st.guard.learned(&rule.id);
        out.error = guard::LOST.into();
    }
    let p = Preview {
        rule: rule.id.clone(),
        device: NODE.into(),
        at: now,
        matched: out.matched,
        rows,
    };
    let o = out.clone();
    rooms
        .edit(&journal_id, &author, |d| {
            let _ = journal::put_preview(d, &p);
            journal::put_run(d, &o)
        })
        .await
        .ok();
    tracing::info!(
        rule.name = %rule.name,
        rules.org = %org,
        rules.live = live,
        rules.matched = out.matched,
        rules.done = out.done,
        rules.failed = out.failed,
        "a rule ran over the Drive tree"
    );
    out
}

/// Undos asked of the node (its own entries that are not a computer's).
async fn undos(rooms: &Rooms, org: &str, st: &mut State) {
    let journal_id = journal::journal_doc(org);
    let asked: Vec<Entry> = rooms
        .read(&journal_id, |d| {
            journal::entries(d)
                .into_iter()
                .filter(|e| {
                    e.device == NODE
                        && e.undo_requested > 0
                        && matches!(
                            e.status,
                            Some(Status::Done) | Some(Status::Waiting) | Some(Status::UndoRefused)
                        )
                })
                .collect()
        })
        .await;
    if asked.is_empty() {
        return;
    }
    let rules: HashMap<String, Rule> = rooms
        .read(&doc::rules_doc(org), doc::rules)
        .await
        .into_iter()
        .map(|r| (r.id.clone(), r))
        .collect();
    for mut e in asked {
        let author = "undo (node)";
        let result: Result<(), String> = if e.status == Some(Status::Waiting) {
            e.for_device.clear();
            Ok(())
        } else {
            match &e.undo {
                Undo::Tag { .. } | Undo::Field { .. } => {
                    let u = e.undo.clone();
                    rooms
                        .edit(&drive_spine::tags::tags_doc(org), author, move |d| {
                            drive_rules::tree::undo_tags(d, &u, author, drive_files::now_ms())
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .flatten()
                }
                Undo::TreeMove { .. } | Undo::TreeTrash { .. }
                    if rules
                        .get(&e.rule)
                        .is_some_and(|r| r.enabled && r.mode == Mode::Live) =>
                {
                    Err(format!(
                        "{} is live and would do it again at once: switch it off or to a dry run first",
                        e.rule_name
                    ))
                }
                Undo::TreeMove { .. } | Undo::TreeTrash { .. } | Undo::TreeCopy { .. } => {
                    let u = e.undo.clone();
                    rooms
                        .edit(&drive_files::files_doc(org), author, move |d| {
                            drive_rules::tree::undo_files(d, &u)
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .flatten()
                }
                _ => Err("this action cannot be undone".into()),
            }
        };
        match result {
            Ok(()) => {
                e.status = Some(Status::Undone);
                e.error.clear();
            }
            Err(err) => {
                tracing::warn!(rule.name = %e.rule_name, error = %err, "an undo was refused");
                e.status = Some(Status::UndoRefused);
                e.error = err;
            }
        }
        e.undo_requested = 0;
        if let Some(b) = &e.before {
            st.guard.touch(&e.rule, &b.key(), drive_files::now_ms());
        }
        if e.status == Some(Status::Undone) && e.action == "copy" {
            // Taken back: the rule may copy it there again.
            st.guard.forget_copies(&e.rule, &e.content);
        }
        rooms
            .edit(&journal_id, author, |d| journal::record(d, &e))
            .await
            .ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_rules::{Action, Condition, Dest, Group, Test, Text, TextOp, When};

    #[test]
    fn saving_the_state_replaces_the_file_whole() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rules-state.json");
        let mut st = State::default();
        st.handled.insert("old".into(), 1);
        save_state(&path, &st);
        let before = std::fs::read(&path).unwrap();
        // Someone reading the state (or a crash mid-write) must never see a
        // truncated or half-written file: the new state replaces it whole.
        let mut reader = std::fs::File::open(&path).unwrap();
        st.handled.insert("new".into(), 2);
        save_state(&path, &st);
        let mut seen = Vec::new();
        reader.read_to_end(&mut seen).unwrap();
        assert_eq!(seen, before, "the old file was written over in place");
        let now: State = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(now.handled.get("new"), Some(&2));
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(names.len(), 1, "no temporary file is left behind");
    }

    async fn rooms(dir: &std::path::Path) -> Rooms {
        let store = crate::store::Store::open(&dir.join("drive.db"))
            .await
            .unwrap();
        Rooms::new(store, crate::auth::Auth::new(None))
    }

    fn mix_rule() -> Rule {
        Rule {
            name: "File mixes".into(),
            when: When {
                all: true,
                groups: vec![Group {
                    all: true,
                    conditions: vec![Condition::is(Test::Name {
                        text: Text {
                            op: TextOp::Contains,
                            value: "mix".into(),
                        },
                    })],
                }],
            },
            actions: vec![Action::Move {
                to: Dest::Drive {
                    path: "Mixes/{year}".into(),
                },
                name: String::new(),
            }],
            ..Rule::default()
        }
    }

    #[tokio::test]
    async fn the_drive_tree_dry_run_changes_nothing_and_live_runs_undo() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let org = "home";
        let files_id = drive_files::files_doc(org);
        let old = drive_files::now_ms() - 3_600_000;
        let id = rooms
            .edit(&files_id, "test", |d| {
                let inbox = tree::mkdir(d, None, "Inbox").unwrap();
                let f = tree::create_file(d, Some(inbox), "song mix.wav").unwrap();
                tree::set_content(d, f, 3, "abc").unwrap();
                // Written an hour ago (rules wait for fresh files to settle).
                d.get_tree("files")
                    .get_meta(f)
                    .unwrap()
                    .insert("mtime", old)
                    .unwrap();
                tree::create_file(d, Some(inbox), "notes.txt").unwrap();
                tree::id_string(f)
            })
            .await
            .unwrap();
        let rule_id = rooms
            .edit(&doc::rules_doc(org), "test", |d| {
                doc::save(d, &mix_rule(), "test", 1).unwrap()
            })
            .await
            .unwrap();
        let rule = rooms
            .read(&doc::rules_doc(org), |d| doc::rule(d, &rule_id))
            .await
            .unwrap();
        let mut st = State::default();

        // A new rule is a dry run: it says what it would do, changes nothing.
        let before = rooms
            .read(&files_id, |d| d.export(ExportMode::Snapshot).unwrap())
            .await;
        let r = run(&rooms, org, &rule, false, &mut st).await;
        assert_eq!(r.matched, 1);
        assert_eq!(r.done, 0);
        let after = rooms
            .read(&files_id, |d| d.export(ExportMode::Snapshot).unwrap())
            .await;
        assert_eq!(before, after, "a dry run edits nothing");
        let p = rooms
            .read(&journal::journal_doc(org), |d| {
                journal::previews(d, &rule_id)
            })
            .await;
        assert!(p[0].rows[0].steps[0].says.contains("Mixes/"), "{p:?}");

        // Live: moved inside the tree, journalled; the same pass's guard
        // keeps it from being taken again.
        let r = run(&rooms, org, &rule, true, &mut st).await;
        assert_eq!((r.matched, r.done), (1, 1));
        let path = rooms
            .read(&files_id, |d| {
                tree::path_of(d, tree::parse_id(&id).unwrap())
            })
            .await;
        assert!(path.starts_with("Mixes/"), "{path}");
        let r = run(&rooms, org, &rule, true, &mut st).await;
        assert_eq!(r.done, 0, "a rule leaves alone what it just did");

        // Undo (the rule is off): back where it was.
        let entry = rooms
            .read(&journal::journal_doc(org), journal::entries)
            .await
            .remove(0);
        rooms
            .edit(&journal::journal_doc(org), "test", |d| {
                journal::request_undo(d, &entry.id, 5)
            })
            .await
            .unwrap()
            .unwrap();
        undos(&rooms, org, &mut st).await;
        let path = rooms
            .read(&files_id, |d| {
                tree::path_of(d, tree::parse_id(&id).unwrap())
            })
            .await;
        assert_eq!(path, "Inbox/song mix.wav");
        let e = rooms
            .read(&journal::journal_doc(org), |d| journal::entry(d, &entry.id))
            .await
            .unwrap();
        assert_eq!(e.status, Some(Status::Undone));
    }

    #[tokio::test]
    async fn handled_again_a_rule_never_copies_twice_and_forgets_gone_files() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let org = "home";
        let files_id = drive_files::files_doc(org);
        let old = drive_files::now_ms() - 3_600_000;
        let id = rooms
            .edit(&files_id, "test", |d| {
                let inbox = tree::mkdir(d, None, "Inbox").unwrap();
                let f = tree::create_file(d, Some(inbox), "song mix.wav").unwrap();
                tree::set_content(d, f, 3, "abc").unwrap();
                d.get_tree("files")
                    .get_meta(f)
                    .unwrap()
                    .insert("mtime", old)
                    .unwrap();
                f
            })
            .await
            .unwrap();
        let mut r = mix_rule();
        r.actions = vec![Action::Copy {
            to: Dest::Drive {
                path: "Copies".into(),
            },
            name: String::new(),
        }];
        r.scope.places = vec![drive_rules::Place::Drive {
            path: "Inbox".into(),
        }];
        let rule_id = rooms
            .edit(&doc::rules_doc(org), "test", |d| {
                doc::save(d, &r, "test", 1).unwrap()
            })
            .await
            .unwrap();
        let rule = rooms
            .read(&doc::rules_doc(org), |d| doc::rule(d, &rule_id))
            .await
            .unwrap();
        let copies = || async {
            rooms
                .read(&files_id, |d| {
                    tree::files(d)
                        .into_iter()
                        .filter(|(p, e)| p.starts_with("Copies/") && !tree::in_trash(d, e.id))
                        .count()
                })
                .await
        };
        let mut st = State::default();
        let out = run(&rooms, org, &rule, true, &mut st).await;
        assert_eq!(out.done, 1);
        assert_eq!(copies().await, 1);

        // Long after (the cool-down and "made" memory gone), the rule is
        // edited or run now: it handles the file again, but the copy is
        // already there.
        st.guard
            .prune(drive_files::now_ms() + drive_rules::guard::MADE_MS + 1);
        st.guard.forget_handled(&rule.id);
        let out = run(&rooms, org, &rule, true, &mut st).await;
        assert_eq!((out.matched, out.done), (1, 0), "{out:?}");
        assert_eq!(copies().await, 1, "no second copy");
        assert!(st.guard.handled(
            &rule.id,
            &format!("drive:{}", tree::id_string(id)),
            &drive_rules::guard::fingerprint("abc", 3, old)
        ));

        // The file goes to the Trash: the next run forgets it.
        rooms
            .edit(&files_id, "test", |d| tree::trash(d, id).unwrap())
            .await
            .unwrap();
        run(&rooms, org, &rule, true, &mut st).await;
        assert!(st.guard.done.is_empty(), "{:?}", st.guard.done);

        // The rule is removed: everything of it is forgotten.
        st.handled.insert(rule.id.clone(), 1);
        forget_gone_rules(&mut st, &[]);
        assert!(st.guard.copied.is_empty() && st.handled.is_empty() && st.seen_rules.is_empty());
    }

    const DAY: i64 = 24 * 3600 * 1000;

    /// A file at the top of the tree, saved at `mtime` by some computer's
    /// clock.
    async fn saved(rooms: &Rooms, name: &str, hash: &str, mtime: i64) -> loro::TreeID {
        rooms
            .edit(&drive_files::files_doc("home"), "test", |d| {
                let f = tree::create_file(d, None, name).unwrap();
                tree::set_content(d, f, 3, hash).unwrap();
                d.get_tree("files")
                    .get_meta(f)
                    .unwrap()
                    .insert("mtime", mtime)
                    .unwrap();
                f
            })
            .await
            .unwrap()
    }

    async fn in_trash(rooms: &Rooms, id: loro::TreeID) -> bool {
        rooms
            .read(&drive_files::files_doc("home"), |d| tree::in_trash(d, id))
            .await
    }

    /// The rule, saved, on and live. Returns its id.
    async fn live(rooms: &Rooms, rule: &Rule) -> String {
        rooms
            .edit(&doc::rules_doc("home"), "test", |d| {
                let id = doc::save(d, rule, "test", 1).unwrap();
                doc::set_enabled(d, &id, true).unwrap();
                doc::set_mode(d, &id, Mode::Live).unwrap();
                id
            })
            .await
            .unwrap()
    }

    /// "Not modified for 30 days: into the Trash."
    fn old_files_go() -> Rule {
        Rule {
            name: "Old files".into(),
            when: When {
                all: true,
                groups: vec![Group {
                    all: true,
                    conditions: vec![Condition::is(Test::Date {
                        of: drive_rules::DateOf::Modified,
                        range: drive_rules::Range::OlderThan {
                            n: 30,
                            unit: drive_rules::Unit::Days,
                        },
                    })],
                }],
            },
            actions: vec![Action::Trash],
            ..Rule::default()
        }
    }

    /// "Mixes at the top are copied to Copies."
    fn copy_mixes() -> Rule {
        Rule {
            actions: vec![Action::Copy {
                to: Dest::Drive {
                    path: "Copies".into(),
                },
                name: String::new(),
            }],
            ..mix_rule()
        }
    }

    async fn copies(rooms: &Rooms) -> usize {
        rooms
            .read(&drive_files::files_doc("home"), |d| {
                tree::files(d)
                    .iter()
                    .filter(|(p, _)| p.starts_with("Copies/"))
                    .count()
            })
            .await
    }

    #[tokio::test]
    async fn a_file_saved_by_a_computer_with_a_slow_clock_is_not_old() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let now = drive_files::now_ms();
        let old = saved(&rooms, "old.txt", "aaa", now - 40 * DAY).await;
        // From a computer that started in 1970: that says nothing.
        let unknown = saved(&rooms, "unknown.txt", "bbb", 1).await;
        live(&rooms, &old_files_go()).await;
        let mut st = State::default();
        pass(&rooms, "home", &mut st).await;
        assert!(in_trash(&rooms, old).await, "the rule works");
        assert!(!in_trash(&rooms, unknown).await);

        // Saved just now, by a computer whose clock is 40 days behind.
        let fresh = saved(&rooms, "fresh.txt", "ccc", now - 40 * DAY).await;
        pass(&rooms, "home", &mut st).await;
        assert!(!in_trash(&rooms, fresh).await, "it is seconds old");
        let p = rooms
            .read(&journal::journal_doc("home"), journal::entries)
            .await;
        assert_eq!(p.len(), 1, "only old.txt was moved: {p:?}");

        // Unchanged for 31 days by the node's own clock: now it is old.
        let id = tree::id_string(fresh);
        st.first_seen
            .get_mut("home")
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .1 = now - 31 * DAY;
        st.seen_files.clear();
        pass(&rooms, "home", &mut st).await;
        assert!(in_trash(&rooms, fresh).await);
    }

    #[tokio::test]
    async fn a_rule_by_date_waits_until_the_clock_runs_steadily() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let now = drive_files::now_ms();
        let old = saved(&rooms, "old.txt", "aaa", now - 40 * DAY).await;
        let id = live(&rooms, &old_files_go()).await;
        let mut st = State::default();
        // At its last look the clock said another year.
        st.clock.last = now - 365 * DAY;
        pass(&rooms, "home", &mut st).await;
        pass(&rooms, "home", &mut st).await;
        assert!(!in_trash(&rooms, old).await);
        let runs = rooms
            .read(&journal::journal_doc("home"), |d| journal::runs(d, &id))
            .await;
        assert_eq!(runs[0].error, clock::UNSTEADY);

        // Steady for long enough: it runs, though nothing else happened.
        st.clock.jumped = now - CLOCK_HOLD_MS;
        pass(&rooms, "home", &mut st).await;
        assert!(in_trash(&rooms, old).await);
        assert!(st.again.is_empty());
    }

    #[tokio::test]
    async fn times_from_a_clock_that_was_ahead_hold_nothing_up() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let now = drive_files::now_ms();
        saved(&rooms, "one mix.wav", "aaa", now - DAY).await;
        let mut rule = copy_mixes();
        rule.trigger = drive_rules::Trigger {
            on_change: false,
            every_minutes: 60,
        };
        let id = live(&rooms, &rule).await;
        let mut st = State::default();
        pass(&rooms, "home", &mut st).await;
        assert_eq!(copies(&rooms).await, 1);

        // It last ran on its schedule next year.
        saved(&rooms, "two mix.wav", "bbb", now - DAY).await;
        st.scheduled.insert(id.clone(), now + 365 * DAY);
        pass(&rooms, "home", &mut st).await;
        assert_eq!(copies(&rooms).await, 2, "a schedule stuck until then");
        assert!(st.scheduled[&id] <= drive_files::now_ms());

        // The last Run now it answered came from next year.
        saved(&rooms, "three mix.wav", "ccc", now - DAY).await;
        st.handled.insert(id.clone(), now + 365 * DAY);
        rooms
            .edit(&doc::rules_doc("home"), "test", |d| {
                doc::request_run(d, &id, true, "test", now).unwrap()
            })
            .await;
        pass(&rooms, "home", &mut st).await;
        assert_eq!(copies(&rooms).await, 3, "Run now was not heard");
        assert_eq!(st.handled[&id], now);
    }

    #[tokio::test]
    async fn a_state_that_does_not_read_is_not_taken_for_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let now = drive_files::now_ms();
        saved(&rooms, "one mix.wav", "aaa", now - DAY).await;
        live(&rooms, &copy_mixes()).await;
        let mut st = State::default();
        pass(&rooms, "home", &mut st).await;
        assert_eq!(copies(&rooms).await, 1);

        let path = dir.path().join("rules-state.json");
        assert!(!load_state(&path).1, "none yet is not a lost one");
        std::fs::write(&path, b"{").unwrap();
        let (mut st, lost) = load_state(&path);
        assert!(lost && path.exists());
        unsure_of_every_rule(&rooms, "home", &mut st).await;
        pass(&rooms, "home", &mut st).await;
        assert_eq!(copies(&rooms).await, 1, "copied again");
        // It has learned what is there: a new file is taken as ever.
        saved(&rooms, "two mix.wav", "bbb", now - DAY).await;
        pass(&rooms, "home", &mut st).await;
        assert_eq!(copies(&rooms).await, 2);
    }
}
