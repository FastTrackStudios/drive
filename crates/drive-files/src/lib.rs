//! Drive's files.
//!
//! - [`activity`]: what happened to a project's folders, and by whom, read
//!   from the tree's own history.
//! - [`adopt`]: folders taken over in place, mapped into the Drive tree at
//!   a logical path (`drive adopt`).
//! - [`tree`]: one space's file tree, a Loro tree in the document
//!   `drive:files:<space>`: folders and files with their names, sizes,
//!   times and content hashes, never their bytes.
//! - [`blob`]: bytes by their BLAKE3 hash, in any storage OpenDAL reaches.
//! - [`hash`]: BLAKE3, sampled (to find likely duplicates fast) and full
//!   (a blob's name, checked before anything is trusted).
//! - [`index`]: a location's index (every file in a folder a device
//!   keeps, where it is), built by walking it and published as one blob.
//! - [`links`]: links out (a file, folder or project sent to someone) and
//!   what came of each.
//! - [`node`]: what the node says of itself, in words.
//! - [`projects`]: projects whose parts are folders on any computer, and
//!   what of them is kept on the node to be had from anywhere.
//! - [`protect`]: copies across every index, and policies (3-2-1).
//! - [`sites`]: static sites built from folders of the tree (their
//!   settings, last build, and what the node serves).
//! - [`search`]: search over every location's index, the same on a
//!   server and on each Drive (drive#215).
//! - [`space`]: the space's registry (`drive:space:<space>`): its devices,
//!   storages, pairing invites, and which device holds which blob.
//! - [`standing`]: whether everything that changed on a device is anywhere
//!   else yet, as that device says it.
//! - [`storage`]: a storage's full configuration, credentials included, as
//!   kept on the one device that runs it (never synced).
//! - [`versions`]: files there are two versions of.

pub mod activity;
pub mod adopt;
#[cfg(feature = "storage")]
pub mod blob;
pub mod conflicts;
pub mod hash;
#[cfg(feature = "storage")]
pub mod index;
pub mod links;
pub mod node;
pub mod placement;
pub mod projects;
pub mod protect;
pub mod rescue;
#[cfg(feature = "storage")]
pub mod room;
pub mod search;
pub mod sites;
pub mod space;
pub mod standing;
#[cfg(feature = "storage")]
pub mod storage;
pub mod trash;
pub mod tree;
pub mod versions;
pub mod working;

/// The file tree's document id for a space (a space is an org: its
/// documents are all `<space>/…`).
pub fn files_doc(space: &str) -> String {
    format!("{space}/drive:files")
}

/// The registry's document id for a space.
pub fn space_doc(space: &str) -> String {
    format!("{space}/drive:space")
}

/// Milliseconds since the Unix epoch (the browser's clock on the web,
/// where `SystemTime` is not available).
pub fn now_ms() -> i64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now() as i64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}
