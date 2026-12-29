//! Reading files while they arrive (docs/app-files.md, "A song on another
//! computer"): an app names a song's files and when they play; each is on
//! this disk at its full size at once, and its bytes come in the order the
//! song needs them.
//!
//! - [`plan`]: which bytes are needed next, and when the song can start;
//! - [`file`]: a file with holes, and the map that says what is here;
//! - [`lane`]: asking one computer (or the node) for the next bytes, as
//!   many at once as the line carries;
//! - this file: the streams of a connection, and keeping what came whole.
//!
//! What comes is not checked chunk by chunk (its computer would have to
//! read the whole file first to say what it must be). It is checked when
//! it is whole, against the hash; only then is it a file of the cache.

mod file;
mod lane;
mod plan;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use drive_files::space;
use drive_local::proto::Event;
use drive_local::{
    CHUNK, FileFailed, How, LocalFile, Part, StreamFile, StreamProgress, Streaming, Streams,
};
use futures::StreamExt;
use tokio::sync::watch;

use self::plan::{Plan, Want};
use super::cache::{Named, valid_hash};
use super::peer::{Ask, UNKNOWN};
use super::resolve::Source;
use super::{Apps, ConnCtx};
pub use file::{LiveFile, believe_synced, read_at, stats};

/// The most files in one stream.
const FILES_MOST: usize = 4096;
/// How long a computer may take to say what a file is, when nothing says
/// that it is on.
const STAT_WITHIN: Duration = Duration::from_secs(4);
/// The same, when it is.
const STAT_WITHIN_ON: Duration = Duration::from_secs(15);
/// An app told where its song plays more than this away from where it was
/// has jumped: what was asked for is not what it needs now.
const JUMP_MS: u64 = 2000;
/// What stands of files that did not come whole is synced this often.
const SYNC_EVERY: Duration = Duration::from_secs(30);

/// Where a file's bytes can come from.
#[derive(Clone, Debug)]
pub enum Origin {
    Device {
        id: String,
        name: String,
        ask: Ask,
    },
    /// The node, by the content's hash.
    Node {
        hash: String,
    },
}

impl Origin {
    /// One per line: a computer's id, or nothing for the node.
    fn key(&self) -> &str {
        match self {
            Origin::Device { id, .. } => id,
            Origin::Node { .. } => "",
        }
    }

    fn name(&self) -> &str {
        match self {
            Origin::Device { name, .. } => name,
            Origin::Node { .. } => "Drive",
        }
    }
}

/// A file on its way.
pub struct Track {
    pub live: Arc<LiveFile>,
    /// Its time on its computer, in ms: it must stay the same file.
    mtime: i64,
    /// Its content's hash, when known before it is whole.
    hash: Option<String>,
    /// What the app cache remembers it as; none: a content of the tree.
    name: Option<String>,
    /// The first is asked; one that has it not is dropped, one that cannot
    /// be reached goes to the back.
    origins: Mutex<Vec<Origin>>,
    /// Its computer's agent is from before `read`: its bytes come as a
    /// blob, once that computer has hashed it.
    old: AtomicBool,
    blob: tokio::sync::OnceCell<drive_transfer::Source>,
}

impl Track {
    fn origin(&self) -> Option<Origin> {
        self.origins.lock().expect("origins").first().cloned()
    }

    fn comes_from(&self, key: &str) -> bool {
        let o = self.origins.lock().expect("origins");
        o.first().is_some_and(|o| o.key() == key)
    }
}

/// The song's chunks in the order they are needed now.
pub struct Order {
    wants: Vec<Want>,
    plan: Plan,
    /// Counts the jumps: a new one means what is on its way is not needed.
    jumps: u64,
}

/// Files being read while they arrive.
pub struct Live {
    apps: Arc<Apps>,
    /// `None`: it is here, or it cannot be had.
    tracks: Vec<Option<Arc<Track>>>,
    /// Files (and their bytes) that were here from the start.
    had: (u64, u64),
    plan: Mutex<(Vec<Part>, bool)>,
    failed: Mutex<Vec<FileFailed>>,
    at: AtomicU64,
    order: watch::Sender<Arc<Order>>,
    /// Bytes an app waits for: (file, first chunk, end).
    needs: Mutex<Vec<(u32, u32, u32)>>,
    /// Bytes that came.
    came: AtomicU64,
    /// Lines that carry nothing now, and why.
    away: Mutex<HashMap<String, String>>,
    /// The last request that said where it plays: they may be handled out
    /// of order.
    told: AtomicU64,
}

