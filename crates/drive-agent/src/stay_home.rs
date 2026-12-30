//! "Stays on this computer": an agent that shows its folders and never
//! gives them away (`drive serve --stay-home`, or `DRIVE_STAY_HOME=1` for
//! every command; docs/stay-home.md).
//!
//! It is a provider of its own, with its own `--dir`, beside the ordinary
//! agent. What it does is a short list, and nothing else runs: it indexes
//! its folders, streams a file to the node that asks for it, and makes
//! small pictures and waveforms. It takes no working copies, rules, mirrors,
//! backups, kept copies or files for apps, and writes nothing in its
//! folders.
//!
//! - **Only here.** That it stays home, and which folders it shows, is in
//!   this device's own config, never in the registry: what another device
//!   writes there can hide a folder, not open one.
//! - **Only to a node that knows.** A node says `stay-home` in its
//!   `/status`. One that does not is not connected to, and is asked again
//!   after every reconnect before anything is answered: it could have gone
//!   back to an older version meanwhile.
//! - **Only to the node.** The iroh endpoint lets in the endpoint that node
//!   names, and none of the space's other devices.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use drive_files::space::{self, Location};
use drive_proto::{Browse, Browsed, Root, cap};
use drive_sidecars::Kind;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};

use crate::agent::{Agent, Config};
use crate::browse::Rules;

/// What asks for bytes to leave this computer is told.
pub const STAYS: &str = "these files stay on their computer";

/// The sidecars such a device makes: they are kept on the node, and what is
/// derived from a file must be no stand-in for it (a `thumb-1024` is).
pub const KINDS: [Kind; 2] = [Kind::Thumb256, Kind::Peaks];

/// How long the registry may take to arrive.
const REGISTRY: Duration = Duration::from_secs(20);

/// How long until a node that is away, or too old, is asked again.
pub const ASK_AGAIN: Duration = Duration::from_secs(15);

/// In this device's config.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// The folders `location add` was given here: no other is ever shown.
    #[serde(default)]
    pub roots: Vec<PathBuf>,
}

/// What a new config starts with.
pub fn asked() -> Option<Settings> {
    std::env::var("DRIVE_STAY_HOME")
        .is_ok_and(|v| v == "1")
        .then(Settings::default)
}

/// Whether this command is one of a device whose files stay home.
pub fn is_home(dir: &Path, args: &[String]) -> bool {
    asked().is_some()
        || args.iter().any(|a| a == "--stay-home")
        || Config::load(dir).is_ok_and(|c| c.stay_home.is_some())
}

/// `DRIVE_STAY_HOME_ROOTS`: absolute folders with colons between. Given,
/// they are the whole list, whatever the config says.
fn roots_from(env: Option<std::ffi::OsString>) -> Result<Option<Vec<PathBuf>>, String> {
    let Some(v) = env.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let roots: Vec<PathBuf> = std::env::split_paths(&v)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    match roots.iter().find(|p| !p.is_absolute()) {
        Some(p) => Err(format!(
            "DRIVE_STAY_HOME_ROOTS: {} is not a full path",
            p.display()
        )),
        None => Ok(Some(roots)),
    }
}

/// The node, as last asked.
#[derive(Debug, Default)]
struct Node {
    /// Counts the connections: an answer about an earlier one is worth
    /// nothing.
    connection: u64,
    /// Its iroh endpoint (empty: it has none), once it said that it knows
    /// what stays home.
    trusted: Option<String>,
}

/// The state of a device whose files stay home.
#[derive(Debug)]
pub struct Home {
    dir: PathBuf,
    /// `DRIVE_STAY_HOME_ROOTS`.
    given: Option<Vec<PathBuf>>,
    node: Mutex<Node>,
}

impl Home {
    pub fn new(dir: &Path) -> Home {
        // One that cannot be read shows nothing (`command` says why).
        let given = roots_from(std::env::var_os("DRIVE_STAY_HOME_ROOTS"));
        Home::with(dir, given.unwrap_or_else(|_| Some(Vec::new())))
    }

