//! The node and this device's agent side by side, for `drive status`: which
//! builds they are, and whether they reach what they need.

use std::time::Duration;

use drive_files::node;
use serde_json::Value;

use crate::agent::{self, Config};
use crate::human;

/// How long the node may take to answer.
const ANSWERS: Duration = Duration::from_secs(4);

/// What the node says of itself (`GET /status`), also when it says that it
/// is not well (503). `Null`: it answers, and says nothing (an older one, or
/// one that asks for a sign-in).
///
/// # Errors
/// Why it did not answer.
pub(crate) async fn ask(cfg: &Config) -> Result<Value, String> {
    let r = agent::http_client(cfg.token.as_deref())
        .get(format!("{}/status", cfg.node_http()))
        .query(&[("space", cfg.space.as_str())])
        .timeout(ANSWERS)
        .send()
        .await
        .map_err(|_| "not reachable".to_string())?;
    let code = r.status();
    match r.json::<Value>().await {
        Ok(v) => Ok(v),
        // (A proxy in front of a node that is down.)
        Err(_) if code.is_server_error() => Err(format!("answered {code}")),
        Err(_) => Ok(Value::Null),
    }
}

/// The node in one line.
pub(crate) fn node_line(node: &Result<Value, String>) -> String {
    let text = match node {
        Err(e) => e.clone(),
        Ok(v) if v.is_null() => "answers; its version is not known".into(),
        Ok(v) => node::said(v, human).text,
    };
    format!("node   {text}")
}

/// This device's agent in one line; `None`: it does not run.
pub(crate) fn agent_line(agent: Option<&drive_local::Status>) -> String {
    let Some(st) = agent else {
        return "agent  not running".into();
    };
    if st.version.is_empty() {
        return "agent  an older version, running".into();
    }
    let node = if st.online { "" } else { "not " };
    format!(
        "agent  {} · protocol {} · {node}connected to the node",
        st.version, st.protocol
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use serde_json::json;

    fn config(node: &str) -> Config {
        serde_json::from_value(json!({
            "node": node, "space": "music", "device_id": "d", "device_name": "d"
        }))
        .unwrap()
    }

    /// A node whose `/status` answers this.
    async fn answering(code: StatusCode, body: &'static str) -> Config {
        let app = axum::Router::new().route(
            "/status",
            axum::routing::get(move || async move { (code, body) }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        config(&format!("ws://{addr}/sync"))
    }

    #[tokio::test]
    async fn a_node_that_is_not_well_still_says_why() {
        let sick = r#"{"version":"26.12.1","protocol":4,"store":{"reachable":false,"bytes":null}}"#;
        let cfg = answering(StatusCode::SERVICE_UNAVAILABLE, sick).await;
        assert_eq!(
            node_line(&ask(&cfg).await),
            "node   26.12.1 · protocol 4 · its store does not open"
        );
    }

    #[tokio::test]
    async fn a_node_that_is_down_older_or_behind_a_proxy_is_told_apart() {
        assert!(ask(&config("ws://127.0.0.1:1/sync")).await.is_err());
        let gone = answering(StatusCode::BAD_GATEWAY, "bad gateway").await;
        assert!(ask(&gone).await.is_err());
        let older = answering(StatusCode::NOT_FOUND, "").await;
        assert_eq!(ask(&older).await, Ok(Value::Null));
    }

    #[test]
    fn the_agent_says_its_build_and_whether_it_reaches_the_node() {
        assert_eq!(agent_line(None), "agent  not running");
        let mut st = drive_local::Status::default();
        assert_eq!(agent_line(Some(&st)), "agent  an older version, running");
        st.version = "26.11.9".into();
        st.protocol = 4;
        assert_eq!(
            agent_line(Some(&st)),
            "agent  26.11.9 · protocol 4 · not connected to the node"
        );
    }
}
