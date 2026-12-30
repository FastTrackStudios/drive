//! Keeping files available: what a project marks available (its client
//! mixes), the kinds kept available (charts, documents) and what a share
//! link keeps go onto the node from the device that has them, so they can
//! be had, and shared, while that device is off. Big media stays put
//! otherwise.

use std::time::{Duration, Instant};

use drive_files::projects::{self, Available, Project};
use drive_files::space;
use drive_spine::kinds::Kinds;

use crate::agent::Agent;
use crate::linked::Linked;

/// About the most one [`Agent::make_available`] pass sends: it holds the
/// index lock, and what else needs that gets its turn between passes.
const PASS_BYTES: u64 = 8 << 30;

/// How often a long pass says what is on the node so far.
const SAY_EVERY: Duration = Duration::from_secs(10);

/// What asks for files to be kept available.
struct Wishes {
    kinds: Kinds,
    projects: Vec<Project>,
    /// The files a rule asked to keep highly available (docs/rules.md).
    rules: std::collections::HashSet<(String, String)>,
    links: Linked,
}

impl Wishes {
    /// Whether a file is to be on the node.
    fn want(&self, location: &str, path: &str, size: u64) -> bool {
        self.for_good(location, path, size) || self.links.keeps(&self.kinds, location, path)
    }

    /// Whether it is, with or without a share link.
    fn for_good(&self, location: &str, path: &str, size: u64) -> bool {
        let name = path.rsplit('/').next().unwrap_or_default();
        projects::in_available_part(&self.projects, location, path)
            || self.kinds.of_file(name, false).keeps_available(size)
            || self
                .rules
                .contains(&(location.to_string(), path.to_string()))
    }
}

impl Agent {
    async fn wishes(&self) -> Wishes {
        let kinds = Kinds::load(&self.spine);
        Wishes {
            projects: projects::projects(&self.space),
            rules: self.rule_wishes().await,
            links: Linked::with_links(drive_files::now_ms(), &self.space, &self.outgoing, &kinds),
            kinds,
        }
    }

    /// Put what should be available on the node; returns how many files went up.
    #[tracing::instrument(name = "drive.available.make", skip_all, fields(process.rss_mb = tracing::field::Empty))]
    pub async fn make_available(&self) -> usize {
        if self.may_send().is_err() {
            return 0;
        }
        let _rss = crate::telemetry::RssOnDrop;
        let wishes = self.wishes().await;
        let mut put = 0;
        let (mut left, mut said) = (PASS_BYTES, Instant::now());
        for loc in self.my_locations() {
            if self.index_db.meta(&loc.id).await.ok().flatten().is_none() {
                continue;
            }
            let have = projects::available(&self.space, &loc.id);
            let mut changed = false;
            let mut pages = self.index_pages(&loc.id, "");
            while let Some(page) = pages.next().await {
                for e in page.iter().filter(|e| !e.dir && !e.sampled.is_empty()) {
                    let rec = have.get(&e.path);
                    if !wishes.want(&loc.id, &e.path, e.size) {
                        if rec.is_some() {
                            let _ = projects::set_available(&self.space, &loc.id, &e.path, None);
                            changed = true;
                        }
                        continue;
                    }
                    if left == 0
                        || rec.is_some_and(|r| r.size == e.size as i64 && r.mtime == e.mtime)
                    {
                        continue;
                    }
                    left = left.saturating_sub(e.size);
                    match self.answer_fetch(&loc.id, &e.path).await {
                        Ok(hash) => {
                            let a = Available {
                                hash: hash.clone(),
                                size: e.size as i64,
                                mtime: e.mtime,
                            };
                            let _ =
                                projects::set_available(&self.space, &loc.id, &e.path, Some(&a));
                            let _ = space::set_held(&self.space, "node", &hash, Some("stored"));
                            changed = true;
                            put += 1;
                            if said.elapsed() >= SAY_EVERY {
                                self.commit_space();
                                said = Instant::now();
                            }
                        }
                        Err(err) => {
                            // Full: it would refuse the next one as well.
                            if err.starts_with("the node refused the bytes (507") {
                                left = 0;
                            }
                            tracing::warn!(location.name = %loc.name, error = %err, "a file could not be made available")
                        }
                    }
                }
            }
            // Files gone from the location are no longer available from it.
            for path in have.keys() {
                if self.index_entry(&loc.id, path).await.is_none() {
                    let _ = projects::set_available(&self.space, &loc.id, path, None);
                    changed = true;
                }
            }
            if changed {
                self.commit_space();
            }
        }
        put
    }