impl Live {
    fn new(
        apps: Arc<Apps>,
        tracks: Vec<Option<Arc<Track>>>,
        had: (u64, u64),
        parts: Vec<Part>,
        parts_only: bool,
        at: u64,
    ) -> Result<Arc<Live>, String> {
        let plan = Plan::new(sizes(&tracks, &[]), &parts, parts_only)?;
        let order = Order {
            wants: plan.order(at),
            plan,
            jumps: 0,
        };
        Ok(Arc::new(Live {
            apps,
            tracks,
            had,
            plan: Mutex::new((parts, parts_only)),
            failed: Mutex::new(Vec::new()),
            at: AtomicU64::new(at),
            order: watch::channel(Arc::new(order)).0,
            needs: Mutex::new(Vec::new()),
            came: AtomicU64::new(0),
            away: Mutex::new(HashMap::new()),
            told: AtomicU64::new(0),
        }))
    }

    fn track(&self, file: u32) -> Option<&Arc<Track>> {
        self.tracks.get(file as usize)?.as_ref()
    }

    /// Order it anew: from `at`, with the parts and files as they are.
    fn reorder(&self, at: u64, jumped: bool) -> Result<(), String> {
        let plan = {
            let (parts, only) = &*self.plan.lock().expect("plan");
            let failed = self.failed.lock().expect("failed");
            Plan::new(sizes(&self.tracks, &failed), parts, *only)?
        };
        let wants = plan.order(at);
        self.order.send_modify(|o| {
            *o = Arc::new(Order {
                wants,
                plan,
                jumps: o.jumps + u64::from(jumped),
            });
        });
        Ok(())
    }

    /// Whether request `id` is the newest of those that say where it plays.
    fn newest(&self, id: u64) -> bool {
        self.told.fetch_max(id, Ordering::AcqRel) <= id
    }

    /// When each part plays, and from where.
    fn set_plan(&self, id: u64, parts: Vec<Part>, at: u64) -> Result<(), String> {
        if !self.newest(id) {
            return Ok(());
        }
        let only = self.plan.lock().expect("plan").1;
        Plan::new(sizes(&self.tracks, &[]), &parts, only)?;
        self.plan.lock().expect("plan").0 = parts;
        self.at.store(at, Ordering::Release);
        self.reorder(at, false)
    }

    /// It plays from `at` now.
    fn play_from(&self, id: u64, at: u64) -> Result<(), String> {
        if !self.newest(id) {
            return Ok(());
        }
        let was = self.at.swap(at, Ordering::AcqRel);
        // Playing on, what was ordered still stands.
        if at < was || at > was + JUMP_MS {
            return self.reorder(at, true);
        }
        Ok(())
    }

    /// Bytes `start..end` of a file, before everything else.
    async fn need(&self, file: u32, start: u64, end: u64) -> Result<(), String> {
        let why = || {
            let failed = self.failed.lock().expect("failed");
            failed
                .iter()
                .find(|f| f.file == file)
                .map(|f| f.error.clone())
        };
        let Some(t) = self.track(file) else {
            return why().map_or(Ok(()), Err);
        };
        let end = end.min(t.live.size);
        if start >= end {
            return Ok(());
        }
        let (a, b) = ((start / CHUNK) as u32, end.div_ceil(CHUNK) as u32);
        if !t.live.has_all(a, b) {
            self.needs.lock().expect("needs").push((file, a, b));
            // (The lanes look at the needs whenever the order is told.)
            self.order.send_modify(|_| {});
        }
        let here = t.live.wait_for(a, b);
        tokio::pin!(here);
        loop {
            tokio::select! {
                () = &mut here => return Ok(()),
                () = tokio::time::sleep(Duration::from_millis(500)) => {
                    if let Some(e) = why() {
                        return Err(e);
                    }
                }
            }
        }
    }

