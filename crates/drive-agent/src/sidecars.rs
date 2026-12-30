//! Sidecars of this device's files: made here, where the bytes are, and
//! put on the node. The node asks for them when the app wants one that is
//! missing ([`Agent::answer_sidecars`]); the service also fills in what is
//! missing in the background ([`Agent::backfill_sidecars`]), a file at a
//! time on a low-priority thread, after indexing, never in its way.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use drive_files::space::Location;
use drive_sidecars::produce::{self, Limits, Made};
use drive_sidecars::{Kind, kinds_for, sampled_key};

use crate::agent::Agent;
use crate::places::{confined, inside};

/// Files up to this size are fully hashed as well, so their sidecars are
/// also found by full hash (a copy of the file in the space's tree).
const FULL_HASH_MAX: u64 = 1 << 30;
/// A file in a storage location (a bucket) is downloaded to be read, up to
/// this size.
const FROM_STORAGE_MAX: u64 = 256 << 20;

/// What a pass did.
#[derive(Clone, Debug, Default)]
pub struct Pass {
    pub files: usize,
    pub made: usize,
    pub no_generator: usize,
    pub failed: usize,
    /// Files whose sidecars failed before with the generators there are
    /// now, left alone (drive#219).
    pub skipped: usize,
    pub bytes: u64,
}

/// Where the files whose sidecars could not be made are remembered.
const FAILED_FILE: &str = "sidecars-failed.json";
/// The most remembered (beyond it, some are forgotten and tried again).
const FAILED_MAX: usize = 20_000;

/// Files whose sidecars could not be made, by content key (drive#219):
/// one is not tried again until its content changes (a new key) or the
/// generator of a kind it needs does (a new version). Without this the
/// same damaged files failed on every background pass, forever.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct Failed {
    #[serde(default)]
    files: BTreeMap<String, FailedFile>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct FailedFile {
    /// The kinds tried, each with its generator's version (`peaks@1`).
    tried: Vec<String>,
    /// Where it was, and why it failed (for a person reading the file).
    path: String,
    why: String,
}

/// Each kind with the version of the generator that makes it now.
fn tried(kinds: &[Kind]) -> Vec<String> {
    kinds
        .iter()
        .map(|k| format!("{}@{}", k.as_str(), k.version()))
        .collect()
}

