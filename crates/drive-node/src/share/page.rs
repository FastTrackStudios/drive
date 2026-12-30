//! The page someone sees who opens a link: one self-contained document, drawn from the same JSON
//! that `/data` answers, and the pages for a link that does not open. No sign-in, no outside
//! script, font or picture.

use std::borrow::Cow;
use std::sync::LazyLock;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use serde_json::Value;

use super::gate::Shut;

const HTML: &str = include_str!("page.html");
const CSS: &str = include_str!("page.css");
const JS: &str = include_str!("page.js");

/// The one script the page may run, named by its hash.
static ONLY_OURS: LazyLock<String> = LazyLock::new(|| {
    let hash = ring::digest::digest(&ring::digest::SHA256, JS.as_bytes());
    let hash = base64::engine::general_purpose::STANDARD.encode(hash);
    format!("'sha256-{hash}'")
});

const DOWN: &str = r#"<path d="M12 4v11m0 0l-5-5m5 5l5-5M5 20h14"/>"#;
const LOCK: &str =
    r#"<rect x="5" y="11" width="14" height="9" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/>"#;
const GONE: &str =
    r#"<path d="M9 15l6-6M8 12l-2 2a4 4 0 0 0 6 6l2-2M16 12l2-2a4 4 0 0 0-6-6l-2 2"/>"#;

/// What goes into the document's gaps; everything here is already safe to print.
struct Sheet<'a> {
    title: Cow<'a, str>,
    og_title: Cow<'a, str>,
    og_text: Cow<'a, str>,
    class: &'a str,
    script: &'a str,
    body: String,
}

