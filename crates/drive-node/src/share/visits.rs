//! What a link's holder does, written down for the org that sent it
//! ([`links::record`]): the page opened, a file played, a download that
//! arrived (or was cut short).
//!
//! A visitor is a browser: a random id it keeps in a cookie of the links'
//! pages. Neither the id nor an address is written down, only a mark made
//! from the id.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use drive_files::links::{self, Visit, What};
use futures::StreamExt;

use super::gate::{self, Tally};
use crate::catalog::Catalog;

const COOKIE: &str = "drive_guest";
const YEAR_S: u32 = 365 * 24 * 60 * 60;

/// The browser a request is from.
#[derive(Clone)]
pub(crate) struct Guest {
    /// Random, known to that browser and to nobody else.
    id: String,
    /// It has no id yet.
    fresh: bool,
}

impl Guest {
    pub(crate) fn of(headers: &HeaderMap) -> Guest {
        let known = gate::cookies(headers, COOKIE)
            .find(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()));
        match known {
            Some(id) => Guest {
                id: id.to_string(),
                fresh: false,
            },
            None => Guest {
                id: gate::hex(&gate::random::<16>()),
                fresh: true,
            },
        }
    }

    /// Which browser, as a [`Visit`] says it.
    pub(crate) fn mark(&self) -> String {
        self.made("drive link visitor v1", 16)
    }

    /// Which browser, as a note's author says it: whoever reads the note
    /// cannot be taken for its author by it.
    pub(crate) fn key(&self) -> String {
        self.made("drive link note author v1", 32)
    }

    fn made(&self, what_for: &str, len: usize) -> String {
        let mut h = blake3::Hasher::new_derive_key(what_for);
        h.update(self.id.as_bytes());
        h.finalize().to_hex()[..len].to_string()
    }

    /// Has a browser without an id keep this one, for every link's page.
    pub(crate) fn keep(&self, headers: &HeaderMap, r: &mut Response) {
        if self.fresh {
            let kept = format!("{COOKIE}={}; Path=/s/; Max-Age={YEAR_S}", self.id);
            gate::set_cookie(&kept, headers, r);
        }
    }
}

/// Parts of the names programs give that open a link to show a preview of it.
const PROGRAMS: [&str; 8] = [
    "bot",
    "preview",
    "facebookexternalhit",
    "whatsapp",
    "slack",
    "discord",
    "telegram",
    "twitter",
];

/// Whether a person's browser is asking, going by the name it gives.
pub(super) fn person(headers: &HeaderMap) -> bool {
    let agent = headers.get(header::USER_AGENT).map(|v| v.as_bytes());
    let agent = String::from_utf8_lossy(agent.unwrap_or_default()).to_ascii_lowercase();
    !agent.trim().is_empty() && !PROGRAMS.iter().any(|p| agent.contains(p))
}

/// What is written down of one link: 200 things an hour.
static WRITTEN: Tally = Tally::new(200, Duration::from_secs(60 * 60));

/// Writes down what a link's holder did. Past its hour's worth, only the
/// downloads that a link's limit counts are.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn note(
    c: &Catalog,
    space: &str,
    token: &str,
    g: &Guest,
    what: What,
    path: &str,
    name: &str,
    done: bool,
) {
    let key = format!("{space}/{}", links::id_of(token));
    let room = WRITTEN.take(&key);
    if !room && !(done && what.is_download() && is_limited(c, space, token).await) {
        tracing::debug!(share.space = %space, visit.what = what.as_str(), "a link has had its hour's worth of visits written down");
        return;
    }
    let v = Visit {
        id: drive_files::space::new_id(),
        at: drive_files::now_ms(),
        what,
        path: path.to_string(),
        visitor: g.mark(),
        name: name.to_string(),
        done,
    };
    let wrote = c
        .rooms
        .edit(&links::links_doc(space), "share link", |d| {
            links::record(d, token, &v)
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));
    match wrote {
        Ok(true) => {
            tracing::info!(share.space = %space, visit.what = what.as_str(), visit.done = done, "a link was used");
        }
        Ok(false) if room => WRITTEN.give_back(&key),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(share.space = %space, visit.what = what.as_str(), error = %e, "a link's visit was not written down");
        }
    }
}