impl Failed {
    /// The record in `dir` (none, or unreadable: empty).
    fn load(dir: &Path) -> Failed {
        std::fs::read(dir.join(FAILED_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save(&self, dir: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        crate::agent::write_atomic(&dir.join(FAILED_FILE), &bytes)
    }

    /// Whether every one of `kinds` already failed for `key`, with the
    /// generator there is now.
    fn known(&self, key: &str, kinds: &[Kind]) -> bool {
        self.files
            .get(key)
            .is_some_and(|f| tried(kinds).iter().all(|t| f.tried.contains(t)))
    }

    /// Say once why `path`'s sidecars failed, and remember it.
    fn gave_up(&mut self, loc: &Location, path: &str, key: &str, kinds: &[Kind], why: &str) {
        tracing::warn!(
            sidecar.location = %loc.name,
            sidecar.path = %path,
            sidecar.source = %key,
            error = %why,
            "a file's sidecars could not be made; it is not tried again until it or its generator changes"
        );
        self.record(key, kinds, path, why);
    }

    fn record(&mut self, key: &str, kinds: &[Kind], path: &str, why: &str) {
        if !self.files.contains_key(key) && self.files.len() >= FAILED_MAX {
            self.files.pop_first();
        }
        self.files.insert(
            key.to_string(),
            FailedFile {
                tried: tried(kinds),
                path: path.to_string(),
                why: why.to_string(),
            },
        );
    }
}

/// Why a job made nothing: the file itself (unreadable, or its generator
/// failed on it, which trying again won't change), or the node (which a
/// later pass may find answering).
#[derive(Debug)]
enum JobError {
    File(String),
    Node(String),
}

impl From<JobError> for String {
    fn from(e: JobError) -> String {
        match e {
            JobError::File(w) | JobError::Node(w) => w,
        }
    }
}

/// A file to make sidecars of: where it is here, and its content key.
struct Job {
    path: PathBuf,
    name: String,
    key: String,
    size: u64,
    kinds: Vec<Kind>,
    /// A temporary copy (from a storage), removed after.
    temp: bool,
}

impl Job {
    /// Give the job up without making anything: its temporary copy goes.
    fn discard(self) {
        if self.temp {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Which of the kinds asked for to make, when the node may have some.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remake {
    /// Every kind asked for, even those the node has (the node's `force`).
    All,
    /// Only the kinds the node lacks.
    Missing,
}

impl Remake {
    /// The node's `force` flag, as a choice.
    #[must_use]
    pub fn forced(force: bool) -> Remake {
        if force { Remake::All } else { Remake::Missing }
    }
}

/// The kinds of `kinds` that `missing` (the node's `(key, kind)` answer)
/// lists for `key`, in the order asked.
fn missing_kinds(key: &str, kinds: &[Kind], missing: &[(String, String)]) -> Vec<Kind> {
    kinds
        .iter()
        .copied()
        .filter(|kind| missing.iter().any(|(k, n)| k == key && n == kind.as_str()))
        .collect()
}

/// Run `f` on a thread of its own at a low priority (nice 10 on Linux),
/// so making sidecars never slows indexing, sync or the person's work.
async fn low_priority<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("drive-sidecars".into())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            // SAFETY: setpriority on this thread's own id only changes its
            // scheduling priority.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, 10);
            }
            let _ = tx.send(f());
        })
        .ok()?;
    rx.await.ok()
}

impl Agent {
    fn node_and_token(&self) -> (String, Option<String>) {
        let c = self.cfg.lock().expect("cfg");
        (c.node_http(), c.token.clone())
    }

    fn with_token(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.node_and_token().1 {
            Some(t) if !t.is_empty() => rb.bearer_auth(t),
            _ => rb,
        }
    }

    /// The kinds asked for that this device makes: where files stay home,
    /// only [`crate::stay_home::KINDS`].
    fn may_make(&self, asked: &[String]) -> Result<Vec<Kind>, String> {
        let mut kinds: Vec<Kind> = asked.iter().filter_map(|k| Kind::parse(k)).collect();
        if self.home.is_some() {
            kinds.retain(|k| crate::stay_home::KINDS.contains(k));
            if kinds.is_empty() {
                return Err(format!("no generator: {}", crate::stay_home::STAYS));
            }
        }
        Ok(kinds)
    }

    /// The file at `path` in one of this device's locations, ready to read.
    async fn job_for(&self, loc: &Location, rel: &str, kinds: Vec<Kind>) -> Result<Job, String> {
        let name = rel.rsplit('/').next().unwrap_or(rel).to_string();
        if loc.storage.is_empty() {
            let path = confined(Path::new(&loc.path), rel, &self.dir)
                .ok_or("a path outside the location")?;
            let p2 = path.clone();
            let (size, sampled) = tokio::task::spawn_blocking(move || {
                let size = std::fs::metadata(&p2).map(|m| m.len());
                (size, drive_files::hash::sampled(&p2))
            })
            .await
            .map_err(|e| e.to_string())?;
            return Ok(Job {
                path,
                name,
                key: sampled_key(&sampled.map_err(|e| format!("{rel}: {e}"))?),
                size: size.map_err(|e| format!("{rel}: {e}"))?,
                kinds,
                temp: false,
            });
        }
        // A bucket: brought here (only smaller files), then read as a file.
        let own = self
            .cfg
            .lock()
            .expect("cfg")
            .storages
            .iter()
            .find(|s| s.id == loc.storage)
            .cloned()
            .ok_or("its storage is not run here")?;
        let op = own.config.operator().map_err(|e| e.to_string())?;
        inside(Path::new("/"), rel).ok_or("a path outside the location")?;
        let key = format!(
            "{}/{}",
            loc.path.trim_matches('/'),
            rel.trim_start_matches('/')
        );
        let key = key.trim_start_matches('/').to_string();
        let meta = op.stat(&key).await.map_err(|e| e.to_string())?;
        if meta.content_length() > FROM_STORAGE_MAX {
            return Err(format!(
                "no generator: {} MB in a storage is over the {} MB cap",
                meta.content_length() >> 20,
                FROM_STORAGE_MAX >> 20
            ));
        }
        let bytes = op.read(&key).await.map_err(|e| e.to_string())?.to_vec();
        let dir = self.dir.join("tmp");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{}-{name}", drive_files::hash::of_bytes(&bytes)));
        std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
        let sampled = drive_files::hash::sampled(&path).map_err(|e| e.to_string())?;
        Ok(Job {
            path,
            name,
            key: sampled_key(&sampled),
            size: bytes.len() as u64,
            kinds,
            temp: true,
        })
    }

    /// Make a job's sidecars and put them on the node. `Err` starts with
    /// `no generator` when nothing here reads the file.
    async fn run_job(&self, job: Job) -> Result<Vec<Kind>, JobError> {
        let limits = Limits::default();
        let (path, name, kinds, size) = (
            job.path.clone(),
            job.name.clone(),
            job.kinds.clone(),
            job.size,
        );
        let started = std::time::Instant::now();
        let made = low_priority(move || {
            let full = (size <= FULL_HASH_MAX)
                .then(|| drive_files::hash::of_file(&path).ok())
                .flatten();
            produce::produce(&path, &name, &kinds, &limits).map(|m| (m, full))
        })
        .await;
        if job.temp {
            let _ = std::fs::remove_file(&job.path);
        }
        let (made, full) = made
            .ok_or_else(|| JobError::File("the producer stopped".into()))?
            .map_err(|e| JobError::File(e.to_string()))?;
        let mut out = Vec::new();
        for m in made {
            let kind = m.kind;
            self.upload_sidecar(&job.key, full.as_deref(), m)
                .await
                .map_err(JobError::Node)?;
            out.push(kind);
        }
        tracing::info!(
            sidecar.source = %job.key,
            sidecar.kinds = out.len(),
            sidecar.ms = started.elapsed().as_millis() as u64,
            "sidecars made"
        );
        Ok(out)
    }

    async fn upload_sidecar(&self, key: &str, full: Option<&str>, m: Made) -> Result<(), String> {
        if self.home.is_some() && !crate::stay_home::KINDS.contains(&m.kind) {
            return Err(crate::stay_home::STAYS.into());
        }
        let (node, _) = self.node_and_token();
        let mut q = vec![
            ("version", m.kind.version().to_string()),
            ("mime", m.mime.to_string()),
        ];
        if let Some(f) = full {
            q.push(("also", drive_sidecars::full_key(f)));
        }
        let r = self
            .with_token(
                self.http()
                    .put(format!("{node}/sidecar/{key}/{}", m.kind.as_str()))
                    .query(&q)
                    .body(m.bytes),
            )
            .send()
            .await
            .map_err(|e| format!("the node: {e}"))?;
        if !r.status().is_success() {
            return Err(format!("the node refused a sidecar ({})", r.status()));
        }
        Ok(())
    }

    /// The node asks for sidecars of a file in one of this device's
    /// locations: make them (with [`Remake::Missing`], only those the node
    /// lacks), put them there, answer with its content key.
    pub async fn answer_sidecars(
        &self,
        location: &str,
        path: &str,
        kinds: &[String],
        remake: Remake,
    ) -> Result<String, String> {
        let loc = self
            .my_locations()
            .into_iter()
            .find(|l| l.id == location)
            .ok_or("not one of this device's locations")?;
        let kinds = self.may_make(kinds)?;
        let mut job = self.job_for(&loc, path, kinds).await?;
        let key = job.key.clone();
        if remake == Remake::Missing {
            let missing = self.missing(std::slice::from_ref(&key), &job.kinds).await?;
            job.kinds = missing_kinds(&key, &job.kinds, &missing);
        }
        if job.kinds.is_empty() {
            job.discard();
        } else {
            self.run_job(job).await?;
        }
        Ok(key)
    }

    /// Sidecars of a file browsed on this device's disks (not in a
    /// location; already resolved and confined by `browse`): made here,
    /// put on the node; the answer is its content key. The file is only
    /// read.
    pub async fn browse_sidecars(&self, path: PathBuf, kinds: &[String]) -> Result<String, String> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut kinds = self.may_make(kinds)?;
        let fits = kinds_for(&name);
        kinds.retain(|k| fits.contains(k));
        if kinds.is_empty() {
            return Err("no generator: nothing derives that from this kind of file".into());
        }
        let p2 = path.clone();
        let (size, sampled) = tokio::task::spawn_blocking(move || {
            (
                std::fs::metadata(&p2).map(|m| m.len()),
                drive_files::hash::sampled(&p2),
            )
        })
        .await
        .map_err(|e| e.to_string())?;
        let job = Job {
            path,
            name,
            key: sampled_key(&sampled.map_err(|e| e.to_string())?),
            size: size.map_err(|e| e.to_string())?,
            kinds,
            temp: false,
        };
        let key = job.key.clone();
        self.run_job(job).await?;
        Ok(key)
    }

    /// Which of `keys` × `kinds` the node lacks.
    async fn missing(
        &self,
        keys: &[String],
        kinds: &[Kind],
    ) -> Result<Vec<(String, String)>, String> {
        let (node, _) = self.node_and_token();
        let body = serde_json::json!({
            "keys": keys,
            "kinds": kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
        });
        let r = self
            .with_token(
                self.http()
                    .post(format!("{node}/sidecars/missing"))
                    .json(&body),
            )
            .send()
            .await
            .map_err(|e| format!("the node: {e}"))?;
        if !r.status().is_success() {
            return Err(format!("the node answered {}", r.status()));
        }
        let v: serde_json::Value = r.json().await.map_err(|e| e.to_string())?;
        Ok(v["missing"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| Some((p[0].as_str()?.to_string(), p[1].as_str()?.to_string())))
            .collect())
    }

    /// One pass over this device's locations: make the missing sidecars
    /// (of `only` kinds, or all), at most `max_files` files; `force` makes
    /// them again even when the node has them.
    #[tracing::instrument(name = "drive.sidecars.backfill", skip_all, fields(process.rss_mb = tracing::field::Empty))]
    pub async fn backfill_sidecars(&self, only: &[Kind], force: bool, max_files: usize) -> Pass {
        let _rss = crate::telemetry::RssOnDrop;
        let mut pass = Pass::default();
        let mut failed = Failed::load(&self.dir);
        let mut learned = false;
        'pass: for loc in self.my_locations() {
            // Buckets are read by downloading: not in the background.
            if !loc.storage.is_empty() && !force {
                continue;
            }
            let mut pages = self.index_pages(&loc.id, "");
            while let Some(page) = pages.next().await {
                let files: Vec<_> = page
                    .iter()
                    .filter(|e| !e.dir && !e.sampled.is_empty())
                    .filter_map(|e| {
                        let kinds: Vec<Kind> = kinds_for(&e.path)
                            .into_iter()
                            .filter(|k| only.is_empty() || only.contains(k))
                            .collect();
                        (!kinds.is_empty()).then_some((e, kinds))
                    })
                    .collect();
                for chunk in files.chunks(500) {
                    let wanted: Vec<(String, Vec<Kind>)> = if force {
                        chunk
                            .iter()
                            .map(|(e, k)| (sampled_key(&e.sampled), k.clone()))
                            .collect()
                    } else {
                        let keys: Vec<String> =
                            chunk.iter().map(|(e, _)| sampled_key(&e.sampled)).collect();
                        let kinds: Vec<Kind> = if only.is_empty() {
                            Kind::ALL.to_vec()
                        } else {
                            only.to_vec()
                        };
                        let Ok(missing) = self.missing(&keys, &kinds).await else {
                            break 'pass;
                        };
                        chunk
                            .iter()
                            .filter_map(|(e, k)| {
                                let key = sampled_key(&e.sampled);
                                let need = missing_kinds(&key, k, &missing);
                                (!need.is_empty()).then_some((key, need))
                            })
                            .collect()
                    };
                    for (key, kinds) in wanted {
                        if pass.files >= max_files {
                            break 'pass;
                        }
                        // Failed before, and nothing has changed since: the
                        // pass's count is for the files it tries.
                        if !force && failed.known(&key, &kinds) {
                            pass.skipped += 1;
                            continue;
                        }
                        let Some((e, _)) =
                            chunk.iter().find(|(e, _)| sampled_key(&e.sampled) == key)
                        else {
                            continue;
                        };
                        pass.files += 1;
                        let job = match self.job_for(&loc, &e.path, kinds.clone()).await {
                            Ok(j) => j,
                            Err(w) if w.starts_with("no generator") => {
                                pass.no_generator += 1;
                                continue;
                            }
                            Err(w) if !loc.storage.is_empty() => {
                                // A storage that didn't answer may next time.
                                tracing::debug!(error = %w, "a file could not be brought from its storage for its sidecars");
                                pass.failed += 1;
                                continue;
                            }
                            Err(w) => {
                                failed.gave_up(&loc, &e.path, &key, &kinds, &w);
                                (learned, pass.failed) = (true, pass.failed + 1);
                                continue;
                            }
                        };
                        let size = job.size;
                        match self.run_job(job).await {
                            Ok(k) => {
                                pass.made += k.len();
                                // Made at last (forced, say): forgotten.
                                learned |= failed.files.remove(&key).is_some();
                            }
                            Err(JobError::File(w)) if w.starts_with("no generator") => {
                                // Tell the node, so it does not ask again.
                                pass.no_generator += 1;
                                self.report_miss(&key, &w).await;
                            }
                            Err(JobError::File(w)) => {
                                failed.gave_up(&loc, &e.path, &key, &kinds, &w);
                                (learned, pass.failed) = (true, pass.failed + 1);
                            }
                            Err(JobError::Node(w)) => {
                                // The node may answer next time: not remembered.
                                tracing::debug!(error = %w, "a sidecar could not be put on the node");
                                pass.failed += 1;
                            }
                        }
                        pass.bytes += size;
                    }
                }
            }
        }
        if learned && let Err(e) = failed.save(&self.dir) {
            tracing::warn!(error = %e, "the sidecars that failed could not be remembered");
        }
        pass
    }