    fn with(dir: &Path, given: Option<Vec<PathBuf>>) -> Home {
        Home {
            dir: dir.to_path_buf(),
            given,
            node: Mutex::default(),
        }
    }

    fn node(&self) -> std::sync::MutexGuard<'_, Node> {
        self.node.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The folders that may be shown, as they are on disk now. Read from
    /// the config each time: `location add` runs beside the service.
    fn roots(&self) -> Vec<PathBuf> {
        let named = self.given.clone().unwrap_or_else(|| {
            let c = Config::load(&self.dir).ok().and_then(|c| c.stay_home);
            c.map(|s| s.roots).unwrap_or_default()
        });
        named
            .iter()
            .filter_map(|p| std::fs::canonicalize(p).ok())
            .collect()
    }

    /// Whether a folder is one of them, or in one.
    pub fn shows(&self, folder: &Path) -> bool {
        std::fs::canonicalize(folder)
            .is_ok_and(|real| self.roots().iter().any(|r| real.starts_with(r)))
    }

    /// Whether a location of the registry is one this device shows.
    pub fn serves(&self, l: &Location) -> bool {
        l.storage.is_empty() && l.mirror_of.is_empty() && self.shows(Path::new(&l.path))
    }

    /// The connection began or ended: nothing is answered until the node on
    /// it has been asked. Returns which connection it is now.
    pub fn doubt(&self) -> u64 {
        let mut n = self.node();
        n.connection += 1;
        n.trusted = None;
        n.connection
    }

    fn connection(&self) -> u64 {
        self.node().connection
    }

    /// The node on this connection knows what stays home. False: there has
    /// been another connection since.
    fn trust(&self, connection: u64, endpoint: String) -> bool {
        let mut n = self.node();
        let same = n.connection == connection;
        if same {
            n.trusted = Some(endpoint);
        }
        same
    }

    pub fn trusted(&self) -> bool {
        self.node().trusted.is_some()
    }

    /// Whether this is the endpoint of the node that is trusted now.
    fn is_node(&self, endpoint: &str) -> bool {
        self.node()
            .trusted
            .as_deref()
            .is_some_and(|n| !n.is_empty() && n == endpoint)
    }
}

/// The door of such a device's endpoint: the node's alone. (The space's
/// other devices ask theirs for whole files, to mirror or repair.)
pub struct Gate {
    pub home: Arc<Home>,
    pub door: Arc<crate::vouch::Door>,
}

impl drive_transfer::Door for Gate {
    fn admits<'a>(
        &'a self,
        endpoint: &'a iroh::Endpoint,
        conn: &'a iroh::endpoint::Connection,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            self.home.is_node(&conn.remote_id().to_string())
                && !matches!(
                    self.door.verdict(endpoint, conn).await,
                    crate::vouch::Verdict::Refused(_)
                )
        })
    }

    fn protocols(&self) -> Vec<drive_transfer::Extra> {
        vec![self.door.protocol()]
    }
}

/// Ask the node whether it knows files that stay home. Its iroh endpoint
/// (empty: none).
///
/// # Errors
/// It does not, or did not answer.
pub async fn ask_node(cfg: &Config) -> Result<String, String> {
    let said = crate::node_status::ask(cfg).await;
    let v = said.map_err(|e| format!("the node at {}: {e}", cfg.node))?;
    let knows = v["capabilities"]
        .as_array()
        .is_some_and(|c| c.iter().any(|c| c == cap::STAY_HOME));
    if !knows {
        return Err(format!(
            "the node at {} does not say that it leaves such files where they are: it needs a newer Drive, or this device a sign-in (`drive sign-in`)",
            cfg.node
        ));
    }
    Ok(v["iroh_endpoint"].as_str().unwrap_or_default().to_string())
}

