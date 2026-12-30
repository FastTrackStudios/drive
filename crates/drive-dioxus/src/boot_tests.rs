//! Starting a native app while the issuer or the node does not answer.

use super::*;

/// Where the app under test keeps its store.
pub(crate) const DIR: &str = "DRIVE_BOOT_TEST_DIR";

/// A node's address with nobody listening.
fn nobody() -> String {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("ws://{}/sync", port.local_addr().unwrap())
}

/// Keep a sign-in whose access token runs out at `expires_at`, from an
/// issuer that does not answer.
fn keep_sign_in(expires_at: f64) {
    let tokens = serde_json::json!({
        "issuer": drive_client::node_http(),
        "client_id": "drive",
        "access_token": "app-token",
        "refresh_token": "app-refresh-token",
        "expires_at": expires_at,
    });
    env::set("drive:auth", &tokens.to_string());
}

/// Run the ignored test `name` in a process of its own, as an app of the
/// node at `node`: the store's folder is one for the whole process.
pub(crate) fn on_its_own(name: &str, node: &str) {
    let dir = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored"])
        .env(DIR, dir.path())
        .env("DRIVE_NODE", node)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && said.contains("1 passed"),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn an_app_started_while_nobody_answers_stays_signed_in() {
    on_its_own("boot_tests::app", &nobody());
}

#[tokio::test]
#[ignore = "run by an_app_started_while_nobody_answers_stays_signed_in"]
async fn app() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    drive_client::set_data_dir(dir);
    env::set(ORG_KEY, "home");
    let opened = |token: Option<&str>, issuer: bool| Boot::Ready {
        org: "home".into(),
        token: token.map(str::to_string),
        who: if issuer { "sam@example.com" } else { "" }.into(),
        issuer,
        guessed: false,
    };

    assert_eq!(boot().await, opened(None, false), "never signed in");
    assert!(!auth::is_renewable());

    // Whoever signed in last time is still who writes here.
    let last = r#"{"org":"home","who":"sam@example.com","issuer":true}"#;
    env::set(BOOT_KEY, last);
    keep_sign_in(env::now_ms() - 1_000.0);
    assert_eq!(boot().await, opened(None, true), "the issuer is away");
    assert!(auth::is_renewable(), "the app goes on trying");

    keep_sign_in(env::now_ms() + 3_600_000.0);
    assert_eq!(
        boot().await,
        opened(Some("app-token"), true),
        "the node is away"
    );
}
