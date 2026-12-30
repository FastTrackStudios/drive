//! `drive share` and `drive shares`: links out from the command line
//! (docs/links.md). A link is made, listed and taken back by the node
//! (`/links/{space}`); this finds what a PATH names, says which rules the
//! link has, and prints what the node answers.
//!
//! ```text
//! drive share PATH [--title T] [--for NAME] [--note TEXT] [--expires 7d|2w|12h|2027-01-31|never]
//!                  [--password [WORDS]] [--limit N] [--view-only] [--comments] [--approve]
//! drive share rm TOKEN
//! drive shares [--show-tokens] [--all]
//! ```
//!
//! The link itself is all `drive share` writes to stdout, so it can be
//! piped. A PATH offers what it names and nothing more: a file or folder
//! here in an indexed location, a path in the mount, `drive:PATH`,
//! `LOCATION:PATH`, or a whole project by `project:NAME`.
//!
//! A node without these routes still lists and takes back the project
//! links in the org's registry ([`projects::Share`]).

use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

use drive_files::links::Scope;
use drive_files::projects;
use drive_spine::recur;
use loro::LoroDoc;
use serde_json::{Value, json};

use crate::agent::{Agent, Config, http_client};
use crate::{joining, out};

mod find;
mod node;
mod time;

use self::find::{Place, find};
pub(crate) use self::node::{Links, Refused};
pub(crate) use self::time::Until;
use self::time::{DAY_S, Zone, local_zone, stamp};

const USAGE: &str = "usage: drive share PATH [--title T] [--for NAME] [--note TEXT] \
[--expires 7d|2w|12h|2027-01-31|never] [--password [WORDS]] [--limit N] [--view-only] \
[--comments] [--approve] | drive share rm TOKEN | drive shares [--show-tokens] [--all]";

/// What is said beside a link nobody elsewhere can open.
pub(crate) const ONLY_HERE: &str = "This link only works on this computer";

/// A line beside the output: stdout holds only what was asked for.
fn tell(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

// ── the command line ────────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
enum Command<'a> {
    List { tokens: bool, all: bool },
    Remove(&'a str),
    Make(Wanted),
}

/// A link as it was asked for.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Wanted {
    /// What it offers, as [`find`] reads it.
    pub path: String,
    /// Empty: the name of what it offers.
    pub title: String,
    /// Who it is for.
    pub to: String,
    pub note: String,
    pub until: Until,
    /// `Some("")`: one that has still to be asked for.
    pub password: Option<String>,
    /// Finished downloads; 0: any number.
    pub limit: i64,
    pub download: bool,
    pub comments: bool,
    pub approve: bool,
}

impl Default for Wanted {
    fn default() -> Self {
        Wanted {
            path: String::new(),
            title: String::new(),
            to: String::new(),
            note: String::new(),
            until: Until::After(30 * 86_400_000),
            password: None,
            limit: 0,
            download: true,
            comments: false,
            approve: false,
        }
    }
}

fn parse(args: &[String]) -> Result<Command<'_>, String> {
    match args {
        [cmd, flags @ ..] if cmd == "shares" => listing(flags),
        [cmd, rm, rest @ ..] if cmd == "share" && rm == "rm" => match rest {
            [token] if !token_of(token).is_empty() => Ok(Command::Remove(token_of(token))),
            _ => Err(USAGE.into()),
        },
        [cmd, rest @ ..] if cmd == "share" && !rest.is_empty() => wanted(rest).map(Command::Make),
        _ => Err(USAGE.into()),
    }
}

fn listing(flags: &[String]) -> Result<Command<'static>, String> {
    let (mut tokens, mut all) = (false, false);
    for flag in flags {
        match flag.as_str() {
            "--show-tokens" => tokens = true,
            "--all" => all = true,
            _ => return Err(USAGE.into()),
        }
    }
    Ok(Command::List { tokens, all })
}

fn wanted(args: &[String]) -> Result<Wanted, String> {
    let mut w = Wanted::default();
    let mut rest = args.iter().peekable();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--title" => w.title = value(&mut rest, arg)?,
            "--for" => w.to = value(&mut rest, arg)?,
            "--note" => w.note = value(&mut rest, arg)?,
            "--expires" => w.until = Until::parse(&value(&mut rest, arg)?)?,
            "--limit" => {
                w.limit = value(&mut rest, arg)?
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("--limit takes a number of downloads, from 1")?;
            }
            "--password" => {
                let words = rest.next_if(|v| !v.starts_with("--"));
                w.password = Some(words.cloned().unwrap_or_default());
            }
            "--view-only" => w.download = false,
            "--comments" => w.comments = true,
            "--approve" => {
                w.comments = true;
                w.approve = true;
            }
            "--no-comments" => w.comments = false,
            "--no-approve" => w.approve = false,
            flag if flag.starts_with("--") => return Err(format!("no option {flag}; {USAGE}")),
            path if w.path.is_empty() => w.path = path.to_string(),
            extra => return Err(format!("one PATH at a time, not {extra} too; {USAGE}")),
        }
    }
    if w.path.is_empty() {
        return Err(USAGE.into());
    }
    Ok(w)
}

