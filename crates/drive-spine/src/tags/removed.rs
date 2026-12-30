//! A deleted tag, kept whole, so an Undo puts it back as it was: its name,
//! color and other names, the tags under it, and everything it was on with
//! who put it there and when.

use loro::{LoroDoc, LoroMap, LoroValue};

use super::{Result, child, delete, tags_map, targets_map};

/// What went when a tag was deleted ([`take_away`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Removed {
    id: String,
    /// All that was written about the tag.
    tag: LoroValue,
    /// The tags it was a parent of.
    children: Vec<String>,
    /// The things it was on, by key, and how (who, when).
    on: Vec<(String, LoroValue)>,
}

/// What `m` holds under `k`, down to its last value.
fn whole(m: &LoroMap, k: &str) -> Option<LoroValue> {
    m.get(k).map(|v| v.get_deep_value())
}

/// Write `v` under `k`, maps as maps, over what is there.
fn put(m: &LoroMap, k: &str, v: &LoroValue) -> Result<()> {
    if let LoroValue::Map(inner) = v {
        let map = m.ensure_mergeable_map(k)?;
        for (k, v) in inner.iter() {
            put(&map, k, v)?;
        }
    } else {
        m.insert(k, v.clone())?;
    }
    Ok(())
}

/// [`delete`] a tag, and keep what it takes to put it back.
pub fn take_away(doc: &LoroDoc, id: &str) -> Result<Removed> {
    let map = tags_map(doc);
    let targets = targets_map(doc);
    let removed = Removed {
        id: id.to_string(),
        tag: whole(&map, id).unwrap_or(LoroValue::Null),
        children: map
            .keys()
            .filter(|k| {
                child(&map, k)
                    .and_then(|m| child(&m, "parents"))
                    .is_some_and(|p| p.get(id).is_some())
            })
            .map(|k| k.to_string())
            .collect(),
        on: targets
            .keys()
            .filter_map(|k| {
                let tags = child(&targets, &k).and_then(|t| child(&t, "tags"))?;
                Some((k.to_string(), whole(&tags, id)?))
            })
            .collect(),
    };
    delete(doc, id)?;
    Ok(removed)
}

impl Removed {
    /// Put the tag back where it was. What others changed meanwhile stays.
    pub fn put_back(&self, doc: &LoroDoc) -> Result<()> {
        let map = tags_map(doc);
        put(&map, &self.id, &self.tag)?;
        for k in &self.children {
            if let Some(m) = child(&map, k) {
                m.ensure_mergeable_map("parents")?.insert(&self.id, true)?;
            }
        }
        let targets = targets_map(doc);
        for (k, how) in &self.on {
            let tags = targets
                .ensure_mergeable_map(k)?
                .ensure_mergeable_map("tags")?;
            put(&tags, &self.id, how)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;

    fn new(d: &LoroDoc, name: &str, parents: &[String]) -> String {
        let t = NewTag {
            name,
            parents,
            color: Color::Teal,
            ..NewTag::default()
        };
        create(d, t, "mia@example.com", 1_000).unwrap()
    }

    /// Everything the library says, in one comparable piece.
    fn all(d: &LoroDoc) -> (Vec<Tag>, Vec<(String, OnTarget)>) {
        let lib = Library::load(d);
        let mut on: Vec<(String, OnTarget)> =
            lib.targets().map(|(t, on)| (t.key(), on.clone())).collect();
        on.sort_by(|a, b| a.0.cmp(&b.0));
        (lib.all().into_iter().cloned().collect(), on)
    }

    #[test]
    fn a_deleted_tag_comes_back_as_it_was() {
        let d = LoroDoc::new();
        let status = new(&d, "Status", &[]);
        let review = new(&d, "Needs review", std::slice::from_ref(&status));
        let soon = new(&d, "This week", std::slice::from_ref(&review));
        let other = new(&d, "Lisbon", &[]);
        add_alias(&d, &review, "todo").unwrap();
        set_shorthand(&d, &review, "nr").unwrap();
        let song = Target::Content("a".repeat(64));
        let album = Target::Project("p1".into());
        tag(&d, &song, &review, "mia@example.com", 2_000).unwrap();
        tag(&d, &song, &other, "mia@example.com", 2_500).unwrap();
        tag(&d, &album, &review, "noor@example.com", 3_000).unwrap();
        d.commit();
        let before = all(&d);

        let removed = take_away(&d, &review).unwrap();
        d.commit();
        let lib = Library::load(&d);
        assert!(lib.get(&review).is_none());
        assert_eq!(lib.on(&song).tag_ids(), std::slice::from_ref(&other));
        assert!(lib.get(&soon).unwrap().parents.is_empty());

        removed.put_back(&d).unwrap();
        d.commit();
        assert_eq!(all(&d), before);
    }

    #[test]
    fn what_changed_meanwhile_stays() {
        let d = LoroDoc::new();
        let gone = new(&d, "Lisbon", &[]);
        let kept = new(&d, "Harbour", &[]);
        let photo = Target::Content("b".repeat(64));
        tag(&d, &photo, &gone, "mia@example.com", 2_000).unwrap();
        d.commit();
        let removed = take_away(&d, &gone).unwrap();
        tag(&d, &photo, &kept, "noor@example.com", 4_000).unwrap();
        rename(&d, &kept, "The harbour").unwrap();
        removed.put_back(&d).unwrap();
        d.commit();
        let lib = Library::load(&d);
        assert_eq!(lib.on(&photo).tag_ids().len(), 2);
        assert_eq!(lib.get(&kept).unwrap().name, "The harbour");
        assert_eq!(lib.get(&gone).unwrap().name, "Lisbon");
    }

    #[test]
    fn drives_own_tags_stay() {
        let d = LoroDoc::new();
        assert!(take_away(&d, ARCHIVED).is_err());
        assert!(take_away(&d, "nothing").is_err());
    }
}
