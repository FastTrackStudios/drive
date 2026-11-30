//! A device's iroh endpoint: its key (kept in a file), how it reaches
//! others (our relay first, n0's as a fallback, or direct addresses only),
//! and finding the
//! devices nearby (mDNS). Shared by `drive-transfer` (files) and
//! `drive-sync` (documents), so a device has one identity for both.

use std::path::Path;

pub use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};

/// Our own iroh relay (FastTrackStudios/infra, `modules/services/relay.nix`).
pub const OUR_RELAY: &str = "https://relay.fasttrackstudio.app";

/// In a relay list, n0's public relays (iroh's default map, whatever this
/// iroh version names).
pub const N0_RELAYS: &str = "n0";

/// The relays when none are set: ours, then n0's as a fallback.
pub const DEFAULT_RELAYS: [&str; 2] = [OUR_RELAY, N0_RELAYS];

/// How a device's endpoint reaches others.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    /// The relays, a list separated by commas or spaces: relay URLs
    /// (`https://relay.example.com`) and `n0` for n0's public ones. None or
    /// blank: [`DEFAULT_RELAYS`]. A list replaces the default entirely.
    pub relay: Option<String>,
    /// No relay and no address lookup at all: direct addresses only (tests,
    /// and machines that only ever talk on one network).
    pub local_only: bool,
}

impl Settings {
    /// The relays this endpoint uses, in order ([`Settings::relay`]).
    pub fn relays(&self) -> Vec<String> {
        let set = relay_list(self.relay.as_deref().unwrap_or(""));
        if set.is_empty() {
            DEFAULT_RELAYS.iter().map(|r| r.to_string()).collect()
        } else {
            set
        }
    }
}

/// A relay list as written (commas or whitespace between entries).
pub fn relay_list(s: &str) -> Vec<String> {
    s.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|r| !r.is_empty())
        .map(str::to_string)
        .collect()
}

/// A relay list in a config file: one string (entries separated by
/// commas or spaces) or a list of strings, read as the list's entries.
pub fn deserialize_relays<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Relays {
        One(String),
        Many(Vec<String>),
    }
    Ok(
        match <Option<Relays> as serde::Deserialize>::deserialize(d)? {
            None => Vec::new(),
            Some(Relays::One(s)) => relay_list(&s),
            Some(Relays::Many(v)) => v.iter().flat_map(|r| relay_list(r)).collect(),
        },
    )
}

/// The relay map for a list: each URL as given, with no QUIC address
/// discovery (ours runs none: its UDP port is not open), and `n0` as
/// iroh's default map (their relays do run it).
pub fn relay_map(relays: &[String]) -> Result<iroh::RelayMap, String> {
    let map = iroh::RelayMap::empty();
    for r in relays {
        if r == N0_RELAYS {
            map.extend(&iroh::defaults::prod::default_relay_map());
        } else {
            let url: iroh::RelayUrl = r.parse().map_err(|e| format!("relay {r}: {e}"))?;
            map.insert(
                url.clone(),
                std::sync::Arc::new(iroh::RelayConfig::new(url, None)),
            );
        }
    }
    Ok(map)
}

/// This device's endpoint key, kept in `key_file` (made the first time;
/// mode 600). Its public half is the device's endpoint id.
pub fn secret_key(key_file: &Path) -> Result<iroh::SecretKey, String> {
    if let Ok(bytes) = std::fs::read(key_file)
        && let Ok(b) = <[u8; 32]>::try_from(bytes.as_slice())
    {
        return Ok(iroh::SecretKey::from_bytes(&b));
    }
    let key = iroh::SecretKey::generate();
    if let Some(dir) = key_file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    drive_local::write_private(key_file, &key.to_bytes())
        .map_err(|e| format!("{}: {e}", key_file.display()))?;
    Ok(key)
}

/// An endpoint with this key, speaking `alpns` (empty: dial only).
pub async fn endpoint(
    key: iroh::SecretKey,
    settings: &Settings,
    alpns: Vec<Vec<u8>>,
) -> Result<iroh::Endpoint, String> {
    use iroh::endpoint::presets;
    let builder = if settings.local_only {
        iroh::Endpoint::builder(presets::Minimal).relay_mode(iroh::RelayMode::Disabled)
    } else {
        iroh::Endpoint::builder(presets::N0)
            .relay_mode(iroh::RelayMode::Custom(relay_map(&settings.relays())?))
    };
    builder
        .secret_key(key)
        .alpns(alpns)
        .bind()
        .await
        .map_err(|e| format!("iroh endpoint: {e}"))
}

