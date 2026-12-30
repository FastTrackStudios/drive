//! One line: a computer's, or the node's. It carries as much at once as
//! the line holds for a moment and no more, so what is needed next is
//! never far behind what was asked for before.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use drive_local::CHUNK;
use futures::StreamExt;
use iroh::endpoint::{ReadError, RecvStream};
use tokio::task::JoinSet;

use super::file::{Asked, LiveFile};
use super::plan::{RUN_MOST, UNPLAYED, Want};
use super::{Live, Order, Origin, Rate, Track};
use crate::apps::peer::{Answer, Ask, UNKNOWN};

/// The most answers on their way at once from a computer (a connection
/// takes a hundred), and from the node.
const MOST: usize = 48;
const MOST_NODE: usize = 8;
/// Bytes on their way at once: this long a stretch of what the line
/// carries, within these bounds.
const AHEAD: f64 = 0.4;
const FIRST: u64 = 1536 << 10;
const LEAST: u64 = 768 << 10;
const BYTES_MOST: u64 = 24 << 20;
/// Nothing came for this long while something was asked for: the line is
/// dead, though it did not say so. (A sleeping disk takes ten seconds.)
const SILENT: Duration = Duration::from_secs(15);
/// The same for a computer that has to hash each file first.
const SILENT_OLD: Duration = Duration::from_secs(120);
const TICK: Duration = Duration::from_millis(250);

/// Why a run of bytes did not come.
enum Fault {
    /// The line is down: later, or from elsewhere.
    Away(String),
    /// It has not got them, or not of that file: from elsewhere, or never.
    Refused(String),
    /// It ended before all of it came, though the line is fine.
    Short,
    /// This computer's disk takes no more.
    Disk(String),
}

/// An answer that ends early this often will not come whole.
const SHORT_MOST: u32 = 3;

fn away(e: impl std::fmt::Display) -> Fault {
    Fault::Away(e.to_string())
}

/// What is on its way over a line.
#[derive(Default)]
struct Load {
    /// Bytes asked for and not here.
    asked: AtomicU64,
    /// Bytes that came, ever.
    came: AtomicU64,
    moved: tokio::sync::Notify,
}

/// Chunks to fetch.
struct Run {
    file: u32,
    track: Arc<Track>,
    origin: Origin,
    chunks: Range<u32>,
    rank: i32,
    _asked: Asked,
}

/// How many bytes may be on their way at `rate` bytes a second.
fn load_for(rate: u64) -> u64 {
    match rate {
        0 => FIRST,
        r => ((r as f64 * AHEAD) as u64).clamp(LEAST, BYTES_MOST),
    }
}

/// The rank of `n` chunks from `w` on: what plays sooner goes first; what
/// has been played by `at`, or never is, last. It is by where they play,
/// counted from `from`, not by how soon that is now: what is asked for later
/// then never overtakes what plays before it and still waits.
fn rank_of(w: &Want, n: u32, at: u64, from: u64) -> i32 {
    const LAST: i32 = 1_000_000;
    // (Played by to its end: one the playhead is in is needed most.)
    let over = w.due.saturating_add(w.ms.saturating_mul(n.into()));
    if w.due == UNPLAYED || over <= at {
        return -LAST;
    }
    let ms = w.due.saturating_sub(from);
    -i32::try_from(ms / 250).unwrap_or(LAST).min(LAST - 1)
}

impl Live {
    fn next_need(&self, key: &str) -> Option<Run> {
        let mut needs = self.needs.lock().expect("needs");
        let mut i = 0;
        while let Some((file, a, b)) = needs.get(i).copied() {
            let Some(t) = self.track(file) else {
                needs.swap_remove(i);
                continue;
            };
            let Some(from) = (a..b).find(|c| !t.live.has(*c)) else {
                needs.swap_remove(i);
                continue;
            };
            let Some(origin) = t.origin().filter(|o| o.key() == key) else {
                i += 1;
                continue;
            };
            // (Also when it is on its way already: that may be far back in
            // a long run.)
            let end = b.min(from + RUN_MOST);
            if end < b {
                needs[i] = (file, end, b);
            } else {
                needs.swap_remove(i);
            }
            return Some(Run {
                file,
                track: t.clone(),
                origin,
                chunks: from..end,
                rank: 1,
                _asked: t.live.ask(from, end),
            });
        }
        None
    }

