//! A space's registry, one document (`drive:space:<space>`):
//!
//! - `devices`: device id → its name, kind, OS, roles, who approved it (a
//!   device id, or `account:<sub>` for a device its account vouched for:
//!   [`enrol`]), and its iroh endpoint id (`iroh`);
//! - `storages`: storage id → its name, scheme, where (no credentials),
//!   and the device that runs it;
//! - `invites`: pairing code → who made it, when it expires;
//! - `holdings`: device id → blob hash → `local` or `pinned` (what each
//!   device keeps), so any app can show where a file's bytes are;
//! - `locations`: folders devices index in place (on their own disks, or
//!   in a storage they run), each with its latest index blob;
//! - `volumes`: each device's disks;
//! - `sites`: device or storage id → where it physically is (`home`,
//!   `studio`, `cloud`), for offsite copies;
//! - `policies`: protection rules (3-2-1 and the like) over locations;
//! - `devices.<id>.build_group`: which devices share kache build caches
//!   (docs/kache.md);
//! - `devices.<id>.session_ends`, `session_due`: when the device's sign-in
//!   ends and from when it renews it ([`sign_in`], docs/auth.md);
//! - `adopted`: folders taken over in place, by the logical path they
//!   show at in the Drive tree ([`crate::adopt`]);
//! - `nodes`: the iroh endpoint ids of the nodes that keep the space (a
//!   device's own endpoint is `iroh` in its `devices` entry).
//!
//! Prototype note: approval is recorded, not yet signed with device keys.

use loro::{LoroDoc, LoroMap, LoroValue, ValueOrContainer};

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub os: String,
    pub roles: Vec<String>,
    pub approved_by: String,
    pub added: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Storage {
    pub id: String,
    pub name: String,
    /// The OpenDAL scheme: `fs`, `s3`, `webdav`, …
    pub scheme: String,
    /// Where, without secrets: a path, `bucket/root`, a host.
    pub location: String,
    /// The device that runs it (holds its credentials).
    pub device: String,
    pub added: i64,
}

fn s(m: &LoroMap, k: &str) -> String {
    match m.get(k) {
        Some(ValueOrContainer::Value(LoroValue::String(v))) => v.to_string(),
        _ => String::new(),
    }
}

pub(crate) fn n(m: &LoroMap, k: &str) -> i64 {
    match m.get(k) {
        Some(ValueOrContainer::Value(LoroValue::I64(v))) => v,
        Some(ValueOrContainer::Value(LoroValue::Double(v))) => v as i64,
        _ => 0,
    }
}

fn child(m: &LoroMap, k: &str) -> Option<LoroMap> {
    match m.get(k) {
        Some(ValueOrContainer::Container(c)) => c.into_map().ok(),
        _ => None,
    }
}

fn put(m: &LoroMap, pairs: &[(&str, &str)]) -> loro::LoroResult<()> {
    for (k, v) in pairs {
        m.insert(k, *v)?;
    }
    Ok(())
}

