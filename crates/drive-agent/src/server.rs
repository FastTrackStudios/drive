//! The server in Drive's own process (drive#215): `drive serve` and
//! `drive mount` run the node (drive-node's library) beside the agent,
//! listening where it always did, so other machines, the web app and the
//! desktop app reach it unchanged. The agent talks to it over loopback, as
//! it talked to a separate drive-node.
//!
//! Settings: the config's `server` section, then the command line's
//! `--server` / `--no-server` and `--server-<flag>` (every drive-node flag,
//! `--server-listen`, `--server-data`, `--server-org`, `--server-app`, …).
//! On unless turned off, when this device's node is on this machine
//! (a loopback `ws://` address); a device pointed at another machine's
//! server starts none unless asked (`--server`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use drive_node::server::{DEFAULT_LISTEN, Settings};
use serde::{Deserialize, Serialize};

use std::sync::Arc;

use crate::agent::{Agent, Config};

/// The config's `server` section.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// None: on when the device's node is a loopback address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable: Option<bool>,
    #[serde(flatten)]
    pub settings: Settings,
}

impl ServerConfig {
    pub fn is_default(&self) -> bool {
        *self == ServerConfig::default()
    }
}

/// What the command line asked of the server.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    pub enable: Option<bool>,
    pub settings: Settings,
}

/// `--server`, `--no-server` and `--server-<drive-node flag>` from a
/// command's arguments; the others are left to the command.
pub fn parse(args: &[String]) -> Result<Asked, String> {
    let mut asked = Asked::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--server" => asked.enable = Some(true),
            "--no-server" => asked.enable = Some(false),
            _ => {
                let Some(name) = a.strip_prefix("--server-") else {
                    continue;
                };
                if !asked.settings.flag(name, || it.next().cloned())? {
                    return Err(format!(
                        "unknown flag {a} (the server's: --server-listen, --server-data, --server-org, --server-issuer, --server-relay, --server-app, --server-space-org, --server-backup-to, --server-no-backfill, --server-signed-reads, --server-no-iroh, --server-iroh-local)"
                    ));
                }
            }
        }
    }
    Ok(asked)
}

/// The server to start: where it listens and keeps its data, and how it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub listen: SocketAddr,
    pub data: PathBuf,
    pub settings: Settings,
}

/// A `ws://` node address on this machine: where its server listens.
pub fn loopback(node: &str) -> Option<SocketAddr> {
    let rest = node.strip_prefix("ws://")?;
    let host_port = rest.split('/').next()?;
    let (host, port) = host_port.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    let ip: IpAddr = match host.trim_start_matches('[').trim_end_matches(']') {
        "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        h => h.parse().ok()?,
    };
    ip.is_loopback().then_some(SocketAddr::new(ip, port))
}

/// The server this process runs, if any: `node` is the device's node
/// address (None: no device set up here, `drive serve` as a server alone),
/// `dir` the agent's folder (the data's default home, `dir/server`).
pub fn plan(
    dir: &Path,
    node: Option<&str>,
    config: &ServerConfig,
    asked: &Asked,
    agent_relay: Option<String>,
) -> Option<Plan> {
    let near = node.and_then(loopback);
    let on = asked.enable.or(config.enable).unwrap_or(near.is_some());
    if !on {
        return None;
    }
    let mut settings = config.settings.clone().overlaid(asked.settings.clone());
    // The same machine reaches others through the same relay.
    if settings.relay.is_empty() {
        settings.relay = agent_relay
            .map(|r| drive_net::relay_list(&r))
            .unwrap_or_default();
    }
    let listen = settings
        .listen
        .or(near)
        .unwrap_or_else(|| DEFAULT_LISTEN.parse().expect("a socket address"));
    let data = settings.data.clone().unwrap_or_else(|| dir.join("server"));
    Some(Plan {
        listen,
        data,
        settings,
    })
}

/// The server's document rooms, once its store has opened.
pub type RoomsCell = Arc<std::sync::OnceLock<Arc<drive_sync::Rooms>>>;

/// The server running in this process.
pub struct Running {
    pub listen: SocketAddr,
    /// Its rooms, for the agent to share with its peers (crate::mesh).
    rooms: RoomsCell,
    /// What brings the node a file's bytes it does not hold: the agent,
    /// once it is attached.
    blobs_from: drive_node::rooms::BlobSourceCell,
    /// Its `/search`, answered from this Drive's catalog once the agent
    /// is attached (None: the server's own rows answer, the hub's).
    search: Option<Arc<crate::search::ServerSearch>>,
    stop: tokio::sync::oneshot::Sender<()>,
    /// None once [`Running::failed`] saw it end.
    task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

/// How long [`Running::stop`] waits for the server to save and end.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// Start `plan`'s server: bound now, its store opened in the background
/// (an agent that connects meanwhile waits in the backlog). An address
/// already taken is another server there (a drive-node started on its
/// own, the layout before drive#215): this process then runs none and the
/// agent uses that one.
#[cfg(test)]
pub async fn start(plan: Plan) -> Result<Option<Running>, String> {
    start_with(plan, None).await
}

/// [`start`], its `/search` answered by `search` when given (drive#215).
pub async fn start_with(
    plan: Plan,
    search: Option<Arc<crate::search::ServerSearch>>,
) -> Result<Option<Running>, String> {
    let mut opts = plan.settings.options()?;
    opts.search = search
        .clone()
        .map(|s| s as Arc<dyn drive_node::catalog::SearchSource>);
    let rooms = RoomsCell::default();
    let blobs_from = drive_node::rooms::BlobSourceCell::default();
    opts.blobs_from = Some(blobs_from.clone());
    let cell = rooms.clone();
    opts.on_rooms = Some(Arc::new(move |r| {
        let _ = cell.set(r);
    }));
    let listener = match drive_node::server::bind(plan.listen).await {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            tracing::warn!(
                server.listen = %plan.listen,
                "another server already listens there; this Drive runs none and uses that one (--no-server says so)"
            );
            return Ok(None);
        }
        Err(e) => return Err(format!("the server at {}: {e}", plan.listen)),
    };
    let listen = listener.local_addr().map_err(|e| e.to_string())?;
    tracing::info!(server.listen = %listen, server.data = %plan.data.display(), "the server runs in this process");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let apps = plan.settings.app_dirs();
    let data = plan.data;
    let task = tokio::spawn(async move {
        drive_node::server::run(listener, &data, apps, opts, async {
            let _ = stopped.await;
        })
        .await
    });
    Ok(Some(Running {
        listen,
        rooms,
        blobs_from,
        search,
        stop,
        task: Some(task),
    }))
}