/// Wait until the node is there and knows files that stay home.
async fn wait_for_node(cfg: &Config) {
    let mut said = String::new();
    while let Err(e) = ask_node(cfg).await {
        if e != said {
            tracing::warn!(error = %e, "not connecting: files that stay here are shown to a node that knows it alone");
            said = e;
        }
        tokio::time::sleep(ASK_AGAIN).await;
    }
}

impl Agent {
    /// What this device says it can do.
    pub fn capabilities(&self) -> Vec<&'static str> {
        let all = drive_proto::CAPABILITIES.iter().copied();
        if self.home.is_none() {
            return all.collect();
        }
        all.filter(|c| *c != cap::KEEP)
            .chain([cap::STAY_HOME_ONLY])
            .collect()
    }

    /// Whether a file's bytes may be put somewhere else.
    ///
    /// # Errors
    /// This device's files stay on it.
    pub(crate) fn may_send(&self) -> Result<(), String> {
        match self.home {
            Some(_) => Err(STAYS.into()),
            None => Ok(()),
        }
    }

    /// Ask the node, and trust it on this connection if it knows.
    pub(crate) async fn check_node(&self) -> Result<(), String> {
        let Some(home) = &self.home else {
            return Ok(());
        };
        let cfg = self.cfg.lock().expect("cfg").clone();
        let connection = home.connection();
        match ask_node(&cfg).await {
            Ok(endpoint) if home.trust(connection, endpoint.clone()) => Ok(()),
            Ok(_) => Err("the connection changed meanwhile".into()),
            Err(e) => {
                home.doubt();
                Err(e)
            }
        }
    }

    /// Before a location's index goes to the node: the node still knows,
    /// and the registry says that it stays home.
    pub(crate) async fn may_publish(&self, location: &str) -> Result<(), String> {
        if self.home.is_none() {
            return Ok(());
        }
        self.check_node().await?;
        self.mark_home();
        if !space::stays_home(&self.space, location) {
            return Err("the location could not be marked as staying here".into());
        }
        Ok(())
    }

    /// Say of each location shown here that it stays home. Nobody takes
    /// that back: gone from the registry, it is said again.
    pub(crate) fn mark_home(&self) {
        let mut marked = false;
        for l in self.my_locations() {
            if !space::stays_home(&self.space, &l.id) {
                marked |= space::set_stay_home(&self.space, &l.id).is_ok();
            }
        }
        if marked {
            self.commit_space();
        }
    }

    /// The folders shown here, each as a root of its own: the locations,
    /// and those that could be one.
    fn home_roots(&self, home: &Home) -> Vec<Root> {
        let mut named: Vec<(String, String)> = self
            .my_locations()
            .into_iter()
            .map(|l| (l.path, l.name))
            .collect();
        for r in home.roots() {
            let mount = r.to_string_lossy().into_owned();
            if !named.iter().any(|(m, _)| *m == mount) {
                let name = r.file_name().map(|n| n.to_string_lossy().into_owned());
                named.push((mount.clone(), name.unwrap_or(mount)));
            }
        }
        let folders = named.into_iter().map(|(mount, name)| Root {
            mount,
            name,
            fs: String::new(),
            total: 0,
            free: 0,
            removable: false,
            home: false,
        });
        folders.collect()
    }

    /// Answer the node's [`Browse`] on a device whose files stay home.
    /// Named one by one: what is asked for one day is refused until it is
    /// written here.
    pub(crate) async fn answer_home_browse(
        &self,
        home: &Home,
        ask: Browse,
    ) -> Result<Browsed, String> {
        if !home.trusted() {
            return Err("not answering until the node has been checked".into());
        }
        let roots = self.home_roots(home);
        let rules = Rules::new(&roots, &self.dir).closed();
        let (root, path, fresh) = match ask {
            Browse::Roots => return Ok(Browsed::Roots(roots)),
            ask @ (Browse::List { .. } | Browse::Read { .. } | Browse::Key { .. }) => {
                return crate::browse::look(rules, ask).await;
            }
            Browse::Sidecars {
                root, path, kinds, ..
            } => {
                let file = rules.resolve(&root, &path)?;
                return self.browse_sidecars(file, &kinds).await.map(Browsed::Key);
            }
            Browse::ProvideLocation { location, path } => {
                let got = self.provide_location(&location, &path, false).await;
                return got.map(Browsed::StreamOnly);
            }
            Browse::ProvideLocationFresh { location, path } => {
                let got = self.provide_location(&location, &path, true).await;
                return got.map(Browsed::StreamOnly);
            }
            Browse::Provide { root, path } => (root, path, false),
            Browse::ProvideFresh { root, path } => (root, path, true),
            Browse::Index { root, path, name } => {
                let folder = rules.resolve(&root, &path)?;
                if !folder.is_dir() {
                    return Err("not a folder".into());
                }
                return self
                    .add_location(&name, &folder)
                    .map(|l| Browsed::Key(l.id));
            }
            Browse::Keep { .. } => return Err(STAYS.into()),
        };
        let got = self.provide_browsed(&rules, &root, &path, fresh).await;
        got.map(Browsed::StreamOnly)
    }
}