async fn is_limited(c: &Catalog, space: &str, token: &str) -> bool {
    super::link_of(&c.rooms, space, token)
        .await
        .is_some_and(|(l, _)| l.limit > 0)
}

/// A range this short that breaks off is a player or a program looking, not
/// a download.
const PROBE: u64 = 64 * 1024;

/// Hold a place until the body ends and its visit has been saved. A file
/// and a zip use the same allowance. No lock is held across an await.
type Key = (String, String);
static ACTIVE: LazyLock<Mutex<HashMap<Key, i64>>> = LazyLock::new(Default::default);
pub(super) struct Place(Key);

impl Drop for Place {
    fn drop(&mut self) {
        let mut active = ACTIVE.lock().unwrap();
        if let Some(n) = active.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                active.remove(&self.0);
            }
        }
    }
}

pub(super) async fn reserve(
    c: &Catalog,
    r: &super::Resolved,
    headers: &HeaderMap,
) -> Result<Option<Place>, Box<Response>> {
    if r.link.limit <= 0 {
        return Ok(None);
    }
    // A limited download can start over or resume through the end.
    if let Some(range) = headers.get("range") {
        let resume = range
            .to_str()
            .ok()
            .and_then(|s| s.strip_prefix("bytes="))
            .and_then(|s| s.strip_suffix('-'))
            .and_then(|s| s.parse::<u64>().ok());
        if resume.is_none() {
            return Err(Box::new(gate::quiet(
                (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    "Resume through the end of the file.",
                )
                    .into_response(),
            )));
        }
    }
    let key = (r.space.clone(), links::id_of(&r.link.token));
    let busy = || {
        gate::quiet(
            (
                StatusCode::TOO_MANY_REQUESTS,
                "A download is in progress. Try again when it finishes.",
            )
                .into_response(),
        )
    };
    let position = {
        let mut active = ACTIVE.lock().unwrap();
        let n = active.entry(key.clone()).or_default();
        if *n >= r.link.limit - r.used {
            return Err(Box::new(busy()));
        }
        *n += 1;
        *n
    };
    let place = Place(key);
    // Another body may have finished since the link was opened.
    let Some((link, used)) = super::link_of(&c.rooms, &r.space, &r.link.token).await else {
        return Err(Box::new(gate::Shut::Missing.into_response()));
    };
    gate::check(&link, used, drive_files::now_ms(), headers)
        .map_err(IntoResponse::into_response)?;
    if !link.download {
        return Err(Box::new(gate::Shut::NoDownloads.into_response()));
    }
    if link.limit > 0 && position > link.limit - used {
        return Err(Box::new(busy()));
    }
    Ok(Some(place))
}

/// A download on its way to whoever asked for it.
pub(super) struct Sending {
    pub place: Option<Place>,
    pub c: Catalog,
    pub space: String,
    pub token: String,
    pub guest: Guest,
    pub what: What,
    pub path: String,
}

impl Sending {
    /// The same answer; once its body has gone out, or was cut short, that
    /// is written down. Only an answer that goes to the file's end counts:
    /// a download fetched in pieces is one, when its last piece arrives.
    pub(super) fn follow(self, r: Response) -> Response {
        let Some(span) = Span::of(&r).filter(|s| s.to_end && s.want > 0) else {
            return r;
        };
        let (head, body) = r.into_parts();
        let mut way = Way {
            of: Some(self),
            span,
            got: 0,
        };
        let body = body.into_data_stream().map(move |piece| {
            // The whole of `way` lives in the closure (its drop writes).
            let way = &mut way;
            if let Ok(b) = &piece {
                way.got += b.len() as u64;
            }
            piece
        });
        Response::from_parts(head, Body::from_stream(body))
    }
}

/// Which of a file's bytes an answer has.
struct Span {
    want: u64,
    to_end: bool,
    ranged: bool,
}

