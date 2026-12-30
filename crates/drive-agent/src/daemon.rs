//! The agent's always-running part: answers the node, keeps its volumes
//! and locations' indexes current (a watcher, and a full pass now and
//! then; unchanged files are not read again), and keeps the Computers
//! view fresh.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use drive_files::{projects, space};
use drive_native::Event;
use notify::Watcher;
use tokio::sync::mpsc;

use crate::agent::Agent;
use crate::view::View;

pub mod home;

/// Devices whose agent is connected now (from the registry's presence),
/// this one included.
pub fn online_devices(a: &Agent) -> HashSet<String> {
    let mut on: HashSet<String> = a
        .drive
        .others(&a.space_id)
        .into_iter()
        .filter_map(|(_, _, json)| {
            serde_json::from_str::<serde_json::Value>(&json).ok()?["data"]["device"]
                .as_str()
                .map(str::to_string)
        })
        .collect();
    on.insert(a.device_id());
    on
}

#[tracing::instrument(name = "drive.view.refresh", skip_all, fields(process.rss_mb = tracing::field::Empty))]
pub async fn refresh_view(a: &Agent, view: &RwLock<View>) {
    // Other devices' newer indexes into the index database, where the
    // mount reads them; the view itself holds no entries.
    a.sync_indexes().await;
    refresh_devices(a, view);
    crate::telemetry::mark_rss();
}

/// Who is here and where, at once and without the indexes: the devices,
/// their locations and disks show while a long index pass runs.
pub fn refresh_devices(a: &Agent, view: &RwLock<View>) {
    let devices = space::devices(&a.space)
        .into_iter()
        .map(|d| (d.id, d.name))
        .collect();
    let volumes = space::volumes(&a.space);
    view.write().expect("view").set_devices(
        &a.device_id(),
        devices,
        space::locations(&a.space),
        online_devices(a),
        &volumes,
    );
}

