//! A line of so many bytes a second between two computers of a test: one
//! queue for everything a computer reads out, the highest rank first, as
//! QUIC sends its streams.

use std::collections::BinaryHeap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, oneshot};

struct Waits {
    rank: i32,
    /// The later it came, the later it goes.
    turn: std::cmp::Reverse<u64>,
    bytes: u64,
    go: oneshot::Sender<()>,
}

impl PartialEq for Waits {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o).is_eq()
    }
}
impl Eq for Waits {}
impl PartialOrd for Waits {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Waits {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (self.rank, &self.turn).cmp(&(o.rank, &o.turn))
    }
}

pub struct Line {
    /// Bytes a second.
    rate: AtomicU64,
    /// One way there and back.
    trip: Duration,
    queue: Mutex<BinaryHeap<Waits>>,
    turns: AtomicU64,
    more: Notify,
}

impl Line {
    pub fn new(rate: u64, trip: Duration) -> std::sync::Arc<Line> {
        let line = std::sync::Arc::new(Line {
            rate: AtomicU64::new(rate),
            trip,
            queue: Mutex::new(BinaryHeap::new()),
            turns: AtomicU64::new(0),
            more: Notify::new(),
        });
        let l = line.clone();
        tokio::spawn(async move { l.run().await });
        line
    }

    pub fn set_rate(&self, rate: u64) {
        self.rate.store(rate, Ordering::Relaxed);
    }

    /// Before an answer starts: the ask's way there and the answer's back.
    pub async fn trip(&self) {
        tokio::time::sleep(self.trip).await;
    }

    pub async fn send(&self, rank: i32, bytes: usize) {
        let (go, gone) = oneshot::channel();
        self.queue.lock().unwrap().push(Waits {
            rank,
            turn: std::cmp::Reverse(self.turns.fetch_add(1, Ordering::Relaxed)),
            bytes: bytes as u64,
            go,
        });
        self.more.notify_one();
        let _ = gone.await;
    }

    async fn run(&self) {
        let mut free = Instant::now();
        loop {
            let next = self.queue.lock().unwrap().pop();
            let Some(w) = next else {
                self.more.notified().await;
                continue;
            };
            if w.go.is_closed() {
                continue;
            }
            // (Timers are of a millisecond: what one sleeps too long the
            // next makes up for.)
            let rate = self.rate.load(Ordering::Relaxed).max(1);
            free = free.max(Instant::now() - Duration::from_millis(20))
                + Duration::from_secs_f64(w.bytes as f64 / rate as f64);
            tokio::time::sleep_until(free.into()).await;
            let _ = w.go.send(());
        }
    }
}