    /// The next chunks this line should bring, from place `i` of the order.
    fn next(&self, key: &str, order: &Order, i: &mut usize, full: bool) -> Option<Run> {
        if let Some(run) = self.next_need(key) {
            return Some(run);
        }
        if full {
            return None;
        }
        while let Some(w) = order.wants.get(*i) {
            *i += 1;
            let Some(t) = self.track(w.file) else {
                continue;
            };
            if !t.live.open_to_ask(w.chunk) || !t.comes_from(key) {
                continue;
            }
            let Some(origin) = t.origin() else { continue };
            let at = self.at.load(Ordering::Acquire);
            let most = w.together(at);
            let mut end = w.chunk + 1;
            while end <= w.last && end - w.chunk < most && t.live.open_to_ask(end) {
                end += 1;
            }
            return Some(Run {
                file: w.file,
                track: t.clone(),
                origin,
                chunks: w.chunk..end,
                rank: rank_of(w, end - w.chunk, at, order.from),
                _asked: t.live.ask(w.chunk, end),
            });
        }
        None
    }

    /// Line `key` carries nothing: what can come from elsewhere does.
    fn gone(&self, key: &str, why: String) {
        let mut name = String::new();
        let mut moved = false;
        for t in self.tracks.iter().flatten() {
            let mut o = t.origins.lock().expect("origins");
            if o.first().is_some_and(|o| o.key() == key) {
                name = o[0].name().to_string();
                if o.len() > 1 {
                    o.rotate_left(1);
                    moved = true;
                }
            }
        }
        let known = self.away.lock().expect("away").insert(key.into(), why);
        if known.is_none() {
            tracing::info!(apps.from = %name, "a line of a stream went down");
        }
        if moved {
            self.order.send_modify(|_| {});
        }
    }

    fn back(&self, key: &str) {
        self.away.lock().expect("away").remove(key);
    }

    /// The origin `key` cannot give `file`: another does, or nobody.
    fn turned_down(&self, file: u32, key: &str, why: String) {
        let Some(t) = self.track(file) else { return };
        let left = {
            let mut o = t.origins.lock().expect("origins");
            if o.len() > 1 {
                o.retain(|o| o.key() != key);
            } else if o.first().is_some_and(|o| o.key() == key) {
                o.clear();
            }
            o.len()
        };
        match left {
            0 => self.fail(file, why),
            _ => self.order.send_modify(|_| {}),
        }
    }

    fn silent_after(&self, key: &str) -> Duration {
        let old = self
            .tracks
            .iter()
            .flatten()
            .any(|t| t.comes_from(key) && t.old.load(Ordering::Acquire));
        if old { SILENT_OLD } else { SILENT }
    }
}

