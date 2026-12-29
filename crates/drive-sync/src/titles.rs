//! What each document calls itself ([`drive_spine::schema::title`]), as
//! last read, and whoever listens for that to change. A document is read
//! for it when it is saved, or once in the background when somebody asks
//! ([`crate::Rooms::titles`]), so an ask never waits for a document.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use drive_proto::DocId;
use drive_spine::schema;
use loro::LoroDoc;
use tokio::sync::broadcast;

/// Documents and what they are called now (empty: they do not say).
pub type Titled = Vec<(DocId, String)>;

/// How many announcements a slow listener may fall behind.
const WAITING: usize = 256;

pub(crate) struct Titles {
    /// Every document read so far.
    known: Mutex<HashMap<DocId, String>>,
    said: broadcast::Sender<Titled>,
}

impl Default for Titles {
    fn default() -> Titles {
        Titles {
            known: Mutex::default(),
            said: broadcast::channel(WAITING).0,
        }
    }
}

/// Whether a document may have a title people gave it: Drive's own
/// (`drive:space`, notes) and the comments on something never do.
pub(crate) fn may_have_one(id: &str) -> bool {
    let name = drive_proto::org_of(id).map_or(id, |org| drive_proto::unqualify(org, id));
    !name.starts_with("drive:") && !name.starts_with("comments:")
}

impl Titles {
    fn known(&self) -> MutexGuard<'_, HashMap<DocId, String>> {
        self.known.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hear what is said from now on.
    pub fn hear(&self) -> broadcast::Receiver<Titled> {
        self.said.subscribe()
    }

    /// Whether `id` was read already.
    pub fn knows(&self, id: &str) -> bool {
        self.known().contains_key(id)
    }

    /// `doc` was read: keep what it is called, for [`Titles::say`].
    pub fn keep(&self, id: &str, doc: &LoroDoc) {
        self.known()
            .insert(id.to_string(), schema::title(doc).unwrap_or_default());
    }

    /// `doc` was saved: what it is called now, said to whoever listens when
    /// that is news.
    pub fn learn(&self, id: &str, doc: &LoroDoc) {
        if !may_have_one(id) {
            return;
        }
        let title = schema::title(doc).unwrap_or_default();
        let mut known = self.known();
        let before = known.insert(id.to_string(), title.clone());
        if before.unwrap_or_default() != title {
            self.tell(vec![(id.to_string(), title)]);
        }
    }

    /// `ids` parted into those already read, with their titles, and those
    /// still to read.
    pub fn part(&self, ids: impl IntoIterator<Item = DocId>) -> (Titled, Vec<DocId>) {
        let known = self.known();
        let mut read = Vec::new();
        let mut unread = Vec::new();
        for id in ids.into_iter().filter(|id| may_have_one(id)) {
            match known.get(&id) {
                Some(title) => read.push((id, title.clone())),
                None => unread.push(id),
            }
        }
        (read, unread)
    }

    /// Say what `ids` are called.
    pub fn say(&self, ids: &[DocId]) {
        // Held until it is said: what is said last is then the newest.
        let known = self.known();
        let titled = ids
            .iter()
            .filter_map(|id| Some((id.clone(), known.get(id)?.clone())))
            .collect();
        self.tell(titled);
    }

    fn tell(&self, titled: Titled) {
        // Nobody listening is fine.
        let _ = self.said.send(titled);
    }

    /// `id` is gone.
    pub fn forget(&self, id: &str) {
        self.known().remove(id);
    }

    /// Every document whose id starts with `prefix` is gone.
    pub fn forget_under(&self, prefix: &str) {
        self.known().retain(|id, _| !id.starts_with(prefix));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn called(title: &str) -> LoroDoc {
        let doc = LoroDoc::new();
        schema::set_title(&doc, title);
        doc
    }

    fn said(id: &str, title: &str) -> Titled {
        vec![(id.into(), title.into())]
    }

    #[test]
    fn a_title_is_said_when_it_is_news() {
        let titles = Titles::default();
        let mut heard = titles.hear();
        let id = "home/meals:plan";
        titles.learn(id, &called(""));
        assert!(heard.try_recv().is_err(), "no name is no news");
        titles.learn(id, &called("Dinner"));
        assert_eq!(heard.try_recv().unwrap(), said(id, "Dinner"));
        titles.learn(id, &called("Dinner"));
        assert!(heard.try_recv().is_err(), "the same name is no news");
        titles.learn(id, &called(""));
        assert_eq!(heard.try_recv().unwrap(), said(id, ""));

        titles.keep(id, &called("Supper"));
        assert!(heard.try_recv().is_err(), "read, not said yet");
        titles.say(&[id.into(), "home/meals:unread".into()]);
        assert_eq!(heard.try_recv().unwrap(), said(id, "Supper"));

        titles.forget_under("home/");
        assert!(!titles.knows(id));
    }

    #[test]
    fn drives_own_documents_and_comments_are_never_read() {
        let titles = Titles::default();
        let skipped = [
            "home/drive:space",
            "drive:note:1",
            "home/comments:doc:meals:plan",
        ];
        for id in skipped {
            titles.learn(id, &called("Not a title"));
            assert!(!titles.knows(id), "{id}");
        }
        let mut ids: Vec<DocId> = skipped.map(String::from).into();
        ids.push("home/meals:plan".into());
        let (read, unread) = titles.part(ids);
        assert!(read.is_empty());
        assert_eq!(unread, ["home/meals:plan"]);
    }
}
