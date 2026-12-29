//! A stored (uncompressed) zip, streamed, whose length is known before its
//! first byte (drive#287): every entry's name and size are fixed up front,
//! and every record is zip64, so no record's size depends on how big the
//! files or offsets turn out to be. Only each file's CRC-32 is unknown until
//! its bytes have gone by; it travels in a data descriptor after them and in
//! the central directory.
//!
//! Each file's bytes are passed on as they come, never held whole. A source
//! that fails, or that is shorter or longer than its entry said, ends the
//! stream with an error: a zip is never cut short and still looks finished.

use std::future::Future;
use std::io;

use axum::body::Bytes;
use futures::{Stream, StreamExt};

/// One file of the zip: its path inside it and its exact size.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub size: u64,
}

const LOCAL: u64 = 30;
const CENTRAL: u64 = 46;
/// The zip64 extra field in a local header: sizes.
const LOCAL_EXTRA: u16 = 4 + 16;
/// The zip64 extra field in a central header: sizes and offset.
const CENTRAL_EXTRA: u16 = 4 + 24;
/// A zip64 data descriptor: signature, CRC, two 8-byte sizes.
const DESCRIPTOR: u64 = 24;
/// Zip64 end of central directory record, its locator, and the classic end.
const END: u64 = 56 + 20 + 22;

/// Version 4.5: zip64.
const VERSION: u16 = 45;
/// Bit 3: CRC and sizes in a data descriptor; bit 11: names are UTF-8.
const FLAGS: u16 = 0x0808;
/// 1980-01-01 00:00, the earliest MS-DOS date.
const DOS_TIME: u16 = 0;
const DOS_DATE: u16 = (1 << 5) | 1;

/// An entry's name as written: at most what a u16 length holds, cut at a
/// character boundary.
fn name_bytes(name: &str) -> &[u8] {
    let max = u16::MAX as usize;
    if name.len() <= max {
        return name.as_bytes();
    }
    let mut end = max;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name.as_bytes()[..end]
}

/// The exact length of the zip of these entries.
pub fn len(entries: &[Entry]) -> u64 {
    entries
        .iter()
        .map(|e| {
            let n = name_bytes(&e.name).len() as u64;
            LOCAL
                + n
                + u64::from(LOCAL_EXTRA)
                + e.size
                + DESCRIPTOR
                + CENTRAL
                + n
                + u64::from(CENTRAL_EXTRA)
        })
        .sum::<u64>()
        + END
}

/// The half-open byte window to emit. Earlier entries have already been
/// verified on another download. Their CRCs reconstruct the directory.
pub(crate) struct Window {
    pub start: u64,
    pub end: u64,
    pub crcs: Vec<u32>,
}

impl Window {
    pub fn full(len: u64) -> Self {
        Self {
            start: 0,
            end: len,
            crcs: Vec::new(),
        }
    }

    // Intersect each record or piece with the requested window. No buffering
    // of a skipped prefix, even if a resume starts part way through a file.
    async fn emit(
        &self,
        tx: &tokio::sync::mpsc::Sender<io::Result<Bytes>>,
        at: u64,
        b: Bytes,
    ) -> io::Result<()> {
        if tx.is_closed() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let first = self.start.saturating_sub(at);
        let last = self.end.saturating_sub(at).min(b.len() as u64);
        if first < last {
            tx.send(Ok(b.slice(first as usize..last as usize)))
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "the download was cancelled")
                })?;
        }
        Ok(())
    }
}

/// How many entries end before the requested byte, excluding descriptors
/// (a descriptor itself can be reconstructed from the CRC).
pub(crate) fn completed_before(entries: &[Entry], start: u64) -> usize {
    let mut offset = 0;
    entries
        .iter()
        .take_while(|e| {
            offset += LOCAL + name_bytes(&e.name).len() as u64 + u64::from(LOCAL_EXTRA) + e.size;
            let skipped = offset <= start;
            offset += DESCRIPTOR;
            skipped
        })
        .count()
}