    /// `file` cannot be had any more.
    fn fail(&self, file: u32, error: String) {
        {
            let mut failed = self.failed.lock().expect("failed");
            if failed.iter().any(|f| f.file == file) {
                return;
            }
            tracing::info!(apps.outcome = "failed", apps.error = %error, "a file of a stream cannot be had");
            failed.push(FileFailed { file, error });
        }
        let _ = self.reorder(self.at.load(Ordering::Acquire), false);
    }

    fn whole(&self) -> bool {
        self.tracks.iter().flatten().all(|t| t.live.whole())
    }

    fn progress(&self, stream: u64, rate: u64) -> StreamProgress {
        let order = self.order.borrow().clone();
        let at = self.at.load(Ordering::Acquire);
        let s = order.plan.standing(&order.wants, at, rate, |f, c| {
            self.track(f).is_none_or(|t| t.live.has(c))
        });
        let error = self
            .tracks
            .iter()
            .flatten()
            .filter(|t| !t.live.whole())
            .find_map(|t| {
                let away = self.away.lock().expect("away");
                away.get(t.origin()?.key()).cloned()
            });
        StreamProgress {
            stream,
            files: self.tracks.len() as u64,
            files_done: self.had.0
                + self
                    .tracks
                    .iter()
                    .flatten()
                    .filter(|t| t.live.whole())
                    .count() as u64,
            bytes: self.had.1 + s.bytes,
            bytes_done: self.had.1 + s.bytes_done,
            rate,
            at_ms: at,
            ready_ms: s.ready_ms,
            wait_ms: s.wait_ms,
            failed: self.failed.lock().expect("failed").clone(),
            error,
            done: s.bytes == s.bytes_done,
        }
    }

    /// The lines its files come over.
    fn lanes(&self) -> HashSet<String> {
        self.tracks
            .iter()
            .flatten()
            .filter(|t| !t.live.whole())
            .flat_map(|t| {
                let o = t.origins.lock().expect("origins");
                o.iter().map(|o| o.key().to_string()).collect::<Vec<_>>()
            })
            .collect()
    }
}

/// When the app is done with it: what came whole is checked and kept, what
/// did not is synced, to go on from there the next time.
impl Drop for Live {
    fn drop(&mut self) {
        let tracks: Vec<Arc<Track>> = self.tracks.drain(..).flatten().collect();
        let apps = self.apps.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current()
            && !tracks.is_empty()
        {
            rt.spawn(async move { apps.settle(tracks).await });
        }
    }
}

fn sizes(tracks: &[Option<Arc<Track>>], failed: &[FileFailed]) -> Vec<u64> {
    let mut sizes: Vec<u64> = tracks
        .iter()
        .map(|t| t.as_ref().map_or(0, |t| t.live.size))
        .collect();
    for f in failed {
        if let Some(s) = sizes.get_mut(f.file as usize) {
            *s = 0;
        }
    }
    sizes
}

/// Bytes per second over the last few seconds.
#[derive(Default)]
struct Rate(std::collections::VecDeque<(Instant, u64)>);

impl Rate {
    const OVER: Duration = Duration::from_secs(3);

    /// `total` bytes came until now.
    fn told(&mut self, total: u64) {
        if total == 0 {
            return;
        }
        let now = Instant::now();
        self.0.push_back((now, total));
        while self.0.len() > 2 && now - self.0[1].0 > Self::OVER {
            self.0.pop_front();
        }
    }

    /// 0: not known yet.
    fn now(&self) -> u64 {
        let (Some((t0, a)), Some((t1, b))) = (self.0.front(), self.0.back()) else {
            return 0;
        };
        let secs = (*t1 - *t0).as_secs_f64();
        if secs < 0.4 {
            return 0;
        }
        ((b - a) as f64 / secs) as u64
    }
}

// ── one connection's streams ────────────────────────────────────────────

