//! A response borrows access for as long as its grant is current.
use axum::{body::Body, response::Response};
use futures::StreamExt;
use std::{future::Future, io, sync::LazyLock, time::Duration};
use tokio::{sync::watch, time::Instant};

static CHANGED: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);
pub(super) fn changed() {
    CHANGED.send_modify(|n| *n = n.wrapping_add(1));
}

/// Poll upstream only on demand. Wake a stalled read on End, and also
/// check periodically for expiry or a change synced from another device.
pub(super) fn guarded<F, Fut>(res: Response, valid: F) -> Response
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = bool> + Send + 'static,
{
    if !res.status().is_success() {
        return res;
    }
    let (head, body) = res.into_parts();
    let state = (
        body.into_data_stream(),
        CHANGED.subscribe(),
        Instant::now(),
        valid,
    );
    let pieces = futures::stream::try_unfold(
        state,
        |(mut data, mut rx, mut next, valid)| async move {
            'check: loop {
                if Instant::now() >= next || rx.has_changed().unwrap_or(true) {
                    rx.borrow_and_update();
                    // A busy store can delay the answer. Pause the stream
                    // throughout the wait, and stop on the first refusal.
                    for attempt in 1..=3 {
                        let checked = tokio::select! {
                            biased;
                            _ = rx.changed() => {
                                next = Instant::now();
                                continue 'check;
                            }
                            result = tokio::time::timeout(Duration::from_secs(3), valid()) => result,
                        };
                        match checked {
                            Ok(true) => break,
                            Err(_) if attempt < 3 => continue,
                            _ => {
                                return Err(io::Error::new(
                                    io::ErrorKind::PermissionDenied,
                                    "link ended",
                                ));
                            }
                        }
                    }
                    next = Instant::now() + Duration::from_millis(500);
                }
                tokio::select! {
                    biased;
                    _=rx.changed()=>next=Instant::now(),
                    _=tokio::time::sleep_until(next)=>{},
                    piece=data.next()=>return match piece {
                        Some(Ok(b))=>Ok(Some((b,(data,rx,next,valid)))),
                        Some(Err(e))=>Err(io::Error::other(e)),
                        None=>Ok(None)
                    }
                }
            }
        },
    );
    Response::from_parts(head, Body::from_stream(pieces))
}

/// Node-local refusals cover the interval before the edit reaches its
/// document and remain in force if the store fails. Separate namespaces
/// prevent a file token and a review id from interfering.
#[derive(Default)]
pub(crate) struct Endings {
    files: std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    reviews: std::sync::Mutex<std::collections::HashSet<(String, String)>>,
}

#[derive(Clone, Copy)]
pub(super) enum Kind {
    File,
    Review,
}

impl Endings {
    fn set(
        &self,
        kind: Kind,
    ) -> std::sync::MutexGuard<'_, std::collections::HashSet<(String, String)>> {
        match kind {
            Kind::File => &self.files,
            Kind::Review => &self.reviews,
        }
        .lock()
        .expect("ending links")
    }

    pub(super) fn begin(&self, kind: Kind, space: &str, id: &str) {
        self.set(kind).insert((space.into(), id.into()));
        changed();
    }

    pub(super) fn blocked(&self, kind: Kind, space: &str, id: &str) -> bool {
        self.set(kind).contains(&(space.into(), id.into()))
    }

    pub(super) fn finish(&self, kind: Kind, space: &str, id: &str) {
        self.set(kind).remove(&(space.into(), id.into()));
    }
}
