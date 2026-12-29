//! Opening one file with its progress (drive#274): a warm of one target.

use std::time::Duration;

use crate::proto::{Event, FileState, LocalFile, Priority, Warm};
use crate::{Client, Error, Job, Result};

/// How an open is going.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Its bytes are on their way.
    Fetching {
        /// Bytes here of `size` (0: not known yet).
        done: u64,
        size: u64,
        /// Bytes a second, and the time left at that.
        rate: u64,
        eta: Option<Duration>,
        /// The computer it comes from, by name (none: the Drive's node).
        from: Option<String>,
    },
    /// Here, held while the client lives.
    Ready(LocalFile),
    /// It cannot be opened: why.
    Failed(String),
}

impl Step {
    /// The last step of an open.
    pub fn is_end(&self) -> bool {
        !matches!(self, Step::Fetching { .. })
    }
}

/// A file being opened ([`Client::open_progress`]).
pub struct Opening {
    job: Job,
    target: String,
    from: std::cell::RefCell<Option<String>>,
    over: std::cell::Cell<bool>,
}

impl Opening {
    pub(crate) fn start(client: &Client, target: &str) -> Result<Opening> {
        let job = client.warm(Warm {
            targets: vec![target.to_string()],
            priority: Priority::High,
            ..Default::default()
        })?;
        if job.started.files != 1 {
            let _ = job.cancel();
            return Err(Error::Failed(format!("{target} is a folder")));
        }
        Ok(Opening {
            job,
            target: target.to_string(),
            from: Default::default(),
            over: Default::default(),
        })
    }

    /// What is being opened, as it was asked for.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Whether the last step has been given (or it was given up).
    pub fn is_over(&self) -> bool {
        self.over.get()
    }

    /// The next step, waiting for it at most `wait`: `None` when nothing
    /// new came in that time, or after the last step.
    pub fn next(&self, wait: Duration) -> Option<Step> {
        if self.over.get() {
            return None;
        }
        let step = match self.job.next_event(wait) {
            Ok(Some(Event::Progress(p))) => {
                if let Some(f) = &p.file {
                    match f.state {
                        FileState::Ready => match f.file.clone() {
                            Some(file) => Step::Ready(file),
                            None => Step::Failed("the Drive agent gave no file".into()),
                        },
                        FileState::Failed => Step::Failed(
                            f.error
                                .clone()
                                .unwrap_or_else(|| "it cannot be opened".into()),
                        ),
                        FileState::Cancelled => Step::Failed("cancelled".into()),
                        FileState::Queued | FileState::Fetching => {
                            if f.from.is_some() {
                                self.from.replace(f.from.clone());
                            }
                            self.moving(&p)
                        }
                    }
                } else {
                    self.moving(&p)
                }
            }
            Ok(Some(Event::Done(_))) => Step::Failed("cancelled".into()),
            Ok(Some(_)) | Ok(None) => return None,
            Err(e) => Step::Failed(e.to_string()),
        };
        if step.is_end() {
            self.over.set(true);
        }
        Some(step)
    }

    fn moving(&self, p: &crate::Progress) -> Step {
        Step::Fetching {
            done: p.bytes_done,
            size: p.bytes,
            rate: p.rate,
            eta: p.eta_ms.map(Duration::from_millis),
            from: self.from.borrow().clone(),
        }
    }

    /// Wait for the end, telling `on` every step on the way; `on` answers
    /// whether to go on (`false`: give it up).
    pub fn wait(self, mut on: impl FnMut(&Step) -> bool) -> Result<LocalFile> {
        loop {
            match self.next(Duration::from_millis(250)) {
                Some(Step::Ready(f)) => return Ok(f),
                Some(Step::Failed(why)) => return Err(Error::Failed(why)),
                Some(step) => {
                    if !on(&step) {
                        self.cancel()?;
                        return Err(Error::Failed("cancelled".into()));
                    }
                }
                None => {}
            }
        }
    }

    /// Give it up. What came stays; opening it again goes on from there.
    pub fn cancel(&self) -> Result<()> {
        if self.over.replace(true) {
            return Ok(());
        }
        self.job.cancel()
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if !self.over.get() {
            self.job.cancel_soon();
        }
    }
}
