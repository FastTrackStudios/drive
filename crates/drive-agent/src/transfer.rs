//! This device's files over iroh (docs/transfer.md): the endpoint the
//! daemon runs, published in the space registry next to the device's
//! entry, letting in only the space's own node and devices, and serving
//! read-only, in place, the files the node asks for: of this device's
//! locations, and of its browsed volumes, under the same confinement as
//! browsing (`browse::Rules`: inside the root, no escapes, never the
//! agent's own folder).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use drive_files::index::IndexEntry;
use drive_files::space::{self, Location};
use drive_proto::Root;
use drive_spine::kinds::Kinds;
use drive_transfer::{Provider, Settings};

use crate::agent::Agent;
use crate::browse::Rules;
use crate::linked::Linked;

/// How this device's endpoint reaches others: the relays in `DRIVE_RELAY`
/// (or the config's `relay`; neither: ours, then n0's), and
/// `DRIVE_IROH_LOCAL=1` for direct addresses only.
pub fn settings(relay: Option<String>) -> Settings {
    Settings {
        relay: std::env::var("DRIVE_RELAY")
            .ok()
            .filter(|r| !r.trim().is_empty())
            .or(relay),
        local_only: std::env::var("DRIVE_IROH_LOCAL").is_ok_and(|v| v == "1"),
    }
}

/// The iroh endpoint id of the device whose folder is `dir`: the key its
/// agent serves files with (`transfer/iroh.key`, made here on first use),
/// known without starting an endpoint.
pub fn endpoint_id(dir: &Path) -> Result<drive_transfer::EndpointId, String> {
    drive_transfer::secret_key(&dir.join("transfer").join("iroh.key")).map(|key| key.public())
}

impl Agent {
    /// Start serving files over iroh (and `extra` protocols beside them:
    /// the kache lookups) and say so in the registry.
    pub async fn start_transfer(&self, extra: Vec<drive_transfer::Extra>) -> Result<(), String> {
        let relay = self.cfg.lock().expect("cfg").relay.clone();
        self.start_transfer_with(settings(relay), extra).await
    }

    /// [`Agent::start_transfer`] with these endpoint settings.
    pub async fn start_transfer_with(
        &self,
        settings: Settings,
        extra: Vec<drive_transfer::Extra>,
    ) -> Result<(), String> {
        // The space's devices (by statement, drive#183) and, as before,
        // its registered devices and nodes by id.
        let issuer = self.issuer().await;
        let verifier = issuer.as_deref().map(|i| {
            drive_node::auth::device::Verifier::new(i, Some(self.dir.join(crate::vouch::KEYS_FILE)))
        });
        let name = self.cfg.lock().expect("cfg").space.clone();
        let door = crate::vouch::Door::new(&self.dir, self.space.clone(), &name, verifier);
        let gate: Arc<dyn drive_transfer::Door> = match &self.home {
            Some(home) => Arc::new(crate::stay_home::Gate {
                home: home.clone(),
                door: door.clone(),
            }),
            None => Arc::new(crate::vouch::Gate { door: door.clone() }),
        };
        let p = Provider::start_door(&self.dir.join("transfer"), &settings, gate, extra).await?;
        // A stop can cancel the wait for connectivity. Keep the provider
        // reachable so the mount can still close its router and store.
        let _ = self.door.set(door);
        self.provider
            .set(p)
            .map_err(|_| "file provider already started")?;
        let p = self.provider.get().expect("provider just set");
        p.online(std::time::Duration::from_secs(5)).await;
        tracing::info!(transfer.endpoint = %p.id().fmt_short(), transfer.statements = issuer.is_some(), "serving files over iroh");
        self.publish_endpoint();
        Ok(())
    }

    /// The issuer this device's session is from: its config's, the
    /// server's `--issuer`, else the node's (asked once, kept for this run).
    pub async fn issuer(&self) -> Option<String> {
        let (known, node) = {
            let c = self.cfg.lock().expect("cfg");
            (
                c.issuer
                    .clone()
                    .or_else(|| c.server.settings.issuer.clone()),
                c.node_http(),
            )
        };
        if let Some(i) = known.filter(|i| !i.is_empty()) {
            return Some(i.trim_end_matches('/').to_string());
        }
        let asked = async {
            let orgs: serde_json::Value = self
                .http()
                .get(format!("{node}/orgs"))
                .send()
                .await
                .ok()?
                .json()
                .await
                .ok()?;
            orgs["auth"]["issuer"]
                .as_str()
                .map(|i| i.trim_end_matches('/').to_string())
        };
        let found = tokio::time::timeout(std::time::Duration::from_secs(5), asked)
            .await
            .ok()
            .flatten()?;
        self.cfg.lock().expect("cfg").issuer = Some(found.clone());
        Some(found)
    }

