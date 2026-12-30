//! File rules on this device (docs/rules.md): the agent runs the rules
//! whose scope includes it over its own locations' files, after a
//! location changes (its watcher), on a schedule, and when someone asks
//! ("Run now"); it fetches copies other devices' rules sent it, and undoes
//! what it did when asked. The decisions are `drive_rules`' (the same code
//! as the app's preview); the changes on disk are [`crate::rules_fs`]'s.
//!
//! ```text
//! drive rules ls                      # every rule: on/off, dry run/live, last runs
//! drive rules show NAME               # the rule, and each device's latest dry run
//! drive rules run NAME [--live]       # run it here now (and ask every device and the node)
//! drive rules journal [NAME]          # what rules did, newest first
//! drive rules undo ID                 # take an action back
//! drive rules add FILE.json           # a new rule (off, dry run) from JSON
//! drive rules on|off NAME             # switch it on or off
//! drive rules live|dry-run NAME       # let it act, or only say what it would do
//! drive rules rm NAME
//! ```

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use drive_files::index::IndexEntry;
use drive_files::{projects, space, tree as ftree};
use drive_rules::clock::{self, Clock};
use drive_rules::eval::{self, Effect, Facts, Item, Plan, Spot};
use drive_rules::guard::{self, Guard};
use drive_rules::journal::{self, Entry, Preview, Row, Status, Undo};
use drive_rules::names::{bundle_of, is_bundle, is_temporary};
use drive_rules::{DeviceInfo, LocInfo, Matcher, Mode, Rule, Runner, World, doc};
use drive_spine::kinds::Kinds;
use drive_spine::tags::{Library, Target};
use loro::LoroDoc;
use serde::{Deserialize, Serialize};

use crate::agent::Agent;
use crate::rules_fs::{self, TRASH_DIR};
use crate::working::folder_id;
use crate::{out, settle, start};

/// A file modified this recently may still be being written: rules wait.
pub const SETTLE_MS: i64 = 60_000;

/// How long this device's clock must have run steadily after a jump before
/// a rule acts on a file's age: time to reach a time server, short enough
/// for a computer that is on for an evening a week.
const CLOCK_HOLD_MS: i64 = 3600 * 1000;

/// What this device remembers between runs (in its data folder).
#[derive(Default, Serialize, Deserialize)]
struct State {
    guard: Guard,
    /// Rule → the newest "Run now" request this device answered.
    handled: BTreeMap<String, i64>,
    /// Rule → when it last ran on its schedule here.
    scheduled: BTreeMap<String, i64>,
    /// Rule → the rule as last run here (switched on, made live or
    /// edited: it runs once at once).
    #[serde(default)]
    seen_rules: BTreeMap<String, String>,
    /// How this device's clock has run.
    #[serde(default)]
    clock: Clock,
    /// Rule → what it waits for before it runs again: a location of this
    /// device that was not there (an unplugged disk), or, empty, only a
    /// steady clock.
    #[serde(default)]
    waiting: BTreeMap<String, String>,
    /// The hash of this state as it was last written: a pass that changed
    /// nothing writes nothing.
    #[serde(skip)]
    written: String,
}

/// The state from the last start, and whether there is one that does not
/// read: then what the rules did before is unknown, which is not the same
/// as nothing. That one is kept beside it, and stays in place until the
/// next save, so a stop before that finds it again.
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

impl State {
    /// After the state was lost: every rule there is only learns what is
    /// there on its next live run ([`Guard::unsure`]), and does so at once,
    /// so that what comes later is taken. "Run now" requests from before
    /// are answered.
    fn unsure_of_every_rule(&mut self, rules: &LoroDoc) {
        for r in doc::rules(rules) {
            if let Some(q) = doc::request(rules, &r.id) {
                self.handled.insert(r.id.clone(), q.at);
            }
            self.seen_rules.insert(r.id.clone(), sig(&r));
            self.waiting.insert(r.id.clone(), String::new());
            self.guard.unsure.insert(r.id);
        }
    }
}

/// What a rule is, as a string (its switches and its content).
fn sig(r: &Rule) -> String {
    serde_json::to_string(r).unwrap_or_default()
}

/// The rules, the journal and the tags, open; this device's memory.
pub struct Engine {
    pub rules_id: String,
    pub journal_id: String,
    pub tags_id: String,
    pub rules: LoroDoc,
    pub journal: LoroDoc,
    pub tags: LoroDoc,
    state: tokio::sync::Mutex<State>,
    /// Location → its folder, seen to be the one with its files. A rule
    /// that moves those away leaves nothing to know it by until it is
    /// indexed again.
    seen_there: std::sync::Mutex<HashMap<String, u64>>,
}

/// What one run of one rule here came to.
#[derive(Debug, Default)]
pub struct Outcome {
    pub run: journal::Run,
    pub rows: Vec<Row>,
}

fn file_ms(t: std::io::Result<std::time::SystemTime>) -> Option<i64> {
    t.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
}

fn state_file(a: &Agent) -> PathBuf {
    a.dir.join("rules-state.json")
}

/// The location of device `me` a step writes into, if it does.
fn writes_into<'e>(effect: &'e Effect, me: &str) -> Option<&'e str> {
    match effect {
        Effect::Copy {
            to: Spot::Location {
                device, location, ..
            },
        }
        | Effect::Move {
            to: Spot::Location {
                device, location, ..
            },
        } if device == me => Some(location.as_str()),
        _ => None,
    }
}

/// One thing a rule may take in a location: a file, or a bundle whole.
struct Candidate {
    path: String,
    bundle: bool,
    size: u64,
    mtime: i64,
    sampled: String,
}

/// The bundles among a page of a location's entries: each one's size
/// (what is inside it, summed) and newest change, added to `bundles`. Every
/// page of the location goes through this before [`candidates`].
fn bundle_sizes(entries: &[IndexEntry], bundles: &mut HashMap<String, (u64, i64)>) {
    for e in entries {
        if let Some(b) = bundle_of(&e.path)
            && b != e.path
        {
            let s = bundles.entry(b.to_string()).or_default();
            s.0 += e.size;
            s.1 = s.1.max(e.mtime);
        }
    }
}

/// A page of a location's files and bundles (never what is inside a
/// bundle, never temporary or partial files, never plain folders), with
/// the location's `bundles` from [`bundle_sizes`].
fn candidates(entries: &[IndexEntry], bundles: &HashMap<String, (u64, i64)>) -> Vec<Candidate> {
    let skip = |e: &IndexEntry| e.path.split('/').any(|p| is_temporary(p) || p == TRASH_DIR);
    entries
        .iter()
        .filter(|e| !skip(e))
        .filter_map(|e| {
            let inside = bundle_of(&e.path).is_some_and(|b| b != e.path);
            if inside {
                return None;
            }
            if e.dir {
                if !is_bundle(e.name()) {
                    return None;
                }
                let (size, mtime) = bundles.get(&e.path).copied().unwrap_or((0, e.mtime));
                return Some(Candidate {
                    path: e.path.clone(),
                    bundle: true,
                    size,
                    mtime: mtime.max(e.mtime),
                    sampled: String::new(),
                });
            }
            Some(Candidate {
                path: e.path.clone(),
                bundle: false,
                size: e.size,
                mtime: e.mtime,
                sampled: e.sampled.clone(),
            })
        })
        .collect()
}