/// Answer a stream request with its files, then run it as a task of the
/// connection.
pub(crate) async fn start(c: Arc<ConnCtx>, id: u64, w: Streaming) {
    if w.targets.len() > FILES_MOST {
        return c.answer(
            id,
            Err(format!("more than {FILES_MOST} files in one stream")),
        );
    }
    let apps = &c.apps;
    let got: Vec<(StreamFile, Option<Arc<Track>>)> = futures::stream::iter(w.targets.clone())
        .map(|t| async move { apps.stream_file(t).await })
        .buffered(32)
        .collect()
        .await;
    let (mut files, mut tracks) = (Vec::new(), Vec::new());
    let (mut had, mut failed) = ((0, 0), Vec::new());
    for (i, (mut f, t)) in got.into_iter().enumerate() {
        if let Some(file) = &f.file
            && let Err(e) = apps.hold_file(c.id, &f.target, &format!("stream #{id}"), file)
        {
            (f.file, f.error) = (None, Some(e));
        }
        match (&f.file, &t) {
            (Some(file), None) => had = (had.0 + 1, had.1 + file.size),
            (None, _) => failed.push(FileFailed {
                file: i as u32,
                error: f.error.clone().unwrap_or_default(),
            }),
            _ => {}
        }
        tracks.push(t.filter(|_| f.file.is_some()));
        files.push(f);
    }
    let need: u64 = tracks.iter().flatten().map(|t| t.live.left()).sum();
    apps.room_for(need);
    let s = match Live::new(apps.clone(), tracks, had, w.parts, w.parts_only, w.at_ms) {
        Ok(s) => s,
        Err(e) => return c.answer(id, Err(e)),
    };
    *s.failed.lock().expect("failed") = failed;
    tracing::info!(
        apps.app = %c.app,
        apps.stream = id,
        apps.files = files.len(),
        apps.here = had.0,
        apps.need = need,
        "files are read while they arrive"
    );
    c.streams.lock().expect("streams").insert(id, s.clone());
    c.answer(id, Ok(super::json(Streams { stream: id, files })));
    let c2 = c.clone();
    let task = tokio::spawn(async move { run(c2, id, s).await });
    c.tasks
        .lock()
        .expect("tasks")
        .insert(id, task.abort_handle());
}

/// The app is done with stream `stream`.
pub(crate) fn end(c: &ConnCtx, stream: u64) {
    if let Some(t) = c.tasks.lock().expect("tasks").remove(&stream) {
        t.abort();
    }
    c.streams.lock().expect("streams").remove(&stream);
}

fn of(c: &ConnCtx, stream: u64) -> Result<Arc<Live>, String> {
    c.streams
        .lock()
        .expect("streams")
        .get(&stream)
        .cloned()
        .ok_or_else(|| format!("no stream {stream} here"))
}

pub(crate) fn set_plan(
    c: &ConnCtx,
    id: u64,
    stream: u64,
    parts: Vec<Part>,
    at: u64,
) -> Result<(), String> {
    of(c, stream)?.set_plan(id, parts, at)
}

pub(crate) fn play_from(c: &ConnCtx, id: u64, stream: u64, at: u64) -> Result<(), String> {
    of(c, stream)?.play_from(id, at)
}

pub(crate) async fn need(
    c: &ConnCtx,
    stream: u64,
    file: u32,
    start: u64,
    end: u64,
) -> Result<(), String> {
    of(c, stream)?.need(file, start, end).await
}

async fn run(c: Arc<ConnCtx>, id: u64, s: Arc<Live>) {
    let mut lanes = tokio::task::JoinSet::new();
    for key in s.lanes() {
        lanes.spawn(lane::run(s.clone(), key));
    }
    let mut rate = Rate::default();
    let mut last = None;
    let mut synced = Instant::now();
    let mut settled = false;
    loop {
        rate.told(s.came.load(Ordering::Acquire));
        let p = s.progress(id, rate.now());
        // While it may start any moment, that is said sooner.
        let wait = if p.done || p.ready_ms > 4000 { 250 } else { 50 };
        if p.done && !settled && s.whole() {
            settled = true;
            let (apps, tracks) = (s.apps.clone(), s.tracks.iter().flatten().cloned().collect());
            tokio::spawn(async move { apps.settle(tracks).await });
        }
        if last.as_ref() != Some(&p) {
            c.event(Event::Stream(p.clone()));
            last = Some(p);
        }
        if synced.elapsed() > SYNC_EVERY && !settled {
            synced = Instant::now();
            let tracks: Vec<_> = s.tracks.iter().flatten().cloned().collect();
            tokio::task::spawn_blocking(move || sync(&tracks));
        }
        tokio::time::sleep(Duration::from_millis(wait)).await;
    }
}

