//! Saving a file to the Drive, and following where it is
//! (docs/app-files.md, "Saving").

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use crate::proto::{Event, Kept, Op, SaveAs, SaveStatus, Saved, can};
use crate::{Client, Error, Inner, Result};

impl Client {
    /// Save a file the app has written: its bytes are kept on this
    /// computer and its place in the Drive is changed before this answers,
    /// whether the Drive can be reached or not. Sending it goes on by
    /// itself afterwards ([`Client::watch_state`] tells how that goes).
    pub fn save(&self, mut file: SaveAs) -> Result<Saved> {
        self.needs(can::SAVE)?;
        file.from = std::path::absolute(&file.from)?;
        self.call(Op::Save(file))
    }

    /// Make a folder of this computer's disk part of the Drive at `at`,
    /// where it is: nothing in it moves, and from now on what changes in
    /// it is synced. Answered once its files are read, which a big folder
    /// takes minutes for.
    pub fn keep(&self, folder: &Path, at: &str) -> Result<Kept> {
        self.needs(can::SAVE)?;
        self.call(Op::Keep {
            folder: std::path::absolute(folder)?,
            at: at.to_string(),
        })
    }

    /// Where a file is saved right now.
    pub fn state(&self, target: &str) -> Result<SaveStatus> {
        self.needs(can::STATE)?;
        self.call(Op::State {
            target: target.to_string(),
            watch: false,
        })
    }

    /// Where a file is saved, and each time that changes.
    pub fn watch_state(&self, target: &str) -> Result<StateWatch> {
        self.needs(can::STATE)?;
        let target = target.to_string();
        let (id, v, rx) = self.inner.call_sub(|_| Op::State {
            target,
            watch: true,
        })?;
        let now = serde_json::from_value(v)
            .map_err(|e| Error::Failed(format!("an answer of the wrong shape: {e}")))?;
        Ok(StateWatch {
            id,
            now: RefCell::new(now),
            rx,
            inner: self.inner.clone(),
        })
    }

    /// An agent older than this app would not know the request, and the
    /// oldest never answer one they do not know.
    fn needs(&self, what: &str) -> Result<()> {
        if self.can(what) {
            return Ok(());
        }
        Err(Error::Failed(
            "the Drive on this computer is older than this app: update Drive".into(),
        ))
    }
}

/// Where one file is saved, followed ([`Client::watch_state`]); dropped,
/// it stops.
pub struct StateWatch {
    id: u64,
    now: RefCell<SaveStatus>,
    rx: Receiver<Event>,
    inner: Arc<Inner>,
}

impl StateWatch {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The last news: what the agent said when the watch began, then what
    /// [`StateWatch::next`] gave last.
    pub fn now(&self) -> SaveStatus {
        self.now.borrow().clone()
    }

    /// The next change, waiting for it at most `wait`: `None` when nothing
    /// changed in that time. An error once the file is no longer there, or
    /// the agent is gone.
    pub fn next(&self, wait: Duration) -> Result<Option<SaveStatus>> {
        match self.rx.recv_timeout(wait) {
            Ok(Event::State { now, .. }) => {
                self.now.replace(now.clone());
                Ok(Some(now))
            }
            Ok(Event::Gone { target, .. }) => {
                Err(Error::Failed(format!("{target} is no longer there")))
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(Error::Closed),
        }
    }
}

impl Drop for StateWatch {
    fn drop(&mut self) {
        self.inner.subs.lock().expect("subs").remove(&self.id);
        let _ = self.inner.send(Op::Unwatch { watch: self.id });
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{BufRead, BufReader, Write};

    use super::*;

    /// An agent from before saving never answers a request it does not
    /// know: the app is told so at once instead of waiting for ever.
    #[test]
    fn an_older_agent_is_named_without_asking_it() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("app.sock");
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let agent = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut w = s.try_clone().unwrap();
            let mut lines = BufReader::new(s).lines();
            let hello: serde_json::Value =
                serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            writeln!(
                w,
                "{}",
                serde_json::json!({
                    "id": hello["id"],
                    "ok": { "agent": "1", "can": ["answers_all"] },
                })
            )
            .unwrap();
            // Whatever else is asked is not answered, only counted.
            lines.map_while(|l| l.ok()).count()
        });
        let c = Client::connect_socket(&path, "test").unwrap();
        let file = SaveAs {
            target: "drive:Songs/mix.wav".into(),
            from: d.path().join("mix.wav"),
            ..Default::default()
        };
        for e in [
            c.save(file).map(|_| ()).unwrap_err(),
            c.keep(d.path(), "Songs/A song").map(|_| ()).unwrap_err(),
            c.state("drive:Songs/mix.wav").map(|_| ()).unwrap_err(),
            c.watch_state("drive:Songs/mix.wav")
                .map(|_| ())
                .unwrap_err(),
        ] {
            assert!(
                matches!(&e, Error::Failed(why) if why.contains("update Drive")),
                "{e}"
            );
        }
        drop(c);
        assert_eq!(agent.join().unwrap(), 0);
    }
}