/// What follows an option that takes a value.
fn value<'a>(rest: &mut impl Iterator<Item = &'a String>, flag: &str) -> Result<String, String> {
    rest.next()
        .filter(|v| !v.starts_with("--"))
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

/// A link's token, given alone or inside its address.
fn token_of(s: &str) -> &str {
    match s.split_once("/s/") {
        Some((_, rest)) => rest.trim_end_matches('/').rsplit('/').next().unwrap_or(""),
        None => s,
    }
}

/// A password from stdin: its first line.
fn read_password() -> Result<String, String> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        tell("Password for the link:");
    }
    let mut line = String::new();
    stdin
        .lock()
        .read_line(&mut line)
        .map_err(|e| format!("the password: {e}"))?;
    let words = line.trim_end_matches(['\r', '\n']);
    if words.is_empty() {
        return Err("no password was given".into());
    }
    Ok(words.to_string())
}

// ── what the node is asked ──────────────────────────────────────────────

/// Who a link is from: the signed-in person, never as an address.
fn sender(signed_in_as: Option<&str>) -> &str {
    let who = signed_in_as.unwrap_or_default();
    who.split(['<', '@']).next().unwrap_or_default().trim()
}

/// What `POST /links/{space}` takes for this link.
fn body(place: &Place, w: &Wanted, expires: i64, by: &str) -> Value {
    let title = if w.title.is_empty() {
        &place.name
    } else {
        &w.title
    };
    let mut v = json!({
        "scope": place.scope.as_str(),
        "title": title,
        "to": w.to,
        "note": w.note,
        "kinds": [],
        "download": w.download,
        "comments": w.comments,
        // Asking for changes is done in a note.
        "approve": w.approve && w.comments,
        "expires": expires,
        "password": w.password.as_deref().unwrap_or_default(),
        "limit": w.limit,
        "by": by,
    });
    if place.scope == Scope::Project {
        v["project"] = json!(place.project);
    } else {
        v["location"] = json!(place.at.location);
        v["path"] = json!(place.at.path);
    }
    v
}

/// A link that was asked for, as the node takes it: its PATH found, its
/// end reckoned. Nothing is made yet ([`Links::make`]).
pub(crate) async fn prepare(a: &Agent, w: &Wanted) -> Result<Value, String> {
    let expires = w.until.at(drive_files::now_ms(), local_zone)?;
    let place = find(a, &w.path).await?;
    let who = a.cfg.lock().expect("cfg").signed_in_as.clone();
    Ok(body(&place, w, expires, sender(who.as_deref())))
}

// ── what is printed ─────────────────────────────────────────────────────

/// A link as `drive shares` prints it, read from the node's list.
#[derive(Debug, Default, PartialEq)]
struct Row {
    title: String,
    to: String,
    state: String,
    token: String,
    url: String,
    expires: i64,
    limit: i64,
    download: bool,
    keep: bool,
    opens: i64,
    last_open: i64,
    downloads: i64,
}

impl Row {
    fn read(v: &Value) -> Row {
        let text = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        let number = |v: &Value| v.as_i64().unwrap_or(0);
        let came = &v["activity"];
        Row {
            title: text("title"),
            to: text("to"),
            state: text("state"),
            token: text("token"),
            url: text("url"),
            expires: number(&v["expires"]),
            limit: number(&v["limit"]),
            download: v["download"].as_bool().unwrap_or(false),
            keep: v["keep"] == true,
            opens: number(&came["opens"]),
            last_open: number(&came["last_open"]),
            downloads: number(&came["downloads"]),
        }
    }

    fn ended(&self) -> bool {
        self.state != "works"
    }
}