/// The zip's records, in the order they are sent.
#[derive(Default)]
struct Writer {
    /// Bytes sent so far.
    offset: u64,
    /// The central directory, built as entries go by.
    central: Vec<u8>,
    count: u64,
}

impl Writer {
    /// An entry's local header; its offset is remembered for the directory.
    fn local(&mut self, e: &Entry) -> (Vec<u8>, u64) {
        let name = name_bytes(&e.name);
        let mut b = Vec::with_capacity(LOCAL as usize + name.len() + LOCAL_EXTRA as usize);
        b.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        b.extend_from_slice(&VERSION.to_le_bytes());
        b.extend_from_slice(&FLAGS.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes()); // stored
        b.extend_from_slice(&DOS_TIME.to_le_bytes());
        b.extend_from_slice(&DOS_DATE.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // CRC: in the descriptor
        b.extend_from_slice(&u32::MAX.to_le_bytes()); // sizes: in the extra
        b.extend_from_slice(&u32::MAX.to_le_bytes());
        b.extend_from_slice(&(name.len() as u16).to_le_bytes());
        b.extend_from_slice(&LOCAL_EXTRA.to_le_bytes());
        b.extend_from_slice(name);
        b.extend_from_slice(&1u16.to_le_bytes()); // zip64 extra
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(&e.size.to_le_bytes());
        b.extend_from_slice(&e.size.to_le_bytes());
        let at = self.offset;
        self.offset += b.len() as u64;
        (b, at)
    }

    /// The bytes of an entry went by.
    fn data(&mut self, n: u64) {
        self.offset += n;
    }

    /// An entry's data descriptor, once its bytes are sent; its central
    /// header is added to the directory.
    fn descriptor(&mut self, e: &Entry, at: u64, crc: u32) -> Vec<u8> {
        let mut b = Vec::with_capacity(DESCRIPTOR as usize);
        b.extend_from_slice(&0x0807_4b50u32.to_le_bytes());
        b.extend_from_slice(&crc.to_le_bytes());
        b.extend_from_slice(&e.size.to_le_bytes());
        b.extend_from_slice(&e.size.to_le_bytes());
        self.offset += b.len() as u64;

        let name = name_bytes(&e.name);
        let c = &mut self.central;
        c.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        c.extend_from_slice(&(VERSION | (3 << 8)).to_le_bytes()); // made on unix
        c.extend_from_slice(&VERSION.to_le_bytes());
        c.extend_from_slice(&FLAGS.to_le_bytes());
        c.extend_from_slice(&0u16.to_le_bytes());
        c.extend_from_slice(&DOS_TIME.to_le_bytes());
        c.extend_from_slice(&DOS_DATE.to_le_bytes());
        c.extend_from_slice(&crc.to_le_bytes());
        c.extend_from_slice(&u32::MAX.to_le_bytes());
        c.extend_from_slice(&u32::MAX.to_le_bytes());
        c.extend_from_slice(&(name.len() as u16).to_le_bytes());
        c.extend_from_slice(&CENTRAL_EXTRA.to_le_bytes());
        c.extend_from_slice(&0u16.to_le_bytes()); // comment
        c.extend_from_slice(&0u16.to_le_bytes()); // disk
        c.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        c.extend_from_slice(&(0o100_644u32 << 16).to_le_bytes()); // -rw-r--r--
        c.extend_from_slice(&u32::MAX.to_le_bytes()); // offset: in the extra
        c.extend_from_slice(name);
        c.extend_from_slice(&1u16.to_le_bytes());
        c.extend_from_slice(&24u16.to_le_bytes());
        c.extend_from_slice(&e.size.to_le_bytes());
        c.extend_from_slice(&e.size.to_le_bytes());
        c.extend_from_slice(&at.to_le_bytes());
        self.count += 1;
        b
    }

    /// The central directory and the end records.
    fn finish(self) -> Vec<u8> {
        let cd_at = self.offset;
        let cd_len = self.central.len() as u64;
        let mut b = self.central;
        let end64_at = cd_at + cd_len;
        // Zip64 end of central directory record.
        b.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        b.extend_from_slice(&44u64.to_le_bytes());
        b.extend_from_slice(&(VERSION | (3 << 8)).to_le_bytes());
        b.extend_from_slice(&VERSION.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&self.count.to_le_bytes());
        b.extend_from_slice(&self.count.to_le_bytes());
        b.extend_from_slice(&cd_len.to_le_bytes());
        b.extend_from_slice(&cd_at.to_le_bytes());
        // Its locator.
        b.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&end64_at.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        // The classic end, pointing to the zip64 one where a value does not fit.
        let count16 = u16::try_from(self.count).unwrap_or(u16::MAX);
        b.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&count16.to_le_bytes());
        b.extend_from_slice(&count16.to_le_bytes());
        b.extend_from_slice(&u32::try_from(cd_len).unwrap_or(u32::MAX).to_le_bytes());
        b.extend_from_slice(&u32::try_from(cd_at).unwrap_or(u32::MAX).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b
    }
}

/// How many records/pieces may wait between the writer and the body.
const QUEUE: usize = 2;

/// The zip of `entries`, exactly [`len`] bytes when it ends well. `open(i)`
/// gives entry `i`'s bytes as a stream, asked for only when the zip
/// reaches it. The stream ends with an `Err` (and never ends short without
/// one) when a source fails or its length is not its entry's.
pub fn stream<O, F, S>(
    entries: Vec<Entry>,
    open: O,
) -> impl Stream<Item = io::Result<Bytes>> + Send + 'static
where
    O: FnMut(usize) -> F + Send + 'static,
    F: Future<Output = io::Result<S>> + Send,
    S: Stream<Item = io::Result<Bytes>> + Send,
{
    let mut open = open;
    let window = Window::full(len(&entries));
    recording(entries, window, move |i| {
        let source = open(i);
        async move { Ok((source.await?, |_| std::future::ready(()))) }
    })
}

/// Like `stream`, with a receipt for each complete entry. The opener
/// knows the verified content hash; the writer knows the final CRC.
pub(crate) fn recording<O, F, S, C, R>(
    entries: Vec<Entry>,
    window: Window,
    open: O,
) -> impl Stream<Item = io::Result<Bytes>> + Send + 'static
where
    O: FnMut(usize) -> F + Send + 'static,
    F: Future<Output = io::Result<(S, C)>> + Send,
    S: Stream<Item = io::Result<Bytes>> + Send,
    C: FnOnce(u32) -> R + Send,
    R: Future<Output = ()> + Send,
{
    let total = window.end - window.start;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(QUEUE);
    tokio::spawn(async move {
        if let Err(e) = write(&entries, open, &tx, window).await {
            // Gone: the client left; nothing to tell.
            if e.kind() != io::ErrorKind::BrokenPipe {
                let _ = tx.send(Err(e)).await;
            }
        }
    });
    // Whatever happens to the writer, the body never ends short cleanly.
    let mut sent = 0u64;
    let mut done = false;
    futures::stream::poll_fn(move |cx| {
        if done {
            return std::task::Poll::Ready(None);
        }
        match rx.poll_recv(cx) {
            std::task::Poll::Ready(Some(Ok(b))) => {
                sent += b.len() as u64;
                std::task::Poll::Ready(Some(Ok(b)))
            }
            std::task::Poll::Ready(Some(Err(e))) => {
                done = true;
                std::task::Poll::Ready(Some(Err(e)))
            }
            std::task::Poll::Ready(None) => {
                done = true;
                if sent == total {
                    std::task::Poll::Ready(None)
                } else {
                    std::task::Poll::Ready(Some(Err(io::Error::other(format!(
                        "the zip stopped after {sent} of {total} bytes"
                    )))))
                }
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    })
}

async fn write<O, F, S, C, R>(
    entries: &[Entry],
    mut open: O,
    tx: &tokio::sync::mpsc::Sender<io::Result<Bytes>>,
    window: Window,
) -> io::Result<()>
where
    O: FnMut(usize) -> F,
    F: Future<Output = io::Result<(S, C)>>,
    C: FnOnce(u32) -> R,
    R: Future<Output = ()>,
    S: Stream<Item = io::Result<Bytes>>,
{
    let mut w = Writer::default();
    for (i, e) in entries.iter().enumerate() {
        let (header, at) = w.local(e);
        window.emit(tx, at, header.into()).await?;
        if w.offset >= window.end {
            return Ok(());
        }
        if let Some(&crc) = window.crcs.get(i) {
            w.data(e.size);
            window
                .emit(tx, w.offset, w.descriptor(e, at, crc).into())
                .await?;
            continue;
        }
        let failed = |err: io::Error| {
            tracing::warn!(zip.entry = %e.name, zip.size = e.size, error = %err, "a zip's file failed; the download is cut off");
            err
        };
        let (src, complete) = open(i).await.map_err(failed)?;
        let mut src = std::pin::pin!(src);
        let mut crc = crc32fast::Hasher::new();
        let mut n = 0u64;
        while let Some(piece) = src.next().await {
            let piece = piece.map_err(failed)?;
            n += piece.len() as u64;
            if n > e.size {
                return Err(failed(io::Error::other(format!(
                    "{} is longer than its {} bytes",
                    e.name, e.size
                ))));
            }
            crc.update(&piece);
            let pos = w.offset;
            w.data(piece.len() as u64);
            window.emit(tx, pos, piece).await?;
            if w.offset >= window.end {
                return Ok(());
            }
        }
        if n != e.size {
            return Err(failed(io::Error::other(format!(
                "{} stopped after {n} of its {} bytes",
                e.name, e.size
            ))));
        }
        let crc = crc.finalize();
        complete(crc).await;
        window
            .emit(tx, w.offset, w.descriptor(e, at, crc).into())
            .await?;
    }
    window.emit(tx, w.offset, w.finish().into()).await
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek, SeekFrom};

    use super::*;

    /// `size` bytes of `byte`, in pieces of at most `piece` bytes, sharing
    /// one buffer (nothing the size of the file is allocated).
    fn filled(
        byte: u8,
        size: u64,
        piece: usize,
    ) -> impl Stream<Item = io::Result<Bytes>> + Send + 'static {
        let buf = Bytes::from(vec![byte; piece]);
        futures::stream::unfold(0u64, move |pos| {
            let buf = buf.clone();
            async move {
                if pos >= size {
                    return None;
                }
                let n = (size - pos).min(buf.len() as u64) as usize;
                Some((Ok(buf.slice(..n)), pos + n as u64))
            }
        })
    }

    /// Reads the whole stream, keeping only its first `head` and last
    /// `tail` bytes; its length, and its error if it ended with one.
    async fn drain(
        s: impl Stream<Item = io::Result<Bytes>>,
        head: usize,
        tail: usize,
    ) -> (u64, Vec<u8>, Vec<u8>, Option<io::Error>) {
        let mut s = std::pin::pin!(s);
        let (mut n, mut h, mut t) = (0u64, Vec::new(), Vec::new());
        while let Some(b) = s.next().await {
            match b {
                Ok(b) => {
                    n += b.len() as u64;
                    let take = head.saturating_sub(h.len()).min(b.len());
                    h.extend_from_slice(&b[..take]);
                    if b.len() >= tail {
                        t.clear();
                        t.extend_from_slice(&b[b.len() - tail..]);
                    } else {
                        t.extend_from_slice(&b);
                        if t.len() > tail {
                            t.drain(..t.len() - tail);
                        }
                    }
                }
                Err(e) => return (n, h, t, Some(e)),
            }
        }
        (n, h, t, None)
    }

    /// A zip seen through its head and tail, zeros between: a multi-GiB
    /// zip of zeros, readable without keeping it.
    struct Sparse {
        head: Vec<u8>,
        tail: Vec<u8>,
        len: u64,
        pos: u64,
    }

    impl Read for Sparse {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.len {
                return Ok(0);
            }
            let tail_at = self.len - self.tail.len() as u64;
            let n = if self.pos < self.head.len() as u64 {
                let from = &self.head[self.pos as usize..];
                let n = from.len().min(buf.len());
                buf[..n].copy_from_slice(&from[..n]);
                n
            } else if self.pos >= tail_at {
                let from = &self.tail[(self.pos - tail_at) as usize..];
                let n = from.len().min(buf.len());
                buf[..n].copy_from_slice(&from[..n]);
                n
            } else {
                let n = ((tail_at - self.pos) as usize).min(buf.len());
                buf[..n].fill(0);
                n
            };
            self.pos += n as u64;
            Ok(n)
        }
    }

