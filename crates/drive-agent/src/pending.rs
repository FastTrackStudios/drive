//! Write-back: blobs written here and kept in this device's cache whose
//! upload to the node is still to come.
//!
//! Saving a file never waits on the network: its bytes are committed to
//! the cache first (fsynced), its tree entry points at the new hash, and
//! the blob's hash goes in this queue (`pending/<hash>`, one small file
//! each, written whole and fsynced, so it survives a crash and a
//! restart). A background task sends each one to the node with growing
//! waits between tries, and only takes it off the queue once the node
//! holds it. A blob still queued is never evicted, and a refusal keeps it
//! queued (and the local copy), with the reason shown.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// One blob waiting for the node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub hash: String,
    pub size: u64,
    /// When it was queued (ms since the epoch).
    pub since: i64,
    /// Tries that failed so far.
    #[serde(default)]
    pub tries: u32,
    /// Not tried again before this (ms since the epoch).
    #[serde(default)]
    pub next: i64,
    /// Why the last try failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The node answered and refused it (rather than not answering).
    #[serde(default)]
    pub refused: bool,
    /// Its bytes are a working copy's file, in place on this disk, not a
    /// copy in the cache (drive#263).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_place: Option<InPlace>,
}

/// A working copy's file whose bytes are a queued blob, as it was when it
/// was hashed. Changed since (another size or modified time): those bytes
/// are gone, and the newer ones go up on the working copy's next pass.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InPlace {
    pub path: PathBuf,
    pub size: u64,
    /// Its modified time then (ms since the epoch).
    pub mtime: i64,
}

impl InPlace {
    /// Whether the file is still there as it was.
    pub fn is_there(&self) -> bool {
        crate::working::disk_now(&self.path)
            .is_some_and(|d| d.size == self.size && d.mtime == self.mtime)
    }
}

impl Item {
    /// What the mount's `user.drive.upload` shows.
    pub fn describe(&self) -> String {
        match (&self.error, self.refused) {
            (None, _) => "uploading".into(),
            (Some(e), true) => format!(
                "the node refused it ({e}); kept here, tried {} times",
                self.tries
            ),
            (Some(e), false) => format!(
                "waiting for the node ({e}); kept here, tried {} times",
                self.tries
            ),
        }
    }
}

/// The queue, in the agent's folder.
pub struct Pending {
    dir: PathBuf,
    /// Woken when a blob is queued, so the sender tries it at once.
    pub(crate) kick: tokio::sync::Notify,
    /// Set when every blob should be tried now, waits or not (the node is
    /// back).
    retry: std::sync::atomic::AtomicBool,
    /// The wait after a first failed try; doubled each time after.
    first_wait: Duration,
}

/// The longest wait between two tries.
const MAX_WAIT: Duration = Duration::from_secs(600);

