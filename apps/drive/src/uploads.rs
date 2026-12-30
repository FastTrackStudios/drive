//! Uploads: files from the person's own device into the Drive, picked or
//! dropped, whole folders with their folders. They are one batch, started
//! in turn, that goes on wherever the person goes in the app: a line and a
//! bar over the tab pill (under the page on a desktop), the list of its
//! files when pressed, each to be stopped or tried again.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use app_shell::gestures::Detent;
use app_shell::ui::{FormFactor, Icon, IconView, Sheet, Shell, icons, use_shell};
use dioxus::core::{Runtime, Task};
use dioxus::html::FileData;
use dioxus::prelude::*;
use drive_dioxus::env::{self, Dragged, Drags, LocalFile};
use drive_dioxus::{Doc, KeptOpen, use_doc, use_drive};
use drive_files::adopt::{self, Adoption};
use drive_files::{files_doc, hash, space, space_doc, tree};
use loro::{LoroDoc, TreeID};

use crate::common::{counted, human, number, undoable};
use crate::nav::{At, Nav, Navs, Place};

pub const UPLOAD: Icon = Icon(&[
    "M12 3v12",
    "m17 8-5-5-5 5",
    "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4",
]);

/// How many files go at once, when all of them are small.
const AT_ONCE: usize = 3;
/// The biggest file that shares the way with others.
const SMALL: u64 = 16 << 20;
/// How much of a file is read at a time.
const PIECE: u64 = 4 << 20;
/// From this size on it pays to ask whether the bytes are there already.
const ASK_FIRST: u64 = 1 << 20;
/// How often a file going up says how far it is, in ms.
const TICK: f64 = 250.0;
/// How much of the past the speed is taken from, in ms.
const SPAN: f64 = 12_000.0;
/// How many files the list draws.
const LISTED: usize = 200;

// ── the batch ───────────────────────────────────────────────────────────

/// How the batch goes, file by file (what a page asks; the bytes are the
/// line's own, so a page is not drawn again as they go).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UploadState {
    /// Files in this batch, and how many are through.
    pub total: usize,
    pub done: usize,
    /// The file going now (empty between batches).
    pub current: String,
    pub failed: usize,
    /// What the last batch came to.
    pub said: String,
}

impl UploadState {
    pub fn busy(&self) -> bool {
        self.done < self.total
    }
}

/// Why a file did not go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    Unreadable,
    NoAnswer,
    SignedOut,
    NotAllowed,
    Full,
    Refused,
    NoFolder,
}

impl Why {
    /// What an answer to the upload means (`None`: it went).
    fn of(status: Option<u16>) -> Option<Why> {
        match status {
            Some(200..=299) => None,
            Some(401) => Some(Why::SignedOut),
            Some(403) => Some(Why::NotAllowed),
            Some(507) => Some(Why::Full),
            Some(_) => Some(Why::Refused),
            None => Some(Why::NoAnswer),
        }
    }

    fn words(self) -> &'static str {
        match self {
            Why::Unreadable => "Couldn't be read",
            Why::NoAnswer => "Drive didn't answer",
            Why::SignedOut => "Sign in again",
            Why::NotAllowed => "Not allowed",
            Why::Full => "No room left",
            Why::Refused => "Drive refused it",
            Why::NoFolder => "Its folder is gone",
        }
    }
}

/// How far a file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Waiting,
    /// Read through once, before its first byte goes.
    Reading,
    Sending,
    Done,
    Failed(Why),
    /// Taken back by the person: neither counted nor listed, kept for an
    /// Undo.
    Stopped,
}

impl Stage {
    fn going(self) -> bool {
        matches!(self, Stage::Reading | Stage::Sending)
    }

    fn open(self) -> bool {
        self == Stage::Waiting || self.going()
    }

    /// Whether it may go again.
    fn ended(self) -> bool {
        matches!(self, Stage::Failed(_) | Stage::Stopped)
    }
}

/// One file of the batch.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    id: u64,
    /// Its name, after the folders it came in (`Album/Drums/kick.wav`).
    path: String,
    size: u64,
    sent: u64,
    stage: Stage,
}

impl Row {
    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    /// What stands under its name.
    fn says(&self) -> String {
        let how = match self.stage {
            Stage::Reading => "Getting ready".to_string(),
            Stage::Sending => amount(self.sent, self.size),
            Stage::Failed(why) => why.words().to_string(),
            Stage::Waiting | Stage::Done | Stage::Stopped => human(self.size),
        };
        match self.path.rsplit_once('/') {
            Some((folder, _)) => format!("{how} · {folder}"),
            None => how,
        }
    }
}

/// How fast the bytes go, from the last seconds of them.
#[derive(Debug, Clone, Default, PartialEq)]
struct Pace {
    moved: u64,
    /// When (ms), and how many bytes had gone by then.
    marks: VecDeque<(f64, u64)>,
}

impl Pace {
    fn add(&mut self, bytes: u64, now: f64) {
        self.moved += bytes;
        self.marks.push_back((now, self.moved));
        while self.marks.len() > 2 && self.marks.front().is_some_and(|m| now - m.0 > SPAN) {
            self.marks.pop_front();
        }
    }

    /// The seconds `bytes` more will take; `None` while it is too early to
    /// say.
    fn left(&self, bytes: u64) -> Option<f64> {
        let ((from, before), (to, after)) = (self.marks.front()?, self.marks.back()?);
        let secs = (to - from) / 1000.0;
        let gone = after - before;
        (secs >= 2.0 && gone > 0).then(|| bytes as f64 * secs / gone as f64)
    }
}

