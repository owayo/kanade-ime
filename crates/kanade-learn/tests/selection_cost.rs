// SPDX-License-Identifier: MIT
//! A private test executable counts allocations on the learning thread too.
use kanade_ipc::Word;
use kanade_learn::{Correction, Evidence, Record, service::LearningService};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::BTreeMap,
    fs,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

/// Beside many other writers a synced write can outlast the wait of a request.
const PATIENT: Duration = Duration::from_secs(60);

struct Counting;
#[global_allocator]
static ALLOCATOR: Counting = Counting;
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Every allocation, resize and free is forwarded unchanged to System.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

/// What one job costs in a store of this many choices. `new`: the choice is
/// not among them. In a full store an old one gives way to it.
fn measure(count: u64, new: bool) -> (usize, u64) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("learning.json");
    let journal = path.with_added_extension("journal");
    let records: BTreeMap<_, _> = (1..=count)
        .map(|id| {
            let reading: String = [1000, 100, 10, 1]
                .map(|d| char::from_u32('あ' as u32 + ((id - 1) / d % 10) as u32).unwrap())
                .into_iter()
                .collect();
            (
                id,
                Record {
                    id,
                    correction: Correction {
                        reading: hasami::kana::reading_key(&reading),
                        accepted: format!("語{id}"),
                        rejected: None,
                        evidence: Evidence::Weak,
                    },
                    time: 0,
                    vocabulary: false,
                    selection_count: 1,
                    last_selected: id,
                },
            )
        })
        .collect();
    let data = serde_json::to_vec(
        &serde_json::json!({"records": records, "next_id": count, "blocked":[] }),
    )
    .unwrap();
    fs::write(&path, data).unwrap();
    let service = LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
    let select = |source| {
        let value = if new {
            format!("新語{source}")
        } else {
            "語1".into()
        };
        assert!(service.learned(
            source,
            vec![],
            vec![Word {
                reading: "ああああ".into(),
                value,
            }],
            source
        ));
        service.flush_with_timeout(PATIENT).unwrap();
    };
    // Exclude thread startup, dictionary probing and first-use channel allocations.
    select(1);
    let before = fs::read(&path).unwrap();
    let journal_len = || fs::metadata(&journal).map_or(0, |m| m.len());
    let offset = journal_len();
    ALLOCATIONS.store(0, Ordering::Relaxed);
    select(2);
    let allocations = ALLOCATIONS.load(Ordering::Relaxed);
    let first = service.read(|s| s.records().next().unwrap().clone());
    let first = first.unwrap();
    if new {
        // Both new ones took the place of the two oldest.
        assert_eq!((first.id, first.selection_count), (3, 1));
    } else {
        assert_eq!((first.id, first.selection_count), (1, 3));
    }
    let rewritten = if fs::read(&path).unwrap() == before {
        0
    } else {
        before.len() as u64
    };
    (allocations, rewritten + journal_len() - offset)
}

#[test]
fn one_selection_costs_the_same_at_a_thousand_and_ten_thousand_records() {
    let (small, small_bytes) = measure(1000, false);
    let (large, large_bytes) = measure(10_000, false);
    eprintln!("records=1000 allocations={small} bytes={small_bytes}");
    eprintln!("records=10000 allocations={large} bytes={large_bytes}");
    // Allow a little variation from the channel and test harness.
    assert!(small.abs_diff(large) <= 8, "{small} vs {large} allocations");
    assert!(small < 128 && large < 128, "{small} vs {large} allocations");
    // Finding the record that gives way does not look through all of them
    // again. The store has known their order since the first one went.
    let (full, full_bytes) = measure(10_000, true);
    eprintln!("records=10000 full allocations={full} bytes={full_bytes}");
    assert!(full < 128, "{full} allocations in a full store");
    for bytes in [small_bytes, large_bytes, full_bytes] {
        assert!((1..=1024).contains(&bytes), "{bytes} bytes");
    }
}
