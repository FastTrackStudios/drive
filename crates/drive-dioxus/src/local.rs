//! Files through the Drive on this computer (feature `local`, native
//! apps): any Drive file as a path on this disk, with how far it is while
//! it comes from another computer, never holding the window up.
//!
//! ```ignore
//! let song = use_file("drive:Songs/A song/take 3.wav");
//! match song.now() {
//!     FileNow::Ready(file) => rsx! { Player { path: file.path } },
//!     _ => rsx! { FileWait { file: song, name: "take 3.wav" } },
//! }
//! ```

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use dioxus::prelude::*;
use drive_local::{Client, Error, LocalFile, Step};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::files::FetchProgress;

/// What an app says when no Drive answers on this computer, and what the
/// button beside it does.
pub const NOT_RUNNING: &str = "Drive is not running on this computer. \
     Files on other computers can't be opened until it starts.";

/// How long until a Drive that did not answer is tried again.
const AGAIN: Duration = Duration::from_secs(2);

/// How soon a file that is no longer wanted is noticed.
const TICK: Duration = Duration::from_millis(200);

/// How a file the app asked for is doing.
#[derive(Clone, Debug, PartialEq)]
pub enum FileNow {
    /// On its way. `size` is 0 until it is known.
    Coming {
        done: u64,
        size: u64,
        eta_s: Option<u64>,
        /// The computer it comes from, by name.
        from: Option<String>,
    },
    /// On this disk, and held there while the component shows it.
    Ready(LocalFile),
    /// No Drive answers on this computer. It is tried again by itself.
    NoDrive,
    /// Given up with [`UseFile::cancel`]. What came is kept.
    Stopped,
    /// It cannot be opened: why, in words for a person.
    Failed(String),
}

impl FileNow {
    const ASKED: FileNow = FileNow::Coming {
        done: 0,
        size: 0,
        eta_s: None,
        from: None,
    };

    fn of(step: Step) -> FileNow {
        match step {
            Step::Fetching {
                done,
                size,
                eta,
                from,
                ..
            } => FileNow::Coming {
                done,
                size,
                eta_s: eta.map(|t| t.as_secs()),
                from,
            },
            Step::Ready(file) => FileNow::Ready(file),
            Step::Failed(why) => FileNow::Failed(why),
        }
    }
}

/// A file asked for with [`use_file`].
#[derive(Clone, Copy, PartialEq)]
pub struct UseFile {
    now: Signal<FileNow>,
    /// Which try this is; none once given up.
    run: Signal<Option<u32>>,
}

impl UseFile {
    /// How it is doing. Live.
    pub fn now(&self) -> FileNow {
        (self.now)()
    }

    /// The file, once it is here. Live.
    pub fn ready(&self) -> Option<LocalFile> {
        match self.now() {
            FileNow::Ready(file) => Some(file),
            _ => None,
        }
    }

    /// Give it up. What came is kept, and [`UseFile::again`] goes on from
    /// there.
    pub fn cancel(mut self) {
        self.run.set(None);
    }

    /// Ask for it again.
    pub fn again(mut self) {
        let next = self.run.peek().map_or(0, |n| n + 1);
        self.run.set(Some(next));
    }
}

/// A Drive file on this disk, for as long as the component shows it.
/// `target` is any name Drive knows a file by: `drive:Folder/name.wav`,
/// `file:ID` (what [`crate::files::OpenDialog`] gives), a path. When it
/// changes, the new file is asked for and the old one let go.
///
/// Nothing here waits in the window: the asking is done on a thread of its
/// own, and a Drive that is not running is tried again until it is.
pub fn use_file(target: impl Into<String>) -> UseFile {
    let target: String = target.into();
    let mut now = use_signal(|| FileNow::ASKED);
    let run = use_signal(|| Some(0u32));
    let _ = use_resource(use_reactive(&target, move |target: String| {
        // Read here, so that giving up and asking again start this anew.
        // The old asking is dropped then, which ends it.
        let wanted = run().is_some();
        async move {
            if !wanted {
                now.set(FileNow::Stopped);
                return;
            }
            now.set(FileNow::ASKED);
            let (tx, mut news) = unbounded_channel();
            let _held = Asking::start(target, tx);
            while let Some(n) = news.recv().await {
                if *now.peek() != n {
                    now.set(n);
                }
            }
            // Here, or not to be had: held until the component goes.
            std::future::pending::<()>().await
        }
    }));
    UseFile { now, run }
}

