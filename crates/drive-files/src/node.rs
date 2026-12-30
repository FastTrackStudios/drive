//! What the node says of itself (`GET /status`), in words: which build it
//! is, and whether it reaches what it needs (drive#257).

use serde_json::Value;

/// A node's state in one line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub text: String,
    /// It has its store and its files, and room for more.
    pub well: bool,
}

/// The answer's JSON, also that of a node that is not well (503). `size`
/// writes a number of bytes.
pub fn said(v: &Value, size: impl Fn(u64) -> String) -> Said {
    let is_open = v["store"]["reachable"] == true;
    let has_files = v["blob_dir_reachable"] != false;
    let free = v["blob_free_bytes"].as_u64();
    let mut parts = vec![build(v)];
    parts.push(match v["store"]["bytes"].as_u64() {
        _ if !is_open => "its store does not open".into(),
        Some(n) => format!("store {}", size(n)),
        None => "store open".into(),
    });
    if !has_files {
        parts.push("its files are not there".into());
    }
    if let Some(n) = free {
        parts.push(format!("{} free", size(n)));
    }
    match v["relay"]["connected"].as_bool() {
        Some(true) => parts.push("relay connected".into()),
        Some(false) => parts.push("relay not connected".into()),
        None => {}
    }
    match v["agents"].as_array().map(Vec::len) {
        Some(1) => parts.push("1 device connected".into()),
        Some(n) => parts.push(format!("{n} devices connected")),
        None => {}
    }
    Said {
        text: parts.join(" · "),
        well: is_open && has_files && free != Some(0),
    }
}

fn build(v: &Value) -> String {
    let version = v["version"].as_str().unwrap_or("an older version");
    match v["protocol"].as_u64() {
        Some(p) => format!("{version} · protocol {p}"),
        None => version.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn words(v: &Value) -> Said {
        said(v, |n| format!("{n} B"))
    }

    #[test]
    fn a_node_says_its_build_and_what_it_reaches() {
        let mut v = json!({
            "version": "26.12.1", "protocol": 4,
            "store": { "reachable": true, "bytes": 2048 },
            "blob_dir_reachable": true, "blob_free_bytes": 1024,
            "relay": { "url": "https://relay.example.com", "connected": false },
            "agents": [{ "device": "a" }]
        });
        let node = words(&v);
        assert!(node.well, "it is there, relay or not");
        assert_eq!(
            node.text,
            "26.12.1 · protocol 4 · store 2048 B · 1024 B free · \
             relay not connected · 1 device connected"
        );
        v["blob_free_bytes"] = json!(0);
        assert!(!words(&v).well);
    }

    #[test]
    fn a_node_without_its_store_or_files_is_not_well() {
        let node = words(&json!({
            "version": "26.12.1",
            "store": { "reachable": false, "bytes": null },
            "blob_dir_reachable": false, "blob_free_bytes": null
        }));
        assert!(!node.well);
        assert_eq!(
            node.text,
            "26.12.1 · its store does not open · its files are not there"
        );
    }
}
