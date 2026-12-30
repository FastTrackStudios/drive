//! How many reads by content address came without a sign-in and were
//! answered all the same: what stops working once every address is for
//! people who are signed in. By day, route and app, never by address, file
//! or person (`GET /status`, `open_reads`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::http::{HeaderMap, header};
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::store::Store;

/// How often the counts are written down.
const EVERY: Duration = Duration::from_secs(60);

/// How many apps are told apart in a day. Anybody can call an app anything;
/// past these it is `other`.
const APPS: usize = 40;

/// How many reads are looked into at once.
const ASKING: usize = 16;

/// The app of the reads nobody could look into ([`ASKING`] others were at it,
/// or the issuer did not answer): they may have been signed in. No program's name has a space in it.
const SKIPPED: &str = "not looked into";

/// The reads of one day by one app at one route.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub(crate) struct Kind {
    /// Days since 1970, UTC.
    pub(crate) day: i64,
    /// `blobs` or `sidecar`.
    pub(crate) route: String,
    /// `drive-agent/26.12.18`, `browser`, …
    pub(crate) app: String,
    /// It showed a sign-in, which is not good (any more).
    pub(crate) stale: bool,
}

impl Kind {
    /// A read of `path`, today.
    pub(crate) fn of(path: &str, headers: &HeaderMap) -> Kind {
        let route = path.trim_start_matches('/').split('/').next();
        Kind {
            day: today(),
            route: route.unwrap_or_default().into(),
            app: app_of(headers),
            stale: crate::auth::bearer(headers).is_some(),
        }
    }
}

/// One line of [`Kind`]s as it is told.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Count {
    #[serde(flatten)]
    pub(crate) kind: Kind,
    pub(crate) reads: i64,
}

#[derive(Clone)]
pub(crate) struct Counts {
    store: Arc<Store>,
    pending: Arc<Mutex<Pending>>,
    asking: Arc<Semaphore>,
}

#[derive(Default)]
struct Pending {
    reads: HashMap<Kind, i64>,
    /// The apps told apart on `day`.
    day: i64,
    apps: HashSet<String>,
}

impl Pending {
    /// One more; whether it is the first since the last write.
    fn add(&mut self, mut kind: Kind) -> bool {
        if self.day != kind.day {
            self.day = kind.day;
            self.apps.clear();
        }
        if kind.app != SKIPPED && !self.apps.contains(&kind.app) {
            if self.apps.len() < APPS {
                self.apps.insert(kind.app.clone());
            } else {
                kind.app = "other".into();
            }
        }
        let first = self.reads.is_empty();
        *self.reads.entry(kind).or_default() += 1;
        first
    }
}

impl Counts {
    pub(crate) fn new(store: Arc<Store>) -> Counts {
        Counts {
            store,
            pending: Arc::default(),
            asking: Arc::new(Semaphore::new(ASKING)),
        }
    }

    /// To find out whose read it was; `None` when enough are at that.
    pub(crate) fn turn(&self) -> Option<OwnedSemaphorePermit> {
        self.asking.clone().try_acquire_owned().ok()
    }

    /// One more read.
    pub(crate) fn add(&self, kind: Kind) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let first = pending.add(kind);
        drop(pending);
        if first {
            let counts = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(EVERY).await;
                counts.write().await;
            });
        }
    }

    /// One more read nobody could look into: while there are any, a count of
    /// none says nothing.
    pub(crate) fn skipped(&self, kind: Kind) {
        self.add(Kind {
            app: SKIPPED.into(),
            stale: false,
            ..kind
        });
    }

    /// Wait until every read so far is looked into.
    #[cfg(test)]
    pub(crate) async fn settled(&self) {
        let all = self.asking.acquire_many(ASKING as u32).await;
        drop(all.expect("open"));
    }

    /// Write down what came since the last time.
    pub(crate) async fn write(&self) {
        let new = {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut pending.reads)
        };
        if let Err(e) = self.store.add_open_reads(&new, today()).await {
            tracing::warn!(error = %e, "the reads without a sign-in could not be counted");
        }
    }
}

fn today() -> i64 {
    drive_files::now_ms().div_euclid(24 * 60 * 60 * 1000)
}

/// What asked, as its `User-Agent` says: our own programs with their
/// version, a browser as one, anything else by its name alone.
fn app_of(headers: &HeaderMap) -> String {
    let said = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let first = said.split_whitespace().next().unwrap_or_default();
    let (name, version) = first.split_once('/').unwrap_or((first, ""));
    let plain = |s: &str| {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .take(32)
            .collect::<String>()
    };
    match plain(name) {
        name if name.is_empty() => "unnamed".into(),
        name if name == "Mozilla" => "browser".into(),
        name if name.starts_with("drive") => format!("{name}/{}", plain(version)),
        name => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn made_up_names_fill_a_day_only_so_far() {
        let mut p = Pending::default();
        let kind = |day, app: String| Kind {
            day,
            route: "blobs".into(),
            app,
            stale: false,
        };
        for n in 0..3 * APPS {
            p.add(kind(1, format!("a{n}")));
            // Written down meanwhile: the day goes on.
            if n % 50 == 0 {
                p.reads.clear();
            }
        }
        assert_eq!(p.apps.len(), APPS);
        assert!(p.reads.keys().all(|k| k.app == "other"));
        // The reads not looked into are told however many apps there are.
        p.add(kind(1, SKIPPED.into()));
        assert_eq!(p.reads[&kind(1, SKIPPED.into())], 1);
        p.add(kind(2, "drive-app/1".into()));
        assert_eq!(p.reads[&kind(2, "drive-app/1".into())], 1);
    }

    #[test]
    fn our_programs_are_told_apart_and_the_rest_by_name() {
        for (said, app) in [
            ("drive-agent/26.12.19", "drive-agent/26.12.19"),
            ("drive-app/26.12.19 (ios)", "drive-app/26.12.19"),
            ("Mozilla/5.0 (iPhone) Safari/605.1", "browser"),
            ("curl/8.9.1", "curl"),
            ("<script>/x", "script"),
            ("", "unnamed"),
        ] {
            let headers = HeaderMap::from_iter([(header::USER_AGENT, said.parse().unwrap())]);
            assert_eq!(app_of(&headers), app);
        }
        assert_eq!(app_of(&HeaderMap::new()), "unnamed");
    }
}