/// The files of the batch, in the order they were given (so by their id).
#[derive(Debug, Clone, Default, PartialEq)]
struct Batch {
    rows: Vec<Row>,
    last_id: u64,
    pace: Pace,
    /// The person stopped what was left, and has been told so.
    stopped: bool,
}

impl Batch {
    /// More files: a new batch, or added to the one going (a second pick
    /// while the first uploads must not reset its count, drive#64). What
    /// failed before stays, to be tried again, and what was stopped, for its
    /// Undo. Gives their ids.
    fn add(&mut self, files: impl Iterator<Item = (String, u64)>) -> Vec<u64> {
        if !self.busy() {
            self.rows.retain(|r| r.stage != Stage::Done);
            self.pace = Pace::default();
        }
        self.stopped = false;
        let first = self.last_id + 1;
        for (path, size) in files {
            self.last_id += 1;
            self.rows.push(Row {
                id: self.last_id,
                path,
                size,
                sent: 0,
                stage: Stage::Waiting,
            });
        }
        (first..=self.last_id).collect()
    }

    fn at(&self, id: u64) -> Option<usize> {
        self.rows.binary_search_by_key(&id, |r| r.id).ok()
    }

    fn row(&mut self, id: u64) -> Option<&mut Row> {
        let at = self.at(id)?;
        self.rows.get_mut(at)
    }

    fn has(&self, id: u64) -> bool {
        self.at(id).is_some()
    }

    fn busy(&self) -> bool {
        self.rows.iter().any(|r| r.stage.open())
    }

    /// The next file, if it may start now (it is `Reading` then).
    fn start(&mut self) -> Option<u64> {
        let going: Vec<u64> = self
            .rows
            .iter()
            .filter(|r| r.stage.going())
            .map(|r| r.size)
            .collect();
        let next = self.rows.iter_mut().find(|r| r.stage == Stage::Waiting)?;
        if !may_start(&going, next.size) {
            return None;
        }
        next.stage = Stage::Reading;
        Some(next.id)
    }

    /// `sent` bytes of file `id` have gone.
    fn sent(&mut self, id: u64, sent: u64, now: f64) {
        let Some(row) = self.row(id).filter(|r| r.stage.going()) else {
            return;
        };
        let sent = sent.min(row.size);
        let more = sent.saturating_sub(row.sent);
        row.sent = sent;
        row.stage = Stage::Sending;
        self.pace.add(more, now);
    }

    /// File `id` is through, or is not going to be.
    fn finish(&mut self, id: u64, went: Result<(), Why>) {
        let Some(row) = self.row(id).filter(|r| r.stage.going()) else {
            return;
        };
        (row.stage, row.sent) = match went {
            Ok(()) => (Stage::Done, row.size),
            Err(why) => (Stage::Failed(why), 0),
        };
    }

    /// The person takes these back.
    fn stop(&mut self, ids: &[u64]) {
        for id in ids {
            if let Some(r) = self.row(*id).filter(|r| r.stage.open()) {
                r.stage = Stage::Stopped;
                r.sent = 0;
            }
        }
        self.stopped = !self.busy();
    }

    /// Done with it: what failed is let go. What was stopped a moment ago
    /// can still be put back.
    fn close(&mut self) {
        self.rows.retain(|r| r.stage == Stage::Stopped);
    }

    /// These wait again: they failed, or were stopped.
    fn again(&mut self, ids: &[u64]) {
        if !self.busy() {
            self.pace = Pace::default();
        }
        for id in ids {
            let row = self.row(*id);
            if let Some(r) = row.filter(|r| r.stage.ended()) {
                r.stage = Stage::Waiting;
                self.stopped = false;
            }
        }
    }

    /// The files still to go.
    fn open(&self) -> Vec<u64> {
        self.ids(Stage::open)
    }

    fn failed(&self) -> Vec<u64> {
        self.ids(|s| matches!(s, Stage::Failed(_)))
    }

    fn ids(&self, which: impl Fn(Stage) -> bool) -> Vec<u64> {
        self.rows
            .iter()
            .filter(|r| which(r.stage))
            .map(|r| r.id)
            .collect()
    }

    /// How many are up, of how many.
    fn count(&self) -> (usize, usize) {
        let counted = |r: &&Row| r.stage != Stage::Stopped;
        let done = self.rows.iter().filter(|r| r.stage == Stage::Done).count();
        (done, self.rows.iter().filter(counted).count())
    }

    /// The bytes that have gone, of those that will.
    fn bytes(&self) -> (u64, u64) {
        self.rows
            .iter()
            .filter(|r| r.stage == Stage::Done || r.stage.open())
            .fold((0, 0), |(sent, all), r| (sent + r.sent, all + r.size))
    }

    fn state(&self) -> UploadState {
        let (done, total) = self.count();
        let failed = self.failed().len();
        let current = self.rows.iter().find(|r| r.stage.going());
        let mut state = UploadState {
            total,
            done: done + failed,
            current: current.map(|r| r.name().to_string()).unwrap_or_default(),
            failed,
            said: String::new(),
        };
        if total > 0 && !state.busy() && !self.stopped {
            state.said = outcome(done, failed);
        }
        state
    }