impl Engine {
    pub async fn open(a: &Agent) -> Engine {
        let space = a.cfg.lock().expect("cfg").space.clone();
        let rules_id = doc::rules_doc(&space);
        let journal_id = journal::journal_doc(&space);
        let tags_id = drive_spine::tags::tags_doc(&space);
        let rules = a.drive.open(&rules_id).await;
        let journal = a.drive.open(&journal_id).await;
        let tags = a.drive.open(&tags_id).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(4), async {
            a.drive.synced(&rules_id).await;
            a.drive.synced(&journal_id).await;
            a.drive.synced(&tags_id).await;
        })
        .await;
        let (mut state, lost) = load_state(&state_file(a));
        if lost {
            state.unsure_of_every_rule(&rules);
        }
        Engine {
            rules_id,
            journal_id,
            tags_id,
            rules,
            journal,
            tags,
            state: tokio::sync::Mutex::new(state),
            seen_there: Default::default(),
        }
    }

    async fn save_state(&self, a: &Agent) {
        let mut st = self.state.lock().await;
        let now = drive_files::now_ms();
        if st.clock.steady(now, CLOCK_HOLD_MS) {
            st.guard.prune(now);
        }
        let Ok(bytes) = serde_json::to_vec(&*st) else {
            return;
        };
        let hash = drive_files::hash::of_bytes(&bytes);
        if hash == st.written {
            return;
        }
        match crate::pending::write_durably(&state_file(a), &bytes) {
            Ok(()) => st.written = hash,
            Err(e) => tracing::warn!(error = %e, "the rules' state was not saved"),
        }
    }

    fn commit(&self, a: &Agent) {
        a.drive.commit(&self.journal_id);
        a.drive.commit(&self.tags_id);
        a.commit_space();
        a.commit_files();
    }

    pub(crate) fn me(&self, a: &Agent) -> DeviceInfo {
        let id = a.device_id();
        let d = space::devices(&a.space).into_iter().find(|d| d.id == id);
        DeviceInfo {
            name: d.as_ref().map_or_else(
                || a.cfg.lock().expect("cfg").device_name.clone(),
                |d| d.name.clone(),
            ),
            roles: d.map(|d| d.roles).unwrap_or_default(),
            id,
        }
    }

    /// The rules this device runs now: on, live or a dry run.
    pub fn mine(&self, a: &Agent) -> Vec<Rule> {
        let me = self.me(a);
        doc::rules(&self.rules)
            .into_iter()
            .filter(|r| r.enabled && eval::runs_on(r, &me))
            .collect()
    }

    /// The periodic part: "Run now" requests, schedules, copies waiting
    /// for this device, uploads to retry, undos asked for.
    pub async fn tick(&self, a: &Agent) {
        let now = drive_files::now_ms();
        let me = self.me(a);
        self.look_at_clock(now).await;
        for r in doc::rules(&self.rules) {
            if !eval::runs_on(&r, &me) {
                continue;
            }
            let req = doc::request(&self.rules, &r.id);
            let handled = self
                .state
                .lock()
                .await
                .handled
                .get(&r.id)
                .copied()
                .unwrap_or(0);
            if let Some(req) = req.filter(|q| clock::asked_since(q.at, handled, now)) {
                // Asked for: a dry run whatever the rule's switches say;
                // live only when asked live of a rule that is on and live.
                let live = req.live && r.enabled && r.mode == Mode::Live;
                {
                    let mut st = self.state.lock().await;
                    st.handled.insert(r.id.clone(), req.at);
                    // Asked to run now: every file again (copies are
                    // still never made twice, `Guard::copied`).
                    st.guard.forget_handled(&r.id);
                    if live {
                        st.guard.learned(&r.id);
                    }
                }
                self.run(a, &r, live, None).await;
                continue;
            }
            let sig = sig(&r);
            if r.enabled && self.state.lock().await.seen_rules.get(&r.id) != Some(&sig) {
                let live = r.mode == Mode::Live;
                {
                    let mut st = self.state.lock().await;
                    st.seen_rules.insert(r.id.clone(), sig);
                    // Edited (or switched on, made live): every file again.
                    st.guard.forget_handled(&r.id);
                    if live {
                        st.guard.learned(&r.id);
                    }
                }
                self.run(a, &r, live, None).await;
                continue;
            }
            if r.enabled && r.trigger.every_minutes > 0 {
                let last = self
                    .state
                    .lock()
                    .await
                    .scheduled
                    .get(&r.id)
                    .copied()
                    .unwrap_or(0);
                if clock::due(last, i64::from(r.trigger.every_minutes) * 60_000, now) {
                    self.state.lock().await.scheduled.insert(r.id.clone(), now);
                    self.run(a, &r, r.mode == Mode::Live, None).await;
                    continue;
                }
            }
            if r.enabled && self.wait_is_over(a, &r.id, now).await {
                self.run(a, &r, r.mode == Mode::Live, None).await;
            }
        }
        self.incoming(a).await;
        self.retry_uploads(a).await;
        self.undos(a).await;
        self.forget_gone_rules().await;
        self.save_state(a).await;
    }

    /// Look at this device's clock. Returns whether a file's age may be
    /// acted on: it has run steadily for [`CLOCK_HOLD_MS`].
    async fn look_at_clock(&self, now: i64) -> bool {
        let mut st = self.state.lock().await;
        if st.clock.look(now) {
            tracing::warn!(
                "this device's clock jumped by more than a day (or it was off that long): rules by date wait"
            );
        }
        st.clock.steady(now, CLOCK_HOLD_MS)
    }

    /// Whether a rule waited for something that is so now.
    async fn wait_is_over(&self, a: &Agent, rule: &str, now: i64) -> bool {
        let (steady, waits_for) = {
            let st = self.state.lock().await;
            (
                st.clock.steady(now, CLOCK_HOLD_MS),
                st.waiting.get(rule).cloned(),
            )
        };
        match waits_for {
            Some(location) if !location.is_empty() => self.root_of(a, &location).await.is_ok(),
            Some(_) => steady,
            None => false,
        }
    }

    /// What this device remembers of rules that are no longer there.
    async fn forget_gone_rules(&self) {
        let ids: Vec<String> = doc::rules(&self.rules).into_iter().map(|r| r.id).collect();
        let mut st = self.state.lock().await;
        st.guard.keep_rules(&ids);
        let live = |k: &String| ids.contains(k);
        st.handled.retain(|k, _| live(k));
        st.scheduled.retain(|k, _| live(k));
        st.seen_rules.retain(|k, _| live(k));
        st.waiting.retain(|k, _| live(k));
    }

    /// A location changed and was indexed again: the rules that run on
    /// change, over it.
    pub async fn after_index(&self, a: &Agent, locations: &[String]) {
        let projs = projects::projects(&a.space);
        for r in self.mine(a).into_iter().filter(|r| {
            r.trigger.on_change
                && locations
                    .iter()
                    .any(|l| eval::covers_location(r, l, &projs))
        }) {
            // Over all of this device's places, so its preview stays whole.
            self.run(a, &r, r.mode == Mode::Live, None).await;
        }
        self.save_state(a).await;
    }

    /// Run one rule over this device's locations (or one of them). Live
    /// only when `live`; otherwise a dry run whose plan goes to the journal
    /// for the app's preview.
    pub async fn run(&self, a: &Agent, rule: &Rule, live: bool, only: Option<&str>) -> Outcome {
        let now = drive_files::now_ms();
        let me = self.me(a);
        let mut o = Outcome {
            run: journal::Run {
                rule: rule.id.clone(),
                device: me.id.clone(),
                at: now,
                live,
                ..journal::Run::default()
            },
            rows: Vec::new(),
        };
        let steady = self.look_at_clock(now).await;
        // Its memory was lost: this run learns what is there, and does nothing.
        let learning = {
            let mut st = self.state.lock().await;
            if steady && only.is_none() {
                st.waiting.remove(&rule.id);
            }
            live && st.guard.unsure.contains(&rule.id)
        };
        let matcher = match Matcher::new(rule) {
            Ok(m) => m,
            Err(e) => return self.not_run(a, o, e.to_string()),
        };
        if live && !steady && eval::tests_dates(rule) {
            self.wait_for(&rule.id, "").await;
            return self.not_run(a, o, clock::UNSTEADY.into());
        }
        let moves_allowed = a.cfg.lock().expect("cfg").allow_rule_moves;
        let kinds = Kinds::load(&a.spine);
        let lib = Library::load(&self.tags);
        let devices: Vec<DeviceInfo> = space::devices(&a.space)
            .into_iter()
            .map(|d| DeviceInfo {
                id: d.id,
                name: d.name,
                roles: d.roles,
            })
            .collect();
        let all_locations = space::locations(&a.space);
        let locations: Vec<LocInfo> = all_locations
            .iter()
            .map(|l| LocInfo {
                id: l.id.clone(),
                name: l.name.clone(),
                device: l.device.clone(),
                in_storage: !l.storage.is_empty(),
            })
            .collect();
        let projs = projects::projects(&a.space);
        // Copies, by content, from every location's index: looked up a
        // page of candidates at a time, never gathered for every file.
        a.sync_indexes().await;
        let device_of: HashMap<&str, &str> = all_locations
            .iter()
            .map(|l| (l.id.as_str(), l.device.as_str()))
            .collect();
        let world = World {
            now,
            kinds: &kinds,
            tags: &lib,
            devices: &devices,
            locations: &locations,
            projects: &projs,
            runner: Runner::Device {
                id: me.id.clone(),
                moves_allowed,
            },
        };
        let run_id = format!("{}-{now:x}", me.id);
        // The files this pass matched, and the locations it looked at all
        // of: what the rule handled elsewhere in them is forgotten after.
        let mut seen: std::collections::HashSet<String> = Default::default();
        let mut looked: Vec<String> = Vec::new();
        // Whether the locations it writes into are there, as far as asked.
        let mut there = HashMap::new();
        for loc in a.my_locations() {
            if !loc.storage.is_empty()
                || only.is_some_and(|l| l != loc.id)
                || !eval::covers_location(rule, &loc.id, &projs)
            {
                continue;
            }
            if a.index_db.meta(&loc.id).await.ok().flatten().is_none() {
                continue;
            }
            looked.push(loc.id.clone());
            let root = PathBuf::from(&loc.path);
            let mut bundles = HashMap::new();
            let mut pages = a.index_pages(&loc.id, "");
            while let Some(page) = pages.next().await {
                bundle_sizes(&page, &mut bundles);
            }
            let mut pages = a.index_pages(&loc.id, "");
            while let Some(page) = pages.next().await {
                let cands = candidates(&page, &bundles);
                let hashes: Vec<String> = cands
                    .iter()
                    .filter(|c| !c.sampled.is_empty())
                    .map(|c| c.sampled.clone())
                    .collect();
                let held = a.index_db.locations_of(&hashes).await.unwrap_or_default();
                for c in cands {
                    let abs = root.join(&c.path);
                    let item = Item::Location {
                        device: me.id.clone(),
                        location: loc.id.clone(),
                        path: c.path.clone(),
                    };
                    let fp = guard::fingerprint(&c.sampled, c.size, c.mtime);
                    let meta = match std::fs::symlink_metadata(&abs) {
                        Ok(m) if !m.file_type().is_symlink() => m,
                        Ok(_) => continue,
                        Err(_) => {
                            // Not there while the index still has it: its
                            // disk is away, perhaps. What the rule did with
                            // it is remembered until the index lets it go.
                            if learning {
                                let mut st = self.state.lock().await;
                                st.guard.did(&rule.id, &item.key(), &fp);
                            }
                            seen.insert(item.key());
                            continue;
                        }
                    };
                    let (n, holders) = held
                        .get(&c.sampled)
                        .map(|locs| {
                            let mut devs: Vec<String> = locs
                                .iter()
                                .filter_map(|l| device_of.get(l.as_str()).map(|d| d.to_string()))
                                .collect();
                            devs.sort();
                            devs.dedup();
                            (locs.len() as u32, devs)
                        })
                        .unwrap_or((1, vec![me.id.clone()]));
                    let facts = Facts {
                        item: Some(item.clone()),
                        bundle: c.bundle,
                        size: c.size,
                        modified: c.mtime,
                        created: file_ms(meta.created()),
                        added: None,
                        content: c.sampled.clone(),
                        copies: n,
                        holders,
                    };
                    if !matcher.matches(&facts, &world) {
                        continue;
                    }
                    seen.insert(item.key());
                    if now - c.mtime < SETTLE_MS {
                        // Still being written, perhaps: the next pass sees it.
                        o.run.skipped += 1;
                        continue;
                    }
                    if let Some(why) = self.state.lock().await.guard.holds_off(
                        &rule.id,
                        &item.key(),
                        &c.sampled,
                        now,
                    ) {
                        tracing::debug!(rule.name = %rule.name, rules.held = %why, "a rule left a file alone");
                        o.run.skipped += 1;
                        continue;
                    }
                    if self
                        .state
                        .lock()
                        .await
                        .guard
                        .handled(&rule.id, &item.key(), &fp)
                    {
                        // Done before, unchanged since: nothing to do.
                        continue;
                    }
                    let mut plan = matcher.plan(&facts, &world);
                    o.run.matched += 1;
                    let away = if live && !learning {
                        self.hold_back(a, &mut plan, &mut there).await
                    } else {
                        None
                    };
                    o.rows.push(Row::of(&plan));
                    if let Some(location) = away {
                        // Not handled: the whole file waits for that disk.
                        o.run.skipped += 1;
                        self.wait_for(&rule.id, &location).await;
                        continue;
                    }
                    if !live || !plan.does_something() {
                        continue;
                    }
                    if learning {
                        o.run.skipped += 1;
                        let mut st = self.state.lock().await;
                        st.guard.did(&rule.id, &item.key(), &fp);
                        continue;
                    }
                    // Unchanged since it was indexed, or not now.
                    let changed = if c.bundle {
                        rules_fs::last_written(&abs)
                            .and_then(|t| file_ms(Ok(t)))
                            .is_some_and(|m| now - m < SETTLE_MS)
                    } else {
                        meta.len() != c.size
                            || file_ms(meta.modified()).is_some_and(|m| (m - c.mtime).abs() > 2_000)
                    };
                    if changed {
                        o.run.skipped += 1;
                        continue;
                    }
                    let failed = o.run.failed;
                    self.carry_out(a, rule, &run_id, &facts, &plan, &root, &mut o.run)
                        .await;
                    if o.run.failed > failed {
                        // Because a disk went away meanwhile: once it is back.
                        there.clear();
                        if let Some(location) = self.hold_back(a, &mut plan, &mut there).await {
                            self.wait_for(&rule.id, &location).await;
                            continue;
                        }
                    }
                    self.state
                        .lock()
                        .await
                        .guard
                        .did(&rule.id, &item.key(), &fp);
                }
            }
        }
        {
            let mut st = self.state.lock().await;
            st.guard.keep_handled(&rule.id, |k| {
                seen.contains(k) || !looked.iter().any(|l| k.starts_with(&format!("loc:{l}:")))
            });
            if learning && only.is_none() {
                st.guard.learned(&rule.id);
                o.run.error = guard::LOST.into();
            }
        }
        let _ = journal::put_preview(
            &self.journal,
            &Preview {
                rule: rule.id.clone(),
                device: me.id.clone(),
                at: now,
                matched: o.run.matched,
                rows: o.rows.clone(),
            },
        );
        let _ = journal::put_run(&self.journal, &o.run);
        self.commit(a);
        tracing::info!(
            rule.name = %rule.name,
            rules.live = live,
            rules.matched = o.run.matched,
            rules.done = o.run.done,
            rules.failed = o.run.failed,
            rules.waiting = o.run.waiting,
            rules.skipped = o.run.skipped,
            "a rule ran"
        );
        o
    }

    /// A rule that did not run: why, for the app.
    fn not_run(&self, a: &Agent, mut o: Outcome, why: String) -> Outcome {
        o.run.error = why;
        let _ = journal::put_run(&self.journal, &o.run);
        self.commit(a);
        o
    }

    /// Run a rule again once `location` is there (`""`: the clock steady).
    async fn wait_for(&self, rule: &str, location: &str) {
        let mut st = self.state.lock().await;
        st.waiting.insert(rule.to_string(), location.to_string());
    }

    /// Hold back the steps of a plan that write into a location of this
    /// device that is not there now, and say which: the file is left whole,
    /// as its later steps count on the earlier ones (a move after a copy to
    /// a backup disk). `there`: what was found out before in this run, a
    /// location → why it is not there, if it is not.
    async fn hold_back(
        &self,
        a: &Agent,
        plan: &mut Plan,
        there: &mut HashMap<String, Option<String>>,
    ) -> Option<String> {
        let me = a.device_id();
        let mut away = None;
        for step in &mut plan.steps {
            if step.blocked.is_some() || step.noop {
                continue;
            }
            let Some(location) = writes_into(&step.effect, &me).map(str::to_string) else {
                continue;
            };
            let why = match there.get(&location) {
                Some(why) => why.clone(),
                None => {
                    let why = self.root_of(a, &location).await.err();
                    there.insert(location.clone(), why.clone());
                    why
                }
            };
            if why.is_some() {
                step.blocked = why;
                away.get_or_insert(location);
            }
        }
        away
    }

    /// Whether a copy to a folder of this device is there already, by what
    /// it holds and under a name it would have got.
    async fn is_there(&self, a: &Agent, src: &Path, to: &Spot) -> bool {
        let Spot::Location {
            location,
            folder,
            name,
            ..
        } = to
        else {
            return false;
        };
        let Ok(root) = self.root_of(a, location).await else {
            return false;
        };
        rules_fs::copy_there(src, &root.join(folder), name).is_some()
    }

    /// Do a plan's steps to one file, journalling each.
    #[allow(clippy::too_many_arguments)]
    async fn carry_out(
        &self,
        a: &Agent,
        rule: &Rule,
        run_id: &str,
        facts: &Facts,
        plan: &Plan,
        root: &Path,
        run: &mut journal::Run,
    ) {
        let me = a.device_id();
        let by = format!("rule {} on {}", rule.name, self.me(a).name);
        let mut cur = facts.item().clone();
        let mut cur_root = root.to_path_buf();
        let fp = guard::fingerprint(&facts.content, facts.size, facts.modified);
        // The last move of this file in this plan (its journal entry and
        // undo): a move after it moves its copy again, keeping one original.
        let mut moved: Option<(String, Undo)> = None;
        for step in &plan.steps {
            if step.blocked.is_some() {
                run.skipped += 1;
                continue;
            }
            if step.noop {
                continue;
            }
            if let Effect::Copy { to } = &step.effect {
                let copied = {
                    let st = self.state.lock().await;
                    st.guard.has_copied(&rule.id, &to.key(), &fp)
                };
                if copied {
                    // Handled again (edited, Run now): copied there already.
                    continue;
                }
                if self.is_there(a, &cur_root.join(cur.path()), to).await {
                    // Not by what is remembered, but it is: no second one,
                    // and nothing to undo.
                    let mut st = self.state.lock().await;
                    st.guard.did_copy(&rule.id, &to.key(), &fp);
                    continue;
                }
            }
            let now = drive_files::now_ms();
            let mut e = Entry {
                run: run_id.to_string(),
                device: me.clone(),
                rule: rule.id.clone(),
                rule_name: rule.name.clone(),
                at: now,
                action: step.effect.kind().to_string(),
                says: step.says.clone(),
                before: Some(cur.clone()),
                content: facts.content.clone(),
                ..Entry::default()
            };
            let prev = moved.as_ref().map(|(_, u)| u);
            let r = self
                .step(a, &by, facts, &cur, &cur_root, &step.effect, prev, &mut e)
                .await;
            match r {
                Ok(after) => {
                    if e.status.is_none() {
                        e.status = Some(Status::Done);
                    }
                    let mut st = self.state.lock().await;
                    st.guard.touch(&rule.id, &cur.key(), now);
                    if let Effect::Copy { to } = &step.effect {
                        st.guard.did_copy(&rule.id, &to.key(), &fp);
                    }
                    if let Some(after) = &after {
                        st.guard.made(&rule.id, &after.key(), &facts.content, now);
                    }
                    drop(st);
                    if matches!(step.effect, Effect::Move { .. })
                        && let Some(Item::Location { location, .. }) = &after
                    {
                        if let Some(l) = a.my_locations().into_iter().find(|l| l.id == *location) {
                            cur_root = PathBuf::from(l.path);
                        }
                        cur = after.clone().expect("checked");
                    }
                    e.after = after;
                }
                Err(err) => {
                    e.status = Some(Status::Failed);
                    e.error = err;
                }
            }
            match e.status {
                Some(Status::Waiting) => run.waiting += 1,
                Some(Status::Failed) => {
                    tracing::warn!(rule.name = %rule.name, rules.action = %e.action, error = %e.error, "a rule's action failed");
                    run.failed += 1
                }
                _ => run.done += 1,
            }
            let id = journal::record(&self.journal, &e).unwrap_or_default();
            if matches!(step.effect, Effect::Move { .. }) && e.status == Some(Status::Done) {
                if let (Some((prev_id, prev_undo)), Undo::DeviceMove { from, .. }) =
                    (&moved, &e.undo)
                    && let Undo::DeviceMove { from: first, .. } = prev_undo
                    && from == first
                {
                    // Collapsed into one move: either entry undoes it whole.
                    if let Some(mut p) = journal::entry(&self.journal, prev_id) {
                        p.undo = e.undo.clone();
                        p.error = "moved on by the next step; undoing either undoes both".into();
                        let _ = journal::record(&self.journal, &p);
                    }
                }
                moved = matches!(e.undo, Undo::DeviceMove { .. }).then(|| (id, e.undo.clone()));
            }
            if e.status == Some(Status::Failed) {
                // Later steps assumed this one: stop here for this file.
                break;
            }
        }
    }

    /// One step. Returns where the file (or its copy) is after.
    #[allow(clippy::too_many_arguments)]
    async fn step(
        &self,
        a: &Agent,
        by: &str,
        facts: &Facts,
        cur: &Item,
        root: &Path,
        effect: &Effect,
        prev: Option<&Undo>,
        e: &mut Entry,
    ) -> Result<Option<Item>, String> {
        let now = drive_files::now_ms();
        let Item::Location { location, path, .. } = cur else {
            return Err("not a file of this device".into());
        };
        let src = root.join(path);
        match effect {
            Effect::Tag { .. } | Effect::Field { .. } => {
                let target = Target::Content(facts.content.clone());
                e.undo = drive_rules::tree::apply_tags(&self.tags, &target, effect, by, now)?;
                Ok(None)
            }
            Effect::Project { project } => {
                let label = cur.name().to_string();
                let part = projects::add_part(&a.space, project, &label, location, path)
                    .map_err(|e| e.to_string())?;
                e.undo = Undo::Part {
                    project: project.clone(),
                    part,
                };
                Ok(None)
            }
            Effect::Sidecars { kinds } => {
                a.answer_sidecars(location, path, kinds, crate::sidecars::Remake::All)
                    .await?;
                Ok(None)
            }
            Effect::Available => {
                let key = journal::wish_available(&self.journal, cur, &e.rule, now)
                    .map_err(|e| e.to_string())?;
                e.undo = Undo::Available { key };
                Ok(None)
            }
            Effect::Trash => Err(eval::NO_TRASH.into()),
            Effect::Nothing => Err("nothing to do".into()),
            Effect::Copy { to } => self.copy(a, &src, to, e).await.map(Some),
            Effect::Move { to } => {
                let Spot::Location {
                    device,
                    location: to_loc,
                    folder,
                    name,
                } = to
                else {
                    return Err("a move between a computer and the Drive is not built yet".into());
                };
                if *device != a.device_id() {
                    return Err("a move to another computer is not built yet".into());
                }
                // Checked again here, whatever the plan said.
                if !a.cfg.lock().expect("cfg").allow_rule_moves {
                    return Err(eval::MOVES_OFF.into());
                }
                let to_root = self.root_of(a, to_loc).await?;
                if let Some(Undo::DeviceMove {
                    location: first_loc,
                    from: first,
                    trashed: first_trashed,
                    full,
                    to_location,
                    to: made,
                }) = prev
                    && to_location == location
                    && made == path
                {
                    // This file is the copy the last move made: moved on,
                    // one original stays in .drive-trash.
                    let first_root = self.root_of(a, first_loc).await?;
                    let (copy, kept) = rules_fs::move_again(
                        root,
                        path,
                        &to_root,
                        folder,
                        name,
                        (&first_root, first_trashed, full),
                    )?;
                    let to_rel = rel(&to_root, &copy);
                    e.undo = match kept {
                        None => Undo::DeviceMove {
                            location: first_loc.clone(),
                            from: first.clone(),
                            trashed: first_trashed.clone(),
                            to_location: to_loc.clone(),
                            to: to_rel.clone(),
                            full: full.clone(),
                        },
                        Some(trashed) => Undo::DeviceMove {
                            location: location.clone(),
                            from: path.clone(),
                            trashed,
                            to_location: to_loc.clone(),
                            to: to_rel.clone(),
                            full: full.clone(),
                        },
                    };
                    return Ok(Some(Item::Location {
                        device: device.clone(),
                        location: to_loc.clone(),
                        path: to_rel,
                    }));
                }
                // Copied and checked, and only then the original into
                // .drive-trash (never unlinked).
                let moved = rules_fs::move_verified(root, path, &to_root.join(folder), name)?;
                let to_rel = rel(&to_root, &moved.copy);
                e.undo = match moved.trashed {
                    Ok(trashed) => Undo::DeviceMove {
                        location: location.clone(),
                        from: path.clone(),
                        trashed,
                        to_location: to_loc.clone(),
                        to: to_rel.clone(),
                        full: moved.full,
                    },
                    Err(why) => {
                        e.error = format!("copied; the original stays where it was ({why})");
                        Undo::DeviceCopy {
                            location: to_loc.clone(),
                            path: to_rel.clone(),
                            full: moved.full,
                        }
                    }
                };
                Ok(Some(Item::Location {
                    device: device.clone(),
                    location: to_loc.clone(),
                    path: to_rel,
                }))
            }
        }
    }

    /// The folder of a location of this device, which is there now: nothing
    /// is written into the mount point of an unplugged disk, or looked for
    /// in it.
    async fn root_of(&self, a: &Agent, location: &str) -> Result<PathBuf, String> {
        let loc = a
            .my_locations()
            .into_iter()
            .find(|l| l.id == location && l.storage.is_empty())
            .ok_or_else(|| format!("{location} is not a folder of this device"))?;
        let root = PathBuf::from(&loc.path);
        let folder = folder_id(&root);
        let seen = || self.seen_there.lock().expect("seen there");
        if folder.is_none() || seen().get(location).copied() != folder {
            a.still_there(&loc).await?;
            if let Some(id) = folder {
                seen().insert(location.to_string(), id);
            }
        }
        Ok(root)
    }

    async fn copy(&self, a: &Agent, src: &Path, to: &Spot, e: &mut Entry) -> Result<Item, String> {
        match to {
            Spot::Location {
                device,
                location,
                folder,
                name,
            } if *device == a.device_id() => {
                let root = self.root_of(a, location).await?;
                let (copy, full) = rules_fs::copy_verified(src, &root.join(folder), name)?;
                let path = rel(&root, &copy);
                e.undo = Undo::DeviceCopy {
                    location: location.clone(),
                    path: path.clone(),
                    full,
                };
                Ok(Item::Location {
                    device: device.clone(),
                    location: location.clone(),
                    path,
                })
            }
            Spot::Location {
                device, location, ..
            } => {
                // Through the node: its bytes go up now, the other device
                // fetches them (now if it is on, else when it comes on).
                if src.is_dir() {
                    return Err("copying a bundle to another computer is not built yet".into());
                }
                e.for_device = device.clone();
                e.status = Some(Status::Waiting);
                e.after = Some(Item::Location {
                    device: device.clone(),
                    location: location.clone(),
                    path: to.path(),
                });
                match self.upload(a, src).await {
                    Ok(h) => e.blob = h,
                    Err(err) => e.error = format!("{err}; tried again until it goes"),
                }
                Ok(Item::Location {
                    device: device.clone(),
                    location: location.clone(),
                    path: to.path(),
                })
            }
            Spot::Drive { folder, name } => {
                if src.is_dir() {
                    return Err("copying a bundle into the Drive is not built yet".into());
                }
                let parent = drive_rules::tree::ensure_folder(&a.files, folder)?;
                let free = drive_rules::names::free_name(name, |n| {
                    ftree::lookup(&a.files, parent, n).is_some()
                });
                let entry = a.put(src, parent, &free).await?;
                let id = ftree::id_string(entry.id);
                e.undo = Undo::TreeCopy { id: id.clone() };
                Ok(Item::Drive {
                    id,
                    path: ftree::path_of(&a.files, entry.id),
                })
            }
        }
    }

    /// A file's bytes onto the node, checked by their hash there.
    async fn upload(&self, a: &Agent, src: &Path) -> Result<String, String> {
        a.may_send()?;
        let bytes = tokio::fs::read(src).await.map_err(|e| e.to_string())?;
        let h = drive_files::hash::of_bytes(&bytes);
        let url = format!("{}/blobs/{h}", a.cfg.lock().expect("cfg").node_http());
        match a.http().put(&url).body(bytes).send().await {
            Ok(r) if r.status().is_success() => {
                let _ = space::set_held(&a.space, "node", &h, Some("stored"));
                Ok(h)
            }
            Ok(r) => Err(format!("the node refused the copy ({})", r.status())),
            Err(e) => Err(format!("the node is out of reach ({e})")),
        }
    }

    /// Copies other devices' rules sent this device: fetched from the
    /// node, written under a free name, checked.
    pub async fn incoming(&self, a: &Agent) {
        let me = a.device_id();
        let mut changed = false;
        for mut e in journal::entries(&self.journal) {
            if e.status != Some(Status::Waiting) || e.for_device != me || e.blob.is_empty() {
                continue;
            }
            let Some(Item::Location { location, path, .. }) = e.after.clone() else {
                continue;
            };
            let result = async {
                let root = self.root_of(a, &location).await?;
                let bytes = a.fetch_bytes(&e.blob).await?;
                rules_fs::under(&root, &path)?;
                let (folder, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
                let dir = rules_fs::under(&root, folder)?;
                let fin = rules_fs::write_verified(&bytes, &e.blob, &dir, name)?;
                Ok::<String, String>(rel(&root, &fin))
            }
            .await;
            e.tries += 1;
            match result {
                // As the last time: said once, not at every pass for as
                // long as a disk is unplugged.
                Err(err) if err == e.error => continue,
                Ok(p) => {
                    e.status = Some(Status::Done);
                    e.error.clear();
                    e.undo = Undo::DeviceCopy {
                        location: location.clone(),
                        path: p.clone(),
                        full: e.blob.clone(),
                    };
                    let key = Item::Location {
                        device: me.clone(),
                        location: location.clone(),
                        path: p.clone(),
                    };
                    self.state.lock().await.guard.made(
                        &e.rule,
                        &key.key(),
                        &e.content,
                        drive_files::now_ms(),
                    );
                    e.after = Some(key);
                    tracing::info!(rule.name = %e.rule_name, "a copy from another device arrived");
                }
                Err(err) => e.error = err,
            }
            let _ = journal::record(&self.journal, &e);
            changed = true;
        }
        if changed {
            self.commit(a);
        }
    }

    /// Copies for other devices whose bytes could not reach the node.
    async fn retry_uploads(&self, a: &Agent) {
        let me = a.device_id();
        let mut changed = false;
        for mut e in journal::entries(&self.journal) {
            if e.status != Some(Status::Waiting) || e.device != me || !e.blob.is_empty() {
                continue;
            }
            let Some(Item::Location { location, path, .. }) = &e.before else {
                continue;
            };
            let Ok(root) = self.root_of(a, location).await else {
                continue;
            };
            e.tries += 1;
            let uploaded = match rules_fs::under(&root, path) {
                Ok(src) => self.upload(a, &src).await,
                Err(err) => Err(err),
            };
            match uploaded {
                Ok(h) => {
                    e.blob = h;
                    e.error.clear();
                }
                Err(err) => e.error = format!("{err}; tried again until it goes"),
            }
            let _ = journal::record(&self.journal, &e);
            changed = true;
        }
        if changed {
            self.commit(a);
        }
    }

    /// The device that undoes an entry: the one whose disk holds what it
    /// changed, else the one that did it.
    fn owner(&self, a: &Agent, e: &Entry) -> String {
        let loc_dev = |id: &str| {
            space::locations(&a.space)
                .into_iter()
                .find(|l| l.id == id)
                .map(|l| l.device)
        };
        match &e.undo {
            Undo::DeviceCopy { location, .. } | Undo::DeviceMove { location, .. } => {
                loc_dev(location).unwrap_or_else(|| e.device.clone())
            }
            _ if e.status == Some(Status::Waiting) && !e.for_device.is_empty() => {
                e.for_device.clone()
            }
            _ => e.device.clone(),
        }
    }

    async fn undos(&self, a: &Agent) {
        let me = a.device_id();
        let mut changed = false;
        for e in journal::entries(&self.journal) {
            if e.undo_requested == 0
                || !matches!(
                    e.status,
                    Some(Status::Done) | Some(Status::Waiting) | Some(Status::UndoRefused)
                )
                || self.owner(a, &e) != me
            {
                continue;
            }
            let _ = self.undo_here(a, e).await;
            changed = true;
        }
        if changed {
            self.commit(a);
        }
    }

    /// Undo one entry on this device. Refused (and said why) when what it
    /// made has changed since, or when the rule is live and would do it
    /// again at once.
    pub async fn undo_here(&self, a: &Agent, mut e: Entry) -> Result<(), String> {
        let by = format!("undo on {}", self.me(a).name);
        let now = drive_files::now_ms();
        let result: Result<(), String> = async {
            if e.status == Some(Status::Waiting) {
                // A copy that has not arrived: it simply will not.
                e.for_device.clear();
                return Ok(());
            }
            match &e.undo {
                Undo::None => Err("this action cannot be undone (it only made derived data)".into()),
                Undo::Tag { .. } | Undo::Field { .. } => {
                    drive_rules::tree::undo_tags(&self.tags, &e.undo, &by, now)
                }
                Undo::Part { project, part } => {
                    projects::remove_part(&a.space, project, part).map_err(|e| e.to_string())
                }
                Undo::Available { key } => {
                    journal::unwish_available(&self.journal, key).map_err(|e| e.to_string())
                }
                Undo::TreeMove { .. } | Undo::TreeCopy { .. } | Undo::TreeTrash { .. } => {
                    drive_rules::tree::undo_files(&a.files, &e.undo)
                }
                Undo::DeviceCopy { location, path, full } => {
                    let root = self.root_of(a, location).await?;
                    let now_hash = rules_fs::full_hash(&rules_fs::under(&root, path)?)
                        .map_err(|_| format!("the copy {path} is no longer there"))?;
                    if now_hash != *full {
                        return Err(format!("the copy {path} changed since; it stays"));
                    }
                    rules_fs::to_trash(&root, path).map(|_| ())
                }
                Undo::DeviceMove {
                    location,
                    from,
                    trashed,
                    to_location,
                    to,
                    full,
                } => {
                    if let Some(r) = doc::rule(&self.rules, &e.rule)
                        && r.enabled
                        && r.mode == Mode::Live
                    {
                        return Err(format!(
                            "{} is live and would move it again at once: switch it off or to a dry run first",
                            r.name
                        ));
                    }
                    let root = self.root_of(a, location).await?;
                    let to_root = self.root_of(a, to_location).await?;
                    let now_hash = rules_fs::full_hash(&rules_fs::under(&to_root, to)?)
                        .map_err(|_| format!("the moved file {to} is no longer there"))?;
                    if now_hash != *full {
                        return Err(format!("{to} changed since it was moved; it stays"));
                    }
                    rules_fs::restore(&root, trashed, from)?;
                    rules_fs::to_trash(&to_root, to).map(|_| ())
                }
            }
        }
        .await;
        match &result {
            Ok(()) => {
                e.status = Some(Status::Undone);
                e.error.clear();
            }
            Err(err) => {
                e.status = Some(Status::UndoRefused);
                e.error = err.clone();
                tracing::warn!(rule.name = %e.rule_name, rules.action = %e.action, error = %err, "an undo was refused");
            }
        }
        e.undo_requested = 0;
        let _ = journal::record(&self.journal, &e);
        let mut st = self.state.lock().await;
        if let Some(item) = &e.before {
            st.guard.touch(&e.rule, &item.key(), now);
        }
        if result.is_ok() && e.action == "copy" {
            // Taken back: the rule may copy it there again.
            st.guard.forget_copies(&e.rule, &e.content);
        }
        drop(st);
        result
    }
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

// ── one runner per device ───────────────────────────────────────────────

/// `serve` claims the rules of this device: the command line then asks
/// it rather than running them a second time beside it.
pub fn claim(dir: &Path) {
    let _ = std::fs::write(dir.join("rules.pid"), std::process::id().to_string());
}

/// Whether a running `serve` (not this process) has claimed them.
pub(crate) fn served(dir: &Path) -> bool {
    let Some(pid) = std::fs::read_to_string(dir.join("rules.pid"))
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
    else {
        return false;
    };
    // SAFETY: kill with signal 0 only checks that the process exists.
    pid != std::process::id() as i32 && unsafe { libc::kill(pid, 0) } == 0
}

// ── the command line ────────────────────────────────────────────────────

/// A rule written by hand may name locations, devices, projects and tags
/// by name: they become ids.
pub(crate) fn resolve_names(a: &Agent, e: &Engine, r: &mut Rule) -> Result<(), String> {
    use drive_rules::{Action, Dest, Devices, Place, Test};
    let locs = space::locations(&a.space);
    let devs = space::devices(&a.space);
    let projs = projects::projects(&a.space);
    let lib = Library::load(&e.tags);
    let loc = |x: &mut String| -> Result<(), String> {
        if !locs.iter().any(|l| l.id == *x) {
            *x = locs
                .iter()
                .find(|l| l.name.eq_ignore_ascii_case(x))
                .map(|l| l.id.clone())
                .ok_or(format!("no location {x}"))?;
        }
        Ok(())
    };
    let dev = |x: &mut String| -> Result<(), String> {
        if !devs.iter().any(|d| d.id == *x) {
            *x = devs
                .iter()
                .find(|d| d.name.eq_ignore_ascii_case(x))
                .map(|d| d.id.clone())
                .ok_or(format!("no device {x}"))?;
        }
        Ok(())
    };
    let proj = |x: &mut String| -> Result<(), String> {
        if !x.is_empty() && !projs.iter().any(|p| p.id == *x) {
            *x = projs
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(x))
                .map(|p| p.id.clone())
                .ok_or(format!("no project {x}"))?;
        }
        Ok(())
    };
    let tag = |x: &mut String| -> Result<(), String> {
        if lib.get(x).is_none() {
            *x = match lib.resolve(x).as_slice() {
                [one] => one.clone(),
                [] => return Err(format!("no tag {x}")),
                _ => return Err(format!("{x} names several tags; give its id")),
            };
        }
        Ok(())
    };
    if let Devices::Named(v) = &mut r.scope.devices {
        for d in v {
            dev(d)?;
        }
    }
    for p in &mut r.scope.places {
        match p {
            Place::Location { location, .. } => loc(location)?,
            Place::Project { project } => proj(project)?,
            Place::Tag { tag: t } => tag(t)?,
            Place::Drive { .. } => {}
        }
    }
    for g in &mut r.when.groups {
        for c in &mut g.conditions {
            match &mut c.test {
                Test::Tag { tag: t } => tag(t)?,
                Test::Project { project } => proj(project)?,
                Test::HeldBy { device } => dev(device)?,
                _ => {}
            }
        }
    }
    for act in &mut r.actions {
        match act {
            Action::AddTags { tags } | Action::RemoveTags { tags } => {
                for t in tags {
                    tag(t)?;
                }
            }
            Action::AddToProject { project } => proj(project)?,
            Action::Copy {
                to: Dest::Location { location, .. },
                ..
            }
            | Action::Move {
                to: Dest::Location { location, .. },
                ..
            } => loc(location)?,
            _ => {}
        }
    }
    Ok(())
}

