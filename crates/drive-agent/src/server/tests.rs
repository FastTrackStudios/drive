//! The server in Drive's process: flags and defaults, then a server and an
//! agent in one process, a second agent reaching it over loopback, a
//! device that runs none (`--no-server`) using another one, and the stop.

use std::time::{Duration, Instant};

use drive_files::space;

use super::*;
use crate::agent::Agent;

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// A server's settings for tests: no iroh, no background sidecars, port 0.
fn quiet(data: &Path) -> Settings {
    Settings {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        data: Some(data.to_path_buf()),
        no_iroh: true,
        no_backfill: true,
        ..Default::default()
    }
}

fn config(node: String, id: &str, server: ServerConfig) -> Config {
    Config {
        node,
        space: "home".into(),
        device_id: id.into(),
        device_name: id.into(),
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
        server,
        search: Default::default(),
        stay_home: None,
    }
}

async fn agent(dir: &Path, cfg: Config) -> Agent {
    let a = Agent::start_with(dir, cfg.clone(), &cfg.device_name, dir.join("state")).await;
    tokio::time::timeout(Duration::from_secs(20), a.drive.online())
        .await
        .expect("the agent reaches its server");
    a
}

async fn wait_until(what: &str, f: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn has_device(a: &Agent, id: &str) -> bool {
    space::devices(&a.space).iter().any(|d| d.id == id)
}

async fn health(listen: SocketAddr) -> Option<String> {
    reqwest::get(format!("http://{listen}/health"))
        .await
        .ok()?
        .text()
        .await
        .ok()
}

#[test]
fn server_flags_are_picked_out_of_a_commands_arguments() {
    let a = parse(&args(&[
        "mount",
        "/m",
        "--no-devices",
        "--server-listen",
        "127.0.0.1:9001",
        "--server-app",
        "/=dist",
        "--server-org",
        "o",
        "--server-no-iroh",
    ]))
    .unwrap();
    assert_eq!(a.enable, None);
    assert_eq!(a.settings.listen, Some("127.0.0.1:9001".parse().unwrap()));
    assert_eq!(a.settings.org.as_deref(), Some("o"));
    assert_eq!(
        a.settings.app_dirs(),
        vec![(String::new(), PathBuf::from("dist"))]
    );
    assert!(a.settings.no_iroh);
    assert_eq!(
        parse(&args(&["serve", "--no-server"])).unwrap().enable,
        Some(false)
    );
    assert_eq!(
        parse(&args(&["serve", "--server"])).unwrap().enable,
        Some(true)
    );
    assert!(parse(&args(&["serve", "--server-nope"])).is_err());
    assert!(parse(&args(&["serve", "--server-listen"])).is_err());
}

#[test]
fn a_loopback_node_is_this_machines_server() {
    assert_eq!(
        loopback("ws://127.0.0.1:8096/sync"),
        Some("127.0.0.1:8096".parse().unwrap())
    );
    assert_eq!(
        loopback("ws://localhost:18097/sync"),
        Some("127.0.0.1:18097".parse().unwrap())
    );
    assert_eq!(
        loopback("ws://[::1]:9/sync"),
        Some("[::1]:9".parse().unwrap())
    );
    assert_eq!(loopback("wss://drive.fasttrackstudio.app/sync"), None);
    assert_eq!(loopback("ws://192.168.1.4:8096/sync"), None);
    assert_eq!(loopback("ws://127.0.0.1/sync"), None);
}

#[test]
fn the_server_is_on_where_the_node_is_local() {
    let dir = Path::new("/agent");
    let none = ServerConfig::default();
    let asked = Asked::default();
    // This machine's node: on, where the agent connects, data in the agent's folder.
    let p = plan(dir, Some("ws://127.0.0.1:18097/sync"), &none, &asked, None).unwrap();
    assert_eq!(p.listen, "127.0.0.1:18097".parse().unwrap());
    assert_eq!(p.data, PathBuf::from("/agent/server"));
    // Another machine's: none, unless asked; then at the default address.
    let far = Some("wss://drive.fasttrackstudio.app/sync");
    assert_eq!(plan(dir, far, &none, &asked, None), None);
    let on = Asked {
        enable: Some(true),
        ..Default::default()
    };
    let p = plan(dir, far, &none, &on, None).unwrap();
    assert_eq!(p.listen, DEFAULT_LISTEN.parse().unwrap());
    // No device here: only when asked.
    assert_eq!(plan(dir, None, &none, &asked, None), None);
    assert!(plan(dir, None, &none, &on, None).is_some());
    // --no-server wins over the config; the config over the default.
    let off = Asked {
        enable: Some(false),
        ..Default::default()
    };
    let near = Some("ws://127.0.0.1:8096/sync");
    assert_eq!(plan(dir, near, &none, &off, None), None);
    let config_off = ServerConfig {
        enable: Some(false),
        ..Default::default()
    };
    assert_eq!(plan(dir, near, &config_off, &asked, None), None);
    assert!(plan(dir, near, &config_off, &on, None).is_some());
    // Flags over the config's settings; the agent's relay when none is given.
    let config = ServerConfig {
        enable: None,
        settings: Settings {
            org: Some("a".into()),
            data: Some("/srv/data".into()),
            ..Default::default()
        },
    };
    let mut flags = Asked::default();
    flags.settings.org = Some("b".into());
    let p = plan(dir, near, &config, &flags, Some("https://relay".into())).unwrap();
    assert_eq!(p.settings.org.as_deref(), Some("b"));
    assert_eq!(p.data, PathBuf::from("/srv/data"));
    // The agent's relays (a list as one string) when the server has none.
    assert_eq!(p.settings.relay, ["https://relay"]);
    let p = plan(dir, near, &config, &flags, Some("https://relay,n0".into())).unwrap();
    assert_eq!(p.settings.relay, ["https://relay", "n0"]);
    flags.settings.relay = vec!["https://mine".into()];
    let p = plan(dir, near, &config, &flags, Some("https://relay".into())).unwrap();
    assert_eq!(p.settings.relay, ["https://mine"]);
    // Neither: empty, the node's default (ours, then n0's).
    flags.settings.relay.clear();
    let p = plan(dir, near, &config, &flags, None).unwrap();
    assert!(p.settings.relay.is_empty());
}

#[test]
fn a_config_without_a_server_section_reads_and_writes_as_before() {
    let cfg = config("ws://127.0.0.1:1/sync".into(), "d", ServerConfig::default());
    let json = serde_json::to_string(&cfg).unwrap();
    assert!(!json.contains("\"server\""), "{json}");
    let mut back: serde_json::Value = serde_json::from_str(&json).unwrap();
    back["server"] = serde_json::json!({ "enable": false, "org": "codywright" });
    let back: Config = serde_json::from_value(back).unwrap();
    assert_eq!(back.server.enable, Some(false));
    assert_eq!(back.server.settings.org.as_deref(), Some("codywright"));
}

/// `drive serve`/`mount` in one process: the config turns the server on,
/// it answers `/health`, the agent connects and syncs, a second agent
/// (another device) reaches it over loopback and sees the first; stopped
/// after the agents, it saved what they wrote.
#[tokio::test]
async fn the_server_and_the_agent_in_one_process() {
    let dir = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    // Where the agent connects is filled in once the server has its port.
    let on = ServerConfig {
        enable: Some(true),
        settings: quiet(data.path()),
    };
    config("ws://127.0.0.1:1/sync".into(), "studio", on.clone())
        .save(dir.path())
        .unwrap();
    let (server, cfg) = start_for(dir.path(), &args(&["serve"])).await.unwrap();
    let server = server.expect("the server runs in this process");
    let listen = server.listen;
    assert_ne!(listen.port(), 8096);
    assert_eq!(health(listen).await.as_deref(), Some("ok"));
    let mut cfg = cfg.unwrap();
    cfg.node = format!("ws://{listen}/sync");
    let a = agent(dir.path(), cfg).await;
    space::add_device(&a.space, &crate::agent::this_device("studio", "Studio")).unwrap();
    a.commit_space();

    let laptop = tempfile::tempdir().unwrap();
    let b = agent(
        laptop.path(),
        config(
            format!("ws://{listen}/sync"),
            "laptop",
            ServerConfig::default(),
        ),
    )
    .await;
    wait_until("the laptop sees the studio", || has_device(&b, "studio")).await;
    space::add_device(&b.space, &crate::agent::this_device("laptop", "Laptop")).unwrap();
    b.commit_space();
    wait_until("the studio sees the laptop", || has_device(&a, "laptop")).await;

    // The stop: agents first, then the server, which saves and lets go of
    // its socket although the agents' connections were still open.
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(b);
    drop(a);
    let t = Instant::now();
    server.stop().await;
    assert!(t.elapsed() < STOP_WAIT, "stopped within its wait");
    assert_eq!(health(listen).await, None, "nothing answers once stopped");

    // What the agents wrote is in the server's store: a server started
    // again on the same data has both devices.
    let again = start(Plan {
        listen: "127.0.0.1:0".parse().unwrap(),
        data: data.path().to_path_buf(),
        settings: quiet(data.path()),
    })
    .await
    .unwrap()
    .unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let c = agent(
        fresh.path(),
        config(
            format!("ws://{}/sync", again.listen),
            "fresh",
            ServerConfig::default(),
        ),
    )
    .await;
    wait_until("the saved space has both devices", || {
        has_device(&c, "studio") && has_device(&c, "laptop")
    })
    .await;
    drop(c);
    again.stop().await;
}

/// A device that runs no server (`--no-server`: today's laptops) uses
/// another machine's, and starts nothing of its own.
#[tokio::test]
async fn no_server_uses_another_machines_server() {
    let elsewhere_data = tempfile::tempdir().unwrap();
    let elsewhere = start(Plan {
        listen: "127.0.0.1:0".parse().unwrap(),
        data: elsewhere_data.path().to_path_buf(),
        settings: quiet(elsewhere_data.path()),
    })
    .await
    .unwrap()
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    // A loopback node (the default would start one) and --no-server.
    let node = format!("ws://{}/sync", elsewhere.listen);
    config(node.clone(), "laptop", ServerConfig::default())
        .save(dir.path())
        .unwrap();
    let (server, cfg) = start_for(dir.path(), &args(&["mount", "/m", "--no-server"]))
        .await
        .unwrap();
    assert!(server.is_none());
    assert!(!dir.path().join("server").exists(), "no server data here");
    let a = agent(dir.path(), cfg.unwrap()).await;
    space::add_device(&a.space, &crate::agent::this_device("laptop", "Laptop")).unwrap();
    a.commit_space();
    let other = tempfile::tempdir().unwrap();
    let b = agent(other.path(), config(node, "other", ServerConfig::default())).await;
    wait_until("the other device sees the laptop", || {
        has_device(&b, "laptop")
    })
    .await;
    drop((a, b));
    elsewhere.stop().await;
}

/// The address already taken (a drive-node of the layout before drive#215
/// still running there): this process runs none and the agent uses that one.
#[tokio::test]
async fn a_taken_address_means_the_server_already_runs() {
    let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut settings = quiet(data.path());
    settings.listen = Some(taken.local_addr().unwrap());
    let started = start(Plan {
        listen: taken.local_addr().unwrap(),
        data: data.path().to_path_buf(),
        settings,
    })
    .await
    .unwrap();
    assert!(started.is_none());
}

/// A server that ends by itself is reported, so the process ends with an
/// error (and its service restarts it) instead of running on without it.
#[tokio::test]
async fn a_server_that_fails_is_reported() {
    let data = tempfile::tempdir().unwrap();
    // Its data folder is a file: the store cannot open.
    let file = data.path().join("not-a-folder");
    std::fs::write(&file, b"x").unwrap();
    let mut s = start(Plan {
        listen: "127.0.0.1:0".parse().unwrap(),
        data: file.clone(),
        settings: quiet(&file),
    })
    .await
    .unwrap();
    let why = tokio::time::timeout(Duration::from_secs(20), failed(&mut s))
        .await
        .expect("the failure is seen");
    assert!(why.contains("failed") || why.contains("stopped"), "{why}");
    stop(s).await;
}
