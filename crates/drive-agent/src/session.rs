//! A daemon renews the issuer's session before it ends, so a machine that
//! runs stays signed in (docs/auth.md "Sessions"). Other long-lived
//! clients follow config.json; one-shot commands just load it when they
//! start.
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::time::Instant;

use crate::agent::{Agent, Config, http_client};

/// Half of a session's life when the config does not say when it began.
const HALF_LIFE: i64 = 15 * 86400;

/// How often the session is looked at while nothing is wrong.
const LOOK_EVERY: Duration = Duration::from_secs(600);

/// How often the issuer is asked about a session the node refuses.
const FORCED_EVERY: Duration = Duration::from_secs(600);

/// How long the issuer gives the same renewed session again to a client
/// whose answer was lost. Asked later, it has ended the old one for good.
const REPEATS: Duration = Duration::from_secs(120);

/// How long one try waits for the issuer.
const TIMEOUT: Duration = Duration::from_secs(20);

// The issuer serializes UTC timestamps with either Z or +00:00.
fn seconds(value: &str) -> Option<i64> {
    let utc = value
        .strip_suffix('Z')
        .or_else(|| value.strip_suffix("+00:00"))?;
    let (date, time) = utc.split_once('T')?;
    if date.len() != 10 {
        return None;
    }
    let day = drive_spine::recur::days(date)?;
    let mut parts = time.split('.').next()?.split(':');
    let hour: u8 = parts.next()?.parse().ok()?;
    let minute: u8 = parts.next()?.parse().ok()?;
    let second: u8 = parts.next()?.parse().ok()?;
    if hour > 23 || minute > 59 || second > 59 || parts.next().is_some() {
        return None;
    }
    Some(day * 86400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))
}

/// `seconds` back to text: a time as the issuer writes it.
fn utc(at: i64) -> String {
    let (day, s) = (at.div_euclid(86400), at.rem_euclid(86400));
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        drive_spine::recur::iso(day),
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

fn day(at: i64) -> String {
    drive_spine::recur::iso(at.div_euclid(86400))
}

fn end(cfg: &Config) -> Option<i64> {
    cfg.token_expires.as_deref().and_then(seconds)
}

pub fn ended(cfg: &Config, now: i64) -> bool {
    cfg.token_expires.is_some() && (cfg.token.is_none() || end(cfg).is_some_and(|end| end <= now))
}

/// When half of the session's life is over: it is renewed from then on.
fn half(cfg: &Config) -> Option<i64> {
    let end = end(cfg)?;
    let life = cfg
        .token_since
        .as_deref()
        .and_then(seconds)
        .map(|since| end - since)
        .filter(|life| *life > 0);
    Some(end - life.map_or(HALF_LIFE, |life| life / 2))
}

/// This device's sign-in, for the registry (ms).
fn published(cfg: &Config) -> Option<drive_files::space::Session> {
    let (ends, due) = (end(cfg)?, half(cfg)?);
    Some(drive_files::space::Session {
        ends: ends * 1000,
        due: due * 1000,
    })
}

/// `drive status` on this device's sign-in; nothing when it has none.
pub fn line(cfg: &Config, now: i64) -> Option<String> {
    if ended(cfg, now) {
        // (An earlier Drive kept when it would have ended, had the issuer
        // not ended it before.)
        let on = end(cfg)
            .filter(|at| *at <= now)
            .map_or(String::new(), |at| format!(" on {}", day(at)));
        return Some(format!(
            "Session ended{on}: run `drive sign-in` on this device."
        ));
    }
    cfg.token.as_ref()?;
    let mut line = String::from("Signed in");
    if let Some(who) = &cfg.signed_in_as {
        line += &format!(" as {who}");
    }
    if let Some(at) = end(cfg) {
        line += &format!(" until {}", day(at));
    }
    // A running agent renews it within a few minutes of its half.
    if let Some(at) = half(cfg).filter(|at| now - at > 3600) {
        line += &format!(", could not renew since {}", day(at));
    }
    Some(line)
}

fn lock(dir: &Path, name: &str) -> std::io::Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(name))
}

// All config writers take this short lock. Never wait for the network with it held.
pub fn config_lock(dir: &Path) -> Result<File, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let f = lock(dir, "config.lock").map_err(|e| e.to_string())?;
    f.lock().map_err(|e| e.to_string())?;
    Ok(f)
}

