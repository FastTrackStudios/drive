//! Projects as documents beside the registry's old map: both read, only the
//! documents written, a project moved once, peers on either version kept
//! whole.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use loro::{ExportMode, LoroDoc, VersionVector};
use project::{App, Projects, State};
use project_document::{Handle, ProjectDocuments, ProjectSource};

use super::legacy;
use super::*;

/// A registry as a peer on the previous version leaves it: one project with
/// parts, a document and an org it is shared with, and an unrelated one.
fn old_registry() -> (LoroDoc, String, String) {
    let reg = LoroDoc::new();
    let song = legacy::add_project(&reg, "Amazing Grace", "MusicRecording").unwrap();
    let audio = legacy::add_part(&reg, &song, "Audio", "engineer", "AG").unwrap();
    legacy::add_part_in(&reg, &song, "Stems", "cody", "laptop", "AG/Stems").unwrap();
    legacy::set_part_available(&reg, &song, &audio, true).unwrap();
    legacy::link_doc(&reg, &song, "studio:song:amazing-grace", true).unwrap();
    legacy::share_with_org(&reg, &song, "band", true).unwrap();
    let other = legacy::add_project(&reg, "Beta", "Project").unwrap();
    reg.commit();
    (reg, song, other)
}

fn names(all: &[Project]) -> Vec<&str> {
    all.iter().map(|p| p.name.as_str()).collect()
}

fn docs_of(pairs: &[(&str, &LoroDoc)]) -> Docs {
    pairs
        .iter()
        .map(|(id, doc)| ((*id).to_string(), (*doc).clone()))
        .collect()
}

#[test]
fn an_old_registry_project_is_listed_and_a_document_wins_over_it() {
    let (reg, song, other) = old_registry();
    // Nothing is a document yet: the map's projects, whole.
    let all = projects(&reg, &Docs::new());
    assert_eq!(names(&all), ["Amazing Grace", "Beta"]);
    let grace = &all[0];
    assert_eq!(
        grace
            .parts
            .iter()
            .map(|p| p.label.as_str())
            .collect::<Vec<_>>(),
        ["Audio", "Stems"]
    );
    assert_eq!(
        (grace.docs.as_slice(), grace.shared_with.as_slice()),
        (
            &["studio:song:amazing-grace".to_string()][..],
            &["band".to_string()][..]
        )
    );
    assert!(grace.parts[0].available);

    // A project made as a document only (Task's, or this app's) lists with them.
    let fresh = LoroDoc::new();
    let make = new_project("Cantata", "Collection");
    act(&reg, &fresh, &make).unwrap();
    let docs = docs_of(&[(&make.project().0, &fresh)]);
    assert_eq!(
        names(&projects(&reg, &docs)),
        ["Amazing Grace", "Beta", "Cantata"]
    );

    // A document for an id that the map has too wins over the map.
    let renamed = LoroDoc::new();
    act(
        &reg,
        &renamed,
        &ProjectAction::Rename {
            id: ProjectId(other.clone()),
            name: "Gamma".into(),
        },
    )
    .unwrap();
    let docs = docs_of(&[(&other, &renamed)]);
    assert_eq!(names(&projects(&reg, &docs)), ["Amazing Grace", "Gamma"]);
    assert_eq!(song, grace.id);
}

#[test]
fn migrating_moves_a_project_once_and_leaves_the_map_as_it_was() {
    let (reg, song, other) = old_registry();
    let before = legacy::projects(&reg);
    let doc = LoroDoc::new();

    assert!(migrate(&reg, &doc, &song), "the first time it writes");
    let moved = projects(&reg, &docs_of(&[(&song, &doc)]));
    let grace = moved.iter().find(|p| p.id == song).unwrap();
    assert_eq!(
        *grace,
        before.iter().find(|p| p.id == song).unwrap().clone(),
        "nothing is lost on the way"
    );

    // Idempotent: again changes nothing, and no operation is added to the document.
    let version = doc.oplog_vv();
    assert!(!migrate(&reg, &doc, &song));
    assert_eq!(doc.oplog_vv(), version);

    // Nothing in the map changed or went: a peer still on the previous
    // version keeps seeing every project it had, this one too.
    assert_eq!(legacy::projects(&reg), before);
    // A project with no entry in the map is not made up.
    assert!(!migrate(&reg, &LoroDoc::new(), "no-such-project"));
    // Only what is not a document yet is left to move.
    assert_eq!(unmigrated(&reg, &docs_of(&[(&song, &doc)])), [other]);
}

