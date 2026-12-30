//! A share link's holder on `/sync`: they meet the others in the documents
//! named by the link's songs ([`drive_proto::MEETS`]) and say something of
//! themselves there. They change, list and subscribe to nothing.
//!
//! The node can't read what is said in a room, so it says who said it: each
//! word of a guest's goes on inside a [`drive_proto::GuestSays`], with what
//! the link lets them do. An app that knows nothing of guests can't take it
//! for a member's.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use drive_files::links::State;
use drive_files::projects::{self, Level};
use drive_files::tree;
use drive_proto::{DocId, GuestLevel, GuestSays, ToClient, ToNode};
use drive_sync::{Outbox, Peer};
use futures::StreamExt;
use tokio::time::Instant;

use super::{Ended, Rooms, until};

/// The documents one guest is in at once, at most.
const MEETINGS: usize = 8;

/// The connections of one link at once, at most.
const CONNECTIONS: usize = 32;

/// How much a guest says at once, at most: a carrier's piece (256 KiB, as
/// base64 in JSON) fits.
const SAYS: usize = 400 * 1024;

/// How often a link is looked at again. One taken back, run out or changed
/// ends its holders' connections within this.
const LOOKS: Duration = Duration::from_secs(2);

/// What all of a link's holders together may say: this many bytes a second,
/// each message and each question to the registry taking its own time, and
/// so much at once before they are made to wait.
const BYTES_PER_S: f64 = 1024.0 * 1024.0;
const MESSAGE: Duration = Duration::from_millis(2);
const QUESTION: Duration = Duration::from_millis(50);
const AT_ONCE: Duration = Duration::from_secs(16);

/// What waits to go to a guest who isn't reading, at most, and how long one
/// write may take.
pub(super) const WAITING: u64 = 32 * 1024 * 1024;
pub(super) const WRITE: Duration = Duration::from_secs(30);

/// A link, as its holder says it ([`drive_proto::link_token`]).
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct GuestLink {
    org: String,
    token: String,
}

impl GuestLink {
    pub(super) fn of(token: Option<&str>) -> Option<GuestLink> {
        let (org, token) = drive_proto::link_of(token?)?;
        Some(GuestLink {
            org: org.to_owned(),
            token: token.to_owned(),
        })
    }
}

/// The links whose holders are connected.
#[derive(Default)]
pub(super) struct Guests(std::sync::Mutex<HashMap<GuestLink, Holders>>);

struct Holders {
    connections: usize,
    /// When what they have said so far is paid for.
    paid: Instant,
}

/// A connection's place among its link's, given back when it ends.
struct Place<'a> {
    guests: &'a Guests,
    link: &'a GuestLink,
}

impl Guests {
    fn all(&self) -> std::sync::MutexGuard<'_, HashMap<GuestLink, Holders>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn enter<'a>(&'a self, link: &'a GuestLink) -> Option<Place<'a>> {
        let mut all = self.all();
        let holders = all.entry(link.clone()).or_insert_with(|| Holders {
            connections: 0,
            paid: Instant::now(),
        });
        if holders.connections == CONNECTIONS {
            return None;
        }
        holders.connections += 1;
        Some(Place { guests: self, link })
    }
}

impl Place<'_> {
    /// `cost` more to pay for.
    fn spend(&self, cost: Duration) {
        if let Some(holders) = self.guests.all().get_mut(self.link) {
            holders.paid = holders.paid.max(Instant::now()) + cost;
        }
    }

    /// When the link's holders are heard again (none: now).
    fn heard_from(&self) -> Option<Instant> {
        let paid = self.guests.all().get(self.link)?.paid;
        paid.checked_sub(AT_ONCE).filter(|at| *at > Instant::now())
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let mut all = self.guests.all();
        if let Some(holders) = all.get_mut(self.link) {
            holders.connections -= 1;
        }
        // One left in debt is dropped when somebody next comes or goes.
        let now = Instant::now();
        all.retain(|_, holders| holders.connections > 0 || holders.paid > now);
    }
}

/// What a message costs.
fn cost(msg: &ToNode) -> Duration {
    match msg {
        ToNode::Presence { json, .. } => {
            MESSAGE + Duration::from_secs_f64(json.len() as f64 / BYTES_PER_S)
        }
        ToNode::Join { .. } => QUESTION,
        _ => MESSAGE,
    }
}

impl Rooms {
    /// What `link` lets its holder do, while it works, and whether its
    /// project offers each of `docs`.
    async fn guest_may(&self, link: &GuestLink, docs: &[&str]) -> Option<(GuestLevel, Vec<bool>)> {
        let (sent, used) = crate::share::link_of(self, &link.org, &link.token).await?;
        // A link of some files, or of only some kinds, is for having those, not for working on
        // a song.
        if !crate::share::meets(&sent) || sent.state(drive_files::now_ms(), used) != State::Works {
            return None;
        }
        self.peek(&drive_files::space_doc(&link.org), |d| {
            let project = projects::projects(d)
                .into_iter()
                .find(|p| p.id == sent.project)?;
            let offers = |doc: &&str| {
                met_over(&link.org, doc).is_some_and(|path| {
                    project.parts.iter().any(|part| {
                        part.in_tree()
                            && part.space_in(&link.org) == link.org
                            && part.contains(path)
                    })
                })
            };
            Some((as_guest(sent.level()), docs.iter().map(offers).collect()))
        })
        .await
    }

