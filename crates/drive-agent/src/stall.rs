//! Work on a filesystem that may never answer: a folder on a network
//! share (NFS, SMB) whose server stops answering leaves the walking
//! thread in the kernel for good, and nothing can cancel it. The pass
//! that waits on it holds the agent's indexing lock, so placement,
//! sidecars, the views and the rules all waited behind it too (a mount
//! wedged for a day on `/mnt/starcommand`).
//!
//! [`unless_stalled`] gives up on such work once it has made no
//! progress for a while, so the caller lets go of its locks; the stuck
//! thread is left to finish, or not, on its own. [`InFlight`] keeps a
//! second one from being started on the same folder meanwhile, so a
//! share that stays down costs one stuck thread, not one per pass.

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How far a piece of work has come: bumped by the work (from any
/// thread), read by [`unless_stalled`].
#[derive(Clone)]
pub struct Progress {
    start: Instant,
    /// Milliseconds after `start` of the last bump.
    last: Arc<AtomicU64>,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            last: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl Progress {
    /// The work moved on.
    pub fn bump(&self) {
        let now = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last.fetch_max(now, Ordering::Relaxed);
    }

    /// How long since the work last moved on (or began).
    fn idle(&self) -> Duration {
        let last = Duration::from_millis(self.last.load(Ordering::Relaxed));
        self.start.elapsed().saturating_sub(last)
    }
}

/// `work`'s output, or `None` once `progress` has not moved for `stall`.
/// `work` is dropped then: what it awaits must be safe to drop (a
/// `spawn_blocking` handle is: the thread runs on, detached).
pub async fn unless_stalled<T>(
    work: impl Future<Output = T>,
    progress: &Progress,
    stall: Duration,
) -> Option<T> {
    let watch = async {
        let every = (stall / 8).max(Duration::from_millis(10));
        loop {
            tokio::time::sleep(every).await;
            if progress.idle() >= stall {
                return;
            }
        }
    };
    tokio::select! {
        out = work => Some(out),
        () = watch => None,
    }
}

/// The keys (location ids) with work still running, given up on or not.
#[derive(Clone, Default)]
pub struct InFlight(Arc<Mutex<HashSet<String>>>);

/// One key's work, running: the key is free again when this is dropped
/// (the work ended, or its thread panicked).
pub struct Running {
    set: InFlight,
    key: String,
}

impl InFlight {
    /// Claim `key`; `None` while earlier work on it still runs.
    pub fn start(&self, key: &str) -> Option<Running> {
        self.0
            .lock()
            .expect("in flight")
            .insert(key.to_string())
            .then(|| Running {
                set: self.clone(),
                key: key.to_string(),
            })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.set.0.lock().expect("in flight").remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn work_that_never_moves_is_given_up() {
        let progress = Progress::default();
        let out = unless_stalled(
            std::future::pending::<()>(),
            &progress,
            Duration::from_millis(80),
        )
        .await;
        assert!(out.is_none());
    }

    #[tokio::test]
    async fn slow_work_that_keeps_moving_is_waited_for() {
        let progress = Progress::default();
        let p = progress.clone();
        // Takes five times the stall, moving on every fifth of it.
        let work = async move {
            for _ in 0..25 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                p.bump();
            }
            7
        };
        let out = unless_stalled(work, &progress, Duration::from_millis(100)).await;
        assert_eq!(out, Some(7));
    }

    #[tokio::test]
    async fn a_blocking_thread_stuck_for_good_does_not_hold_the_caller() {
        // A thread stuck in the kernel, as on an NFS server that stopped
        // answering: it holds its claim until it ends.
        let flights = InFlight::default();
        let claim = flights.start("loc").expect("free");
        let (release, stuck) = std::sync::mpsc::channel::<()>();
        let progress = Progress::default();
        let work = tokio::task::spawn_blocking(move || {
            let _claim = claim;
            let _ = stuck.recv();
        });
        let out = unless_stalled(work, &progress, Duration::from_millis(60)).await;
        assert!(out.is_none(), "given up on");
        // The next pass is refused while that thread is still stuck ...
        assert!(flights.start("loc").is_none());
        assert!(flights.start("other").is_some(), "other folders go on");
        // ... and allowed once it ends.
        release.send(()).expect("stuck thread");
        let deadline = Instant::now() + Duration::from_secs(5);
        while flights.start("loc").is_none() {
            assert!(Instant::now() < deadline, "claim released");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}
