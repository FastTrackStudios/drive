//! Where a node keeps things: document snapshots, and every location's
//! index (one row per file, so all of them can be searched at once, even
//! for devices that are off).

use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use drive_files::index::{IndexEntry, LocationIndex};
use serde::Serialize;
use tokio::sync::{Mutex, MutexGuard, Semaphore, SemaphorePermit};
use tracing::field::Empty;
use turso::Value;

use crate::reads::counted::{Count, Kind};

/// How many connections serve reads. Writes have one of their own, so a
/// big index coming in never holds up a read, and a slow read holds up
/// only itself (until every read connection is busy).
const READERS: usize = 4;

/// How many rows of an index one transaction writes ([`Store::put_index`]):
/// about 200 MB of memory. For 1.77 million files (`cargo run --release
/// --example put_index_memory`) one transaction for all of them took 1.9 GB
/// and left a WAL of 9.6 GB beside a database of 0.8 GB, for the same time.
const BATCH: usize = 50_000;

/// How many of a location's latest files are kept at hand
/// ([`Store::newest`]).
const NEWEST: usize = 24;

/// A file dated further ahead than this is from a camera or a computer
/// whose clock is wrong, not the latest there is.
const AHEAD_MS: i64 = 24 * 60 * 60 * 1000;

/// One difference between a location's rows and its new index: a row's id,
/// an entry's place in the index.
#[derive(Clone, Copy)]
enum Change {
    Gone(i64),
    Updated(i64, u32),
    Added(u32),
}

pub struct Store {
    /// Every write, and the transactions, on one connection.
    write: Mutex<turso::Connection>,
    /// True while a write transaction is open on `write`, so if its future
    /// was dropped mid-way (a cancelled index upload), the very next writer
    /// rolls it back before any `save` can execute inside it.
    tx_open: AtomicBool,
    /// See [`Store::one_index`].
    indexing: Mutex<()>,
    reads: ReadPool,
    /// Bumped each time a space's index rows change (put, drop, rename):
    /// what is worked out from them is good while it stays the same.
    generations: std::sync::Mutex<HashMap<String, u64>>,
    /// The last [`Store::list`], kept until a document is saved, renamed
    /// or deleted: every listing reads it (a view of version 2 asks every
    /// few seconds; one of 3 once, then hears changes, drive#159), and
    /// each used to read the whole `docs` table (drive#61).
    listing: std::sync::Mutex<Listing>,
}

#[derive(Default)]
struct Listing {
    /// Bumped by every write to `docs`.
    generation: u64,
    rows: Option<(u64, DocList)>,
}

/// Every stored document id with its snapshot size, shared.
pub type DocList = std::sync::Arc<Vec<(String, u64)>>;

/// Read connections, handed out one request at a time.
struct ReadPool {
    idle: std::sync::Mutex<Vec<turso::Connection>>,
    permits: Semaphore,
}

/// A connection held for one store call. On drop it records how long the
/// call held it (`store.query_ms`, beside the `store.wait_ms` it waited for
/// it) on the call's span, and a read connection goes back to the pool.
struct Held<'a> {
    conn: Option<turso::Connection>,
    hold: Hold<'a>,
    since: Instant,
}

enum Hold<'a> {
    Write(MutexGuard<'a, turso::Connection>),
    Read(&'a ReadPool, #[allow(dead_code)] SemaphorePermit<'a>),
}

impl Deref for Held<'_> {
    type Target = turso::Connection;
    fn deref(&self) -> &turso::Connection {
        match &self.hold {
            Hold::Write(g) => g,
            Hold::Read(..) => self.conn.as_ref().expect("held until dropped"),
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        tracing::Span::current().record("store.query_ms", ms(self.since));
        if let (Hold::Read(pool, _), Some(conn)) = (&self.hold, self.conn.take()) {
            pool.idle.lock().expect("read pool").push(conn);
        }
    }
}

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

/// How many files and bytes of each extension and in each location of a
/// space (`/stats`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Stats {
    pub files: u64,
    pub bytes: u64,
    pub exts: HashMap<String, (u64, u64)>,
    pub locations: HashMap<String, (u64, u64)>,
}

impl Stats {
    fn add(&mut self, location: &str, ext: &str, files: u64, bytes: u64) {
        let e = self.exts.entry(ext.to_string()).or_default();
        e.0 += files;
        e.1 += bytes;
        let l = self.locations.entry(location.to_string()).or_default();
        l.0 += files;
        l.1 += bytes;
        self.files += files;
        self.bytes += bytes;
    }

    /// Counted file by file, from every row (what `/stats` did before the
    /// totals were kept): the reference the kept totals are tested against.
    pub fn of_rows(rows: &[drive_files::protect::FileRow]) -> Stats {
        let mut s = Stats::default();
        for r in rows {
            let name = r.path.rsplit('/').next().unwrap_or_default();
            s.add(&r.location, &ext_of(name), 1, r.size);
        }
        s
    }
}

/// A file or folder found in some location's index (shared with every
/// Drive's own search, drive#215).
pub use drive_files::search::Found;

fn text(v: Value) -> String {
    match v {
        Value::Text(t) => t,
        _ => String::new(),
    }
}

fn int(v: Value) -> i64 {
    match v {
        Value::Integer(n) => n,
        _ => 0,
    }
}

/// The latest [`NEWEST`] files of an index, the latest first. Of a million
/// entries only those few are put in order.
fn latest(index: &LocationIndex, now: i64) -> Vec<&IndexEntry> {
    let later = |a: &&IndexEntry, b: &&IndexEntry| (b.mtime, &a.path).cmp(&(a.mtime, &b.path));
    let mut files: Vec<&IndexEntry> = index
        .entries
        .iter()
        .filter(|e| !e.dir && e.mtime <= now.saturating_add(AHEAD_MS))
        .collect();
    if files.len() > NEWEST {
        files.select_nth_unstable_by(NEWEST, later);
        files.truncate(NEWEST);
    }
    files.sort_unstable_by(later);
    files
}

/// Wait for a lock another connection holds (a checkpoint, the writer)
/// instead of failing at once.
async fn busy_wait(conn: &turso::Connection) {
    if let Err(e) = conn.execute("PRAGMA busy_timeout = 5000", ()).await {
        tracing::warn!(error = %e, "the store's busy timeout was not set");
    }
}

/// A file name's extension, lowercase, without the dot (`""` for none).
fn ext_of(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .unwrap_or_default()
}

