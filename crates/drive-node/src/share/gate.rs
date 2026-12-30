//! Whether a link opens: where it stands, its password, and what its holder
//! reads when it does not.
//!
//! The password is kept as a hash (PBKDF2, HMAC-SHA256, its own salt) in the
//! link's record. A browser that said it carries a cookie of that link's
//! path only: a proof made from the hash and the token, so it holds no
//! password and a changed one ends it.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use drive_files::links::{Link, State, id_of};

use super::page;

/// Why a link does not open, or does not give what was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Shut {
    /// No such link, or nothing of it by that name.
    Missing,
    TakenBack {
        by: String,
    },
    Expired {
        by: String,
        at: i64,
    },
    /// Downloaded as many times as it allows.
    Used {
        by: String,
    },
    /// It asks for a password; `wrong`: one was said that is not it.
    Locked {
        title: String,
        by: String,
        wrong: bool,
    },
    /// Too many passwords in a minute.
    Slow,
    /// Its files are to be seen, not downloaded.
    NoDownloads,
    /// Every computer that has the file is off.
    Away,
    /// The node could not read what it needed.
    Broken,
}

impl Shut {
    pub(crate) fn status(&self) -> StatusCode {
        match self {
            Shut::Missing => StatusCode::NOT_FOUND,
            Shut::TakenBack { .. } | Shut::Expired { .. } | Shut::Used { .. } => StatusCode::GONE,
            Shut::Locked { .. } => StatusCode::UNAUTHORIZED,
            Shut::Slow => StatusCode::TOO_MANY_REQUESTS,
            Shut::NoDownloads => StatusCode::FORBIDDEN,
            Shut::Away => StatusCode::SERVICE_UNAVAILABLE,
            Shut::Broken => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// What the link's holder reads.
    pub(crate) fn words(&self) -> String {
        let who = |by: &str, none: &str| match by {
            "" => none.to_string(),
            by => by.to_string(),
        };
        match self {
            Shut::Missing => "This link is not right. Check that all of it was copied.".into(),
            Shut::TakenBack { by } => {
                format!("{} has taken this link back.", who(by, "Someone"))
            }
            Shut::Expired { by, at } => format!(
                "This link expired on {}. Ask {} for a new one.",
                date(*at),
                who(by, "someone")
            ),
            Shut::Used { .. } => "This link has been used as many times as it allows.".into(),
            Shut::Locked { wrong: false, .. } => "This link needs a password.".into(),
            Shut::Locked { wrong: true, .. } => "That is not the password.".into(),
            Shut::Slow => "Too many tries. Wait a minute.".into(),
            Shut::NoDownloads => "This link does not allow downloads.".into(),
            Shut::Away => "This file is not available right now.".into(),
            Shut::Broken => "This link cannot be opened right now.".into(),
        }
    }
}

impl IntoResponse for Shut {
    fn into_response(self) -> Response {
        let said = axum::Json(serde_json::json!({ "error": self.words() }));
        quiet((self.status(), said).into_response())
    }
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// A time as its day in UTC: `12 January 2027`.
fn date(ms: i64) -> String {
    // Counted from 1 March of year 0, so a leap day ends its year.
    let days = ms.div_euclid(86_400_000) + 719_468;
    let (era, day) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    // March is 0; January and February are the next year's.
    let (month, later) = if month < 10 {
        (month + 2, 0)
    } else {
        (month - 10, 1)
    };
    let year = era * 400 + year + later;
    format!("{day} {} {year}", MONTHS[month as usize])
}

/// Whether a link works at `now`, `used` of its downloads finished.
pub(super) fn standing(link: &Link, used: i64, now: i64) -> Result<(), Shut> {
    let by = || link.by.clone();
    match link.state(now, used) {
        State::Works => Ok(()),
        State::TakenBack => Err(Shut::TakenBack { by: by() }),
        State::Used => Err(Shut::Used { by: by() }),
        State::Expired => Err(Shut::Expired {
            by: by(),
            at: link.expires,
        }),
    }
}

/// Whether a request may see what a link offers: the link works, and its
/// password was said.
pub(super) fn check(link: &Link, used: i64, now: i64, headers: &HeaderMap) -> Result<(), Shut> {
    standing(link, used, now)?;
    if link.locked() && !said_before(link, headers) {
        return Err(locked(link, false));
    }
    Ok(())
}

/// Shows the title only as the sender wrote it: what the link falls back to
/// (a project's or a file's name) is behind the password.
fn locked(link: &Link, wrong: bool) -> Shut {
    Shut::Locked {
        title: link.title.clone(),
        by: link.by.clone(),
        wrong,
    }
}

// ── the password ────────────────────────────────────────────────────────

const COOKIE: &str = "drive_link";

/// How passwords are hashed, as their hash says it.
const HOW: &str = "pbkdf2-sha256";
const ROUNDS: u32 = if cfg!(test) { 1_000 } else { 600_000 };

/// Tries at a link's password: five a minute.
static TRIES: Tally = Tally::new(5, Duration::from_secs(60));

/// A new password's hash, as the link's record keeps it
/// (`pbkdf2-sha256$ROUNDS$SALT$HASH`). `None`: it could not be made.
pub(super) async fn hash(password: String) -> Option<String> {
    let made = tokio::task::spawn_blocking(move || {
        let salt: [u8; 16] = random();
        let hash = stretched(&password, &salt, NonZeroU32::new(ROUNDS)?);
        Some(format!("{HOW}${ROUNDS}${}${}", hex(&salt), hex(&hash)))
    });
    made.await.unwrap_or_else(|e| {
        tracing::error!(error = %e, "a link's password could not be hashed");
        None
    })
}

fn stretched(password: &str, salt: &[u8], rounds: NonZeroU32) -> [u8; 32] {
    let mut out = [0u8; 32];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        rounds,
        salt,
        password.as_bytes(),
        &mut out,
    );
    out
}

/// Whether `password` is the one `pass` is the hash of.
fn is_it(password: &str, pass: &str) -> bool {
    let mut fields = pass.split('$');
    let (Some(HOW), Some(rounds), Some(salt), Some(hash), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return false;
    };
    let (Ok(rounds), Some(salt), Some(hash)) =
        (rounds.parse::<NonZeroU32>(), unhex(salt), unhex(hash))
    else {
        return false;
    };
    ring::pbkdf2::verify(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        rounds,
        &salt,
        password.as_bytes(),
        &hash,
    )
    .is_ok()
}

/// Tries a password on a link.
pub(super) async fn unlock(org: &str, link: &Link, password: String) -> Result<(), Shut> {
    if !link.locked() {
        return Ok(());
    }
    let key = format!("{org}/{}", id_of(&link.token));
    if !TRIES.take(&key) {
        return Err(Shut::Slow);
    }
    let pass = link.pass.clone();
    match tokio::task::spawn_blocking(move || is_it(&password, &pass)).await {
        Ok(true) => {
            TRIES.give_back(&key);
            Ok(())
        }
        Ok(false) => Err(locked(link, true)),
        Err(e) => {
            tracing::error!(error = %e, "a link's password could not be checked");
            Err(Shut::Broken)
        }
    }
}

/// What a browser that said the password carries.
fn proof(link: &Link) -> blake3::Hash {
    let key = blake3::derive_key("drive link password v1", link.pass.as_bytes());
    blake3::keyed_hash(&key, link.token.as_bytes())
}

fn said_before(link: &Link, headers: &HeaderMap) -> bool {
    let proof = proof(link);
    cookies(headers, COOKIE)
        .filter_map(|v| blake3::Hash::from_hex(v).ok())
        .any(|v| v == proof)
}

/// Has the browser carry the proof back, to the link at `base` only.
pub(super) fn remember(link: &Link, base: &str, headers: &HeaderMap, r: &mut Response) {
    if link.locked() {
        let kept = format!("{COOKIE}={}; Path={base}", proof(link).to_hex());
        set_cookie(&kept, headers, r);
    }
}

// ── requests and answers ────────────────────────────────────────────────

/// The values of a request's cookies of this name.
pub(super) fn cookies<'a>(headers: &'a HeaderMap, name: &'a str) -> impl Iterator<Item = &'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(move |kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == name).then_some(v)
        })
}