/// A new random id (hex).
pub fn new_id() -> String {
    let mut b = [0u8; 8];
    getrandom_fill(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn getrandom_fill(buf: &mut [u8]) {
    // The OS CSPRNG (the browser's crypto.getRandomValues on the web): ids
    // and pairing codes must not be guessable.
    getrandom::fill(buf).expect("the OS random source is available");
}

// ── devices ─────────────────────────────────────────────────────────────

pub fn add_device(doc: &LoroDoc, d: &Device) -> loro::LoroResult<()> {
    let m = doc.get_map("devices").ensure_mergeable_map(&d.id)?;
    put(
        &m,
        &[
            ("id", &d.id),
            ("name", &d.name),
            ("kind", &d.kind),
            ("os", &d.os),
            ("approved_by", &d.approved_by),
        ],
    )?;
    m.insert("roles", d.roles.join(","))?;
    m.insert("added", d.added)?;
    Ok(())
}

pub fn devices(doc: &LoroDoc) -> Vec<Device> {
    let map = doc.get_map("devices");
    let mut out: Vec<Device> = map
        .keys()
        .filter_map(|k| child(&map, &k))
        .map(|m| Device {
            id: s(&m, "id"),
            name: s(&m, "name"),
            kind: s(&m, "kind"),
            os: s(&m, "os"),
            roles: s(&m, "roles")
                .split(',')
                .filter(|r| !r.is_empty())
                .map(str::to_string)
                .collect(),
            approved_by: s(&m, "approved_by"),
            added: n(&m, "added"),
        })
        .collect();
    out.sort_by_key(|d| d.added);
    out
}

/// A device's iroh endpoint (docs/transfer.md): its endpoint id, and its
/// address as it last said it (relay and direct addresses, JSON), next to
/// its entry in `devices`. Only devices with one serve files over iroh;
/// the others (agents from before) keep the node's `/fetch` path.
pub fn set_endpoint(doc: &LoroDoc, device: &str, id: &str, addr: &str) -> loro::LoroResult<()> {
    let m = doc.get_map("devices").ensure_mergeable_map(device)?;
    if s(&m, "iroh") != id {
        m.insert("iroh", id)?;
    }
    if s(&m, "iroh_addr") != addr {
        m.insert("iroh_addr", addr)?;
    }
    Ok(())
}

/// Device id → (endpoint id, address JSON), for devices that have one.
pub fn endpoints(doc: &LoroDoc) -> std::collections::HashMap<String, (String, String)> {
    let map = doc.get_map("devices");
    map.keys()
        .filter_map(|k| {
            let m = child(&map, &k)?;
            let id = s(&m, "iroh");
            (!id.is_empty()).then(|| (k.to_string(), (id, s(&m, "iroh_addr"))))
        })
        .collect()
}

/// A node that keeps this space, by its iroh endpoint id (`nodes`: id →
/// when it last said so): devices let it fetch their files.
pub fn set_node_endpoint(doc: &LoroDoc, id: &str, at: i64) -> loro::LoroResult<()> {
    doc.get_map("nodes").insert(id, at)
}

pub fn node_endpoints(doc: &LoroDoc) -> Vec<String> {
    let mut out: Vec<String> = doc.get_map("nodes").keys().map(|k| k.to_string()).collect();
    out.sort();
    out
}

/// Every endpoint id the space's devices and nodes have, less the denied
/// ones: who an agent lets in by id alone (a peer without a device
/// statement, drive#183).
pub fn allowed_endpoints(doc: &LoroDoc) -> std::collections::HashSet<String> {
    let denied = denied(doc);
    endpoints(doc)
        .into_values()
        .map(|(id, _)| id)
        .chain(node_endpoints(doc))
        .filter(|id| !denied.contains_key(id))
        .collect()
}

/// Deny a device key (a lost device, drive#183): `denied`: endpoint id →
/// `{ device, by, at }`. Its statements are refused even while valid, and
/// it is no longer let in by id. Kept: a denied key stays denied.
pub fn deny_endpoint(
    doc: &LoroDoc,
    endpoint: &str,
    device: &str,
    by: &str,
    at: i64,
) -> loro::LoroResult<()> {
    let m = doc.get_map("denied").ensure_mergeable_map(endpoint)?;
    m.insert("device", device)?;
    m.insert("by", by)?;
    m.insert("at", at)?;
    Ok(())
}

/// The denied device keys: endpoint id → the device it was.
pub fn denied(doc: &LoroDoc) -> std::collections::HashMap<String, String> {
    let map = doc.get_map("denied");
    map.keys()
        .map(|k| {
            let device = child(&map, &k).map(|m| s(&m, "device")).unwrap_or_default();
            (k.to_string(), device)
        })
        .collect()
}

/// What a device's Drive says it speaks (`capabilities`, comma separated;
/// `drive_proto::cap`), kept in the registry so a peer knows it even
/// while the device is offline. Written only when it changed (`true`).
pub fn set_capabilities(doc: &LoroDoc, device: &str, caps: &[&str]) -> loro::LoroResult<bool> {
    let m = doc.get_map("devices").ensure_mergeable_map(device)?;
    let caps = caps.join(",");
    if s(&m, "capabilities") == caps {
        return Ok(false);
    }
    m.insert("capabilities", caps)?;
    Ok(true)
}

/// Endpoint id → the capabilities its device last published.
pub fn endpoint_capabilities(doc: &LoroDoc) -> std::collections::HashMap<String, Vec<String>> {
    let map = doc.get_map("devices");
    map.keys()
        .filter_map(|k| {
            let m = child(&map, &k)?;
            let id = s(&m, "iroh");
            let caps = s(&m, "capabilities");
            (!id.is_empty()).then(|| {
                (
                    id,
                    caps.split(',')
                        .filter(|c| !c.is_empty())
                        .map(str::to_string)
                        .collect(),
                )
            })
        })
        .collect()
}

/// When `device` was last connected (`devices.<id>.seen`), written by the
/// node as it goes away, when [`is_seen_later`]. `false`: nothing was
/// written.
pub fn set_seen(doc: &LoroDoc, device: &str, at: i64) -> loro::LoroResult<bool> {
    match child(&doc.get_map("devices"), device) {
        Some(m) if is_seen_later(doc, device, at) => m.insert("seen", at).map(|()| true),
        _ => Ok(false),
    }
}

/// Whether `at` is worth writing as when `device` was last there: a minute
/// or more after what the registry says (one that comes and goes is not
/// worth an edit each time), for a device it has.
pub fn is_seen_later(doc: &LoroDoc, device: &str, at: i64) -> bool {
    child(&doc.get_map("devices"), device).is_some_and(|m| at - n(&m, "seen") >= 60_000)
}

/// Device id → when it was last known to be there: as the node said it, or
/// as the device itself did of its disks ([`report_volumes`]).
pub fn last_seen(doc: &LoroDoc) -> std::collections::HashMap<String, i64> {
    let map = doc.get_map("devices");
    let mut out: std::collections::HashMap<String, i64> = map
        .keys()
        .filter_map(|k| Some((k.to_string(), n(&child(&map, &k)?, "seen"))))
        .collect();
    for v in volumes(doc) {
        if let Some(seen) = out.get_mut(&v.device) {
            *seen = (*seen).max(v.seen);
        }
    }
    out.retain(|_, seen| *seen > 0);
    out
}

/// A device's build group (docs/kache.md): devices of one group share
/// their kache build caches (same OS and CPU, so the same keys: e.g.
/// `linux-x86_64`, `darwin-arm64`). Empty: none.
pub fn set_build_group(doc: &LoroDoc, device: &str, group: &str) -> loro::LoroResult<()> {
    let m = doc.get_map("devices").ensure_mergeable_map(device)?;
    if group.is_empty() {
        if m.get("build_group").is_some() {
            m.delete("build_group")?;
        }
    } else if s(&m, "build_group") != group {
        m.insert("build_group", group)?;
    }
    Ok(())
}

/// Device id → build group, for devices that have one.
pub fn build_groups(doc: &LoroDoc) -> std::collections::HashMap<String, String> {
    let map = doc.get_map("devices");
    map.keys()
        .filter_map(|k| {
            let g = s(&child(&map, &k)?, "build_group");
            (!g.is_empty()).then(|| (k.to_string(), g))
        })
        .collect()
}

/// A device's sign-in (ms).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    /// When it ends, or ended.
    pub ends: i64,
    /// From when on the device renews it.
    pub due: i64,
}

/// What a device says of its sign-in, while it still can: once refused, it
/// reaches no node to tell anyone. `None`: it has no sign-in. A device that
/// is not in the registry is not brought back. Written only when it changed
/// (`true`).
pub fn set_session(
    doc: &LoroDoc,
    device: &str,
    session: Option<Session>,
) -> loro::LoroResult<bool> {
    let Some(m) = child(&doc.get_map("devices"), device) else {
        return Ok(false);
    };
    if session == session_of(&m) {
        return Ok(false);
    }
    match session {
        Some(s) => {
            m.insert("session_ends", s.ends)?;
            m.insert("session_due", s.due)?;
        }
        None => {
            m.delete("session_ends")?;
            m.delete("session_due")?;
        }
    }
    Ok(true)
}

fn session_of(device: &LoroMap) -> Option<Session> {
    let (ends, due) = (n(device, "session_ends"), n(device, "session_due"));
    (ends > 0).then_some(Session { ends, due })
}

/// What is wrong with a device's sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignIn {
    /// It ended then (ms): the device is out until someone signs it in.
    Ended(i64),
    /// It ends then (ms), and the device, which is on, has not renewed it.
    Ending(i64),
}

/// How long a renewal may take (the issuer away, the device busy) before it
/// is one that does not come.
const LATE: i64 = 86_400_000;

/// What is wrong with `device`'s sign-in at `now` (ms), if anything. A
/// device that is `live` (connected now) is let in, whatever its sign-in:
/// the node's own computer needs none.
pub fn sign_in(doc: &LoroDoc, device: &str, live: bool, now: i64) -> Option<SignIn> {
    let s = session_of(&child(&doc.get_map("devices"), device)?)?;
    match (s.ends <= now, live) {
        (true, false) => Some(SignIn::Ended(s.ends)),
        (false, true) if now - s.due > LATE => Some(SignIn::Ending(s.ends)),
        _ => None,
    }
}

