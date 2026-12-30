//! Taking something out of an org's projects (a project, one of its parts,
//! one of its share links) and putting it back exactly as it was: the same
//! ids, so what names it by them (its share links, its comments, its tags,
//! what another org lends it) is its again, and every field, those this
//! version does not know included.

use loro::{LoroDoc, LoroMap, LoroResult, LoroValue, ValueOrContainer};

use super::child;

/// What was taken out: where it was and all it held.
#[derive(Clone, Debug, PartialEq)]
pub struct Taken {
    /// The map it was in, by keys from the registry's top.
    within: Vec<String>,
    key: String,
    held: Vec<(String, Held)>,
}

#[derive(Clone, Debug, PartialEq)]
enum Held {
    Value(LoroValue),
    Map(Vec<(String, Held)>),
}

/// Delete a project. Its files stay where they are. `None`, and nothing is
/// changed, when there is none, or it holds something that could not be
/// put back.
pub fn take_project(doc: &LoroDoc, id: &str) -> Option<Taken> {
    take(doc, &["projects"], id)
}

/// Take a part out of a project; `None` as [`take_project`].
pub fn take_part(doc: &LoroDoc, project: &str, part: &str) -> Option<Taken> {
    take(doc, &["projects", project, "parts"], part)
}

/// Take a share link back: it stops working. `None` as [`take_project`].
pub fn take_share(doc: &LoroDoc, token: &str) -> Option<Taken> {
    take(doc, &["shares"], token)
}

/// Put back what was taken out. What it was in may be gone by now (a part's
/// project deleted meanwhile): then nothing is written.
pub fn put_back(doc: &LoroDoc, taken: &Taken) -> LoroResult<()> {
    let within: Vec<&str> = taken.within.iter().map(String::as_str).collect();
    match at(doc, &within) {
        Some(map) => write(&map.ensure_mergeable_map(&taken.key)?, &taken.held),
        None => Ok(()),
    }
}

fn take(doc: &LoroDoc, within: &[&str], key: &str) -> Option<Taken> {
    let map = at(doc, within)?;
    let held = hold(&child(&map, key)?)?;
    map.delete(key).ok()?;
    Some(Taken {
        within: within.iter().map(ToString::to_string).collect(),
        key: key.to_string(),
        held,
    })
}

/// The map at these keys from the registry's top, if it is there.
fn at(doc: &LoroDoc, keys: &[&str]) -> Option<LoroMap> {
    let (top, below) = keys.split_first()?;
    below
        .iter()
        .try_fold(doc.get_map(*top), |map, key| child(&map, key))
}

/// All a map holds; `None` when there is more in it than maps and values.
fn hold(map: &LoroMap) -> Option<Vec<(String, Held)>> {
    map.keys()
        .map(|key| {
            let held = match map.get(&key)? {
                ValueOrContainer::Value(v) => Held::Value(v),
                ValueOrContainer::Container(c) => Held::Map(hold(&c.into_map().ok()?)?),
            };
            Some((key.to_string(), held))
        })
        .collect()
}

fn write(map: &LoroMap, held: &[(String, Held)]) -> LoroResult<()> {
    for (key, held) in held {
        match held {
            Held::Value(v) => map.insert(key, v.clone())?,
            Held::Map(inner) => write(&map.ensure_mergeable_map(key)?, inner)?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use loro::ExportMode;

    const TOKEN: &str = "0b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f";

    /// Everything a project can have, and two fields from a later version.
    fn album(d: &LoroDoc) -> String {
        let p = add_project(d, "Paper Boats", "MusicAlbum").unwrap();
        let audio = add_part(d, &p, "Audio", "studio-music", "Paper Boats").unwrap();
        add_part_in(d, &p, "Stems", "elsewhere", "laptop", "PB/Stems").unwrap();
        set_part_available(d, &p, &audio, true).unwrap();
        link_doc(d, &p, "studio:song:harbour", true).unwrap();
        share_with_org(d, &p, "band", true).unwrap();
        add_share(d, TOKEN, &p, &["audio".to_string()], "t").unwrap();
        let m = d.get_map("projects").ensure_mergeable_map(&p).unwrap();
        m.insert("color", "teal").unwrap();
        m.ensure_mergeable_map("later")
            .unwrap()
            .insert("beats", 96.5)
            .unwrap();
        d.commit();
        p
    }

    #[test]
    fn a_deleted_project_comes_back_as_it_was() {
        let d = LoroDoc::new();
        let p = album(&d);
        add_project(&d, "Another", "Project").unwrap();
        d.commit();
        let (before, all) = (projects(&d), d.get_deep_value());

        let taken = take_project(&d, &p).unwrap();
        d.commit();
        assert_eq!(projects(&d).len(), 1);
        assert!(share(&d, TOKEN).is_none(), "its links stop with it");
        assert_eq!(take_project(&d, &p), None, "there is nothing left to take");

        put_back(&d, &taken).unwrap();
        d.commit();
        assert_eq!(projects(&d), before);
        assert_eq!(d.get_deep_value(), all, "every field, the unknown ones too");
        assert!(share(&d, TOKEN).is_some(), "and its links work again");
    }

    #[test]
    fn everyone_sees_it_go_and_come_back() {
        let (here, there) = (LoroDoc::new(), LoroDoc::new());
        let p = album(&here);
        let send = || {
            there
                .import(&here.export(ExportMode::all_updates()).unwrap())
                .unwrap();
        };
        let taken = take_project(&here, &p).unwrap();
        here.commit();
        send();
        assert!(projects(&there).is_empty());
        put_back(&here, &taken).unwrap();
        here.commit();
        send();
        assert_eq!(projects(&there), projects(&here));
        assert_eq!(projects(&there)[0].parts.len(), 2);
        // And after both have only what a snapshot keeps.
        let kept = LoroDoc::new();
        kept.import(&here.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        assert_eq!(projects(&kept), projects(&here));
    }

    #[test]
    fn a_part_and_a_link_come_back_the_same() {
        let d = LoroDoc::new();
        let p = album(&d);
        let (before, links) = (projects(&d), shares(&d, &p));
        // The last of the parts too: the project is left with none.
        let taken: Vec<Taken> = before[0]
            .parts
            .iter()
            .map(|x| take_part(&d, &p, &x.id).unwrap())
            .collect();
        assert!(projects(&d)[0].parts.is_empty());
        for t in &taken {
            put_back(&d, t).unwrap();
        }
        assert_eq!(projects(&d), before);

        let link = take_share(&d, TOKEN).unwrap();
        assert!(share(&d, TOKEN).is_none());
        put_back(&d, &link).unwrap();
        assert_eq!(shares(&d, &p), links);
    }

    #[test]
    fn a_part_does_not_bring_a_deleted_project_back() {
        let d = LoroDoc::new();
        let p = album(&d);
        let id = projects(&d)[0].parts[0].id.clone();
        let part = take_part(&d, &p, &id).unwrap();
        take_project(&d, &p).unwrap();
        put_back(&d, &part).unwrap();
        assert!(projects(&d).is_empty());
        assert_eq!(take_part(&d, &p, &id), None);
        assert_eq!(take_part(&d, "no-such-project", &id), None);
    }
}
