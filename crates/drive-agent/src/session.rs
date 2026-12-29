//! A daemon renews the issuer's 30-day session. Other long-lived clients
//! follow config.json; one-shot commands just load it when they start.
use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::agent::{Agent, Config, http_client};

const HALF_LIFE: i64 = 15 * 86400;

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

pub fn ended(cfg: &Config, now: i64) -> bool {
    cfg.token_expires
        .as_deref()
        .is_some_and(|at| cfg.token.is_none() || seconds(at).is_some_and(|end| end <= now))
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

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Idle,
    Renewed,
    Ended,
    Retry,
}

#[derive(serde::Deserialize)]
struct Bundle {
    token: String,
    session: Session,
}
#[derive(serde::Deserialize)]
struct Session {
    expires_at: String,
}

async fn renew(dir: &Path, now: i64) -> Outcome {
    let Ok(file) = lock(dir, "renew.lock") else {
        return Outcome::Retry;
    };
    if file.try_lock().is_err() {
        return Outcome::Idle;
    }
    let Ok(cfg) = Config::load(dir) else {
        return Outcome::Retry;
    };
    if ended(&cfg, now) {
        return Outcome::Ended;
    }
    let (Some(token), Some(issuer), Some(end)) = (
        cfg.token.as_deref(),
        cfg.issuer.as_deref(),
        cfg.token_expires.as_deref().and_then(seconds),
    ) else {
        return Outcome::Idle;
    };
    if end - now >= HALF_LIFE {
        return Outcome::Idle;
    }
    // Never forward a token to a redirect, or log a response or its parse error.
    let Ok(client) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
    else {
        return Outcome::Retry;
    };
    let Ok(reply) = client
        .post(format!("{}/auth/refresh", issuer.trim_end_matches('/')))
        .json(&serde_json::json!({"token":token}))
        .send()
        .await
    else {
        return Outcome::Retry;
    };
    let bundle = match reply.status() {
        reqwest::StatusCode::UNAUTHORIZED => {
            let Ok(error) = reply.json::<serde_json::Value>().await else {
                return Outcome::Retry;
            };
            if !matches!(
                error["code"].as_str(),
                Some("invalid_credentials" | "session_expired")
            ) {
                return Outcome::Retry;
            }
            None
        }
        s if s.is_success() => match reply.json::<Bundle>().await {
            Ok(b)
                if !b.token.is_empty()
                    && seconds(&b.session.expires_at).is_some_and(|t| t > now) =>
            {
                Some(b)
            }
            _ => return Outcome::Retry,
        },
        _ => return Outcome::Retry,
    };
    install(dir, &cfg, bundle).unwrap_or(Outcome::Retry)
}

fn install(dir: &Path, before: &Config, bundle: Option<Bundle>) -> Result<Outcome, String> {
    let _lock = config_lock(dir)?;
    let mut current = Config::load(dir)?;
    if !current.same_device(before)
        || current.token != before.token
        || current.issuer != before.issuer
    {
        return Ok(Outcome::Idle); // signed out or replaced while the request was in flight
    }
    let result = if let Some(b) = bundle {
        current.token = Some(b.token);
        current.token_expires = Some(b.session.expires_at);
        Outcome::Renewed
    } else {
        // Keep the old expiry as the indication that another sign-in is needed.
        current.token = None;
        current.signed_in_as = None;
        Outcome::Ended
    };
    current.write_config(dir)?;
    Ok(result)
}

fn follow(a: &Agent) {
    // Serialize the watcher's read with the renewing task's immediate reload.
    let mut cfg = a.cfg.lock().expect("cfg");
    let Ok(saved) = Config::load(&a.dir) else {
        return;
    };
    if cfg.same_device(&saved) && cfg.token != saved.token {
        cfg.take_session(&saved);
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

pub async fn keep(a: Arc<Agent>) {
    let mut ended = false;
    loop {
        let outcome = renew(&a.dir, (crate::apps::now_ms() / 1000) as i64).await;
        match outcome {
            Outcome::Renewed => tracing::info!("renewed this device's session"),
            Outcome::Ended if !ended => tracing::warn!("this device needs `drive sign-in`"),
            Outcome::Retry => tracing::warn!("could not renew this device's session; will retry"),
            _ => {}
        }
        ended = outcome == Outcome::Ended;
        follow(&a);
        tokio::time::sleep(Duration::from_secs(if outcome == Outcome::Retry {
            60
        } else {
            600
        }))
        .await;
    }
}

#[cfg(test)]
mod tests;
