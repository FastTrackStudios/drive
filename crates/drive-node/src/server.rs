//! A node run by a program: `drive-node` itself, and Drive's own process
//! (`drive serve`, `drive mount`), which runs it in-process (drive#215).
//! Both read the same settings ([`Settings`], one flag parser) and start it
//! the same way ([`bind`], then [`run`]).

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::Options;

/// Where a node listens unless told otherwise.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8096";

/// How long a stopping node waits for requests in flight (a download, an
/// upload) before it lets them go.
pub const GRACE: Duration = Duration::from_secs(5);

/// A web app the node serves: its build under a URL prefix.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    /// `""` for the root, else `/studio` (no trailing slash).
    pub prefix: String,
    pub dir: PathBuf,
}

/// A node's settings, as flags (`--listen`, `--data`, `--org`, …) or as a
/// config file's section. Unset ones take their defaults where the node
/// starts ([`Settings::listen_or`], the caller's data folder).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen: Option<SocketAddr>,
    /// The database and blobs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    /// The node's iroh relays, in order: URLs and `n0` for n0's public
    /// ones. Empty: ours, then n0's ([`drive_net::DEFAULT_RELAYS`]). A
    /// list replaces the default. `--relay` (repeatable, `URL,URL`); in a
    /// config file one string or a list.
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "drive_net::deserialize_relays"
    )]
    pub relay: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<App>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub space_org: Vec<(String, String)>,
    /// A JSON file with the storage daily backups also go to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_to: Option<PathBuf>,
    /// A JSON file with the media store (a storage, as `backup_to`): the
    /// always-available tier the node serves to web apps (docs/web.md).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<PathBuf>,
    /// A JSON file naming the sandbox session (sandbox.rs, docs/sandbox.md).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<PathBuf>,
    /// `--api-at PREFIX` (repeatable): the node's routes under PREFIX too.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub api_at: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_backfill: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub signed_reads: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_iroh: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub iroh_local: bool,
}

