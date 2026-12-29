//! Search answered by this Drive (drive#215, phase 4).
//!
//! Every Drive downloads every location's index into its own database
//! (`indexes.db`, [`crate::places`]' `sync_indexes`), so it answers a
//! search over every computer's files itself, offline, with the same
//! statements a server's catalog runs ([`drive_files::search`]) and hits
//! of the same shape as `/search`'s. A small device (a phone, a laptop
//! short of disk) can keep no catalog (`search.catalog = "peer"`): it then
//! downloads no other device's index and asks a peer that keeps one. For
//! now that peer is the server in its config (`node`); finding peers is
//! the registry's work (drive#215, phase 3).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use drive_files::search::{Ask, DocNames, Extra, Found, Hit, SOURCE_LOCAL};
use loro::LoroDoc;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::{Agent, Config};
use crate::index_db::IndexDb;

/// Whether this Drive keeps every location's index to search.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Catalog {
    /// Every index downloaded; searches answered here, offline too.
    #[default]
    Full,
    /// Only this device's own indexes; searches asked of a peer.
    Peer,
}

/// The config's `search` section.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchConfig {
    pub catalog: Catalog,
}

impl SearchConfig {
    pub fn is_default(&self) -> bool {
        *self == SearchConfig::default()
    }

    /// Whether this Drive keeps the full catalog.
    pub fn full(&self) -> bool {
        self.catalog == Catalog::Full
    }
}

/// `--search-catalog full|peer` on `drive serve` / `drive mount`: the
/// config's `search.catalog` for this run (how services.drive sets it).
pub fn asked_catalog(args: &[String]) -> Result<Option<Catalog>, String> {
    let Some(i) = args.iter().position(|a| a == "--search-catalog") else {
        return Ok(None);
    };
    match args.get(i + 1).map(String::as_str) {
        Some("full") => Ok(Some(Catalog::Full)),
        Some("peer") => Ok(Some(Catalog::Peer)),
        other => Err(format!(
            "--search-catalog takes full or peer, not {}",
            other.unwrap_or("nothing")
        )),
    }
}

/// What was found here, with what names it: the rows, how many locations
/// hold each content, when each location's index was built.
struct Rows {
    found: Vec<Found>,
    counts: HashMap<(String, i64), usize>,
    built: HashMap<String, i64>,
}

