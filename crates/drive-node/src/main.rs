//! `drive-node`: run a Drive node.
//!
//! ```text
//! drive-node --listen 127.0.0.1:8096 --data ./data \
//!     --app /=apps/drive/dist --app /frame=../frame-app/dist \
//!     --org codywright [--issuer https://auth.fasttrackstudio.app] [--backup-to r2.json] [--no-backfill]
//!     [--relay https://relay.fasttrackstudio.app,n0]   # iroh relays (default: ours, then n0's)
//! drive-node backup [--data ./data]           # one backup now (node stopped)
//! drive-node restore FILE [--data ./data]     # merge a backup back in
//! drive-node rename-app FROM TO --org ORG     # an app's documents and spine entries follow a new name
//! ```

use std::net::SocketAddr;
use std::path::PathBuf;

use drive_node::server::{DEFAULT_LISTEN, Settings};

struct Args {
    listen: SocketAddr,
    data: PathBuf,
    opts: drive_node::Options,
    /// (path prefix, directory with the built web app)
    apps: Vec<(String, PathBuf)>,
}

/// The flags, read as `drive serve` reads its `--server-…` ones
/// ([`Settings::flag`]).
fn args() -> Result<Args, String> {
    let mut s = Settings::default();
    let mut it = std::env::args()
        .skip(1)
        .filter(|a| a != "backup" && a != "restore" && a != "rename-app")
        .skip_while(|a| !a.starts_with("--"));
    while let Some(flag) = it.next() {
        let name = flag.strip_prefix("--").unwrap_or(&flag).to_string();
        if !s.flag(&name, || it.next())? {
            return Err(format!("unknown flag {flag}"));
        }
    }
    Ok(Args {
        listen: s.listen_or(DEFAULT_LISTEN.parse().expect("a socket address")),
        data: s.data.clone().unwrap_or_else(|| PathBuf::from("data")),
        opts: s.options()?,
        apps: s.app_dirs(),
    })
}

/// Ctrl-C or SIGTERM (systemd, launchd stopping the node).
async fn stopped() {
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut t) => {
                t.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term => {}
    }
}

#[tokio::main]
async fn main() {
    let _telemetry = drive_node::telemetry::init("drive-node", "drive_node=info,tower_http=warn");
    let args = match args() {
        Ok(a) => a,
        Err(e) => {
            tracing::error!(error = %e, "bad arguments");
            std::process::exit(2);
        }
    };
    // `drive-node backup [--data D]`, `drive-node restore FILE [--data D]`:
    // one-off, with the node stopped.
    let words: Vec<String> = std::env::args()
        .skip(1)
        .take_while(|a| !a.starts_with("--"))
        .collect();
    match words.first().map(String::as_str) {
        Some("backup") => {
            let store = drive_node::store::Store::open(&args.data.join("drive.db"))
                .await
                .expect("the document store opens");
            match drive_node::backup::write(
                &store,
                &args.data.join("backups"),
                14,
                args.opts.backup_to.as_ref(),
            )
            .await
            {
                Ok(p) => tracing::info!(backup.path = %p.display(), "backup written"),
                Err(e) => {
                    tracing::error!(error = %e, "the backup failed");
                    std::process::exit(1);
                }
            }
            return;
        }
        Some("restore") => {
            let Some(file) = words.get(1) else {
                tracing::error!("restore needs a backup file");
                std::process::exit(2);
            };
            let store = drive_node::store::Store::open(&args.data.join("drive.db"))
                .await
                .expect("the document store opens");
            let bytes = std::fs::read(file).expect("the backup file reads");
            let unreadable = args.data.join("unreadable");
            match drive_node::backup::restore(&store, &bytes, &unreadable).await {
                Ok((n, unreadable)) if unreadable.is_empty() => {
                    tracing::info!(restore.docs = n, "documents merged back from the backup")
                }
                Ok((n, unreadable)) => {
                    tracing::error!(restore.docs = n, restore.unreadable = ?unreadable, "documents merged back from the backup, except those that cannot be read in it: try an older one for them");
                    std::process::exit(1);
                }
                Err(e) => {
                    tracing::error!(error = %e, "the restore failed");
                    std::process::exit(1);
                }
            }
            return;
        }
        Some("rename-app") => {
            let (Some(from), Some(to), Some(org)) =
                (words.get(1), words.get(2), args.opts.org.as_ref())
            else {
                tracing::error!("rename-app FROM TO --org ORG");
                std::process::exit(2);
            };
            let store = drive_node::store::Store::open(&args.data.join("drive.db"))
                .await
                .expect("the document store opens");
            drive_node::backup::write(&store, &args.data.join("backups"), 14, None)
                .await
                .expect("a backup before renaming");
            match drive_node::migrate::rename_app(&store, org, from, to).await {
                Ok(n) => {
                    tracing::info!(migrate.docs = n, "the app's documents follow its new name")
                }
                Err(e) => {
                    tracing::error!(error = %e, "renaming the app failed; the backup before it is in data/backups");
                    std::process::exit(1);
                }
            }
            return;
        }
        _ => {}
    }
    // Bound before the store opens: an agent that connects while the node
    // starts waits in the backlog instead of being refused.
    let listener = drive_node::server::bind(args.listen)
        .await
        .expect("the address is free");
    drive_node::server::run(listener, &args.data, args.apps, args.opts, stopped())
        .await
        .expect("the server runs");
}
