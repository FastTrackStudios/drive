//! What a document is called where documents are listed.

use drive_proto::DocInfo;
use drive_spine::kinds::Kind;

/// What people call a listed document: the title its app gave it
/// (`drive_spine::schema::set_title`), else a name made from its id. Of a
/// kind registered by an id prefix, that is the rest of the id
/// (`studio:song:a-song`: "a song"), or the kind's own name when nothing is
/// left; of any other, the id after the app's name (`canvas:board:1`:
/// "board · 1"). The org never shows.
pub fn doc_name(kind: Option<&Kind>, info: &DocInfo) -> String {
    if !info.title.is_empty() {
        return info.title.clone();
    }
    let id: &str = match drive_proto::org_of(&info.id) {
        Some(org) => drive_proto::unqualify(org, &info.id),
        None => &info.id,
    };
    let of_kind = kind
        .filter(|k| !k.doc_prefix.is_empty())
        .and_then(|k| Some((k, id.strip_prefix(&k.doc_prefix)?)));
    match of_kind {
        Some((k, rest)) => {
            let rest = rest.replace('-', " ");
            if rest.trim().is_empty() {
                k.name.clone()
            } else {
                rest
            }
        }
        None => {
            let rest = id.split_once(':').map_or(id, |(_app, rest)| rest);
            rest.replace(':', " · ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str, title: &str) -> DocInfo {
        DocInfo {
            id: id.into(),
            title: title.into(),
            ..DocInfo::default()
        }
    }

    fn kind(name: &str, doc_prefix: &str) -> Kind {
        Kind {
            name: name.into(),
            doc_prefix: doc_prefix.into(),
            ..Kind::default()
        }
    }

    #[test]
    fn a_document_is_called_by_its_title_else_by_its_id() {
        let song = kind("Song", "studio:song:");
        let named = |id: &str, title: &str| doc_name(Some(&song), &info(id, title));
        assert_eq!(named("studio:song:x1", "A song"), "A song");
        assert_eq!(named("studio:song:a-song", ""), "a song");
        assert_eq!(named("home/studio:song:a-song", ""), "a song");
        // The prefix is taken off once, not every time it is there.
        assert_eq!(named("studio:song:studio:song:x", ""), "studio:song:x");
        // Of another kind after all.
        assert_eq!(named("studio:set:one", ""), "set · one");

        let plan = kind("Meal plan", "meals:plan");
        assert_eq!(doc_name(Some(&plan), &info("meals:plan", "")), "Meal plan");
    }

    #[test]
    fn a_document_of_no_known_kind_goes_by_its_id_after_the_app() {
        let any = kind("Document", "");
        for (id, name) in [
            ("canvas:board:1", "board · 1"),
            ("home/canvas:board", "board"),
            ("board", "board"),
        ] {
            assert_eq!(doc_name(None, &info(id, "")), name);
            assert_eq!(doc_name(Some(&any), &info(id, "")), name);
        }
    }
}