/// Replace a device's roles (`storage-server`, `workstation`, `client`).
pub fn set_roles(doc: &LoroDoc, device: &str, roles: &[String]) -> loro::LoroResult<()> {
    doc.get_map("devices")
        .ensure_mergeable_map(device)?
        .insert("roles", roles.join(","))?;
    Ok(())
}

/// A folder of the file tree a device is working on now (`active`:
/// device → path → true): its files are kept on that device.
pub fn set_active(doc: &LoroDoc, device: &str, path: &str, on: bool) -> loro::LoroResult<()> {
    let m = doc.get_map("active").ensure_mergeable_map(device)?;
    if on {
        m.insert(path, true)?;
    } else if m.get(path).is_some() {
        m.delete(path)?;
    }
    Ok(())
}

pub fn active(doc: &LoroDoc, device: &str) -> Vec<String> {
    let mut out: Vec<String> = child(&doc.get_map("active"), device)
        .map(|m| m.keys().map(|k| k.to_string()).collect())
        .unwrap_or_default();
    out.sort();
    out
}

/// Keep a file of the tree on a device (`pins`: device → tree id → true),
/// asked from anywhere (the Drive app): that device's agent fetches it and
/// never lets it go.
pub fn set_pin(doc: &LoroDoc, device: &str, file: &str, on: bool) -> loro::LoroResult<()> {
    let m = doc.get_map("pins").ensure_mergeable_map(device)?;
    if on {
        m.insert(file, true)?;
    } else if m.get(file).is_some() {
        m.delete(file)?;
    }
    Ok(())
}

/// The tree ids a device has been asked to keep.
pub fn pins(doc: &LoroDoc, device: &str) -> Vec<String> {
    let mut out: Vec<String> = child(&doc.get_map("pins"), device)
        .map(|m| m.keys().map(|k| k.to_string()).collect())
        .unwrap_or_default();
    out.sort();
    out
}

pub fn remove_device(doc: &LoroDoc, id: &str) -> loro::LoroResult<()> {
    doc.get_map("devices").delete(id)?;
    doc.get_map("holdings").delete(id)
}

// ── pairing ─────────────────────────────────────────────────────────────

/// A pairing code (six letters and digits, no look-alikes), valid ten
/// minutes, made by an approved device.
pub fn invite(doc: &LoroDoc, by_device: &str) -> loro::LoroResult<String> {
    const ALPHA: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut b = [0u8; 6];
    getrandom_fill(&mut b);
    let code: String = b
        .iter()
        .map(|x| ALPHA[*x as usize % ALPHA.len()] as char)
        .collect();
    let m = doc.get_map("invites").ensure_mergeable_map(&code)?;
    m.insert("by", by_device)?;
    m.insert("expires", crate::now_ms() + 10 * 60 * 1000)?;
    Ok(code)
}

/// Whether `code` is a pairing code the registry holds (made, not yet used
/// or expired away).
pub fn has_invite(doc: &LoroDoc, code: &str) -> bool {
    child(&doc.get_map("invites"), &code.trim().to_ascii_uppercase()).is_some()
}

#[derive(Debug, PartialEq)]
pub enum JoinError {
    NoSuchCode,
    Expired,
}

/// Join with a code: the new device is added, approved by whoever made
/// the code, and the code is used up.
pub fn join(doc: &LoroDoc, code: &str, mut d: Device) -> Result<Device, JoinError> {
    let code = code.trim().to_ascii_uppercase();
    let invites = doc.get_map("invites");
    let inv = child(&invites, &code).ok_or(JoinError::NoSuchCode)?;
    if n(&inv, "expires") < crate::now_ms() {
        let _ = invites.delete(&code);
        return Err(JoinError::Expired);
    }
    d.approved_by = s(&inv, "by");
    let _ = add_device(doc, &d);
    let _ = invites.delete(&code);
    Ok(d)
}

/// The registry's own rules for a device that joins because its account
/// vouched for it (no pairing code; docs/auth.md "Devices"). Whether the
/// account may vouch is decided by whoever holds the account's statement;
/// this is what the registry itself refuses and keeps.
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum EnrolError {
    /// The key is on the space's deny list (`drive device revoke`): a
    /// denied key stays denied, whoever vouches for it.
    #[error("this device's key is on the space's deny list")]
    Denied,
    #[error("the registry could not be written: {0}")]
    Write(String),
}

/// What [`enrol`] found or did.
#[derive(Debug, PartialEq)]
pub struct Enrolled {
    /// The registry's entry for this device, as it is now.
    pub device: Device,
    /// Whether anything was written (false: it was already there).
    pub changed: bool,
}

/// Add a device that joins with its account's word instead of a pairing
/// code: its entry (name, kind, OS, roles), its iroh key `endpoint`, and
/// `approved_by` (who vouched: not a device id).
///
/// A key the registry already lists is never listed twice: the same
/// device joining again changes nothing, and a key listed under another
/// device id is left to that entry. An entry of this device with no key
/// yet (made by `join --code` or `init` before its agent served files)
/// gets its key; one that is only a half-written entry (its agent
/// published an endpoint before it was joined) is completed.
///
/// # Errors
/// [`EnrolError::Denied`] when `endpoint` is on the deny list.
pub fn enrol(
    doc: &LoroDoc,
    mut d: Device,
    endpoint: &str,
    approved_by: &str,
) -> Result<Enrolled, EnrolError> {
    if denied(doc).contains_key(endpoint) {
        return Err(EnrolError::Denied);
    }
    let write = |e: loro::LoroError| EnrolError::Write(e.to_string());
    let keyed_as = endpoints(doc)
        .into_iter()
        .find(|(_, (iroh, _))| iroh == endpoint)
        .map(|(device, _)| device);
    let listed = |id: &str| {
        devices(doc)
            .into_iter()
            .find(|x| x.id == id && !x.name.is_empty())
    };
    // Listed under another device id: that entry is this key's.
    if let Some(other) = keyed_as.as_deref().filter(|id| *id != d.id) {
        let device = listed(other).unwrap_or(Device {
            id: other.to_string(),
            ..d
        });
        return Ok(Enrolled {
            device,
            changed: false,
        });
    }
    // The address its agent published for this very key stays.
    let addr = endpoints(doc)
        .remove(&d.id)
        .filter(|(iroh, _)| iroh == endpoint)
        .map(|(_, addr)| addr)
        .unwrap_or_default();
    match listed(&d.id) {
        Some(device) if keyed_as.is_some() => Ok(Enrolled {
            device,
            changed: false,
        }),
        Some(device) => {
            set_endpoint(doc, &device.id, endpoint, &addr).map_err(write)?;
            Ok(Enrolled {
                device,
                changed: true,
            })
        }
        None => {
            d.approved_by = approved_by.to_string();
            add_device(doc, &d).map_err(write)?;
            set_endpoint(doc, &d.id, endpoint, &addr).map_err(write)?;
            Ok(Enrolled {
                device: d,
                changed: true,
            })
        }
    }
}