    /// Say in the registry what this device speaks: the build's
    /// capabilities, `device-statement` only while it holds a statement
    /// (its peers then let it in only with one), `peer-sync` while it
    /// shares its documents. Written only when it changed.
    pub fn publish_capabilities(&self) {
        use std::sync::atomic::Ordering;
        let statement = self.holds_statement.load(Ordering::Relaxed);
        let mut caps: Vec<&str> = self
            .capabilities()
            .into_iter()
            .filter(|c| statement || *c != drive_proto::cap::DEVICE_STATEMENT)
            .collect();
        if self.peer_sync.load(Ordering::Relaxed) {
            caps.push(drive_proto::cap::PEER_SYNC);
        }
        let me = self.device_id();
        if space::set_capabilities(&self.space, &me, &caps).unwrap_or(false) {
            self.commit_space();
        }
    }

    /// Say in the registry when this device's sign-in ends, or ended: once
    /// the node refuses it, the space's other computers still say why it
    /// is away. Written only when it changed.
    pub fn publish_session(&self, session: Option<space::Session>) {
        let me = self.device_id();
        if space::set_session(&self.space, &me, session).unwrap_or(false) {
            self.commit_space();
        }
    }

    /// Since when (ms) `device` is signed out, if it is. Not known, so not
    /// said, while this device is not connected itself.
    pub fn signed_out_since(&self, device: &str) -> Option<i64> {
        if !self.drive.is_online() {
            return None;
        }
        let live = crate::daemon::online_devices(self).contains(device);
        match space::sign_in(&self.space, device, live, drive_files::now_ms())? {
            space::SignIn::Ended(at) => Some(at),
            space::SignIn::Ending(_) => None,
        }
    }

    /// Put this device's endpoint (and its address now) in the registry;
    /// written only when it changed.
    pub fn publish_endpoint(&self) {
        let Some(p) = self.provider.get() else {
            return;
        };
        let me = self.device_id();
        let id = p.id().to_string();
        let addr = drive_transfer::addr_to_string(&p.addr());
        let known = space::endpoints(&self.space).get(&me).cloned();
        if known.as_ref() != Some(&(id.clone(), addr.clone())) {
            let _ = space::set_endpoint(&self.space, &me, &id, &addr);
            self.commit_space();
        }
    }

    fn provider(&self) -> Result<&Provider, String> {
        self.provider
            .get()
            .ok_or_else(|| "this device does not serve files over iroh yet".to_string())
    }

    /// Serve a confined, resolved file.
    /// `fresh`: hash it again even if its size and time did not change.
    async fn provide_file(
        &self,
        file: &Path,
        fresh: bool,
    ) -> Result<drive_proto::Provided, String> {
        let p = self.provider()?;
        let got = if fresh {
            tracing::info!(transfer.file = %file.display(), "a file hashed again (the node's fetch of it failed verification)");
            p.provide_fresh(file).await?
        } else {
            p.provide(file).await?
        };
        Ok(drive_proto::Provided {
            hash: got.hash,
            size: got.size,
            mtime: got.mtime,
            endpoint: drive_transfer::addr_to_string(&p.addr()),
        })
    }

    /// A file of a browsed volume (`Browse::Provide`).
    pub async fn provide_browsed(
        &self,
        rules: &Rules,
        root: &str,
        path: &str,
        fresh: bool,
    ) -> Result<drive_proto::Provided, String> {
        let file = rules.resolve(root, path)?;
        self.provide_file(&file, fresh).await
    }

    /// A file of one of this device's locations (`Browse::ProvideLocation`):
    /// confined to the location's folder as a browsed file is to its root.
    pub async fn provide_location(
        &self,
        location: &str,
        path: &str,
        fresh: bool,
    ) -> Result<drive_proto::Provided, String> {
        let file = self.location_file(location, path)?;
        self.provide_file(&file, fresh).await
    }

    /// Where a file of one of this device's locations is, confined to the
    /// location's folder.
    pub(crate) fn location_file(&self, location: &str, path: &str) -> Result<PathBuf, String> {
        let loc = self
            .my_locations()
            .into_iter()
            .find(|l| l.id == location)
            .ok_or("not one of this device's locations")?;
        if !loc.storage.is_empty() {
            return Err("in a storage, not on a disk here".into());
        }
        location_rules(&loc.path, &self.dir).resolve(&loc.path, path)
    }
}