#[test]
fn the_first_write_to_an_old_project_moves_it_then_changes_it() {
    let (reg, song, _) = old_registry();
    let doc = LoroDoc::new();
    let (part, add) = new_part(&song, "Footage", "", "editor", "AG video");
    act(&reg, &doc, &add).unwrap();
    act(
        &reg,
        &doc,
        &ProjectAction::SetPartAvailable {
            id: ProjectId(song.clone()),
            part: PartId(part.clone()),
            on: true,
        },
    )
    .unwrap();

    let grace = projects(&reg, &docs_of(&[(&song, &doc)]))
        .into_iter()
        .find(|p| p.id == song)
        .unwrap();
    // What the map held, and the new part.
    assert_eq!(
        grace
            .parts
            .iter()
            .map(|p| p.label.as_str())
            .collect::<Vec<_>>(),
        ["Audio", "Footage", "Stems"]
    );
    assert!(grace.parts.iter().find(|p| p.id == part).unwrap().available);
    assert_eq!(grace.name, "Amazing Grace");
    // The old map did not hear of it.
    assert_eq!(legacy::project(&reg, &song).unwrap().parts.len(), 2);
}

#[test]
fn a_deleted_project_stays_deleted_though_the_map_still_has_it() {
    let (reg, song, other) = old_registry();
    let doc = LoroDoc::new();
    act(
        &reg,
        &doc,
        &ProjectAction::Remove {
            id: ProjectId(song.clone()),
        },
    )
    .unwrap();
    let docs = docs_of(&[(&song, &doc)]);
    assert_eq!(names(&projects(&reg, &docs)), ["Beta"]);
    assert!(
        legacy::project(&reg, &song).is_some(),
        "the map is never written"
    );
    // Nor is it moved back by a later migration.
    assert!(!migrate(&reg, &doc, &song));
    assert_eq!(unmigrated(&reg, &docs), [other]);
    // Acting on it again is refused: it is not there.
    let again = act(
        &reg,
        &doc,
        &ProjectAction::Rename {
            id: ProjectId(song.clone()),
            name: "x".into(),
        },
    );
    assert!(matches!(again, Err(ProjectError::NoSuchProject { .. })));
}

#[test]
fn drive_writes_core_and_files_and_refuses_what_is_not_its_to_write() {
    let doc = LoroDoc::new();
    let reg = LoroDoc::new();
    let make = new_project("  Song  ", "");
    act(&reg, &doc, &make).unwrap();
    let id = make.project().clone();
    let song = projects(&reg, &docs_of(&[(&id.0, &doc)])).remove(0);
    assert_eq!(
        (song.name.as_str(), song.kind.as_str()),
        ("Song", "Project")
    );
    // Again, and a nameless one, are refused with the contract's reasons.
    assert!(matches!(
        act(&reg, &doc, &make),
        Err(ProjectError::Exists { .. })
    ));
    assert!(matches!(
        act(&reg, &LoroDoc::new(), &new_project("  ", "")),
        Err(ProjectError::NoName)
    ));
    // The work is Task's.
    let set = ProjectAction::SetState {
        id: id.clone(),
        state: State::Done,
    };
    assert!(matches!(
        act(&reg, &doc, &set),
        Err(ProjectError::NotYourSection {
            app: App::Drive,
            ..
        })
    ));
}

/// Task's `Projects` service over documents Drive holds: each reads and
/// writes its own section and leaves the other's.
#[test]
fn drive_and_task_write_one_document_each_their_own_section() {
    #[derive(Clone, Default)]
    struct Held(Arc<Mutex<BTreeMap<ProjectId, LoroDoc>>>);
    impl ProjectSource for Held {
        fn ids(&self) -> Vec<ProjectId> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .keys()
                .cloned()
                .collect()
        }
        fn open(&self, id: &ProjectId) -> Handle {
            let doc = self
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(id.clone())
                .or_default()
                .clone();
            let committing = doc.clone();
            Handle::new(doc, Arc::new(move || committing.commit()))
        }
        fn watch(&self, _: Arc<dyn Fn() + Send + Sync>) {}
    }

    let held = Held::default();
    let task = ProjectDocuments::new(held.clone());
    let reg = LoroDoc::new();

    // Drive makes a project and adds a part; Task reads it as its own.
    let make = new_project("Amazing Grace", "MusicRecording");
    let id = make.project().clone();
    let doc = held.open(&id).doc;
    act(&reg, &doc, &make).unwrap();
    let (part, add) = new_part(&id.0, "Audio", "", "engineer", "AG");
    act(&reg, &doc, &add).unwrap();
    doc.commit();
    let seen = task
        .get(id.clone())
        .expect("Task finds the project Drive made");
    assert_eq!(seen.core.name, "Amazing Grace");
    assert!(seen.files.parts.contains_key(&PartId(part.clone())));
    assert_eq!(
        seen.work.state,
        State::Active,
        "a section nobody wrote is its default"
    );

    // Task works on it; Drive adds another part, and a rename: Task's work stays.
    task.execute(
        App::Task,
        ProjectAction::SetState {
            id: id.clone(),
            state: State::OnHold,
        },
    )
    .unwrap();
    let (_, more) = new_part(&id.0, "Footage", "", "editor", "AG video");
    act(&reg, &doc, &more).unwrap();
    act(
        &reg,
        &doc,
        &ProjectAction::Rename {
            id: id.clone(),
            name: "Amazing Grace (live)".into(),
        },
    )
    .unwrap();
    doc.commit();
    let seen = task.get(id.clone()).unwrap();
    assert_eq!(seen.work.state, State::OnHold);
    assert_eq!(
        (seen.core.name.as_str(), seen.files.parts.len()),
        ("Amazing Grace (live)", 2)
    );

    // And what Drive lists is the same project.
    let listed = projects(&reg, &docs_of(&[(&id.0, &doc)]));
    assert_eq!(names(&listed), ["Amazing Grace (live)"]);
    assert_eq!(listed[0].parts.len(), 2);
}