    impl Seek for Sparse {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.pos = match to {
                SeekFrom::Start(p) => p,
                SeekFrom::End(d) => self.len.checked_add_signed(d).unwrap(),
                SeekFrom::Current(d) => self.pos.checked_add_signed(d).unwrap(),
            };
            Ok(self.pos)
        }
    }

    #[tokio::test]
    async fn a_resume_skips_complete_sources_and_slices_headers_data_and_directory() {
        let entries = vec![
            Entry {
                name: "one".into(),
                size: 6,
            },
            Entry {
                name: "two".into(),
                size: 7,
            },
        ];
        let data = [b"abcdef".as_slice(), b"1234567".as_slice()];
        let open = move |i: usize| async move {
            Ok(futures::stream::iter([Ok(Bytes::from_static(data[i]))]))
        };
        let (_, full, _, err) = drain(stream(entries.clone(), open), 1024, 0).await;
        assert!(err.is_none());
        for start in 0..full.len() {
            let skipped = completed_before(&entries, start as u64);
            let crcs = data[..skipped].iter().map(|s| crc32fast::hash(s)).collect();
            let end = (start + 67).min(full.len());
            let window = Window {
                start: start as u64,
                end: end as u64,
                crcs,
            };
            let s = recording(entries.clone(), window, move |i| async move {
                assert!(i >= skipped);
                Ok((open(i).await?, |_| std::future::ready(())))
            });
            let (_, bytes, _, err) = drain(s, 1024, 0).await;
            assert!(err.is_none(), "{start}: {err:?}");
            assert_eq!(bytes, full[start..end]);
        }
    }

    #[tokio::test]
    async fn the_length_is_exact_and_the_zip_opens() {
        let entries = vec![
            Entry {
                name: "Stems/kick.wav".into(),
                size: 5,
            },
            Entry {
                name: "Stems/empty.wav".into(),
                size: 0,
            },
            // Many pieces, one 64 KiB buffer: streamed, not held.
            Entry {
                name: "Mixes/big ünïcode.wav".into(),
                size: 9 * (1 << 20) + 17,
            },
            Entry {
                name: "MISSING.txt".into(),
                size: 3,
            },
        ];
        let sizes: Vec<u64> = entries.iter().map(|e| e.size).collect();
        let s = stream(entries.clone(), move |i| {
            let size = sizes[i];
            async move {
                Ok(match i {
                    0 => futures::stream::iter([Ok(Bytes::from_static(b"he")), Ok("llo".into())])
                        .boxed(),
                    3 => futures::stream::iter([Ok(Bytes::from_static(b"abc"))]).boxed(),
                    _ => filled(7, size, 64 << 10).boxed(),
                })
            }
        });
        let (n, zip, _, err) = drain(s, 32 << 20, 0).await;
        assert!(err.is_none(), "{err:?}");
        assert_eq!(n, len(&entries), "the advertised length is what is sent");
        assert_eq!(zip.len() as u64, n);

        let mut a = zip::ZipArchive::new(io::Cursor::new(zip)).unwrap();
        assert_eq!(a.len(), 4);
        let mut read = |name: &str| {
            let mut f = a.by_name(name).unwrap();
            let mut v = Vec::new();
            // The zip crate checks each entry's CRC as it is read.
            f.read_to_end(&mut v).unwrap();
            v
        };
        assert_eq!(read("Stems/kick.wav"), b"hello");
        assert_eq!(read("Stems/empty.wav"), b"");
        assert_eq!(read("MISSING.txt"), b"abc");
        let big = read("Mixes/big ünïcode.wav");
        assert_eq!(big.len(), 9 * (1 << 20) + 17);
        assert!(big.iter().all(|&b| b == 7));
    }

    #[tokio::test]
    async fn a_source_that_fails_midway_makes_the_body_fail() {
        let entries = vec![
            Entry {
                name: "a.wav".into(),
                size: 10,
            },
            Entry {
                name: "b.wav".into(),
                size: 1 << 20,
            },
        ];
        let s = stream(entries, |i| async move {
            Ok(match i {
                0 => futures::stream::iter([Ok(Bytes::from_static(b"0123456789"))]).boxed(),
                _ => filled(1, 1000, 100)
                    .chain(futures::stream::iter([Err(io::Error::other(
                        "the computer went away",
                    ))]))
                    .boxed(),
            })
        });
        let (_, _, _, err) = drain(s, 0, 0).await;
        assert!(
            err.unwrap().to_string().contains("went away"),
            "the body ends with the source's error, not cleanly"
        );
    }

    #[tokio::test]
    async fn a_short_or_long_source_or_one_that_cannot_open_makes_the_body_fail() {
        let one = || {
            vec![Entry {
                name: "a.wav".into(),
                size: 10,
            }]
        };
        let short = stream(one(), |_| async {
            Ok(futures::stream::iter([Ok(Bytes::from_static(b"012"))]))
        });
        assert!(drain(short, 0, 0).await.3.is_some(), "short");
        let long = stream(one(), |_| async {
            Ok(futures::stream::iter([Ok(Bytes::from_static(
                b"0123456789!",
            ))]))
        });
        assert!(drain(long, 0, 0).await.3.is_some(), "long");
        let gone = stream(one(), |_| async {
            Err::<futures::stream::Empty<io::Result<Bytes>>, _>(io::Error::other("off"))
        });
        assert!(drain(gone, 0, 0).await.3.is_some(), "cannot open");
    }

    #[tokio::test]
    async fn more_than_65535_entries() {
        let entries: Vec<Entry> = (0..70_000)
            .map(|i| Entry {
                name: format!("{i}"),
                size: 0,
            })
            .collect();
        let s = stream(entries.clone(), |_| async {
            Ok(futures::stream::empty::<io::Result<Bytes>>())
        });
        let (n, zip, _, err) = drain(s, usize::MAX, 0).await;
        assert!(err.is_none());
        assert_eq!(n, len(&entries));
        let a = zip::ZipArchive::new(io::Cursor::new(zip)).unwrap();
        assert_eq!(a.len(), 70_000);
    }

    /// Past 4 GiB: a file larger than u32 and one whose offset is; streamed
    /// from one 1 MiB buffer and read back through the zip's head and tail.
    #[tokio::test]
    async fn past_4_gib_is_zip64() {
        let big = (4u64 << 30) + 3;
        let entries = vec![
            Entry {
                name: "big.wav".into(),
                size: big,
            },
            Entry {
                name: "after.txt".into(),
                size: 5,
            },
        ];
        let s = stream(entries.clone(), move |i| async move {
            Ok(match i {
                0 => filled(0, big, 1 << 20).boxed(),
                _ => futures::stream::iter([Ok(Bytes::from_static(b"after"))]).boxed(),
            })
        });
        let (n, head, tail, err) = drain(s, 4096, 4096).await;
        assert!(err.is_none(), "{err:?}");
        assert_eq!(n, len(&entries));

        let mut want = crc32fast::Hasher::new();
        let zeros = vec![0u8; 1 << 20];
        let mut left = big;
        while left > 0 {
            let k = left.min(zeros.len() as u64) as usize;
            want.update(&zeros[..k]);
            left -= k as u64;
        }
        let want = want.finalize();

        let mut a = zip::ZipArchive::new(Sparse {
            head,
            tail,
            len: n,
            pos: 0,
        })
        .unwrap();
        {
            let f = a.by_name("big.wav").unwrap();
            assert_eq!(f.size(), big);
            assert_eq!(f.crc32(), want);
        }
        let mut f = a.by_name("after.txt").unwrap();
        assert!(f.header_start() > u64::from(u32::MAX));
        let mut v = Vec::new();
        f.read_to_end(&mut v).unwrap();
        assert_eq!(v, b"after");
    }
}
