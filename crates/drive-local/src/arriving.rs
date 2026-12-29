//! Files read while they arrive (docs/app-files.md, "A song on another
//! computer"): every file has its full size at once, its bytes come in the
//! order the song needs them, and a reader sees which are here without
//! asking anyone.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::proto::{
    CHUNK, Event, LocalFile, Op, Part, StreamFile, StreamProgress, Streaming, Streams, can, chunks,
};
use crate::{Client, Error, Inner, Result};

/// Files on their way ([`Client::stream`]). Dropped, what has not come
/// stops coming; what came is kept for the next time.
pub struct Stream {
    id: u64,
    files: Vec<Result<Arriving>>,
    rx: Receiver<Event>,
    inner: Arc<Inner>,
    /// The last request that said what plays when, or from where.
    told: AtomicU64,
}

impl Stream {
    pub(crate) fn start(client: &Client, what: Streaming) -> Result<Stream> {
        if !client.can(can::STREAM) {
            return Err(Error::Failed(
                "the Drive on this computer is older than this app: update Drive".into(),
            ));
        }
        let (id, v, rx) = client.inner.call_sub(|_| Op::Stream(what))?;
        let got: Streams = serde_json::from_value(v)
            .map_err(|e| Error::Failed(format!("an answer of the wrong shape: {e}")))?;
        let files = got
            .files
            .into_iter()
            .enumerate()
            .map(|(i, f)| Arriving::open(client.inner.clone(), id, i as u32, f))
            .collect();
        Ok(Stream {
            id,
            files,
            rx,
            inner: client.inner.clone(),
            told: AtomicU64::new(0),
        })
    }

    /// The files, in the order they were asked for; for one that cannot be
    /// had, why.
    pub fn files(&self) -> &[Result<Arriving>] {
        &self.files
    }

    pub fn file(&self, i: usize) -> Option<&Arriving> {
        self.files.get(i)?.as_ref().ok()
    }

    /// Say when each part is needed, once the files' headers tell. The
    /// parts nearest after `at` come first. An error when a part names no
    /// file of the stream; what was planned before then stands.
    pub fn plan(&self, parts: Vec<Part>, at: Duration) -> Result<()> {
        let id = self.inner.new_id();
        self.inner.call_as(
            id,
            Op::StreamPlan {
                stream: self.id,
                parts,
                at_ms: at.as_millis() as u64,
            },
            Some(Duration::from_secs(30)),
        )?;
        self.told.fetch_max(id, Ordering::AcqRel);
        Ok(())
    }

    /// The song plays from here now (it was located, or it has moved on):
    /// what comes next is what is needed from here. Say it about once a
    /// second while it plays. It does not wait for an answer.
    pub fn play_from(&self, at: Duration) -> Result<()> {
        let id = self.inner.send(Op::StreamAt {
            stream: self.id,
            at_ms: at.as_millis() as u64,
        })?;
        self.told.fetch_max(id, Ordering::AcqRel);
        Ok(())
    }

    /// The next news of it, waiting at most `wait`. Right after
    /// [`Stream::play_from`] it may still be about where it played before
    /// ([`StreamProgress::at_ms`]).
    pub fn next(&self, wait: Duration) -> Result<Option<StreamProgress>> {
        match self.rx.recv_timeout(wait) {
            Ok(Event::Stream(p)) => Ok(Some(p)),
            Ok(_) | Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(Error::Closed),
        }
    }

    /// Wait until `ahead` of the song from where it plays is here (or all
    /// that is left of it), at most `wait`; `on` hears every step and
    /// answers whether to go on.
    pub fn until_ready(
        &self,
        ahead: Duration,
        wait: Duration,
        mut on: impl FnMut(&StreamProgress) -> bool,
    ) -> Result<StreamProgress> {
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Failed("not here in time".into()));
            }
            if let Some(p) = self.next(left)? {
                // (From before it was located, or planned.)
                if p.told < self.told.load(Ordering::Acquire) {
                    continue;
                }
                if p.ready_ms >= ahead.as_millis() as u64 || p.done {
                    return Ok(p);
                }
                if !on(&p) {
                    return Err(Error::Failed("cancelled".into()));
                }
            }
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.inner.subs.lock().expect("subs").remove(&self.id);
        let _ = self.inner.send(Op::StreamEnd { stream: self.id });
    }
}

/// A file that may still be on its way. Reads by position, from any
/// thread.
pub struct Arriving {
    pub target: String,
    /// The file: its full size from the start, holes where nothing came.
    pub file: LocalFile,
    /// The computer it comes from, by name (none: it is here).
    pub from: Option<String>,
    data: File,
    map: Option<Map>,
    stream: u64,
    index: u32,
    inner: Arc<Inner>,
}

/// Which chunks are here: the agent's map file, and what of it was seen.
struct Map {
    file: File,
    seen: Vec<AtomicU8>,
}