fn sync(tracks: &[Arc<Track>]) {
    for t in tracks {
        if let Err(e) = t.live.sync() {
            tracing::warn!(error = %e, "what came of a file could not be synced to the disk");
        }
    }
}

// ── the files ───────────────────────────────────────────────────────────

/// What a target is, before it is a file here.
struct Found {
    size: u64,
    mtime: i64,
    hash: Option<String>,
    name: Option<String>,
    origins: Vec<Origin>,
    /// Set: its computer's agent is from before `read`.
    blob: Option<drive_transfer::Source>,
}

enum Is {
    Here(PathBuf, u64, Option<String>, How),
    There(Found),
}

impl Apps {
    async fn stream_file(&self, target: String) -> (StreamFile, Option<Arc<Track>>) {
        match self.arriving(&target).await {
            Ok((file, track)) => (
                StreamFile {
                    map: track.as_ref().map(|t| t.live.map_path.clone()),
                    from: track.as_ref().and_then(|t| match t.origin()? {
                        Origin::Device { name, .. } => Some(name),
                        Origin::Node { .. } => None,
                    }),
                    target,
                    file: Some(file),
                    error: None,
                },
                track,
            ),
            Err(e) => (
                StreamFile {
                    target,
                    file: None,
                    map: None,
                    from: None,
                    error: Some(e),
                },
                None,
            ),
        }
    }

    async fn arriving(&self, target: &str) -> Result<(LocalFile, Option<Arc<Track>>), String> {
        let src = self.resolve(target).await?;
        let there = match self.is_where(&src).await? {
            Is::Here(path, size, hash, how) => {
                let mut f = LocalFile::at(path, size, hash, how);
                self.name_it(target, &src, &mut f, false).await;
                return Ok((f, None));
            }
            Is::There(f) => f,
        };
        let mut f = LocalFile::at(
            PathBuf::new(),
            there.size,
            there.hash.clone(),
            How::Arriving,
        );
        self.name_it(target, &src, &mut f, false).await;
        let ext = f.name.rsplit_once('.').map_or("", |(_, e)| e);
        let live = self
            .live_file(&there, ext)
            .map_err(|e| format!("this computer's disk: {e}"))?;
        f.path = live.path.clone();
        let track = Track {
            live,
            mtime: there.mtime,
            hash: there.hash,
            name: there.name,
            origins: Mutex::new(there.origins),
            old: AtomicBool::new(there.blob.is_some()),
            blob: tokio::sync::OnceCell::new_with(there.blob),
        };
        Ok((f, Some(Arc::new(track))))
    }

    /// The live file of what was found: the one another stream has open,
    /// else the one on disk.
    fn live_file(&self, f: &Found, ext: &str) -> std::io::Result<Arc<LiveFile>> {
        let id = file::id_of(&match (&f.name, &f.hash) {
            (Some(name), _) => format!("{name}|{}|{}", f.size, f.mtime),
            (None, hash) => format!("b:{}", hash.as_deref().unwrap_or_default()),
        });
        let mut open = self.live.lock().expect("live");
        open.retain(|_, f| f.strong_count() > 0);
        if let Some(l) = open.get(&id).and_then(std::sync::Weak::upgrade)
            && !l.is_kept()
        {
            return Ok(l);
        }
        let mtime = f.name.is_some().then_some(f.mtime);
        let l = Arc::new(LiveFile::open(
            &self.cache.live_dir(),
            &id,
            ext,
            f.size,
            mtime,
        )?);
        open.insert(id, Arc::downgrade(&l));
        Ok(l)
    }

    async fn is_where(&self, src: &Source) -> Result<Is, String> {
        match src {
            Source::Local { path, size } => Ok(Is::Here(path.clone(), *size, None, How::Local)),
            Source::Tree { hash, size } => self.content_is(hash, Some(*size)).await,
            Source::Content { hash } => self.content_is(hash, None).await,
            Source::Remote {
                device,
                device_name,
                ask,
                name,
                ..
            } => self.remote_is(device, device_name, ask, name).await,
        }
    }