/// Text for one line of a terminal.
fn plain(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn opened(r: &Row, now: i64, zone: Zone) -> String {
    match r.opens {
        ..=0 => "not opened yet".into(),
        1 => format!("opened once, {}", stamp(r.last_open, now, zone)),
        n => format!("opened {n} times, last {}", stamp(r.last_open, now, zone)),
    }
}

fn downloaded(r: &Row) -> String {
    match (r.download, r.downloads, r.limit) {
        (false, ..) => "view only".into(),
        (_, n, limit @ 1..) => format!("downloaded {n} of {limit} times"),
        (_, ..=0, _) => "not downloaded".into(),
        (_, 1, _) => "downloaded once".into(),
        (_, n, _) => format!("downloaded {n} times"),
    }
}

/// One link: what, for whom, where it stands, what came of it, its end.
/// Its token and address only when asked for: whoever has them has it.
fn line(r: &Row, tokens: bool, now: i64, zone: Zone) -> String {
    let mut parts = vec![plain(&r.title)];
    if !r.to.is_empty() {
        parts.push(format!("for {}", plain(&r.to)));
    }
    parts.push(plain(&r.state));
    if r.keep && !r.ended() {
        parts.push("kept on the server".into());
    }
    parts.push(opened(r, now, zone));
    parts.push(downloaded(r));
    parts.push(match r.expires {
        0 => "never expires".into(),
        at => format!("until {}", stamp(at, now, zone)),
    });
    if tokens {
        parts.push(plain(&r.token));
        parts.push(plain(&r.url));
    }
    parts.retain(|p| !p.is_empty());
    parts.join(" · ")
}

// ── the registry's links ────────────────────────────────────────────────

/// The project links in the org's registry, for a node with no list.
fn registry_lines(doc: &LoroDoc, tokens: bool, all: bool) -> Vec<String> {
    let now = drive_files::now_ms();
    let mut lines = Vec::new();
    for project in projects::projects(doc) {
        for link in projects::shares(doc, &project.id) {
            let expired = link.expired(now);
            if expired && !all {
                continue;
            }
            let mut line = format!(
                "{} · {} · by {} · created {} UTC",
                plain(&project.name),
                link.level.as_str(),
                plain(&link.by),
                recur::iso(link.created.div_euclid(DAY_S * 1000))
            );
            if expired {
                line.push_str(" · expired");
            } else if link.keep {
                line.push_str(" · kept on the server");
            }
            if tokens {
                line.push_str(" · ");
                line.push_str(&plain(&link.token));
            }
            lines.push(line);
        }
    }
    lines
}

fn registry_remove(doc: &LoroDoc, token: &str) -> Result<(), String> {
    projects::share(doc, token).ok_or("no link with that token in this space")?;
    projects::remove_share(doc, token).map_err(|e| e.to_string())
}

/// This device with the space's registry here.
async fn with_registry(dir: &Path, within: Duration) -> Result<Agent, String> {
    let a = crate::start(dir).await?;
    a.registry(within).await.map_err(|e| e.to_string())?;
    Ok(a)
}

// ── the commands ────────────────────────────────────────────────────────

pub async fn run(dir: &Path, args: &[String]) -> Result<(), String> {
    match parse(args)? {
        Command::List { tokens, all } => list(dir, tokens, all).await,
        Command::Remove(token) => remove(dir, token).await,
        Command::Make(w) => make(dir, w).await,
    }
}

/// The node's links as this device's config asks for them: no document is
/// opened for a list or a take-back.
fn links(dir: &Path) -> Result<Links, String> {
    let cfg = Config::load(dir)?;
    Ok(Links::with(&cfg, http_client(cfg.token.as_deref())))
}

async fn list(dir: &Path, tokens: bool, all: bool) -> Result<(), String> {
    let now = drive_files::now_ms();
    let lines: Vec<String> = match links(dir)?.all().await {
        Ok(rows) => rows
            .iter()
            .map(Row::read)
            .filter(|r| all || !r.ended())
            .map(|r| line(&r, tokens, now, local_zone))
            .collect(),
        Err(Refused::TooOld) => {
            let a = with_registry(dir, joining::WAIT).await?;
            registry_lines(&a.space, tokens, all)
        }
        Err(e) => return Err(e.to_string()),
    };
    if lines.is_empty() {
        out("No links are out.");
    }
    for line in lines {
        out(line);
    }
    Ok(())
}

async fn remove(dir: &Path, token: &str) -> Result<(), String> {
    match links(dir)?.take_back(token).await {
        Ok(()) => {}
        Err(Refused::TooOld) => {
            let a = with_registry(dir, joining::WAIT).await?;
            registry_remove(&a.space, token)?;
            a.commit_space();
            joining::node_holds(&a, joining::READBACK)
                .await
                .map_err(|e| format!("not confirmed: {e}"))?;
        }
        Err(e) => return Err(e.to_string()),
    }
    out("Link taken back.");
    Ok(())
}

async fn make(dir: &Path, mut w: Wanted) -> Result<(), String> {
    if w.password.as_deref() == Some("") {
        w.password = Some(read_password()?);
    }
    let a = with_registry(dir, joining::READBACK).await?;
    let body = prepare(&a, &w).await?;
    let made = Links::of(&a).make(&body).await.map_err(|e| e.to_string())?;
    out(&made.url);
    if !made.elsewhere {
        tell(ONLY_HERE);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
