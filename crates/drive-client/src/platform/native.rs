//! In a native app (a desktop or phone build): a WebSocket on Tokio, its
//! timers, and a folder for who this is and the documents' copies.
//!
//! The client runs its socket and timers on a small runtime of its own, so
//! it works the same whether or not the app has one (a Blitz window runs
//! none of its own).

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::Drive;

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("drive-client")
            .enable_all()
            .build()
            .expect("drive-client's runtime starts")
    })
}

pub(crate) fn random() -> f64 {
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_err() {
        return 0.5;
    }
    (u64::from_le_bytes(b) >> 11) as f64 / (1u64 << 53) as f64
}

pub(crate) async fn sleep(ms: u32) {
    // On the client's runtime, so it works from any executor (a Blitz
    // window's, which has no Tokio timer of its own).
    let (tx, rx) = futures_channel::oneshot::channel::<()>();
    runtime().spawn(async move {
        tokio::time::sleep(Duration::from_millis(u64::from(ms))).await;
        let _ = tx.send(());
    });
    let _ = rx.await;
}

pub(crate) fn spawn(fut: impl Future<Output = ()> + Send + 'static) {
    runtime().spawn(fut);
}

pub(crate) async fn on_runtime<T: Send + 'static>(
    fut: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    let (tx, rx) = futures_channel::oneshot::channel();
    runtime().spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx.await.ok()
}

pub(crate) fn after(ms: u32, f: impl FnOnce() + Send + 'static) {
    runtime().spawn(async move {
        tokio::time::sleep(Duration::from_millis(u64::from(ms))).await;
        f();
    });
}

/// The node this computer uses: `DRIVE_NODE`, else the one this computer's
/// agent joined (its config.json's `node`), else a node on this computer
/// (a phone has no node of its own: the hosted one).
/// A desktop app on a computer without a node of its own (a Mac beside
/// its agent) thus reaches the same node as its agent.
pub(crate) fn default_url() -> String {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let agent_config = agent_dir(env("DRIVE_AGENT_DIR"), env("XDG_DATA_HOME"), env("HOME"))
        .and_then(|d| std::fs::read_to_string(d.join("config.json")).ok());
    node_url(
        std::env::var("DRIVE_NODE").ok().as_deref(),
        agent_config.as_deref(),
    )
}

/// The agent's folder, found as the agent finds it: `DRIVE_AGENT_DIR`,
/// else `drive-agent` in the user's data folder.
fn agent_dir(
    dir: Option<std::ffi::OsString>,
    xdg_data: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(d) = dir {
        return Some(PathBuf::from(d));
    }
    let base = xdg_data
        .map(PathBuf::from)
        .or_else(|| home.map(|h| PathBuf::from(h).join(".local").join("share")))?;
    Some(base.join("drive-agent"))
}

/// A node on this computer: where a desktop's app finds the one it runs.
const LOCAL_NODE: &str = "ws://127.0.0.1:8096/sync";

/// The owner's hosted node: where a phone's app goes, a phone running no
/// node and no agent of its own.
const HOSTED_NODE: &str = "wss://drive.fasttrackstudio.app/sync";

/// The node when nothing names one.
fn fallback_node(phone: bool) -> &'static str {
    if phone { HOSTED_NODE } else { LOCAL_NODE }
}

fn node_url(env: Option<&str>, agent_config: Option<&str>) -> String {
    if let Some(v) = env.map(str::trim).filter(|v| !v.is_empty()) {
        return v.to_string();
    }
    agent_config
        .and_then(|c| serde_json::from_str::<serde_json::Value>(c).ok())
        .and_then(|c| c.get("node")?.as_str().map(str::to_owned))
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| fallback_node(cfg!(target_os = "ios")).to_string())
}

static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

pub(crate) fn set_data_dir(dir: PathBuf) {
    *DIR.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir);
}

/// Where this device's copies are: set by the app, `DRIVE_CLIENT_DIR`, or
/// the user's data folder.
pub(crate) fn dir() -> Option<PathBuf> {
    if let Some(d) = DIR.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(d);
    }
    if let Some(d) = std::env::var_os("DRIVE_CLIENT_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(d));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let base = if cfg!(target_os = "macos") || cfg!(target_os = "ios") {
        home.map(|h| h.join("Library").join("Application Support"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.map(|h| h.join(".local").join("share")))
    };
    base.map(|b| b.join("drive").join("client"))
}

pub(crate) fn load_me() -> Option<String> {
    std::fs::read_to_string(dir()?.join("me.json")).ok()
}

pub(crate) fn save_me(json: &str) {
    if let Some(d) = dir() {
        let _ = std::fs::create_dir_all(&d);
        let _ = std::fs::write(d.join("me.json"), json);
    }
}

/// This device's copy of `id`: its snapshot, then the changes saved
/// after it ([`drive_native::copies`]).
pub(crate) async fn load_doc(id: &str) -> Option<Vec<Vec<u8>>> {
    let path = drive_native::copy_path(&dir()?.join("docs"), id);
    tokio::task::spawn_blocking(move || drive_native::copies::read(&path).ok())
        .await
        .ok()
        .flatten()
}

