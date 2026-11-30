//! How much memory a space registry takes once loaded, and what in it
//! (drive#218): `cargo run --release --example space_memory -- <file.loro>`
//! with a copy of an agent's `state/docs/<org>%2f<space>%3aspace.loro`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use loro::{ExportMode, LoroDoc, ToJson};

/// Live heap bytes (and the high-water mark), exactly.
struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let now = LIVE.fetch_add(l.size(), Ordering::Relaxed) + l.size();
        PEAK.fetch_max(now, Ordering::Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static A: Counting = Counting;

fn mb(n: usize) -> usize {
    n >> 20
}
fn live() -> usize {
    LIVE.load(Ordering::Relaxed)
}
fn reset_peak() {
    PEAK.store(live(), Ordering::Relaxed);
}
fn peak() -> usize {
    PEAK.load(Ordering::Relaxed)
}

fn main() {
    let file = std::env::args().nth(1).expect("a .loro snapshot");
    let bytes = std::fs::read(&file).expect("read");
    println!("snapshot: {} MB on disk", mb(bytes.len()));
    let base = live();
    reset_peak();
    let doc = LoroDoc::new();
    doc.import(&bytes).expect("import");
    drop(bytes);
    let loaded = live() - base;
    println!(
        "loaded: {} MB live, {} MB at the peak of loading",
        mb(loaded),
        mb(peak() - base)
    );
    println!(
        "history: {} changes, {} ops",
        doc.len_changes(),
        doc.len_ops()
    );

    let value = doc.get_deep_value().to_json_value();
    if let serde_json::Value::Object(top) = &value {
        let mut sizes: Vec<(String, usize, usize)> = top
            .iter()
            .map(|(k, v)| {
                let n = match v {
                    serde_json::Value::Object(m) => m.len(),
                    serde_json::Value::Array(a) => a.len(),
                    _ => 1,
                };
                (k.clone(), serde_json::to_vec(v).map_or(0, |b| b.len()), n)
            })
            .collect();
        sizes.sort_by_key(|s| std::cmp::Reverse(s.1));
        println!("state (JSON bytes, entries) by container:");
        for (k, bytes, n) in sizes {
            println!("  {k:<12} {:>8} KB {n:>7} entries", bytes >> 10);
        }
    }

    reset_peak();
    let before = live();
    let snap = doc.export(ExportMode::Snapshot).expect("export");
    println!(
        "one save (a snapshot): {} MB written, {} MB at its peak",
        mb(snap.len()),
        mb(peak() - before)
    );
    drop(snap);

    reset_peak();
    let before = live();
    let shallow = doc
        .export(ExportMode::shallow_snapshot(&doc.oplog_frontiers()))
        .expect("shallow");
    println!(
        "a shallow snapshot (state, no history): {} MB, {} MB at its peak",
        mb(shallow.len()),
        mb(peak() - before)
    );
    let small = LoroDoc::new();
    let base = live();
    small.import(&shallow).expect("import shallow");
    println!(
        "loaded from it: {} MB live (against {} MB with history)",
        mb(live() - base),
        mb(loaded)
    );
}