    /// The batch in one line: `12 of 40, 318 of 900 MB, about 2 min left`.
    fn line(&self) -> String {
        let (done, total) = self.count();
        let failed = self.failed().len();
        if !self.busy() {
            return match failed {
                0 => outcome(done, 0),
                n if total == 1 => format!("{} file not uploaded", number(n)),
                n => format!("{} of {} not uploaded", number(n), number(total)),
            };
        }
        let (sent, all) = self.bytes();
        let mut parts = Vec::new();
        if total > 1 {
            parts.push(format!("{} of {}", number(done), number(total)));
        }
        if total == 1 && !self.rows.iter().any(|r| r.stage == Stage::Sending) {
            parts.push("Getting ready".to_string());
        } else {
            parts.push(amount(sent, all));
        }
        if failed > 0 {
            parts.push(format!("{} not uploaded", number(failed)));
        } else if let Some(secs) = self.pace.left(all.saturating_sub(sent)) {
            parts.push(time_left(secs));
        }
        parts.join(", ")
    }

    /// How full the bar is.
    fn percent(&self) -> f64 {
        let (sent, all) = self.bytes();
        if all > 0 {
            return sent as f64 * 100.0 / all as f64;
        }
        let (done, total) = self.count();
        done as f64 * 100.0 / total.max(1) as f64
    }

    /// What the list draws, at most `most`: what failed, what goes, what
    /// waits, then what is done; and how many more there are.
    fn listed(&self, most: usize) -> (Vec<Row>, usize) {
        let mut rows: Vec<&Row> = self
            .rows
            .iter()
            .filter(|r| r.stage != Stage::Stopped)
            .collect();
        rows.sort_by_key(|r| match r.stage {
            Stage::Failed(_) => 0,
            Stage::Reading | Stage::Sending => 1,
            Stage::Waiting => 2,
            Stage::Done | Stage::Stopped => 3,
        });
        let more = rows.len().saturating_sub(most);
        (rows.into_iter().take(most).cloned().collect(), more)
    }
}

/// Whether a file of `next` bytes may start beside the ones `going`: a
/// few small ones together, a big one alone.
fn may_start(going: &[u64], next: u64) -> bool {
    going.is_empty()
        || (going.len() < AT_ONCE && next <= SMALL && going.iter().all(|size| *size <= SMALL))
}

/// What a batch came to.
fn outcome(done: usize, failed: usize) -> String {
    if failed == 0 {
        return format!("Uploaded {}", counted(done, "file"));
    }
    format!(
        "Uploaded {} of {}, {} not uploaded",
        number(done),
        number(done + failed),
        number(failed)
    )
}

/// `318 of 900 MB`, `980 KB of 4.2 GB`.
fn amount(sent: u64, all: u64) -> String {
    let (part, whole) = (human(sent), human(all));
    match (part.split_once(' '), whole.split_once(' ')) {
        (Some((n, unit)), Some((_, of))) if unit == of || sent == 0 => format!("{n} of {whole}"),
        _ => format!("{part} of {whole}"),
    }
}

/// Seconds to go, as a person would say them.
fn time_left(secs: f64) -> String {
    if secs < 10.0 {
        return "a few seconds left".to_string();
    }
    if secs <= 50.0 {
        return format!("about {} s left", (secs / 10.0).ceil() * 10.0);
    }
    let minutes = (secs / 60.0).round().max(1.0) as u64;
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("about {m} min left"),
        (h, 0) => format!("about {h} h left"),
        (h, m) => format!("about {h} h {m} min left"),
    }
}

// ── one file ────────────────────────────────────────────────────────────

/// Where files go: a folder of a Drive (`None`: its top), whose documents
/// stay open until the last of them is there.
struct Target {
    files: Doc,
    reg: Doc,
    folder: Option<TreeID>,
    at: At,
    _open: [KeptOpen; 2],
}

impl Target {
    /// `within`: the other org whose Drive it is, if it is not this one's.
    fn new(files: Doc, reg: Doc, folder: Option<TreeID>, within: Option<String>) -> Self {
        let _open = [files.keep_open(), reg.keep_open()];
        Self {
            files,
            reg,
            folder,
            at: At {
                place: Place::Drive(folder.map(tree::id_string)),
                within,
            },
            _open,
        }
    }

    /// The bytes are up: the file into the folder.
    fn keep(&self, path: &str, size: u64, hash: &str) -> Result<(), Why> {
        let adopted = adopt::adoptions(&self.reg.peek());
        let kept = self
            .files
            .edit(|d| keep_in(d, &adopted, self.folder, path, size, hash));
        if !kept {
            return Err(Why::NoFolder);
        }
        self.reg.edit(|d| {
            let _ = space::set_held(d, "node", hash, Some("stored"));
        });
        Ok(())
    }
}

/// The file `path` into `folder` of the tree, the folders it came in made
/// where they are missing: whether it is there now.
///
/// What has its name already stays, and it gets a number (drive#64). So does
/// what is called as a computer's folder shown there (`adopted`), which would
/// hide it.
fn keep_in(
    d: &LoroDoc,
    adopted: &[Adoption],
    folder: Option<TreeID>,
    path: &str,
    size: u64,
    hash: &str,
) -> bool {
    if folder.is_some_and(|f| tree::entry(d, f).is_none()) {
        return false;
    }
    // Thrown away while this was on its way: one of its name where it was.
    let Ok(folder) = drive_files::rescue::home_for(d, folder) else {
        return false;
    };
    let mut base = folder.map(|f| tree::path_of(d, f)).unwrap_or_default();
    let mut folders: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let Some(name) = folders.pop() else {
        return false;
    };
    let mut at = folder;
    for part in folders {
        let part = in_sight(adopted, &base, part);
        let there = tree::children(d, at)
            .into_iter()
            .find(|e| e.dir && e.name == part)
            .map(|e| e.id);
        at = there.or_else(|| tree::mkdir(d, at, &part).ok());
        if at.is_none() {
            return false;
        }
        base = adopt::join(&base, &part);
    }
    let name = in_sight(adopted, &base, name);
    let new = drive_files::conflicts::Content { hash, size };
    crate::saves::upload(d, at, &name, new).is_ok()
}

