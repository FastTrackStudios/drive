//! Reading files while they are on their way (a song's tracks on another
//! computer): what to bring, in the order it is needed, and how far it is.

use serde::{Deserialize, Serialize};

use super::{LocalFile, is_false};

/// The bytes an arriving file's map speaks of: one byte of the map per
/// this many of the file.
pub const CHUNK: u64 = 64 << 10;

/// The chunks of a file of `size` bytes.
pub fn chunks(size: u64) -> u64 {
    size.div_ceil(CHUNK)
}

/// Files to read while they arrive.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Streaming {
    pub targets: Vec<String>,
    /// When their bytes are needed. Empty: every file from its front,
    /// all of them together. Give it later with `stream_plan`, once the
    /// files' headers are read (they come first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Part>,
    /// Where on the timeline it starts, in ms.
    #[serde(default)]
    pub at_ms: u64,
    /// Only what the parts name; the rest of each file does not come.
    #[serde(default, skip_serializing_if = "is_false")]
    pub parts_only: bool,
}

/// Bytes `start..end` of a file, played from `at_ms` on for `len_ms` (a
/// clip on the timeline).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Part {
    /// Its place in the stream's targets.
    pub file: u32,
    pub start: u64,
    pub end: u64,
    pub at_ms: u64,
    pub len_ms: u64,
}

/// A stream's answer: its id (the request's) and its files, in order.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Streams {
    pub stream: u64,
    pub files: Vec<StreamFile>,
}

/// One file of a stream.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamFile {
    pub target: String,
    /// The file. When it has a map, it is of its full size already and
    /// has holes where nothing came yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<LocalFile>,
    /// A file with a byte per [`CHUNK`]: 0, not here; else here. None: all
    /// of it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map: Option<std::path::PathBuf>,
    /// The computer it comes from, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A file of a stream that cannot be had, and why.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileFailed {
    pub file: u32,
    pub error: String,
}

/// How a stream is going, several times a second while it moves.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamProgress {
    pub stream: u64,
    pub files: u64,
    /// Files wholly here.
    pub files_done: u64,
    pub bytes: u64,
    pub bytes_done: u64,
    /// Bytes per second just now.
    pub rate: u64,
    /// Where it plays (as last told).
    pub at_ms: u64,
    /// The id of the last request (`stream_plan`, `stream_at`) this knows
    /// of: news from before it says nothing of what was asked since.
    #[serde(default)]
    pub told: u64,
    /// From there, this much can be played with what is here.
    pub ready_ms: u64,
    /// Started after this long, it plays to its end without running dry at
    /// the rate of now. 0: start. None: not known yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// Files that will not come (they are gone, or changed since): the song
    /// plays without them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<FileFailed>,
    /// Why nothing comes (its computer went off); it goes on by itself
    /// when it can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// All of it is here.
    #[serde(default, skip_serializing_if = "is_false")]
    pub done: bool,
}
