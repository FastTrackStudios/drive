//! The always-running part of a device whose files stay home
//! ([`crate::stay_home`]): it indexes its folders, streams from them and
//! makes their small pictures and waveforms. Nothing [`super::serve`] does
//! beyond that runs here, and what is asked beyond it is refused.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use drive_files::projects;
use drive_native::Event;
use tokio::sync::{Mutex, mpsc};

use super::{Busy, Watchers, ignores_changed, index_new, my_ignores, serve_ahead};
use crate::agent::Agent;
use crate::stay_home::{ASK_AGAIN, KINDS, STAYS};

/// Run until the process stops.
pub async fn serve(a: Arc<Agent>) {
    let Some(home) = a.home.clone() else { return };
    let mut events = a.drive.events();
    let checking = Busy::default();
    // (It connected before anybody listened here.)
    home.doubt();
    check(&a, &checking);
    let (space, me) = {
        let c = a.cfg.lock().expect("cfg");
        (c.space.clone(), c.device_id.clone())
    };
    a.drive.register_agent_as(&space, &me, &a.capabilities());
    crate::session::watch(&a);
    tokio::spawn(crate::session::keep(a.clone()));
    // No protocol but the files: other devices have nothing to ask here.
    match a.start_transfer(Vec::new()).await {
        Ok(()) => {
            tokio::spawn(crate::vouch::keep(a.clone()));
        }
        Err(e) => tracing::warn!(error = %e, "files are not streamed over iroh"),
    }
    a.publish_capabilities();

    let indexing = Arc::new(Mutex::new(()));
    tokio::spawn(serve_ahead(a.clone(), indexing.clone()));
    let (fresh_tx, mut fresh) = mpsc::unbounded_channel::<String>();
    let (changed_tx, mut changed) = mpsc::unbounded_channel::<String>();
    let mut watchers = Watchers::new();
    let mut ignored = my_ignores(&a);
    let mut links = projects::all_shares(&a.space);
    // The locations to walk, and from when on.
    let mut due: std::collections::HashMap<String, tokio::time::Instant> = Default::default();
    let mut known: HashSet<String> = HashSet::new();
    let backfilling = Busy::default();
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut last_full: Option<tokio::time::Instant> = None;
    let snapshot = drive_native::copy_path(&a.dir.join("state/docs"), &a.space_id);
    let mut limits = crate::telemetry::ProviderLimits::default();
    limits.check(&snapshot);
    let mut last_said = tokio::time::Instant::now();
    let mut last_backfill = tokio::time::Instant::now() - Duration::from_secs(540);
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Ok(Event::Fetch { req, .. }) => a.drive.fetched(req, Err(STAYS.into())),
                Ok(Event::Sidecars { req, location, path, kinds, force }) => {
                    if !home.trusted() {
                        a.drive.fetched(req, Err("not answering until the node has been checked".into()));
                        continue;
                    }
                    let a = a.clone();
                    tokio::spawn(async move {
                        let remake = crate::sidecars::Remake::forced(force);
                        let r = a.answer_sidecars(&location, &path, &kinds, remake).await;
                        a.drive.fetched(req, r);
                    });
                }
                Ok(Event::Browse { req, ask }) => {
                    let a = a.clone();
                    tokio::spawn(async move {
                        let r = a.answer_browse(ask).await;
                        a.drive.browsed(req, r);
                    });
                }
                // Nothing is answered on a connection until its node has
                // been asked; what came between was after this event.
                Ok(Event::Online(on)) => {
                    home.doubt();
                    if on {
                        check(&a, &checking);
                    }
                }
                // One of those may be among what was missed.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    home.doubt();
                    check(&a, &checking);
                }
                Ok(Event::Changed(doc)) if doc == a.space_id => {
                    a.mark_home();
                    watchers.drop_gone(&a);
                    let now = my_ignores(&a);
                    for id in ignores_changed(&ignored, &now) {
                        watchers.forget(&id);
                        due.insert(id, tokio::time::Instant::now() + Duration::from_secs(2));
                    }
                    ignored = now;
                    let shares = projects::all_shares(&a.space);
                    if shares != links {
                        links = shares;
                        a.hash_soon.notify_one();
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            },
            Some(id) = fresh.recv() => {
                watchers.sync(&a, &id).await;
                watchers.add_new(&a, &changed_tx).await;
            }
            Some(id) = changed.recv() => {
                due.insert(id, tokio::time::Instant::now() + Duration::from_secs(5));
            }
            _ = tick.tick() => {
                if !home.trusted() {
                    check(&a, &checking);
                    continue;
                }
                let now = tokio::time::Instant::now();
                let locations = a.my_locations();
                let full = last_full.is_none_or(|t| now - t > Duration::from_secs(600));
                if full {
                    last_full = Some(now);
                }
                let ids: HashSet<String> = locations.iter().map(|l| l.id.clone()).collect();
                for id in known.difference(&ids) {
                    a.forget_index(id);
                }
                for loc in locations {
                    let late = due.get(&loc.id).is_some_and(|t| *t <= now);
                    if !(full || late || !known.contains(&loc.id)) {
                        continue;
                    }
                    due.remove(&loc.id);
                    let (a, indexing, fresh) = (a.clone(), indexing.clone(), fresh_tx.clone());
                    tokio::spawn(async move { index_new(&a, &indexing, &fresh, &loc).await });
                }
                known = ids;
                if now - last_backfill > Duration::from_secs(600)
                    && let Some(busy) = backfilling.claim()
                {
                    last_backfill = now;
                    let (a, indexing) = (a.clone(), indexing.clone());
                    tokio::spawn(async move {
                        let _busy = busy;
                        if drive_files::room::allows(&a.dir, "sidecars") {
                            let _pass = indexing.lock().await;
                            a.backfill_sidecars(&KINDS, false, 200).await;
                        }
                    });
                }
                if now - last_said > Duration::from_secs(30) {
                    last_said = now;
                    limits.check(&snapshot);
                    a.announce();
                    a.publish_endpoint();
                }
            }
        }
    }
}

/// Ask the node on this connection, one question at a time; the loop asks
/// again until it answers well.
fn check(a: &Arc<Agent>, checking: &Busy) {
    let Some(busy) = checking.claim().filter(|_| a.drive.is_online()) else {
        return;
    };
    let a = a.clone();
    tokio::spawn(async move {
        let _busy = busy;
        match a.check_node().await {
            Ok(()) => a.announce(),
            Err(e) => {
                tracing::warn!(error = %e, "nothing is shown until the node knows what stays here");
                tokio::time::sleep(ASK_AGAIN).await;
            }
        }
    });
}