    async fn report_miss(&self, key: &str, why: &str) {
        let (node, _) = self.node_and_token();
        let _ = self
            .with_token(
                self.http()
                    .post(format!("{node}/sidecars/miss"))
                    .json(&serde_json::json!({ "key": key, "why": why })),
            )
            .send()
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adopt::tests::{device, node};

    /// A sidecar's bytes on the node, if it has it.
    async fn fetch(http: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
        let r = http.get(url).send().await.unwrap();
        if !r.status().is_success() {
            return None;
        }
        Some(r.bytes().await.unwrap().to_vec())
    }

    #[test]
    fn missing_kinds_keeps_only_the_key_s_missing_kinds_in_order() {
        let missing = vec![
            ("k1".to_string(), "thumb-1024".to_string()),
            ("k2".to_string(), "thumb-256".to_string()),
            ("k1".to_string(), "peaks".to_string()),
        ];
        let kinds = [Kind::Thumb256, Kind::Thumb1024, Kind::Peaks];
        assert_eq!(
            missing_kinds("k1", &kinds, &missing),
            vec![Kind::Thumb1024, Kind::Peaks]
        );
        assert!(missing_kinds("k3", &kinds, &missing).is_empty());
    }

    /// The node holds one kind of two: unforced, only the other is made
    /// (the one it holds keeps its bytes); forced, both are.
    #[tokio::test(flavor = "multi_thread")]
    async fn unforced_answer_makes_only_the_kinds_the_node_lacks() {
        let (url, _node_dir) = node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = device(&url, dir.path(), "studio", "Studio PC").await;
        std::fs::write(disk.path().join("notes.txt"), "bridge twice\n".repeat(40)).unwrap();
        let loc = a.add_location("Notes", disk.path()).unwrap();
        let key = sampled_key(&drive_files::hash::sampled(&disk.path().join("notes.txt")).unwrap());
        let http = reqwest::Client::new();
        let sidecar = |kind: &str| format!("{url}/sidecar/{key}/{kind}");
        let held = b"the node's own thumb-256".to_vec();
        let put = http
            .put(sidecar("thumb-256"))
            .query(&[("version", "1"), ("mime", "image/png")])
            .body(held.clone())
            .send()
            .await
            .unwrap();
        assert!(put.status().is_success(), "{}", put.status());
        let kinds = ["thumb-256".to_string(), "thumb-1024".to_string()];

        let got = a
            .answer_sidecars(&loc.id, "notes.txt", &kinds, Remake::Missing)
            .await
            .unwrap();
        assert_eq!(got, key);
        assert!(
            fetch(&http, &sidecar("thumb-1024")).await.is_some(),
            "the missing kind is made"
        );
        assert_eq!(
            fetch(&http, &sidecar("thumb-256")).await,
            Some(held.clone()),
            "the held kind is left"
        );

        a.answer_sidecars(&loc.id, "notes.txt", &kinds, Remake::All)
            .await
            .unwrap();
        assert_ne!(
            fetch(&http, &sidecar("thumb-256")).await,
            Some(held),
            "forced, it is made again"
        );
    }

    #[test]
    fn a_failure_is_known_until_its_generator_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = Failed::default();
        f.record(
            "k1",
            &[Kind::Thumb256, Kind::Thumb1024],
            "a/broken.png",
            "failed: bad",
        );
        assert!(f.known("k1", &[Kind::Thumb256, Kind::Thumb1024]));
        assert!(f.known("k1", &[Kind::Thumb1024]), "a kind it tried");
        assert!(!f.known("k1", &[Kind::Peaks]), "a kind it never tried");
        assert!(!f.known("k2", &[Kind::Thumb256]), "another content");
        // A new generator version is a kind@version it never tried.
        f.files.get_mut("k1").unwrap().tried = vec!["thumb-256@0".into(), "thumb-1024@0".into()];
        assert!(!f.known("k1", &[Kind::Thumb256]));

        f.record("k1", &[Kind::Thumb256], "a/broken.png", "failed: bad");
        f.save(dir.path()).unwrap();
        let back = Failed::load(dir.path());
        assert!(back.known("k1", &[Kind::Thumb256]));
        assert_eq!(back.files["k1"].path, "a/broken.png");
        std::fs::write(dir.path().join(FAILED_FILE), b"not json").unwrap();
        assert!(
            Failed::load(dir.path()).files.is_empty(),
            "unreadable: forgotten"
        );
    }

