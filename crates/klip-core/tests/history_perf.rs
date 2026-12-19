//! Run with `cargo test --release -p klip-core --test history_perf -- --ignored --nocapture`.
use std::time::Instant;

use klip_core::config::RetentionMode;
use klip_core::model::{ClipKind, ClipQuery, NewClipInput};
use klip_core::storage::ClipStore;

fn clip(i: usize) -> NewClipInput {
    NewClipInput {
        kind: ClipKind::Text,
        text: Some(format!("Project {i} – notes for the weekly review")),
        png_bytes: None,
        source_app: Some("Notes".into()),
        copied_at_ms: Some(i as i64),
        pinned: false,
        copy_count: None,
    }
}

fn measure(label: &str, mut operation: impl FnMut()) {
    operation();
    let mut samples = Vec::new();
    for _ in 0..51 {
        let start = Instant::now();
        operation();
        samples.push(start.elapsed());
    }
    samples.sort_unstable();
    eprintln!("{label:<20} p50={:?}, p95={:?}", samples[25], samples[48]);
}

#[test]
#[ignore = "local performance measurement on synthetic clipboard history"]
fn history_latency() {
    for size in [10_000, 50_000] {
        let dir = std::env::temp_dir().join(format!("klip-perf-{}", ulid::Ulid::new()));
        let mut store = ClipStore::open(&dir).unwrap();
        eprintln!("{size} items");
        let start = Instant::now();
        for i in 0..size {
            store.capture_local(clip(i), "dev", "local", false).unwrap();
        }
        eprintln!("initial capture      {:?}", start.elapsed());
        let mut timestamp = size as i64;
        let mut repeat = || {
            timestamp += 1;
            NewClipInput {
                copied_at_ms: Some(timestamp),
                ..clip(size / 2)
            }
        };
        measure("repeat capture", || {
            store
                .capture_local(repeat(), "dev", "local", false)
                .unwrap();
        });
        measure("repeat + retention", || {
            store
                .capture_local(repeat(), "dev", "local", false)
                .unwrap();
            assert_eq!(
                store.prune_batched(RetentionMode::Count, size, 0).unwrap(),
                0
            );
        });
        measure("status counts", || {
            assert_eq!(store.stats().unwrap(), (size, 0));
        });
        let mut query = ClipQuery {
            limit: Some(48),
            ..Default::default()
        };
        for (label, keyword) in [
            ("list", None),
            ("common prefix", Some("proj")),
            ("rare term", Some("9999")),
        ] {
            query.search = keyword.map(str::to_owned);
            measure(label, || {
                assert!(!store.query_items(&query).unwrap().is_empty());
            });
        }
        query.search = None;
        query.kind = Some(ClipKind::Text);
        measure("filter by kind", || {
            assert_eq!(store.query_items(&query).unwrap().len(), 48);
        });
        let mut next = size;
        measure("new + retention", || {
            store
                .capture_local(clip(next + 1000), "dev", "local", false)
                .unwrap();
            next += 1;
            assert_eq!(
                store.prune_batched(RetentionMode::Count, size, 0).unwrap(),
                0
            );
        });
        assert_eq!(store.stats().unwrap(), (next, 0));
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