/// Sets a cookie scripts cannot read and other sites' forms do not send;
/// only over https when the request came so.
pub(super) fn set_cookie(cookie: &str, headers: &HeaderMap, r: &mut Response) {
    let secure = if is_https(headers) { "; Secure" } else { "" };
    match HeaderValue::from_str(&format!("{cookie}; HttpOnly; SameSite=Lax{secure}")) {
        Ok(v) => {
            r.headers_mut().append(header::SET_COOKIE, v);
        }
        Err(e) => tracing::warn!(error = %e, "a link's cookie could not be set"),
    }
}

/// Whether a request came over https, as the proxy in front says.
pub(super) fn is_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("https"))
}

/// A link's own address in a request's: `what` is the route after it
/// (`/file`), and whatever prefix the node is served under stays.
pub(super) fn base(uri: &Uri, what: &str) -> String {
    let path = uri.path().trim_end_matches('/');
    path.strip_suffix(what).unwrap_or(path).replace(';', "%3B")
}

/// An answer that is for its asker now: kept nowhere, listed nowhere, and
/// its address told to nobody.
pub(super) fn quiet(mut r: Response) -> Response {
    let h = r.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert("x-robots-tag", HeaderValue::from_static("noindex"));
    r
}

/// The page that says why; `base`: the link's address, where a password goes.
pub(super) fn shut_page(s: &Shut, base: &str) -> Response {
    page::shut(s, &format!("{base}/unlock"))
}