impl Span {
    fn of(r: &Response) -> Option<Span> {
        let text = |name| r.headers().get(name).and_then(|v| v.to_str().ok());
        let want = text(header::CONTENT_LENGTH)?.parse::<u64>().ok()?;
        let ranged = r.status() == StatusCode::PARTIAL_CONTENT;
        let to_end = if ranged {
            // `bytes 0-99/100`
            let (span, len) = text(header::CONTENT_RANGE)?.split_once('/')?;
            let last = span.rsplit_once('-')?.1.parse::<u64>().ok()?;
            last + 1 == len.parse::<u64>().ok()?
        } else {
            r.status() == StatusCode::OK
        };
        Some(Span {
            want,
            to_end,
            ranged,
        })
    }
}

/// How far a download has come.
struct Way {
    of: Option<Sending>,
    span: Span,
    got: u64,
}

impl Drop for Way {
    fn drop(&mut self) {
        let done = self.got >= self.span.want;
        if self.got == 0 || (!done && self.span.ranged && self.got < PROBE) {
            return;
        }
        let (Some(s), Ok(here)) = (self.of.take(), tokio::runtime::Handle::try_current()) else {
            return;
        };
        here.spawn(async move {
            let _place = s.place;
            note(
                &s.c, &s.space, &s.token, &s.guest, s.what, &s.path, "", done,
            )
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use axum::response::IntoResponse;

    use super::*;

    fn asked(name: header::HeaderName, value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(name, value.parse().unwrap());
        h
    }

    #[test]
    fn a_browser_is_known_by_the_id_it_keeps() {
        let first = Guest::of(&HeaderMap::new());
        let mut answer = StatusCode::OK.into_response();
        let https = asked(
            header::HeaderName::from_static("x-forwarded-proto"),
            "https",
        );
        first.keep(&https, &mut answer);
        let set = answer.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(
            set.ends_with("; Path=/s/; Max-Age=31536000; HttpOnly; SameSite=Lax; Secure"),
            "{set}"
        );
        let again = Guest::of(&asked(header::COOKIE, set.split(';').next().unwrap()));
        assert_eq!((again.mark(), again.key()), (first.mark(), first.key()));
        assert!(!again.key().contains(&again.id) && again.mark() != again.key());
        // It has one: nothing more is set.
        let mut answer = StatusCode::OK.into_response();
        again.keep(&https, &mut answer);
        assert!(!answer.headers().contains_key(header::SET_COOKIE));
        // Another is another, and what is no id gives a new one.
        assert_ne!(Guest::of(&HeaderMap::new()).mark(), first.mark());
        assert!(Guest::of(&asked(header::COOKIE, "drive_guest=x")).fresh);
    }

    #[test]
    fn a_chats_preview_is_nobody() {
        for yes in [
            "Mozilla/5.0 (iPhone; CPU iPhone OS 19_0 like Mac OS X) Safari/604.1",
            "curl/8.9",
        ] {
            assert!(person(&asked(header::USER_AGENT, yes)), "{yes}");
        }
        assert!(!person(&HeaderMap::new()));
        for no in [
            " ",
            "WhatsApp/2.24",
            "Slackbot-LinkExpanding 1.0",
            "facebookexternalhit/1.1",
            "TelegramBot (like TwitterBot)",
            "Mozilla/5.0 (compatible; Discordbot/2.0)",
        ] {
            assert!(!person(&asked(header::USER_AGENT, no)), "{no:?}");
        }
    }

    #[test]
    fn an_answer_says_which_bytes_it_has() {
        let answer = |status: StatusCode, length: &str, range: &str| {
            let mut r = status.into_response();
            for (k, v) in [
                (header::CONTENT_LENGTH, length),
                (header::CONTENT_RANGE, range),
            ] {
                if !v.is_empty() {
                    r.headers_mut().insert(k, v.parse().unwrap());
                }
            }
            Span::of(&r).map(|s| (s.want, s.to_end, s.ranged))
        };
        assert_eq!(answer(StatusCode::OK, "100", ""), Some((100, true, false)));
        let part = StatusCode::PARTIAL_CONTENT;
        assert_eq!(
            answer(part, "50", "bytes 0-49/100"),
            Some((50, false, true))
        );
        assert_eq!(
            answer(part, "50", "bytes 50-99/100"),
            Some((50, true, true))
        );
        assert_eq!(answer(StatusCode::OK, "", ""), None);
        assert_eq!(
            answer(StatusCode::NOT_FOUND, "10", ""),
            Some((10, false, false))
        );
    }
}