// ── storage ─────────────────────────────────────────────────────────────

pub fn add_storage(doc: &LoroDoc, st: &Storage) -> loro::LoroResult<()> {
    let m = doc.get_map("storages").ensure_mergeable_map(&st.id)?;
    put(
        &m,
        &[
            ("id", &st.id),
            ("name", &st.name),
            ("scheme", &st.scheme),
            ("location", &st.location),
            ("device", &st.device),
        ],
    )?;
    m.insert("added", st.added)?;
    Ok(())
}

pub fn storages(doc: &LoroDoc) -> Vec<Storage> {
    let map = doc.get_map("storages");
    let mut out: Vec<Storage> = map
        .keys()
        .filter_map(|k| child(&map, &k))
        .map(|m| Storage {
            id: s(&m, "id"),
            name: s(&m, "name"),
            scheme: s(&m, "scheme"),
            location: s(&m, "location"),
            device: s(&m, "device"),
            added: n(&m, "added"),
        })
        .collect();
    out.sort_by_key(|x| x.added);
    out
}

/// A storage that serves what is kept available to anyone, fast: an R2
/// (or S3) bucket with a public URL. Agents that run it copy every
/// available file into it, and share links send people straight there.
/// `url` is the bucket's public base (`https://media.example.com`); a blob
/// is at `{url}/{blob::key(hash)}`. Empty: no longer public.
pub fn set_public(doc: &LoroDoc, storage: &str, url: &str) -> loro::LoroResult<()> {
    let m = doc.get_map("public");
    if url.is_empty() {
        if m.get(storage).is_some() {
            m.delete(storage)?;
        }
        Ok(())
    } else {
        m.insert(storage, url.trim_end_matches('/'))
    }
}

/// Public storages: storage id → public base URL.
pub fn public(doc: &LoroDoc) -> std::collections::HashMap<String, String> {
    let m = doc.get_map("public");
    m.keys()
        .filter_map(|k| match m.get(&k) {
            Some(ValueOrContainer::Value(LoroValue::String(v))) => {
                Some((k.to_string(), v.to_string()))
            }
            _ => None,
        })
        .collect()
}

pub fn remove_storage(doc: &LoroDoc, id: &str) -> loro::LoroResult<()> {
    doc.get_map("storages").delete(id)
}

// ── locations ───────────────────────────────────────────────────────────

/// A folder a device indexes in place, and its latest published index.
#[derive(Clone, Debug, PartialEq)]
pub struct Location {
    pub id: String,
    pub name: String,
    pub device: String,
    /// Its path on that device.
    pub path: String,
    /// The volume (disk) it is on: its mount point.
    pub volume: String,
    /// When set, the location is in this storage (an S3 bucket, a WebDAV
    /// share) and `path` is inside it; `device` runs that storage.
    pub storage: String,
    /// When set, this location is a storage server's mirror of that one.
    pub mirror_of: String,
    /// The latest index blob's hash (empty until the first walk).
    pub index: String,
    pub files: i64,
    pub bytes: i64,
    pub built: i64,
}

pub fn add_location(doc: &LoroDoc, l: &Location) -> loro::LoroResult<()> {
    let m = doc.get_map("locations").ensure_mergeable_map(&l.id)?;
    put(
        &m,
        &[
            ("id", &l.id),
            ("name", &l.name),
            ("device", &l.device),
            ("path", &l.path),
            ("volume", &l.volume),
            ("storage", &l.storage),
            ("mirror_of", &l.mirror_of),
        ],
    )?;
    Ok(())
}

/// Mark a location before publishing it. Index updates and renames
/// preserve this flag. The provider also checks its own local policy.
pub fn set_stay_home(doc: &LoroDoc, location: &str) -> loro::LoroResult<()> {
    let m = doc.get_map("locations").ensure_mergeable_map(location)?;
    m.insert("stay_home", true)
}

/// Original bytes from this location may only be streamed.
pub fn stays_home(doc: &LoroDoc, location: &str) -> bool {
    let mut id = location.to_owned();
    let mut seen = std::collections::HashSet::new();
    while !id.is_empty() {
        if !seen.insert(id.clone()) {
            return true; // A cycle has no trustworthy origin.
        }
        let Some(m) = location_map(doc, &id) else {
            return false; // Ordinary mirrors can outlive their source.
        };
        if m.get("stay_home")
            .and_then(|v| v.into_value().ok())
            .is_some_and(|v| matches!(v, loro::LoroValue::Bool(true)))
        {
            return true;
        }
        id = s(&m, "mirror_of");
    }
    false
}

/// Record a location's new index. A location no longer in the registry
/// (removed while it was indexed) is left out, not brought back empty.
pub fn set_index(
    doc: &LoroDoc,
    location: &str,
    hash: &str,
    files: i64,
    bytes: i64,
) -> loro::LoroResult<()> {
    let Some(m) = location_map(doc, location) else {
        return Ok(());
    };
    m.insert("index", hash)?;
    m.insert("files", files)?;
    m.insert("bytes", bytes)?;
    m.insert("built", crate::now_ms())?;
    Ok(())
}

/// Pause or resume a location: a paused one keeps its last index (still
/// searchable, still listed) but is never walked or watched again until
/// resumed. Nothing about its files changes either way.
pub fn set_paused(doc: &LoroDoc, location: &str, paused: bool) -> loro::LoroResult<()> {
    let m = doc.get_map("locations").ensure_mergeable_map(location)?;
    m.insert("paused", paused)
}

/// Whether a location is paused (see [`set_paused`]).
pub fn is_paused(doc: &LoroDoc, location: &str) -> bool {
    child(&doc.get_map("locations"), location)
        .and_then(|m| m.get("paused"))
        .and_then(|v| v.into_value().ok())
        .is_some_and(|v| matches!(v, loro::LoroValue::Bool(true)))
}

/// A location's own map in the registry; `None` when it is not there.
pub(crate) fn location_map(doc: &LoroDoc, id: &str) -> Option<LoroMap> {
    child(&doc.get_map("locations"), id)
}

