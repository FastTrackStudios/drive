//! What this org's working share links show of its locations. Their files
//! are hashed ahead, whatever their kind, so a first download starts at
//! once; those of a link that asks for it are kept on the server too, until
//! it runs out or is taken back ([`crate::available`]). A part another org
//! lends is not here: its files are that org's devices' to keep.

use drive_files::projects::{self, Part};
use drive_spine::kinds::Kinds;
use loro::LoroDoc;

/// The parts share links show, each with what its link says of it.
pub(crate) struct Linked(Vec<Shown>);

struct Shown {
    part: Part,
    /// The ids of the kinds the link shows; empty: every file.
    kinds: Vec<String>,
    /// Kept on the server while the link works.
    keep: bool,
}

impl Linked {
    /// What the links that work at `now` (ms since the epoch) show.
    #[cfg(test)]
    pub(crate) fn at(now: i64, space: &LoroDoc, kinds: &Kinds) -> Linked {
        Self::with_links(now, space, &LoroDoc::new(), kinds)
    }
    pub(crate) fn with_links(now: i64, space: &LoroDoc, doc: &LoroDoc, kinds: &Kinds) -> Linked {
        use drive_files::links::{self, Link, Scope, State};
        let mut links: Vec<Link> = projects::all_shares(space)
            .into_iter()
            .filter(|x| !x.expired(now))
            .map(Link::from)
            .collect();
        links.extend(links::links(doc).into_iter().filter(|l| {
            let used = if l.limit > 0 {
                links::activity(doc, &l.token).downloads
            } else {
                0
            };
            l.scope == Scope::Project && l.state(now, used) == State::Works
        }));
        let mut shown = Vec::new();
        if links.is_empty() {
            return Linked(shown);
        }
        let all = projects::projects(space);
        for link in &links {
            let ids = kinds.families(&link.kinds);
            let parts = all
                .iter()
                .filter(|p| p.id == link.project)
                .flat_map(|p| &p.parts)
                .filter(|part| part.space.is_empty() && !part.in_tree());
            for part in parts {
                shown.push(Shown {
                    part: part.clone(),
                    kinds: ids.clone(),
                    keep: link.keep,
                });
            }
        }
        Linked(shown)
    }

    /// Whether a link shows anything of a location.
    pub(crate) fn shows_some_of(&self, location: &str) -> bool {
        self.0.iter().any(|s| s.part.location == location)
    }

    /// Whether a link shows this file of a location.
    pub(crate) fn shows(&self, kinds: &Kinds, location: &str, path: &str) -> bool {
        self.0.iter().any(|s| s.has(kinds, location, path))
    }

    /// Whether a link that shows this file keeps it on the server.
    pub(crate) fn keeps(&self, kinds: &Kinds, location: &str, path: &str) -> bool {
        self.0
            .iter()
            .any(|s| s.keep && s.has(kinds, location, path))
    }
}

impl Shown {
    /// As the link's page decides it: inside the part, and of its kinds.
    fn has(&self, kinds: &Kinds, location: &str, path: &str) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        self.part.location == location
            && self.part.contains(path)
            && (self.kinds.is_empty() || self.kinds.contains(&kinds.of_file(name, false).id))
    }
}

#[cfg(test)]
mod tests;