/// Run until the process stops.
pub async fn serve(a: Arc<Agent>, view: Arc<RwLock<View>>) {
    let (space_name, me) = {
        let c = a.cfg.lock().expect("cfg");
        (c.space.clone(), c.device_id.clone())
    };
    a.drive.register_agent(&space_name, &me);
    crate::session::watch(&a);
    tokio::spawn(crate::session::keep(a.clone()));
    // The build cache (docs/kache.md): its lookups are one of the
    // endpoint's protocols, so it opens first.
    let kache = match crate::kache::open(&a) {
        Ok(k) => Some(k),
        Err(e) => {
            tracing::warn!(error = %e, "no kache build cache on this device");
            None
        }
    };
    let mut extra = kache
        .iter()
        .map(drive_kache::peers::protocol)
        .collect::<Vec<_>>();
    // Files for apps (docs/app-files.md): its peer protocol is one of the
    // endpoint's too; its socket serves whether or not the endpoint starts.
    let apps = match crate::apps::Apps::open(&a) {
        Ok(x) => {
            extra.push(crate::apps::peer::protocol(&a, &x));
            Some(x)
        }
        Err(e) => {
            tracing::warn!(error = %e, "no files for apps on this device");
            None
        }
    };
    // The graph's derived data (docs/graph.md): extracts and vectors for
    // the space's other devices, and search words as CLIP sees them.
    match crate::graph_share::protocol(&a).await {
        Ok(p) => extra.push(p),
        Err(e) => tracing::warn!(error = %e, "the graph is not shared with other devices"),
    }
    // The space's documents with the account's other Drives (crate::mesh):
    // `drive/sync/1` on the same endpoint, behind the same door.
    let slot = drive_sync::net::Slot::default();
    extra.push(slot.protocol());
    let transfer = a.start_transfer(extra).await;
    if let Some(x) = apps
        && let Err(e) = crate::apps::serve(x).await
    {
        tracing::warn!(error = %e, "apps cannot reach this agent");
    }
    match transfer {
        Ok(()) => {
            // This device's statement (drive#183), kept current.
            tokio::spawn(crate::vouch::keep(a.clone()));
            tokio::spawn(crate::mesh::run(a.clone(), slot));
            if let Some(k) = kache {
                crate::kache::run(a.clone(), k);
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "files are not served over iroh; the node fetches them the old way");
        }
    }
    let mut events = a.drive.events();
    a.report_volumes();
    // This peer's graph (docs/graph.md), kept up to date as its documents change.
    tokio::spawn(crate::graph::keep_up(a.clone()));
    // Saved files' blobs to the node (write-back, crate::pending): what the
    // last run left queued first, then each as it is saved.
    tokio::spawn(a.clone().send_pending_forever());

    // Indexing runs beside the loop, one pass at a time: a big location
    // (millions of files) takes hours to walk, and the node's fetches,
    // browses and sidecars must be answered meanwhile. Everything else that
    // reads whole indexes (placement, the view, the rules, the sidecar
    // backfill) takes the same lock, so only one of them holds an index of
    // millions of entries in memory at a time: run side by side they took a
    // 15 GB machine down.
    let indexing = Arc::new(tokio::sync::Mutex::new(()));
    // Served files: hashed ahead, and let go once gone (drive#38).
    tokio::spawn(serve_ahead(a.clone(), indexing.clone()));
    // A fetch holds its whole file in memory on the way to the node: a few
    // at a time, so a burst of large files cannot fill the machine.
    let fetching = Arc::new(tokio::sync::Semaphore::new(4));
    let (indexed_tx, mut indexed) = mpsc::unbounded_channel::<String>();
    // A location indexed by a pass that is not a watched change's (the
    // first pass, the ten-minute one, "Index this folder"): one that was
    // not watched because it had no index yet is watched from then on
    // (drive#29), not only after the agent restarts.
    let (fresh_tx, mut fresh) = mpsc::unbounded_channel::<String>();
    refresh_devices(&a, &view);
    // Dropping serve on SIGTERM cancels the first pass before FUSE
    // flushes its writes. A detached pass can starve that last save.
    let mut startup = tokio::task::JoinSet::new();
    {
        let (a, view, lock, fresh) = (a.clone(), view.clone(), indexing.clone(), fresh_tx.clone());
        startup.spawn(async move {
            let _pass = lock.lock().await;
            for loc in a.my_locations() {
                match a.index_location(&loc).await {
                    Ok(_) => {
                        let _ = fresh.send(loc.id.clone());
                    }
                    Err(e) => {
                        tracing::warn!(location.name = %loc.name, error = %e, "a location did not index")
                    }
                }
            }
            refresh_view(&a, &view).await;
        });
    }

    // Changes under a local location: reindex it a few seconds after they
    // stop. Only small locations on local disks are watched live (see
    // `places::watch_refusal`); the others are rescanned every ten minutes.
    let (changed_tx, mut changed) = mpsc::unbounded_channel::<String>();
    let mut watchers = Watchers::new();
    watchers.add_new(&a, &changed_tx).await;
    // The registry's locations as last seen: one gone (`drive location
    // rm`, here or on another device) is unwatched and forgotten at once.
    let mut known: HashSet<String> = space::locations(&a.space)
        .into_iter()
        .map(|l| l.id)
        .collect();
    // This device's locations' ignore lists as last seen: one changed
    // (here or from another device) is walked again soon.
    let mut ignored = my_ignores(&a);
    // The share links as last seen: one made or changed has its files
    // hashed, and kept on the node if it asks for that, at once.
    let mut links = projects::all_shares(&a.space);

    // File rules (crate::rules): after a location is indexed, on their
    // schedules and when asked; the first pass catches what changed while
    // the agent was off.
    let rules = Arc::new(crate::rules::Engine::open(&a).await);
    crate::rules::claim(&a.dir);
    let ruling = Busy::default();
    let mut rules_due: Vec<String> = a.my_locations().into_iter().map(|l| l.id).collect();
    let mut last_rules = tokio::time::Instant::now();

    // Sites: checked a few seconds after their pages, theme or settings
    // change, and every minute (new sites, builds asked for elsewhere).
    let building = Busy::default();
    let placing = Busy::default();
    let viewing = Busy::default();
    let mut sites_due: Option<tokio::time::Instant> =
        Some(tokio::time::Instant::now() + Duration::from_secs(3));
    let mut last_sites = tokio::time::Instant::now();
    let mut listed: Vec<String> = drive_files::sites::listed(&a.space).into_keys().collect();

    let mut pending: HashMap<String, tokio::time::Instant> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut last_full = tokio::time::Instant::now();
    let mut last_view = tokio::time::Instant::now();
    let mut last_place = tokio::time::Instant::now() - Duration::from_secs(3600);
    let mut to_keep = asked_to_keep(&a);
    // Sidecars: missing ones made in the background, a few files at a
    // time, starting a minute after the first indexing.
    let backfilling = Busy::default();
    let mut last_backfill = tokio::time::Instant::now() - Duration::from_secs(540);
    // Working copies (crate::working): reconciled a few seconds after their
    // folder or the tree changes, and every ten minutes; one pass at a time.
    let reconciling = Busy::default();
    let mut reconcile_due: Option<tokio::time::Instant> =
        Some(tokio::time::Instant::now() + Duration::from_secs(10));
    let mut last_reconcile = tokio::time::Instant::now();
    // What waits to be sent, for the others to see (crate::working::status).
    let saying = Busy::default();
    let mut last_said = tokio::time::Instant::now();
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Ok(Event::Fetch { req, location, path }) => {
                    let (a, fetching) = (a.clone(), fetching.clone());
                    tokio::spawn(async move {
                        let _slot = fetching.acquire_owned().await;
                        let r = a.answer_fetch(&location, &path).await;
                        if let Err(e) = &r {
                            tracing::warn!(fetch.location = %location, error = %e, "a fetch was refused");
                        }
                        a.drive.fetched(req, r);
                    });
                }
                Ok(Event::Sidecars { req, location, path, kinds, force }) => {
                    let a = a.clone();
                    tokio::spawn(async move {
                        let remake = crate::sidecars::Remake::forced(force);
                        let r = a.answer_sidecars(&location, &path, &kinds, remake).await;
                        if let Err(e) = &r
                            && !e.starts_with("no generator")
                        {
                            tracing::warn!(sidecar.location = %location, error = %e, "sidecars could not be made");
                        }
                        a.drive.fetched(req, r);
                    });
                }
                Ok(Event::Browse { req, ask }) => {
                    let (a, lock, fresh) = (a.clone(), indexing.clone(), fresh_tx.clone());
                    tokio::spawn(async move {
                        let index = matches!(ask, drive_proto::Browse::Index { .. });
                        let keep = matches!(ask, drive_proto::Browse::Keep { .. });
                        let r = a.answer_browse(ask).await;
                        let added = match (&r, index) {
                            (Ok(drive_proto::Browsed::Key(id)), true) => Some(id.clone()),
                            _ => None,
                        };
                        a.drive.browsed(req, r);
                        // A folder made a location from a browser.
                        if let Some(loc) = added.and_then(|id| a.my_locations().into_iter().find(|l| l.id == id)) {
                            index_new(&a, &lock, &fresh, &loc).await;
                        }
                        if keep {
                            crate::keep::run(&a, &lock, &fresh).await;
                        }
                    });
                }
                Ok(Event::Online(true)) => {
                    a.announce();
                    // The node is back: what waits for it goes now.
                    a.pending.retry_now();
                }
                Ok(Event::Changed(doc)) if doc == a.space_id => {
                    // A location removed (`drive location rm`): its watch,
                    // pending reindex and index copy go, and the views
                    // drop it now rather than on their next refresh.
                    let now: HashSet<String> = space::locations(&a.space).into_iter().map(|l| l.id).collect();
                    let gone: Vec<String> = known.difference(&now).cloned().collect();
                    let changed_set = now != known;
                    known = now;
                    // Also a location paused here (`drive location pause`):
                    // its watcher goes; resumed, `add_new` watches it again.
                    watchers.drop_gone(&a);
                    if !gone.is_empty() {
                        for id in &gone {
                            pending.remove(id);
                            a.forget_index(id);
                        }
                        tracing::info!(locations.gone = gone.len(), "locations removed from the registry are no longer watched");
                    }
                    // An ignore list changed (`drive location ignore`, the
                    // app, the MCP): walked again, and watched anew so its
                    // watch drops what is now ignored.
                    let now_ignored = my_ignores(&a);
                    let re = ignores_changed(&ignored, &now_ignored);
                    ignored = now_ignored;
                    for id in re {
                        watchers.forget(&id);
                        tracing::info!(location.id = %id, "a location's ignores changed: it is walked again");
                        pending.insert(id, tokio::time::Instant::now() + Duration::from_secs(2));
                    }
                    let now_links = projects::all_shares(&a.space);
                    if now_links != links {
                        links = now_links;
                        a.hash_soon.notify_one();
                        last_place = tokio::time::Instant::now() - Duration::from_secs(3600);
                    }
                    // A folder or file to be kept here (the app's "Keep
                    // offline on"): fetched now, not at the next minute.
                    let now_kept = asked_to_keep(&a);
                    if now_kept != to_keep {
                        to_keep = now_kept;
                        last_place = tokio::time::Instant::now() - Duration::from_secs(3600);
                    }
                    // A location made here by another process (`drive
                    // adopt`, `drive location add`): watched from now on.
                    watchers.add_new(&a, &changed_tx).await;
                    if changed_set {
                        refresh_devices(&a, &view);
                        last_view = tokio::time::Instant::now() - Duration::from_secs(30);
                    }
                    // What to do with files a pass held back (the Drive app,
                    // `drive working --allow-deletes`).
                    if a.has_new_answer() {
                        let at = tokio::time::Instant::now() + Duration::from_secs(1);
                        reconcile_due = Some(reconcile_due.map_or(at, |d| d.min(at)));
                    }
                    // A site added or removed (the Drive app, another device).
                    let now: Vec<String> = drive_files::sites::listed(&a.space).into_keys().collect();
                    if now != listed {
                        listed = now;
                        let at = tokio::time::Instant::now() + Duration::from_secs(2);
                        sites_due = Some(sites_due.map_or(at, |d| d.min(at)));
                    }
                }
                Ok(Event::Changed(doc)) if doc == a.files_id || doc.contains("/drive:site:") => {
                    let at = tokio::time::Instant::now() + Duration::from_secs(4);
                    sites_due = Some(sites_due.map_or(at, |d| d.min(at)));
                    if doc == a.files_id && !a.my_working_copies().is_empty() {
                        let at = tokio::time::Instant::now() + Duration::from_secs(3);
                        reconcile_due = Some(reconcile_due.map_or(at, |d| d.min(at)));
                    }
                }
                // A page of a working copy: its plain file follows, a little
                // later than a person types.
                Ok(Event::Changed(doc)) if doc.contains("/drive:page:") && !a.my_working_copies().is_empty() => {
                    let at = tokio::time::Instant::now() + Duration::from_secs(20);
                    reconcile_due = Some(reconcile_due.map_or(at, |d| d.min(at)));
                }
                Ok(Event::Presence { .. }) => {
                    view.write().expect("view").online = online_devices(&a);
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => break,
            },
            Some(id) = indexed.recv() => {
                // A watched location's folder watches follow its walk; a
                // walk may have made one small enough to watch (its ignore
                // list changed, a big folder went).
                watchers.sync(&a, &id).await;
                rules_due.push(id);
                watchers.add_new(&a, &changed_tx).await;
            }
            Some(id) = fresh.recv() => {
                watchers.sync(&a, &id).await;
                watchers.add_new(&a, &changed_tx).await;
            }
            _ = a.reconcile_soon.notified() => {
                // A working copy's file changed before its upload reached
                // the node: its next pass sends the new bytes.
                if a.looked.note_change() {
                    a.announce();
                }
                let at = tokio::time::Instant::now() + Duration::from_secs(2);
                reconcile_due = Some(reconcile_due.map_or(at, |d| d.min(at)));
            }
            Some(id) = changed.recv() => {
                if a.my_working_copies().iter().any(|w| w.location == id) {
                    if a.looked.note_change() {
                        a.announce();
                    }
                    let at = tokio::time::Instant::now() + Duration::from_secs(5);
                    reconcile_due = Some(reconcile_due.map_or(at, |d| d.min(at)));
                }
                pending.insert(id, tokio::time::Instant::now() + Duration::from_secs(5));
            }
            _ = tick.tick() => {
                let now = tokio::time::Instant::now();
                let due: Vec<String> = pending.iter().filter(|(_, t)| **t <= now).map(|(k, _)| k.clone()).collect();
                for id in due {
                    pending.remove(&id);
                    if let Some(loc) = a.my_locations().into_iter().find(|l| l.id == id) {
                        let (a, lock, tx) = (a.clone(), indexing.clone(), indexed_tx.clone());
                        tokio::spawn(async move {
                            let _pass = lock.lock().await;
                            match a.index_location(&loc).await {
                                Ok(_) => {
                                    let _ = tx.send(loc.id.clone());
                                }
                                Err(e) => tracing::warn!(location.name = %loc.name, error = %e, "a location did not reindex"),
                            }
                        });
                    }
                }
                if (!rules_due.is_empty() || now.duration_since(last_rules) > Duration::from_secs(10))
                    && let Some(ruling) = ruling.claim()
                {
                    last_rules = now;
                    let locs = std::mem::take(&mut rules_due);
                    let (a, rules, lock) = (a.clone(), rules.clone(), indexing.clone());
                    tokio::spawn(async move {
                        let _busy = ruling;
                        let _pass = lock.lock().await;
                        let mut locs = locs;
                        locs.sort();
                        locs.dedup();
                        if !locs.is_empty() {
                            rules.after_index(&a, &locs).await;
                        }
                        rules.tick(&a).await;
                                });
                }
                // The full pass, unless one is still running.
                if now.duration_since(last_full) > Duration::from_secs(600)
                    && let Ok(pass) = indexing.clone().try_lock_owned()
                {
                    last_full = now;
                    a.report_volumes();
                    let (a, fresh) = (a.clone(), fresh_tx.clone());
                    tokio::spawn(async move {
                        let _pass = pass;
                        for loc in a.my_locations() {
                            if a.index_location(&loc).await.is_ok() {
                                let _ = fresh.send(loc.id.clone());
                            }
                        }
                        a.report_trash().await;
                    });
                }
                // Placement reads every index (millions of entries on a big
                // disk): beside the loop, one pass at a time.
                if now.duration_since(last_place) > Duration::from_secs(60)
                    && let Some(placing) = placing.claim()
                {
                    last_place = now;
                    let (a, lock) = (a.clone(), indexing.clone());
                    tokio::spawn(async move {
                        let _busy = placing;
                        let _pass = lock.lock().await;
                        a.place().await;
                        a.make_available().await;
                        a.publish_available().await;
                                });
                }
                if now.duration_since(last_reconcile) > Duration::from_secs(600) && reconcile_due.is_none() {
                    reconcile_due = Some(now);
                }
                if reconcile_due.is_some_and(|d| d <= now)
                    && let Some(busy) = reconciling.claim()
                {
                    reconcile_due = None;
                    last_reconcile = now;
                    let a = a.clone();
                    tokio::spawn(async move {
                        let _busy = busy;
                        let began = drive_files::now_ms();
                        for w in a.my_working_copies() {
                            match a.reconcile(&w).await {
                                Ok(r) if r != crate::working::Reconciled::default() => tracing::info!(
                                    working.root = %w.root,
                                    working.up = r.up,
                                    working.down = r.down,
                                    working.moved = r.moved,
                                    working.trashed = r.trashed,
                                    working.conflicts = r.conflicts,
                                    working.errors = r.errors.len(),
                                    working.first_error = r.errors.first().map(String::as_str).unwrap_or(""),
                                    "a working copy was reconciled"
                                ),
                                Ok(_) => {}
                                Err(e) => tracing::warn!(working.root = %w.root, error = %e, "a working copy did not reconcile"),
                            }
                        }
                        a.looked.done(began);
                        a.announce();
                    });
                }
                if now.duration_since(last_said) > Duration::from_secs(5)
                    && let Some(busy) = saying.claim()
                {
                    last_said = now;
                    let a = a.clone();
                    tokio::task::spawn_blocking(move || {
                        let _busy = busy;
                        a.say_waiting();
                    });
                }
                if now.duration_since(last_sites) > Duration::from_secs(60) && sites_due.is_none() {
                    sites_due = Some(now);
                }
                if sites_due.is_some_and(|d| d <= now)
                    && let Some(building) = building.claim()
                {
                    sites_due = None;
                    last_sites = now;
                    let a = a.clone();
                    tokio::spawn(async move {
                        let _busy = building;
                        a.build_due_sites().await;
                                });
                }
                if now.duration_since(last_backfill) > Duration::from_secs(600)
                    && pending.is_empty()
                    && let Some(backfilling) = backfilling.claim()
                {
                    last_backfill = now;
                    let (a, lock) = (a.clone(), indexing.clone());
                    tokio::spawn(async move {
                        let _busy = backfilling;
                        // Sidecars only write ahead of need: not on a full disk.
                        if !drive_files::room::allows(&a.dir, "sidecars") {
                            return;
                        }
                        let _pass = lock.lock().await;
                        let p = a.backfill_sidecars(&[], false, 200).await;
                        if p.files > 0 {
                            tracing::info!(
                                sidecars.files = p.files,
                                sidecars.made = p.made,
                                sidecars.no_generator = p.no_generator,
                                sidecars.failed = p.failed,
                                sidecars.skipped = p.skipped,
                                "sidecars made in the background"
                            );
                        }
                                });
                }
                if now.duration_since(last_view) > Duration::from_secs(30) {
                    last_view = now;
                    a.announce();
                    a.publish_endpoint();
                    // Indexing may hold the trees for long: who is online
                    // still changes.
                    if indexing.try_lock().is_err() {
                        refresh_devices(&a, &view);
                    }
                    if let Some(viewing) = viewing.claim() {
                        let (a, view, lock) = (a.clone(), view.clone(), indexing.clone());
                        tokio::spawn(async move {
                            let _busy = viewing;
                            let _pass = lock.lock().await;
                            refresh_view(&a, &view).await;
                                        });
                    }
                }
            }
        }
    }
    drop(watchers);
}