#[derive(Debug, Default, PartialEq, Eq)]
enum Outcome {
    /// Nothing to do, or another process is at it.
    #[default]
    Idle,
    Renewed,
    /// Renewed, but the config could not be written: held in memory
    /// ([`Unsaved`]) until it can.
    Unsaved,
    Ended,
    /// The issuer could not be reached, or gave no useful answer.
    Retry,
    /// The issuer may have renewed it, and its answer was lost: it can be
    /// had again for a short while ([`REPEATS`]).
    Lost,
}

#[derive(serde::Deserialize)]
struct Bundle {
    token: String,
    session: Session,
}
#[derive(serde::Deserialize)]
struct Session {
    expires_at: String,
    created_at: Option<String>,
}

impl Bundle {
    fn put_in(&self, cfg: &mut Config) {
        cfg.token = Some(self.token.clone());
        cfg.token_expires = Some(self.session.expires_at.clone());
        cfg.token_since.clone_from(&self.session.created_at);
    }
}

/// A session the issuer gave in place of the one in `before`.
struct Given {
    before: Config,
    bundle: Bundle,
    /// Held with it, so no other process asks with the old one meanwhile.
    _renewing: File,
}

/// The renewed session until config.json has it. The one there has ended,
/// so while the disk is full this is the only one that works.
#[derive(Default)]
pub struct Unsaved(Mutex<Option<Given>>);

impl Unsaved {
    fn held(&self) -> MutexGuard<'_, Option<Given>> {
        self.0.lock().expect("unsaved session")
    }

    /// Save what is held, if anything is; it stays held until it is saved.
    fn save(&self, dir: &Path, now: i64) -> Option<Outcome> {
        let mut held = self.held();
        let given = held.as_ref()?;
        let Ok(outcome) = install(dir, &given.before, Some(&given.bundle), now) else {
            return Some(Outcome::Unsaved);
        };
        *held = None;
        Some(outcome)
    }

    /// This device's config, with the session held here if the one on the
    /// disk is still the one it replaces.
    fn config(&self, dir: &Path) -> Result<Config, String> {
        let held = self.held();
        let mut cfg = Config::load(dir)?;
        if let Some(given) = held.as_ref().filter(|g| same_session(&g.before, &cfg)) {
            given.bundle.put_in(&mut cfg);
        }
        Ok(cfg)
    }
}

fn same_session(a: &Config, b: &Config) -> bool {
    a.same_device(b) && a.token == b.token && a.issuer == b.issuer
}

/// Renew the session when half of its life is over. `force`: ask the issuer
/// whatever this computer's clock says of it (the node refuses it).
async fn renew(dir: &Path, now: i64, force: bool, unsaved: &Unsaved) -> Outcome {
    if let Some(outcome) = unsaved.save(dir, now) {
        return outcome;
    }
    let Ok(renewing) = lock(dir, "renew.lock") else {
        return Outcome::Retry;
    };
    if renewing.try_lock().is_err() {
        return Outcome::Idle;
    }
    let Ok(before) = Config::load(dir) else {
        return Outcome::Retry;
    };
    let over = ended(&before, now);
    let (Some(token), Some(issuer)) = (before.token.as_deref(), before.issuer.as_deref()) else {
        return if over { Outcome::Ended } else { Outcome::Idle };
    };
    if over && !force {
        return Outcome::Ended;
    }
    let due = half(&before).is_some_and(|half| now > half);
    if !due && !force {
        return Outcome::Idle;
    }
    // What it gives ends the session here, so it must be one that can be
    // kept: while the disk is full the old one is good for days yet.
    let urgent = end(&before).is_some_and(|end| end - now < 86400);
    if !force && !urgent && !can_be_saved(dir) {
        return Outcome::Retry;
    }
    let answer = ask(issuer, token).await;
    match answer {
        Answer::Unreached => Outcome::Retry,
        Answer::Nothing => Outcome::Lost,
        Answer::Refused => install(dir, &before, None, now).unwrap_or(Outcome::Retry),
        Answer::Renewed(bundle) => {
            *unsaved.held() = Some(Given {
                before,
                bundle,
                _renewing: renewing,
            });
            unsaved.save(dir, now).unwrap_or(Outcome::Retry)
        }
    }
}