/// The name under which `name` can be seen in the folder `base`: its own,
/// or `name (2)` where a computer's folder is shown under it.
fn in_sight(adopted: &[Adoption], base: &str, name: &str) -> String {
    let hidden = |name: &str| {
        let path = adopt::join(base, name);
        adopted.iter().any(|a| a.at == path)
    };
    let mut seen = name.to_string();
    let mut n = 2;
    while hidden(&seen) {
        seen = format!("{name} ({n})");
        n += 1;
    }
    seen
}

/// The hash a file is kept under, read a piece at a time.
async fn hash_of(file: &LocalFile) -> Option<String> {
    let mut pieces = hash::Pieces::default();
    let (mut at, size) = (0, file.size());
    while at < size {
        let bytes = file.piece(at, (at + PIECE).min(size)).await?;
        if bytes.is_empty() {
            return None;
        }
        pieces.add(&bytes);
        at += bytes.len() as u64;
    }
    Some(pieces.hex())
}

/// One file up and into its folder. Dropped half way, it stops.
async fn send(
    uploads: Uploads,
    id: u64,
    path: &str,
    file: &LocalFile,
    to: &Target,
) -> Result<(), Why> {
    let size = file.size();
    let hash = hash_of(file).await.ok_or(Why::Unreadable)?;
    let url = format!("/blobs/{hash}");
    let there = size >= ASK_FIRST && whole_there(&url, size).await;
    if !there {
        let send = async |bearer: Option<String>| {
            let mut headers = vec![("content-type", "application/octet-stream")];
            if let Some(b) = &bearer {
                headers.push(("authorization", b.as_str()));
            }
            let mut told = 0.0;
            env::put_file(&url, &headers, file, |sent| {
                let now = crate::host::now_ms();
                if now - told >= TICK || sent >= size {
                    told = now;
                    uploads.sent(id, sent, now);
                }
            })
            .await
        };
        let status = drive_dioxus::auth::signed(send, |status| *status == Some(401)).await;
        if let Some(why) = Why::of(status.unwrap_or(Some(401))) {
            return Err(why);
        }
    }
    to.keep(path, size, &hash)
}

/// Whether the node has all of a file. Its copy can have been cut short,
/// so the last byte is asked for, which only a whole one has.
async fn whole_there(url: &str, size: u64) -> bool {
    let last = format!("bytes={0}-{0}", size.saturating_sub(1));
    let ask = async |bearer: Option<String>| {
        let mut headers = vec![("range", last.as_str())];
        if let Some(b) = &bearer {
            headers.push(("authorization", b.as_str()));
        }
        env::http_bytes("GET", url, &headers, None).await
    };
    drive_dioxus::auth::signed(ask, |answer| matches!(answer, Some((401, _))))
        .await
        .flatten()
        .is_some_and(|(status, bytes)| status == 206 && bytes.len() == 1)
}

// ── the app's uploads ───────────────────────────────────────────────────

/// What a row of the batch sends, and where to.
struct Job {
    file: LocalFile,
    path: String,
    to: Rc<Target>,
    /// Its upload, while it goes.
    task: Option<Task>,
}

/// The uploads, in context for the whole app.
#[derive(Clone, Copy)]
pub struct Uploads(pub Signal<UploadState>, Work);

/// The batch behind [`UploadState`].
#[derive(Clone, Copy)]
struct Work {
    batch: Signal<Batch>,
    /// By row: those that are up are let go.
    jobs: CopyValue<HashMap<u64, Job>>,
    /// Whether the line shows.
    showing: Signal<bool>,
    /// Whether the list is open.
    listed: Signal<bool>,
    /// Where the last files given go.
    at: CopyValue<Option<At>>,
}

pub fn use_uploads_provider() -> Uploads {
    // The app's own rather than this component's: an upload goes on, and
    // tells of itself, whatever is on show.
    let app = ScopeId::ROOT;
    use_context_provider(|| {
        Uploads(
            Signal::new_in_scope(UploadState::default(), app),
            Work {
                batch: Signal::new_in_scope(Batch::default(), app),
                jobs: CopyValue::new_in_scope(HashMap::new(), app),
                showing: Signal::new_in_scope(false, app),
                listed: Signal::new_in_scope(false, app),
                at: CopyValue::new_in_scope(None, app),
            },
        )
    })
}

pub fn use_uploads() -> Uploads {
    use_context::<Uploads>()
}

impl Uploads {
    /// Put these in the queue, each with its path in the folders it came
    /// in, and start what may start.
    fn add(self, to: Target, picked: Vec<(LocalFile, String)>) {
        if picked.is_empty() {
            return;
        }
        let mut work = self.1;
        work.at.set(Some(to.at.clone()));
        let to = Rc::new(to);
        let ids = work.batch.with_mut(|b| {
            b.add(
                picked
                    .iter()
                    .map(|(file, path)| (path.clone(), file.size())),
            )
        });
        {
            let batch = work.batch.peek();
            let mut jobs = work.jobs.write();
            jobs.retain(|id, _| batch.has(*id));
            for (id, (file, path)) in ids.into_iter().zip(picked) {
                let to = to.clone();
                jobs.insert(
                    id,
                    Job {
                        file,
                        path,
                        to,
                        task: None,
                    },
                );
            }
        }
        self.go_on();
    }