/// A copy's saves here can be what changed since the last one.
pub(crate) const APPENDS: bool = true;

/// Told whether a save was written (why not). A save a later snapshot
/// replaced before it was written is never told: the snapshot is.
pub(crate) type Kept = Box<dyn FnOnce(Result<(), String>) + Send>;

enum Save {
    Snapshot(Vec<u8>, Kept),
    Append(Vec<u8>, Kept),
}

/// One copy's saves waiting to be written, in the order asked, and its
/// writer.
struct Copy {
    queue: Mutex<std::collections::VecDeque<Save>>,
    writer: Mutex<drive_native::copies::Writer>,
    /// The writer's [`drive_native::copies::Writer::wants_snapshot`] after
    /// its last write, read without waiting for one being written.
    wants_snapshot: AtomicBool,
}

/// Each copy's writer, by its file (an app may point its copies elsewhere
/// as it runs).
fn copy_at(path: PathBuf) -> Arc<Copy> {
    static COPIES: OnceLock<Mutex<HashMap<PathBuf, Arc<Copy>>>> = OnceLock::new();
    let mut copies = COPIES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    copies
        .entry(path.clone())
        .or_insert_with(|| {
            Arc::new(Copy {
                queue: Mutex::new(Default::default()),
                writer: Mutex::new(drive_native::copies::Writer::new(path)),
                wants_snapshot: AtomicBool::new(true),
            })
        })
        .clone()
}

fn copy_path_of(id: &str) -> Option<PathBuf> {
    Some(dir()?.join("docs").join(drive_native::file_name(id)))
}

/// Whether the next save of `id` should be a whole snapshot: none written
/// by this process yet, an append failed, or its log has grown enough.
pub(crate) fn wants_snapshot(id: &str) -> bool {
    copy_path_of(id).is_none_or(|p| copy_at(p).wants_snapshot.load(Ordering::SeqCst))
}

/// Save a document's whole copy soon, in the order the saves are asked
/// for; while the process exits, now (its runtime's tasks will not run
/// again). `kept` is told whether it was written.
pub(crate) fn save_doc(id: &str, bytes: Vec<u8>, kept: Kept) {
    queue(id, Save::Snapshot(bytes, kept));
}

/// Save what changed in a document since its last save, after it.
pub(crate) fn append_doc(id: &str, bytes: Vec<u8>, kept: Kept) {
    queue(id, Save::Append(bytes, kept));
}

fn queue(id: &str, save: Save) {
    let Some(path) = copy_path_of(id) else {
        let (Save::Snapshot(_, kept) | Save::Append(_, kept)) = save;
        kept(Err("this device has no folder for its copies".into()));
        return;
    };
    let copy = copy_at(path);
    {
        let mut q = copy.queue.lock().unwrap_or_else(|e| e.into_inner());
        // A snapshot holds everything asked before it.
        if matches!(save, Save::Snapshot(..)) {
            q.clear();
        }
        q.push_back(save);
    }
    if EXITING.load(Ordering::SeqCst) {
        write_queued(&copy);
        return;
    }
    spawn(async move {
        let _ = tokio::task::spawn_blocking(move || write_queued(&copy)).await;
    });
}

/// Write every save waiting for `copy`, oldest first. Whoever holds the
/// writer writes them all, so they are written in the order asked.
fn write_queued(copy: &Copy) {
    let mut w = copy.writer.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let next = copy
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        let Some(save) = next else { break };
        let (written, kept) = match save {
            Save::Snapshot(b, kept) => (w.snapshot(&b), kept),
            Save::Append(b, kept) => (w.append(&b), kept),
        };
        copy.wants_snapshot
            .store(w.wants_snapshot(), Ordering::SeqCst);
        kept(written.map_err(|e| e.to_string()));
    }
}

/// Set once the process is exiting: saves are written at once.
static EXITING: AtomicBool = AtomicBool::new(false);

type Hook = Box<dyn Fn() + Send>;

fn exit_hooks() -> &'static Mutex<Vec<Hook>> {
    static HOOKS: OnceLock<Mutex<Vec<Hook>>> = OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(Vec::new()))
}

extern "C" fn run_exit_hooks() {
    EXITING.store(true, Ordering::SeqCst);
    let hooks = std::mem::take(&mut *exit_hooks().lock().unwrap_or_else(|e| e.into_inner()));
    // On a thread of their own: by now this thread's thread-locals may be
    // gone, and a panic here could not unwind.
    let _ = std::thread::Builder::new()
        .name("drive-client-exit".into())
        .spawn(move || {
            for h in hooks {
                h();
            }
        })
        .map(|t| t.join());
}