impl Map {
    /// Whether chunks `a..b` are here.
    fn has(&self, a: u64, b: u64) -> io::Result<bool> {
        let Some(seen) = self.seen.get(a as usize..b as usize) else {
            return Ok(false);
        };
        let Some(first) = seen.iter().position(|c| c.load(Ordering::Acquire) == 0) else {
            return Ok(true);
        };
        // What was not here the last time: look again, a piece at a time.
        let mut at = first;
        let mut buf = [0u8; 256];
        while at < seen.len() {
            let n = (seen.len() - at).min(buf.len());
            read_exact_at(&self.file, &mut buf[..n], a + at as u64)?;
            for (i, b) in buf[..n].iter().enumerate() {
                if *b == 0 {
                    return Ok(false);
                }
                seen[at + i].store(1, Ordering::Release);
            }
            at += n;
        }
        Ok(true)
    }
}

impl Arriving {
    fn open(inner: Arc<Inner>, stream: u64, index: u32, f: StreamFile) -> Result<Arriving> {
        let Some(file) = f.file else {
            return Err(Error::Failed(f.error.unwrap_or_else(|| {
                format!("{}: the Drive agent gave no file", f.target)
            })));
        };
        let data = File::open(&file.path)?;
        let map = match f.map {
            Some(p) => Some(Map {
                file: File::open(p)?,
                seen: (0..chunks(file.size)).map(|_| AtomicU8::new(0)).collect(),
            }),
            None => None,
        };
        Ok(Arriving {
            target: f.target,
            file,
            from: f.from,
            data,
            map,
            stream,
            index,
            inner,
        })
    }

    pub fn len(&self) -> u64 {
        self.file.size
    }

    pub fn is_empty(&self) -> bool {
        self.file.size == 0
    }

    /// Whether bytes `start..end` (as far as the file goes) are here. Asks
    /// no one: at most a read of the map.
    pub fn is_here(&self, start: u64, end: u64) -> bool {
        let end = end.min(self.file.size);
        match &self.map {
            None => true,
            Some(_) if start >= end => true,
            Some(m) => m
                .has(start / CHUNK, end.div_ceil(CHUNK))
                .unwrap_or_default(),
        }
    }

    /// The bytes at `at`, when they are here; `None`, at once, when they
    /// are not (play silence, or stop and buffer). For the thread that
    /// feeds playback: it never waits for the other computer.
    pub fn read_now(&self, buf: &mut [u8], at: u64) -> io::Result<Option<usize>> {
        let n = buf.len().min(self.file.size.saturating_sub(at) as usize);
        if !self.is_here(at, at + n as u64) {
            return Ok(None);
        }
        read_exact_at(&self.data, &mut buf[..n], at)?;
        Ok(Some(n))
    }

    /// The bytes at `at`, waiting for them at most `wait`: they come
    /// before everything else. Fewer than asked only at the file's end.
    pub fn read_at(&self, buf: &mut [u8], at: u64, wait: Duration) -> Result<usize> {
        if let Some(n) = self.read_now(buf, at)? {
            return Ok(n);
        }
        self.inner.call_value(
            Op::StreamNeed {
                stream: self.stream,
                file: self.index,
                start: at,
                end: (at + buf.len() as u64).min(self.file.size),
            },
            Some(wait),
        )?;
        self.read_now(buf, at)?
            .ok_or_else(|| Error::Failed("the bytes did not come".into()))
    }

    /// The file as a reader from its front, for a decoder: each read waits
    /// at most `wait` for its bytes.
    pub fn reader(&self, wait: Duration) -> Reader<'_> {
        Reader {
            of: self,
            at: 0,
            wait,
        }
    }
}

/// [`Arriving::reader`].
pub struct Reader<'a> {
    of: &'a Arriving,
    at: u64,
    wait: Duration,
}

impl Read for Reader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Only what the chunk under way holds: a small read of a header
        // must not wait for the chunk after it.
        let end = (self.at / CHUNK + 1) * CHUNK;
        let n = buf.len().min((end - self.at) as usize);
        let n = self
            .of
            .read_at(&mut buf[..n], self.at, self.wait)
            .map_err(|e| match e {
                Error::Io(e) => e,
                e => io::Error::other(e),
            })?;
        self.at += n as u64;
        Ok(n)
    }
}

impl Seek for Reader<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.of.len().checked_add_signed(n),
            SeekFrom::Current(n) => self.at.checked_add_signed(n),
        };
        self.at = at.ok_or_else(|| io::Error::other("a place before the file's front"))?;
        Ok(self.at)
    }
}

#[cfg(unix)]
fn read_exact_at(f: &File, buf: &mut [u8], at: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, at)
}

#[cfg(windows)]
fn read_exact_at(f: &File, mut buf: &mut [u8], mut at: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_read(buf, at)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        at += n as u64;
    }
    Ok(())
}