fn ago(ms: i64) -> String {
    if ms == 0 {
        return "never".into();
    }
    let s = ((drive_files::now_ms() - ms) / 1000).max(0);
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86400 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86400),
    }
}

fn find(e: &Engine, name: &str) -> Result<Rule, String> {
    doc::find(&e.rules, name).ok_or_else(|| format!("no rule {name}"))
}

fn print_row(r: &Row) {
    out(format!("  {}", r.item.path()));
    for s in &r.steps {
        let note = match (&s.blocked, s.noop) {
            (Some(b), _) => format!("  [held back: {b}]"),
            (None, true) => "  [already so]".into(),
            _ => String::new(),
        };
        out(format!("    → {}{note}", s.says));
    }
}

pub async fn command(dir: &Path, args: &[String]) -> Result<(), String> {
    let sub = args.get(1).map(String::as_str).unwrap_or("ls");
    let rest: Vec<String> = args.iter().skip(2).cloned().collect();
    let a = start(dir).await?;
    let e = Engine::open(&a).await;
    let who = {
        let c = a.cfg.lock().expect("cfg");
        c.signed_in_as
            .clone()
            .unwrap_or_else(|| c.device_name.clone())
    };
    let devices: HashMap<String, String> = space::devices(&a.space)
        .into_iter()
        .map(|d| (d.id, d.name))
        .chain([("node".to_string(), "the node".to_string())])
        .collect();
    let dev = |id: &str| devices.get(id).cloned().unwrap_or_else(|| id.to_string());
    match sub {
        "ls" => {
            let rules = doc::rules(&e.rules);
            if rules.is_empty() {
                out("no rules yet (drive rules add FILE.json, or the Drive app's Rules)");
            }
            for r in rules {
                out(format!(
                    "{}  {}  {}  {} action(s)  {}",
                    r.name,
                    if r.enabled { "on" } else { "off" },
                    r.mode.label(),
                    r.actions.len(),
                    r.id
                ));
                for run in journal::runs(&e.journal, &r.id) {
                    out(format!(
                        "    {}: {} {}, {} matched, {} done, {} waiting, {} failed, {} held back{}",
                        dev(&run.device),
                        if run.live { "ran" } else { "dry run" },
                        ago(run.at),
                        run.matched,
                        run.done,
                        run.waiting,
                        run.failed,
                        run.skipped,
                        if run.error.is_empty() { String::new() } else { format!(" ({})", run.error) }
                    ));
                }
            }
        }
        "show" => {
            let r = find(&e, rest.first().ok_or("rules show NAME")?)?;
            out(serde_json::to_string_pretty(&r).map_err(|e| e.to_string())?);
            if eval::feeds_itself(&r) {
                out("note: it copies or moves into a place it looks at; a rule never takes what it made");
            }
            for p in journal::previews(&e.journal, &r.id) {
                out(format!("{} ({}): {} file(s) match", dev(&p.device), ago(p.at), p.matched));
                for row in &p.rows {
                    print_row(row);
                }
            }
        }
        "run" => {
            let r = find(&e, rest.first().ok_or("rules run NAME [--live]")?)?;
            let live = rest.iter().any(|x| x == "--live");
            if live && !(r.enabled && r.mode == Mode::Live) {
                return Err(format!(
                    "{} is {}: a person switches it on and live first (rules on {0}; rules live {0}), after looking at its dry run",
                    r.name,
                    if r.enabled { "a dry run" } else { "off" }
                ));
            }
            // Every device in scope and the node too.
            doc::request_run(&e.rules, &r.id, live, &who, drive_files::now_ms()).map_err(|e| e.to_string())?;
            a.drive.commit(&e.rules_id);
            let me = e.me(&a);
            if eval::runs_on(&r, &me) && served(&a.dir) {
                // This device's `serve` runs it (one runner per device).
                let asked = drive_files::now_ms();
                let mut answered = None;
                for _ in 0..90 {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    if let Some(run) = journal::runs(&e.journal, &r.id)
                        .into_iter()
                        .find(|x| x.device == me.id && x.at >= asked - 1_000)
                    {
                        answered = Some(run);
                        break;
                    }
                }
                let Some(run) = answered else {
                    out("asked; this device's agent has not answered yet (see `rules show`)");
                    return Ok(());
                };
                out(format!(
                    "{} on {} (by its agent): {} file(s) match, {} done, {} waiting, {} failed, {} held back",
                    if run.live { "ran" } else { "dry run" },
                    me.name,
                    run.matched,
                    run.done,
                    run.waiting,
                    run.failed,
                    run.skipped
                ));
                if let Some(p) = journal::previews(&e.journal, &r.id).into_iter().find(|p| p.device == me.id) {
                    for row in &p.rows {
                        print_row(row);
                    }
                }
            } else if eval::runs_on(&r, &me) {
                if live {
                    // As "Run now" everywhere: every file again.
                    let mut st = e.state.lock().await;
                    st.guard.forget_handled(&r.id);
                    st.guard.learned(&r.id);
                }
                let o = e.run(&a, &r, live, None).await;
                e.state.lock().await.handled.insert(r.id.clone(), drive_files::now_ms());
                e.save_state(&a).await;
                if !o.run.error.is_empty() {
                    return Err(o.run.error);
                }
                out(format!(
                    "{} on {}: {} file(s) match{}",
                    if live { "ran" } else { "dry run" },
                    me.name,
                    o.run.matched,
                    if live {
                        format!(", {} done, {} waiting, {} failed, {} held back", o.run.done, o.run.waiting, o.run.failed, o.run.skipped)
                    } else {
                        String::new()
                    }
                ));
                for row in &o.rows {
                    print_row(row);
                }
            } else {
                out(format!("{} does not run on this device; asked the devices it runs on", r.name));
            }
            settle(&a).await?;
        }
        "journal" => {
            let only = match rest.first() {
                Some(n) => Some(find(&e, n)?.id),
                None => None,
            };
            for j in journal::entries(&e.journal)
                .into_iter()
                .filter(|j| only.as_ref().is_none_or(|r| *r == j.rule))
                .take(100)
            {
                out(format!(
                    "{}  {}  {}  {}  {}: {}{}{}",
                    j.id,
                    ago(j.at),
                    dev(&j.device),
                    j.rule_name,
                    j.status.unwrap_or(Status::Done).id(),
                    j.before.as_ref().map(|b| b.path().to_string()).unwrap_or_default(),
                    format_args!(" → {}", j.says),
                    if j.error.is_empty() { String::new() } else { format!(" ({})", j.error) }
                ));
            }
        }
        "undo" => {
            let id = rest.first().ok_or("rules undo ID")?;
            let j = journal::entry(&e.journal, id).ok_or(format!("no journal entry {id}"))?;
            if !j.undo.possible() && j.status != Some(Status::Waiting) {
                return Err("this action cannot be undone (it only made derived data)".into());
            }
            let owner = e.owner(&a, &j);
            if owner == a.device_id() && !served(&a.dir) {
                e.undo_here(&a, j).await?;
                e.commit(&a);
                e.save_state(&a).await;
                out("undone");
            } else {
                journal::request_undo(&e.journal, id, drive_files::now_ms()).map_err(|e| e.to_string())?;
                a.drive.commit(&e.journal_id);
                out(format!("asked {} to undo it (it does so when it is on)", dev(&owner)));
            }
            settle(&a).await?;
        }
        "add" => {
            let file = rest.first().ok_or("rules add FILE.json")?;
            let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
            let mut r: Rule = serde_json::from_str(&text).map_err(|e| format!("{file}: {e}"))?;
            r.id.clear();
            resolve_names(&a, &e, &mut r)?;
            Matcher::new(&r).map_err(|e| e.to_string())?;
            let id = doc::save(&e.rules, &r, &who, drive_files::now_ms()).map_err(|e| e.to_string())?;
            a.drive.commit(&e.rules_id);
            out(format!("{} ({id}): off, a dry run. Look at it with `rules run {}`, then `rules on` and `rules live`.", r.name, r.name));
            settle(&a).await?;
        }
        "on" | "off" => {
            let r = find(&e, rest.first().ok_or("rules on|off NAME")?)?;
            doc::set_enabled(&e.rules, &r.id, sub == "on").map_err(|e| e.to_string())?;
            a.drive.commit(&e.rules_id);
            out(format!("{}: {sub}", r.name));
            settle(&a).await?;
        }
        "live" | "dry-run" => {
            let r = find(&e, rest.first().ok_or("rules live|dry-run NAME")?)?;
            let mode = if sub == "live" { Mode::Live } else { Mode::DryRun };
            doc::set_mode(&e.rules, &r.id, mode).map_err(|e| e.to_string())?;
            a.drive.commit(&e.rules_id);
            out(format!("{}: {}", r.name, mode.label()));
            settle(&a).await?;
        }
        "rm" => {
            let r = find(&e, rest.first().ok_or("rules rm NAME")?)?;
            doc::remove(&e.rules, &r.id).map_err(|e| e.to_string())?;
            a.drive.commit(&e.rules_id);
            out(format!("{} removed (its journal stays)", r.name));
            settle(&a).await?;
        }
        _ => return Err("rules ls|show NAME|run NAME [--live]|journal [NAME]|undo ID|add FILE|on|off|live|dry-run|rm NAME".into()),
    }
    Ok(())
}