impl Pending {
    pub fn new(agent_dir: &Path) -> Pending {
        Pending {
            dir: agent_dir.join("pending"),
            kick: tokio::sync::Notify::new(),
            retry: Default::default(),
            first_wait: Duration::from_secs(2),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_first_wait(mut self, wait: Duration) -> Pending {
        self.first_wait = wait;
        self
    }

    /// Try every blob again now, whatever its wait (the node is back).
    pub fn retry_now(&self) {
        self.retry.store(true, std::sync::atomic::Ordering::Relaxed);
        self.kick.notify_one();
    }

    /// Whether [`Pending::retry_now`] was asked since the last call.
    pub fn take_retry_now(&self) -> bool {
        self.retry.swap(false, std::sync::atomic::Ordering::Relaxed)
    }

    fn path(&self, hash: &str) -> Result<PathBuf, String> {
        Ok(self.dir.join(crate::synced::hash(hash)?))
    }

    /// Whether `hash` still waits for the node.
    pub fn has(&self, hash: &str) -> bool {
        self.path(hash).is_ok_and(|p| p.exists())
    }

    pub fn get(&self, hash: &str) -> Option<Item> {
        let bytes = std::fs::read(self.path(hash).ok()?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Queue `hash` (durably: on disk and fsynced before this returns).
    /// Already queued: left as it is.
    pub fn add(&self, hash: &str, size: u64) -> Result<(), String> {
        self.queue(hash, size, None)
    }

    /// Queue `hash`, whose bytes are a working copy's file in place
    /// ([`Pending::add`] otherwise). Already queued from a file that is not
    /// there as it was any more (its folder was renamed): sent from this one.
    pub fn add_in_place(&self, hash: &str, size: u64, file: InPlace) -> Result<(), String> {
        match self.get(hash) {
            Some(queued) if queued.in_place.as_ref().is_some_and(|f| !f.is_there()) => {
                self.write(&Item {
                    in_place: Some(file),
                    next: 0,
                    ..queued
                })?;
                self.kick.notify_one();
                Ok(())
            }
            _ => self.queue(hash, size, Some(file)),
        }
    }

    /// A working copy's file, or a folder of them, is now at `to`: what waits to be sent from under `from` is sent from there.
    pub fn moved(&self, from: &Path, to: &Path) {
        for item in self.list() {
            let Some(file) = &item.in_place else { continue };
            let Ok(rest) = file.path.strip_prefix(from) else {
                continue;
            };
            let path = match rest.as_os_str().is_empty() {
                true => to.to_path_buf(),
                false => to.join(rest),
            };
            let moved = InPlace {
                path,
                ..file.clone()
            };
            if moved.is_there()
                && let Err(e) = self.write(&Item {
                    in_place: Some(moved),
                    ..item.clone()
                })
            {
                tracing::warn!(blob.hash = %item.hash, error = %e, "a pending upload's new place could not be recorded");
            }
        }
    }

    /// Off the queue because `file` is not there as it was any more, unless
    /// it is sent from another place by now.
    pub fn let_go(&self, hash: &str, file: &InPlace) {
        if self
            .get(hash)
            .is_some_and(|i| i.in_place.as_ref() == Some(file))
        {
            self.done(hash);
        }
    }

    fn queue(&self, hash: &str, size: u64, in_place: Option<InPlace>) -> Result<(), String> {
        if self.has(hash) {
            return Ok(());
        }
        self.write(&Item {
            hash: hash.to_string(),
            size,
            since: drive_files::now_ms(),
            in_place,
            ..Item::default()
        })?;
        self.kick.notify_one();
        Ok(())
    }

    fn write(&self, item: &Item) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let path = self.path(&item.hash)?;
        let bytes = serde_json::to_vec(item).expect("an item serializes");
        write_durably(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Every blob still waiting, oldest first.
    pub fn list(&self) -> Vec<Item> {
        let mut items: Vec<Item> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                drive_files::blob::valid_hash(&name).then_some(())?;
                let bytes = std::fs::read(e.path()).ok()?;
                // A file that does not read back is still a blob to send.
                Some(serde_json::from_slice(&bytes).unwrap_or(Item {
                    hash: name,
                    ..Item::default()
                }))
            })
            .collect();
        items.sort_by_key(|i| i.since);
        items
    }

    /// The node holds it: off the queue.
    pub fn done(&self, hash: &str) {
        if let Ok(p) = self.path(hash) {
            let _ = std::fs::remove_file(p);
        }
    }

    /// A try failed: kept, tried again after a wait that grows each time.
    pub fn failed(&self, hash: &str, error: &str, refused: bool) {
        // Taken off by another sender meanwhile: it is on the node.
        let Some(mut item) = self.get(hash) else {
            return;
        };
        item.tries = item.tries.saturating_add(1);
        item.error = Some(error.to_string());
        item.refused = refused;
        item.next = drive_files::now_ms() + self.wait_after(item.tries).as_millis() as i64;
        if let Err(e) = self.write(&item) {
            tracing::warn!(blob.hash = %hash, error = %e, "a pending upload's retry could not be recorded");
        }
    }

    /// The wait after `tries` failed tries.
    pub fn wait_after(&self, tries: u32) -> Duration {
        let n = tries.saturating_sub(1).min(16);
        self.first_wait.saturating_mul(1 << n).min(MAX_WAIT)
    }

    /// The blobs due for a try now, and how long until the next one after
    /// them is (none: nothing else waits). A time further off than the
    /// longest wait was written while the clock was ahead: due too.
    pub fn due(&self, now: i64) -> (Vec<Item>, Option<Duration>) {
        let latest = now.saturating_add(MAX_WAIT.as_millis() as i64);
        let (due, later): (Vec<Item>, Vec<Item>) = self
            .list()
            .into_iter()
            .partition(|i| i.next <= now || i.next > latest);
        let next = later
            .iter()
            .map(|i| Duration::from_millis((i.next - now).max(0) as u64))
            .min();
        (due, next)
    }
}

/// `bytes` into `dest` whole or not at all, on the disk before this
/// returns: a temp file fsynced, renamed over `dest`, and the folder
/// fsynced (so the rename survives a crash too).
pub(crate) fn write_durably(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = crate::stream::tmp_beside(dest);
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        sync_file(&f)?;
        std::fs::rename(&tmp, dest)?;
        sync_dir(dest)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// The folder holding `path`, fsynced: a rename or new file in it is on
/// the disk.
pub(crate) fn sync_dir(path: &Path) -> std::io::Result<()> {
    match path.parent() {
        Some(d) => sync_folder(d),
        None => Ok(()),
    }
}

/// A folder's own list of names, on the disk. Done when its file system
/// does not know how (some network shares): there is nothing more to ask.
pub(crate) fn sync_folder(dir: &Path) -> std::io::Result<()> {
    match sync_file(&std::fs::File::open(dir)?) {
        Err(e) if is_unsupported(&e) => Ok(()),
        r => r,
    }
}

/// A file's bytes, on the disk: as far as its file system can (macOS asks
/// for the drive's own cache to be emptied too, which shares refuse).
pub(crate) fn sync_file(f: &std::fs::File) -> std::io::Result<()> {
    match f.sync_all() {
        #[cfg(unix)]
        Err(e) if is_unsupported(&e) => {
            use std::os::fd::AsRawFd;
            // SAFETY: the descriptor is open for as long as `f` is.
            match unsafe { libc::fsync(f.as_raw_fd()) } {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        }
        r => r,
    }
}

fn is_unsupported(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    let known = matches!(
        e.raw_os_error(),
        Some(libc::ENOTSUP | libc::EINVAL | libc::ENOTTY)
    );
    #[cfg(not(unix))]
    let known = true;
    known || e.kind() == std::io::ErrorKind::Unsupported
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(n: u8) -> String {
        drive_files::hash::of_bytes(&[n])
    }

    #[test]
    fn a_queued_blob_is_kept_across_a_restart_until_it_is_done() {
        let dir = tempfile::tempdir().unwrap();
        let q = Pending::new(dir.path());
        q.add(&h(1), 1).unwrap();
        q.add(&h(2), 2).unwrap();
        assert!(q.has(&h(1)));
        // Queuing it again keeps its first record.
        q.failed(&h(1), "no answer", false);
        q.add(&h(1), 1).unwrap();
        assert_eq!(q.get(&h(1)).unwrap().tries, 1);

        // A new process (the agent restarted) finds both.
        let again = Pending::new(dir.path());
        let hashes: Vec<String> = again.list().into_iter().map(|i| i.hash).collect();
        assert_eq!(hashes.len(), 2);
        assert!(hashes.contains(&h(1)) && hashes.contains(&h(2)));
        again.done(&h(1));
        assert!(!again.has(&h(1)) && again.has(&h(2)));
        assert!(!q.has(&h(1)));
    }

    #[test]
    fn a_failed_try_waits_longer_each_time_and_keeps_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let q = Pending::new(dir.path());
        assert_eq!(q.wait_after(1), Duration::from_secs(2));
        assert_eq!(q.wait_after(2), Duration::from_secs(4));
        assert_eq!(q.wait_after(3), Duration::from_secs(8));
        assert_eq!(q.wait_after(40), MAX_WAIT);

        q.add(&h(3), 3).unwrap();
        let now = drive_files::now_ms();
        let (due, _) = q.due(now);
        assert_eq!(due.len(), 1, "a new one is due at once");
        q.failed(&h(3), "413 Payload Too Large", true);
        let item = q.get(&h(3)).unwrap();
        assert!(item.refused && item.tries == 1);
        assert!(item.describe().contains("refused"), "{}", item.describe());
        let (due, next) = q.due(now);
        assert!(due.is_empty(), "not before its wait");
        assert!(next.is_some_and(|n| n <= Duration::from_secs(3)));
        let (due, _) = q.due(now + 3_000);
        assert_eq!(due.len(), 1, "due again after it");
    }

    /// A folder renamed while its files wait to be sent: they are sent from
    /// where they are now, and letting go of the old place does not undo it.
    #[test]
    fn a_queued_file_is_sent_from_where_its_folder_went() {
        let t = tempfile::tempdir().unwrap();
        let q = Pending::new(t.path());
        let (old, new) = (t.path().join("Take 1"), t.path().join("Take 2"));
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("a.wav"), b"a").unwrap();
        let d = crate::working::disk_now(&old.join("a.wav")).unwrap();
        let at = |dir: &Path| InPlace {
            path: dir.join("a.wav"),
            size: d.size,
            mtime: d.mtime,
        };
        q.add_in_place(&h(6), 1, at(&old)).unwrap();
        std::fs::rename(&old, &new).unwrap();
        q.moved(&old, &new);
        assert_eq!(q.get(&h(6)).unwrap().in_place, Some(at(&new)));
        q.let_go(&h(6), &at(&old));
        assert!(q.has(&h(6)), "it is sent from the new place");
        q.let_go(&h(6), &at(&new));
        assert!(!q.has(&h(6)));

        // Not told of the rename: queued again from the new place, it goes.
        q.add_in_place(&h(7), 1, at(&old)).unwrap();
        q.add_in_place(&h(7), 1, at(&new)).unwrap();
        assert_eq!(q.get(&h(7)).unwrap().in_place, Some(at(&new)));
    }

    #[test]
    fn a_try_put_off_by_a_clock_that_was_ahead_is_due() {
        let dir = tempfile::tempdir().unwrap();
        let q = Pending::new(dir.path());
        let now = drive_files::now_ms();
        let half = MAX_WAIT.as_millis() as i64 / 2;
        for (n, next) in [(1, now + 365 * 24 * 3600 * 1000), (2, now + half)] {
            q.add(&h(n), 1).unwrap();
            let mut item = q.get(&h(n)).unwrap();
            item.next = next;
            q.write(&item).unwrap();
        }
        let (due, wait) = q.due(now);
        let due: Vec<String> = due.into_iter().map(|i| i.hash).collect();
        assert_eq!(due, [h(1)]);
        assert_eq!(wait, Some(Duration::from_millis(half as u64)));
    }

    #[test]
    fn junk_in_the_queue_folder_is_not_a_blob() {
        let dir = tempfile::tempdir().unwrap();
        let q = Pending::new(dir.path());
        q.add(&h(4), 4).unwrap();
        std::fs::write(dir.path().join("pending").join("notes.txt"), b"x").unwrap();
        // A record torn by a crash is still sent.
        std::fs::write(dir.path().join("pending").join(h(5)), b"{").unwrap();
        let mut hashes: Vec<String> = q.list().into_iter().map(|i| i.hash).collect();
        hashes.sort();
        let mut want = vec![h(4), h(5)];
        want.sort();
        assert_eq!(hashes, want);
        assert!(q.add("../escape", 1).is_err());
    }
}

/// The agent's sender against a small node that keeps what it is sent.
#[cfg(test)]
pub(crate) mod agent_tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use drive_files::{space, tree};

    use super::*;
    use crate::agent::{Agent, Config, State};

    /// A node's `/blobs`: what was put, and how many puts came; the first
    /// `fail` puts are answered with `status`.
    #[derive(Default)]
    pub(crate) struct FakeNode {
        pub blobs: tokio::sync::Mutex<HashMap<String, Vec<u8>>>,
        pub puts: AtomicUsize,
        pub gets: AtomicUsize,
        fail: usize,
        status: u16,
    }

    /// The fake node, serving; its sync address (`ws://…/sync`).
    pub(crate) async fn fake_node(fail: usize, status: u16) -> (String, Arc<FakeNode>) {
        use axum::extract::{Path as P, State as S};
        use axum::http::StatusCode;
        let node = Arc::new(FakeNode {
            fail,
            status,
            ..FakeNode::default()
        });
        let app = axum::Router::new()
            .route(
                "/blobs/{hash}",
                axum::routing::put(
                    |S(n): S<Arc<FakeNode>>, P(h): P<String>, body: axum::body::Bytes| async move {
                        let i = n.puts.fetch_add(1, Ordering::SeqCst);
                        if i < n.fail {
                            return StatusCode::from_u16(n.status).unwrap();
                        }
                        n.blobs.lock().await.insert(h, body.to_vec());
                        StatusCode::OK
                    },
                )
                .get(|S(n): S<Arc<FakeNode>>, P(h): P<String>| async move {
                    n.gets.fetch_add(1, Ordering::SeqCst);
                    match n.blobs.lock().await.get(&h) {
                        Some(b) => Ok(b.clone()),
                        None => Err(StatusCode::NOT_FOUND),
                    }
                }),
            )
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(node.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("ws://{addr}/sync"), node)
    }

    pub(crate) fn config(node: &str) -> Config {
        Config {
            node: node.into(),
            space: "home".into(),
            device_id: "dev-1".into(),
            device_name: "Voyager".into(),
            storages: Vec::new(),
            pins: Vec::new(),
            token: None,
            token_expires: None,
            token_since: None,
            signed_in_as: None,
            allow_evict: false,
            relay: None,
            allow_rule_moves: false,
            issuer: None,
            peers: Vec::new(),
            kache: Default::default(),
            apps: Default::default(),
            server: Default::default(),
            search: Default::default(),
            stay_home: None,
        }
    }

    async fn agent(dir: &Path, node: &str) -> Agent {
        let mut a = Agent::start_with(dir, config(node), "Voyager", dir.join("state")).await;
        a.pending = Pending::new(dir).with_first_wait(Duration::from_millis(50));
        a
    }

    async fn until(what: &str, f: impl Fn() -> bool) {
        let t = std::time::Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(20), "never: {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The node's copy was cut short by a crash there: the whole file goes
    /// up again, and only then does this computer say the node has it. One
    /// that is whole there is not sent twice.
    #[tokio::test]
    async fn a_copy_cut_short_on_the_node_is_sent_again() {
        for (there, puts) in [(&b"saved on"[..], 1), (&b"saved on the train"[..], 0)] {
            let dir = tempfile::tempdir().unwrap();
            let (url, node) = fake_node(0, 500).await;
            let a = agent(dir.path(), &url).await;
            let id = tree::create_file(&a.files, None, "take.wav").unwrap();
            let src = dir.path().join("take.wav");
            std::fs::write(&src, b"saved on the train").unwrap();
            let (h, _) = a.write_back(id, &src).await.unwrap();
            node.blobs.lock().await.insert(h.clone(), there.to_vec());
            a.send_pending(&h).await.unwrap();
            assert_eq!(node.puts.load(Ordering::SeqCst), puts);
            assert_eq!(node.blobs.lock().await[&h], b"saved on the train");
            assert!(!a.pending.has(&h));
        }
    }

    /// The node answers 500 twice: the blob stays queued, kept here, and
    /// never let go by placement meanwhile; the third try lands it.
    #[tokio::test]
    async fn a_failing_node_is_tried_again_and_the_blob_is_never_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let (url, node) = fake_node(2, 500).await;
        let a = Arc::new(agent(dir.path(), &url).await);
        a.cfg.lock().unwrap().allow_evict = true;
        let id = tree::create_file(&a.files, None, "take.wav").unwrap();
        let src = dir.path().join("take.wav");
        std::fs::write(&src, b"saved on the train").unwrap();
        let (h, size) = a.write_back(id, &src).await.unwrap();
        tree::set_content(&a.files, id, size, &h).unwrap();
        assert!(a.pending.has(&h), "queued");
        assert_eq!(node.puts.load(Ordering::SeqCst), 0, "saving sent nothing");
        let e = tree::entry(&a.files, id).unwrap();
        assert_eq!(a.state(&e), State::Uploading);

        // Long unused, and a storage says it holds it: placement would let
        // it go, but it is still to reach the node.
        let cached = a.cache_path(&h).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(30 * 24 * 3600);
        std::fs::File::options()
            .write(true)
            .open(&cached)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(old)
                    .set_modified(old),
            )
            .unwrap();
        space::set_held(&a.space, "nas", &h, Some("stored")).unwrap();
        let done = a.place().await;
        assert_eq!(done.evicted, 0);
        assert!(cached.exists(), "a pending blob is never evicted");
        // Unpinning lets nothing go either.
        a.pin(&e, false).await.unwrap();
        assert!(cached.exists());

        tokio::spawn(a.clone().send_pending_forever());
        let q = a.clone();
        let hh = h.clone();
        until("the blob reached the node", move || !q.pending.has(&hh)).await;
        assert_eq!(node.puts.load(Ordering::SeqCst), 3, "two failures, then it");
        assert_eq!(
            node.blobs.lock().await.get(&h).map(Vec::as_slice),
            Some(&b"saved on the train"[..])
        );
        assert!(
            space::holders(&a.space, &h)
                .iter()
                .any(|(w, how)| w == "node" && how == "stored")
        );
        assert_eq!(a.state(&e), State::Local);
    }

    /// Refused (4xx): kept, queued with the reason, tried again.
    #[tokio::test]
    async fn a_refused_blob_is_kept_with_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let (url, node) = fake_node(1, 413).await;
        let a = agent(dir.path(), &url).await;
        let id = tree::create_file(&a.files, None, "big.wav").unwrap();
        let src = dir.path().join("big.wav");
        std::fs::write(&src, b"too big, says the node").unwrap();
        let (h, _) = a.write_back(id, &src).await.unwrap();
        assert!(a.send_pending(&h).await.is_err());
        let item = a.pending.get(&h).expect("still queued");
        assert!(item.refused && item.tries == 1, "{item:?}");
        assert!(item.describe().contains("413"), "{}", item.describe());
        assert!(a.cache_path(&h).unwrap().exists(), "the copy here stays");
        // Its wait passed, the next try lands it.
        tokio::time::sleep(Duration::from_millis(80)).await;
        a.drain_pending(false).await;
        assert!(!a.pending.has(&h));
        assert_eq!(node.puts.load(Ordering::SeqCst), 2);
    }

    /// Queued by one run, sent by the next (the agent restarted offline).
    #[tokio::test]
    async fn the_queue_is_resumed_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let h = {
            let a = agent(dir.path(), "ws://127.0.0.1:1/sync").await;
            let id = tree::create_file(&a.files, None, "notes.txt").unwrap();
            let src = dir.path().join("notes.txt");
            std::fs::write(&src, b"written offline").unwrap();
            let (h, _) = a.upload(id, &src).await.unwrap();
            assert!(a.pending.has(&h), "the node refused: still queued");
            h
        };
        let (url, node) = fake_node(0, 200).await;
        let a = Arc::new(agent(dir.path(), &url).await);
        assert!(a.pending.has(&h));
        tokio::spawn(a.clone().send_pending_forever());
        let q = a.clone();
        let hh = h.clone();
        until("the resumed blob reached the node", move || {
            !q.pending.has(&hh)
        })
        .await;
        assert!(node.blobs.lock().await.contains_key(&h));
    }
}
