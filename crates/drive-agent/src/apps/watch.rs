//! Watching a file for new versions, so an engine can reload: this
//! device's own file by its size and time (checked every second), a Drive
//! tree file by its content hash in the tree (every second), another
//! computer's file by asking that computer (every few seconds, which
//! hashes it there only when its size or time changed). That computer
//! going off, and coming back, is said once each.

use std::sync::Arc;
use std::time::Duration;

use drive_local::proto::Event;

use super::resolve::Source;
use super::{Apps, ConnCtx};

const LOCAL_EVERY: Duration = Duration::from_secs(1);
const REMOTE_EVERY: Duration = Duration::from_secs(5);
/// A watch is answered within this, whatever the file's computer does.
const ANSWER_WITHIN: Duration = Duration::from_secs(2);

/// What a version of the file is, as far as can be told cheaply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Version {
    Stat {
        size: u64,
        mtime: i64,
    },
    Hash {
        size: u64,
        hash: String,
    },
    Gone,
    /// Not reachable now (its computer is off): no news.
    Unknown,
}

fn stat(path: &std::path::Path) -> Version {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() => Version::Stat {
            size: m.len(),
            mtime: m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as i64),
        },
        _ => Version::Gone,
    }
}

/// The version of `target` now.
pub async fn version(apps: &Apps, target: &str) -> Version {
    let src = match apps.resolve(target).await {
        Ok(s) => s,
        Err(_) => return Version::Gone,
    };
    match src {
        Source::Local { path, .. } => stat(&path),
        Source::Tree { hash, size } => Version::Hash { size, hash },
        Source::Content { hash } => Version::Hash { size: 0, hash },
        Source::Remote { device, ask, .. } => match apps.ask(&device, &ask).await {
            Ok((_, a)) => match a.hash {
                Some(hash) => Version::Hash { size: a.size, hash },
                None => Version::Gone,
            },
            Err(_) => Version::Unknown,
        },
    }
}

pub(crate) async fn start(c: Arc<ConnCtx>, id: u64, target: String) {
    let apps = c.apps.clone();
    let src = match apps.resolve(&target).await {
        Ok(s) => s,
        Err(e) => return c.answer(id, Err(e)),
    };
    let (every, device) = match src {
        Source::Remote { device_name, .. } => (REMOTE_EVERY, device_name),
        _ => (LOCAL_EVERY, String::new()),
    };
    let c2 = c.clone();
    let task = tokio::spawn(async move {
        let named = target;
        let mut look = Box::pin(version(&c2.apps, &named));
        // Answered once it is known what the file is now, so no change
        // after that is missed; but a computer slow to say (or off) does
        // not keep the app waiting.
        let first = tokio::time::timeout(ANSWER_WITHIN, &mut look).await;
        c2.answer(id, Ok(serde_json::json!({ "watch": id })));
        let mut now = match first {
            Ok(v) => v,
            Err(_) => look.await,
        };
        // The last version known, kept while its computer is off.
        let mut seen = now.clone();
        let mut off = false;
        loop {
            let (watch, target) = (id, named.clone());
            if (now == Version::Unknown) != off && !device.is_empty() {
                off = !off;
                let (target, device) = (target.clone(), device.clone());
                c2.event(if off {
                    Event::Unreachable {
                        watch,
                        target,
                        device,
                    }
                } else {
                    Event::Reachable {
                        watch,
                        target,
                        device,
                    }
                });
            }
            if now != Version::Unknown && now != seen {
                let before = std::mem::replace(&mut seen, now);
                match &seen {
                    _ if before == Version::Unknown => {}
                    Version::Gone => c2.event(Event::Gone { watch, target }),
                    Version::Stat { size, .. } => c2.event(Event::Changed {
                        watch,
                        target,
                        size: *size,
                        hash: None,
                    }),
                    Version::Hash { size, hash } => c2.event(Event::Changed {
                        watch,
                        target,
                        size: *size,
                        hash: Some(hash.clone()),
                    }),
                    Version::Unknown => {}
                }
            }
            tokio::time::sleep(every).await;
            now = version(&c2.apps, &named).await;
        }
    });
    c.tasks
        .lock()
        .expect("tasks")
        .insert(id, task.abort_handle());
}