/// Natively nobody says when the network goes: the socket's own end does.
pub(crate) fn on_network(_: impl Fn(bool) + Send + 'static) {}

/// Nothing hides natively; a native app's last moment is its exit. `f`
/// runs then (`exit`, or returning from `main`), so edits from just
/// before quitting are kept even when the app never calls
/// `Drive::save_now` (drive#62).
pub(crate) fn on_hide(f: impl Fn() + Send + 'static) {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    exit_hooks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Box::new(f));
    REGISTERED.call_once(|| {
        // SAFETY: `run_exit_hooks` is a plain `extern "C" fn()` that lives
        // as long as the process.
        unsafe {
            libc::atexit(run_exit_hooks);
        }
    });
}

/// Nothing older to drop natively.
pub(crate) fn drop_old_copies() {}

enum Out {
    Bytes(Vec<u8>),
    Close,
}

/// A WebSocket to the node, on the client's runtime.
pub(crate) struct Socket {
    tx: mpsc::UnboundedSender<Out>,
    open: Arc<AtomicBool>,
}

impl Socket {
    /// Open it, its events going to `drive`.
    pub(crate) fn open(url: &str, drive: Drive, generation: u32) -> Option<Socket> {
        let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
        let open = Arc::new(AtomicBool::new(false));
        let flag = open.clone();
        let url = url.to_string();
        runtime().spawn(async move {
            // wss:// to a node behind TLS: rustls has two crypto backends
            // compiled in here, so name one.
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
            let ws = match tokio_tungstenite::connect_async_with_config(
                url.as_str(),
                Some(
                    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
                        .max_message_size(Some(drive_proto::MAX_MESSAGE))
                        .max_frame_size(Some(drive_proto::MAX_MESSAGE)),
                ),
                false,
            )
            .await
            {
                Ok((ws, _)) => ws,
                Err(e) => {
                    tracing::debug!(drive.url = %url, error = %e, "connect failed");
                    drive.socket_closed(generation);
                    return;
                }
            };
            let (mut sink, mut stream) = ws.split();
            flag.store(true, Ordering::SeqCst);
            drive.socket_opened(generation);
            loop {
                tokio::select! {
                    out = rx.recv() => match out {
                        Some(Out::Bytes(b)) => {
                            if sink.send(Message::binary(b)).await.is_err() {
                                break;
                            }
                        }
                        Some(Out::Close) | None => {
                            let _ = sink.close().await;
                            break;
                        }
                    },
                    msg = stream.next() => match msg {
                        Some(Ok(Message::Binary(b))) => drive.socket_message(generation, &b),
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                        Some(Ok(_)) => {}
                    },
                }
            }
            flag.store(false, Ordering::SeqCst);
            drive.socket_closed(generation);
        });
        Some(Socket { tx, open })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    pub(crate) fn send(&self, bytes: Vec<u8>) -> bool {
        self.tx.send(Out::Bytes(bytes)).is_ok()
    }

    pub(crate) fn close(&self) {
        let _ = self.tx.send(Out::Close);
    }
}

#[cfg(test)]
mod node_tests {
    use super::{agent_dir, fallback_node, node_url};
    use std::path::PathBuf;

    const LOCAL: &str = "ws://127.0.0.1:8096/sync";

    #[test]
    fn drive_node_wins_over_the_agents_node() {
        let config = r#"{"node":"wss://node.example/sync"}"#;
        assert_eq!(
            node_url(Some("ws://other/sync"), Some(config)),
            "ws://other/sync"
        );
    }

    #[test]
    fn without_drive_node_the_agents_node_is_used() {
        let config = r#"{"device_id":"d","node":"wss://node.example/sync"}"#;
        assert_eq!(node_url(None, Some(config)), "wss://node.example/sync");
        assert_eq!(
            node_url(Some("  "), Some(config)),
            "wss://node.example/sync"
        );
    }

    #[test]
    fn without_either_it_is_this_computers_node() {
        assert_eq!(node_url(None, None), LOCAL);
        assert_eq!(node_url(None, Some("not json")), LOCAL);
        assert_eq!(node_url(None, Some(r#"{"node":""}"#)), LOCAL);
    }

    #[test]
    fn a_phone_has_no_node_of_its_own_so_it_goes_to_the_hosted_one() {
        assert_eq!(fallback_node(true), "wss://drive.fasttrackstudio.app/sync");
        assert_eq!(fallback_node(false), LOCAL);
        // Still only the fallback: a named node wins on a phone too.
        let config = r#"{"node":"wss://node.example/sync"}"#;
        assert_eq!(node_url(None, Some(config)), "wss://node.example/sync");
    }

    #[test]
    fn the_agents_folder_is_found_as_the_agent_finds_it() {
        assert_eq!(
            agent_dir(Some("/d".into()), Some("/x".into()), Some("/h".into())),
            Some(PathBuf::from("/d"))
        );
        assert_eq!(
            agent_dir(None, Some("/x".into()), Some("/h".into())),
            Some(PathBuf::from("/x/drive-agent"))
        );
        assert_eq!(
            agent_dir(None, None, Some("/h".into())),
            Some(PathBuf::from("/h/.local/share/drive-agent"))
        );
        assert_eq!(agent_dir(None, None, None), None);
    }
}