pub fn locations(doc: &LoroDoc) -> Vec<Location> {
    let map = doc.get_map("locations");
    let mut out: Vec<Location> = map
        .keys()
        .filter_map(|k| child(&map, &k))
        .map(|m| Location {
            id: s(&m, "id"),
            name: s(&m, "name"),
            device: s(&m, "device"),
            path: s(&m, "path"),
            volume: s(&m, "volume"),
            storage: s(&m, "storage"),
            mirror_of: s(&m, "mirror_of"),
            index: s(&m, "index"),
            files: n(&m, "files"),
            bytes: n(&m, "bytes"),
            built: n(&m, "built"),
        })
        .filter(|l| !l.id.is_empty())
        .collect();
    out.sort_by(|a, b| {
        (a.device.as_str(), a.name.as_str()).cmp(&(b.device.as_str(), b.name.as_str()))
    });
    out
}

/// A shared location has an availability flag instead of a device identity.
pub fn location_online(doc: &LoroDoc, location: &Location, online: &[String]) -> bool {
    if !location.device.is_empty() {
        return online.contains(&location.device);
    }
    matches!(
        child(&doc.get_map("locations"), &location.id).and_then(|m| m.get("on")),
        Some(ValueOrContainer::Value(LoroValue::Bool(true)))
    )
}

pub fn remove_location(doc: &LoroDoc, id: &str) -> loro::LoroResult<()> {
    if stays_home(doc, id) {
        for mirror in locations(doc).into_iter().filter(|l| l.mirror_of == id) {
            set_stay_home(doc, &mirror.id)?;
        }
    }
    doc.get_map("locations").delete(id)
}

// ── a location's ignores ────────────────────────────────────────────────
//
// Folders and files a location's walk leaves out, on top of the ignore
// files in the folder itself (`.gitignore`, `.ignore`, `.driveignore`) and
// the defaults (docs/files.md): gitignore lines, relative to the
// location's root, kept in the registry (`locations.<id>.ignores`:
// pattern → true, a map so two devices adding and removing at once
// merge). Set from anywhere (the app, `drive location ignore`, the MCP);
// the device that walks the location re-indexes it when they change.
// Nothing on disk is touched. Agents from before read the location as
// they always did: they read only the keys they know.

/// A pattern as kept: trimmed; `None` when it is no pattern (empty, a
/// comment, more than one line).
pub fn ignore_pattern(raw: &str) -> Option<String> {
    let p = raw.trim();
    (!p.is_empty() && !p.starts_with('#') && !p.contains(['\n', '\r'])).then(|| p.to_string())
}

/// The pattern that leaves out one folder of a location (`a/b` →
/// `/a/b/`: that folder only, not others of the same name deeper down).
pub fn folder_pattern(path: &str) -> String {
    format!("/{}/", path.trim_matches('/'))
}

/// A location's ignore patterns, sorted (empty: none, or no such location).
pub fn ignores(doc: &LoroDoc, location: &str) -> Vec<String> {
    let mut out: Vec<String> = child(&doc.get_map("locations"), location)
        .and_then(|m| child(&m, "ignores"))
        .map(|m| m.keys().map(|k| k.to_string()).collect())
        .unwrap_or_default();
    out.sort();
    out
}

/// Add (`on`) or take back one ignore pattern of a location. Returns
/// whether the list changed; a location not in the registry is left out
/// (not brought back with only its ignores).
pub fn set_ignored(
    doc: &LoroDoc,
    location: &str,
    pattern: &str,
    on: bool,
) -> loro::LoroResult<bool> {
    let Some(loc) = child(&doc.get_map("locations"), location) else {
        return Ok(false);
    };
    let Some(pattern) = ignore_pattern(pattern) else {
        return Ok(false);
    };
    let m = loc.ensure_mergeable_map("ignores")?;
    let has = m.get(&pattern).is_some();
    if on && !has {
        m.insert(&pattern, true)?;
    } else if !on && has {
        m.delete(&pattern)?;
    }
    Ok(on != has)
}

impl Location {
    /// The medium its bytes are on: the storage, or the device's disk. Two
    /// locations on one medium are one copy's worth of safety.
    pub fn medium(&self) -> String {
        if self.storage.is_empty() {
            format!("{}:{}", self.device, self.volume)
        } else {
            self.storage.clone()
        }
    }

    /// Who holds its bytes, for sites: the storage, or the device.
    pub fn holder(&self) -> &str {
        if self.storage.is_empty() {
            &self.device
        } else {
            &self.storage
        }
    }
}

// ── sites ───────────────────────────────────────────────────────────────

/// Say where a device or storage physically is.
pub fn set_site(doc: &LoroDoc, holder: &str, site: &str) -> loro::LoroResult<()> {
    doc.get_map("sites").insert(holder, site)
}

/// Every holder's site (unset holders are absent).
pub fn sites(doc: &LoroDoc) -> std::collections::HashMap<String, String> {
    let map = doc.get_map("sites");
    map.keys()
        .filter_map(|k| match map.get(&k) {
            Some(ValueOrContainer::Value(LoroValue::String(v))) => {
                Some((k.to_string(), v.to_string()))
            }
            _ => None,
        })
        .collect()
}

// ── policies ────────────────────────────────────────────────────────────

/// A protection rule: every file in `scope` (location ids; empty: every
/// location) should exist on at least `copies` media, `offsite` of them at
/// another site than the file's own. The 3-2-1 rule is copies 3 (the
/// original and two more), on 2 media, 1 offsite.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Policy {
    pub id: String,
    pub name: String,
    pub scope: Vec<String>,
    pub copies: i64,
    pub media: i64,
    pub offsite: i64,
}

pub fn set_policy(doc: &LoroDoc, p: &Policy) -> loro::LoroResult<()> {
    let m = doc.get_map("policies").ensure_mergeable_map(&p.id)?;
    put(
        &m,
        &[
            ("id", &p.id),
            ("name", &p.name),
            ("scope", &p.scope.join(",")),
        ],
    )?;
    m.insert("copies", p.copies)?;
    m.insert("media", p.media)?;
    m.insert("offsite", p.offsite)?;
    Ok(())
}