/// One file being asked for; dropped, the asking stops and the file is let
/// go.
struct Asking {
    over: Arc<AtomicBool>,
}

impl Asking {
    fn start(target: String, tx: UnboundedSender<FileNow>) -> Asking {
        let over = Arc::new(AtomicBool::new(false));
        let seen = over.clone();
        let started = std::thread::Builder::new()
            .name("drive-file".into())
            .spawn(move || ask(&target, &tx, &seen));
        if let Err(e) = started {
            tracing::warn!(error = %e, "no thread to open a file on");
        }
        Asking { over }
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        self.over.store(true, Ordering::SeqCst);
    }
}

/// Ask for `target` until it is here, cannot be had, or is not wanted any
/// more, then hold it until it is not.
fn ask(target: &str, tx: &UnboundedSender<FileNow>, over: &AtomicBool) {
    let gone = || over.load(Ordering::SeqCst);
    let drive = loop {
        match drive() {
            Ok(d) => break d,
            Err(e) => {
                let _ = tx.send(said(&e));
                if !matches!(e, Error::NotRunning(_)) {
                    return;
                }
            }
        }
        if !sleep(AGAIN, &gone) {
            return;
        }
    };
    let opening = match drive.open_progress(target) {
        Ok(o) => o,
        Err(e) => {
            let _ = tx.send(said(&e));
            return;
        }
    };
    let held = Lease::take(&drive, target);
    while !gone() {
        let Some(step) = opening.next(TICK) else {
            if opening.is_over() {
                break;
            }
            continue;
        };
        let _ = tx.send(FileNow::of(step));
    }
    // Dropped while it is still coming, the opening stops the fetch.
    drop(opening);
    while !gone() {
        std::thread::sleep(TICK);
    }
    drop(held);
}

/// Wait `t` in short steps; false once nobody waits any more.
fn sleep(t: Duration, gone: &impl Fn() -> bool) -> bool {
    let until = std::time::Instant::now() + t;
    while std::time::Instant::now() < until {
        if gone() {
            return false;
        }
        std::thread::sleep(TICK);
    }
    !gone()
}

/// What to say of an error.
fn said(e: &Error) -> FileNow {
    match e {
        Error::NotRunning(_) => FileNow::NoDrive,
        Error::Failed(why) => FileNow::Failed(why.clone()),
        Error::Refused(_) => FileNow::Failed("The Drive on this computer refused this app.".into()),
        Error::Closed | Error::Io(_) => {
            FileNow::Failed("The Drive on this computer stopped.".into())
        }
    }
}

/// The app's one connection to the Drive on this computer, made again when
/// it has ended. Everything the app does through `drive_local` can use it.
pub fn drive() -> drive_local::Result<Arc<Client>> {
    static CLIENT: Mutex<Option<Arc<Client>>> = Mutex::new(None);
    let mut at = CLIENT.lock().expect("the Drive connection");
    if let Some(c) = at.as_ref().filter(|c| c.is_open()) {
        return Ok(c.clone());
    }
    let new = Arc::new(Client::connect(&app_name())?);
    *at = Some(new.clone());
    Ok(new)
}

/// The app's name, as `drive pins` shows it: the program's.
fn app_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| Some(p.file_stem()?.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "an app".into())
}

/// A file two components show is let go when the last of them goes.
struct Lease {
    drive: Weak<Client>,
    target: String,
}

static LEASES: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