/// `ask` over `db`; `None` when it holds no index at all (no catalog here
/// yet: the first download has not happened).
async fn rows(db: &IndexDb, ask: &Ask) -> Result<Option<Rows>, String> {
    let built = db.built().await.map_err(|e| e.to_string())?;
    if built.is_empty() {
        return Ok(None);
    }
    let found = match ask.plan() {
        Some(plan) => db.search(&plan).await.map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let counts = db
        .copy_counts(&Hit::content_keys(&found))
        .await
        .map_err(|e| e.to_string())?;
    Ok(Some(Rows {
        found,
        counts,
        built,
    }))
}

/// The answer `/search` gives, from rows found here and the space
/// document (`online`: the devices known to be on).
fn describe(rows: Rows, space: &LoroDoc, online: &HashSet<String>) -> Value {
    let names = DocNames::of(space);
    let results: Vec<Hit> = rows
        .found
        .into_iter()
        .map(|f| {
            let device = names
                .locations
                .get(&f.location)
                .map(|l| l.device.as_str())
                .unwrap_or_default();
            let available = if f.dir {
                None
            } else {
                drive_files::projects::available_one(space, &f.location, &f.path)
                    .filter(|a| a.size == f.size && a.mtime == f.mtime)
                    .map(|a| a.hash)
            };
            let extra = Extra {
                copies: Hit::copies_of(&f, &rows.counts),
                available,
                online: online.contains(device),
                index_built: rows.built.get(&f.location).copied().unwrap_or(0),
            };
            Hit::new(f, &names, extra)
        })
        .collect();
    serde_json::json!({ "results": results, "source": SOURCE_LOCAL })
}

/// `ask` answered from this Drive's own catalog; `None`: it has none (it
/// keeps no catalog, or nothing has been downloaded yet). Beside the
/// running agent the agent answers it, from its database.
pub async fn here(a: &Agent, ask: &Ask) -> Result<Option<Value>, String> {
    if let Some(answer) = a.index_db.search(ask).await {
        let v = answer.map_err(|e| e.to_string())?;
        return Ok((!v.is_null()).then_some(v));
    }
    answer_here(a, ask).await
}

/// [`here`] from this process's own database (the running agent's).
pub async fn answer_here(a: &Agent, ask: &Ask) -> Result<Option<Value>, String> {
    let db = a.index_db.db().await.map_err(|e| e.to_string())?;
    let Some(rows) = rows(db, ask).await? else {
        return Ok(None);
    };
    Ok(Some(describe(
        rows,
        &a.space,
        &crate::daemon::online_devices(a),
    )))
}

/// `ask` asked of the peer that keeps the catalog: for now the server in
/// the config (finding peers is drive#215's phase 3).
pub async fn peer(http: &reqwest::Client, cfg: &Config, ask: &Ask) -> Result<Value, String> {
    let r = http
        .post(format!("{}/search", cfg.node_http()))
        .query(&[("space", cfg.space.as_str())])
        .json(&serde_json::json!({
            "q": ask.q,
            "exts": ask.exts,
            "sampled": ask.sampled,
            "limit": ask.limit.unwrap_or(drive_files::search::DEFAULT_HITS),
        }))
        .send()
        .await
        .map_err(|e| format!("the peer: {e}"))?;
    if !r.status().is_success() {
        return Err(format!("the peer answered {}", r.status()));
    }
    r.json().await.map_err(|e| e.to_string())
}

/// A search over every computer's files, `/search`'s answer: from this
/// Drive's catalog when it keeps one (offline too), else from a peer. A
/// Drive that keeps the catalog but has nothing downloaded yet asks the
/// peer, and answers its own (empty) catalog if no peer answers.
pub async fn answer(a: &Agent, ask: &Ask) -> Result<Value, String> {
    let cfg = a.cfg.lock().expect("cfg").clone();
    if !cfg.search.full() {
        return peer(&a.http(), &cfg, ask).await;
    }
    match here(a, ask).await? {
        Some(v) => Ok(v),
        None => match peer(&a.http(), &cfg, ask).await {
            Ok(v) => Ok(v),
            Err(e) => {
                tracing::debug!(error = %e, "no catalog here yet and no peer answered");
                Ok(serde_json::json!({ "results": [], "source": SOURCE_LOCAL }))
            }
        },
    }
}

/// [`answer`] for a `drive` command, which starts no agent: asked of the
/// running agent, or read from the database and the space document this
/// device last saved (Drive down: offline, changing nothing), or from the
/// peer.
pub async fn answer_in(dir: &Path, cfg: &Config, ask: &Ask) -> Result<Value, String> {
    let http = crate::agent::http_client(cfg.token.as_deref());
    if !cfg.search.full() {
        return peer(&http, cfg, ask).await;
    }
    let indexes = crate::indexes::Indexes::new(dir);
    let local = match indexes.search(ask).await {
        Some(answer) => {
            let v = answer.map_err(|e| e.to_string())?;
            (!v.is_null()).then_some(v)
        }
        None => match IndexDb::open_existing(&dir.join("indexes.db"))
            .await
            .map_err(|e| e.to_string())?
        {
            Some(db) => match rows(&db, ask).await? {
                Some(rows) => {
                    let copies = crate::locate::load(dir, &cfg.space)?;
                    let me = HashSet::from([cfg.device_id.clone()]);
                    Some(describe(rows, &copies.space, &me))
                }
                None => None,
            },
            None => None,
        },
    };
    match local {
        Some(v) => Ok(v),
        None => peer(&http, cfg, ask).await,
    }
}

/// Where a search was answered and how fresh its oldest index was, for
/// a command's last line.
pub fn footer(v: &Value) -> String {
    let oldest = v["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|h| h["index_built"].as_i64())
        .filter(|b| *b > 0)
        .min();
    let from = match v["source"].as_str() {
        Some(SOURCE_LOCAL) => "this computer's catalog",
        _ => "the server's catalog",
    };
    match oldest {
        Some(ms) => {
            let mins = (drive_files::now_ms() - ms).max(0) / 60_000;
            format!("# from {from}; the oldest index searched was built {mins} min ago")
        }
        None => format!("# from {from}"),
    }
}

/// The server in this process answering `/search` from this Drive's
/// catalog (drive#215): set when its server is not the device's node (a
/// hub's own rows are the catalog already). Until the agent has started
/// it says so.
#[derive(Default)]
pub struct ServerSearch {
    agent: OnceLock<Arc<Agent>>,
}

impl ServerSearch {
    pub fn attach(&self, a: Arc<Agent>) {
        let _ = self.agent.set(a);
    }
}

impl drive_node::catalog::SearchSource for ServerSearch {
    fn search<'a>(
        &'a self,
        space: &'a str,
        ask: Ask,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
    {
        Box::pin(async move {
            let a = self.agent.get().ok_or("Drive is starting")?;
            let own = a.cfg.lock().expect("cfg").space.clone();
            if space != own {
                return Err(format!("this Drive searches {own}, not {space}"));
            }
            answer(a, &ask).await
        })
    }
}

#[cfg(test)]
mod tests;