/// Index a location just made, then watch it (or the full pass every ten
/// minutes keeps it, if it is not watched).
pub(crate) async fn index_new(
    a: &Agent,
    indexing: &tokio::sync::Mutex<()>,
    fresh: &mpsc::UnboundedSender<String>,
    loc: &space::Location,
) {
    let indexed = {
        let _pass = indexing.lock().await;
        a.index_location(loc).await
    };
    match indexed {
        Ok(_) => {
            let _ = fresh.send(loc.id.clone());
        }
        Err(e) => {
            tracing::warn!(location.name = %loc.name, error = %e, "a new location did not index");
        }
    }
}

/// A background pass that runs one at a time: [`Busy::claim`] it, and
/// it is free again when the claim is dropped, also when the pass panics
/// (a flag reset by hand at the end stayed set for good, drive#63).
#[derive(Clone, Default)]
struct Busy(Arc<std::sync::atomic::AtomicBool>);

struct Claim(Arc<std::sync::atomic::AtomicBool>);

impl Busy {
    fn claim(&self) -> Option<Claim> {
        (!self.0.swap(true, std::sync::atomic::Ordering::SeqCst)).then(|| Claim(self.0.clone()))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The live watches on this device's locations, by location id, and the
/// locations refused one. A refusal for size is decided again from the
/// location's index on every [`Watchers::add_new`] (an ignore list or a
/// deleted folder may have made it small, another location's watch may
/// have gone); one for its disk or a failed watch stands until
/// [`Watchers::forget`]. One refused only because it is not indexed yet
/// is not recorded: it is asked again on the next change.
#[derive(Default)]
struct Watchers {
    by_location: HashMap<String, Watch>,
    refused: HashMap<String, Refused>,
    /// How many folder watches this device's locations may hold together
    /// (see [`watch_budget`]); `None`: no limit known.
    budget: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refused {
    /// Too many folders at the index last read, or more than the share of
    /// the system's watch limit left.
    TooBig,
    /// A network disk, or the watch failed.
    ForGood,
}

/// Whether a watch holds each folder the walk keeps, one at a time: on
/// Linux (inotify) and the BSDs (kqueue) a recursive watch is one watch
/// per folder anyway, ignored folders included. FSEvents (macOS) and
/// ReadDirectoryChangesW (Windows) watch a whole tree as one, cheaply:
/// there the root is watched recursively and only the events under
/// ignored folders are dropped.
const PER_FOLDER: bool = !cfg!(any(target_os = "macos", target_os = "windows"));

/// The share (percent) of the system's inotify watch limit Drive's live
/// watches may take together. The limit is per user: editors, build
/// tools and other programs watch from the same pool, and one that runs
/// out breaks every watch on the machine.
const WATCH_SHARE_PERCENT: usize = 50;

/// How many folder watches Drive's locations may hold together: a share
/// of `fs.inotify.max_user_watches` on Linux; none known elsewhere.
fn watch_budget() -> Option<usize> {
    if !PER_FOLDER {
        return None;
    }
    let max: usize = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(max * WATCH_SHARE_PERCENT / 100)
}

impl Watchers {
    fn new() -> Watchers {
        let budget = watch_budget();
        tracing::info!(
            watch.budget = budget.unwrap_or(0),
            "live watches may hold this many folders together"
        );
        Watchers {
            budget,
            ..Watchers::default()
        }
    }

    /// The folder watches held now, over every location.
    fn in_use(&self) -> usize {
        self.by_location.values().map(Watch::len).sum()
    }

    /// The folders a location's watch holds, sorted.
    #[cfg(test)]
    fn watched(&self, id: &str) -> Vec<std::path::PathBuf> {
        let mut out: Vec<_> = self
            .by_location
            .get(id)
            .map(|w| w.0.dirs.lock().expect("watch").iter().cloned().collect())
            .unwrap_or_default();
        out.sort();
        out
    }

    /// Stop watching locations this device no longer has (removed from
    /// the registry) or has paused.
    fn drop_gone(&mut self, a: &Agent) {
        let keep: HashSet<String> = a
            .my_locations()
            .into_iter()
            .filter(|l| !drive_files::space::is_paused(&a.space, &l.id))
            .map(|l| l.id)
            .collect();
        self.by_location.retain(|id, _| keep.contains(id));
        self.refused.retain(|id, _| keep.contains(id));
    }

    /// Stop watching a location and forget any refusal: the next
    /// [`Watchers::add_new`] decides again (its ignore list changed).
    fn forget(&mut self, id: &str) {
        self.by_location.remove(id);
        self.refused.remove(id);
    }

    /// A watched location's folder watches brought in line with its index
    /// after a walk: a folder the walk found is watched (one made before
    /// its parent was), one it no longer keeps (gone, or left out by a
    /// `.driveignore`) let go.
    async fn sync(&mut self, a: &Agent, id: &str) {
        let Some(w) = self.by_location.get(id).filter(|_| PER_FOLDER) else {
            return;
        };
        let Some(dirs) = indexed_dirs(a, id).await else {
            return;
        };
        if let Err(e) = w.0.sync(&dirs) {
            self.by_location.remove(id);
            self.refused.insert(id.to_string(), Refused::TooBig);
            tracing::warn!(location.id = %id, error = %e, "a location's watch ran out of the system's watches; it is rescanned every ten minutes");
        }
    }

    /// Watch every local location of this device not watched yet. Only
    /// small locations on local disks are watched live (see
    /// `places::watch_refusal`), and only while all of them together stay
    /// within [`watch_budget`]; the others are rescanned every ten minutes.
    async fn add_new(&mut self, a: &Agent, tx: &mpsc::UnboundedSender<String>) {
        let new: Vec<_> = a
            .my_locations()
            .into_iter()
            .filter(|l| {
                l.storage.is_empty()
                    && !self.by_location.contains_key(&l.id)
                    && self.refused.get(&l.id) != Some(&Refused::ForGood)
            })
            .collect();
        for loc in new {
            if drive_files::space::is_paused(&a.space, &loc.id) {
                continue;
            }
            let dirs = a
                .index_db
                .meta(&loc.id)
                .await
                .ok()
                .flatten()
                .map(|m| m.dirs as usize);
            // The watches it would hold: each folder the walk kept, and
            // its root (the index counts only what the walk kept).
            let need = dirs.unwrap_or(0) + 1;
            let in_use = self.in_use();
            let refusal = match crate::places::watch_refusal(std::path::Path::new(&loc.path), dirs)
            {
                Some(why) => Some((
                    why,
                    dirs.map(|n| {
                        if n > crate::places::WATCH_MAX_DIRS {
                            Refused::TooBig
                        } else {
                            Refused::ForGood
                        }
                    }),
                )),
                None => self
                    .budget
                    .filter(|b| PER_FOLDER && in_use + need > *b)
                    .map(|b| {
                        (
                            format!("{need} folders, with {in_use} watched already, would pass {b} (a share of the system's watch limit)"),
                            Some(Refused::TooBig),
                        )
                    }),
            };
            if let Some((why, r)) = refusal {
                let was = self.refused.get(&loc.id).copied();
                if let Some(r) = r {
                    self.refused.insert(loc.id.clone(), r);
                }
                // Said once, not on every look at a big location.
                if was.is_none() {
                    tracing::info!(location.name = %loc.name, watch.skipped = %why, "a location is rescanned every ten minutes instead of watched");
                }
                continue;
            }
            if self.refused.remove(&loc.id).is_some() {
                tracing::info!(location.name = %loc.name, location.dirs = need - 1, "a location refused a watch is small enough now");
            }
            // Changes only under what the walk leaves out (the location's
            // ignores, `target/` and the like) change nothing it keeps,
            // and such folders are not watched.
            let ignores =
                drive_files::index::Ignores::with_defaults(&space::ignores(&a.space, &loc.id));
            let root = std::path::PathBuf::from(&loc.path);
            let started = Watch::start(root, ignores, loc.id.clone(), tx.clone());
            let started = match started {
                Ok(w) if PER_FOLDER => {
                    let listed = indexed_dirs(a, &loc.id).await.unwrap_or_default();
                    w.0.sync(&listed).map(|()| w)
                }
                r => r,
            };
            match started {
                Ok(w) => {
                    tracing::info!(location.name = %loc.name, watch.folders = w.len(), "a location is watched live");
                    self.by_location.insert(loc.id.clone(), w);
                }
                Err(e) if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) => {
                    self.refused.insert(loc.id.clone(), Refused::TooBig);
                    tracing::warn!(location.name = %loc.name, error = %e, "the system ran out of watches for a location; it is rescanned every ten minutes")
                }
                Err(e) => {
                    self.refused.insert(loc.id.clone(), Refused::ForGood);
                    tracing::warn!(location.name = %loc.name, error = %e, "a location cannot be watched; it is rescanned every ten minutes")
                }
            }
        }
    }
}

/// The folders of a location's index (relative paths), as its daemon
/// holds them.
async fn indexed_dirs(a: &Agent, id: &str) -> Option<Vec<String>> {
    a.index_db.db().await.ok()?.dirs(id).await.ok()
}

/// One location's live watch (see [`PER_FOLDER`]). Per folder, a folder
/// made in a watched one is watched as it appears, with what is already
/// in it, unless the walk leaves it out; one removed or moved away is let
/// go with everything under it.
struct Watch(Arc<WatchInner>);

struct WatchInner {
    watcher: std::sync::Mutex<notify::RecommendedWatcher>,
    /// The folders watched (the root alone when not [`PER_FOLDER`]).
    dirs: std::sync::Mutex<HashSet<std::path::PathBuf>>,
    root: std::path::PathBuf,
    ignores: drive_files::index::Ignores,
}

/// A folder a watch event says came or went.
enum Folder {
    Made(std::path::PathBuf),
    Gone(std::path::PathBuf),
}

impl Watch {
    /// Watch `root`: recursively, or (per folder) the root alone, its
    /// other folders added by [`WatchInner::sync`]. A change the walk
    /// would keep sends `id` on `changed`.
    fn start(
        root: std::path::PathBuf,
        ignores: drive_files::index::Ignores,
        id: String,
        changed: mpsc::UnboundedSender<String>,
    ) -> notify::Result<Watch> {
        let (folders_tx, folders) = std::sync::mpsc::channel::<Folder>();
        let (r, ig) = (root.clone(), ignores.clone());
        let mut watcher = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
            let Ok(e) = e else { return };
            if e.kind.is_access() || all_ignored(&r, &ig, &e.paths) {
                return;
            }
            if PER_FOLDER {
                for f in folders_of(&e) {
                    let _ = folders_tx.send(f);
                }
            }
            let _ = changed.send(id.clone());
        })?;
        let mode = if PER_FOLDER {
            notify::RecursiveMode::NonRecursive
        } else {
            notify::RecursiveMode::Recursive
        };
        watcher.watch(&root, mode)?;
        let inner = Arc::new(WatchInner {
            watcher: std::sync::Mutex::new(watcher),
            dirs: std::sync::Mutex::new(HashSet::from([root.clone()])),
            root,
            ignores,
        });
        if PER_FOLDER {
            // Not on the watcher's own thread: adding a watch waits on it.
            // Ends when the watch is dropped (its handler, and so the
            // sender, go with it).
            let weak = Arc::downgrade(&inner);
            std::thread::Builder::new()
                .name("drive-watch".into())
                .spawn(move || {
                    while let Ok(f) = folders.recv() {
                        let Some(w) = weak.upgrade() else { break };
                        match f {
                            Folder::Made(p) => {
                                if let Err(e) = w.watch_tree(&p) {
                                    tracing::warn!(watch.folder = %p.display(), error = %e, "a new folder could not be watched; the ten-minute rescan still finds its changes");
                                }
                            }
                            Folder::Gone(p) => w.unwatch_tree(&p),
                        }
                    }
                })
                .map_err(notify::Error::io)?;
        }
        Ok(Watch(inner))
    }

