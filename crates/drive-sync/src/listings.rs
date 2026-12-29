//! One connection's live listings ([`drive_proto::ToNode::ListSubscribe`]):
//! the prefixes it listens to, the [`Change`]s it has yet to hear, and what
//! the documents are called, for the listings it wants that of
//! ([`drive_proto::ToNode::Titles`]). Whoever answers the connection
//! (`serve` here, a node's session) decides which documents it may see;
//! this only says which prefixes a document is under.

use std::collections::BTreeSet;

use drive_proto::{DocId, ToClient};
use tokio::sync::broadcast;

use crate::Rooms;
use crate::rooms::Change;
use crate::titles::Titled;

/// What a connection's listings heard.
#[derive(Debug, PartialEq)]
pub enum Heard {
    /// A change to what is listed.
    Change(Change),
    /// What some documents are called now, for the listings that want it.
    Titles(Titled),
    /// It fell behind and missed some: list every prefix again, and say
    /// again what is called what.
    Missed,
}

/// The prefixes a connection listens to.
#[derive(Default)]
pub struct Listings {
    prefixes: BTreeSet<String>,
    /// Those of them whose documents' titles are wanted too.
    titled: BTreeSet<String>,
    /// Open while there is a prefix: a connection that lists nothing hears
    /// nothing.
    changes: Option<broadcast::Receiver<Change>>,
    /// Open while titles are wanted.
    titles: Option<broadcast::Receiver<Titled>>,
}

impl Listings {
    /// Listen to `prefix` (again is once). Listen before listing it now:
    /// a change made between the two is then heard, never lost.
    pub fn subscribe(&mut self, rooms: &Rooms, prefix: String) {
        if self.changes.is_none() {
            self.changes = Some(rooms.changes());
        }
        self.prefixes.insert(prefix);
    }

    /// Hear what the documents under `prefix` are called too. Only for a
    /// prefix listened to (`false`: it is not, and nothing changes). As
    /// with [`Listings::subscribe`], before asking what they are called now.
    pub fn want_titles(&mut self, rooms: &Rooms, prefix: &str) -> bool {
        if !self.prefixes.contains(prefix) {
            return false;
        }
        if self.titles.is_none() {
            self.titles = Some(rooms.titled());
        }
        self.titled.insert(prefix.to_string());
        true
    }

    /// Stop listening to `prefix`.
    pub fn unsubscribe(&mut self, prefix: &str) {
        self.prefixes.remove(prefix);
        self.titled.remove(prefix);
        if self.prefixes.is_empty() {
            self.changes = None;
        }
        if self.titled.is_empty() {
            self.titles = None;
        }
    }

    /// The prefixes listened to.
    pub fn prefixes(&self) -> impl Iterator<Item = &str> {
        self.prefixes.iter().map(String::as_str)
    }

    /// Those whose documents' titles are wanted.
    pub fn titled(&self) -> impl Iterator<Item = &str> {
        self.titled.iter().map(String::as_str)
    }

    /// The next thing heard; never, while nothing is listened to. Safe to
    /// drop unfinished (in a `select!`): nothing is lost.
    pub async fn next(&mut self) -> Heard {
        tokio::select! {
            change = hear(&mut self.changes) => change.map_or(Heard::Missed, Heard::Change),
            titles = hear(&mut self.titles) => titles.map_or(Heard::Missed, Heard::Titles),
        }
    }

    /// Those of `titles` some listing wants.
    #[must_use]
    pub fn wanted(&self, mut titles: Titled) -> Titled {
        titles.retain(|(id, _)| self.titled.iter().any(|p| drive_proto::under(p, id)));
        titles
    }