/// Whether the config can be written now: it is, as it is.
fn can_be_saved(dir: &Path) -> bool {
    let rewrite = || -> Result<(), String> {
        let _lock = config_lock(dir)?;
        Config::load(dir)?.write_config(dir)
    };
    rewrite().is_ok()
}

/// What the issuer said to a renewal.
enum Answer {
    Renewed(Bundle),
    /// The session has ended.
    Refused,
    /// It was not asked: nothing answers at its address.
    Unreached,
    /// No answer, or none that says either. It may have renewed it.
    Nothing,
}

/// Ask `issuer` to renew the session `token`. Whatever it gives is taken,
/// also when this computer's clock says it is over: the old one ended.
async fn ask(issuer: &str, token: &str) -> Answer {
    // Never forward a token to a redirect, or log a response or its parse error.
    let Ok(client) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT)
        .build()
    else {
        return Answer::Unreached;
    };
    let reply = client
        .post(format!("{}/auth/refresh", issuer.trim_end_matches('/')))
        .json(&serde_json::json!({"token":token}))
        .send()
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(e) if e.is_connect() => return Answer::Unreached,
        Err(_) => return Answer::Nothing,
    };
    match reply.status() {
        s if s.is_success() => match reply.json::<Bundle>().await {
            Ok(b) if !b.token.is_empty() => Answer::Renewed(b),
            _ => Answer::Nothing,
        },
        reqwest::StatusCode::UNAUTHORIZED => {
            let error: serde_json::Value = reply.json().await.unwrap_or_default();
            match error["code"].as_str() {
                Some("invalid_credentials" | "session_expired") => Answer::Refused,
                _ => Answer::Nothing,
            }
        }
        _ => Answer::Nothing,
    }
}

/// Put the renewed session in the config in place of the one in `before`;
/// `None`: that one has ended.
fn install(
    dir: &Path,
    before: &Config,
    bundle: Option<&Bundle>,
    now: i64,
) -> Result<Outcome, String> {
    let _lock = config_lock(dir)?;
    let mut current = Config::load(dir)?;
    if !same_session(before, &current) {
        return Ok(Outcome::Idle); // signed out or replaced while the request was in flight
    }
    let result = if let Some(b) = bundle {
        b.put_in(&mut current);
        Outcome::Renewed
    } else {
        // When it ended stays: the indication that another sign-in is needed.
        current.token_expires = Some(utc(end(&current).map_or(now, |end| end.min(now))));
        current.token = None;
        current.token_since = None;
        current.signed_in_as = None;
        Outcome::Ended
    };
    current.write_config(dir)?;
    Ok(result)
}

/// A sign-in from before the issuer was saved with it is never renewed:
/// find the issuer (the node names it) and save it.
async fn learn_issuer(a: &Agent) {
    if !Config::load(&a.dir).is_ok_and(|c| lacks_issuer(&c)) {
        return;
    }
    if let Some(issuer) = a.issuer().await {
        // Not saved (a full disk): found again at the next look.
        let _ = save_issuer(&a.dir, issuer);
    }
}

fn lacks_issuer(cfg: &Config) -> bool {
    cfg.token.is_some() && cfg.issuer.is_none()
}

fn save_issuer(dir: &Path, issuer: String) -> Result<(), String> {
    let _lock = config_lock(dir)?;
    let mut saved = Config::load(dir)?;
    if lacks_issuer(&saved) {
        saved.issuer = Some(issuer);
        saved.write_config(dir)?;
    }
    Ok(())
}

fn follow(a: &Agent) {
    // Serialize the watcher's read with the renewing task's immediate reload.
    let mut cfg = a.cfg.lock().expect("cfg");
    let Ok(newest) = a.unsaved.config(&a.dir) else {
        return;
    };
    if cfg.same_device(&newest) && cfg.token != newest.token {
        cfg.take_session(&newest);
        *a.http.lock().expect("http") = http_client(cfg.token.as_deref());
        a.drive.replace_session(cfg.token.clone());
    }
}