    fn len(&self) -> usize {
        self.0.dirs.lock().expect("watch").len()
    }
}

impl WatchInner {
    /// Watch `under` and the folders in it the walk keeps (nothing when
    /// it leaves `under` out).
    fn watch_tree(&self, under: &std::path::Path) -> notify::Result<usize> {
        let dirs = drive_files::index::kept_folders(&self.root, under, &self.ignores);
        self.watch_all(dirs)
    }

    /// Watch each of `dirs` not watched yet. One gone since it was listed
    /// is passed over (its parent's watch saw it go); running out of the
    /// system's watches stops.
    fn watch_all(
        &self,
        dirs: impl IntoIterator<Item = std::path::PathBuf>,
    ) -> notify::Result<usize> {
        let mut w = self.watcher.lock().expect("watch");
        let mut held = self.dirs.lock().expect("watch");
        let mut added = 0;
        for d in dirs {
            if held.contains(&d) {
                continue;
            }
            match w.watch(&d, notify::RecursiveMode::NonRecursive) {
                Ok(()) => {
                    held.insert(d);
                    added += 1;
                }
                Err(e) if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) => return Err(e),
                Err(_) => {}
            }
        }
        Ok(added)
    }

    /// Let go of `gone` and every folder watched under it (not the root).
    fn unwatch_tree(&self, gone: &std::path::Path) {
        let mut w = self.watcher.lock().expect("watch");
        let mut held = self.dirs.lock().expect("watch");
        if gone == self.root || !held.contains(gone) {
            return;
        }
        let under: Vec<_> = held
            .iter()
            .filter(|p| p.starts_with(gone))
            .cloned()
            .collect();
        for p in under {
            let _ = w.unwatch(&p);
            held.remove(&p);
        }
    }

    /// Watch the index's folders (`dirs`, relative to the root) and let
    /// go of watched ones the walk no longer keeps. One watched but not
    /// in the index that the walk would keep (made since the walk) stays.
    fn sync(&self, dirs: &[String]) -> notify::Result<()> {
        let want: HashSet<std::path::PathBuf> = std::iter::once(self.root.clone())
            .chain(dirs.iter().map(|d| self.root.join(d)))
            .collect();
        let extra: Vec<_> = self
            .dirs
            .lock()
            .expect("watch")
            .iter()
            .filter(|p| !want.contains(*p))
            .cloned()
            .collect();
        for p in extra {
            if !p.is_dir() || !drive_files::index::kept_here(&self.root, &p, &self.ignores) {
                self.unwatch_tree(&p);
            }
        }
        self.watch_all(want).map(|_| ())
    }
}

