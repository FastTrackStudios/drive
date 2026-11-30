//! What a save of the space registry costs, whole or as a change
//! (drive#218): `cargo run --release --example space_saves -- <file.loro>`
//! with a copy of an agent's `state/docs/<org>%2f<space>%3aspace.loro`
//! (`cp --reflink=always`; it is only read). Writes under a temp folder.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use drive_native::copies;
use loro::{ExportMode, LoroDoc, LoroValue, ValueOrContainer};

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

fn live() -> usize {
    LIVE.load(Ordering::Relaxed)
}
/// Run `f`; its result, milliseconds, and the heap's peak above the start.
fn measure<T>(f: impl FnOnce() -> T) -> (T, f64, usize) {
    let base = live();
    PEAK.store(base, Ordering::Relaxed);
    let t = Instant::now();
    let out = f();
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    (out, ms, PEAK.load(Ordering::Relaxed).saturating_sub(base))
}
fn mb(n: usize) -> String {
    format!("{:.1} MB", n as f64 / (1 << 20) as f64)
}

/// A change like the agent makes all day: a blob held somewhere.
fn change(doc: &LoroDoc, i: usize) {
    let held = doc.get_map("held");
    let m = held
        .ensure_mergeable_map(&format!("{:064x}", i * 7919 + 1))
        .unwrap();
    m.insert("node", "stored").unwrap();
    doc.commit();
}

fn main() {
    let file = std::env::args().nth(1).expect("a .loro snapshot");
    let bytes = std::fs::read(&file).expect("read");
    let doc = LoroDoc::new();
    let ((), ms, peak) = measure(|| doc.import(&bytes).map(|_| ()).expect("import"));
    println!(
        "snapshot {} on disk; loaded in {ms:.0} ms, {} at the peak",
        mb(bytes.len()),
        mb(peak)
    );
    drop(bytes);

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("space.loro");
    let mut w = copies::Writer::new(path.clone());

    // Before: every save a whole snapshot.
    change(&doc, 0);
    let (snap, ms_export, peak_export) = measure(|| doc.export(ExportMode::Snapshot).unwrap());
    let ((), ms_write, _) = measure(|| w.snapshot(&snap).unwrap());
    println!(
        "a whole save (before): {} written, {ms_export:.0} ms to export + {ms_write:.0} ms to write, {} at the peak",
        mb(snap.len()),
        mb(peak_export)
    );
    drop(snap);

    // After: each save the change since the last.
    let mut vv = doc.oplog_vv();
    let n = 200;
    let (mut total, mut worst_peak, mut worst_ms, mut sum_ms) = (0usize, 0usize, 0f64, 0f64);
    for i in 1..=n {
        change(&doc, i);
        let ((), ms, peak) = measure(|| {
            let update = doc.export(ExportMode::updates(&vv)).unwrap();
            total += update.len();
            w.append(&update).unwrap();
        });
        vv = doc.oplog_vv();
        worst_peak = worst_peak.max(peak);
        worst_ms = worst_ms.max(ms);
        sum_ms += ms;
    }
    println!(
        "a save of one change (after), over {n}: {} bytes written on average (framed {} in all), {:.2} ms on average ({worst_ms:.2} ms worst, with fsync), {} at the peak",
        total / n,
        w.appended(),
        sum_ms / n as f64,
        mb(worst_peak).replace(" MB", "") + " MB"
    );
    let back = LoroDoc::new();
    let (ok, ms, peak) = measure(|| copies::import(&back, &path));
    assert!(ok);
    assert_eq!(back.oplog_vv(), doc.oplog_vv(), "reload is the document");
    println!(
        "reload of snapshot + {n} changes: {ms:.0} ms, {} at the peak",
        mb(peak)
    );
    drop(back);

    // The `available` map: what it holds and how.
    let avail = doc.get_map("available");
    let (mut files, mut path_bytes, mut hashes) =
        (0usize, 0usize, std::collections::HashSet::new());
    let mut locs = 0;
    for loc in avail.keys() {
        locs += 1;
        if let Some(ValueOrContainer::Container(loro::Container::Map(m))) = avail.get(&loc) {
            for k in m.keys() {
                files += 1;
                path_bytes += k.len();
                if let Some(ValueOrContainer::Container(loro::Container::Map(f))) = m.get(&k)
                    && let Some(ValueOrContainer::Value(LoroValue::String(h))) = f.get("hash")
                {
                    hashes.insert(h.to_string());
                }
            }
        }
    }
    let state = serde_json::to_vec(&loro::ToJson::to_json_value(&avail.get_deep_value()))
        .map_or(0, |b| b.len());
    println!(
        "available: {locs} locations, {files} files ({} distinct hashes), paths {} in all, {} as JSON",
        hashes.len(),
        mb(path_bytes),
        mb(state)
    );
    // Per location: files, and whether it is a mirror (its records then
    // repeat the original's paths and hashes).
    let locations = doc.get_map("locations");
    let field = |loc: &str, k: &str| match locations.get(loc) {
        Some(ValueOrContainer::Container(loro::Container::Map(m))) => match m.get(k) {
            Some(ValueOrContainer::Value(LoroValue::String(v))) => v.to_string(),
            _ => String::new(),
        },
        _ => String::new(),
    };
    for loc in avail.keys() {
        let n = drive_files_like_available(&doc, &loc);
        println!(
            "  {loc}: {n} files, mirror of {:?}, storage {:?}",
            field(&loc, "mirror_of"),
            field(&loc, "storage")
        );
    }
    let held = doc.get_map("held");
    println!("held: {} blobs", held.len());
    let (_, _, peak) = measure(|| {
        let mut n = 0;
        for loc in avail.keys() {
            n += drive_files_like_available(&doc, &loc);
        }
        n
    });
    println!(
        "reading every location's available map once: {} at the peak",
        mb(peak)
    );
}

/// What `drive_files::projects::available` does for one location: every
/// record read out of the document.
fn drive_files_like_available(doc: &LoroDoc, loc: &str) -> usize {
    match doc.get_map("available").get(loc) {
        Some(ValueOrContainer::Container(loro::Container::Map(m))) => {
            m.keys().filter(|k| m.get(k).is_some()).count()
        }
        _ => 0,
    }
}
