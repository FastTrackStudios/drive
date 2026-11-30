//! Search over every location's index (drive#215, phase 4): what a search
//! asks, the statements that answer it over an `entries` table, and the
//! hits it gives, the same wherever it runs.
//!
//! Two databases hold the catalog: a server's (`drive-node`'s store, every
//! space's rows, an `ext` column) and each Drive's own (`indexes.db`, the
//! locations of one space, every index downloaded). Both answer a search
//! with the statements [`Plan::statements`] writes and name the hits with
//! [`Hit::new`], so a search asked of either finds the same files.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::space;

/// What a search asks: names holding every word of `q`; with `exts`, only
/// files of those extensions (`wav`, `.aif`); with `sampled`, only files
/// with one of those contents (what a tag is on). As `/search` takes it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ask {
    pub q: String,
    pub exts: Vec<String>,
    pub sampled: Vec<String>,
    /// At most this many hits (1 to 1000; 100 when not said).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
}

/// The most hits one search gives.
pub const MAX_HITS: i64 = 1000;
/// Hits when the ask says no number.
pub const DEFAULT_HITS: i64 = 100;
/// Contents asked for in one statement (its parameters stay bounded).
const CHUNK: usize = 500;

impl Ask {
    /// From a GET's query (`q`, `exts` and `sampled` comma-separated,
    /// `limit`).
    pub fn from_query(q: &HashMap<String, String>) -> Ask {
        let get = |k: &str| q.get(k).map_or("", String::as_str);
        let list = |k: &str| -> Vec<String> {
            get(k)
                .split(',')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        };
        Ask {
            q: get("q").to_string(),
            exts: list("exts"),
            sampled: list("sampled"),
            limit: get("limit").parse().ok(),
        }
    }

    /// What is searched for, cleaned as every catalog cleans it (at most
    /// six words, 64 extensions and 20,000 contents); `None` when nothing
    /// is asked.
    pub fn plan(&self) -> Option<Plan> {
        let mut sampled: Vec<String> = self
            .sampled
            .iter()
            .filter(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit()))
            // Bounds one search's work: 40 statements at most.
            .take(20_000)
            .cloned()
            .collect();
        sampled.sort_unstable();
        sampled.dedup();
        let words: Vec<String> = self
            .q
            .split_whitespace()
            .map(|w| w.to_lowercase().replace(['%', '_'], ""))
            .take(6)
            .collect();
        let exts: Vec<String> = self
            .exts
            .iter()
            .map(|e| {
                e.trim()
                    .trim_start_matches('.')
                    .to_lowercase()
                    .replace(['%', '_'], "")
            })
            // An extension is what follows a name's last dot: one with a
            // dot in it is never a file's.
            .filter(|e| !e.is_empty() && !e.contains('.'))
            .take(64)
            .collect();
        if self.q.split_whitespace().next().is_none() && exts.is_empty() && sampled.is_empty() {
            return None;
        }
        Some(Plan {
            words,
            exts,
            sampled,
            limit: self.limit.unwrap_or(DEFAULT_HITS).clamp(1, MAX_HITS),
        })
    }
}

/// A search, cleaned: see [`Ask::plan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub words: Vec<String>,
    pub exts: Vec<String>,
    pub sampled: Vec<String>,
    pub limit: i64,
}

/// Where a catalog's rows are and how it knows a file's extension.
#[derive(Clone, Copy, Debug)]
pub enum Table<'a> {
    /// A server's: every space's rows (`space` column), the extension kept
    /// (`ext` column).
    Server { space: &'a str },
    /// A Drive's own `indexes.db`: one space's rows, the extension read
    /// from the lowercase name (`lname`).
    Local,
}

/// A parameter of a [`Statement`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Param {
    Text(String),
    Int(i64),
}

/// One statement of a search. Its rows are `location, path, dir, size,
/// mtime, sampled`, read with [`Found::from_row`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    pub sql: String,
    pub params: Vec<Param>,
}

/// The columns every statement selects, in order.
pub const COLUMNS: &str = "location, path, dir, size, mtime, sampled";

impl Plan {
    /// Only kinds asked for: one index range per extension, files only.
    fn kinds_only(&self) -> bool {
        self.words.is_empty() && self.sampled.is_empty()
    }