/// Why an ordinary Drive's folder cannot become one whose files stay home:
/// what it did so far would go on standing in the registry.
fn is_ordinary(cfg: &Config) -> bool {
    !cfg.storages.is_empty() || !cfg.pins.is_empty()
}

/// This device's agent, connected to a node that knows what stays home, and
/// from now on one whose files do.
///
/// # Errors
/// The node, or that this folder is an ordinary Drive's already.
async fn open(dir: &Path) -> Result<Agent, String> {
    const ORDINARY: &str = "this Drive shares its files already: give the one whose files stay here a folder of its own (`--dir`)";
    let mut cfg = Config::load(dir)?;
    let first = cfg.stay_home.is_none();
    if first {
        if is_ordinary(&cfg) {
            return Err(ORDINARY.into());
        }
        cfg.stay_home = Some(Settings::default());
    }
    ask_node(&cfg).await?;
    let a = Agent::start(dir, cfg.clone()).await;
    a.registry(REGISTRY).await.map_err(|e| e.to_string())?;
    if first {
        let shares = space::locations(&a.space)
            .iter()
            .any(|l| l.device == cfg.device_id && !space::stays_home(&a.space, &l.id));
        let copies = drive_files::working::working_copies(&a.space)
            .iter()
            .any(|w| w.device == cfg.device_id);
        if shares || copies {
            return Err(ORDINARY.into());
        }
        cfg.save(dir)?;
    }
    a.check_node().await?;
    a.mark_home();
    Ok(a)
}

/// The other locations in the registry whose folder is, holds or lies in
/// this one, if they are on this computer (which the registry does not
/// tell): what an ordinary Drive shares of it does not stay here.
fn overlapping(all: &[Location], added: &Location) -> Vec<String> {
    let folder = Path::new(&added.path);
    all.iter()
        .filter(|l| l.id != added.id && l.storage.is_empty() && !l.path.is_empty())
        .filter(|l| {
            let other = Path::new(&l.path);
            other.starts_with(folder) || folder.starts_with(other)
        })
        .map(|l| format!("{} ({})", l.name, l.path))
        .collect()
}

/// Remember a folder as one this device shows.
fn add_root(dir: &Path, folder: &Path) -> Result<(), String> {
    let mut cfg = Config::load(dir)?;
    let s = cfg.stay_home.get_or_insert_with(Settings::default);
    if !s.roots.iter().any(|r| r == folder) {
        s.roots.push(folder.to_path_buf());
        cfg.save(dir)?;
    }
    Ok(())
}

/// Whether a command that does not name it may run on such a device: those
/// that set it up, or only say or change what it shows.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    /// Its own.
    Serve,
    AddLocation,
    /// The ordinary one, once the node has been asked.
    AfterAsking,
    /// The ordinary one.
    Ordinary,
    Refused,
}