/// The smallest media file hashed ahead: below it, hashing on first ask
/// takes a moment anyway.
const AHEAD_MIN: u64 = 8 << 20;

/// The most one [`Agent::hash_ahead`] pass reads.
const AHEAD_BYTES: u64 = 16 << 30;

/// What one [`Agent::hash_ahead`] pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ahead {
    /// Files hashed now.
    pub files: usize,
    pub bytes: u64,
    /// Files that could not be (changed while read, unreadable).
    pub failed: usize,
    /// Stopped at [`AHEAD_BYTES`]: there may be more to hash.
    pub more: bool,
}

/// Audio or video big enough that hashing it on the first ask is felt.
fn is_big_media(e: &IndexEntry) -> bool {
    use drive_sidecars::Generator;
    e.size >= AHEAD_MIN
        && matches!(
            drive_sidecars::generator_for(e.name()),
            Some(Generator::Audio | Generator::Video)
        )
}

impl Agent {
    /// Hash ahead, so the node's first ask for it doesn't wait on the
    /// disk: what share links show, whatever its kind and size, then this
    /// device's audio and video of at least [`AHEAD_MIN`], at most
    /// `max_files` of those not hashed before in a pass. Files in its
    /// locations on its own disks; read only, confined as an asked-for
    /// file is.
    #[tracing::instrument(name = "drive.transfer.hash_ahead", skip_all, fields(ahead.files = tracing::field::Empty, ahead.bytes = tracing::field::Empty, ahead.failed = tracing::field::Empty))]
    pub async fn hash_ahead(&self, max_files: usize) -> Ahead {
        let mut ahead = Ahead::default();
        let mut on_disk = self.my_locations();
        on_disk.retain(|l| l.storage.is_empty());
        let kinds = Kinds::load(&self.spine);
        let linked = Linked::with_links(drive_files::now_ms(), &self.space, &self.outgoing, &kinds);
        for loc in on_disk.iter().filter(|l| linked.shows_some_of(&l.id)) {
            let shown = |e: &IndexEntry| linked.shows(&kinds, &loc.id, &e.path);
            self.hash_those(loc, shown, usize::MAX, &mut ahead).await;
        }
        let mut left = max_files;
        for loc in &on_disk {
            left -= self.hash_those(loc, is_big_media, left, &mut ahead).await;
        }
        let span = tracing::Span::current();
        span.record("ahead.files", ahead.files);
        span.record("ahead.bytes", ahead.bytes);
        span.record("ahead.failed", ahead.failed);
        ahead
    }

    /// Hash the files of a location that `wanted` picks and that are not
    /// hashed yet: at most `max_files` of them, and none once the pass has
    /// read [`AHEAD_BYTES`]. Returns how many it tried.
    async fn hash_those(
        &self,
        loc: &Location,
        wanted: impl Fn(&IndexEntry) -> bool + Send + Sync,
        max_files: usize,
        ahead: &mut Ahead,
    ) -> usize {
        let Ok(p) = self.provider() else {
            return 0;
        };
        let mut tried = 0;
        let rules = location_rules(&loc.path, &self.dir);
        let mut pages = self.index_pages(&loc.id, "");
        while let Some(page) = pages.next().await {
            for e in page.iter().filter(|e| !e.dir) {
                if !wanted(e) {
                    continue;
                }
                if tried >= max_files {
                    return tried;
                }
                if ahead.bytes >= AHEAD_BYTES {
                    ahead.more = true;
                    return tried;
                }
                let Ok(file) = rules.resolve(&loc.path, &e.path) else {
                    continue;
                };
                if p.hashed(&file).await {
                    continue;
                }
                tried += 1;
                match p.provide(&file).await {
                    Ok(got) => {
                        ahead.files += 1;
                        ahead.bytes += got.size;
                    }
                    Err(why) => {
                        tracing::debug!(error = %why, "a file was not hashed ahead");
                        ahead.failed += 1;
                    }
                }
            }
        }
        tried
    }

    /// Let go of served files that are gone or changed (their outboards
    /// go with the store's next sweep) and compact the served list.
    pub async fn prune_served(&self) -> drive_transfer::Pruned {
        match self.provider() {
            Ok(p) => p.prune().await,
            Err(_) => Default::default(),
        }
    }
}