/// Bring what the song needs over line `key`, until the stream ends.
pub(super) async fn run(s: Arc<Live>, key: String) {
    let mut turns = s.order.subscribe();
    let mut order = turns.borrow_and_update().clone();
    let load = Arc::new(Load::default());
    let mut set: JoinSet<(u32, Result<(), Fault>)> = JoinSet::new();
    let most = if key.is_empty() { MOST_NODE } else { MOST };
    let mut rate = Rate::default();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (mut i, mut tries) = (0, 0u32);
    let mut pause = Instant::now();
    let (mut seen, mut last) = (0, Instant::now());
    loop {
        if pause <= Instant::now() {
            while set.len() < most {
                let full = load.asked.load(Ordering::Acquire) >= load_for(rate.now());
                let Some(run) = s.next(&key, &order, &mut i, full) else {
                    break;
                };
                if set.is_empty() {
                    last = Instant::now();
                }
                set.spawn(fetch(s.clone(), run, load.clone()));
            }
        }
        let fault = tokio::select! {
            Some(done) = set.join_next(), if !set.is_empty() => match done {
                Ok((_, Ok(()))) | Err(_) => None,
                Ok((file, Err(Fault::Refused(why)))) => {
                    s.turned_down(file, &key, why);
                    i = 0;
                    None
                }
                Ok((file, Err(Fault::Short))) => {
                    if let Some(t) = s.track(file)
                        && t.short.fetch_add(1, Ordering::AcqRel) + 1 >= SHORT_MOST
                    {
                        s.turned_down(file, &key, "only a part of it comes".into());
                    }
                    i = 0;
                    None
                }
                Ok((_, Err(Fault::Away(why)))) => {
                    tracing::debug!(error = %why, "a line of a stream failed");
                    Some(format!("{} can't be reached", line_name(&s, &key)))
                }
                Ok((_, Err(Fault::Disk(why)))) => Some(why),
            },
            told = turns.changed() => {
                if told.is_err() {
                    return;
                }
                let new = turns.borrow_and_update().clone();
                if new.jumps != order.jumps {
                    // What is on its way was for another place.
                    set.shutdown().await;
                }
                if !Arc::ptr_eq(&new, &order) {
                    order = new;
                }
                i = 0;
                None
            }
            () = load.moved.notified() => None,
            _ = tick.tick() => {
                let came = load.came.load(Ordering::Acquire);
                rate.told(came);
                if came > seen {
                    (seen, last, tries) = (came, Instant::now(), 0);
                    s.back(&key);
                }
                // What did not come, or another stream asked for and gave
                // up on.
                i = 0;
                (!set.is_empty() && last.elapsed() > s.silent_after(&key))
                    .then(|| format!("{} doesn't answer", line_name(&s, &key)))
            }
        };
        if let Some(why) = fault {
            // One line, so what else is on its way over it is lost too.
            set.shutdown().await;
            hang_up(&s, &key);
            rate = Rate::default();
            tries += 1;
            pause = Instant::now() + Duration::from_millis(250 << tries.min(4));
            i = 0;
            s.gone(&key, why);
        }
    }
}

fn line_name(s: &Live, key: &str) -> String {
    s.tracks
        .iter()
        .flatten()
        .find_map(|t| {
            let o = t.origins.lock().expect("origins");
            o.iter().find(|o| o.key() == key).map(|o| o.name().into())
        })
        .unwrap_or_else(|| "Drive".into())
}

/// The next ask dials again.
fn hang_up(s: &Live, key: &str) {
    if !key.is_empty()
        && let Ok(addr) = s.apps.device_addr(key)
    {
        s.apps.hang_up(&addr.id);
    }
}

/// The bytes of a run, written as they come.
struct Fill {
    live: Arc<LiveFile>,
    /// The next chunk to write, and what came of it so far.
    next: u32,
    buf: Vec<u8>,
    start: u64,
    end: u64,
    load: Arc<Load>,
    /// Bytes of this run still counted as asked for.
    left: u64,
    all: Arc<Live>,
}

impl Fill {
    fn new(run: &Run, load: Arc<Load>, all: Arc<Live>) -> Fill {
        let start = u64::from(run.chunks.start) * CHUNK;
        let end = (u64::from(run.chunks.end) * CHUNK).min(run.track.live.size);
        load.asked.fetch_add(end - start, Ordering::AcqRel);
        Fill {
            live: run.track.live.clone(),
            next: run.chunks.start,
            buf: Vec::new(),
            start,
            end,
            load,
            left: end - start,
            all,
        }
    }