/// An endpoint address as text (what the agent tells the node), and back.
pub fn addr_to_string(addr: &EndpointAddr) -> String {
    serde_json::to_string(addr).expect("an address serializes")
}

pub fn addr_from_str(s: &str) -> Result<EndpointAddr, String> {
    if let Ok(a) = serde_json::from_str::<EndpointAddr>(s) {
        return Ok(a);
    }
    // A bare endpoint id: found through address lookup.
    s.parse::<EndpointId>()
        .map(EndpointAddr::new)
        .map_err(|e| format!("not an endpoint address: {e}"))
}

/// The mDNS service Drive's devices advertise under, so a scan finds only
/// them (not every iroh app on the network).
pub const MDNS_SERVICE: &str = "drive";

/// Advertise this endpoint on the local network and find the others
/// there: the returned lookup is added to the endpoint, and its
/// [`iroh_mdns_address_lookup::MdnsAddressLookup::subscribe`] says who
/// appears and goes. Needs a Tokio runtime.
pub fn mdns(
    endpoint: &iroh::Endpoint,
) -> Result<iroh_mdns_address_lookup::MdnsAddressLookup, String> {
    let mdns = iroh_mdns_address_lookup::MdnsAddressLookup::builder()
        .service_name(MDNS_SERVICE)
        .build(endpoint.id())
        .map_err(|e| format!("mdns: {e}"))?;
    endpoint
        .address_lookup()
        .map_err(|e| format!("mdns: {e}"))?
        .add(mdns.clone());
    Ok(mdns)
}

pub use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};

/// A boxed future, for [`Door`].
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// A protocol an endpoint speaks: its ALPN and its handler.
pub type Protocol = (Vec<u8>, Box<dyn iroh::protocol::DynProtocolHandler>);

/// Who may connect to an endpoint, decided per connection at the
/// handshake (drive#183): by the connection's authenticated endpoint id,
/// and possibly by asking the peer over it (its device statement).
pub trait Door: Send + Sync + 'static {
    /// Whether the peer at the other end of `conn` (accepted, or dialed,
    /// by `endpoint`) may go on.
    fn admits<'a>(
        &'a self,
        endpoint: &'a iroh::Endpoint,
        conn: &'a iroh::endpoint::Connection,
    ) -> BoxFuture<'a, bool>;

    /// Protocols the door itself speaks on the endpoint, answered before
    /// anyone is let in (the device statements' exchange).
    fn protocols(&self) -> Vec<Protocol> {
        Vec::new()
    }
}

/// A door that lets in the endpoint ids a rule names (today's check).
pub struct Allowing(pub std::sync::Arc<dyn Fn(&EndpointId) -> bool + Send + Sync>);

impl Door for Allowing {
    fn admits<'a>(
        &'a self,
        _: &'a iroh::Endpoint,
        conn: &'a iroh::endpoint::Connection,
    ) -> BoxFuture<'a, bool> {
        let ok = (self.0)(&conn.remote_id());
        Box::pin(async move { ok })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(relay: Option<&str>) -> Settings {
        Settings {
            relay: relay.map(str::to_string),
            local_only: false,
        }
    }

    #[test]
    fn ours_first_then_n0s_by_default() {
        assert_eq!(
            s(None).relays(),
            ["https://relay.fasttrackstudio.app", "n0"]
        );
        assert_eq!(s(Some(" ,")).relays(), s(None).relays());
        let map = relay_map(&s(None).relays()).unwrap();
        let ours: iroh::RelayUrl = OUR_RELAY.parse().unwrap();
        assert_eq!(
            map.get(&ours).unwrap().quic,
            None,
            "ours runs no QUIC discovery"
        );
        let n0 = iroh::defaults::prod::default_relay_map();
        assert_eq!(map.len(), 1 + n0.len());
        for url in n0.urls::<Vec<_>>() {
            assert!(map.contains(&url), "{url}");
        }
    }

    #[test]
    fn a_list_replaces_the_default() {
        let set = s(Some("https://a.example.com, https://b.example.com/\nn0"));
        assert_eq!(
            set.relays(),
            ["https://a.example.com", "https://b.example.com/", "n0"]
        );
        let only = relay_map(&s(Some("https://a.example.com")).relays()).unwrap();
        assert_eq!(only.len(), 1);
        assert!(relay_map(&s(Some("n0")).relays()).unwrap().len() > 1);
        assert!(relay_map(&["not a url".into()]).is_err());
    }
}