    /// A copy of `hash` in one of this device's caches.
    fn cached(&self, hash: &str) -> Option<Is> {
        if let Some((p, size)) = self.cache.get(hash) {
            return Some(Is::Here(p, size, Some(hash.into()), How::Cached));
        }
        let p = self.a.cache_path(hash).ok()?;
        let size = std::fs::metadata(&p).ok()?.len();
        Some(Is::Here(p, size, Some(hash.into()), How::Cached))
    }

    async fn content_is(&self, hash: &str, size: Option<u64>) -> Result<Is, String> {
        if let Some(here) = self.cached(hash) {
            return Ok(here);
        }
        let me = self.a.device_id();
        let names: HashMap<String, String> = space::devices(&self.a.space)
            .into_iter()
            .map(|d| (d.id, d.name))
            .collect();
        let endpoints = space::endpoints(&self.a.space);
        let on = crate::daemon::online_devices(&self.a);
        let mut keepers: Vec<String> = space::holders(&self.a.space, hash)
            .into_iter()
            .filter(|(who, how)| *who != me && (how == "local" || how == "pinned"))
            .map(|(who, _)| who)
            .filter(|who| endpoints.contains_key(who))
            .collect();
        // Computers that are on, then the node, then the others.
        keepers.sort_by_key(|k| !on.contains(k));
        let mut origins: Vec<Origin> = keepers
            .iter()
            .map(|id| Origin::Device {
                id: id.clone(),
                name: names.get(id).cloned().unwrap_or_else(|| id.clone()),
                ask: Ask::Blob(hash.into()),
            })
            .collect();
        let first_off = keepers.iter().take_while(|k| on.contains(*k)).count();
        origins.insert(first_off, Origin::Node { hash: hash.into() });
        let size = match size {
            Some(n) => n,
            None => self
                .size_from(&keepers, hash)
                .await
                .ok_or("only a file named by its place can be read while it arrives")?,
        };
        Ok(Is::There(Found {
            size,
            mtime: 0,
            hash: Some(hash.into()),
            name: None,
            origins,
            blob: None,
        }))
    }

    async fn size_from(&self, keepers: &[String], hash: &str) -> Option<u64> {
        for k in keepers {
            let stat = Ask::Stat(Box::new(Ask::Blob(hash.into())));
            if let Ok(Ok((_, ans))) = tokio::time::timeout(STAT_WITHIN, self.ask(k, &stat)).await
                && ans.err.is_none()
            {
                return Some(ans.size);
            }
        }
        None
    }

    async fn remote_is(
        &self,
        device: &str,
        device_name: &str,
        ask: &Ask,
        name: &str,
    ) -> Result<Is, String> {
        let within = if crate::daemon::online_devices(&self.a).contains(device) {
            STAT_WITHIN_ON
        } else {
            STAT_WITHIN
        };
        let stat = Ask::Stat(Box::new(ask.clone()));
        let asked = tokio::time::timeout(within, self.ask(device, &stat))
            .await
            .unwrap_or_else(|_| Err("no answer in time".into()));
        let (addr, mut ans) = match asked {
            Ok(got) => got,
            Err(e) => {
                tracing::debug!(error = %e, "a computer of a streamed file cannot be reached");
                // Off: the copy fetched last time, if any.
                return self
                    .cache
                    .named(name)
                    .and_then(|n| self.cached(&n.hash))
                    .ok_or_else(|| {
                        format!(
                            "{device_name} can't be reached, and this file isn't on this computer"
                        )
                    });
            }
        };
        let old = ans.err.as_deref() == Some(UNKNOWN);
        if old {
            // An older agent: it reads the file before it says anything.
            ans = self.ask(device, ask).await?.1;
        }
        if let Some(e) = ans.err {
            return Err(format!("{device_name}: {e}"));
        }
        let hash = ans.hash.filter(|h| valid_hash(h));
        // The same file as the copy kept here.
        let known = self
            .cache
            .named(name)
            .filter(|n| n.size == ans.size && n.mtime == ans.mtime)
            .map(|n| n.hash);
        if let Some(here) = hash.iter().chain(&known).find_map(|h| self.cached(h)) {
            return Ok(here);
        }
        let blob = match (&hash, old) {
            (Some(h), true) => Some(drive_transfer::Source {
                addr,
                hash: h.parse().map_err(|_| "a bad hash")?,
                size: ans.size,
            }),
            _ => None,
        };
        Ok(Is::There(Found {
            size: ans.size,
            mtime: ans.mtime,
            hash,
            name: Some(name.to_string()),
            origins: vec![Origin::Device {
                id: device.into(),
                name: device_name.into(),
                ask: ask.clone(),
            }],
            blob,
        }))
    }