fn command_of(args: &[String]) -> Command {
    let word = |n: usize| args.get(n).map_or("", String::as_str);
    match (word(0), word(1)) {
        ("serve", _) => Command::Serve,
        ("location", "add") => Command::AddLocation,
        ("init" | "join" | "locations" | "devices", _)
        | ("location", "rm" | "remove" | "pause" | "resume" | "ignore" | "unignore" | "ignores") => {
            Command::AfterAsking
        }
        ("" | "help" | "sign-in" | "sign-out", _) => Command::Ordinary,
        ("status", second) if second.is_empty() || second.starts_with("--") => Command::Ordinary,
        _ => Command::Refused,
    }
}

/// Run `args` on a device whose files stay home. False: the ordinary
/// command does it.
///
/// # Errors
/// The command's own, or that it is not one for such a device.
pub async fn command(dir: &Path, args: &[String]) -> Result<bool, String> {
    let given = roots_from(std::env::var_os("DRIVE_STAY_HOME_ROOTS"))?;
    match command_of(args) {
        Command::Ordinary => Ok(false),
        Command::Refused => Err(format!(
            "not here: this Drive's files stay on this computer ({} is for the ordinary one)",
            args[0]
        )),
        Command::AfterAsking => {
            let known = Config::load(dir).ok();
            let cfg = match (
                crate::flag(args, "--node"),
                crate::flag(args, "--space"),
                known,
            ) {
                (Some(node), Some(space), known) => {
                    // The session it signed in with belongs to its node.
                    let token = known.filter(|c| c.node == node).and_then(|c| c.token);
                    asking(node, space, token)
                }
                (_, _, Some(c)) => c,
                _ => return Err("--node ws://host:port/sync --space NAME".into()),
            };
            ask_node(&cfg).await?;
            Ok(false)
        }
        Command::AddLocation => {
            let usage = "location add NAME PATH";
            let name = args.get(2).ok_or(usage)?;
            let folder = args.get(3).ok_or(usage)?;
            if args.iter().any(|x| x == "--storage") {
                return Err("only a folder of this computer can stay on it".into());
            }
            let folder = std::fs::canonicalize(folder).map_err(|e| format!("{folder}: {e}"))?;
            if !folder.is_dir() {
                return Err(format!("{}: not a folder", folder.display()));
            }
            let a = open(dir).await?;
            if given.is_none() {
                add_root(dir, &folder)?;
            }
            let l = a.add_location(name, &folder)?;
            crate::settle(&a).await?;
            crate::out(format!(
                "{} is shown from here and stays here. The running `drive serve` lists it.",
                l.name
            ));
            let others: Vec<Location> = space::locations(&a.space)
                .into_iter()
                .filter(|o| !space::stays_home(&a.space, &o.id))
                .collect();
            for other in overlapping(&others, &l) {
                crate::out(format!(
                    "Careful: {other} is shared by an ordinary Drive. If that is on this computer, the same files leave it that way: `drive location rm` it there."
                ));
            }
            Ok(true)
        }
        Command::Serve => {
            if args
                .iter()
                .any(|x| x == "--server" || x.starts_with("--server-"))
            {
                return Err("a Drive whose files stay here runs no server".into());
            }
            wait_for_node(&Config::load(dir)?).await;
            let a = Arc::new(open(dir).await?);
            crate::run_until_stopped(crate::daemon::home::serve(a)).await?;
            Ok(true)
        }
    }
}

/// As much of a config as asking a node takes.
fn asking(node: String, space: String, token: Option<String>) -> Config {
    Config {
        node,
        space,
        device_id: String::new(),
        device_name: String::new(),
        storages: Vec::new(),
        pins: Vec::new(),
        token,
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

#[cfg(test)]
#[path = "stay_home_tests.rs"]
mod tests;