/// The document with its gaps filled, in one pass: nothing that is filled in is looked at again.
fn document(sheet: &Sheet) -> String {
    let mut out = String::with_capacity(HTML.len() + CSS.len() + sheet.body.len());
    let mut rest = HTML;
    while let Some((before, after)) = rest.split_once("{{") {
        let (gap, after) = after.split_once("}}").unwrap_or((after, ""));
        out.push_str(before);
        out.push_str(match gap {
            "script-src" => sheet.script,
            "title" => &sheet.title,
            "og-title" => &sheet.og_title,
            "og-text" => &sheet.og_text,
            "css" => CSS,
            "class" => sheet.class,
            "body" => &sheet.body,
            _ => "",
        });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Text as text, inside an element or an attribute.
fn text(s: &str) -> Cow<'_, str> {
    if !s.contains(['&', '<', '>', '"', '\'']) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// One value of an address, percent-encoded.
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A size in three figures: `986 B`, `4.2 KB`, `187 MB`, `1.02 TB`.
pub(crate) fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (mut size, mut unit) = (n as f64, 0);
    while size >= 1000.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    let places = match unit {
        0 => 0,
        4 => 2,
        _ if size < 99.95 => 1,
        _ => 0,
    };
    format!("{size:.places$} {}", UNITS[unit])
}

fn said<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

/// Every file as a plain link, for a browser that runs no scripts.
fn plain(data: &Value, base: &str, files: &[&Value]) -> String {
    let get = data["download"].as_bool().unwrap_or(false);
    let mut out = format!(
        r#"<noscript><header class="top"><h1>{}</h1><p class="meta">{}</p></header>"#,
        text(said(data, "title")),
        text(&headline(files))
    );
    let count = files.iter().filter(|f| f["ok"] == true).count();
    if get && files.len() > 1 && count > 0 {
        let which = if count == files.len() {
            "all".to_owned()
        } else {
            count.to_string()
        };
        out.push_str(&format!(
            r#"<a class="big" href="{base}/zip">Download {which}</a>"#
        ));
    }
    for f in files {
        let (name, size) = (
            text(said(f, "name")),
            human(f["size"].as_u64().unwrap_or(0)),
        );
        let href = format!(
            "{base}/file?part={}&amp;path={}",
            enc(said(f, "part")),
            enc(said(f, "path"))
        );
        out.push_str(&match f["ok"].as_bool() {
            Some(true) if get => format!(r#"<p><a href="{href}">{name}</a> ({size})</p>"#),
            Some(false) => format!("<p>{name} · On a computer that’s off</p>"),
            _ => format!("<p>{name} ({size})</p>"),
        });
    }
    out.push_str("</noscript>");
    out
}

/// What is on the link, in a few words: "3 files, 84 MB".
fn headline(files: &[&Value]) -> String {
    let size = human(files.iter().filter_map(|f| f["size"].as_u64()).sum());
    match files.len() {
        1 => size,
        n => format!("{n} files, {size}"),
    }
}

/// The page of a link that opens. `data` is what `/data` answers, `base` the link's own path.
pub(crate) fn render(data: &Value, base: &str) -> String {
    let newest: Vec<&Value> = data["files"]
        .as_array()
        .map(|all| {
            all.iter()
                .filter(|f| f["latest"].as_bool().unwrap_or(true))
                .collect()
        })
        .unwrap_or_default();
    let (title, by) = (said(data, "title"), said(data, "by"));
    let og_title = match by {
        "" => title.to_owned(),
        by => format!("{by} sent you {title}"),
    };
    // Inside a script element only `<` can end it.
    let json = data.to_string().replace('<', "\\u003c");
    let body = format!(
        "<div id=\"app\">{}</div>\n<script type=\"application/json\" id=\"data\">{json}</script>\n<script>{JS}</script>",
        plain(data, &text(base), &newest)
    );
    document(&Sheet {
        title: text(title),
        og_title: text(&og_title),
        og_text: text(&headline(&newest)),
        class: "",
        script: &ONLY_OURS,
        body,
    })
}

/// An answer that is a page: never kept by a cache, never inside someone else's page.
pub(crate) fn answer(status: StatusCode, html: String) -> Response {
    let mut r = (status, html).into_response();
    let h = r.headers_mut();
    for (k, v) in [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
    ] {
        h.insert(k, HeaderValue::from_static(v));
    }
    h.insert("x-robots-tag", HeaderValue::from_static("noindex"));
    r
}

fn mark(path: &str) -> String {
    format!(
        r#"<span class="mark"><svg width="28" height="28" viewBox="0 0 24 24" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">{path}</svg></span>"#
    )
}

/// The page for a link that does not open: ended, taken back, or waiting for its password.
/// `action` is where a password goes. What is on the link is not said here.
pub(crate) fn shut(s: &Shut, action: &str) -> Response {
    let (title, body) = match s {
        Shut::Locked { by, wrong, .. } => {
            let title = match by.as_str() {
                "" => "You were sent files".to_owned(),
                by => format!("{by} sent you files"),
            };
            let err = if *wrong {
                format!(r#"<p class="err" role="alert">{}</p>"#, text(&s.words()))
            } else {
                String::new()
            };
            let body = format!(
                r#"{}<h1>{}</h1><form method="post" action="{}"><div class="field"><input type="password" name="password" placeholder="Password" aria-label="Password" autocomplete="current-password" enterkeyhint="go" required autofocus></div>{err}<button class="big">Open</button></form>"#,
                mark(LOCK),
                text(&title),
                text(action)
            );
            (title, body)
        }
        Shut::Slow | Shut::Broken | Shut::Away | Shut::NoDownloads => (
            s.words(),
            format!("{}<h1>{}</h1>", mark(DOWN), text(&s.words())),
        ),
        _ => (
            s.words(),
            format!("{}<h1>{}</h1>", mark(GONE), text(&s.words())),
        ),
    };
    let html = document(&Sheet {
        title: Cow::Borrowed("Drive"),
        og_title: text(&title),
        og_text: Cow::Borrowed(""),
        class: "shut",
        script: "'none'",
        body: format!("<main id=\"app\">{body}</main>"),
    });
    answer(s.status(), html)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file(name: &str, size: u64) -> Value {
        json!({"part": "f", "path": format!("Mixes/{name}"), "name": name, "size": size, "ok": true, "latest": true})
    }

    #[test]
    fn a_partial_download_names_the_files() {
        let a = file("First", 10);
        let mut b = file("Second", 20);
        b["ok"] = json!(false);
        let data = json!({"download":true});
        let page = plain(&data, "/s/test", &[&a, &b]);
        assert!(page.contains(">Download 1</a>"));
        assert!(page.contains("Second · On a computer that’s off"));
        assert!(!plain(&data, "/s/test", &[&b, &b]).contains("/zip"));
    }

    #[test]
    fn says_who_sent_what() {
        let html = render(
            &json!({"title": "Night Drive", "by": "Sam", "download": true, "files": [file("a b.wav", 43_000_000), file("c.wav", 1_000)]}),
            "/s/band/t0k3n",
        );
        assert!(html.contains("<title>Night Drive</title>"));
        assert!(html.contains(r#"content="Sam sent you Night Drive""#));
        assert!(html.contains(r#"content="2 files, 41.0 MB""#));
        assert!(html.contains(r#"href="/s/band/t0k3n/file?part=f&amp;path=Mixes%2Fa%20b.wav""#));
        assert!(!html.contains("{{"), "every gap is filled");
    }

    #[test]
    fn names_stay_text() {
        let name = "</script><img src=x> {{css}} \"q\".wav";
        let html = render(
            &json!({"title": name, "by": "<b>", "download": true, "files": [file(name, 1)]}),
            "/s/a/b",
        );
        assert!(!html.contains("<img src=x>") && !html.contains("<b>"));
        let data = html
            .split(r#"id="data">"#)
            .nth(1)
            .and_then(|s| s.split("</script>").next())
            .expect("data");
        let back: Value = serde_json::from_str(data).expect("the JSON is whole");
        assert_eq!(back["title"], name);
    }

    #[test]
    fn runs_its_own_script_only() {
        let html = render(&json!({"title": "x", "files": []}), "/s/a/b");
        assert!(html.contains(&format!("script-src {}\"", *ONLY_OURS)));
        assert!(
            !JS.contains("</script"),
            "the script cannot end its own element"
        );
        assert!(html.ends_with("</html>\n") || html.ends_with("</html>"));
    }

    #[test]
    fn sizes_read_like_the_page_says_them() {
        let all = [
            (12, "12 B"),
            (1_800, "1.8 KB"),
            (6_086_222, "5.8 MB"),
            (84_200_000, "80.3 MB"),
            (4_200_000_000, "3.9 GB"),
            (41_300_000_000, "38.5 GB"),
        ];
        for (n, s) in all {
            assert_eq!(human(n), s);
        }
    }

    #[test]
    fn a_locked_page_asks_without_saying_what_is_inside() {
        let s = Shut::Locked {
            title: "Secret mix".into(),
            by: "Sam & Co".into(),
            wrong: true,
        };
        let r = shut(&s, "/s/band/t0k3n/unlock");
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
        let body = futures::executor::block_on(axum::body::to_bytes(r.into_body(), 1 << 20))
            .expect("a body");
        let html = String::from_utf8(body.to_vec()).expect("text");
        assert!(
            html.contains(r#"action="/s/band/t0k3n/unlock""#)
                && html.contains("Sam &amp; Co sent you files")
        );
        assert!(html.contains("That is not the password") && !html.contains("Secret mix"));
    }
}