// ── two peers moving the same project at once ───────────────────────────

/// Updates `from` has that `to` lacks, as a network would carry them.
fn updates(from: &LoroDoc, to: &LoroDoc) -> Vec<u8> {
    from.export(ExportMode::updates(&to.oplog_vv())).unwrap()
}

fn merged(a: &LoroDoc, b: &LoroDoc) {
    let (ab, ba) = (updates(a, b), updates(b, a));
    b.import(&ab).unwrap();
    a.import(&ba).unwrap();
}

#[test]
fn two_peers_moving_the_same_project_at_once_converge_to_one_document() {
    let (reg, song, _) = old_registry();
    let (a, b) = (LoroDoc::new(), LoroDoc::new());
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();

    // Neither has seen the other's: both move it.
    assert!(migrate(&reg, &a, &song));
    assert!(migrate(&reg, &b, &song));
    a.commit();
    b.commit();
    merged(&a, &b);

    let (pa, pb) = (project_document::read(&a), project_document::read(&b));
    assert_eq!(pa, pb, "the same project on both");
    let one = view(&pa.unwrap());
    assert_eq!(
        one,
        legacy::project(&reg, &song).unwrap(),
        "and the map's, whole: no part twice"
    );
    assert_eq!(a.get_deep_value(), b.get_deep_value());
    // Moving it again, anywhere, changes nothing.
    let version = a.oplog_vv();
    assert!(!migrate(&reg, &a, &song));
    assert_eq!(a.oplog_vv(), version);

    // Each then changes it on its own, offline: both changes stay.
    let (_, audio) = new_part(&song, "Mixes", "", "engineer", "AG/Mixes");
    let (_, video) = new_part(&song, "Video", "", "editor", "AG video");
    act(&reg, &a, &audio).unwrap();
    act(&reg, &b, &video).unwrap();
    a.commit();
    b.commit();
    merged(&a, &b);
    assert_eq!(project_document::read(&a), project_document::read(&b));
    assert_eq!(view(&project_document::read(&a).unwrap()).parts.len(), 4);
}

#[test]
fn moving_converges_whatever_messages_are_lost_on_the_way() {
    let (reg, song, _) = old_registry();
    let (a, b, c) = (LoroDoc::new(), LoroDoc::new(), LoroDoc::new());
    for (i, d) in [&a, &b, &c].into_iter().enumerate() {
        d.set_peer_id(i as u64 + 1).unwrap();
        migrate(&reg, d, &song);
        d.commit();
    }
    // Updates sent between them, some lost: b hears only half of a's, c none of b's.
    let from_a = updates(&a, &b);
    let half = &from_a[..from_a.len() / 2];
    let _ = b.import(half); // a cut message is refused: it never half-applies
    let to_c = updates(&a, &c);
    c.import(&to_c).unwrap();
    // The rest arrives through anyone who has it: a full exchange of what is lacking.
    for _ in 0..2 {
        for (x, y) in [(&a, &b), (&b, &c), (&c, &a), (&b, &a), (&c, &b), (&a, &c)] {
            let bytes = x.export(ExportMode::updates(&y.oplog_vv())).unwrap();
            y.import(&bytes).unwrap();
        }
    }
    let want = legacy::project(&reg, &song).unwrap();
    for d in [&a, &b, &c] {
        assert_eq!(view(&project_document::read(d).unwrap()), want);
        assert_eq!(
            d.oplog_vv(),
            VersionVector::decode(&a.oplog_vv().encode()).unwrap()
        );
    }
}