impl Lease {
    fn take(drive: &Arc<Client>, target: &str) -> Lease {
        let mut all = LEASES.lock().expect("leases");
        *all.get_or_insert_default()
            .entry(target.into())
            .or_default() += 1;
        Lease {
            drive: Arc::downgrade(drive),
            target: target.to_string(),
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let last = {
            let mut all = LEASES.lock().expect("leases");
            let all = all.get_or_insert_default();
            match all.get_mut(&self.target) {
                Some(n) if *n > 1 => {
                    *n -= 1;
                    false
                }
                _ => all.remove(&self.target).is_some(),
            }
        };
        if last && let Some(d) = self.drive.upgrade() {
            let _ = d.release(&self.target);
        }
    }
}

/// Open the Drive app on this computer. False: there is none to open.
pub fn open_drive() -> bool {
    use std::process::{Command, Stdio};
    // `open` ends at once and says whether it found the app; elsewhere the
    // app itself is what runs.
    if cfg!(target_os = "macos") {
        return Command::new("open")
            .args(["-b", "app.fasttrackstudio.drive"])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    }
    let app = Command::new("drive-app")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match app {
        Ok(mut app) => {
            std::thread::spawn(move || app.wait());
            true
        }
        Err(_) => false,
    }
}

/// A file that is not here yet, whatever the reason: how far it is and a
/// way to stop it, that Drive is not running, or why it cannot be opened
/// and a way to try again. Nothing once it is here.
#[component]
pub fn FileWait(file: UseFile, #[props(into)] name: String) -> Element {
    match file.now() {
        FileNow::Ready(_) => rsx! {},
        FileNow::Coming {
            done,
            size,
            eta_s,
            from,
        } => rsx! {
            FetchProgress { name, from, done, size, eta_s, on_cancel: move |_| file.cancel() }
        },
        FileNow::NoDrive => rsx! {
            DriveNotRunning {}
        },
        FileNow::Stopped => rsx! {
            Notice { say: "{name} was not opened.", act: "Open", on_act: move |_| file.again() }
        },
        FileNow::Failed(why) => rsx! {
            Notice { say: why, act: "Try again", on_act: move |_| file.again() }
        },
    }
}

/// That no Drive runs on this computer, and a button that starts it.
#[component]
pub fn DriveNotRunning() -> Element {
    let mut missing = use_signal(|| false);
    rsx! {
        Notice {
            say: if missing() { "The Drive app is not installed on this computer." } else { NOT_RUNNING },
            act: "Open Drive",
            on_act: move |_| missing.set(!open_drive()),
        }
    }
}

/// One sentence and what can be done about it.
#[component]
fn Notice(
    #[props(into)] say: String,
    #[props(into)] act: String,
    on_act: EventHandler<()>,
) -> Element {
    rsx! {
        div {
            role: "status",
            style: "display:flex;flex-wrap:wrap;align-items:center;gap:12px;min-width:0;font:400 15px/1.45 var(--font,-apple-system,system-ui,sans-serif);color:var(--ink,#f4f4f5);",
            span { style: "flex:1 1 240px;min-width:0;overflow-wrap:anywhere;", "{say}" }
            button {
                r#type: "button",
                style: "flex:none;height:44px;padding:0 18px;border:0;border-radius:12px;background:var(--surface-2,#1f1f23);color:inherit;font:inherit;font-weight:650;cursor:pointer;",
                onclick: move |_| on_act.call(()),
                "{act}"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_that_is_not_running_is_said_in_plain_words() {
        let dir = tempfile::tempdir().unwrap();
        let e = Client::connect_in(dir.path(), "test")
            .map(|_| ())
            .unwrap_err();
        assert_eq!(said(&e), FileNow::NoDrive);
        for word in ["agent", "serve", "socket", "app.sock"] {
            assert!(!NOT_RUNNING.contains(word), "{word}");
        }
    }

    #[test]
    fn a_file_two_components_show_is_let_go_once() {
        let count = |t: &str| {
            LEASES
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|all| all.get(t).copied())
        };
        let lease = |t: &str| {
            let mut all = LEASES.lock().unwrap();
            *all.get_or_insert_default().entry(t.into()).or_default() += 1;
            Lease {
                drive: Weak::new(),
                target: t.into(),
            }
        };
        let (a, b) = (lease("drive:one"), lease("drive:one"));
        assert_eq!(count("drive:one"), Some(2));
        drop(a);
        assert_eq!(count("drive:one"), Some(1));
        drop(b);
        assert_eq!(count("drive:one"), None);
    }

    #[test]
    fn what_a_step_says_is_kept() {
        let step = Step::Fetching {
            done: 5,
            size: 10,
            rate: 1,
            eta: Some(Duration::from_secs(5)),
            from: Some("Studio PC".into()),
        };
        assert_eq!(
            FileNow::of(step),
            FileNow::Coming {
                done: 5,
                size: 10,
                eta_s: Some(5),
                from: Some("Studio PC".into()),
            }
        );
        assert_eq!(
            FileNow::of(Step::Failed("no".into())),
            FileNow::Failed("no".into())
        );
    }
}
