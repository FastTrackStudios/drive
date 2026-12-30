//! What every app document says of itself, in its `meta` map: which shape
//! it is in (`version`) and what people call it (`title`).
//!
//! Versions: an app that changes its shape can bring old documents up to
//! date the moment it opens them, once, on whichever device gets there
//! first.
//!
//! The version lives in the document's `meta` map as `version` (an integer;
//! a document that never had one is version 0). An app lists its upgrade
//! steps in order: step `i` takes a document from version `i` to `i + 1`.
//!
//! ```ignore
//! const STEPS: &[schema::Step] = &[add_pantry, split_prep_steps];
//! doc.edit(|d| schema::upgrade(d, STEPS));
//! ```
//!
//! Steps must be safe to run on two devices at once (they usually are:
//! both write the same values, and Loro keeps one). A document newer than
//! the app is left alone: [`upgrade`] says so, and the app should show it
//! read-only or ask to be updated rather than write an old shape into it.
//!
//! Titles: an app calls [`set_title`] when the person names the document,
//! and Drive shows that name wherever it lists it, instead of one made from
//! the id.
//!
//! ```ignore
//! doc.edit(|d| schema::set_title(d, "Dinner on Friday"));
//! ```

use loro::{LoroDoc, LoroValue, ValueOrContainer};

/// One upgrade: from its index's version to the next.
pub type Step = fn(&LoroDoc);

/// The document's schema version (0: never set).
pub fn version(doc: &LoroDoc) -> i64 {
    match doc.get_map("meta").get("version") {
        Some(ValueOrContainer::Value(LoroValue::I64(v))) => v,
        Some(ValueOrContainer::Value(LoroValue::Double(v))) => v as i64,
        _ => 0,
    }
}

/// What [`upgrade`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upgraded {
    /// Already current.
    Current,
    /// Brought from one version to another.
    From(i64),
    /// Written by a newer app (its version is ahead of this app's steps).
    Newer(i64),
}

/// Bring the document up to `steps.len()`, running each missing step.
pub fn upgrade(doc: &LoroDoc, steps: &[Step]) -> Upgraded {
    let target = steps.len() as i64;
    let at = version(doc);
    if at == target {
        return Upgraded::Current;
    }
    if at > target {
        return Upgraded::Newer(at);
    }
    for step in &steps[at.max(0) as usize..] {
        step(doc);
    }
    let _ = doc.get_map("meta").insert("version", target);
    Upgraded::From(at)
}

/// The most characters of a title that are kept and shown.
pub const TITLE_MAX: usize = 200;

/// `s` as a title: trimmed, and at most [`TITLE_MAX`] characters.
fn tidy(s: &str) -> String {
    let kept: String = s.trim().chars().take(TITLE_MAX).collect();
    kept.trim_end().to_string()
}

/// What the document calls itself (`None`: it does not say).
pub fn title(doc: &LoroDoc) -> Option<String> {
    match doc.get_map("meta").get("title") {
        Some(ValueOrContainer::Value(LoroValue::String(v))) => {
            Some(tidy(&v)).filter(|t| !t.is_empty())
        }
        _ => None,
    }
}

/// Name the document (empty: no name). Writes nothing when it is already
/// called that, so an app can call this whenever it saves.
pub fn set_title(doc: &LoroDoc, name: &str) {
    let name = tidy(name);
    if title(doc).unwrap_or_default() == name {
        return;
    }
    let meta = doc.get_map("meta");
    let _ = if name.is_empty() {
        meta.delete("title")
    } else {
        meta.insert("title", name)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_tidy_and_written_only_when_it_changes() {
        let d = LoroDoc::new();
        assert_eq!(title(&d), None);
        set_title(&d, "");
        d.commit();
        let new = LoroDoc::new().oplog_vv();
        assert_eq!(d.oplog_vv(), new, "still no name: nothing written");

        set_title(&d, "  Dinner on Friday \n");
        d.commit();
        assert_eq!(title(&d).as_deref(), Some("Dinner on Friday"));
        let named = d.oplog_vv();
        set_title(&d, "Dinner on Friday");
        d.commit();
        assert_eq!(d.oplog_vv(), named, "the same name writes nothing");

        set_title(&d, &"é".repeat(TITLE_MAX + 50));
        assert_eq!(title(&d).map(|t| t.chars().count()), Some(TITLE_MAX));
        // Its version is beside it, untouched.
        let _ = d.get_map("meta").insert("version", 3);
        set_title(&d, "   ");
        assert_eq!(title(&d), None, "an empty name is no name");
        assert_eq!(version(&d), 3);
    }

    #[test]
    fn a_title_somebody_else_wrote_is_read_with_care() {
        let d = LoroDoc::new();
        let meta = d.get_map("meta");
        meta.insert("title", 7).unwrap();
        assert_eq!(title(&d), None, "not text");
        meta.insert("title", " \t ").unwrap();
        assert_eq!(title(&d), None, "blank");
        meta.insert("title", format!(" {} ", "x".repeat(10_000)))
            .unwrap();
        assert_eq!(title(&d).map(|t| t.len()), Some(TITLE_MAX));
    }

    fn add_title(d: &LoroDoc) {
        let _ = d.get_map("song").insert("title", "Untitled");
    }

    fn add_key(d: &LoroDoc) {
        let _ = d.get_map("song").insert("key", "C");
    }

    #[test]
    fn upgrades_run_once_in_order() {
        let d = LoroDoc::new();
        assert_eq!(upgrade(&d, &[add_title]), Upgraded::From(0));
        assert_eq!(version(&d), 1);
        let _ = d.get_map("song").insert("title", "Amazing Grace");
        // A newer app adds a step: only that one runs.
        assert_eq!(upgrade(&d, &[add_title, add_key]), Upgraded::From(1));
        assert_eq!(
            d.get_map("song")
                .get("title")
                .and_then(|v| v.into_value().ok()),
            Some("Amazing Grace".into())
        );
        assert_eq!(upgrade(&d, &[add_title, add_key]), Upgraded::Current);
        // The old app leaves the newer document alone.
        assert_eq!(upgrade(&d, &[add_title]), Upgraded::Newer(2));
    }
}