    async fn push(&mut self, bytes: &[u8]) -> Result<(), Fault> {
        self.buf.extend_from_slice(bytes);
        let got = u64::from(self.next) * CHUNK + self.buf.len() as u64;
        if got > self.end {
            return Err(Fault::Refused("more came than was asked for".into()));
        }
        let n = if got == self.end {
            self.buf.len()
        } else {
            self.buf.len() / CHUNK as usize * CHUNK as usize
        };
        if n == 0 {
            return Ok(());
        }
        let rest = self.buf.split_off(n);
        let piece = std::mem::replace(&mut self.buf, rest);
        let (live, first) = (self.live.clone(), self.next);
        tokio::task::spawn_blocking(move || live.put(first, &piece))
            .await
            .map_err(away)?
            .map_err(|e| {
                Fault::Disk(match e.kind() {
                    std::io::ErrorKind::StorageFull => "this computer's disk is full".into(),
                    _ => format!("this computer's disk: {e}"),
                })
            })?;
        let n = n as u64;
        self.next += n.div_ceil(CHUNK) as u32;
        self.left -= n;
        self.load.asked.fetch_sub(n, Ordering::AcqRel);
        self.load.came.fetch_add(n, Ordering::AcqRel);
        self.load.moved.notify_one();
        self.all.came.fetch_add(n, Ordering::AcqRel);
        Ok(())
    }

    fn done(&self) -> Result<(), Fault> {
        if self.left == 0 {
            return Ok(());
        }
        Err(Fault::Short)
    }
}

impl Drop for Fill {
    fn drop(&mut self) {
        self.load.asked.fetch_sub(self.left, Ordering::AcqRel);
    }
}

async fn fetch(s: Arc<Live>, run: Run, load: Arc<Load>) -> (u32, Result<(), Fault>) {
    let mut fill = Fill::new(&run, load, s.clone());
    let got = match &run.origin {
        Origin::Device { id, ask, .. } => from_device(&s, &run, id, ask, &mut fill).await,
        Origin::Node { hash } => from_node(&s, hash, &mut fill).await,
    };
    (run.file, got)
}

async fn from_device(
    s: &Live,
    run: &Run,
    id: &str,
    ask: &Ask,
    fill: &mut Fill,
) -> Result<(), Fault> {
    let t = &run.track;
    if t.old.load(Ordering::Acquire) {
        return blob_from_device(s, t, id, ask, fill).await;
    }
    let read = Ask::Read {
        of: Box::new(ask.clone()),
        start: fill.start,
        end: fill.end,
        size: t.live.size,
        mtime: t.mtime,
        rank: run.rank,
    };
    let addr = s.apps.device_addr(id).map_err(Fault::Refused)?;
    let conn = s.apps.peer_conn(&addr).await.map_err(Fault::Away)?;
    let (mut send, mut recv) = conn.open_bi().await.map_err(away)?;
    send.write_all(&serde_json::to_vec(&read).expect("an ask serializes"))
        .await
        .map_err(away)?;
    send.finish().map_err(away)?;
    let (answer, first) = head(&mut recv).await?;
    match answer.err {
        Some(e) if e == UNKNOWN => {
            t.old.store(true, Ordering::Release);
            return blob_from_device(s, t, id, ask, fill).await;
        }
        Some(e) => return Err(Fault::Refused(e)),
        None => {}
    }
    fill.push(&first).await?;
    while let Some(b) = recv.read_chunk(CHUNK as usize).await.map_err(read_fault)? {
        fill.push(&b).await?;
    }
    fill.done()
}

fn read_fault(e: ReadError) -> Fault {
    match e {
        // It answered and then could not read on.
        ReadError::Reset(_) => Fault::Refused("the file changed on its computer".into()),
        e => away(e),
    }
}

/// An answer's first line, and what came with it of what follows.
async fn head(recv: &mut RecvStream) -> Result<(Answer, Vec<u8>), Fault> {
    let mut line = Vec::new();
    let mut rest = Vec::new();
    while let Some(b) = recv.read_chunk(CHUNK as usize).await.map_err(read_fault)? {
        if let Some(i) = b.iter().position(|b| *b == b'\n') {
            line.extend_from_slice(&b[..i]);
            rest.extend_from_slice(&b[i + 1..]);
            break;
        }
        line.extend_from_slice(&b);
        if line.len() as u64 > CHUNK {
            break;
        }
    }
    if line.is_empty() {
        return Err(away("no answer"));
    }
    let answer = serde_json::from_slice(&line)
        .map_err(|_| Fault::Refused("an answer of the wrong shape".into()))?;
    Ok((answer, rest))
}

