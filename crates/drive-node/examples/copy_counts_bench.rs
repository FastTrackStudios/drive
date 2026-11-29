//! Time Studio's Home search and its copy counts against a copy of a node's
//! database: `cargo run --release -p drive-node --example copy_counts_bench -- DB SPACE`.
use std::time::Instant;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (db, space) = (&args[1], &args[2]);
    let store = drive_node::store::Store::open(std::path::Path::new(db))
        .await
        .unwrap();
    let t = Instant::now();
    let found = store
        .search(
            space,
            "",
            &[args
                .get(3)
                .cloned()
                .unwrap_or_else(|| "setlist".to_string())],
            200,
        )
        .await
        .unwrap();
    println!("search: {} hits in {:?}", found.len(), t.elapsed());
    let keys: Vec<(String, i64)> = found
        .iter()
        .filter(|f| !f.dir && !f.sampled.is_empty())
        .map(|f| (f.sampled.clone(), f.size))
        .collect();
    for round in 0..2 {
        let t = Instant::now();
        let counts = store.copy_counts(space, &keys).await.unwrap();
        println!(
            "copy_counts round {round}: {} keys -> {} counted in {:?}",
            keys.len(),
            counts.len(),
            t.elapsed()
        );
    }
    let t = Instant::now();
    let mut n = 0;
    for (s, size) in &keys {
        n += store.copies(space, s, *size).await.unwrap().len();
    }
    println!(
        "copies one by one: {} keys, {n} rows in {:?}",
        keys.len(),
        t.elapsed()
    );
}
