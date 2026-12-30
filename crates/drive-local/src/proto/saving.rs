//! Saving to the Drive, and where a file is saved.
//!
//! ```text
//! {"id":12,"op":"save","target":"drive:Songs/mix.wav","from":"/tmp/mix.wav","base":"…"}
//! {"id":13,"op":"keep","folder":"/home/me/Songs/New song","at":"Songs/New song"}
//! {"id":14,"op":"state","target":"drive:Songs/mix.wav","watch":true}
//! {"event":"state","watch":14,"now":{"target":"…","state":{"is":"sending"},"computers":["Studio PC"]}}
//! ```

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::is_false;

/// A file the app has written, to be saved in the Drive.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SaveAs {
    /// Where: `drive:Folder/name.ext` (made, with its folders, when it is
    /// not there), or `file:ID`.
    pub target: String,
    /// The app's file: an absolute path on this computer. It is copied,
    /// and stays where it is unless `take` is set.
    pub from: PathBuf,
    /// The hash of the version the app opened. When the Drive has another
    /// one by now, neither is lost: see [`Saved::conflict`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// The app has no more use for `from`: remove it once it is saved.
    #[serde(default, skip_serializing_if = "is_false")]
    pub take: bool,
}

/// What was saved, and where it is.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Saved {
    /// Its id in the Drive tree. None: a new file in a folder this
    /// computer keeps on its disk, which gets one when it is next synced
    /// (seconds), or a file of an adopted folder, which has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The version's full BLAKE3: the next save's [`SaveAs::base`].
    pub hash: String,
    pub size: u64,
    /// The bytes on this computer's disk. Read it; never write to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// Where it is in the Drive, from the top.
    pub drive_path: String,
    pub state: SaveState,
    /// The file was no longer the app's [`SaveAs::base`], so it was left as
    /// it is and the app's version put beside it, under this name (all of
    /// the above is about that one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<String>,
}

/// A folder of this computer's disk that is now part of the Drive, where
/// it was.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Kept {
    /// Its id in the Drive tree (none: not synced yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub path: PathBuf,
    /// Where it is in the Drive, from the top.
    pub drive_path: String,
}

/// How far a file's newest version is on its way to the Drive.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum SaveState {
    /// Only on this computer, and nothing is going to send it.
    Here,
    /// On its way to the Drive.
    Sending,
    /// The Drive has it, and so do this many computers.
    OnDrive { computers: usize },
    /// Kept here and tried again by itself: why it did not go, in a few
    /// words.
    NotSent { why: String },
    /// The newest version is on another computer, which is off or has not
    /// sent it.
    Waiting { device: String },
    /// Something a newer Drive says.
    #[serde(other)]
    Unknown,
}

/// Where a file is saved.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SaveStatus {
    /// As it was asked for.
    pub target: String,
    pub state: SaveState,
    /// The computers that have the newest version, by name, this one first.
    #[serde(default)]
    pub computers: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::super::{Event, Message, Op, Request};
    use super::*;

    #[test]
    fn saving_survives_the_wire() {
        for op in [
            Op::Save(SaveAs {
                target: "drive:Songs/mix.wav".into(),
                from: "/tmp/mix.wav".into(),
                base: Some("ab".into()),
                take: true,
            }),
            Op::Save(SaveAs {
                target: "file:1@2".into(),
                from: "/tmp/mix.wav".into(),
                ..Default::default()
            }),
            Op::Keep {
                folder: "/songs/a song".into(),
                at: "Songs/A song".into(),
            },
            Op::State {
                target: "drive:Songs/mix.wav".into(),
                watch: true,
            },
        ] {
            let req = Request { id: 77, op };
            let line = serde_json::to_string(&req).unwrap();
            assert_eq!(line.matches("\"id\"").count(), 1, "{line}");
            assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), req);
        }
        for (state, wire) in [
            (SaveState::Here, r#"{"is":"here"}"#),
            (SaveState::Sending, r#"{"is":"sending"}"#),
            (
                SaveState::OnDrive { computers: 2 },
                r#"{"is":"on_drive","computers":2}"#,
            ),
            (
                SaveState::NotSent { why: "no".into() },
                r#"{"is":"not_sent","why":"no"}"#,
            ),
            (
                SaveState::Waiting { device: "d".into() },
                r#"{"is":"waiting","device":"d"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&state).unwrap(), wire);
            assert_eq!(serde_json::from_str::<SaveState>(wire).unwrap(), state);
        }
    }

    /// A state this app has never heard of is still news it can read.
    #[test]
    fn a_newer_agents_state_does_not_break_the_app() {
        let m: Message = serde_json::from_str(
            r#"{"event":"state","watch":6,"now":{"target":"x","state":{"is":"melting","at":3},"computers":["a"]}}"#,
        )
        .unwrap();
        let Message::Event(Event::State { watch: 6, now }) = m else {
            panic!("{m:?}");
        };
        assert_eq!(now.state, SaveState::Unknown);
        assert_eq!(now.computers, ["a"]);
    }
}