impl Store {
    pub async fn open(path: &Path) -> turso::Result<Store> {
        let db = turso::Builder::new_local(&path.to_string_lossy())
            .build()
            .await?;
        let conn = db.connect()?;
        busy_wait(&conn).await;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS docs (id TEXT PRIMARY KEY, snapshot BLOB NOT NULL)",
            (),
        )
        .await?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS entries (space TEXT NOT NULL, location TEXT NOT NULL, parent TEXT NOT NULL, \
             path TEXT NOT NULL, name TEXT NOT NULL, lname TEXT NOT NULL, dir INTEGER NOT NULL, size INTEGER NOT NULL, \
             mtime INTEGER NOT NULL, sampled TEXT NOT NULL)",
            (),
        )
        .await?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS entries_dir ON entries (space, location, parent)",
            (),
        )
        .await?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS entries_name ON entries (space, lname)",
            (),
        )
        .await?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS entries_content ON entries (space, sampled, size)",
            (),
        )
        .await?;
        // A file's extension, lowercase, so a search by kind (`.setlist`,
        // `.kf`) reads its rows by an index instead of matching every name.
        // Added to older databases (the error when it is there already is
        // the column existing), and filled in once for their rows.
        let _ = conn
            .execute(
                "ALTER TABLE entries ADD COLUMN ext TEXT NOT NULL DEFAULT ''",
                (),
            )
            .await;
        // The extension first: a lookup by kind is then a plain index
        // range, whatever the planner makes of the space.
        let _ = conn.execute("DROP INDEX IF EXISTS entries_ext", ()).await;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS entries_kind ON entries (ext, space)",
            (),
        )
        .await?;
        // Filled in once: the fill reads every row (30 s for 6.6M on a cold
        // start), and every row written since sets its own `ext`. Marked
        // done in `store_meta` so the node doesn't read them all again.
        conn.execute(
            "CREATE TABLE IF NOT EXISTS store_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            (),
        )
        .await?;
        let filled = {
            let mut rows = conn
                .query(
                    "SELECT 1 FROM store_meta WHERE key = 'entries_ext_filled'",
                    (),
                )
                .await?;
            rows.next().await?.is_some()
        };
        if !filled {
            conn.execute(
                "UPDATE entries SET ext = replace(lname, rtrim(lname, replace(lname, '.', '')), '') \
                 WHERE ext = '' AND dir = 0 AND lname LIKE '%.%'",
                (),
            )
            .await?;
            conn.execute(
                "INSERT OR REPLACE INTO store_meta (key, value) VALUES ('entries_ext_filled', '1')",
                (),
            )
            .await?;
        }
        // Each location's files and bytes by extension, kept as its index
        // comes in, so `/stats` reads a few rows instead of every file.
        conn.execute(
            "CREATE TABLE IF NOT EXISTS entry_stats (space TEXT NOT NULL, location TEXT NOT NULL, \
             ext TEXT NOT NULL, files INTEGER NOT NULL, bytes INTEGER NOT NULL, \
             PRIMARY KEY (space, location, ext))",
            (),
        )
        .await?;
        // Each location's latest files, kept the same way: asking the rows
        // would read and sort every file of the space. A database from
        // before them has a location's once its next index comes in.
        conn.execute(
            "CREATE TABLE IF NOT EXISTS newest (space TEXT NOT NULL, location TEXT NOT NULL, \
             path TEXT NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL, sampled TEXT NOT NULL, \
             PRIMARY KEY (space, location, path))",
            (),
        )
        .await?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS zip_crcs (hash TEXT PRIMARY KEY, crc INTEGER NOT NULL)",
            (),
        )
        .await?;
        // Who put which bytes here (reads.rs).
        conn.execute(
            "CREATE TABLE IF NOT EXISTS blob_puts (hash TEXT NOT NULL, org TEXT NOT NULL, \
             at INTEGER NOT NULL, PRIMARY KEY (hash, org))",
            (),
        )
        .await?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS open_reads (day INTEGER NOT NULL, route TEXT NOT NULL, \
             app TEXT NOT NULL, stale INTEGER NOT NULL, reads INTEGER NOT NULL, \
             PRIMARY KEY (day, route, app, stale))",
            (),
        )
        .await?;
        // The blobs that are a location's published index: the node made
        // them, so it alone lets the replaced ones go (catalog.rs).
        conn.execute(
            "CREATE TABLE IF NOT EXISTS index_blobs (space TEXT NOT NULL, location TEXT NOT NULL, \
             hash TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (space, location, hash))",
            (),
        )
        .await?;
        // A database from before the totals: counted once from its rows.
        let has = |sql: &'static str| {
            let conn = &conn;
            async move {
                let mut rows = conn.query(sql, ()).await?;
                Ok::<_, turso::Error>(rows.next().await?.is_some())
            }
        };
        if !has("SELECT 1 FROM entry_stats LIMIT 1").await?
            && has("SELECT 1 FROM entries WHERE dir = 0 LIMIT 1").await?
        {
            conn.execute(
                "INSERT INTO entry_stats (space, location, ext, files, bytes) \
                 SELECT space, location, ext, count(*), sum(size) FROM entries WHERE dir = 0 \
                 GROUP BY space, location, ext",
                (),
            )
            .await?;
        }
        let mut idle = Vec::with_capacity(READERS);
        for _ in 0..READERS {
            let c = db.connect()?;
            busy_wait(&c).await;
            idle.push(c);
        }
        Ok(Store {
            write: Mutex::new(conn),
            tx_open: AtomicBool::new(false),
            indexing: Mutex::new(()),
            reads: ReadPool {
                idle: std::sync::Mutex::new(idle),
                permits: Semaphore::new(READERS),
            },
            generations: Default::default(),
            listing: Default::default(),
        })
    }

    #[cfg(test)]
    pub(crate) async fn hold_writes(&self) -> tokio::sync::MutexGuard<'_, turso::Connection> {
        self.write.lock().await
    }

    /// The write connection (waited for: `store.wait_ms`).
    async fn writer(&self) -> Held<'_> {
        let asked = Instant::now();
        let g = self.write.lock().await;
        // If an earlier transactional write (such as `put_index`) was dropped
        // mid-way, roll its open transaction back before *any* later write
        // (`save`, `delete`, another `put_index`, …) runs inside it.
        if self.tx_open.swap(false, Ordering::AcqRel) {
            let _ = g.execute("ROLLBACK", ()).await;
        }
        let span = tracing::Span::current();
        span.record("store.wait_ms", ms(asked));
        span.record("store.conn", "write");
        Held {
            conn: None,
            hold: Hold::Write(g),
            since: Instant::now(),
        }
    }

    /// Read a real table, not a cached listing or a constant expression.
    pub(crate) async fn probe(&self) -> turso::Result<()> {
        let conn = self.reader().await;
        let mut rows = conn.query("SELECT 1 FROM docs LIMIT 1", ()).await?;
        rows.next().await?;
        Ok(())
    }

    /// A read connection (waited for: `store.wait_ms`).
    async fn reader(&self) -> Held<'_> {
        let asked = Instant::now();
        let permit = self
            .reads
            .permits
            .acquire()
            .await
            .expect("the read pool is never closed");
        let conn = self.reads.idle.lock().expect("read pool").pop();
        let span = tracing::Span::current();
        span.record("store.wait_ms", ms(asked));
        span.record("store.conn", "read");
        Held {
            conn: Some(conn.expect("a permit means an idle connection")),
            hold: Hold::Read(&self.reads, permit),
            since: Instant::now(),
        }
    }

    /// Where a space's index rows are: changes each time they do.
    pub fn generation(&self, space: &str) -> u64 {
        self.generations
            .lock()
            .expect("generations")
            .get(space)
            .copied()
            .unwrap_or(0)
    }

    fn changed(&self, space: &str) {
        *self
            .generations
            .lock()
            .expect("generations")
            .entry(space.to_string())
            .or_default() += 1;
    }

    /// The CRC of a completed zip entry, by its full content hash, never
    /// a location's sampled hash. A miss means a resume needs the bytes.
    ///
    /// # Errors
    /// Returns the database error if the lookup failed.
    pub async fn zip_crc(&self, hash: &str) -> turso::Result<Option<u32>> {
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT crc FROM zip_crcs WHERE hash = ?1",
                vec![Value::Text(hash.into())],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(None);
        };
        Ok(match row.get_value(0)? {
            Value::Integer(n) => u32::try_from(n).ok(),
            _ => None,
        })
    }

    pub(crate) async fn remember_crc(&self, hash: String, crc: u32) -> turso::Result<()> {
        self.writer()
            .await
            .execute(
                "INSERT OR IGNORE INTO zip_crcs (hash, crc) VALUES (?1, ?2)",
                vec![Value::Text(hash), Value::Integer(i64::from(crc))],
            )
            .await?;
        Ok(())
    }

    /// Add to the reads that came without a sign-in; those of over two
    /// months ago go.
    pub(crate) async fn add_open_reads(
        &self,
        new: &HashMap<Kind, i64>,
        today: i64,
    ) -> turso::Result<()> {
        let writer = self.writer().await;
        writer
            .execute(
                "DELETE FROM open_reads WHERE day < ?1",
                vec![Value::Integer(today - 60)],
            )
            .await?;
        for (kind, reads) in new {
            writer
                .execute(
                    "INSERT INTO open_reads (day, route, app, stale, reads) \
                     VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT (day, route, app, stale) DO UPDATE SET reads = reads + ?5",
                    vec![
                        Value::Integer(kind.day),
                        Value::Text(kind.route.clone()),
                        Value::Text(kind.app.clone()),
                        Value::Integer(i64::from(kind.stale)),
                        Value::Integer(*reads),
                    ],
                )
                .await?;
        }
        Ok(())
    }

    /// The reads that came without a sign-in, the newest day first, the most
    /// first: `most` lines of them.
    pub(crate) async fn open_reads(&self, most: i64) -> turso::Result<Vec<Count>> {
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT day, route, app, stale, reads FROM open_reads \
                 ORDER BY day DESC, reads DESC, app, route, stale LIMIT ?1",
                vec![Value::Integer(most)],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(Count {
                kind: Kind {
                    day: int(row.get_value(0)?),
                    route: text(row.get_value(1)?),
                    app: text(row.get_value(2)?),
                    stale: int(row.get_value(3)?) != 0,
                },
                reads: int(row.get_value(4)?),
            });
        }
        Ok(out)
    }

    /// Remember that a member of `org` put a blob here.
    pub(crate) async fn note_blob_put(&self, hash: &str, org: &str, at: i64) -> turso::Result<()> {
        self.writer()
            .await
            .execute(
                "INSERT OR REPLACE INTO blob_puts (hash, org, at) VALUES (?1, ?2, ?3)",
                vec![
                    Value::Text(hash.into()),
                    Value::Text(org.into()),
                    Value::Integer(at),
                ],
            )
            .await?;
        Ok(())
    }

    /// The orgs whose members put a blob here.
    #[cfg(test)]
    pub(crate) async fn blob_put_by(&self, hash: &str) -> turso::Result<Vec<String>> {
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT org FROM blob_puts WHERE hash = ?1 ORDER BY org",
                vec![Value::Text(hash.into())],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(text(row.get_value(0)?));
        }
        Ok(out)
    }

    /// A document's last saved snapshot.
    #[tracing::instrument(name = "drive.store.load", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn load(&self, id: &str) -> turso::Result<Option<Vec<u8>>> {
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT snapshot FROM docs WHERE id = ?1",
                vec![Value::Text(id.into())],
            )
            .await?;
        match rows.next().await? {
            Some(row) => match row.get_value(0)? {
                Value::Blob(b) => Ok(Some(b)),
                _ => Ok(None),
            },
            None => Ok(None),
        }
    }

    /// Replace a document's snapshot.
    #[tracing::instrument(name = "drive.store.save", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn save(&self, id: &str, snapshot: Vec<u8>) -> turso::Result<()> {
        let conn = self.writer().await;
        conn.execute(
            "INSERT OR REPLACE INTO docs (id, snapshot) VALUES (?1, ?2)",
            vec![Value::Text(id.into()), Value::Blob(snapshot)],
        )
        .await?;
        self.docs_changed();
        Ok(())
    }

    /// A write to `docs`: the kept listing is stale.
    fn docs_changed(&self) {
        let mut l = self.listing.lock().expect("listing");
        l.generation += 1;
        l.rows = None;
    }

    /// Give a document a new id (nothing happens if `to` already exists).
    pub async fn rename(&self, from: &str, to: &str) -> turso::Result<()> {
        let conn = self.writer().await;
        conn.execute(
            "UPDATE docs SET id = ?2 WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM docs WHERE id = ?2)",
            vec![Value::Text(from.into()), Value::Text(to.into())],
        )
        .await?;
        self.docs_changed();
        Ok(())
    }

    /// Move a space's index rows to a new space name.
    ///
    /// All or nothing. A location `to` already has rows for keeps them
    /// (they came in under the new name), and `to`'s totals are counted
    /// again from its rows, so a rename onto a space that has an index
    /// (or a rename that stopped half-way before) never collides.
    pub async fn rename_space(&self, from: &str, to: &str) -> turso::Result<()> {
        if from == to {
            return Ok(());
        }
        let conn = self.writer().await;
        conn.execute("BEGIN", ()).await?;
        self.tx_open.store(true, Ordering::Release);
        let names = || vec![Value::Text(from.into()), Value::Text(to.into())];
        let result = async {
            conn.execute(
                "DELETE FROM entries WHERE space = ?1 \
                 AND location IN (SELECT DISTINCT location FROM entries WHERE space = ?2)",
                names(),
            )
            .await?;
            conn.execute("UPDATE entries SET space = ?2 WHERE space = ?1", names())
                .await?;
            conn.execute("DELETE FROM entry_stats WHERE space IN (?1, ?2)", names())
                .await?;
            conn.execute(
                "INSERT INTO entry_stats (space, location, ext, files, bytes) \
                 SELECT space, location, ext, count(*), sum(size) FROM entries \
                 WHERE space = ?1 AND dir = 0 GROUP BY space, location, ext",
                vec![Value::Text(to.into())],
            )
            .await?;
            conn.execute(
                "DELETE FROM newest WHERE space = ?1 \
                 AND location IN (SELECT DISTINCT location FROM newest WHERE space = ?2)",
                names(),
            )
            .await?;
            conn.execute("UPDATE newest SET space = ?2 WHERE space = ?1", names())
                .await?;
            conn.execute("COMMIT", ()).await
        }
        .await;
        if result.is_err() {
            let _ = conn.execute("ROLLBACK", ()).await;
        }
        self.tx_open.store(false, Ordering::Release);
        result?;
        self.changed(from);
        self.changed(to);
        Ok(())
    }

    pub async fn delete(&self, id: &str) -> turso::Result<()> {
        let conn = self.writer().await;
        conn.execute(
            "DELETE FROM docs WHERE id = ?1",
            vec![Value::Text(id.into())],
        )
        .await?;
        self.docs_changed();
        Ok(())
    }

    /// Every stored document id with its snapshot size.
    #[tracing::instrument(name = "drive.store.docs", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn list(&self) -> turso::Result<DocList> {
        let generation = {
            let l = self.listing.lock().expect("listing");
            if let Some((g, rows)) = &l.rows
                && *g == l.generation
            {
                return Ok(rows.clone());
            }
            l.generation
        };
        let rows = std::sync::Arc::new(self.list_now().await?);
        let mut l = self.listing.lock().expect("listing");
        // Kept only if nothing was written while it was read.
        if l.generation == generation {
            l.rows = Some((generation, rows.clone()));
        }
        Ok(rows)
    }

    async fn list_now(&self) -> turso::Result<Vec<(String, u64)>> {
        let conn = self.reader().await;
        let mut rows = conn
            .query("SELECT id, length(snapshot) FROM docs", ())
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push((
                text(row.get_value(0)?),
                int(row.get_value(1)?).max(0) as u64,
            ));
        }
        Ok(out)
    }

    /// Every stored document id (without reading the snapshots).
    #[tracing::instrument(name = "drive.store.ids", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn ids(&self) -> turso::Result<Vec<String>> {
        let conn = self.reader().await;
        let mut rows = conn.query("SELECT id FROM docs", ()).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(text(row.get_value(0)?));
        }
        Ok(out)
    }

    /// Whether any document of `org` is kept here (`org/…`).
    pub(crate) async fn keeps_org(&self, org: &str) -> turso::Result<bool> {
        let conn = self.reader().await;
        // `0` comes after `/`: a range the ids' index answers.
        let ids = [format!("{org}/"), format!("{org}0")].map(Value::Text);
        let mut rows = conn
            .query(
                "SELECT 1 FROM docs WHERE id >= ?1 AND id < ?2 LIMIT 1",
                ids.to_vec(),
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// Replace a location's rows with a new index.
    ///
    /// Only what changed is written, [`BATCH`] rows a transaction: millions
    /// of rows in one held every page it dirtied in memory until its commit,
    /// and a node with a memory limit was killed before it got there, each
    /// time the index was sent again. A write that stops half-way keeps what
    /// it committed (each row is the old index's or the new one's), and the
    /// next try goes on from there. Documents are saved between batches.
    /// The caller holds [`Store::one_index`].
    #[tracing::instrument(name = "drive.store.put_index", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty, index.written = Empty))]
    pub async fn put_index(&self, space: &str, index: &LocationIndex) -> turso::Result<usize> {
        let changes = self.index_changes(space, index).await?;
        tracing::Span::current().record("index.written", changes.len());
        let mut done = Ok(());
        for batch in changes.chunks(BATCH) {
            done = self.write_changes(space, index, batch).await;
            if done.is_err() {
                break;
            }
        }
        if done.is_ok() {
            done = self.write_totals(space, index).await;
        }
        // Also after a failure: the batches before it are in.
        self.changed(space);
        done.map(|()| index.entries.len())
    }

    /// Held while a location's index is unpacked and written, one at a
    /// time: a big one takes hundreds of MB of memory.
    pub async fn one_index(&self) -> MutexGuard<'_, ()> {
        self.indexing.lock().await
    }

    /// What of a location's rows differs from `index`: the rows are read
    /// in path order beside the new entries, and each difference is one
    /// delete, update or insert (a reindex that found one new file wrote
    /// every row of the location again before: millions, drive#47).
    async fn index_changes(
        &self,
        space: &str,
        index: &LocationIndex,
    ) -> turso::Result<Vec<Change>> {
        let order = drive_sync::blocking_work(|| {
            let mut order: Vec<u32> = (0..index.entries.len() as u32).collect();
            order.sort_by(|a, b| {
                index.entries[*a as usize]
                    .path
                    .cmp(&index.entries[*b as usize].path)
            });
            order
        });
        let mut changes = Vec::new();
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT rowid, path, dir, size, mtime, sampled FROM entries \
                 WHERE space = ?1 AND location = ?2 ORDER BY path",
                vec![
                    Value::Text(space.into()),
                    Value::Text(index.location.clone()),
                ],
            )
            .await?;
        let mut next = order.iter().copied().peekable();
        // A cached database can return every row without yielding once.
        let mut scanned = 0usize;
        while let Some(row) = rows.next().await? {
            scanned += 1;
            if scanned.is_multiple_of(512) {
                tokio::task::yield_now().await;
            }
            let rowid = int(row.get_value(0)?);
            let path = text(row.get_value(1)?);
            while let Some(i) =
                next.next_if(|i| index.entries[*i as usize].path.as_str() < path.as_str())
            {
                changes.push(Change::Added(i));
            }
            match next.next_if(|i| index.entries[*i as usize].path == path) {
                Some(i) => {
                    let e = &index.entries[i as usize];
                    let same = int(row.get_value(2)?) == e.dir as i64
                        && int(row.get_value(3)?) == e.size as i64
                        && int(row.get_value(4)?) == e.mtime
                        && text(row.get_value(5)?) == e.sampled;
                    if !same {
                        changes.push(Change::Updated(rowid, i));
                    }
                }
                // In the table, no longer in the index (or a second row for
                // one path: only the first is kept).
                None => changes.push(Change::Gone(rowid)),
            }
        }
        changes.extend(next.map(Change::Added));
        Ok(changes)
    }

    /// Open a transaction on the write connection.
    async fn begin(&self) -> turso::Result<Held<'_>> {
        let conn = self.writer().await;
        // In case a raw transaction was left open on it.
        let _ = conn.execute("ROLLBACK", ()).await;
        conn.execute("BEGIN", ()).await?;
        self.tx_open.store(true, Ordering::Release);
        Ok(conn)
    }

    /// Commit [`Store::begin`]'s transaction if what was done in it went
    /// well, else roll it back.
    async fn end(&self, conn: Held<'_>, done: turso::Result<()>) -> turso::Result<()> {
        let done = match done {
            Ok(()) => conn.execute("COMMIT", ()).await.map(|_| ()),
            Err(e) => Err(e),
        };
        if done.is_err() {
            let _ = conn.execute("ROLLBACK", ()).await;
        }
        self.tx_open.store(false, Ordering::Release);
        done
    }

    /// One batch of an index's changes, in a transaction of its own.
    async fn write_changes(
        &self,
        space: &str,
        index: &LocationIndex,
        batch: &[Change],
    ) -> turso::Result<()> {
        let conn = self.begin().await?;
        let done = async {
            let mut delete = conn.prepare("DELETE FROM entries WHERE rowid = ?1").await?;
            let mut update = conn
                .prepare(
                    "UPDATE entries SET dir = ?2, size = ?3, mtime = ?4, sampled = ?5, ext = ?6 WHERE rowid = ?1",
                )
                .await?;
            let mut insert = conn
                .prepare(
                    "INSERT INTO entries (space, location, parent, path, name, lname, dir, size, mtime, sampled, ext) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                )
                .await?;
            let ext = |e: &IndexEntry| if e.dir { String::new() } else { ext_of(e.name()) };
            for (i, change) in batch.iter().enumerate() {
                if i > 0 && i.is_multiple_of(512) {
                    tokio::task::yield_now().await;
                }
                match *change {
                    Change::Gone(rowid) => {
                        delete.execute(vec![Value::Integer(rowid)]).await?;
                    }
                    Change::Updated(rowid, i) => {
                        let e = &index.entries[i as usize];
                        update
                            .execute(vec![
                                Value::Integer(rowid),
                                Value::Integer(e.dir as i64),
                                Value::Integer(e.size as i64),
                                Value::Integer(e.mtime),
                                Value::Text(e.sampled.clone()),
                                Value::Text(ext(e)),
                            ])
                            .await?;
                    }
                    Change::Added(i) => {
                        let e = &index.entries[i as usize];
                        insert
                            .execute(vec![
                                Value::Text(space.into()),
                                Value::Text(index.location.clone()),
                                Value::Text(e.parent().into()),
                                Value::Text(e.path.clone()),
                                Value::Text(e.name().into()),
                                Value::Text(e.name().to_lowercase()),
                                Value::Integer(e.dir as i64),
                                Value::Integer(e.size as i64),
                                Value::Integer(e.mtime),
                                Value::Text(e.sampled.clone()),
                                Value::Text(ext(e)),
                            ])
                            .await?;
                    }
                }
            }
            Ok(())
        }
        .await;
        self.end(conn, done).await
    }

    /// A location's files and bytes by extension, and its latest files, as
    /// `index` has them.
    async fn write_totals(&self, space: &str, index: &LocationIndex) -> turso::Result<()> {
        let (totals, newest) = drive_sync::blocking_work(|| {
            let mut totals: HashMap<String, (u64, u64)> = HashMap::new();
            for e in index.entries.iter().filter(|e| !e.dir) {
                let t = totals.entry(ext_of(e.name())).or_default();
                t.0 += 1;
                t.1 += e.size;
            }
            (totals, latest(index, drive_files::now_ms()))
        });
        let conn = self.begin().await?;
        let done = async {
            conn.execute(
                "DELETE FROM entry_stats WHERE space = ?1 AND location = ?2",
                vec![Value::Text(space.into()), Value::Text(index.location.clone())],
            )
            .await?;
            let mut stmt = conn
                .prepare(
                    "INSERT INTO entry_stats (space, location, ext, files, bytes) VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .await?;
            for (ext, (files, bytes)) in totals {
                stmt.execute(vec![
                    Value::Text(space.into()),
                    Value::Text(index.location.clone()),
                    Value::Text(ext),
                    Value::Integer(files as i64),
                    Value::Integer(bytes as i64),
                ])
                .await?;
            }
            conn.execute(
                "DELETE FROM newest WHERE space = ?1 AND location = ?2",
                vec![Value::Text(space.into()), Value::Text(index.location.clone())],
            )
            .await?;
            let mut stmt = conn
                .prepare(
                    "INSERT OR REPLACE INTO newest (space, location, path, size, mtime, sampled) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .await?;
            for e in newest {
                stmt.execute(vec![
                    Value::Text(space.into()),
                    Value::Text(index.location.clone()),
                    Value::Text(e.path.clone()),
                    Value::Integer(e.size as i64),
                    Value::Integer(e.mtime),
                    Value::Text(e.sampled.clone()),
                ])
                .await?;
            }
            Ok(())
        }
        .await;
        self.end(conn, done).await
    }

    /// Note that blob `hash` is a published index of a location, the
    /// newest one: said before it is written, so none is kept unknown.
    pub async fn note_index_blob(
        &self,
        space: &str,
        location: &str,
        hash: &str,
    ) -> turso::Result<()> {
        let conn = self.writer().await;
        conn.execute(
            "INSERT OR REPLACE INTO index_blobs (space, location, hash, at) VALUES (?1, ?2, ?3, \
             (SELECT coalesce(max(at), 0) + 1 FROM index_blobs))",
            vec![
                Value::Text(space.into()),
                Value::Text(location.into()),
                Value::Text(hash.into()),
            ],
        )
        .await?;
        Ok(())
    }

    /// A location's published indexes noted here, the newest first.
    pub async fn index_blobs(&self, space: &str, location: &str) -> turso::Result<Vec<String>> {
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT hash FROM index_blobs WHERE space = ?1 AND location = ?2 ORDER BY at DESC",
                vec![Value::Text(space.into()), Value::Text(location.into())],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(text(row.get_value(0)?));
        }
        Ok(out)
    }

    /// Forget a published index whose blob is gone.
    pub async fn forget_index_blob(
        &self,
        space: &str,
        location: &str,
        hash: &str,
    ) -> turso::Result<()> {
        let conn = self.writer().await;
        conn.execute(
            "DELETE FROM index_blobs WHERE space = ?1 AND location = ?2 AND hash = ?3",
            vec![
                Value::Text(space.into()),
                Value::Text(location.into()),
                Value::Text(hash.into()),
            ],
        )
        .await?;
        Ok(())
    }

    #[tracing::instrument(name = "drive.store.drop_index", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn drop_index(&self, space: &str, location: &str) -> turso::Result<()> {
        let conn = self.writer().await;
        for table in ["entries", "entry_stats", "newest"] {
            conn.execute(
                &format!("DELETE FROM {table} WHERE space = ?1 AND location = ?2"),
                vec![Value::Text(space.into()), Value::Text(location.into())],
            )
            .await?;
        }
        self.changed(space);
        Ok(())
    }

    /// A space's files and bytes, by extension and by location: read from
    /// the totals kept as indexes come in, not from the files.
    pub async fn stats(&self, space: &str) -> turso::Result<Stats> {
        self.stats_of(space, |_| true).await
    }

    /// [`Store::stats`] of the locations `counts` says yes to: the rows of
    /// one the space no longer has may still be here.
    #[tracing::instrument(name = "drive.store.stats", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn stats_of(
        &self,
        space: &str,
        counts: impl Fn(&str) -> bool + Send,
    ) -> turso::Result<Stats> {
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT location, ext, files, bytes FROM entry_stats WHERE space = ?1",
                vec![Value::Text(space.into())],
            )
            .await?;
        let mut s = Stats::default();
        while let Some(row) = rows.next().await? {
            let location = text(row.get_value(0)?);
            if !counts(&location) {
                continue;
            }
            s.add(
                &location,
                &text(row.get_value(1)?),
                int(row.get_value(2)?).max(0) as u64,
                int(row.get_value(3)?).max(0) as u64,
            );
        }
        Ok(s)
    }

    /// The latest files of a space, the latest first, out of the few kept
    /// of each location (a location's own latest: [`NEWEST`]).
    #[tracing::instrument(name = "drive.store.newest", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn newest(&self, space: &str) -> turso::Result<Vec<Found>> {
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT location, path, size, mtime, sampled FROM newest WHERE space = ?1",
                vec![Value::Text(space.into())],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(Found::from_row(
                text(row.get_value(0)?),
                text(row.get_value(1)?),
                false,
                int(row.get_value(2)?),
                int(row.get_value(3)?),
                text(row.get_value(4)?),
            ));
        }
        out.sort_by(|a, b| (b.mtime, &a.path).cmp(&(a.mtime, &b.path)));
        Ok(out)
    }

    fn found(row: &turso::Row) -> turso::Result<Found> {
        Ok(Found {
            location: text(row.get_value(0)?),
            path: text(row.get_value(1)?),
            name: text(row.get_value(2)?),
            dir: int(row.get_value(3)?) != 0,
            size: int(row.get_value(4)?),
            mtime: int(row.get_value(5)?),
            sampled: text(row.get_value(6)?),
        })
    }

    /// Files and folders whose name contains every word of `q`, and (when
    /// `exts` is not empty) files with one of those extensions.
    pub async fn search(
        &self,
        space: &str,
        q: &str,
        exts: &[String],
        limit: i64,
    ) -> turso::Result<Vec<Found>> {
        self.search_with(space, q, exts, &[], limit).await
    }

    /// As [`Store::search`], and (when `sampled` is not empty) only files
    /// with one of those contents (sampled hashes): every copy of the
    /// files a tag is on.
    pub async fn search_with(
        &self,
        space: &str,
        q: &str,
        exts: &[String],
        sampled: &[String],
        limit: i64,
    ) -> turso::Result<Vec<Found>> {
        let ask = drive_files::search::Ask {
            q: q.to_string(),
            exts: exts.to_vec(),
            sampled: sampled.to_vec(),
            limit: Some(limit),
        };
        match ask.plan() {
            Some(plan) => self.search_plan(space, &plan).await,
            None => Ok(Vec::new()),
        }
    }

    /// A search ([`drive_files::search::Plan`]) over the space's rows: the
    /// statements every catalog runs (a Drive's own `indexes.db` too).
    #[tracing::instrument(name = "drive.store.search", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn search_plan(
        &self,
        space: &str,
        plan: &drive_files::search::Plan,
    ) -> turso::Result<Vec<Found>> {
        use drive_files::search::{Param, Table};
        let conn = self.reader().await;
        let mut out = Vec::new();
        for st in plan.statements(Table::Server { space }) {
            let params: Vec<Value> = st
                .params
                .into_iter()
                .map(|p| match p {
                    Param::Text(t) => Value::Text(t),
                    Param::Int(n) => Value::Integer(n),
                })
                .collect();
            let mut rows = conn.query(&st.sql, params).await?;
            while let Some(row) = rows.next().await? {
                out.push(Found::from_row(
                    text(row.get_value(0)?),
                    text(row.get_value(1)?),
                    int(row.get_value(2)?) != 0,
                    int(row.get_value(3)?),
                    int(row.get_value(4)?),
                    text(row.get_value(5)?),
                ));
            }
        }
        Ok(plan.finish(out))
    }

    /// One entry of a location's index: looked for in its folder, which is
    /// what the rows are indexed by (`entries_dir`). By its path alone it
    /// read every row of the location, for each file asked about.
    #[tracing::instrument(name = "drive.store.entry", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn entry(
        &self,
        space: &str,
        location: &str,
        path: &str,
    ) -> turso::Result<Option<Found>> {
        let parent = path.rsplit_once('/').map_or("", |(p, _)| p);
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT location, path, name, dir, size, mtime, sampled FROM entries \
                 WHERE space = ?1 AND location = ?2 AND parent = ?3 AND path = ?4 LIMIT 1",
                vec![
                    Value::Text(space.into()),
                    Value::Text(location.into()),
                    Value::Text(parent.into()),
                    Value::Text(path.into()),
                ],
            )
            .await?;
        match rows.next().await? {
            Some(row) => Ok(Some(Self::found(&row)?)),
            None => Ok(None),
        }
    }

    /// The entries at these `(location, path)`s, by them. Each folder is
    /// read once however many of its files are asked for: one by one, a
    /// thousand files of one big folder read all of it a thousand times.
    pub async fn entries_at(
        &self,
        space: &str,
        wanted: &[(&str, &str)],
    ) -> turso::Result<HashMap<(String, String), Found>> {
        let mut folders: HashMap<(&str, &str), HashSet<&str>> = HashMap::new();
        for &(location, path) in wanted {
            let parent = path.rsplit_once('/').map_or("", |(p, _)| p);
            folders.entry((location, parent)).or_default().insert(path);
        }
        let mut out = HashMap::new();
        for ((location, parent), paths) in folders {
            for f in self.list_dir(space, location, parent).await? {
                if paths.contains(f.path.as_str()) {
                    out.insert((f.location.clone(), f.path.clone()), f);
                }
            }
        }
        Ok(out)
    }

    /// A folder's entries in a location's index (`""`: its root).
    #[tracing::instrument(name = "drive.store.list", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn list_dir(
        &self,
        space: &str,
        location: &str,
        dir: &str,
    ) -> turso::Result<Vec<Found>> {
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT location, path, name, dir, size, mtime, sampled FROM entries \
                 WHERE space = ?1 AND location = ?2 AND parent = ?3 ORDER BY dir DESC, lname",
                vec![
                    Value::Text(space.into()),
                    Value::Text(location.into()),
                    Value::Text(dir.into()),
                ],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(Self::found(&row)?);
        }
        Ok(out)
    }

    /// Every file of a location under a folder (`""`: all of it), by path.
    #[tracing::instrument(name = "drive.store.under", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn under(
        &self,
        space: &str,
        location: &str,
        prefix: &str,
    ) -> turso::Result<Vec<Found>> {
        let prefix = prefix.trim_matches('/');
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT location, path, name, dir, size, mtime, sampled FROM entries \
                 WHERE space = ?1 AND location = ?2 AND dir = 0 \
                 AND (?3 = '' OR path = ?3 OR substr(path, 1, length(?3) + 1) = ?3 || '/') ORDER BY path",
                vec![
                    Value::Text(space.into()),
                    Value::Text(location.into()),
                    Value::Text(prefix.into()),
                ],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(Self::found(&row)?);
        }
        Ok(out)
    }

    /// The newest files of a location at or under a path (`""`: all of it):
    /// those changed at `since` (ms) or later, newest first, at most `limit`.
    ///
    /// Read by folder (`entries_dir`): the files in the folder, then those in
    /// the folders below it, whose paths are one range of that index (`/` is
    /// the character before `0`). A folder in a location of millions of files
    /// costs what is in the folder.
    #[tracing::instrument(name = "drive.store.recent", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn recent(
        &self,
        space: &str,
        location: &str,
        path: &str,
        since: i64,
        limit: usize,
    ) -> turso::Result<Vec<Found>> {
        /// A page of projects asks for the newest files of all of them at
        /// once, and a whole location is a long read: half of the readers
        /// at most, so the others are there for whoever opens a folder.
        static TURNS: Semaphore = Semaphore::const_new(READERS / 2);
        let path = path.trim_matches('/');
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        let text_of = |t: &str| Value::Text(t.to_string());
        let asks: Vec<(&str, Vec<Value>)> = if path.is_empty() {
            vec![("", Vec::new())]
        } else {
            vec![
                ("AND parent = ?5", vec![text_of(path)]),
                (
                    "AND parent >= ?5 AND parent < ?6",
                    vec![text_of(&format!("{path}/")), text_of(&format!("{path}0"))],
                ),
                // The path is a file itself.
                (
                    "AND parent = ?5 AND path = ?6",
                    vec![text_of(parent), text_of(path)],
                ),
            ]
        };
        let _turn = TURNS.acquire().await;
        let conn = self.reader().await;
        let mut out = Vec::new();
        for (within, more) in asks {
            let mut params = vec![
                text_of(space),
                text_of(location),
                Value::Integer(since),
                Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)),
            ];
            params.extend(more);
            let sql = format!(
                "SELECT location, path, name, dir, size, mtime, sampled FROM entries \
                 WHERE space = ?1 AND location = ?2 AND dir = 0 AND mtime >= ?3 {within} \
                 ORDER BY mtime DESC, path LIMIT ?4"
            );
            let mut rows = conn.query(&sql, params).await?;
            while let Some(row) = rows.next().await? {
                out.push(Self::found(&row)?);
            }
        }
        out.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.path.cmp(&b.path)));
        out.truncate(limit);
        Ok(out)
    }

    /// Every indexed file in a space, for copies and protection.
    #[tracing::instrument(name = "drive.store.files", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty, store.rows = Empty))]
    pub async fn files(&self, space: &str) -> turso::Result<Vec<drive_files::protect::FileRow>> {
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT location, path, size, sampled FROM entries WHERE space = ?1 AND dir = 0",
                vec![Value::Text(space.into())],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(drive_files::protect::FileRow {
                location: text(row.get_value(0)?),
                path: text(row.get_value(1)?),
                size: int(row.get_value(2)?).max(0) as u64,
                sampled: text(row.get_value(3)?),
            });
            // A whole space is a long read: let the worker's other tasks run.
            if out.len() % 4096 == 0 {
                tokio::task::yield_now().await;
            }
        }
        tracing::Span::current().record("store.rows", out.len());
        Ok(out)
    }

    /// Every location holding this content.
    /// How many locations of a space hold each `(sampled, size)` content.
    /// A content no location holds is not in the map.
    ///
    /// One indexed lookup per content (`entries_content`): turso does not
    /// use the index for `sampled IN (…) GROUP BY`, which scanned every row
    /// of the space (10 s warm for a handful of setlists at 2.5M+ files)
    /// and held the database while it did.
    #[tracing::instrument(name = "drive.store.copy_counts", skip_all, fields(copies.asked = keys.len(), store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn copy_counts(
        &self,
        space: &str,
        keys: &[(String, i64)],
    ) -> turso::Result<HashMap<(String, i64), usize>> {
        let mut wanted: Vec<(&str, i64)> = keys.iter().map(|(s, n)| (s.as_str(), *n)).collect();
        wanted.sort_unstable();
        wanted.dedup();
        let mut out = HashMap::new();
        let conn = self.reader().await;
        let started = Instant::now();
        for (sampled, size) in wanted {
            let mut rows = conn
                .query(
                    "SELECT count(DISTINCT location) FROM entries \
                     WHERE space = ?1 AND sampled = ?2 AND size = ?3 AND dir = 0",
                    vec![
                        Value::Text(space.into()),
                        Value::Text(sampled.into()),
                        Value::Integer(size),
                    ],
                )
                .await?;
            if let Some(row) = rows.next().await? {
                let n = int(row.get_value(0)?).max(0) as usize;
                if n > 0 {
                    out.insert((sampled.to_string(), size), n);
                }
            }
        }
        tracing::Span::current().record("store.query_ms", ms(started));
        Ok(out)
    }

    #[tracing::instrument(name = "drive.store.copies", skip_all, fields(store.conn = Empty, store.wait_ms = Empty, store.query_ms = Empty))]
    pub async fn copies(&self, space: &str, sampled: &str, size: i64) -> turso::Result<Vec<Found>> {
        let conn = self.reader().await;
        let mut rows = conn
            .query(
                "SELECT location, path, name, dir, size, mtime, sampled FROM entries \
                 WHERE space = ?1 AND sampled = ?2 AND size = ?3 AND dir = 0",
                vec![
                    Value::Text(space.into()),
                    Value::Text(sampled.into()),
                    Value::Integer(size),
                ],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(Self::found(&row)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn file(path: &str, sampled: &str) -> IndexEntry {
        IndexEntry {
            path: path.into(),
            dir: false,
            size: 10,
            mtime: 1,
            sampled: sampled.into(),
        }
    }

    #[tokio::test]
    async fn copy_counts_match_asking_for_each_files_copies() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        let entries = |n: usize| -> Vec<IndexEntry> {
            (0..n)
                .map(|i| file(&format!("f{i}.wav"), &format!("h{i}")))
                .collect()
        };
        // h0..h599 in l1, h0..h299 in l2 too (twice in l2: one location),
        // and h0 again with another size (another content).
        store
            .put_index("home", &index("l1", entries(600)))
            .await
            .unwrap();
        let mut l2 = entries(300);
        l2.push(file("dup/f0.wav", "h0"));
        l2.push(sized("other.wav", 99));
        l2.last_mut().unwrap().sampled = "h0".into();
        store.put_index("home", &index("l2", l2)).await.unwrap();
        store
            .put_index("work", &index("l3", entries(5)))
            .await
            .unwrap();

        let mut keys: Vec<(String, i64)> = (0..650).map(|i| (format!("h{i}"), 10)).collect();
        keys.push(("h0".into(), 99));
        keys.push(("h0".into(), 10)); // asked twice
        let counts = store.copy_counts("home", &keys).await.unwrap();
        for (sampled, size) in &keys {
            let mut locs: Vec<String> = store
                .copies("home", sampled, *size)
                .await
                .unwrap()
                .into_iter()
                .map(|f| f.location)
                .collect();
            locs.sort();
            locs.dedup();
            let got = counts.get(&(sampled.clone(), *size)).copied().unwrap_or(0);
            assert_eq!(got, locs.len(), "{sampled} {size}");
        }
        assert_eq!(counts[&("h0".to_string(), 10)], 2);
        assert_eq!(counts[&("h0".to_string(), 99)], 1);
        assert_eq!(counts[&("h400".to_string(), 10)], 1);
        assert!(!counts.contains_key(&("h640".to_string(), 10)));
    }

    /// More than one batch of rows, then a mix of changes across them.
    #[tokio::test]
    async fn an_index_of_many_batches_is_written_whole() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        let n = BATCH + 7;
        let mut entries: Vec<IndexEntry> = (0..n)
            .map(|i| file(&format!("d/{i:06}.wav"), &format!("h{i}")))
            .collect();
        store
            .put_index("home", &index("l1", entries.clone()))
            .await
            .unwrap();
        assert_eq!(store.stats("home").await.unwrap().files, n as u64);

        entries.remove(3);
        entries[BATCH + 2].size = 99;
        entries.push(file("d/new.kf", "new"));
        let next = index("l1", entries);
        assert_eq!(store.index_changes("home", &next).await.unwrap().len(), 3);
        store.put_index("home", &next).await.unwrap();
        assert!(store.index_changes("home", &next).await.unwrap().is_empty());
        let stats = store.stats("home").await.unwrap();
        assert_eq!((stats.files, stats.exts["kf"].0), (n as u64, 1));
        assert_eq!(stats.bytes, (n as u64 - 1) * 10 + 99);
    }

    /// A write that stopped half-way (the node killed) is gone on with, not
    /// begun again.
    #[tokio::test]
    async fn a_half_written_index_is_finished_by_the_next_try() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        let entries = (0..10).map(|i| file(&format!("{i}.wav"), "h")).collect();
        let whole = index("l1", entries);
        let changes = store.index_changes("home", &whole).await.unwrap();
        store
            .write_changes("home", &whole, &changes[..4])
            .await
            .unwrap();
        assert_eq!(store.index_changes("home", &whole).await.unwrap().len(), 6);
        store.put_index("home", &whole).await.unwrap();
        let found = store.search("home", "wav", &[], 100).await.unwrap();
        assert_eq!(found.len(), 10);
        assert_eq!(store.stats("home").await.unwrap().files, 10);
    }

    #[tokio::test]
    async fn an_abandoned_transaction_does_not_block_later_indexes() {
        let dir = std::env::temp_dir().join(format!("drive-store-tx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("node.db")).await.unwrap();
        let index = |loc: &str| LocationIndex {
            location: loc.into(),
            root: String::new(),
            built: 1,
            entries: vec![file("a.wav", "aa11")],
        };
        store.put_index("home", &index("l1")).await.unwrap();
        // A cut-off request left this open.
        store.write.lock().await.execute("BEGIN", ()).await.unwrap();
        assert_eq!(store.put_index("home", &index("l2")).await.unwrap(), 1);
        let found = store.search_with("home", "a", &[], &[], 10).await.unwrap();
        assert_eq!(found.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn search_by_kind_reads_the_extension() {
        let dir = std::env::temp_dir().join(format!("drive-store-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("node.db")).await.unwrap();
        let mut entries = vec![
            file("Set/JT's Recital.SETLIST", "a1"),
            file("Charts/Know Me.kf", "b2"),
            file("Charts/kf-notes.txt", "c3"),
            file("Makefile", "d4"),
        ];
        entries.push(IndexEntry {
            dir: true,
            ..file("Old.setlist", "")
        });
        store
            .put_index(
                "home",
                &LocationIndex {
                    location: "l1".into(),
                    root: String::new(),
                    built: 1,
                    entries,
                },
            )
            .await
            .unwrap();
        let names = |found: Vec<Found>| {
            let mut v: Vec<String> = found.into_iter().map(|f| f.path).collect();
            v.sort();
            v
        };
        let found = store
            .search_with("home", "", &[".setlist".into(), "KF".into()], &[], 10)
            .await
            .unwrap();
        assert_eq!(
            names(found),
            vec!["Charts/Know Me.kf", "Set/JT's Recital.SETLIST"]
        );
        // A database from before the column: filled in when it opens.
        store
            .write
            .lock()
            .await
            .execute("UPDATE entries SET ext = ''", ())
            .await
            .unwrap();
        store
            .write
            .lock()
            .await
            .execute("DELETE FROM store_meta", ())
            .await
            .unwrap();
        drop(store);
        let store = Store::open(&dir.join("node.db")).await.unwrap();
        let found = store
            .search_with("home", "", &["kf".into()], &[], 10)
            .await
            .unwrap();
        assert_eq!(names(found), vec!["Charts/Know Me.kf"]);
        // Filled once: a later open doesn't read every row again (a row
        // left without its `ext` stays so, where a fill would mend it).
        store
            .write
            .lock()
            .await
            .execute("UPDATE entries SET ext = ''", ())
            .await
            .unwrap();
        drop(store);
        let store = Store::open(&dir.join("node.db")).await.unwrap();
        let found = store
            .search_with("home", "", &["kf".into()], &[], 10)
            .await
            .unwrap();
        assert!(found.is_empty(), "the fill ran again on a second open");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn index(location: &str, entries: Vec<IndexEntry>) -> LocationIndex {
        LocationIndex {
            location: location.into(),
            root: String::new(),
            built: 1,
            entries,
        }
    }

    fn sized(path: &str, size: u64) -> IndexEntry {
        IndexEntry {
            size,
            ..file(path, "")
        }
    }

    /// The kept totals against counting every file, as `/stats` did.
    async fn assert_stats_match(store: &Store, space: &str) {
        let slow = Stats::of_rows(&store.files(space).await.unwrap());
        assert_eq!(store.stats(space).await.unwrap(), slow, "space {space}");
    }

    #[tokio::test]
    async fn kept_totals_match_counting_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        let folder = IndexEntry {
            dir: true,
            ..sized("Song", 0)
        };
        store
            .put_index(
                "home",
                &index(
                    "l1",
                    vec![
                        folder.clone(),
                        sized("Song/a.WAV", 100),
                        sized("Song/b.wav", 50),
                        sized("Song/chart.kf", 7),
                        sized("Makefile", 3),
                        sized("Song/.hidden", 1),
                    ],
                ),
            )
            .await
            .unwrap();
        store
            .put_index(
                "home",
                &index("l2", vec![sized("a.wav", 100), sized("x.pdf", 9)]),
            )
            .await
            .unwrap();
        store
            .put_index("work", &index("l3", vec![sized("w.wav", 1)]))
            .await
            .unwrap();
        assert_stats_match(&store, "home").await;
        assert_stats_match(&store, "work").await;
        let home = store.stats("home").await.unwrap();
        assert_eq!((home.files, home.bytes), (7, 270));
        assert_eq!(home.exts["wav"], (3, 250));
        assert_eq!(home.exts[""], (1, 3));
        assert_eq!(home.locations["l2"], (2, 109));

        // A location's new index replaces its totals; a dropped one goes.
        store
            .put_index("home", &index("l1", vec![sized("only.flac", 5)]))
            .await
            .unwrap();
        assert_stats_match(&store, "home").await;
        store.drop_index("home", "l2").await.unwrap();
        assert_stats_match(&store, "home").await;
        assert_eq!(store.stats("home").await.unwrap().files, 1);

        // A renamed space takes its totals along.
        store.rename_space("work", "studio").await.unwrap();
        assert_stats_match(&store, "studio").await;
        assert_eq!(store.stats("work").await.unwrap(), Stats::default());
        assert_eq!(store.stats("studio").await.unwrap().files, 1);
    }

    #[tokio::test]
    async fn renaming_onto_a_space_with_rows_keeps_its_index_and_totals_whole() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        // Both names have a location with `.wav` files: the same totals key.
        store
            .put_index("work", &index("l1", vec![sized("a.wav", 10)]))
            .await
            .unwrap();
        store
            .put_index("work", &index("l2", vec![sized("b.wav", 3)]))
            .await
            .unwrap();
        store
            .put_index(
                "studio",
                &index("l1", vec![sized("c.wav", 7), sized("d.kf", 1)]),
            )
            .await
            .unwrap();

        store.rename_space("work", "studio").await.unwrap();

        assert_stats_match(&store, "studio").await;
        assert_eq!(store.stats("work").await.unwrap(), Stats::default());
        assert!(store.files("work").await.unwrap().is_empty());
        // The location both had keeps the index it has under the new name.
        let studio = store.stats("studio").await.unwrap();
        assert_eq!(studio.locations["l1"], (2, 8));
        assert_eq!(studio.locations["l2"], (1, 3));

        // Renaming a space to its own name leaves it as it is.
        store.rename_space("studio", "studio").await.unwrap();
        assert_eq!(store.stats("studio").await.unwrap(), studio);
    }

    #[tokio::test]
    async fn a_database_from_before_the_totals_counts_them_when_it_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.db");
        let store = Store::open(&path).await.unwrap();
        for (space, loc) in [("home", "l1"), ("home", "l2"), ("work", "l3")] {
            store
                .put_index(
                    space,
                    &index(
                        loc,
                        vec![sized("a.wav", 10), sized("b.kf", 2), sized("c", 1)],
                    ),
                )
                .await
                .unwrap();
        }
        // As an older node left it: rows, no totals.
        store
            .write
            .lock()
            .await
            .execute("DROP TABLE entry_stats", ())
            .await
            .unwrap();
        drop(store);
        let store = Store::open(&path).await.unwrap();
        assert_stats_match(&store, "home").await;
        assert_stats_match(&store, "work").await;
        assert_eq!(store.stats("home").await.unwrap().files, 6);
    }

    fn dated(path: &str, mtime: i64) -> IndexEntry {
        IndexEntry {
            mtime,
            ..file(path, "")
        }
    }

    #[tokio::test]
    async fn the_latest_files_are_kept_as_indexes_come_and_go() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        let paths = |found: Vec<Found>| -> Vec<String> {
            found
                .into_iter()
                .map(|f| format!("{}:{}", f.location, f.path))
                .collect()
        };
        let folder = IndexEntry {
            dir: true,
            ..dated("Song", 99)
        };
        let ahead = drive_files::now_ms() + 10 * AHEAD_MS;
        let of_l1 = vec![
            folder,
            dated("Song/old.wav", 1),
            dated("Song/new.wav", 30),
            dated("camera clock.jpg", ahead),
        ];
        store.put_index("home", &index("l1", of_l1)).await.unwrap();
        store
            .put_index("home", &index("l2", vec![dated("mid.pdf", 20)]))
            .await
            .unwrap();
        store
            .put_index("work", &index("l3", vec![dated("other.wav", 40)]))
            .await
            .unwrap();
        assert_eq!(
            paths(store.newest("home").await.unwrap()),
            ["l1:Song/new.wav", "l2:mid.pdf", "l1:Song/old.wav"]
        );

        // A file gone from its location is gone from here; so is a location.
        store
            .put_index("home", &index("l1", vec![dated("Song/old.wav", 1)]))
            .await
            .unwrap();
        store.drop_index("home", "l2").await.unwrap();
        assert_eq!(
            paths(store.newest("home").await.unwrap()),
            ["l1:Song/old.wav"]
        );
        store.rename_space("work", "home").await.unwrap();
        assert_eq!(
            paths(store.newest("home").await.unwrap()),
            ["l3:other.wav", "l1:Song/old.wav"]
        );
    }

    #[test]
    fn only_the_latest_of_a_big_location_are_picked() {
        let files = (0..500).map(|i| dated(&format!("{i:03}.wav"), i)).collect();
        let index = index("l1", files);
        let picked: Vec<i64> = latest(&index, 1_000).iter().map(|e| e.mtime).collect();
        let want: Vec<i64> = (500 - NEWEST as i64..500).rev().collect();
        assert_eq!(picked, want);
    }

    #[tokio::test]
    async fn one_entry_is_found_by_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        let entries = vec![sized("top.wav", 1), sized("A/B/deep.wav", 2)];
        store
            .put_index("home", &index("l1", entries))
            .await
            .unwrap();
        for (path, size) in [("top.wav", 1), ("A/B/deep.wav", 2)] {
            let e = store.entry("home", "l1", path).await.unwrap().unwrap();
            assert_eq!((e.path.as_str(), e.size), (path, size));
        }
        assert!(
            store
                .entry("home", "l1", "deep.wav")
                .await
                .unwrap()
                .is_none()
        );
        // Many at once: those there are, each by where it is.
        let other = index("l2", vec![sized("top.wav", 9)]);
        store.put_index("home", &other).await.unwrap();
        let wanted = [
            ("l1", "A/B/deep.wav"),
            ("l1", "top.wav"),
            ("l1", "A/none.wav"),
            ("l2", "top.wav"),
        ];
        let got = store.entries_at("home", &wanted).await.unwrap();
        let size = |l: &str, p: &str| got[&(l.to_string(), p.to_string())].size;
        assert_eq!(got.len(), 3);
        assert_eq!(size("l1", "A/B/deep.wav"), 2);
        assert_eq!(size("l1", "top.wav"), 1);
        assert_eq!(size("l2", "top.wav"), 9);
    }

    #[tokio::test]
    async fn totals_leave_out_a_location_the_space_no_longer_has() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        for (l, size) in [("kept", 10), ("gone", 5)] {
            store
                .put_index("home", &index(l, vec![sized("a.wav", size)]))
                .await
                .unwrap();
        }
        let s = store.stats_of("home", |l| l == "kept").await.unwrap();
        assert_eq!((s.files, s.bytes), (1, 10));
        assert_eq!(s.exts["wav"], (1, 10));
        assert_eq!(s.locations.len(), 1);
    }

    #[tokio::test]
    async fn index_writes_move_the_generation_and_reads_see_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        let g0 = store.generation("home");
        store
            .put_index("home", &index("l1", vec![sized("a.wav", 1)]))
            .await
            .unwrap();
        let g1 = store.generation("home");
        assert_ne!(g0, g1);
        assert_eq!(store.generation("work"), 0);
        // Written on the write connection, read on a read one.
        assert_eq!(store.files("home").await.unwrap().len(), 1);
        store.drop_index("home", "l1").await.unwrap();
        assert_ne!(store.generation("home"), g1);
        assert!(store.files("home").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_long_read_does_not_hold_up_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("node.db")).await.unwrap());
        store.save("org/drive:space", vec![1, 2, 3]).await.unwrap();
        // Every read connection but one is held, and the writer too.
        let mut held = Vec::new();
        for _ in 0..READERS - 1 {
            held.push(store.reader().await);
        }
        let writer = store.writer().await;
        let quick = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            store.ids().await.unwrap()
        })
        .await
        .expect("a read with a connection free does not wait");
        assert_eq!(quick, ["org/drive:space"]);
        drop(writer);
        drop(held);
    }

    #[tokio::test]
    async fn search_by_content_finds_every_copy() {
        let dir = std::env::temp_dir().join(format!("drive-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("node.db")).await.unwrap();
        for (loc, path) in [("l1", "Song/a.wav"), ("l2", "Copies/renamed.wav")] {
            store
                .put_index(
                    "home",
                    &LocationIndex {
                        location: loc.into(),
                        root: String::new(),
                        built: 1,
                        entries: vec![file(path, "aa11"), file("other.wav", "bb22")],
                    },
                )
                .await
                .unwrap();
        }
        let found = store
            .search_with("home", "", &[], &["aa11".into(), "not hex!".into()], 100)
            .await
            .unwrap();
        let mut paths: Vec<String> = found.into_iter().map(|f| f.path).collect();
        paths.sort();
        assert_eq!(paths, ["Copies/renamed.wav", "Song/a.wav"]);
        // Words and contents together.
        let found = store
            .search_with("home", "renamed", &[], &["aa11".into()], 100)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn search_by_content_takes_every_hash_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        let hashes: Vec<String> = (0..1200).map(|i| format!("{i:064x}")).collect();
        store
            .put_index(
                "home",
                &LocationIndex {
                    location: "l1".into(),
                    root: String::new(),
                    built: 1,
                    entries: hashes
                        .iter()
                        .enumerate()
                        .map(|(i, h)| IndexEntry {
                            mtime: i as i64,
                            ..file(&format!("f{i}.wav"), h)
                        })
                        .collect(),
                },
            )
            .await
            .unwrap();
        let found = store
            .search_with("home", "", &[], &hashes, 1000)
            .await
            .unwrap();
        assert_eq!(found.len(), 1000);
        // Newest first across every chunk of hashes.
        assert_eq!(found[0].path, "f1199.wav");
        assert_eq!(found[999].path, "f200.wav");
        let found = store
            .search_with("home", "f7", &[], &hashes, 1000)
            .await
            .unwrap();
        assert_eq!(found.len(), 111); // f7, f70..f79, f700..f799
    }

    #[tokio::test]
    async fn abandoned_transaction_does_not_roll_back_later_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.db");
        let store = Store::open(&path).await.unwrap();
        // Simulate an aborted put_index leaving a BEGIN open on the writer connection.
        {
            let conn = store.write.lock().await;
            conn.execute("BEGIN", ()).await.unwrap();
            store.tx_open.store(true, Ordering::Release);
        }
        // The next save must roll back the abandoned transaction first so it commits on its own.
        store.save("org/doc", vec![1, 2, 3, 4]).await.unwrap();
        drop(store);

        let reopened = Store::open(&path).await.unwrap();
        assert_eq!(
            reopened.load("org/doc").await.unwrap(),
            Some(vec![1, 2, 3, 4])
        );
    }

    #[tokio::test]
    async fn under_matches_single_file_part_and_folder_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        store
            .put_index(
                "church",
                &index(
                    "l1",
                    vec![
                        sized("Charts/a.pdf", 10),
                        sized("Charts/sub/b.pdf", 20),
                        sized("Charts2/c.pdf", 30),
                    ],
                ),
            )
            .await
            .unwrap();
        let single: Vec<String> = store
            .under("church", "l1", "Charts/a.pdf")
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(single, ["Charts/a.pdf"]);

        let folder: Vec<String> = store
            .under("church", "l1", "Charts")
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(folder, ["Charts/a.pdf", "Charts/sub/b.pdf"]);
    }

    #[tokio::test]
    async fn recent_is_the_newest_under_a_folder_and_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("node.db")).await.unwrap();
        let at = |path: &str, mtime: i64| IndexEntry {
            mtime,
            ..file(path, "")
        };
        let folder = IndexEntry {
            dir: true,
            ..at("Song/Mixes", 999)
        };
        store
            .put_index(
                "studio",
                &index(
                    "l1",
                    vec![
                        folder,
                        at("Song/notes.md", 20),
                        at("Song/Mixes/v1.wav", 10),
                        at("Song/Mixes/Old/v0.wav", 40),
                        at("Song/Mixes/v2.wav", 30),
                        // Beside it, by names that sort next to it.
                        at("Song 2/a.wav", 100),
                        at("Song-old/a.wav", 100),
                        at("Song0/a.wav", 100),
                        at("Songs/a.wav", 100),
                        at("Song.wav", 100),
                    ],
                ),
            )
            .await
            .unwrap();
        // Another location, and another org's location of the same id.
        store
            .put_index("studio", &index("l2", vec![at("Song/other.wav", 200)]))
            .await
            .unwrap();
        store
            .put_index("elsewhere", &index("l1", vec![at("Song/theirs.wav", 300)]))
            .await
            .unwrap();
        let ask = async |path: &str, since: i64, limit: usize| -> Vec<String> {
            store
                .recent("studio", "l1", path, since, limit)
                .await
                .unwrap()
                .into_iter()
                .map(|f| f.path)
                .collect()
        };
        let all = [
            "Song/Mixes/Old/v0.wav",
            "Song/Mixes/v2.wav",
            "Song/notes.md",
            "Song/Mixes/v1.wav",
        ];
        assert_eq!(ask("Song", 0, 50).await, all);
        assert_eq!(ask("/Song/", 0, 50).await, all);
        assert_eq!(ask("Song", 0, 2).await, all[..2]);
        assert_eq!(ask("Song", 30, 50).await, all[..2]);
        // A part can be one file, or the whole location.
        assert_eq!(ask("Song.wav", 0, 50).await, ["Song.wav"]);
        assert_eq!(ask("Song/Mixes/v1.wav", 0, 50).await, ["Song/Mixes/v1.wav"]);
        assert_eq!(ask("", 0, 50).await.len(), 9);
        assert!(ask("Gone", 0, 50).await.is_empty());
    }

    #[tokio::test]
    async fn the_listing_is_kept_until_a_document_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("drive.db")).await.unwrap();
        store.save("me/a", vec![1, 2, 3]).await.unwrap();
        let first = store.list().await.unwrap();
        assert_eq!(*first, [("me/a".to_string(), 3)]);
        assert!(
            std::sync::Arc::ptr_eq(&first, &store.list().await.unwrap()),
            "nothing changed: the same listing, not another scan"
        );
        store.save("me/b", vec![9]).await.unwrap();
        let ids = |l: &[(String, u64)]| l.iter().map(|(i, _)| i.clone()).collect::<Vec<_>>();
        let mut after_save = ids(&store.list().await.unwrap());
        after_save.sort();
        assert_eq!(after_save, ["me/a", "me/b"]);
        store.rename("me/a", "me/c").await.unwrap();
        let mut after_rename = ids(&store.list().await.unwrap());
        after_rename.sort();
        assert_eq!(after_rename, ["me/b", "me/c"]);
        store.delete("me/b").await.unwrap();
        assert_eq!(ids(&store.list().await.unwrap()), ["me/c"]);
    }

    async fn location_rows(store: &Store) -> Vec<(i64, String, i64, String)> {
        let conn = store.reader().await;
        let mut r = conn
            .query(
                "SELECT rowid, path, size, ext FROM entries WHERE space = 'me' AND location = 'l' ORDER BY path",
                (),
            )
            .await
            .unwrap();
        let mut out = Vec::new();
        while let Some(row) = r.next().await.unwrap() {
            out.push((
                int(row.get_value(0).unwrap()),
                text(row.get_value(1).unwrap()),
                int(row.get_value(2).unwrap()),
                text(row.get_value(3).unwrap()),
            ));
        }
        out
    }

    #[tokio::test]
    async fn a_new_index_writes_only_what_changed() {
        use drive_files::index::{IndexEntry, LocationIndex};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("drive.db")).await.unwrap();
        let e = |path: &str, size: u64| IndexEntry {
            path: path.into(),
            dir: false,
            size,
            mtime: 1,
            sampled: format!("{size:064x}"),
        };
        let idx = |entries| LocationIndex {
            location: "l".into(),
            root: "/".into(),
            built: 0,
            entries,
        };
        store
            .put_index(
                "me",
                &idx(vec![e("a.wav", 1), e("b.wav", 2), e("c.wav", 3)]),
            )
            .await
            .unwrap();
        let before = location_rows(&store).await;
        // b changes, c goes, d comes; out of order on purpose.
        store
            .put_index(
                "me",
                &idx(vec![e("d.mp3", 4), e("b.wav", 20), e("a.wav", 1)]),
            )
            .await
            .unwrap();
        let after = location_rows(&store).await;
        let paths: Vec<(&str, i64, &str)> = after
            .iter()
            .map(|r| (r.1.as_str(), r.2, r.3.as_str()))
            .collect();
        assert_eq!(
            paths,
            [
                ("a.wav", 1, "wav"),
                ("b.wav", 20, "wav"),
                ("d.mp3", 4, "mp3")
            ]
        );
        assert_eq!(
            after[0].0, before[0].0,
            "an unchanged row is left as it was"
        );
        assert_eq!(after[1].0, before[1].0, "a changed row is updated in place");
        // The totals follow the new index.
        let conn = store.reader().await;
        let mut r = conn
            .query("SELECT ext, files, bytes FROM entry_stats WHERE space = 'me' AND location = 'l' ORDER BY ext", ())
            .await
            .unwrap();
        let mut stats = Vec::new();
        while let Some(row) = r.next().await.unwrap() {
            stats.push((
                text(row.get_value(0).unwrap()),
                int(row.get_value(1).unwrap()),
                int(row.get_value(2).unwrap()),
            ));
        }
        assert_eq!(
            stats,
            [("mp3".to_string(), 1, 4), ("wav".to_string(), 2, 21)]
        );
    }

    #[tokio::test]
    #[ignore = "timing, by hand"]
    async fn timing_a_big_reindex() {
        use drive_files::index::{IndexEntry, LocationIndex};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("drive.db")).await.unwrap();
        let n = 300_000;
        let mut entries: Vec<IndexEntry> = (0..n)
            .map(|i| IndexEntry {
                path: format!("Pack {:04}/Sample {i:07}.wav", i / 40),
                dir: false,
                size: i as u64,
                mtime: 1,
                sampled: format!("{i:064x}"),
            })
            .collect();
        let idx = |entries: Vec<IndexEntry>| LocationIndex {
            location: "l".into(),
            root: "/".into(),
            built: 0,
            entries,
        };
        let t = std::time::Instant::now();
        store.put_index("me", &idx(entries.clone())).await.unwrap();
        eprintln!("first: {:?}", t.elapsed());
        entries[1234].size += 1;
        entries.push(IndexEntry {
            path: "Pack 9999/new.wav".into(),
            dir: false,
            size: 1,
            mtime: 1,
            sampled: "a".repeat(64),
        });
        let t = std::time::Instant::now();
        store.put_index("me", &idx(entries)).await.unwrap();
        eprintln!("one change: {:?}", t.elapsed());
    }
}