    /// What to send for `titles`: one [`ToClient::Titles`] per prefix that
    /// wants any of them.
    #[must_use]
    pub fn say(&self, titles: &[(DocId, String)]) -> Vec<ToClient> {
        self.titled
            .iter()
            .filter_map(|prefix| {
                let titles: Titled = titles
                    .iter()
                    .filter(|(id, _)| drive_proto::under(prefix, id))
                    .cloned()
                    .collect();
                (!titles.is_empty()).then(|| ToClient::Titles {
                    prefix: prefix.clone(),
                    titles,
                })
            })
            .collect()
    }

    /// What to send for `change`: one [`ToClient::Listed`] per prefix it is
    /// under (none: it is not listened to).
    #[must_use]
    pub fn deltas(&self, change: &Change) -> Vec<ToClient> {
        self.prefixes
            .iter()
            .filter(|p| drive_proto::under(p, change.id()))
            .map(|prefix| {
                let (docs, removed) = match change {
                    Change::Entry(d) => (vec![d.clone()], Vec::new()),
                    Change::Gone(id) => (Vec::new(), vec![id.clone()]),
                };
                ToClient::Listed {
                    prefix: prefix.clone(),
                    docs,
                    removed,
                }
            })
            .collect()
    }
}

/// The next on `channel` (`None`: some were missed); never, while it is not
/// open.
async fn hear<T: Clone>(channel: &mut Option<broadcast::Receiver<T>>) -> Option<T> {
    let Some(rx) = channel.as_mut() else {
        return std::future::pending().await;
    };
    match rx.recv().await {
        Ok(heard) => Some(heard),
        Err(broadcast::error::RecvError::Lagged(_)) => None,
        // The rooms are gone: nothing more will be said.
        Err(broadcast::error::RecvError::Closed) => {
            *channel = None;
            std::future::pending().await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_proto::DocInfo;

    #[test]
    fn a_change_is_sent_once_for_each_prefix_it_is_under() {
        let rooms = Rooms::new(std::sync::Arc::new(crate::MemStore::default()));
        let mut l = Listings::default();
        l.subscribe(&rooms, "home/studio:".into());
        l.subscribe(&rooms, "*/studio:".into());
        l.subscribe(&rooms, "home/canvas:".into());
        let entry = Change::Entry(DocInfo {
            id: "home/studio:song:a".into(),
            peers: 1,
            ..DocInfo::default()
        });
        let prefixes: Vec<String> = l
            .deltas(&entry)
            .into_iter()
            .map(|m| match m {
                ToClient::Listed { prefix, .. } => prefix,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(prefixes, ["*/studio:", "home/studio:"]);
        assert!(l.deltas(&Change::Gone("work/canvas:x".into())).is_empty());
        l.unsubscribe("home/studio:");
        l.unsubscribe("*/studio:");
        assert!(l.deltas(&entry).is_empty());
        l.unsubscribe("home/canvas:");
        assert!(l.changes.is_none(), "nothing listened to, nothing heard");
    }

    #[test]
    fn titles_are_only_for_the_listings_that_want_them() {
        let rooms = Rooms::new(std::sync::Arc::new(crate::MemStore::default()));
        let mut l = Listings::default();
        l.subscribe(&rooms, "home/studio:".into());
        l.subscribe(&rooms, "home/canvas:".into());
        assert!(!l.want_titles(&rooms, "home/meals:"), "it does not list it");
        assert!(l.titles.is_none());
        assert!(l.want_titles(&rooms, "home/studio:"));
        let titles = l.wanted(vec![
            ("home/studio:song:a".into(), "A song".into()),
            ("home/canvas:b".into(), "A board".into()),
            ("home/meals:plan".into(), "A plan".into()),
        ]);
        assert_eq!(titles.len(), 1);
        assert_eq!(
            l.say(&titles),
            [ToClient::Titles {
                prefix: "home/studio:".into(),
                titles: vec![("home/studio:song:a".into(), "A song".into())],
            }]
        );
        l.unsubscribe("home/studio:");
        assert!(l.titles.is_none(), "no titles wanted, none heard");
        assert!(l.changes.is_some(), "still listing the other");
    }
}
