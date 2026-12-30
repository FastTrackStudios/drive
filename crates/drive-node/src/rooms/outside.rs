//! Read-only registry views. Construct a fresh document from current values
//! so no prior edits or authors are included. Each subscriber has its own
//! selection. Only the reserved peer writes these disposable snapshots.
use super::{DocId, HashMap, Mutex, Outbox, Peer, ToClient};
use crate::auth::Principal;
use drive_files::{projects, space};
use drive_proto::OUTSIDE;
use loro::{ExportMode, LoroDoc, VersionVector};

struct Viewer {
    who: Principal,
    out: Outbox,
    last: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Outside(Mutex<HashMap<DocId, HashMap<Peer, Viewer>>>);

impl Outside {
    pub(super) async fn join(
        &self,
        id: &str,
        source: &super::Rooms,
        peer: Peer,
        who: &Principal,
        out: &Outbox,
    ) {
        let mut all = self.0.lock().await;
        let viewer = all
            .entry(id.into())
            .or_default()
            .entry(peer)
            .insert_entry(Viewer {
                who: who.clone(),
                out: out.clone(),
                last: Vec::new(),
            })
            .into_mut();
        let online = source
            .agents_online(drive_proto::org_of(id).unwrap_or_default())
            .await;
        source.read(id, |d| viewer.refresh(id, d, &online)).await;
    }

    pub(super) async fn follow(&self, id: &str, source: &super::Rooms) {
        let mut all = self.0.lock().await;
        if let Some(viewers) = all.get_mut(id) {
            let online = source
                .agents_online(drive_proto::org_of(id).unwrap_or_default())
                .await;
            source
                .read(id, |d| {
                    for v in viewers.values_mut() {
                        v.refresh(id, d, &online);
                    }
                })
                .await;
        }
    }

    pub(super) async fn open(&self) -> Vec<DocId> {
        self.0.lock().await.keys().cloned().collect()
    }

    pub(super) async fn leave(&self, id: &str, peer: Peer) {
        let mut all = self.0.lock().await;
        if let Some(viewers) = all.get_mut(id) {
            viewers.remove(&peer);
            if viewers.is_empty() {
                all.remove(id);
            }
        }
    }
}

impl Viewer {
    fn refresh(&mut self, id: &str, source: &LoroDoc, online: &[String]) {
        let Ok(view) = project(
            source,
            &self.who,
            online,
            drive_proto::org_of(id).unwrap_or_default(),
        ) else {
            return;
        };
        let Ok(bytes) = view.export(ExportMode::all_updates()) else {
            return;
        };
        if self.last == bytes {
            return;
        }
        self.last.clone_from(&bytes);
        let _ = self.out.send(ToClient::Synced {
            doc: id.into(),
            bytes,
            version_vector: view.oplog_vv().encode(),
        });
    }
}

fn project(
    source: &LoroDoc,
    who: &Principal,
    online: &[String],
    org: &str,
) -> loro::LoroResult<LoroDoc> {
    let view = LoroDoc::new();
    view.set_peer_id(OUTSIDE)?;
    view.get_map("view").insert("outside", true)?;
    let mut locations = std::collections::HashSet::new();
    for p in projects::projects(source) {
        if !p.shared_with.iter().any(|o| who.member_of(o)) {
            continue;
        }
        let m = view.get_map("projects").ensure_mergeable_map(&p.id)?;
        m.insert("id", p.id.as_str())?;
        m.insert("name", p.name.as_str())?;
        m.insert("kind", p.kind.as_str())?;
        m.insert("created", p.created)?;
        for o in p.shared_with.iter().filter(|o| who.member_of(o)) {
            projects::share_with_org(&view, &p.id, o, true)?;
        }
        for doc in &p.docs {
            projects::link_doc(&view, &p.id, doc, true)?;
        }
        for part in &p.parts {
            let row = m
                .ensure_mergeable_map("parts")?
                .ensure_mergeable_map(&part.id)?;
            row.insert("id", part.id.as_str())?;
            row.insert("label", part.label.as_str())?;
            row.insert("space", part.space.as_str())?;
            row.insert("location", part.location.as_str())?;
            row.insert("path", part.path.as_str())?;
            row.insert("available", part.available)?;
            if part.space_in(org) == org {
                locations.insert(part.location.clone());
            }
        }
    }
    for loc in space::locations(source) {
        if locations.contains(&loc.id) {
            let m = view.get_map("locations").ensure_mergeable_map(&loc.id)?;
            m.insert("id", loc.id.as_str())?;
            m.insert("name", loc.name.as_str())?;
            m.insert("built", loc.built)?;
            m.insert("on", online.contains(&loc.device))?;
        }
    }
    view.commit();
    Ok(view)
}

pub(super) fn marked(vv: &[u8]) -> bool {
    VersionVector::decode(vv).is_ok_and(|v| v.contains_key(&OUTSIDE))
}

pub(super) fn marked_update(bytes: &[u8]) -> bool {
    LoroDoc::decode_import_blob_meta(bytes, true).is_ok_and(|m| {
        m.partial_end_vv.contains_key(&OUTSIDE)
            || m.start_frontiers.iter().any(|id| id.peer == OUTSIDE)
    })
}

#[test]
fn location_availability_follows_home() {
    let d = LoroDoc::new();
    let p = projects::add_project(&d, "Project", "Event").unwrap();
    projects::share_with_org(&d, &p, "band", true).unwrap();
    projects::add_part(&d, &p, "Part", "desk", "clips").unwrap();
    let m = d.get_map("locations").ensure_mergeable_map("desk").unwrap();
    m.insert("id", "desk").unwrap();
    m.insert("device", "pc").unwrap();
    m.insert("built", 123_i64).unwrap();
    let who = Principal {
        who: "viewer".into(),
        orgs: vec!["band".into()],
        all: false,
    };
    for online in [vec![], vec!["pc".to_string()]] {
        let view = project(&d, &who, &online, "home").unwrap();
        let l = &space::locations(&view)[0];
        assert!(l.device.is_empty());
        assert_eq!(l.built, 123);
        assert!(l.index.is_empty());
        assert_eq!(space::location_online(&view, l, &[]), !online.is_empty());
    }
}