pub fn policies(doc: &LoroDoc) -> Vec<Policy> {
    let map = doc.get_map("policies");
    let mut out: Vec<Policy> = map
        .keys()
        .filter_map(|k| child(&map, &k))
        .map(|m| Policy {
            id: s(&m, "id"),
            name: s(&m, "name"),
            scope: s(&m, "scope")
                .split(',')
                .filter(|x| !x.is_empty())
                .map(str::to_string)
                .collect(),
            copies: n(&m, "copies"),
            media: n(&m, "media"),
            offsite: n(&m, "offsite"),
        })
        .filter(|p| !p.id.is_empty())
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn remove_policy(doc: &LoroDoc, id: &str) -> loro::LoroResult<()> {
    doc.get_map("policies").delete(id)
}

// ── volumes ─────────────────────────────────────────────────────────────

/// A disk a device has (its own, or one plugged in).
#[derive(Clone, Debug, PartialEq)]
pub struct Volume {
    pub device: String,
    pub name: String,
    pub mount: String,
    pub fs: String,
    pub total: i64,
    pub free: i64,
    pub removable: bool,
    /// When its device last saw it mounted.
    pub seen: i64,
}

/// A device's disks, as it sees them now; ones no longer mounted stay,
/// marked by their old `seen` (an unplugged drive keeps its files' index).
pub fn report_volumes(doc: &LoroDoc, device: &str, vols: &[Volume]) -> loro::LoroResult<()> {
    let map = doc.get_map("volumes");
    for v in vols {
        let m = map.ensure_mergeable_map(&format!("{device}:{}", v.mount))?;
        put(
            &m,
            &[
                ("device", device),
                ("name", &v.name),
                ("mount", &v.mount),
                ("fs", &v.fs),
            ],
        )?;
        m.insert("total", v.total)?;
        m.insert("free", v.free)?;
        m.insert("removable", v.removable)?;
        m.insert("seen", v.seen)?;
    }
    Ok(())
}

pub fn volumes(doc: &LoroDoc) -> Vec<Volume> {
    let map = doc.get_map("volumes");
    let mut out: Vec<Volume> = map
        .keys()
        .filter_map(|k| child(&map, &k))
        .map(|m| Volume {
            device: s(&m, "device"),
            name: s(&m, "name"),
            mount: s(&m, "mount"),
            fs: s(&m, "fs"),
            total: n(&m, "total"),
            free: n(&m, "free"),
            removable: matches!(
                m.get("removable"),
                Some(ValueOrContainer::Value(LoroValue::Bool(true)))
            ),
            seen: n(&m, "seen"),
        })
        .collect();
    out.sort_by(|a, b| {
        (a.device.as_str(), a.mount.as_str()).cmp(&(b.device.as_str(), b.mount.as_str()))
    });
    out
}

// ── holdings ────────────────────────────────────────────────────────────

/// What a device keeps, or a storage holds: `holder` → hash → state
/// (`local`, `pinned`, or for storages `stored`).
pub fn set_held(
    doc: &LoroDoc,
    holder: &str,
    hash: &str,
    state: Option<&str>,
) -> loro::LoroResult<()> {
    let m = doc.get_map("holdings").ensure_mergeable_map(holder)?;
    match state {
        Some(st) => {
            if s(&m, hash) != st {
                m.insert(hash, st)?;
            }
        }
        None => {
            if m.get(hash).is_some() {
                m.delete(hash)?;
            }
        }
    }
    Ok(())
}

/// Who holds a blob, and how: (holder, state).
pub fn holders(doc: &LoroDoc, hash: &str) -> Vec<(String, String)> {
    let map = doc.get_map("holdings");
    map.keys()
        .filter_map(|k| child(&map, &k).map(|m| (k.to_string(), s(&m, hash))))
        .filter(|(_, st)| !st.is_empty())
        .collect()
}

/// How many of `hashes` a holder has: one look each, so a folder of many
/// thousand files is counted cheaply.
pub fn count_held<'a>(
    doc: &LoroDoc,
    holder: &str,
    hashes: impl IntoIterator<Item = &'a str>,
) -> usize {
    let Some(held) = child(&doc.get_map("holdings"), holder) else {
        return 0;
    };
    let has = |hash: &&str| held.get(hash).is_some();
    hashes.into_iter().filter(has).count()
}

