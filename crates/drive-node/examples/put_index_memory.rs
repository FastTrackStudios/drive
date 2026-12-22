//! What taking a big location's index costs the node in memory (the VPS's
//! Drive was killed at its 4 GB limit by two of 1.5 and 1.8 million files):
//! `cargo run --release --example put_index_memory -- 1765618`.

use drive_files::index::{IndexEntry, LocationIndex};

/// This process's memory, in MB: (`field` of /proc/self/status).
fn status_mb(field: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|l| {
            l.strip_prefix(field)?
                .trim_start_matches(':')
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(0)
        / 1024
}

/// Start the peak (`VmHWM`) again from what is held now.
fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

fn entries(n: usize) -> Vec<IndexEntry> {
    (0..n)
        .map(|i| {
            let h = drive_files::hash::of_bytes(&i.to_le_bytes());
            IndexEntry {
                path: format!(
                    "volumes/pvc-{}/data/{}/{}.bin",
                    &h[..12],
                    i / 500,
                    &h[12..40]
                ),
                dir: false,
                size: i as u64,
                mtime: 1_700_000_000_000 + i as i64,
                sampled: h,
            }
        })
        .collect()
}

#[tokio::main]
async fn main() {
    let n = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_765_618);
    let dir = tempfile::tempdir().expect("a folder");
    let mut index = LocationIndex {
        location: "big".into(),
        root: "/mnt".into(),
        built: 1,
        entries: entries(n),
    };
    index.entries.sort_by(|a, b| a.path.cmp(&b.path));
    let store = drive_node::store::Store::open(&dir.path().join("node.db"))
        .await
        .expect("the store opens");
    for pass in ["first", "again, unchanged"] {
        reset_peak();
        let (held, started) = (status_mb("VmRSS"), std::time::Instant::now());
        store
            .put_index("home", &index)
            .await
            .expect("the rows go in");
        println!(
            "{n} files, {pass}: {} MB held before, peak {} MB, {} MB after, {:.0} s; database {} MB, wal {} MB",
            held,
            status_mb("VmHWM"),
            status_mb("VmRSS"),
            started.elapsed().as_secs_f64(),
            std::fs::metadata(dir.path().join("node.db")).map_or(0, |m| m.len() >> 20),
            std::fs::metadata(dir.path().join("node.db-wal")).map_or(0, |m| m.len() >> 20),
        );
    }
}