/// The folders a watch event says came (made, or moved in) or went
/// (removed, or moved away). A path that is no folder now and was none
/// watched comes to nothing in [`WatchInner::unwatch_tree`].
fn folders_of(e: &notify::Event) -> Vec<Folder> {
    use notify::EventKind;
    let renamed = matches!(
        e.kind,
        EventKind::Modify(notify::event::ModifyKind::Name(_))
    );
    let (made, gone) = (
        renamed || matches!(e.kind, EventKind::Create(_)),
        renamed || matches!(e.kind, EventKind::Remove(_)),
    );
    e.paths
        .iter()
        .filter_map(|p| {
            if p.is_dir() {
                made.then(|| Folder::Made(p.clone()))
            } else {
                gone.then(|| Folder::Gone(p.clone()))
            }
        })
        .collect()
}

/// Whether every path of a watch event is one the walk leaves out (an
/// event naming none, or a path outside the root, is not).
fn all_ignored(
    root: &std::path::Path,
    ignores: &drive_files::index::Ignores,
    paths: &[std::path::PathBuf],
) -> bool {
    !paths.is_empty()
        && paths.iter().all(|p| {
            p.strip_prefix(root)
                .ok()
                .and_then(|r| r.to_str())
                .is_some_and(|r| ignores.ignored(&r.replace('\\', "/"), p.is_dir()))
        })
}