/// Every blob a holder has, however it holds it.
pub fn held_by(doc: &LoroDoc, holder: &str) -> Vec<String> {
    child(&doc.get_map("holdings"), holder)
        .map(|m| m.keys().map(|h| h.to_string()).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #[test]
    fn removing_the_source_preserves_only_its_own_policy() {
        for protected in [false, true] {
            let d = loro::LoroDoc::new();
            for (id, parent) in [("source", ""), ("mirror", "source"), ("other", "")] {
                let m = d.get_map("locations").ensure_mergeable_map(id).unwrap();
                m.insert("id", id).unwrap();
                m.insert("mirror_of", parent).unwrap();
            }
            if protected {
                super::set_stay_home(&d, "source").unwrap();
            }
            super::remove_location(&d, "source").unwrap();
            assert_eq!(super::stays_home(&d, "mirror"), protected);
            assert!(!super::stays_home(&d, "other"));
        }
    }

    #[test]
    fn mirrors_follow_the_origin_and_stop_at_cycles() {
        let d = loro::LoroDoc::new();
        let mirror = |id: &str, parent: &str| {
            d.get_map("locations")
                .ensure_mergeable_map(id)
                .unwrap()
                .insert("mirror_of", parent)
                .unwrap();
        };
        mirror("a", "b");
        mirror("b", "c");
        mirror("c", "");
        assert!(!super::stays_home(&d, "a"));
        super::set_stay_home(&d, "c").unwrap();
        assert!(super::stays_home(&d, "a"));
        mirror("b", "a");
        assert!(super::stays_home(&d, "a"));
    }

    #[test]
    fn stream_policy_survives_index_updates() {
        let doc = loro::LoroDoc::new();
        assert!(!super::stays_home(&doc, "old"));
        super::set_stay_home(&doc, "mix").unwrap();
        super::set_index(&doc, "mix", "index", 1, 32).unwrap();
        assert!(super::stays_home(&doc, "mix"));
        assert!(!super::stays_home(&doc, "old"));
    }

    use super::*;

    fn dev(id: &str) -> Device {
        Device {
            id: id.into(),
            name: id.into(),
            kind: "laptop".into(),
            os: "linux".into(),
            roles: vec!["client".into()],
            approved_by: String::new(),
            added: crate::now_ms(),
        }
    }

    #[test]
    fn pairing_codes_and_ids_are_random() {
        let d = LoroDoc::new();
        let codes: std::collections::HashSet<String> =
            (0..64).map(|_| invite(&d, "first").unwrap()).collect();
        // 30 bits each: 64 draws colliding would mean a broken source.
        assert_eq!(codes.len(), 64);
        let ids: std::collections::HashSet<String> = (0..64).map(|_| new_id()).collect();
        assert_eq!(ids.len(), 64);
        assert!(ids.iter().all(|i| i.len() == 16));
    }

    #[test]
    fn a_device_was_last_seen_when_it_went_away_or_told_of_its_disks() {
        let d = LoroDoc::new();
        assert!(!set_seen(&d, "gone", 5_000_000).unwrap());
        assert!(devices(&d).is_empty());
        add_device(&d, &dev("a")).unwrap();
        assert!(last_seen(&d).is_empty());
        let disk = |seen| Volume {
            device: "a".into(),
            name: "root".into(),
            mount: "/".into(),
            fs: "ext4".into(),
            total: 1,
            free: 1,
            removable: false,
            seen,
        };
        report_volumes(&d, "a", &[disk(1_000_000)]).unwrap();
        assert_eq!(last_seen(&d)["a"], 1_000_000);
        assert!(set_seen(&d, "a", 5_000_000).unwrap());
        assert!(!set_seen(&d, "a", 5_030_000).unwrap(), "a moment later");
        assert_eq!(last_seen(&d)["a"], 5_000_000);
        report_volumes(&d, "a", &[disk(6_000_000)]).unwrap();
        assert_eq!(last_seen(&d)["a"], 6_000_000);
    }

    #[test]
    fn pairing_storage_and_holdings() {
        let d = LoroDoc::new();
        add_device(&d, &dev("first")).unwrap();
        let code = invite(&d, "first").unwrap();
        assert_eq!(code.len(), 6);
        let joined = join(&d, &code.to_lowercase(), dev("second")).unwrap();
        assert_eq!(joined.approved_by, "first");
        assert_eq!(devices(&d).len(), 2);
        assert_eq!(join(&d, &code, dev("third")), Err(JoinError::NoSuchCode));

        add_storage(
            &d,
            &Storage {
                id: "nas".into(),
                name: "NAS".into(),
                scheme: "fs".into(),
                location: "/mnt/nas".into(),
                device: "first".into(),
                added: 1,
            },
        )
        .unwrap();
        assert_eq!(storages(&d)[0].name, "NAS");

        let h = "b".repeat(64);
        set_held(&d, "second", &h, Some("pinned")).unwrap();
        set_held(&d, "nas", &h, Some("stored")).unwrap();
        let mut who = holders(&d, &h);
        who.sort();
        assert_eq!(
            who,
            [
                ("nas".to_string(), "stored".to_string()),
                ("second".to_string(), "pinned".to_string())
            ]
        );
        assert_eq!(
            count_held(&d, "second", [h.as_str(), "other", h.as_str()]),
            2
        );
        assert_eq!(count_held(&d, "third", [h.as_str()]), 0);
        assert_eq!(held_by(&d, "nas"), [h.clone()]);
        set_held(&d, "second", &h, None).unwrap();
        assert_eq!(holders(&d, &h).len(), 1);
        assert_eq!(count_held(&d, "second", [h.as_str()]), 0);
        assert!(held_by(&d, "second").is_empty() && held_by(&d, "gone").is_empty());
    }

    #[test]
    fn endpoints_beside_devices_and_nodes() {
        let d = LoroDoc::new();
        add_device(&d, &dev("old")).unwrap();
        add_device(&d, &dev("new")).unwrap();
        set_endpoint(&d, "new", "e1", "{}").unwrap();
        set_node_endpoint(&d, "n1", 5).unwrap();
        let e = endpoints(&d);
        assert_eq!(e.len(), 1, "a device without one is left out");
        assert_eq!(e["new"], ("e1".to_string(), "{}".to_string()));
        // The device entry itself reads as before.
        assert_eq!(devices(&d).len(), 2);
        let allowed = allowed_endpoints(&d);
        assert!(allowed.contains("e1") && allowed.contains("n1") && allowed.len() == 2);
    }

    #[test]
    fn build_groups_beside_devices() {
        let d = LoroDoc::new();
        set_endpoint(&d, "pc", "e1", "{}").unwrap();
        set_build_group(&d, "pc", "linux-x86_64").unwrap();
        set_build_group(&d, "mac", "darwin-arm64").unwrap();
        set_build_group(&d, "vps", "linux-x86_64").unwrap();
        let g = build_groups(&d);
        assert_eq!(g["pc"], "linux-x86_64");
        assert_eq!(g.len(), 3);
        set_build_group(&d, "vps", "").unwrap();
        assert!(!build_groups(&d).contains_key("vps"));
        // The endpoint stays as it was.
        assert_eq!(endpoints(&d)["pc"].0, "e1");
    }

    /// A computer whose sign-in ended while it was away is said to be
    /// signed out; a connected one never is.
    #[test]
    fn a_device_away_past_its_sign_in_is_signed_out() {
        const DAY: i64 = 86_400_000;
        let d = LoroDoc::new();
        for (added, id) in [(1, "studio"), (2, "older")] {
            add_device(&d, &Device { added, ..dev(id) }).unwrap();
        }
        let before = devices(&d);
        let end = 100 * DAY;
        let session = Some(Session {
            ends: end,
            due: end - 15 * DAY,
        });
        assert!(set_session(&d, "studio", session).unwrap());
        d.commit();
        let written = d.oplog_vv();
        assert!(!set_session(&d, "studio", session).unwrap());
        d.commit();
        assert_eq!(d.oplog_vv(), written, "nothing is written again");

        let at = |device: &str, live, now| sign_in(&d, device, live, now);
        assert_eq!(at("studio", false, end - DAY), None, "only off");
        assert_eq!(at("studio", false, end), Some(SignIn::Ended(end)));
        assert_eq!(at("studio", true, end + DAY), None, "it is let in");
        assert_eq!(at("studio", true, end - DAY), Some(SignIn::Ending(end)));
        assert_eq!(at("studio", true, end - 15 * DAY), None, "being renewed");
        assert_eq!(at("older", false, end), None, "a Drive that says nothing");

        // The rest of the entry reads as before.
        assert_eq!(devices(&d), before);
        assert!(set_session(&d, "studio", None).unwrap());
        assert_eq!(at("studio", false, end), None);
        // One removed meanwhile stays removed.
        remove_device(&d, "older").unwrap();
        assert!(!set_session(&d, "older", session).unwrap());
        assert_eq!(devices(&d).len(), 1);
    }

    fn loc(id: &str) -> Location {
        Location {
            id: id.into(),
            name: format!("Loc {id}"),
            device: "nas".into(),
            path: "/mnt/storage/k8s".into(),
            volume: "/mnt/storage".into(),
            storage: String::new(),
            mirror_of: String::new(),
            index: String::new(),
            files: 0,
            bytes: 0,
            built: 0,
        }
    }

    #[test]
    fn a_locations_ignores_merge_and_leave_it_as_it_was() {
        let a = LoroDoc::new();
        add_location(&a, &loc("k8s")).unwrap();
        set_index(&a, "k8s", "h1", 10, 20).unwrap();
        let before = locations(&a);
        assert!(ignores(&a, "k8s").is_empty());

        assert!(set_ignored(&a, "k8s", "  hermes-hermes-backups/ ", true).unwrap());
        assert!(!set_ignored(&a, "k8s", "hermes-hermes-backups/", true).unwrap());
        assert!(!set_ignored(&a, "k8s", "# a comment", true).unwrap());
        assert!(!set_ignored(&a, "k8s", "", true).unwrap());
        assert!(!set_ignored(&a, "gone", "x/", true).unwrap());
        assert!(
            locations(&a).iter().all(|l| l.id != "gone"),
            "not brought back"
        );
        assert_eq!(ignores(&a, "k8s"), ["hermes-hermes-backups/"]);
        // The location itself reads exactly as before (what older agents see).
        assert_eq!(locations(&a), before);

        // Another device adds one while this one takes the first back: both hold.
        let b = LoroDoc::new();
        b.import(&a.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        set_ignored(&b, "k8s", &folder_pattern("cache/tmp"), true).unwrap();
        assert!(set_ignored(&a, "k8s", "hermes-hermes-backups/", false).unwrap());
        a.import(&b.export(loro::ExportMode::all_updates()).unwrap())
            .unwrap();
        assert_eq!(ignores(&a, "k8s"), ["/cache/tmp/"]);
        assert_eq!(folder_pattern("/a/b/"), "/a/b/");
    }

    /// A registry written before ignores existed reads with none; one
    /// written with them reads, at every other key, as one without.
    #[test]
    fn registries_from_before_and_after_ignores() {
        let old = LoroDoc::new();
        add_location(&old, &loc("k8s")).unwrap();
        set_paused(&old, "k8s", true).unwrap();
        let bytes = old.export(loro::ExportMode::Snapshot).unwrap();
        let now = LoroDoc::new();
        now.import(&bytes).unwrap();
        assert!(ignores(&now, "k8s").is_empty());
        set_ignored(&now, "k8s", "/hermes-hermes-backups/", true).unwrap();
        // Back to a reader that only knows the old keys.
        let back = LoroDoc::new();
        back.import(&now.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        assert_eq!(locations(&back), locations(&old));
        assert!(is_paused(&back, "k8s"));
        let raw = back.get_map("locations").get_deep_value();
        let LoroValue::Map(m) = raw else { panic!() };
        let LoroValue::Map(k) = &m["k8s"] else {
            panic!()
        };
        assert_eq!(k["path"], LoroValue::from("/mnt/storage/k8s"));
    }

    #[test]
    fn pins_asked_from_anywhere() {
        let d = LoroDoc::new();
        set_pin(&d, "laptop", "12@3", true).unwrap();
        set_pin(&d, "laptop", "7@3", true).unwrap();
        set_pin(&d, "laptop", "12@3", false).unwrap();
        assert_eq!(pins(&d, "laptop"), ["7@3"]);
        assert!(pins(&d, "nas").is_empty());
    }

    const KEY: &str = "7f3a5c1e9d2b4a6c8e0f1a3b5d7c9e2f4a6b8c0d1e3f5a7b9c1d3e5f7a9b1c3d";

    #[test]
    fn a_device_enrols_with_its_accounts_word() {
        let d = LoroDoc::new();
        add_device(&d, &dev("workstation")).unwrap();
        let got = enrol(&d, dev("vps"), KEY, "account:u-1").unwrap();
        assert!(got.changed);
        assert_eq!(got.device.approved_by, "account:u-1");
        let vps = devices(&d).into_iter().find(|x| x.id == "vps").unwrap();
        assert_eq!(vps.approved_by, "account:u-1");
        assert_eq!(vps.roles, ["client"]);
        assert_eq!(endpoints(&d)["vps"].0, KEY);
        // Approved by an account, never by a device id of the registry.
        assert!(devices(&d).iter().all(|x| x.id != vps.approved_by));
    }

    #[test]
    fn a_denied_key_does_not_enrol() {
        let d = LoroDoc::new();
        deny_endpoint(&d, KEY, "lost", "workstation", 1).unwrap();
        assert_eq!(
            enrol(&d, dev("lost"), KEY, "account:u-1"),
            Err(EnrolError::Denied)
        );
        assert!(devices(&d).is_empty());
        assert!(endpoints(&d).is_empty());
    }

    #[test]
    fn joining_again_changes_nothing() {
        let d = LoroDoc::new();
        let first = enrol(&d, dev("vps"), KEY, "account:u-1").unwrap();
        let after_first = d.oplog_vv();
        // The same device again, even under another account's word.
        let again = enrol(&d, dev("vps"), KEY, "account:u-2").unwrap();
        assert!(!again.changed);
        assert_eq!(again.device, first.device);
        assert_eq!(again.device.approved_by, "account:u-1");
        assert_eq!(d.oplog_vv(), after_first, "nothing was written");
        assert_eq!(devices(&d).len(), 1);
    }

    #[test]
    fn a_key_already_listed_is_not_listed_twice() {
        let d = LoroDoc::new();
        add_device(&d, &dev("laptop")).unwrap();
        set_endpoint(&d, "laptop", KEY, "").unwrap();
        let before = d.oplog_vv();
        // The same key, joined under a new device id.
        let got = enrol(&d, dev("fresh-id"), KEY, "account:u-1").unwrap();
        assert!(!got.changed);
        assert_eq!(got.device.id, "laptop");
        assert_eq!(devices(&d).len(), 1);
        assert_eq!(d.oplog_vv(), before);
    }

    #[test]
    fn a_device_joined_by_code_before_gets_its_key_once() {
        let d = LoroDoc::new();
        add_device(&d, &dev("vps")).unwrap();
        let got = enrol(&d, dev("vps"), KEY, "account:u-1").unwrap();
        assert!(got.changed);
        // Its entry is the one it had, approved as it was.
        assert_eq!(got.device.approved_by, "");
        assert_eq!(devices(&d).len(), 1);
        assert_eq!(endpoints(&d)["vps"].0, KEY);
    }

    #[test]
    fn an_entry_only_an_endpoint_was_published_for_is_completed() {
        let d = LoroDoc::new();
        // What a running agent writes before the device is joined.
        set_endpoint(&d, "vps", KEY, "{}").unwrap();
        assert!(devices(&d).iter().all(|x| x.name.is_empty()));
        let got = enrol(&d, dev("vps"), KEY, "account:u-1").unwrap();
        assert!(got.changed);
        let all = devices(&d);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "vps");
        assert_eq!(all[0].approved_by, "account:u-1");
        assert_eq!(endpoints(&d)["vps"], (KEY.to_string(), "{}".to_string()));
    }
}