/// From an agent that knows no `read`: as a blob, which it hashes first.
async fn blob_from_device(
    s: &Live,
    t: &Track,
    id: &str,
    ask: &Ask,
    fill: &mut Fill,
) -> Result<(), Fault> {
    let src =
        t.blob
            .get_or_try_init(|| async {
                let (addr, ans) = s.apps.ask(id, ask).await.map_err(Fault::Away)?;
                if ans.err.is_none() && ans.size != t.live.size {
                    return Err(Fault::Refused("the file changed on its computer".into()));
                }
                let hash = ans.hash.and_then(|h| h.parse().ok()).ok_or_else(|| {
                    Fault::Refused(ans.err.unwrap_or_else(|| "a bad answer".into()))
                })?;
                Ok(drive_transfer::Source {
                    addr,
                    hash,
                    size: ans.size,
                })
            })
            .await?;
    let fetcher = s.apps.fetcher().map_err(Fault::Away)?;
    let mut bytes = std::pin::pin!(fetcher.stream(src.clone(), fill.start, fill.end - 1));
    while let Some(b) = bytes.next().await {
        let b = b.map_err(|e| match drive_transfer::is_mismatch(&e) {
            true => Fault::Refused("the file changed on its computer".into()),
            false => away(e),
        })?;
        fill.push(&b).await?;
    }
    fill.done()
}

async fn from_node(s: &Live, hash: &str, fill: &mut Fill) -> Result<(), Fault> {
    let a = &s.apps.a;
    let url = format!("{}/blobs/{hash}", a.cfg.lock().expect("cfg").node_http());
    let mut resp = a
        .http()
        .get(url)
        .header("Range", format!("bytes={}-{}", fill.start, fill.end - 1))
        .send()
        .await
        .map_err(away)?;
    let whole = fill.start == 0 && fill.end == fill.live.size;
    match resp.status().as_u16() {
        206 => {}
        200 if whole => {}
        404 => return Err(Fault::Refused("Drive doesn't have it".into())),
        401 | 403 => {
            return Err(Fault::Refused(
                "Drive doesn't let this computer have it".into(),
            ));
        }
        // Too busy, or not well: later. Any other no is about this file.
        n @ (408 | 429 | 500..) => return Err(away(format!("the node answered {n}"))),
        n => return Err(Fault::Refused(format!("Drive answered {n}"))),
    }
    while let Some(b) = resp.chunk().await.map_err(away)? {
        fill.push(&b).await?;
    }
    fill.done()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quick_line_is_kept_full_and_a_slow_one_short() {
        assert_eq!(load_for(0), FIRST);
        assert_eq!(load_for(100_000), LEAST);
        assert_eq!(load_for(10_000_000), 4_000_000);
        assert_eq!(load_for(1_000_000_000), BYTES_MOST);
    }

    #[test]
    fn what_plays_sooner_goes_first_and_what_has_been_played_last() {
        let want = |due: u64| Want {
            file: 0,
            chunk: 0,
            last: 0,
            due,
            ms: 200,
        };
        let rank = |due: u64| rank_of(&want(due), 1, 10_000, 10_000);
        assert_eq!(rank(10_000), 0);
        assert_eq!(rank(9_900), 0, "it is playing");
        assert!(rank(10_500) > rank(15_000));
        assert!(rank(15_000) > rank(9_000), "played by");
        assert_eq!(rank(9_000), rank(UNPLAYED));
        // The first of these five has been played by, the others not.
        assert_eq!(rank_of(&want(9_500), 5, 10_000, 10_000), 0);
    }

    /// The line is slower than the song: the playhead comes closer to what
    /// is asked for.
    #[test]
    fn what_is_asked_for_later_never_overtakes_what_plays_before_it() {
        let ask = |due: u64, at: u64| {
            let w = Want {
                file: 0,
                chunk: 0,
                last: 0,
                due,
                ms: 200,
            };
            rank_of(&w, 1, at, 0)
        };
        assert!(ask(8_000, 0) >= ask(9_000, 7_500));
    }
}