    /// Copy every available file into the public storages this device runs
    /// (the R2 bucket), so share links can send people straight there: not
    /// what only a share link keeps, which would outlive the link there.
    /// Returns how many went up.
    #[tracing::instrument(name = "drive.available.publish", skip_all, fields(process.rss_mb = tracing::field::Empty))]
    pub async fn publish_available(&self) -> usize {
        let _rss = crate::telemetry::RssOnDrop;
        let public = space::public(&self.space);
        let public: Vec<_> = self
            .stores
            .iter()
            .filter(|(sid, _)| public.contains_key(sid))
            .collect();
        if public.is_empty() {
            return 0;
        }
        let wishes = self.wishes().await;
        let mut hashes: Vec<String> = projects::all_available(&self.space)
            .into_iter()
            .filter(|(location, path, a)| {
                wishes.for_good(location, path, u64::try_from(a.size).unwrap_or(0))
            })
            .map(|(_, _, a)| a.hash)
            .filter(|h| !h.is_empty())
            .collect();
        hashes.sort();
        hashes.dedup();
        let mut put = 0;
        let cache = self.dir.join("cache");
        for h in &hashes {
            let wanted: Vec<_> = public
                .iter()
                .filter(|(sid, _)| {
                    !space::holders(&self.space, h)
                        .iter()
                        .any(|(who, _)| who == sid)
                })
                .collect();
            if wanted.is_empty() {
                continue;
            }
            // The bytes onto this disk once, a piece at a time and checked
            // (the cache's own copy when there is one), then into each
            // public storage from there: never the whole file in memory.
            let (file, tmp) = match self.cache_path(h) {
                Ok(p) if p.exists() => (p, None),
                _ => {
                    let _ = tokio::fs::create_dir_all(&cache).await;
                    let tmp = crate::stream::tmp_beside(&cache.join("publish"));
                    if let Err(e) = self.blob_into(h, &tmp).await {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        tracing::warn!(error = %e, "an available file could not be read to publish");
                        continue;
                    }
                    (tmp.clone(), Some(tmp))
                }
            };
            for (sid, store) in wanted {
                match crate::stream::file_to_store(store, h, &file).await {
                    Ok(()) => {
                        let _ = space::set_held(&self.space, sid, h, Some("stored"));
                        put += 1;
                    }
                    Err(e) => {
                        tracing::warn!(storage.id = %sid, error = %e, "a public storage refused a file")
                    }
                }
            }
            if let Some(tmp) = tmp {
                let _ = tokio::fs::remove_file(&tmp).await;
            }
        }
        if put > 0 {
            self.commit_space();
        }
        put
    }
}

impl Agent {
    /// (location, path) of every file a rule wants highly available.
    async fn rule_wishes(&self) -> std::collections::HashSet<(String, String)> {
        let space = self.cfg.lock().expect("cfg").space.clone();
        let doc = self
            .drive
            .open(&drive_rules::journal::journal_doc(&space))
            .await;
        drive_rules::journal::wished_available(&doc)
            .into_iter()
            .filter_map(|i| match i {
                drive_rules::Item::Location { location, path, .. } => Some((location, path)),
                drive_rules::Item::Drive { .. } => None,
            })
            .collect()
    }
}