    /// Start what may start, and tell the app how the batch is.
    fn go_on(self) {
        let mut work = self.1;
        loop {
            let next = work.batch.with_mut(Batch::start);
            let Some(id) = next else { break };
            let job = work
                .jobs
                .peek()
                .get(&id)
                .map(|j| (j.file.clone(), j.path.clone(), j.to.clone()));
            let Some((file, path, to)) = job else {
                work.batch.with_mut(|b| b.finish(id, Err(Why::Unreadable)));
                continue;
            };
            let task = drive_dioxus::auth::spawn_forever(async move {
                let went = send(self, id, &path, &file, &to).await;
                self.finished(id, went);
            });
            if let Some(job) = work.jobs.write().get_mut(&id) {
                job.task = Some(task);
            }
        }
        self.tell();
    }

    fn sent(self, id: u64, sent: u64, now: f64) {
        let mut work = self.1;
        work.batch.with_mut(|b| b.sent(id, sent, now));
    }

    fn finished(self, id: u64, went: Result<(), Why>) {
        let mut work = self.1;
        if went.is_ok() {
            work.jobs.write().remove(&id);
        } else if let Some(job) = work.jobs.write().get_mut(&id) {
            job.task = None;
        }
        work.batch.with_mut(|b| b.finish(id, went));
        self.go_on();
    }

    /// Take these back, the ones on their way too.
    fn stop(self, ids: &[u64]) {
        let mut work = self.1;
        let going: Vec<Task> = {
            let mut jobs = work.jobs.write();
            ids.iter()
                .filter_map(|id| jobs.get_mut(id)?.task.take())
                .collect()
        };
        for task in going {
            task.cancel();
        }
        work.batch.with_mut(|b| b.stop(ids));
        self.go_on();
    }

    fn again(self, ids: &[u64]) {
        let mut work = self.1;
        work.batch.with_mut(|b| b.again(ids));
        self.go_on();
    }

    /// Stop these at once, with an Undo in the message.
    fn take_back(self, shell: Shell, ids: Vec<u64>, words: String) {
        self.stop(&ids);
        in_app(move || undoable(shell, words, move |()| self.again(&ids)));
    }

    fn take_all_back(self, shell: Shell) {
        let work = self.1;
        let (ids, (done, total)) = {
            let batch = work.batch.peek();
            (batch.open(), batch.count())
        };
        let words = format!("Stopped, {} of {} uploaded", number(done), number(total));
        self.take_back(shell, ids, words);
    }

    /// Done with the batch ([`Batch::close`]).
    fn close(self) {
        let mut work = self.1;
        work.batch.with_mut(Batch::close);
        let batch = work.batch.peek();
        work.jobs.write().retain(|id, _| batch.has(*id));
        drop(batch);
        self.tell();
    }

    /// What the rest of the app sees of the batch, written only when it is
    /// something else (a page shows it, and is drawn again).
    fn tell(self) {
        let Uploads(mut summary, mut work) = self;
        let state = work.batch.peek().state();
        let showing = state.busy() || state.failed > 0;
        if summary.peek().busy() != state.busy() {
            env::hold_page(state.busy());
        }
        env::set_unfinished("uploads", showing);
        if state.total == 0 && *work.listed.peek() {
            work.listed.set(false);
        }
        if *summary.peek() != state {
            summary.set(state);
        }
        if *work.showing.peek() != showing {
            work.showing.set(showing);
        }
    }

    /// Where the last files given went.
    pub fn went_to(self) -> Option<At> {
        self.1.at.peek().clone()
    }
}

/// `f` as the app itself: a message's button made there still works once
/// the part of the page that said it is gone.
pub fn in_app(f: impl FnOnce()) {
    Runtime::current().in_scope(ScopeId::ROOT, f);
}

/// Upload `picked` into the folder `cur` of the space whose tree is
/// `files` (and registry `reg`): they join the batch, which goes on by
/// itself.
pub async fn upload_files(
    files: Doc,
    reg: Doc,
    cur: Option<TreeID>,
    picked: Vec<FileData>,
    uploads: Uploads,
) {
    let within = try_consume_context::<Navs>().and_then(|navs| within_on_show(navs.active_now()));
    uploads.add(Target::new(files, reg, cur, within), with_paths(&picked));
}

/// Picked files, each with its path in the folder picked (its name when it
/// was picked alone).
fn with_paths(picked: &[FileData]) -> Vec<(LocalFile, String)> {
    picked
        .iter()
        .filter_map(|f| {
            let path = f.path().to_string_lossy().replace('\\', "/");
            // A whole path on this computer is not one to keep.
            let path = if path.starts_with('/') || path.contains(':') {
                f.name()
            } else {
                path
            };
            Some((LocalFile::of(f)?, path))
        })
        .collect()
}

/// What an operating system leaves in every folder.
fn is_litter(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini")
}

// ── where the person is ─────────────────────────────────────────────────

/// The folder of the Drive tree on show (`None`: its top, or somewhere
/// else).
fn folder_on_show(nav: Nav) -> Option<TreeID> {
    match &*nav.place.peek() {
        Place::Drive(Some(f)) => tree::parse_id(f),
        _ => None,
    }
}

/// The folder on show, for something new: never the Trash or in it.
pub fn folder_for_new(files: &LoroDoc, nav: Nav) -> Option<TreeID> {
    folder_on_show(nav).filter(|f| !tree::in_trash(files, *f))
}

/// The other org whose Drive is on show, if one is: anywhere but in a
/// Drive, what is uploaded or made goes to the person's own.
fn within_on_show(nav: Nav) -> Option<String> {
    match &*nav.place.peek() {
        Place::Drive(_) => nav.within.peek().clone(),
        _ => None,
    }
}