    /// The statements that answer it over `table`'s `entries`; their rows
    /// together go to [`Plan::finish`].
    pub fn statements(&self, table: Table<'_>) -> Vec<Statement> {
        if self.kinds_only() {
            return self
                .exts
                .iter()
                .map(|e| {
                    let mut s = Statement::scoped(table);
                    s.sql.push_str(" AND dir = 0");
                    s.ext_in(table, std::slice::from_ref(e));
                    s
                })
                .collect();
        }
        // A tag can be on thousands of contents: asked in bounded chunks.
        let chunks: Vec<&[String]> = if self.sampled.is_empty() {
            vec![&[]]
        } else {
            self.sampled.chunks(CHUNK).collect()
        };
        chunks
            .into_iter()
            .map(|chunk| {
                let mut s = Statement::scoped(table);
                for w in &self.words {
                    s.params.push(Param::Text(format!("%{w}%")));
                    s.sql
                        .push_str(&format!(" AND lname LIKE ?{}", s.params.len()));
                }
                if !self.exts.is_empty() {
                    s.sql.push_str(" AND dir = 0");
                    s.ext_in(table, &self.exts);
                }
                if !chunk.is_empty() {
                    s.sql.push_str(" AND dir = 0 AND sampled IN (");
                    s.list(chunk);
                    s.sql.push(')');
                }
                s.params.push(Param::Int(self.limit));
                s.sql.push_str(&format!(
                    " ORDER BY dir DESC, mtime DESC LIMIT ?{}",
                    s.params.len()
                ));
                s
            })
            .collect()
    }

    /// Every statement's rows as one answer: folders first then newest
    /// first (kinds alone: newest first), at most `limit`.
    pub fn finish(&self, mut found: Vec<Found>) -> Vec<Found> {
        if self.kinds_only() {
            found.sort_by_key(|f| std::cmp::Reverse(f.mtime));
        } else {
            // Stable: one statement's own order is kept between ties.
            found.sort_by(|a, b| b.dir.cmp(&a.dir).then(b.mtime.cmp(&a.mtime)));
        }
        found.truncate(self.limit as usize);
        found
    }
}

impl Statement {
    fn scoped(table: Table<'_>) -> Statement {
        match table {
            Table::Server { space } => Statement {
                sql: format!("SELECT {COLUMNS} FROM entries WHERE space = ?1"),
                params: vec![Param::Text(space.to_string())],
            },
            Table::Local => Statement {
                sql: format!("SELECT {COLUMNS} FROM entries WHERE 1 = 1"),
                params: Vec::new(),
            },
        }
    }

    fn list(&mut self, values: &[String]) {
        for (i, v) in values.iter().enumerate() {
            self.params.push(Param::Text(v.clone()));
            self.sql.push_str(&format!(
                "{}?{}",
                if i > 0 { ", " } else { "" },
                self.params.len()
            ));
        }
    }

    fn ext_in(&mut self, table: Table<'_>, exts: &[String]) {
        match table {
            Table::Server { .. } => {
                self.sql.push_str(" AND ext IN (");
                self.list(exts);
                self.sql.push(')');
            }
            // `%.wav` holds what follows the last dot exactly when that
            // is `wav`: extensions have no dot, and `%` and `_` are gone.
            Table::Local => {
                self.sql.push_str(" AND (");
                for (i, e) in exts.iter().enumerate() {
                    self.params.push(Param::Text(format!("%.{e}")));
                    self.sql.push_str(&format!(
                        "{}lname LIKE ?{}",
                        if i > 0 { " OR " } else { "" },
                        self.params.len()
                    ));
                }
                self.sql.push(')');
            }
        }
    }
}

/// A file or folder found in some location's index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    pub location: String,
    pub path: String,
    pub name: String,
    pub dir: bool,
    pub size: i64,
    pub mtime: i64,
    pub sampled: String,
}

impl Found {
    /// A row of [`COLUMNS`]; its name is its path's last part.
    pub fn from_row(
        location: String,
        path: String,
        dir: bool,
        size: i64,
        mtime: i64,
        sampled: String,
    ) -> Found {
        let name = path.rsplit('/').next().unwrap_or(&path).to_string();
        Found {
            location,
            path,
            name,
            dir,
            size,
            mtime,
            sampled,
        }
    }
}

/// What the space document says of its locations: hits are named from it.
#[derive(Clone, Debug, Default)]
pub struct DocNames {
    pub locations: HashMap<String, space::Location>,
    pub devices: HashMap<String, String>,
    pub storages: HashMap<String, String>,
    /// The folders adopted into the Drive tree (docs/adopt.md).
    pub adoptions: Vec<crate::adopt::Adoption>,
}

impl DocNames {
    pub fn of(d: &loro::LoroDoc) -> DocNames {
        DocNames {
            locations: space::locations(d)
                .into_iter()
                .map(|l| (l.id.clone(), l))
                .collect(),
            devices: space::devices(d)
                .into_iter()
                .map(|x| (x.id, x.name))
                .collect(),
            storages: space::storages(d)
                .into_iter()
                .map(|x| (x.id, x.name))
                .collect(),
            adoptions: crate::adopt::adoptions(d),
        }
    }
}

