//! The Drive's files in any app: "Open from Drive", "Save to Drive", where
//! the open file is saved, and a file on its way here.
//!
//! ```ignore
//! if opening() {
//!     OpenDialog {
//!         kinds: vec!["audio".into()],
//!         on_pick: move |files: Vec<Picked>| { opening.set(false); load(&files[0].target) },
//!         on_close: move |()| opening.set(false),
//!     }
//! }
//! ```
//!
//! The dialogs read the org's file tree and its registry through
//! [`crate::use_doc`], so they are live and work offline like any document,
//! and need a [`crate::DriveProvider`] above them. They answer with
//! targets, not bytes: an app opens and saves those through the Drive on
//! this computer (`drive-local`), or where none runs, in a browser or on a
//! phone, through its node ([`use_node_files`]).

mod look;
mod model;
mod node;
mod open;
mod row;
mod save;
mod sheet;
mod status;

pub use node::{NodeFiles, use_node_files};
pub use open::{OpenDialog, OpenDialogProps};
pub use save::{SaveDialog, SaveDialogProps};
pub use status::{FetchProgress, FetchProgressProps, SaveState, SaveStatus, SaveStatusProps};

/// What a person picked.
#[derive(Clone, Debug, PartialEq)]
pub struct Picked {
    /// `file:<tree id>`: what to open.
    pub target: String,
    /// Its id in the file tree.
    pub id: String,
    /// From the Drive's top.
    pub path: String,
    pub name: String,
    pub size: u64,
    /// Its content's hash.
    pub hash: String,
    /// This computer has its bytes.
    pub here: bool,
}

/// Where to save.
#[derive(Clone, Debug, PartialEq)]
pub struct SaveTo {
    /// `drive:Folder/name.ext`: what to save to.
    pub target: String,
    /// The folder, from the Drive's top (empty: the top itself).
    pub folder: String,
    pub name: String,
    /// The file this replaces, when one has the name.
    pub replaces: Option<Picked>,
}