impl Running {
    /// The agent beside it: its `/search` answers from the agent's catalog
    /// from now on (when it does not answer from its own rows).
    pub fn attach(&self, a: &Arc<Agent>) {
        if let Some(s) = &self.search {
            s.attach(a.clone());
        }
        let _ = a.server_rooms.set(self.rooms.clone());
        let _ = self.blobs_from.set(Arc::new(KeepersOf(a.clone())));
    }

    /// Stop it (after the mount and the agent): requests in flight finish
    /// or are let go, every document is saved.
    pub async fn stop(self) {
        let _ = self.stop.send(());
        let Some(task) = self.task else { return };
        match tokio::time::timeout(STOP_WAIT, task).await {
            Ok(Ok(Ok(()))) => tracing::info!(server.listen = %self.listen, "the server stopped"),
            Ok(Ok(Err(e))) => tracing::warn!(error = %e, "the server ended with an error"),
            Ok(Err(e)) => tracing::warn!(error = %e, "the server's task failed"),
            Err(_) => tracing::warn!(
                server.wait_s = STOP_WAIT.as_secs(),
                "the server did not stop in time; the process ends anyway"
            ),
        }
    }

    /// Ends when the server ended by itself (it failed: its store did not
    /// open, its socket broke), saying why; never while it runs.
    pub async fn failed(&mut self) -> String {
        let Some(task) = self.task.as_mut() else {
            return std::future::pending().await;
        };
        let why = match task.await {
            Ok(Ok(())) => "the server stopped by itself".to_string(),
            Ok(Err(e)) => format!("the server stopped: {e}"),
            Err(e) => format!("the server failed: {e}"),
        };
        self.task = None;
        why
    }
}

/// [`Running::failed`] of a server this process may not run.
pub async fn failed(server: &mut Option<Running>) -> String {
    match server {
        Some(s) => s.failed().await,
        None => std::future::pending().await,
    }
}

/// [`Running::attach`] of a server this process may not run.
pub fn attach(server: &Option<Running>, a: &Arc<Agent>) {
    if let Some(s) = server {
        s.attach(a);
    }
}

/// Stop the server, if this process runs one.
pub async fn stop(server: Option<Running>) {
    if let Some(s) = server {
        s.stop().await;
    }
}

/// The server `drive serve` / `drive mount` runs beside the agent, started
/// before it (so the agent connects to it), and the agent's config (an
/// error: no device is set up in `dir`).
pub async fn start_for(
    dir: &Path,
    args: &[String],
) -> Result<(Option<Running>, Result<Config, String>), String> {
    let asked = parse(args)?;
    let cfg = Config::load(dir);
    let env_relay = std::env::var("DRIVE_RELAY").ok().filter(|r| !r.is_empty());
    let planned = match &cfg {
        Ok(c) => plan(
            dir,
            Some(&c.node),
            &c.server,
            &asked,
            env_relay.or(c.relay.clone()),
        ),
        Err(_) => plan(dir, None, &ServerConfig::default(), &asked, env_relay),
    };
    // A server that is not the device's node holds none of the space's
    // indexes: its `/search` answers from this Drive's catalog (drive#215).
    let search = match &cfg {
        Ok(c) if loopback(&c.node).is_none() => {
            Some(Arc::new(crate::search::ServerSearch::default()))
        }
        _ => None,
    };
    let running = match planned {
        Some(p) => start_with(p, search).await?,
        None => None,
    };
    let cfg = cfg.and_then(|mut c| {
        if let Some(catalog) = crate::search::asked_catalog(args)? {
            c.search.catalog = catalog;
        }
        Ok(c)
    });
    Ok((running, cfg))
}

#[cfg(test)]
mod tests;

/// The agent as the node's way to a blob it does not hold: from the devices
/// the registry says keep it.
struct KeepersOf(Arc<Agent>);

impl drive_node::rooms::BlobSource for KeepersOf {
    fn get<'a>(
        &'a self,
        hash: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<std::path::PathBuf, String>> {
        Box::pin(self.0.fetch_once(hash))
    }
}
