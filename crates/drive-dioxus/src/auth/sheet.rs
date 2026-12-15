//! A phone's sign-in: the issuer in the system's sign-in sheet, back on the
//! app's own URL scheme instead of a loopback port (the app is suspended
//! while the sheet is up, so nothing of its own could be listening).
//!
//! The scheme is the app's bundle id, declared in the app's Info.plist; the
//! issuer has `app.fasttrackstudio.drive://auth/callback` registered for the
//! client `drive`, so the system hands that URL to this app alone. The sheet
//! itself is `crate::ios`; this is the rest, over a function that shows it,
//! so it is the same code on every platform and runs under test.

use super::{Attempt, Issuer, Tokens, authorize_url, code_body, parse_callback, token_request};

/// The URL scheme the issuer sends the browser back to: the bundle id.
pub(crate) const SCHEME: &str = "app.fasttrackstudio.drive";

/// The redirect the issuer has registered for this app.
pub(crate) fn redirect_uri() -> String {
    format!("{SCHEME}://auth/callback")
}

/// What showing the sheet comes to: the URL the browser was sent back to,
/// or why not.
pub(crate) type Callback = Result<String, String>;

/// Why a sheet sign-in did not end signed in: a short name for the span,
/// and what to tell the person.
pub(crate) type Failure = (&'static str, String);

/// Sign in at `issuer`: `show` puts the authorize URL in the system's sheet
/// and tells its callback, with the URL it came back on, when it ends. The
/// code in that URL is traded for tokens, which are the caller's to keep.
///
/// # Errors
///
/// [`Failure`]: the sheet was dismissed or could not open, the issuer
/// answered another sign-in's `state`, declined, or sent no code, or it
/// refused the trade.
pub(crate) async fn sign_in(
    issuer: &Issuer,
    attempt: Attempt,
    show: impl FnOnce(&str, Box<dyn FnOnce(Callback) + Send>),
) -> Result<Tokens, Failure> {
    let redirect = redirect_uri();
    let (tell, hear) = futures_channel::oneshot::channel::<Callback>();
    show(
        &authorize_url(issuer, &redirect, &attempt),
        Box::new(move |outcome| {
            // The sheet ended after the person left the screen: nobody
            // is waiting for the answer.
            let _ = tell.send(outcome);
        }),
    );
    let callback = hear
        .await
        .map_err(|_| ("sheet", "the sign-in sheet went away".to_string()))?
        .map_err(|why| {
            (
                if why == CANCELLED {
                    "cancelled"
                } else {
                    "sheet"
                },
                why,
            )
        })?;
    let code = parse_callback(query_of(&callback), Some(&attempt.state)).map_err(|e| {
        (
            if e == super::CallbackError::Denied {
                "denied"
            } else {
                "callback"
            },
            e.to_string(),
        )
    })?;
    let body = code_body(&code, &redirect, &issuer.client_id, &attempt.verifier);
    token_request(&issuer.issuer, &issuer.client_id, &body, None)
        .await
        .map_err(|e| ("token", e.message))
}

/// What the sheet says when the person dismisses it (`crate::ios`).
pub(crate) const CANCELLED: &str = "sign-in cancelled";

/// The query of the URL the browser came back on, `?` and all (`""` with
/// none).
fn query_of(callback: &str) -> &str {
    let after_scheme = callback
        .split_once('#')
        .map_or(callback, |(before, _)| before);
    after_scheme.find('?').map_or("", |at| &after_scheme[at..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    #[test]
    fn the_redirect_is_the_one_the_issuer_registered_for_the_drive_client() {
        assert_eq!(redirect_uri(), "app.fasttrackstudio.drive://auth/callback");
    }

    #[test]
    fn the_query_is_what_follows_the_question_mark() {
        assert_eq!(
            query_of("app.fasttrackstudio.drive://auth/callback?code=a&state=b"),
            "?code=a&state=b"
        );
        assert_eq!(
            query_of("app.fasttrackstudio.drive://auth/callback?code=a#frag"),
            "?code=a"
        );
        assert_eq!(query_of("app.fasttrackstudio.drive://auth/callback"), "");
    }

    fn attempt() -> Attempt {
        Attempt::new(crate::env::random_hex32).expect("randomness")
    }

    fn param(url: &str, name: &str) -> String {
        let search = url.split_once('?').map_or("", |(_, q)| q);
        crate::env::query_param(search, name).unwrap_or_default()
    }

    /// A fake issuer's token endpoint: answers one request with tokens and
    /// hands over the request's body.
    async fn token_endpoint() -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let body = loop {
                let n = s.read(&mut chunk).await.expect("read");
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if body.len() >= len || n == 0 {
                        assert!(head.starts_with("POST /oauth2/token "), "{head}");
                        break body.to_string();
                    }
                }
            };
            let json = r#"{"access_token":"at-1","refresh_token":"rt-1","expires_in":60,"token_type":"Bearer"}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{json}",
                json.len()
            );
            s.write_all(reply.as_bytes()).await.expect("reply");
            let _ = tx.send(body);
        });
        (base, rx)
    }

    fn issuer(base: &str) -> Issuer {
        Issuer {
            issuer: base.to_string(),
            client_id: "drive".into(),
        }
    }

    #[tokio::test]
    async fn the_sheet_coming_back_signs_in() {
        let (base, body) = token_endpoint().await;
        let a = attempt();
        let verifier = a.verifier.clone();
        let shown = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen = shown.clone();
        let show = move |url: &str, done: Box<dyn FnOnce(Callback) + Send>| {
            *seen.lock().expect("not poisoned") = url.to_string();
            let state = param(url, "state");
            done(Ok(format!(
                "{SCHEME}://auth/callback?code=the-code&state={state}"
            )));
        };
        let tokens = sign_in(&issuer(&base), a, show).await.expect("signed in");
        assert_eq!(tokens.access_token, "at-1");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt-1"));
        assert_eq!(tokens.client_id, "drive");

        // The issuer is sent to the app's scheme, as the client `drive`.
        let url = shown.lock().expect("not poisoned").clone();
        assert!(
            url.starts_with(&format!("{base}/oauth2/authorize?")),
            "{url}"
        );
        assert_eq!(param(&url, "client_id"), "drive");
        assert_eq!(param(&url, "redirect_uri"), redirect_uri());
        assert_eq!(param(&url, "code_challenge_method"), "S256");

        // The trade is the code with this sign-in's redirect and verifier.
        let body = body.await.expect("the token request");
        let form = |k| crate::env::query_param(&body, k).unwrap_or_default();
        assert_eq!(form("grant_type"), "authorization_code");
        assert_eq!(form("code"), "the-code");
        assert_eq!(form("redirect_uri"), redirect_uri());
        assert_eq!(form("client_id"), "drive");
        assert_eq!(form("code_verifier"), verifier);
    }

    #[tokio::test]
    async fn a_dismissed_sheet_is_cancelled_not_failed() {
        let show = |_: &str, done: Box<dyn FnOnce(Callback) + Send>| {
            done(Err(CANCELLED.to_string()));
        };
        let err = sign_in(&issuer("http://127.0.0.1:9"), attempt(), show)
            .await
            .expect_err("cancelled");
        assert_eq!(err.0, "cancelled");
    }

    #[tokio::test]
    async fn another_sign_ins_answer_is_not_this_ones() {
        let show = |_: &str, done: Box<dyn FnOnce(Callback) + Send>| {
            done(Ok(format!(
                "{SCHEME}://auth/callback?code=theirs&state=other"
            )));
        };
        let err = sign_in(&issuer("http://127.0.0.1:9"), attempt(), show)
            .await
            .expect_err("a state that is not this sign-in's");
        assert_eq!(err.0, "callback");
    }

    #[tokio::test]
    async fn a_declined_sign_in_ends_without_a_trade() {
        let show = |url: &str, done: Box<dyn FnOnce(Callback) + Send>| {
            let state = param(url, "state");
            done(Ok(format!(
                "{SCHEME}://auth/callback?error=access_denied&state={state}"
            )));
        };
        let err = sign_in(&issuer("http://127.0.0.1:9"), attempt(), show)
            .await
            .expect_err("declined");
        assert_eq!(err.0, "denied");
    }

    #[tokio::test]
    async fn a_sheet_that_never_answers_ends_the_sign_in() {
        // The callback dropped unused: the sheet went away.
        let show = |_: &str, done: Box<dyn FnOnce(Callback) + Send>| drop(done);
        let err = sign_in(&issuer("http://127.0.0.1:9"), attempt(), show)
            .await
            .expect_err("no answer");
        assert_eq!(err.0, "sheet");
    }
}