#[cfg(test)]
mod engine_tests {
    use drive_rules::{Cmp, Condition, Group, Mode, Rule, Test, When};

    use super::*;
    use crate::adopt::tests::{device, node};

    fn aged(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
        // Older than the settle time, so a rule considers it.
        let then = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(then)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rule_reads_the_index_database_page_by_page() {
        let (url, _node_dir) = node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = device(&url, dir.path(), "studio", "Studio PC").await;
        let (songs, backup) = (disk.path().join("songs"), disk.path().join("backup"));
        aged(&songs.join("a.wav"), b"the same take");
        aged(&songs.join("b.wav"), b"only here");
        aged(
            &songs.join("Song.logicx/Alternatives/inside.wav"),
            b"the same take",
        );
        aged(&backup.join("old/a.wav"), b"the same take");
        let loc = a.add_location("Songs", &songs).unwrap();
        let other = a.add_location("Backup", &backup).unwrap();
        a.index_location(&loc).await.unwrap();
        a.index_location(&other).await.unwrap();

        let engine = Engine::open(&a).await;
        let rule = Rule {
            id: "r1".into(),
            name: "Copied elsewhere".into(),
            enabled: true,
            mode: Mode::DryRun,
            when: When {
                all: true,
                groups: vec![Group {
                    all: true,
                    conditions: vec![Condition::is(Test::Copies {
                        cmp: Cmp::More,
                        n: 1,
                    })],
                }],
            },
            ..Rule::default()
        };
        let out = engine.run(&a, &rule, false, Some(&loc.id)).await;
        assert_eq!(out.run.error, "");
        // a.wav (also in Backup, and inside the bundle) matches; b.wav has
        // one copy; the bundle's inside is never a candidate of its own.
        let paths: Vec<String> = out
            .rows
            .iter()
            .filter_map(|r| match &r.item {
                Item::Location { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(paths, ["a.wav"], "{:?}", out.rows);
    }

    /// Everything under a folder, as (relative path, contents).
    fn all(root: &Path) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                    out.push((rel, std::fs::read_to_string(&p).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rename_then_a_move_keeps_one_original_and_undoes_whole() {
        let (url, _node_dir) = node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = device(&url, dir.path(), "studio", "Studio PC").await;
        a.cfg.lock().expect("cfg").allow_rule_moves = true;
        let songs = disk.path().join("songs");
        aged(&songs.join("in/take mix.wav"), b"TAKE");
        let loc = a.add_location("Songs", &songs).unwrap();
        a.index_location(&loc).await.unwrap();
        let engine = Engine::open(&a).await;
        let rule = Rule {
            id: "r1".into(),
            name: "File mixes".into(),
            enabled: true,
            mode: Mode::Live,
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
            actions: vec![
                Action::Rename {
                    name: "final {name}.{ext}".into(),
                },
                Action::Move {
                    to: Dest::Location {
                        location: loc.id.clone(),
                        path: "Mixes".into(),
                    },
                    name: String::new(),
                },
            ],
            ..Rule::default()
        };
        let out = engine.run(&a, &rule, true, Some(&loc.id)).await;
        assert_eq!((out.run.done, out.run.failed), (2, 0), "{:?}", out.run);
        // One original in .drive-trash, not one per move.
        assert_eq!(
            all(&songs),
            vec![
                (".drive-trash/in/take mix.wav".into(), "TAKE".into()),
                ("Mixes/final take mix.wav".into(), "TAKE".into()),
            ]
        );
        // Undo the last move (the rule switched off first): the original
        // is back, the moved file in .drive-trash.
        let mut off = rule.clone();
        off.enabled = false;
        doc::save(&engine.rules, &off, "test", 1).unwrap();
        doc::set_enabled(&engine.rules, "r1", false).unwrap();
        let moves: Vec<Entry> = journal::entries(&engine.journal)
            .into_iter()
            .filter(|e| e.action == "move")
            .collect();
        assert_eq!(moves.len(), 2);
        assert!(
            moves.iter().all(|e| e.undo == moves[0].undo),
            "both undo it whole"
        );
        engine.undo_here(&a, moves[0].clone()).await.unwrap();
        assert_eq!(
            all(&songs),
            vec![
                (
                    ".drive-trash/Mixes/final take mix.wav".into(),
                    "TAKE".into()
                ),
                ("in/take mix.wav".into(), "TAKE".into()),
            ]
        );
        // The other entry has nothing left to undo: refused, nothing lost.
        assert!(engine.undo_here(&a, moves[1].clone()).await.is_err());
        assert_eq!(all(&songs).len(), 2);
    }

    use std::sync::Arc;

    use drive_files::space::Location;
    use drive_rules::{Action, DateOf, Dest, Range, Text, TextOp, Trigger, Unit};

    const YEAR: i64 = 365 * 24 * 3600 * 1000;

    /// A computer with two folders on a disk, both indexed: Songs, and
    /// Backup, which holds an older file.
    struct Studio {
        a: Arc<Agent>,
        songs: PathBuf,
        backup: PathBuf,
        from: Location,
        to: Location,
        disk: tempfile::TempDir,
        _dirs: (tempfile::TempDir, tempfile::TempDir),
    }

    async fn studio(files: &[(&str, &str)]) -> Studio {
        let (url, node_dir) = node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = device(&url, dir.path(), "studio", "Studio PC").await;
        a.cfg.lock().expect("cfg").allow_rule_moves = true;
        let (songs, backup) = (disk.path().join("songs"), disk.path().join("backup"));
        for (path, bytes) in files {
            aged(&songs.join(path), bytes.as_bytes());
        }
        aged(&backup.join("old/x.wav"), b"X");
        let from = a.add_location("Songs", &songs).unwrap();
        let to = a.add_location("Backup", &backup).unwrap();
        a.index_location(&from).await.unwrap();
        a.index_location(&to).await.unwrap();
        Studio {
            a,
            songs,
            backup,
            from,
            to,
            disk,
            _dirs: (dir, node_dir),
        }
    }

    impl Studio {
        /// The disk of `folder` is unplugged: its mount point stays, empty.
        fn unplug(&self, folder: &Path) {
            std::fs::rename(folder, self.disk.path().join("away")).unwrap();
            std::fs::create_dir(folder).unwrap();
        }

        fn plug_in(&self, folder: &Path) {
            std::fs::remove_dir(folder).unwrap();
            std::fs::rename(self.disk.path().join("away"), folder).unwrap();
        }

        /// What rules put into Backup.
        fn copied(&self) -> Vec<String> {
            all(&self.backup)
                .into_iter()
                .map(|(path, _)| path)
                .filter(|path| path != "old/x.wav")
                .collect()
        }

        /// A live rule: a file of Songs whose name has "mix" in it.
        fn mixes(&self, actions: Vec<Action>) -> Rule {
            Rule {
                id: "r1".into(),
                name: "Mixes".into(),
                enabled: true,
                mode: Mode::Live,
                scope: drive_rules::Scope {
                    places: vec![drive_rules::Place::Location {
                        location: self.from.id.clone(),
                        path: String::new(),
                    }],
                    ..Default::default()
                },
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
                actions,
                ..Rule::default()
            }
        }

        fn backup(&self) -> Dest {
            Dest::Location {
                location: self.to.id.clone(),
                path: String::new(),
            }
        }

        fn copy_mixes(&self) -> Rule {
            self.mixes(vec![Action::Copy {
                to: self.backup(),
                name: String::new(),
            }])
        }
    }

    /// The rule in the rules document, on and live.
    fn keep(engine: &Engine, rule: &Rule) {
        doc::save(&engine.rules, rule, "test", 1).unwrap();
        doc::set_enabled(&engine.rules, &rule.id, true).unwrap();
        doc::set_mode(&engine.rules, &rule.id, Mode::Live).unwrap();
    }

    /// Later than any rule remembers what it touched or made.
    async fn long_after(engine: &Engine) {
        let later = drive_files::now_ms() + guard::MADE_MS + 1;
        engine.state.lock().await.guard.prune(later);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_copy_waits_for_an_unplugged_disk() {
        let s = studio(&[("one mix.wav", "ONE")]).await;
        let engine = Engine::open(&s.a).await;
        keep(&engine, &s.copy_mixes());
        s.unplug(&s.backup);
        engine.tick(&s.a).await;
        assert!(all(&s.backup).is_empty(), "written into the mount point");
        assert!(journal::entries(&engine.journal).is_empty());
        let rows = &journal::previews(&engine.journal, "r1")
            .into_iter()
            .find(|p| p.device == "studio")
            .unwrap()
            .rows;
        assert!(rows[0].steps[0].blocked.is_some(), "{rows:?}");

        // Back: copied by the next pass, though nothing else happened.
        s.plug_in(&s.backup);
        engine.tick(&s.a).await;
        assert_eq!(s.copied(), ["one mix.wav"]);
        assert!(engine.state.lock().await.waiting.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_waits_for_an_unplugged_disk() {
        let s = studio(&[("one mix.wav", "ONE")]).await;
        let engine = Engine::open(&s.a).await;
        let rule = s.mixes(vec![Action::Move {
            to: s.backup(),
            name: String::new(),
        }]);
        s.unplug(&s.backup);
        let out = engine.run(&s.a, &rule, true, None).await;
        assert_eq!((out.run.done, out.run.skipped), (0, 1), "{:?}", out.run);
        assert_eq!(all(&s.songs), [("one mix.wav".into(), "ONE".into())]);
        assert!(all(&s.backup).is_empty());

        s.plug_in(&s.backup);
        let out = engine.run(&s.a, &rule, true, None).await;
        assert_eq!((out.run.done, out.run.failed), (1, 0), "{:?}", out.run);
        assert_eq!(s.copied(), ["one mix.wav"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_copy_from_another_device_waits_for_an_unplugged_disk() {
        let s = studio(&[("one mix.wav", "ONE")]).await;
        let engine = Engine::open(&s.a).await;
        let src = s.songs.join("one mix.wav");
        let sent = Entry {
            device: "laptop".into(),
            rule: "r1".into(),
            at: 1,
            action: "copy".into(),
            after: Some(Item::Location {
                device: "studio".into(),
                location: s.to.id.clone(),
                path: "one mix.wav".into(),
            }),
            status: Some(Status::Waiting),
            for_device: "studio".into(),
            blob: engine.upload(&s.a, &src).await.unwrap(),
            ..Entry::default()
        };
        let id = journal::record(&engine.journal, &sent).unwrap();
        s.unplug(&s.backup);
        engine.incoming(&s.a).await;
        engine.incoming(&s.a).await;
        assert!(all(&s.backup).is_empty());
        let e = journal::entry(&engine.journal, &id).unwrap();
        assert_eq!(e.status, Some(Status::Waiting));
        assert_eq!(e.tries, 1, "said once: {}", e.error);

        s.plug_in(&s.backup);
        engine.incoming(&s.a).await;
        assert_eq!(s.copied(), ["one mix.wav"]);
        let e = journal::entry(&engine.journal, &id).unwrap();
        assert_eq!(e.status, Some(Status::Done));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bundle_being_saved_in_is_left_alone() {
        let s = studio(&[("mix.logicx/Alternatives/Data", "OLD")]).await;
        // Its folders as old as its file, and indexed so.
        let then = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for folder in ["mix.logicx/Alternatives", "mix.logicx"] {
            std::fs::File::open(s.songs.join(folder))
                .unwrap()
                .set_modified(then)
                .unwrap();
        }
        s.a.index_location(&s.from).await.unwrap();
        let data = s.songs.join("mix.logicx/Alternatives/Data");
        std::fs::write(&data, b"NEWER").unwrap();
        let engine = Engine::open(&s.a).await;
        let rule = s.mixes(vec![Action::Move {
            to: s.backup(),
            name: String::new(),
        }]);
        let out = engine.run(&s.a, &rule, true, None).await;
        assert_eq!((out.run.done, out.run.skipped), (0, 1), "{:?}", out.run);
        assert_eq!(std::fs::read(&data).unwrap(), b"NEWER");
        assert!(s.copied().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_state_that_does_not_read_is_not_taken_for_an_empty_one() {
        let s = studio(&[("one mix.wav", "ONE")]).await;
        let engine = Engine::open(&s.a).await;
        let rule = s.copy_mixes();
        keep(&engine, &rule);
        engine.tick(&s.a).await;
        assert_eq!(s.copied(), ["one mix.wav"]);
        let path = s.a.dir.join("rules-state.json");
        let whole = std::fs::read(&path).unwrap();
        serde_json::from_slice::<State>(&whole).expect("written whole");

        std::fs::write(&path, b"{").unwrap();
        let engine = Engine::open(&s.a).await;
        assert!(path.exists(), "still found if this stops before it saves");
        let out = engine.run(&s.a, &rule, true, None).await;
        assert_eq!(out.run.error, guard::LOST);
        assert_eq!(s.copied(), ["one mix.wav"], "copied again");

        // It has learned what is there: a new file is taken as ever.
        aged(&s.songs.join("two mix.wav"), b"TWO");
        s.a.index_location(&s.from).await.unwrap();
        let out = engine.run(&s.a, &rule, true, None).await;
        assert_eq!((out.run.done, out.run.error.as_str()), (1, ""));
        assert_eq!(s.copied(), ["one mix.wav", "two mix.wav"]);

        // Every file again: the first is there, whatever is remembered.
        long_after(&engine).await;
        engine.state.lock().await.guard.forget_handled("r1");
        let out = engine.run(&s.a, &rule, true, None).await;
        assert_eq!((out.run.matched, out.run.done), (2, 0), "{:?}", out.run);
        assert_eq!(s.copied(), ["one mix.wav", "two mix.wav"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn files_of_one_name_are_copied_once_though_their_disk_comes_and_goes() {
        let s = studio(&[("Song A/kick mix.wav", "A"), ("Song B/kick mix.wav", "BB")]).await;
        let engine = Engine::open(&s.a).await;
        let rule = s.copy_mixes();
        engine.run(&s.a, &rule, true, None).await;
        assert_eq!(s.copied(), ["kick mix (2).wav", "kick mix.wav"]);
        // A person renamed the copies: only what is remembered tells.
        for (from, to) in [("kick mix (2).wav", "two"), ("kick mix.wav", "one")] {
            std::fs::rename(s.backup.join(from), s.backup.join(to)).unwrap();
        }
        long_after(&engine).await;

        s.unplug(&s.songs);
        engine.run(&s.a, &rule, true, None).await;
        s.plug_in(&s.songs);
        let out = engine.run(&s.a, &rule, true, None).await;
        assert_eq!((out.run.matched, out.run.done), (0, 0), "{:?}", out.run);
        // And asked for every file again: each is known to be copied.
        engine.state.lock().await.guard.forget_handled("r1");
        let out = engine.run(&s.a, &rule, true, None).await;
        assert_eq!((out.run.matched, out.run.done), (2, 0), "{:?}", out.run);
        assert_eq!(s.copied(), ["one", "two"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rename_rule_names_a_file_once() {
        let s = studio(&[("in/take mix.wav", "TAKE")]).await;
        let engine = Engine::open(&s.a).await;
        let rule = s.mixes(vec![Action::Rename {
            name: "final {name}.{ext}".into(),
        }]);
        engine.run(&s.a, &rule, true, None).await;
        let named: [(String, String); 2] = [
            (".drive-trash/in/take mix.wav".into(), "TAKE".into()),
            ("in/final take mix.wav".into(), "TAKE".into()),
        ];
        assert_eq!(all(&s.songs), named);
        long_after(&engine).await;
        s.a.index_location(&s.from).await.unwrap();
        engine.run(&s.a, &rule, true, None).await;
        assert_eq!(all(&s.songs), named, "named again after 30 days");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rule_by_date_waits_until_the_clock_runs_steadily() {
        let s = studio(&[("one mix.wav", "ONE")]).await;
        let engine = Engine::open(&s.a).await;
        let mut rule = s.copy_mixes();
        rule.when.groups[0]
            .conditions
            .push(Condition::is(Test::Date {
                of: DateOf::Modified,
                range: Range::OlderThan {
                    n: 30,
                    unit: Unit::Minutes,
                },
            }));
        keep(&engine, &rule);
        // At its last look the clock said another year.
        let now = drive_files::now_ms();
        engine.state.lock().await.clock.last = now - YEAR;
        engine.tick(&s.a).await;
        engine.tick(&s.a).await;
        assert!(s.copied().is_empty());
        let runs = journal::runs(&engine.journal, "r1");
        let here = runs.iter().find(|r| r.device == "studio").unwrap();
        assert_eq!(here.error, clock::UNSTEADY);

        engine.state.lock().await.clock.jumped = now - CLOCK_HOLD_MS;
        engine.tick(&s.a).await;
        assert_eq!(s.copied(), ["one mix.wav"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn times_from_a_clock_that_was_ahead_hold_nothing_up() {
        let s = studio(&[("one mix.wav", "ONE")]).await;
        let engine = Engine::open(&s.a).await;
        let mut rule = s.copy_mixes();
        rule.trigger = Trigger {
            on_change: false,
            every_minutes: 60,
        };
        keep(&engine, &rule);
        engine.tick(&s.a).await;
        assert_eq!(s.copied().len(), 1);

        // It last ran on its schedule next year.
        let now = drive_files::now_ms();
        aged(&s.songs.join("two mix.wav"), b"TWO");
        s.a.index_location(&s.from).await.unwrap();
        let ahead = [("r1".to_string(), now + YEAR)];
        engine.state.lock().await.scheduled = ahead.clone().into();
        engine.tick(&s.a).await;
        assert_eq!(s.copied().len(), 2, "a schedule stuck until then");
        assert!(engine.state.lock().await.scheduled["r1"] <= drive_files::now_ms());

        // The last Run now it answered came from next year.
        aged(&s.songs.join("three mix.wav"), b"THREE");
        s.a.index_location(&s.from).await.unwrap();
        engine.state.lock().await.handled = ahead.into();
        doc::request_run(&engine.rules, "r1", true, "test", now).unwrap();
        engine.tick(&s.a).await;
        assert_eq!(s.copied().len(), 3, "Run now was not heard");
    }
}