pub fn watch(a: &Arc<Agent>) {
    let agent = Arc::downgrade(a);
    tokio::spawn(async move {
        loop {
            let Some(a) = agent.upgrade() else { return };
            follow(&a);
            drop(a);
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });
}

/// How long to wait after `failed` tries in a row (from 1): four of them,
/// each taking its whole [`TIMEOUT`], fit in the issuer's [`REPEATS`].
fn retry_wait(failed: u32) -> Duration {
    let secs = match failed {
        0..=4 => 5u64 << failed.saturating_sub(1),
        n => (60u64 << (n - 5).min(4)).min(LOOK_EVERY.as_secs()),
    };
    Duration::from_secs(secs)
}

/// Whether to ask the issuer now, whatever the clock says of the session:
/// when it is in `doubt`, once per [`FORCED_EVERY`] (the last time was
/// `ago`). That one ask is repeated while it is `unanswered`, for as long
/// as a lost answer can still be had.
fn forces(doubt: bool, ago: Option<Duration>, unanswered: bool) -> bool {
    match ago {
        Some(ago) if ago < REPEATS => unanswered,
        Some(ago) if ago < FORCED_EVERY => false,
        _ => doubt,
    }
}

/// The renewing task, between its looks at the session.
#[derive(Default)]
struct Keeper {
    /// What came of the last look.
    last: Outcome,
    /// Looks in a row that left the session to be renewed or saved.
    failed: u32,
    /// When an answer was lost: the tries started over then, close together.
    lost: Option<Instant>,
    /// When the issuer was last asked whatever the clock says, and whether
    /// it has yet to answer.
    forced: Option<Instant>,
    unanswered: bool,
}

impl Keeper {
    /// Look at the session, renew it if it is time and use what came of
    /// it: how long until the next look. `now` is the clock's (seconds),
    /// `at` the same moment for waits.
    async fn look(&mut self, a: &Agent, now: i64, at: Instant) -> Duration {
        learn_issuer(a).await;
        // Over by this computer's clock, but the node lets it in: a clock
        // that is wrong.
        let doubt = a.drive.is_refused() || (self.last == Outcome::Ended && a.drive.is_online());
        let ago = self.forced.map(|t| at.saturating_duration_since(t));
        let force = forces(doubt, ago, self.unanswered);
        if force && ago.is_none_or(|ago| ago >= FORCED_EVERY) {
            self.forced = Some(at);
        }
        let outcome = renew(&a.dir, now, force, &a.unsaved).await;
        self.unanswered = force && matches!(outcome, Outcome::Retry | Outcome::Lost);
        let before_it = self.lost.map(|t| at.saturating_duration_since(t));
        self.failed = match outcome {
            // However long the issuer was out of reach before: this answer
            // can be had for two minutes.
            Outcome::Lost if before_it.is_none_or(|ago| ago >= REPEATS) => {
                self.lost = Some(at);
                1
            }
            Outcome::Retry | Outcome::Lost | Outcome::Unsaved => self.failed + 1,
            _ => 0,
        };
        let over = outcome == Outcome::Ended && self.last != Outcome::Ended;
        self.say(outcome);
        // Said while the connection made with the old session is still
        // there: with none, there is nobody to tell.
        if let Ok(cfg) = a.unsaved.config(&a.dir) {
            a.publish_session(published(&cfg));
        }
        if over && a.drive.is_online() {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        follow(a);
        match self.failed {
            0 => LOOK_EVERY,
            failed => retry_wait(failed),
        }
    }

    /// Log what came of this look, unless it is the last one's again.
    fn say(&mut self, outcome: Outcome) {
        if outcome == self.last {
            return;
        }
        match outcome {
            Outcome::Idle => {}
            Outcome::Renewed => tracing::info!("renewed this device's session"),
            Outcome::Ended => tracing::warn!("this device needs `drive sign-in`"),
            Outcome::Retry | Outcome::Lost => {
                tracing::warn!("could not renew this device's session; will retry");
            }
            Outcome::Unsaved => {
                tracing::warn!("could not save this device's renewed session; will retry");
            }
        }
        self.last = outcome;
    }

    /// Until the node refuses the session and the issuer may be asked
    /// about it.
    async fn refused(&self, a: &Agent) {
        if let Some(at) = self.forced {
            tokio::time::sleep_until(at + FORCED_EVERY).await;
        }
        a.drive.refused().await;
    }
}

pub async fn keep(a: Arc<Agent>) {
    let mut keeper = Keeper::default();
    loop {
        let now = (crate::apps::now_ms() / 1000) as i64;
        let wait = keeper.look(&a, now, Instant::now()).await;
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = keeper.refused(&a) => {}
            // (Signed in again: the other computers are told at once.)
            () = a.drive.session_replaced() => {}
        }
    }
}

#[cfg(test)]
mod tests;
