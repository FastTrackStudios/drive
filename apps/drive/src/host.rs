//! What the app takes from where it runs: the clock, randomness, the
//! node's address, HTTP to it, the clipboard and the page's scripts. One
//! set of calls for the browser build and the native one, over
//! `drive_dioxus::env`.

use drive_dioxus::env;

pub fn now_ms() -> f64 {
    env::now_ms()
}

/// A number in `0..1`.
pub fn random() -> f64 {
    let hex = env::random_hex32();
    u64::from_str_radix(hex.get(..13).unwrap_or("0"), 16).unwrap_or(0) as f64 / (1u64 << 52) as f64
}

/// A random id, 32 hex digits.
pub fn uuid() -> String {
    env::random_hex32()
        .get(..32)
        .unwrap_or_default()
        .to_string()
}

/// (month 0–11, day, year) of a time in ms.
pub fn date_parts(ms: f64) -> (u32, u32, i64) {
    env::date_parts(ms)
}

/// (hour, minute) of a time in ms, where the time zone is known.
pub fn clock(ms: f64) -> Option<(u32, u32)> {
    env::clock(ms)
}

/// The day of the week (0 Sunday) of a calendar date.
pub fn weekday(year: i64, month: u32, day: u32) -> usize {
    // Howard Hinnant's days_from_civil; 1970-01-01 was a Thursday.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    (days + 4).rem_euclid(7) as usize
}

pub fn enc(s: &str) -> String {
    env::encode_component(s)
}

/// The node's address (the page's origin in a browser).
pub fn origin() -> String {
    env::origin()
}

/// The node's host and port.
pub fn host() -> String {
    let o = origin();
    o.split_once("://")
        .map_or(o.clone(), |(_, h)| h.to_string())
}

/// `true` when the text reached the clipboard.
pub fn copy_text(text: &str) -> bool {
    env::copy_text(text)
}

/// A page script (nothing natively).
pub fn eval(js: &str) {
    env::eval(js);
}

/// One request to the node, signed in when this person is: its status
/// and the answer's bytes. A root path is the node's.
pub async fn request(
    method: &str,
    url: &str,
    content_type: Option<&str>,
    body: Option<Vec<u8>>,
) -> Option<(u16, Vec<u8>)> {
    let bearer = drive_dioxus::auth::bearer();
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(b) = &bearer {
        headers.push(("authorization", b.as_str()));
    }
    if let Some(c) = content_type {
        headers.push(("content-type", c));
    }
    env::http_bytes(method, url, &headers, body).await
}

/// A link to another page of the node's, one that works where it is shown:
/// in a page the path is enough, in a phone's web view (the app's own
/// page, which follows no link to the node) it is the node's full address,
/// which the phone opens in its browser.
pub fn linked(href: String) -> String {
    if cfg!(feature = "mobile") && href.starts_with('/') {
        format!("{}{href}", origin())
    } else {
        href
    }
}

/// The bytes of a file the node serves: the copy this phone kept of it when
/// the file is one by its content (`/blobs/<hash>`) and was opened before,
/// else the node's, which is then kept. So a file opened once opens again
/// with no connection.
#[cfg_attr(not(feature = "mobile"), allow(dead_code))]
async fn fetch_file(url: &str) -> Result<Vec<u8>, String> {
    let kept = blob_hash(url).and_then(|hash| Some((env::blob_cache()?.join(&hash), hash)));
    if let Some((path, hash)) = &kept
        && let Ok(bytes) = std::fs::read(path)
        // A copy that is not what its name says (cut short, damaged) is
        // fetched again, never shown.
        && drive_files::hash::of_bytes(&bytes) == *hash
    {
        return Ok(bytes);
    }
    let bytes = match request("GET", url, None, None).await {
        Some((status, bytes)) if (200..300).contains(&status) => bytes,
        Some((status, _)) => return Err(format!("The server could not send it ({status}).")),
        None => {
            return Err(
                "No connection, and this file was not opened on this phone before.".to_string(),
            );
        }
    };
    if let Some((path, hash)) = kept
        && drive_files::hash::of_bytes(&bytes) == hash
        && let Some(dir) = path.parent()
    {
        // Kept if it can be; opening the file does not wait on it.
        if std::fs::create_dir_all(dir).is_ok() {
            let _ = std::fs::write(&path, &bytes);
        }
    }
    Ok(bytes)
}

/// The content hash in a node path to a blob (`/blobs/<hash>?name=…`).
#[cfg_attr(not(feature = "mobile"), allow(dead_code))]
fn blob_hash(url: &str) -> Option<String> {
    let rest = url.strip_prefix("/blobs/")?;
    let hash = rest.split(['?', '/']).next()?;
    (!hash.is_empty() && hash.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| hash.to_string())
}

/// Show the file at `url` full screen in the system's Quick Look.
///
/// # Errors
///
/// Why not, for the person: the node could not be reached, or the system
/// has nothing to show it with.
#[cfg_attr(not(feature = "mobile"), allow(dead_code))]
pub async fn preview_file(url: &str, name: &str) -> Result<(), String> {
    let bytes = fetch_file(url).await?;
    env::preview_file(name, &bytes)
}

/// Hand the file at `url` to the system's share sheet.
///
/// # Errors
///
/// As [`preview_file`].
#[cfg_attr(not(feature = "mobile"), allow(dead_code))]
pub async fn share_file(url: &str, name: &str) -> Result<(), String> {
    let bytes = fetch_file(url).await?;
    env::share_file(name, &bytes)
}

/// [`request`]'s answer as text.
#[cfg(not(feature = "mobile"))]
pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blob_link_names_its_content() {
        assert_eq!(
            blob_hash("/blobs/ab12CD?name=x.wav").as_deref(),
            Some("ab12CD")
        );
        assert_eq!(blob_hash("/blobs/ab12CD").as_deref(), Some("ab12CD"));
        // Not by content: a file read from a computer, a sidecar.
        assert_eq!(blob_hash("/fetch/space/loc?path=%2Fa"), None);
        assert_eq!(blob_hash("/blobs/"), None);
        assert_eq!(blob_hash("/blobs/../etc"), None);
    }

    #[test]
    fn a_page_keeps_its_links_and_a_phone_makes_them_whole() {
        let page = linked("/studio/set/a".to_string());
        if cfg!(feature = "mobile") {
            assert!(page.ends_with("/studio/set/a") && page.contains("://"));
        } else {
            assert_eq!(page, "/studio/set/a");
        }
        assert_eq!(linked("https://x.test/a".to_string()), "https://x.test/a");
    }

    #[test]
    fn weekdays() {
        assert_eq!(weekday(2026, 11, 22), 0); // a Sunday
        assert_eq!(weekday(1970, 1, 1), 4);
        assert_eq!(weekday(2000, 2, 29), 2);
    }
}