/// A location's folder as the one root requests may reach.
pub fn location_rules(folder: &str, agent_dir: &Path) -> Rules {
    let mut rules = Rules::new(
        &[Root {
            mount: folder.to_string(),
            name: String::new(),
            fs: String::new(),
            total: 0,
            free: 0,
            removable: false,
            home: false,
        }],
        agent_dir,
    );
    // A mirror is a location kept in the agent's own folder
    // (`<agent>/mirror/<id>`, as `places::confined` allows): its files are
    // shown. Requests stay inside that folder (the root's confinement), so
    // the rest of the agent's folder (credentials, keys, indexes) is still
    // out of reach.
    if is_mirror(Path::new(folder), agent_dir) {
        let agent = std::fs::canonicalize(agent_dir).unwrap_or_else(|_| agent_dir.to_path_buf());
        rules.deny.retain(|d| *d != agent);
    }
    rules
}

/// Whether `folder` is one of the agent's mirrors: a folder inside
/// `<agent>/mirror/`, never that folder or the agent's itself.
fn is_mirror(folder: &Path, agent_dir: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mirrors = real(agent_dir).join("mirror");
    let folder = real(folder);
    folder.starts_with(&mirrors)
        && folder != mirrors
        && !folder.starts_with(mirrors.join(crate::placement::PARTS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_files_stay_inside_their_folder() {
        let t = tempfile::tempdir().unwrap();
        let loc = t.path().join("Samples");
        std::fs::create_dir_all(loc.join("Kits")).unwrap();
        std::fs::write(loc.join("Kits/kick.wav"), b"k").unwrap();
        std::fs::write(t.path().join("secret.txt"), b"s").unwrap();
        let agent = loc.join(".drive-agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(agent.join("config.json"), b"{}").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(t.path().join("secret.txt"), loc.join("out.txt")).unwrap();
        let folder = loc.to_string_lossy().into_owned();
        let r = location_rules(&folder, &agent);
        assert!(r.resolve(&folder, "Kits/kick.wav").is_ok());
        assert!(r.resolve(&folder, "../secret.txt").is_err());
        // An absolute path is read inside the folder, never from `/`.
        assert!(r.resolve(&folder, "/etc/passwd").is_err());
        #[cfg(unix)]
        assert!(r.resolve(&folder, "out.txt").is_err());
        assert_eq!(
            r.resolve(&folder, ".drive-agent/config.json").unwrap_err(),
            "not shown"
        );
        // Another folder is not this location.
        assert!(r.resolve("/", "etc/passwd").is_err());
    }

    /// A mirror (`<agent>/mirror/<id>`) is a location in the agent's own
    /// folder: its files are fetched, the rest of the agent's folder still
    /// never is. Starcommand's mirrors were refused "not shown".
    #[test]
    fn a_mirror_s_files_are_shown_and_the_agent_s_folder_still_is_not() {
        let t = tempfile::tempdir().unwrap();
        let agent = t.path().join("drive");
        let mirror = agent.join("mirror").join("d59e14b16ba0ceb3");
        std::fs::create_dir_all(mirror.join("Setlists")).unwrap();
        std::fs::write(mirror.join("Setlists/Crescendum.setlist"), b"s").unwrap();
        std::fs::write(agent.join("config.json"), b"{}").unwrap();
        std::fs::create_dir_all(agent.join("mirror/other")).unwrap();
        std::fs::write(agent.join("mirror/other/x.wav"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(agent.join("config.json"), mirror.join("creds")).unwrap();
        let folder = mirror.to_string_lossy().into_owned();
        let r = location_rules(&folder, &agent);
        assert!(r.resolve(&folder, "Setlists/Crescendum.setlist").is_ok());
        assert!(r.resolve(&folder, "../../config.json").is_err());
        assert!(r.resolve(&folder, "../other/x.wav").is_err());
        #[cfg(unix)]
        assert!(
            r.resolve(&folder, "creds").is_err(),
            "a link out of the mirror"
        );

        // Not mirrors: the agent's folder, its mirror folder, a folder elsewhere.
        assert!(is_mirror(&mirror, &agent));
        assert!(!is_mirror(&agent, &agent));
        assert!(!is_mirror(&agent.join("mirror"), &agent));
        assert!(!is_mirror(t.path(), &agent));
        let whole = t.path().to_string_lossy().into_owned();
        assert_eq!(
            location_rules(&whole, &agent)
                .resolve(&whole, "drive/config.json")
                .unwrap_err(),
            "not shown",
            "a location holding the agent's folder still hides it"
        );
    }
}