impl Settings {
    /// Take one flag, named without its dashes or prefix (`listen`,
    /// `app`, `no-iroh`): `value` gives the next argument when the flag has
    /// one. `Ok(false)`: not a node flag.
    pub fn flag(
        &mut self,
        name: &str,
        value: impl FnOnce() -> Option<String>,
    ) -> Result<bool, String> {
        match name {
            "no-backfill" => self.no_backfill = true,
            "signed-reads" => self.signed_reads = true,
            "no-iroh" => self.no_iroh = true,
            "iroh-local" => self.iroh_local = true,
            "listen" | "data" | "org" | "issuer" | "relay" | "space-org" | "backup-to"
            | "media" | "sandbox" | "api-at" | "app" => {
                let v = value().ok_or(format!("--{name} needs a value"))?;
                match name {
                    "listen" => {
                        self.listen = Some(v.parse().map_err(|e| format!("--{name} {v}: {e}"))?)
                    }
                    "data" => self.data = Some(v.into()),
                    "org" => self.org = Some(v),
                    "issuer" => self.issuer = Some(v),
                    "relay" => self.relay.extend(drive_net::relay_list(&v)),
                    "backup-to" => self.backup_to = Some(v.into()),
                    "media" => self.media = Some(v.into()),
                    "sandbox" => self.sandbox = Some(v.into()),
                    "api-at" => self.api_at.push(v.trim_end_matches('/').to_string()),
                    "space-org" => {
                        let (space, org) = v
                            .split_once('=')
                            .ok_or(format!("--{name} takes SPACE=ORG"))?;
                        self.space_org.push((space.to_string(), org.to_string()));
                    }
                    _ => {
                        let (prefix, dir) = v
                            .split_once('=')
                            .ok_or(format!("--{name} takes PREFIX=DIR"))?;
                        self.apps.push(App {
                            prefix: prefix.trim_end_matches('/').to_string(),
                            dir: dir.into(),
                        });
                    }
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// These settings with `over`'s on top: what it sets wins, its apps
    /// and space renames replace these when it names any.
    pub fn overlaid(mut self, over: Settings) -> Settings {
        self.listen = over.listen.or(self.listen);
        self.data = over.data.or(self.data);
        self.org = over.org.or(self.org);
        self.issuer = over.issuer.or(self.issuer);
        if !over.relay.is_empty() {
            self.relay = over.relay;
        }
        self.backup_to = over.backup_to.or(self.backup_to);
        self.media = over.media.or(self.media);
        self.sandbox = over.sandbox.or(self.sandbox);
        if !over.api_at.is_empty() {
            self.api_at = over.api_at;
        }
        if !over.apps.is_empty() {
            self.apps = over.apps;
        }
        if !over.space_org.is_empty() {
            self.space_org = over.space_org;
        }
        self.no_backfill |= over.no_backfill;
        self.signed_reads |= over.signed_reads;
        self.no_iroh |= over.no_iroh;
        self.iroh_local |= over.iroh_local;
        self
    }

    pub fn listen_or(&self, default: SocketAddr) -> SocketAddr {
        self.listen.unwrap_or(default)
    }

    /// The node's [`Options`] (the backup and media storages read from
    /// their files).
    pub fn options(&self) -> Result<Options, String> {
        let storage = |flag: &str, f: &Option<PathBuf>| -> Result<_, String> {
            match f {
                Some(f) => {
                    let json = std::fs::read_to_string(f)
                        .map_err(|e| format!("--{flag} {}: {e}", f.display()))?;
                    Ok(Some(
                        serde_json::from_str(&json)
                            .map_err(|e| format!("--{flag} {}: {e}", f.display()))?,
                    ))
                }
                None => Ok(None),
            }
        };
        let backup_to = storage("backup-to", &self.backup_to)?;
        let media = storage("media", &self.media)?;
        let sandbox = match &self.sandbox {
            Some(f) => Some(crate::sandbox::Config::read(f).map_err(|e| format!("--sandbox {e}"))?),
            None => None,
        };
        Ok(Options {
            org: self.org.clone(),
            space_org: self.space_org.clone(),
            issuer: self.issuer.clone(),
            backup_to,
            media,
            api_at: self.api_at.clone(),
            no_backfill: self.no_backfill,
            signed_reads: self.signed_reads,
            iroh: drive_transfer::Settings {
                relay: (!self.relay.is_empty()).then(|| self.relay.join(",")),
                local_only: self.iroh_local,
            },
            no_iroh: self.no_iroh,
            search: None,
            on_rooms: None,
            blobs_from: None,
            sandbox,
        })
    }

    /// The apps as [`crate::router`] takes them.
    pub fn app_dirs(&self) -> Vec<(String, PathBuf)> {
        self.apps
            .iter()
            .map(|a| (a.prefix.clone(), a.dir.clone()))
            .collect()
    }
}

/// The node's socket, bound before its store opens: a device that connects
/// while the node starts waits in the backlog instead of being refused.
pub async fn bind(listen: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(listen).await
}

/// Run a node on `listener` until `stop` ends, then stop it: no new
/// connections, requests in flight given [`GRACE`], every changed document
/// saved. drive-node's `main` and Drive's in-process server both run this.
pub async fn run(
    listener: tokio::net::TcpListener,
    data: &Path,
    apps: Vec<(String, PathBuf)>,
    opts: Options,
    stop: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listen = listener.local_addr()?;
    let started = std::time::Instant::now();
    let (app, rooms) = crate::build(data, apps, opts).await;
    tracing::info!(
        node.listen = %listen,
        node.start_ms = started.elapsed().as_millis() as u64,
        "drive-node listening"
    );
    let (stopping, stopped) = tokio::sync::oneshot::channel::<()>();
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        stop.await;
        let _ = stopping.send(());
    });
    let grace = async {
        match stopped.await {
            Ok(()) => tokio::time::sleep(GRACE).await,
            Err(_) => std::future::pending().await,
        }
    };
    let served = tokio::select! {
        r = serve => r,
        _ = grace => {
            tracing::warn!(node.grace_s = GRACE.as_secs(), "requests still open past the stop grace; let go");
            Ok(())
        }
    };
    rooms.flush_now().await;
    tracing::info!(node.listen = %listen, "drive-node stopped; its documents are saved");
    served
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Settings, String> {
        let mut s = Settings::default();
        let mut it = args.iter().map(|a| a.to_string());
        while let Some(a) = it.next() {
            let name = a.trim_start_matches("--").to_string();
            if !s.flag(&name, || it.next())? {
                return Err(format!("unknown flag {a}"));
            }
        }
        Ok(s)
    }

    /// Relays: a list, from repeated or comma-separated `--relay`, or a
    /// config file's string or list; empty is the default (ours, then
    /// n0's), and a list given later replaces one given before.
    #[test]
    fn relays_are_a_list() {
        let s = parse(&["--relay", "https://a,n0", "--relay", "https://b"]).unwrap();
        assert_eq!(s.relay, ["https://a", "n0", "https://b"]);
        assert_eq!(
            s.options().unwrap().iroh.relay.as_deref(),
            Some("https://a,n0,https://b")
        );
        let none = Settings::default().options().unwrap().iroh;
        assert_eq!(none.relay, None);
        assert_eq!(none.relays(), drive_net::DEFAULT_RELAYS);
        let list: Settings = serde_json::from_str(r#"{"relay": ["https://a", "n0"]}"#).unwrap();
        assert_eq!(list.relay, ["https://a", "n0"]);
        let one: Settings = serde_json::from_str(r#"{"relay": "https://a, n0"}"#).unwrap();
        assert_eq!(one.relay, list.relay);
        let back: Settings = serde_json::from_str(&serde_json::to_string(&list).unwrap()).unwrap();
        assert_eq!(back, list);
        let over = list
            .clone()
            .overlaid(parse(&["--relay", "https://c"]).unwrap());
        assert_eq!(over.relay, ["https://c"]);
        assert_eq!(list.clone().overlaid(Settings::default()).relay, list.relay);
    }

    #[test]
    fn flags_parse_into_settings_and_options() {
        let s = parse(&[
            "--listen",
            "127.0.0.1:9000",
            "--data",
            "d",
            "--org",
            "o",
            "--issuer",
            "https://i",
            "--relay",
            "https://r",
            "--app",
            "/studio/=dist",
            "--space-org",
            "cody=codywright",
            "--no-backfill",
            "--signed-reads",
            "--iroh-local",
            "--api-at",
            "/studio/api/",
        ])
        .unwrap();
        assert_eq!(s.listen, Some("127.0.0.1:9000".parse().unwrap()));
        assert_eq!(s.api_at, vec!["/studio/api".to_string()]);
        assert_eq!(
            s.app_dirs(),
            vec![("/studio".into(), PathBuf::from("dist"))]
        );
        let o = s.options().unwrap();
        assert_eq!(o.org.as_deref(), Some("o"));
        assert_eq!(o.iroh.relay.as_deref(), Some("https://r"));
        assert!(o.iroh.local_only && o.no_backfill && o.signed_reads && !o.no_iroh);
        assert_eq!(o.space_org, vec![("cody".into(), "codywright".into())]);
        assert_eq!(o.api_at, vec!["/studio/api".to_string()]);
        assert!(parse(&["--media"]).is_err());
        assert!(parse(&["--listen"]).is_err());
        assert!(parse(&["--app", "nodir"]).is_err());
        assert!(parse(&["--nope"]).is_err());
    }

    #[test]
    fn what_is_given_later_wins() {
        let base = parse(&["--org", "a", "--app", "/=one", "--data", "d"]).unwrap();
        let top = parse(&["--org", "b", "--no-iroh"]).unwrap();
        let s = base.clone().overlaid(top);
        assert_eq!(s.org.as_deref(), Some("b"));
        assert_eq!(s.data, Some(PathBuf::from("d")));
        assert_eq!(s.apps, base.apps);
        assert!(s.no_iroh);
        let s = base.overlaid(parse(&["--app", "/=two"]).unwrap());
        assert_eq!(s.app_dirs(), vec![(String::new(), PathBuf::from("two"))]);
        // A config section round-trips, unset fields left out.
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("listen") && !json.contains("no_iroh\":false"));
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), s);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn health_answers_during_a_synchronous_registry_read() {
        let data = tempfile::tempdir().unwrap();
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (app, rooms) = crate::build(
            data.path(),
            Vec::new(),
            Options {
                no_backfill: true,
                no_iroh: true,
                ..Default::default()
            },
        )
        .await;
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let read = tokio::spawn(async move {
            rooms
                .read("fixture/drive:space", move |_| {
                    entered.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(8)).is_ok()
                })
                .await
        });
        started.await.unwrap();
        let response = reqwest::get(format!("http://{addr}/health")).await.unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        release
            .send(())
            .expect("health answered while the read was still blocked");
        assert!(read.await.unwrap());
        server.abort();
    }

    #[tokio::test]
    async fn a_node_answers_then_stops_when_asked() {
        let data = tempfile::tempdir().unwrap();
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let opts = Options {
            no_backfill: true,
            no_iroh: true,
            ..Default::default()
        };
        let path = data.path().to_path_buf();
        let task = tokio::spawn(async move {
            run(listener, &path, Vec::new(), opts, async {
                let _ = rx.await;
            })
            .await
        });
        let health = reqwest::get(format!("http://{addr}/health"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(health, "ok");
        tx.send(()).unwrap();
        tokio::time::timeout(GRACE + Duration::from_secs(5), task)
            .await
            .expect("the node stops")
            .unwrap()
            .unwrap();
        assert!(
            reqwest::get(format!("http://{addr}/health")).await.is_err(),
            "nothing answers once it stopped"
        );
    }
}