/// [`within_on_show`], followed as the person moves.
pub fn use_within(navs: Navs) -> Option<String> {
    let nav = navs.active();
    let in_drive = matches!(&*nav.place.read(), Place::Drive(_));
    if in_drive { (nav.within)() } else { None }
}

/// To `at`, in this org or another.
pub fn go_to(nav: Nav, at: At) {
    match at.within {
        Some(org) => nav.go_in(&org, at.place),
        None => nav.go_home(at.place),
    }
}

// ── what is drawn ───────────────────────────────────────────────────────

/// Whether the line shows: a batch going, or one that left files behind.
pub fn uploads_showing(u: Uploads) -> bool {
    (u.1.showing)()
}

/// The uploads' line: over the tab pill on a phone, under the page on a
/// desktop. Pressed, it opens the list.
#[component]
pub fn UploadAccessory() -> Element {
    let uploads = use_uploads();
    let shell = use_shell();
    let phone = shell.form() == FormFactor::Phone;
    let (busy, line, percent) = {
        let batch = uploads.1.batch.read();
        (batch.busy(), batch.line(), batch.percent())
    };
    let mut listed = uploads.1.listed;
    rsx! {
        div { class: "uploads",
            button { class: "upopen", title: "Show the files", onclick: move |_| listed.set(true),
                if !phone {
                    IconView { icon: UPLOAD, size: 18.0, color: "var(--as-accent)" }
                }
                span { class: "upmid",
                    span { class: "upline", "{line}" }
                    if busy {
                        span { class: "upbar", role: "progressbar", "aria-valuenow": "{percent:.0}", i { style: "width: {percent:.1}%" } }
                    }
                }
            }
            if busy {
                button {
                    class: "upx",
                    title: "Cancel",
                    "aria-label": "Cancel the uploads",
                    onclick: move |_| uploads.take_all_back(shell),
                    if phone {
                        IconView { icon: icons::X, size: 18.0 }
                    } else {
                        "Cancel"
                    }
                }
            } else {
                button {
                    class: "upx again",
                    onclick: move |_| {
                        let failed = uploads.1.batch.peek().failed();
                        uploads.again(&failed);
                    },
                    "Try again"
                }
                button {
                    class: "upx",
                    title: "Close",
                    "aria-label": "Close",
                    onclick: move |_| uploads.close(),
                    IconView { icon: icons::X, size: 18.0 }
                }
            }
        }
    }
}

/// The batch's files, in a sheet while the person has it open.
#[component]
pub fn UploadSheet() -> Element {
    let mut listed = use_uploads().1.listed;
    let render = use_callback(move |()| rsx! { UploadList {} });
    rsx! {
        Sheet {
            open: listed(),
            title: "Uploads",
            render,
            detent: Detent::Medium,
            detents: vec![Detent::Medium, Detent::Large],
            on_close: move |()| listed.set(false),
        }
    }
}

#[component]
fn UploadList() -> Element {
    let uploads = use_uploads();
    let shell = use_shell();
    let (busy, line, failed, (rows, more)) = {
        let batch = uploads.1.batch.read();
        (
            batch.busy(),
            batch.line(),
            batch.failed(),
            batch.listed(LISTED),
        )
    };
    rsx! {
        div { class: "uplist",
            div { class: "uphead",
                span { class: "upline", "{line}" }
                if busy {
                    button { class: "upx", onclick: move |_| uploads.take_all_back(shell), "Cancel all" }
                } else if failed.len() > 1 {
                    button { class: "upx again", onclick: move |_| uploads.again(&failed), "Try all again" }
                }
            }
            for row in rows {
                UploadRow { key: "{row.id}", row: row.clone() }
            }
            if more > 0 {
                p { class: "upmore", "{number(more)} more" }
            }
        }
    }
}

#[component]
fn UploadRow(row: Row) -> Element {
    let uploads = use_uploads();
    let shell = use_shell();
    let id = row.id;
    let name = row.name().to_string();
    let says = row.says();
    let failed = matches!(row.stage, Stage::Failed(_));
    let percent = row.sent as f64 * 100.0 / row.size.max(1) as f64;
    let stopped = format!("Stopped {name}");
    rsx! {
        div { class: "uprow",
            div { class: "upmid",
                span { class: "upname", title: "{row.path}", "{name}" }
                span { class: if failed { "upsays bad" } else { "upsays" }, "{says}" }
                if row.stage == Stage::Sending {
                    span { class: "upbar", i { style: "width: {percent:.1}%" } }
                }
            }
            if failed {
                button { class: "upx again", onclick: move |_| uploads.again(&[id]), "Try again" }
            } else if row.stage == Stage::Done {
                span { class: "updone", role: "img", "aria-label": "Uploaded",
                    IconView { icon: icons::CHECK, size: 18.0, color: "var(--as-accent)" }
                }
            } else {
                button {
                    class: "upx",
                    title: "Cancel",
                    "aria-label": "Cancel {name}",
                    onclick: move |_| uploads.take_back(shell, vec![id], stopped.clone()),
                    IconView { icon: icons::X, size: 18.0 }
                }
            }
        }
    }
}