/// Says why to whoever asked for a file: a page to a browser that went
/// there, words to anything else.
pub(super) fn refuse(s: &Shut, base: &str, headers: &HeaderMap) -> Response {
    let browser = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/html"));
    if browser {
        shut_page(s, base)
    } else {
        quiet((s.status(), s.words()).into_response())
    }
}

// ── small things ────────────────────────────────────────────────────────

/// So many of something in a while, for each key, kept in memory.
pub(super) struct Tally {
    most: u32,
    every: Duration,
    /// key → when its while began, and how many since.
    seen: Mutex<BTreeMap<String, (Instant, u32)>>,
}

/// How many keys a [`Tally`] keeps.
const KEYS: usize = 10_000;

impl Tally {
    pub(super) const fn new(most: u32, every: Duration) -> Tally {
        Tally {
            most,
            every,
            seen: Mutex::new(BTreeMap::new()),
        }
    }

    /// One more for `key`; false when it has had its number.
    pub(super) fn take(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= KEYS && !seen.contains_key(key) {
            seen.retain(|_, (since, _)| now.duration_since(*since) < self.every);
            if seen.len() >= KEYS {
                return false;
            }
        }
        let (since, n) = seen.entry(key.to_string()).or_insert((now, 0));
        if now.duration_since(*since) >= self.every {
            (*since, *n) = (now, 0);
        }
        if *n >= self.most {
            return false;
        }
        *n += 1;
        true
    }

    /// The last one does not count after all.
    pub(super) fn give_back(&self, key: &str) {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, n)) = seen.get_mut(key) {
            *n = n.saturating_sub(1);
        }
    }
}

/// Bytes nobody can guess.
pub(super) fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b)
        .expect("the OS random source is available");
    b
}

