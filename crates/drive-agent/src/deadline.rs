//! How long a mount request may wait (drive#217).
//!
//! The mount's handlers run on a few FUSE worker threads, and each one
//! that waits holds a worker: once every worker waits, every program
//! touching the mount freezes with it. So nothing a handler asks the
//! network or the index database is waited on without bound: it goes
//! through [`within`], which gives up after its deadline and answers the
//! program an error instead.

use std::future::Future;
use std::time::Duration;

use fuser::Errno;
use tokio::runtime::Handle;

/// The deadlines of one mount, by kind of request.
#[derive(Clone, Copy, Debug)]
pub struct Deadlines {
    /// A look: a listing, a stat, an extended attribute (what `ls`,
    /// file managers and indexers ask most, and expect at once).
    pub look: Duration,
    /// A file's bytes brought here before it is read.
    pub data: Duration,
    /// A written file's bytes kept (uploaded) on close.
    pub keep: Duration,
}

/// The deadlines `drive mount` runs with.
pub const MOUNT: Deadlines = Deadlines {
    look: Duration::from_secs(5),
    data: Duration::from_secs(120),
    keep: Duration::from_secs(300),
};

impl Default for Deadlines {
    fn default() -> Deadlines {
        MOUNT
    }
}

/// `fut` run to its end on `rt`, from a FUSE worker (a thread that is not
/// the runtime's), waiting at most `wait`: past it the future is dropped
/// and the program asking is answered `ETIMEDOUT`. `what` names the wait
/// in the warning that says so.
pub fn within<F: Future>(
    rt: &Handle,
    wait: Duration,
    what: &'static str,
    fut: F,
) -> Result<F::Output, Errno> {
    rt.block_on(async { tokio::time::timeout(wait, fut).await })
        .map_err(|_| {
            tracing::warn!(
                mount.wait = what,
                mount.deadline_ms = wait.as_millis() as u64,
                "a mount request passed its deadline and was answered ETIMEDOUT"
            );
            Errno::ETIMEDOUT
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_wait_that_never_ends_is_answered_at_its_deadline() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let t = Instant::now();
        let got = within(
            rt.handle(),
            Duration::from_millis(200),
            "test",
            std::future::pending::<()>(),
        );
        assert_eq!(got, Err(Errno::ETIMEDOUT));
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    #[test]
    fn an_answer_in_time_is_kept() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let got = within(rt.handle(), Duration::from_secs(5), "test", async { 7 });
        assert_eq!(got, Ok(7));
    }
}