/// The hidden file field the round button opens, and the whole window as a
/// place to drop files: into the folder on show, else the Drive's top.
#[component]
pub fn UploadField() -> Element {
    let navs = use_context::<Navs>();
    let shell = use_shell();
    let uploads = use_uploads();
    let within = use_within(navs);
    let space = within.clone().unwrap_or(use_drive().org);
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let mut over = use_signal(|| false);
    // The Drive as last drawn: files may be dropped long after.
    let mut drive = use_hook(|| CopyValue::new(None::<(Doc, Doc, Option<String>)>));
    drive.set(Some((files.clone(), reg, within)));
    // Where files given now go.
    let here = move || {
        let (files, reg, within) = drive.peek().clone()?;
        let folder = folder_for_new(&files.peek(), navs.active_now());
        Some(Target::new(files, reg, folder, within))
    };
    use_future(move || async move {
        let drags = Drags::listen();
        // Where each drop goes: where the person was as they let go.
        let mut into = VecDeque::<Option<Target>>::new();
        loop {
            match drags.next().await {
                Dragged::Over(on) => over.set(on),
                Dragged::LetGo => into.push_back(here()),
                Dragged::Dropped { mut files, missed } => {
                    files.retain(|(_, path)| !is_litter(path));
                    if missed > 0 {
                        shell.toast(format!("{} couldn't be read", counted(missed, "file")));
                    } else if files.is_empty() {
                        shell.toast("That folder is empty");
                    }
                    if let Some(to) = into.pop_front().flatten() {
                        uploads.add(to, files);
                    }
                }
            }
        }
    });
    let into = over().then(|| {
        let files = files.peek();
        folder_for_new(&files, navs.active_now())
            .and_then(|f| tree::entry(&files, f))
            .map_or_else(|| "Drive".to_string(), |e| e.name)
    });
    rsx! {
        input {
            id: "drive-upload",
            r#type: "file",
            multiple: true,
            style: "display: none;",
            onchange: move |e: FormEvent| {
                if let Some(to) = here() {
                    uploads.add(to, with_paths(&e.files()));
                }
                // So that picking the same file again is a change again.
                crate::host::eval("document.getElementById('drive-upload').value = ''");
            },
        }
        if let Some(name) = into {
            div { class: "dropover",
                div { class: "dropinto",
                    IconView { icon: UPLOAD, size: 28.0, color: "var(--accent)" }
                    span { "Upload to {name}" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given(sizes: &[u64]) -> Batch {
        let mut b = Batch::default();
        b.add(
            sizes
                .iter()
                .enumerate()
                .map(|(i, s)| (format!("take {i}.wav"), *s)),
        );
        b
    }

    /// Everything still to go goes, `why` it did not where it says so.
    fn go(b: &mut Batch, went: &[Result<(), Why>]) {
        for r in went {
            let id = b.start().expect("one to start");
            b.finish(id, *r);
        }
    }

    #[test]
    fn a_batch_is_busy_until_every_file_is_through() {
        let mut b = given(&[10, 20]);
        assert!(b.state().busy());
        go(&mut b, &[Ok(())]);
        assert!(b.state().busy());
        go(&mut b, &[Ok(())]);
        assert!(!b.state().busy());
        assert_eq!(b.state().said, "Uploaded 2 files");
        assert!(!UploadState::default().busy());
    }

    #[test]
    fn a_second_pick_joins_the_batch_going() {
        let mut b = given(&[1, 1]);
        go(&mut b, &[Ok(())]);
        b.add((0..3).map(|i| (format!("more {i}"), 1)));
        let s = b.state();
        assert_eq!((s.done, s.total), (1, 5), "the first batch's count is kept");
        go(&mut b, &[Ok(()), Err(Why::NoAnswer), Ok(()), Ok(())]);
        assert_eq!(b.state().said, "Uploaded 4 of 5, 1 not uploaded");
        assert_eq!(b.line(), "1 of 5 not uploaded");
        // The next pick starts afresh, but for what did not go.
        b.add(std::iter::once(("last".to_string(), 1)));
        let s = b.state();
        assert_eq!((s.done, s.total, s.failed), (1, 2, 1));
    }

    #[test]
    fn what_failed_is_tried_again() {
        let mut b = given(&[5]);
        go(&mut b, &[Err(Why::Unreadable)]);
        assert_eq!(b.line(), "1 file not uploaded");
        let failed = b.failed();
        b.again(&failed);
        assert!(b.state().busy());
        assert_eq!(b.state().failed, 0);
        go(&mut b, &[Ok(())]);
        assert_eq!(b.state().said, "Uploaded 1 file");
    }

    #[test]
    fn what_is_stopped_is_not_counted_until_it_is_put_back() {
        let mut b = given(&[4, 4, 4]);
        go(&mut b, &[Ok(())]);
        let going = b.start().unwrap();
        let left = b.open();
        assert_eq!(left.len(), 2);
        b.stop(&left);
        let s = b.state();
        assert_eq!((s.done, s.total, s.said.as_str()), (1, 1, ""));
        // Its answer comes too late.
        b.finish(going, Ok(()));
        assert_eq!(b.count(), (1, 1));
        assert_eq!(b.listed(10).0.len(), 1);
        b.again(&left);
        assert_eq!(b.count(), (1, 3));
        assert!(b.busy());
    }

    #[test]
    fn an_undo_works_after_more_files_came_and_the_line_was_closed() {
        let mut b = given(&[4, 4]);
        let left = b.open();
        b.stop(&left);
        b.add(std::iter::once(("more".to_string(), 4)));
        go(&mut b, &[Err(Why::Full)]);
        assert_eq!(b.count(), (0, 1));
        b.close();
        assert_eq!(b.count(), (0, 0));
        b.again(&left);
        assert_eq!(b.open(), left);
    }

    #[test]
    fn small_files_go_together_and_a_big_one_alone() {
        assert!(may_start(&[], 5 << 30));
        assert!(may_start(&[10, 10], 10));
        assert!(!may_start(&[10, 10, 10], 10), "three at a time");
        assert!(!may_start(&[10], SMALL + 1));
        assert!(!may_start(&[SMALL + 1], 10));
        let mut b = given(&[10, SMALL + 1, 10]);
        let first = b.start().unwrap();
        assert_eq!(b.start(), None, "in turn: the big one waits for the first");
        b.finish(first, Ok(()));
        assert!(b.start().is_some());
        assert_eq!(b.start(), None);
    }

    #[test]
    fn the_line_says_how_many_how_much_and_how_long() {
        const MB: u64 = 1 << 20;
        let mut b = given(&[300 * MB, 600 * MB]);
        assert_eq!(b.line(), "0 of 2, 0 of 900 MB");
        go(&mut b, &[Ok(())]);
        let id = b.start().unwrap();
        b.sent(id, 0, 1000.0);
        b.sent(id, 60 * MB, 11_000.0);
        assert_eq!(b.line(), "1 of 2, 360 of 900 MB, about 2 min left");
        assert_eq!(b.percent(), 40.0);
        let mut one = given(&[600 * MB]);
        let id = one.start().unwrap();
        assert_eq!(one.line(), "Getting ready");
        one.sent(id, 60 * MB, 1000.0);
        assert_eq!(one.line(), "60.0 of 600 MB");
    }

    #[test]
    fn amounts_and_times_read_as_said() {
        assert_eq!(amount(0, 900 << 20), "0 of 900 MB");
        assert_eq!(amount(980 << 10, 42 << 28), "980 KB of 10.5 GB");
        assert_eq!(time_left(3.0), "a few seconds left");
        assert_eq!(time_left(31.0), "about 40 s left");
        assert_eq!(time_left(55.0), "about 1 min left");
        assert_eq!(time_left(3600.0), "about 1 h left");
        assert_eq!(time_left(4800.0), "about 1 h 20 min left");
    }

    #[test]
    fn the_list_puts_what_failed_first_and_stops_somewhere() {
        let mut b = given(&[1, 1, 1, 1]);
        go(&mut b, &[Ok(()), Err(Why::Full)]);
        let (rows, more) = b.listed(3);
        assert_eq!(more, 1);
        assert_eq!(rows[0].name(), "take 1.wav");
        assert_eq!(rows[0].says(), "No room left");
        assert_eq!(rows[1].name(), "take 2.wav");
    }

    #[test]
    fn a_dropped_folder_keeps_its_folders() {
        let d = LoroDoc::new();
        assert!(keep_in(&d, &[], None, "Album/Drums/kick.wav", 3, "h1"));
        assert!(keep_in(&d, &[], None, "Album/Drums/snare.wav", 4, "h2"));
        // Another file of that name goes beside it, the same one is not kept twice.
        assert!(keep_in(&d, &[], None, "Album/Drums/kick.wav", 3, "h1"));
        assert!(keep_in(&d, &[], None, "Album/Drums/kick.wav", 5, "h3"));
        let there: Vec<(String, u64)> = tree::files(&d)
            .into_iter()
            .filter(|(_, e)| !e.dir)
            .map(|(path, e)| (path, e.size))
            .collect();
        let has = |path: &str, size| there.contains(&(path.to_string(), size));
        assert!(has("Album/Drums/kick.wav", 3) && has("Album/Drums/kick (2).wav", 5));
        assert_eq!(there.len(), 3);
        // Into a folder on show, and beside a folder of the file's name.
        let album = tree::resolve(&d, "Album").unwrap().unwrap().id;
        assert!(keep_in(&d, &[], Some(album), "Drums", 1, "h4"));
        let names = tree::children(&d, Some(album));
        assert_eq!(names.iter().filter(|e| !e.dir).count(), 1);
        assert_eq!(names.iter().filter(|e| e.dir).count(), 1);
    }

    #[test]
    fn what_was_meant_for_a_folder_thrown_away_is_not_in_the_trash() {
        let d = LoroDoc::new();
        let album = tree::mkdir(&d, None, "Album").unwrap();
        tree::trash(&d, album).unwrap();
        for name in ["Drums/kick.wav", "Drums/snare.wav"] {
            assert!(keep_in(&d, &[], Some(album), name, 1, name));
        }
        let mut paths: Vec<String> = tree::files(&d).into_iter().map(|(path, _)| path).collect();
        paths.sort();
        assert_eq!(paths, ["Album/Drums/kick.wav", "Album/Drums/snare.wav"]);
        assert!(tree::children(&d, Some(album)).is_empty());
    }

    #[test]
    fn nothing_goes_where_a_computers_folder_hides_it() {
        let d = LoroDoc::new();
        let adopted = [Adoption {
            at: "Band/Songs".into(),
            location: "l".into(),
            sub: String::new(),
            by: "d".into(),
            added: 0,
        }];
        assert!(keep_in(&d, &adopted, None, "Band/Songs/one.wav", 1, "h1"));
        assert!(keep_in(&d, &adopted, None, "Band/Songs/two.wav", 1, "h2"));
        let band = tree::resolve(&d, "Band").unwrap().unwrap().id;
        let names: Vec<String> = tree::children(&d, Some(band))
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["Songs (2)"]);
        let one = tree::resolve(&d, "Band/Songs (2)/one.wav");
        assert_eq!(one.unwrap().unwrap().hash, "h1");
        // Elsewhere the name is free.
        assert!(keep_in(&d, &adopted, None, "Songs/one.wav", 1, "h1"));
        assert!(tree::resolve(&d, "Songs/one.wav").is_some());
    }

    #[test]
    fn litter_is_left_behind() {
        assert!(is_litter("Album/.DS_Store"));
        assert!(is_litter("Thumbs.db"));
        assert!(!is_litter("Album/Thumbs.db.wav"));
    }
}