/// A hit, with where it is, whether that device is on, and how fresh the
/// index it was found in is.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hit {
    #[serde(flatten)]
    pub found: Found,
    pub location_name: String,
    pub device: String,
    pub device_name: String,
    pub storage: String,
    pub online: bool,
    /// Locations holding the same content (itself included).
    pub copies: usize,
    /// Its bytes on the server (their hash), when it is kept available:
    /// it can be downloaded while its computer is off.
    pub available: Option<String>,
    /// When the index it was found in was built (ms since the epoch; 0:
    /// not known): how fresh this answer is for its location.
    #[serde(default)]
    pub index_built: i64,
}

/// What a hit is told besides its row and the names.
#[derive(Clone, Debug, Default)]
pub struct Extra {
    pub copies: usize,
    pub available: Option<String>,
    pub online: bool,
    pub index_built: i64,
}

impl Hit {
    pub fn new(found: Found, names: &DocNames, extra: Extra) -> Hit {
        let loc = names.locations.get(&found.location);
        let device = loc.map(|l| l.device.clone()).unwrap_or_default();
        Hit {
            location_name: loc.map(|l| l.name.clone()).unwrap_or_default(),
            device_name: names.devices.get(&device).cloned().unwrap_or_default(),
            storage: loc
                .and_then(|l| names.storages.get(&l.storage).cloned())
                .unwrap_or_default(),
            device,
            online: extra.online,
            copies: extra.copies,
            available: extra.available,
            index_built: extra.index_built,
            found,
        }
    }

    /// The copies count of a found file: its own when it has no content
    /// hash (or is a folder), else how many rows hold that content.
    pub fn copies_of(found: &Found, counts: &HashMap<(String, i64), usize>) -> usize {
        if found.dir || found.sampled.is_empty() {
            1
        } else {
            counts
                .get(&(found.sampled.clone(), found.size))
                .copied()
                .unwrap_or(0)
        }
    }

    /// The `(content, size)` pairs whose copies [`Hit::copies_of`] counts.
    pub fn content_keys(found: &[Found]) -> Vec<(String, i64)> {
        found
            .iter()
            .filter(|f| !f.dir && !f.sampled.is_empty())
            .map(|f| (f.sampled.clone(), f.size))
            .collect()
    }
}

/// Where a search was answered (`source` in `/search`'s answer).
pub const SOURCE_SERVER: &str = "server";
/// This Drive's own index database.
pub const SOURCE_LOCAL: &str = "local";

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(q: &str, exts: &[&str], sampled: &[&str]) -> Ask {
        Ask {
            q: q.into(),
            exts: exts.iter().map(|s| s.to_string()).collect(),
            sampled: sampled.iter().map(|s| s.to_string()).collect(),
            limit: None,
        }
    }

    #[test]
    fn nothing_asked_is_no_search() {
        assert_eq!(ask("", &[], &[]).plan(), None);
        assert_eq!(ask("  ", &[""], &["not-hex"]).plan(), None);
    }

    #[test]
    fn asks_are_cleaned_the_same_everywhere() {
        let p = ask("Kick 50%_", &[".WAV", "tar.gz", ""], &["ab", "ab", "zz"])
            .plan()
            .unwrap();
        assert_eq!(p.words, vec!["kick", "50"]);
        assert_eq!(p.exts, vec!["wav"]);
        assert_eq!(p.sampled, vec!["ab"]);
        assert_eq!(p.limit, DEFAULT_HITS);
        let mut a = ask("x", &[], &[]);
        a.limit = Some(5000);
        assert_eq!(a.plan().unwrap().limit, MAX_HITS);
    }

    #[test]
    fn the_query_string_reads_as_the_body() {
        let q: HashMap<String, String> = [("q", "kick"), ("exts", "wav,aif"), ("limit", "7")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let a = Ask::from_query(&q);
        assert_eq!(a.exts, vec!["wav", "aif"]);
        assert!(a.sampled.is_empty());
        assert_eq!(a.limit, Some(7));
    }

    #[test]
    fn a_local_table_reads_the_extension_from_the_name() {
        let p = ask("kick", &["wav"], &[]).plan().unwrap();
        let s = &p.statements(Table::Local)[0];
        assert!(s.sql.contains("lname LIKE ?2"), "{}", s.sql);
        assert_eq!(s.params[1], Param::Text("%.wav".into()));
        let s = &p.statements(Table::Server { space: "home" })[0];
        assert!(s.sql.contains("ext IN (?3)"), "{}", s.sql);
    }

    #[test]
    fn many_contents_are_asked_in_chunks() {
        let hashes: Vec<String> = (0..1200).map(|i| format!("{i:x}")).collect();
        let a = Ask {
            sampled: hashes,
            ..Ask::default()
        };
        assert_eq!(a.plan().unwrap().statements(Table::Local).len(), 3);
    }
}