    /// Room in the cache for `need` more bytes.
    fn room_for(&self, need: u64) {
        if need == 0 {
            return;
        }
        let leases = self.a.leases.clone();
        if !self.cache.make_room(need, &|h: &str| leases.holds_hash(h)) {
            tracing::warn!(
                apps.need = need,
                "the app cache has no room within its budget; files are streamed anyway"
            );
        }
        let open: HashSet<String> = {
            let live = self.live.lock().expect("live");
            live.iter()
                .filter(|(_, f)| f.strong_count() > 0)
                .map(|(id, _)| id.clone())
                .collect()
        };
        file::trim(&self.cache.live_dir(), self.cache.budget() / 2, &open);
    }

    /// Check what came whole and keep it as any fetched file; sync the
    /// rest. One file at a time, and one stream after the other: a song is
    /// playing from the same disk.
    async fn settle(&self, tracks: Vec<Arc<Track>>) {
        let lock = self.lock("settle");
        let _one = lock.lock().await;
        for t in tracks {
            if t.live.is_kept() {
                continue;
            }
            if !t.live.whole() {
                let _ = tokio::task::spawn_blocking(move || sync(&[t])).await;
                continue;
            }
            match self.check_and_keep(&t).await {
                Ok(()) => t.live.set_kept(),
                Err(e) => tracing::warn!(
                    apps.outcome = "unchecked",
                    apps.error = %e,
                    "a file that arrived could not be checked and kept"
                ),
            }
        }
    }

    async fn check_and_keep(&self, t: &Track) -> Result<(), String> {
        let hash = match (&t.hash, t.origin()) {
            (Some(h), _) => h.clone(),
            (None, Some(Origin::Device { id, ask, .. })) => {
                let (_, ans) = self.ask(&id, &ask).await?;
                if ans.hash.is_some() && (ans.size, ans.mtime) != (t.live.size, t.mtime) {
                    return Err("it changed on its computer since".into());
                }
                ans.hash
                    .filter(|h| valid_hash(h))
                    .ok_or_else(|| ans.err.unwrap_or_else(|| "no answer".into()))?
            }
            _ => return Err("nobody says what it must be".into()),
        };
        let live = t.live.clone();
        let came = tokio::task::spawn_blocking(move || {
            live.sync()?;
            drive_files::hash::of_file(&live.path)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        if came != hash {
            t.live.forget().map_err(|e| e.to_string())?;
            return Err("what came is not the file it should be; it comes again".into());
        }
        let lock = self.lock(&hash);
        let _g = lock.lock().await;
        match &t.name {
            Some(name) => {
                let leases = self.a.leases.clone();
                if !self.cache.has(&hash) {
                    self.cache
                        .take_in(&hash, t.live.size, &t.live.path, &|h: &str| {
                            leases.holds_hash(h)
                        })
                        .map_err(|e| e.to_string())?;
                }
                self.cache.remember(
                    name,
                    Named {
                        hash,
                        size: t.live.size,
                        mtime: t.mtime,
                    },
                );
            }
            None => {
                let path = self.a.cache_path(&hash)?;
                if !path.is_file() {
                    let part = path.with_extension("part");
                    super::cache::link(&t.live.path, &part)
                        .and_then(|()| std::fs::rename(&part, &path))
                        .map_err(|e| e.to_string())?;
                }
                let me = self.a.device_id();
                let _ = space::set_held(&self.a.space, &me, &hash, Some("local"));
                self.a.commit_space();
            }
        }
        Ok(())
    }
}
