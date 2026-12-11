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

/// [`request`]'s answer as text.
pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