/// The folders and files this device is to keep.
fn asked_to_keep(a: &Agent) -> (Vec<String>, Vec<String>) {
    let me = a.device_id();
    (space::active(&a.space, &me), space::pins(&a.space, &me))
}

/// This device's locations' ignore lists, by location id.
fn my_ignores(a: &Agent) -> HashMap<String, Vec<String>> {
    a.my_locations()
        .into_iter()
        .map(|l| {
            let ig = space::ignores(&a.space, &l.id);
            (l.id, ig)
        })
        .collect()
}

/// Locations whose ignore list is not what it was: each is walked again
/// (what is now ignored leaves its index, what no longer is comes back).
fn ignores_changed(
    was: &HashMap<String, Vec<String>>,
    now: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut out: Vec<String> = now
        .iter()
        .filter(|(id, ig)| was.get(*id).is_some_and(|w| w != *ig))
        .map(|(id, _)| id.clone())
        .collect();
    out.sort();
    out
}

/// Hash what share links show and this device's media ahead of the node's
/// first ask, a pass every ten minutes and when a link is made (the index
/// lock held, as other whole-location readers do), and once a day let go
/// of served files that are gone. Nothing when the device doesn't serve
/// files over iroh.
async fn serve_ahead(a: Arc<Agent>, indexing: Arc<tokio::sync::Mutex<()>>) {
    const EVERY: Duration = Duration::from_secs(600);
    const PRUNE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
    // After the first index pass has had its start.
    tokio::time::sleep(Duration::from_secs(120)).await;
    let mut last_prune: Option<tokio::time::Instant> = None;
    loop {
        if last_prune.is_none_or(|t| t.elapsed() >= PRUNE_EVERY) {
            last_prune = Some(tokio::time::Instant::now());
            let p = a.prune_served().await;
            if p.paths > 0 || p.lines > 0 {
                tracing::info!(
                    transfer.pruned_paths = p.paths,
                    transfer.pruned_lines = p.lines,
                    "served files that are gone were let go"
                );
            }
        }
        // Hashing ahead writes the served files' outboards: not on a
        // full disk (a fetch still hashes what it serves).
        if drive_files::room::allows(&a.dir, "hash-ahead") {
            let _pass = indexing.lock().await;
            let got = a.hash_ahead(50).await;
            if got.files > 0 || got.failed > 0 {
                tracing::info!(
                    transfer.ahead_files = got.files,
                    transfer.ahead_bytes = got.bytes,
                    transfer.ahead_failed = got.failed,
                    "files hashed ahead for serving"
                );
            }
            if got.more {
                continue;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(EVERY) => {}
            _ = a.hash_soon.notified() => {}
        }
    }
}

#[cfg(test)]
mod busy_tests {
    use super::*;

    #[tokio::test]
    async fn a_pass_that_panics_frees_its_claim() {
        let busy = Busy::default();
        let claim = busy.claim().expect("free at first");
        assert!(busy.claim().is_none(), "one pass at a time");
        let r = tokio::spawn(async move {
            let _busy = claim;
            panic!("a pass failed");
        })
        .await;
        assert!(r.is_err());
        assert!(busy.claim().is_some(), "the next pass may run");
    }

    /// drive#29: a location added while the agent runs has no index yet,
    /// so it is not watched then; once it is indexed, it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_location_is_watched_once_it_is_indexed() {
        let (url, _node_dir) = crate::adopt::tests::node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = crate::adopt::tests::device(&url, dir.path(), "studio", "Studio PC").await;
        std::fs::write(disk.path().join("take.wav"), b"RIFF").unwrap();
        let (tx, mut changed) = mpsc::unbounded_channel::<String>();
        let mut watchers = Watchers::default();

        let loc = a.add_location("Takes", disk.path()).unwrap();
        watchers.add_new(&a, &tx).await;
        assert!(
            watchers.by_location.is_empty(),
            "not indexed yet: not watched"
        );
        assert!(watchers.refused.is_empty(), "and asked again later");

        a.index_location(&loc).await.unwrap();
        watchers.add_new(&a, &tx).await;
        assert!(
            watchers.by_location.contains_key(&loc.id),
            "indexed: watched"
        );

        std::fs::write(disk.path().join("take 2.wav"), b"RIFF").unwrap();
        let got = tokio::time::timeout(Duration::from_secs(10), changed.recv()).await;
        assert_eq!(got.ok().flatten(), Some(loc.id), "a change is seen live");
    }

    /// A location refused a watch for its size is decided again from its
    /// index (an ignore list made it small); one refused for good stays
    /// refused until its ignore list changes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_is_decided_again() {
        let (url, _node_dir) = crate::adopt::tests::node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = crate::adopt::tests::device(&url, dir.path(), "nas", "NAS").await;
        std::fs::write(disk.path().join("keep.txt"), b"k").unwrap();
        let loc = a.add_location("k8s", disk.path()).unwrap();
        a.index_location(&loc).await.unwrap();
        let (tx, _changed) = mpsc::unbounded_channel::<String>();
        let mut watchers = Watchers::default();

        // Refused when it had too many folders; its index is small now.
        watchers.refused.insert(loc.id.clone(), Refused::TooBig);
        watchers.add_new(&a, &tx).await;
        assert!(watchers.by_location.contains_key(&loc.id), "watched now");
        assert!(watchers.refused.is_empty());

        // A failed watch is not tried on every change ...
        watchers.by_location.clear();
        watchers.refused.insert(loc.id.clone(), Refused::ForGood);
        watchers.add_new(&a, &tx).await;
        assert!(watchers.by_location.is_empty(), "still refused");
        // ... but its ignore list changing asks again.
        watchers.forget(&loc.id);
        watchers.add_new(&a, &tx).await;
        assert!(watchers.by_location.contains_key(&loc.id));
        assert!(watchers.refused.is_empty());
    }

    #[test]
    fn ignore_lists_that_changed() {
        let was: HashMap<String, Vec<String>> =
            [("a".into(), vec![]), ("b".into(), vec!["/x/".into()])].into();
        let mut now = was.clone();
        assert!(ignores_changed(&was, &now).is_empty());
        now.insert("b".into(), vec![]);
        now.insert("c".into(), vec!["/y/".into()]);
        assert_eq!(
            ignores_changed(&was, &now),
            ["b"],
            "a new location is walked anyway"
        );
    }

    /// Changes under an ignored folder (or `target/`) are dropped; others
    /// still reach the reindex.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_drops_changes_under_ignored_folders() {
        let (url, _node_dir) = crate::adopt::tests::node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = crate::adopt::tests::device(&url, dir.path(), "nas", "NAS").await;
        let root = disk.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("backups/2026")).unwrap();
        std::fs::create_dir_all(root.join("crate/target")).unwrap();
        std::fs::write(root.join("keep.txt"), b"k").unwrap();
        let loc = a.add_location("k8s", &root).unwrap();
        space::set_ignored(&a.space, &loc.id, "/backups/", true).unwrap();
        a.commit_space();
        a.index_location(&loc).await.unwrap();
        assert!(a.index_entry(&loc.id, "backups").await.is_none());

        let ig = drive_files::index::Ignores::with_defaults(&space::ignores(&a.space, &loc.id));
        let under = |p: &str| vec![root.join(p)];
        assert!(all_ignored(&root, &ig, &under("backups/2026/x")));
        assert!(all_ignored(&root, &ig, &under("crate/target/debug")));
        assert!(!all_ignored(&root, &ig, &under("keep.txt")));
        assert!(!all_ignored(&root, &ig, &[]));
        assert!(!all_ignored(
            &root,
            &ig,
            &[root.join("backups/a"), root.join("keep.txt")]
        ));

        let (tx, mut changed) = mpsc::unbounded_channel::<String>();
        let mut watchers = Watchers::default();
        watchers.add_new(&a, &tx).await;
        assert!(watchers.by_location.contains_key(&loc.id));
        std::fs::write(root.join("backups/2026/dump.tar"), b"big").unwrap();
        std::fs::write(root.join("crate/target/out.o"), b"o").unwrap();
        let quiet = tokio::time::timeout(Duration::from_secs(2), changed.recv()).await;
        assert!(quiet.is_err(), "nothing under ignored folders is seen");
        std::fs::write(root.join("new.txt"), b"n").unwrap();
        let got = tokio::time::timeout(Duration::from_secs(10), changed.recv()).await;
        assert_eq!(got.ok().flatten(), Some(loc.id), "the rest still is");
    }

    /// Waits up to ten seconds for `ok` on a location's watched folders.
    async fn watched_until(
        watchers: &Watchers,
        id: &str,
        ok: impl Fn(&[std::path::PathBuf]) -> bool,
    ) -> Vec<std::path::PathBuf> {
        for _ in 0..100 {
            let now = watchers.watched(id);
            if ok(&now) {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        watchers.watched(id)
    }

    /// Per folder (Linux): only the folders the walk keeps are watched,
    /// not an ignored subtree (270k folders of backups would exhaust the
    /// system's watches); a folder made in a kept one is watched as it
    /// appears, one made in an ignored one or ignored itself is not, and
    /// one removed is let go.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_holds_only_the_folders_the_walk_keeps() {
        let (url, _node_dir) = crate::adopt::tests::node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = crate::adopt::tests::device(&url, dir.path(), "nas", "NAS").await;
        let root = disk.path().canonicalize().unwrap();
        for d in [
            "keep/a/b",
            "backups/2026/x",
            "crate/target/debug",
            ".hidden/in",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("keep/take.wav"), b"RIFF").unwrap();
        let loc = a.add_location("k8s", &root).unwrap();
        space::set_ignored(&a.space, &loc.id, "/backups/", true).unwrap();
        a.commit_space();
        a.index_location(&loc).await.unwrap();
        let (tx, _changed) = mpsc::unbounded_channel::<String>();
        let mut watchers = Watchers::default();
        watchers.add_new(&a, &tx).await;
        let at = |p: &[&str]| -> Vec<std::path::PathBuf> {
            let mut v: Vec<_> = p.iter().map(|p| root.join(p)).collect();
            v.sort();
            v
        };
        assert_eq!(
            watchers.watched(&loc.id),
            at(&["", "crate", "keep", "keep/a", "keep/a/b"]),
            "kept folders only"
        );
        assert_eq!(
            watchers.in_use(),
            5,
            "what the size check counted, and the root"
        );

        // Ignored ones first: the watch's events are handled in order.
        std::fs::create_dir_all(root.join("backups/2026/more")).unwrap();
        std::fs::create_dir_all(root.join("keep/target/debug")).unwrap();
        std::fs::create_dir_all(root.join("keep/.secret")).unwrap();
        std::fs::create_dir_all(root.join("keep/new/deeper")).unwrap();
        let got = watched_until(&watchers, &loc.id, |w| {
            w.contains(&root.join("keep/new/deeper"))
        })
        .await;
        assert_eq!(
            got,
            at(&[
                "",
                "crate",
                "keep",
                "keep/a",
                "keep/a/b",
                "keep/new",
                "keep/new/deeper"
            ]),
            "a kept folder made is watched, with what is in it; ignored ones are not"
        );

        std::fs::remove_dir_all(root.join("keep/new")).unwrap();
        let got = watched_until(&watchers, &loc.id, |w| !w.contains(&root.join("keep/new"))).await;
        assert_eq!(
            got,
            at(&["", "crate", "keep", "keep/a", "keep/a/b"]),
            "a removed folder is let go"
        );

        // Its ignore list changes: walked again and watched anew.
        space::set_ignored(&a.space, &loc.id, "/keep/a/", true).unwrap();
        a.commit_space();
        a.index_location(&loc).await.unwrap();
        watchers.forget(&loc.id);
        watchers.add_new(&a, &tx).await;
        assert_eq!(watchers.watched(&loc.id), at(&["", "crate", "keep"]));

        // A folder the walk finds that the watch missed is watched after it.
        std::fs::create_dir_all(root.join("crate/src")).unwrap();
        watched_until(&watchers, &loc.id, |w| w.contains(&root.join("crate/src"))).await;
        watchers.by_location[&loc.id]
            .0
            .unwatch_tree(&root.join("crate/src"));
        a.index_location(&loc).await.unwrap();
        watchers.sync(&a, &loc.id).await;
        assert!(watchers.watched(&loc.id).contains(&root.join("crate/src")));
    }

    /// The live watches together stay within a share of the system's
    /// limit: a location that would pass it is refused as too big, and
    /// decided again later.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_past_its_share_of_the_system_limit_is_refused() {
        let (url, _node_dir) = crate::adopt::tests::node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = crate::adopt::tests::device(&url, dir.path(), "nas", "NAS").await;
        for d in ["a", "b", "c"] {
            std::fs::create_dir_all(disk.path().join(d)).unwrap();
        }
        let loc = a.add_location("k8s", disk.path()).unwrap();
        a.index_location(&loc).await.unwrap();
        let (tx, _changed) = mpsc::unbounded_channel::<String>();
        let mut watchers = Watchers {
            budget: Some(3),
            ..Watchers::default()
        };
        watchers.add_new(&a, &tx).await;
        assert!(watchers.by_location.is_empty(), "4 watches would pass 3");
        assert_eq!(watchers.refused.get(&loc.id), Some(&Refused::TooBig));

        watchers.budget = Some(4);
        watchers.add_new(&a, &tx).await;
        assert!(watchers.by_location.contains_key(&loc.id), "decided again");
        assert_eq!(watchers.in_use(), 4);
        assert!(watch_budget().is_some_and(|b| b > 0), "read from /proc");
    }
}