    /// Whether `doc` is where people meet over a file that is in the org's
    /// tree: a guest opens no room of a name they made up.
    async fn meets_over_a_file(&self, link: &GuestLink, doc: &str) -> bool {
        let Some(path) = met_over(&link.org, doc) else {
            return false;
        };
        self.peek(&drive_files::files_doc(&link.org), |d| {
            tree::resolve(d, path)
                .flatten()
                .is_some_and(|e| !e.hash.is_empty())
        })
        .await
    }
}

/// The path in `org`'s tree of the file people meet over in `doc`.
fn met_over<'a>(org: &str, doc: &'a str) -> Option<&'a str> {
    if drive_proto::org_of(doc) != Some(org) {
        return None;
    }
    drive_proto::unqualify(org, doc).strip_prefix(drive_proto::MEETS)
}

fn as_guest(level: Level) -> GuestLevel {
    match level {
        Level::View => GuestLevel::View,
        Level::Comment => GuestLevel::Comment,
        Level::Edit => GuestLevel::Edit,
    }
}

/// The name the others are told for a guest: what they call themselves is
/// theirs to say, in what they say.
const NAME: &str = "share link";

/// A guest's connection, from its Hello on; `recheck`: how often a
/// sign-in's is looked at. Says why it ended and how much was said.
pub(super) async fn session(
    rooms: &Rooms,
    incoming: &mut (impl futures::Stream<Item = ToNode> + Unpin),
    out: &Outbox,
    peer: Peer,
    link: GuestLink,
    recheck: Duration,
) -> (Ended, u64) {
    let refuse = |message: &str| {
        let _ = out.send(ToClient::Error {
            message: message.into(),
        });
    };
    let Some((level, _)) = rooms.guest_may(&link, &[]).await else {
        refuse("sign in");
        return (Ended::SignInRefused, 0);
    };
    let Some(place) = rooms.guests.enter(&link) else {
        refuse("too many are here");
        return (Ended::SignInRefused, 0);
    };
    place.spend(QUESTION);
    let _ = out.send(ToClient::Welcome { peer });
    let mut messages = 0;
    let mut joined: Vec<DocId> = Vec::new();
    let looks = recheck.min(LOOKS);
    let mut every = tokio::time::interval_at(Instant::now() + looks, looks);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let ended = loop {
        let wait = place.heard_from();
        let msg = tokio::select! {
            m = incoming.next(), if wait.is_none() => match m {
                Some(m) => m,
                None => break Ended::Hangup,
            },
            _ = until(wait) => continue,
            _ = every.tick() => {
                let docs: Vec<&str> = joined.iter().map(String::as_str).collect();
                let still = rooms.guest_may(&link, &docs).await;
                if still.is_some_and(|(now, offered)| now == level && offered.iter().all(|o| *o)) {
                    continue;
                }
                refuse("access changed: reconnect");
                break Ended::AccessNarrowed;
            }
        };
        messages += 1;
        place.spend(cost(&msg));
        match msg {
            ToNode::Join { doc, .. } => {
                if joined.contains(&doc) {
                    continue;
                }
                let offered = joined.len() < MEETINGS
                    && rooms
                        .guest_may(&link, &[&doc])
                        .await
                        .is_some_and(|(now, offered)| now == level && offered == [true])
                    && rooms.meets_over_a_file(&link, &doc).await;
                if !offered {
                    refuse("not allowed");
                    continue;
                }
                rooms.sync.join(peer, out, &doc, &[]).await;
                joined.push(doc);
            }
            ToNode::Presence { doc, json } => {
                if !joined.contains(&doc) || json.len() > SAYS {
                    refuse("not allowed");
                    continue;
                }
                let said = GuestSays {
                    link: level,
                    said: json,
                }
                .encode();
                rooms
                    .sync
                    .presence(peer, peer, NAME, &doc, Some(said))
                    .await;
            }
            ToNode::Leave { doc } => {
                if let Some(at) = joined.iter().position(|d| *d == doc) {
                    joined.swap_remove(at);
                    rooms.leave(peer, NAME, &doc).await;
                }
            }
            ToNode::Speaks { .. } => {}
            _ => refuse("not allowed"),
        }
    };
    for doc in joined {
        rooms.leave(peer, NAME, &doc).await;
    }
    (ended, messages)
}

/// Whether a connection is a guest's, for whoever writes to it.
#[derive(Clone, Default)]
pub(super) struct IsGuest(Arc<std::sync::atomic::AtomicBool>);

impl IsGuest {
    pub(super) fn say(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn is(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(token: &str) -> GuestLink {
        GuestLink {
            org: "a".into(),
            token: token.into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_links_holders_are_so_many_and_wait_once_they_say_too_much() {
        let guests = Guests::default();
        let (one, other) = (link("one"), link("other"));
        let mut all: Vec<_> = (0..CONNECTIONS)
            .map(|_| guests.enter(&one).unwrap())
            .collect();
        assert!(guests.enter(&one).is_none());
        let apart = guests.enter(&other).unwrap();
        // Sixteen seconds' worth at once, then they wait, all of them, and nobody else.
        let piece = ToNode::Presence {
            doc: String::new(),
            json: "x".repeat(SAYS),
        };
        while all[0].heard_from().is_none() {
            all[0].spend(cost(&piece));
        }
        assert!(all[1].heard_from().is_some());
        assert!(apart.heard_from().is_none());
        // Going and coming back is no way round it.
        all.clear();
        let again = guests.enter(&one).unwrap();
        assert!(again.heard_from().is_some());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(again.heard_from().is_none());
        drop(again);
        tokio::time::advance(AT_ONCE).await;
        drop(apart);
        assert!(guests.all().is_empty(), "nothing is kept of who has gone");
    }
}