    /// drive#219: a file its generator fails on is tried once, then left
    /// alone by the passes after, until its content changes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_fails_is_not_tried_again_until_it_changes() {
        let (url, _node_dir) = node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = device(&url, dir.path(), "studio", "Studio PC").await;
        let broken = disk.path().join("broken.png");
        std::fs::write(&broken, b"not a picture at all, just words").unwrap();
        std::fs::write(disk.path().join("notes.txt"), "bridge twice\n".repeat(40)).unwrap();
        let loc = a.add_location("Pictures", disk.path()).unwrap();
        a.index_location(&loc).await.unwrap();

        let first = a.backfill_sidecars(&[], false, 200).await;
        assert_eq!(
            (first.files, first.failed, first.skipped),
            (2, 1, 0),
            "{first:?}"
        );
        assert!(first.made > 0, "the readable file's sidecars are made");
        let key = sampled_key(&drive_files::hash::sampled(&broken).unwrap());
        let kept = Failed::load(dir.path());
        assert_eq!(kept.files[&key].path, "broken.png");
        assert!(
            kept.files[&key].why.contains("failed"),
            "{:?}",
            kept.files[&key]
        );

        let again = a.backfill_sidecars(&[], false, 200).await;
        assert_eq!(
            (again.files, again.failed, again.skipped),
            (0, 0, 1),
            "{again:?}"
        );

        // Changed: a new content key, tried again.
        std::fs::write(&broken, b"still not a picture, other words").unwrap();
        a.index_location(&loc).await.unwrap();
        let changed = a.backfill_sidecars(&[], false, 200).await;
        assert_eq!((changed.files, changed.failed), (1, 1), "{changed:?}");

        // Forced, every file is tried.
        let forced = a.backfill_sidecars(&[], true, 200).await;
        assert_eq!((forced.skipped, forced.failed), (0, 1), "{forced:?}");
    }
}