pub(super) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(super) fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.is_ascii() || !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400_000;

    fn mix() -> Link {
        Link {
            token: "0123456789abcdef0123456789abcdef".into(),
            title: "Mix v1".into(),
            by: "Sam".into(),
            ..Link::default()
        }
    }

    #[test]
    fn a_day_is_said_as_people_say_it() {
        for (days, said) in [
            (0, "1 January 1970"),
            (19_782, "29 February 2024"),
            (20_830, "12 January 2027"),
            (20_878, "1 March 2027"),
            (21_183, "31 December 2027"),
        ] {
            assert_eq!(date(days * DAY + 5), said);
            assert_eq!(date((days + 1) * DAY - 1), said);
        }
    }

    #[test]
    fn each_state_has_its_status_and_its_words() {
        let mut l = Link { limit: 1, ..mix() };
        let shut = |l: &Link, used| {
            let s = standing(l, used, 20_831 * DAY).unwrap_err();
            (s.status().as_u16(), s.words())
        };
        assert_eq!(standing(&l, 0, 1), Ok(()));
        let used = "This link has been used as many times as it allows.";
        assert_eq!(shut(&l, 1), (410, used.into()));
        l.expires = 20_830 * DAY;
        let ended = "This link expired on 12 January 2027. Ask Sam for a new one.";
        assert_eq!(shut(&l, 0), (410, ended.into()));
        l.revoked = 1;
        assert_eq!(shut(&l, 0), (410, "Sam has taken this link back.".into()));
        l.by.clear();
        assert_eq!(
            shut(&l, 0),
            (410, "Someone has taken this link back.".into())
        );
        l.revoked = 0;
        let ended = "This link expired on 12 January 2027. Ask someone for a new one.";
        assert_eq!(shut(&l, 0), (410, ended.into()));
    }

    #[tokio::test]
    async fn a_password_is_its_own_hash_and_no_other() {
        let (a, b) = (
            hash("night drive".into()).await.unwrap(),
            hash("night drive".into()).await.unwrap(),
        );
        assert_ne!(a, b, "each has its own salt");
        assert!(a.starts_with("pbkdf2-sha256$"), "{a}");
        assert!(is_it("night drive", &a) && is_it("night drive", &b));
        assert!(!is_it("night drives", &a) && !is_it("", &a));
        for broken in ["", "night drive", "pbkdf2-sha256$0$00$00", "x$1$00$00"] {
            assert!(!is_it("night drive", broken), "{broken}");
        }
    }

    #[test]
    fn a_proof_opens_its_own_link_until_the_password_changes() {
        let mut l = mix();
        l.pass = "pbkdf2-sha256$1$aa$bb".into();
        let mut answer = StatusCode::OK.into_response();
        remember(&l, "/s/band/x", &HeaderMap::new(), &mut answer);
        let set = answer.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(set.ends_with("; Path=/s/band/x; HttpOnly; SameSite=Lax"));
        let mut headers = HeaderMap::new();
        let cookie = format!("a=b; {}", set.split(';').next().unwrap());
        headers.insert(header::COOKIE, cookie.parse().unwrap());
        assert_eq!(check(&l, 0, 1, &headers), Ok(()));
        assert_eq!(check(&l, 0, 1, &HeaderMap::new()), Err(locked(&l, false)));
        let other = Link {
            token: "another-link-of-the-band".into(),
            ..l.clone()
        };
        assert!(check(&other, 0, 1, &headers).is_err());
        l.pass = "pbkdf2-sha256$1$aa$cc".into();
        assert!(check(&l, 0, 1, &headers).is_err());
    }

    #[test]
    fn a_tally_counts_each_key_by_itself_and_starts_again() {
        let t = Tally::new(2, Duration::from_millis(300));
        assert!(t.take("a") && t.take("a") && !t.take("a"));
        assert!(t.take("b"));
        t.give_back("a");
        assert!(t.take("a") && !t.take("a"));
        std::thread::sleep(Duration::from_millis(350));
        assert!(t.take("a"));
    }
}
