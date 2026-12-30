// SPDX-License-Identifier: MIT
use super::*;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    time::Instant,
};

thread_local! {
    pub(super) static PARSES: Cell<usize> = const { Cell::new(0) };
    // Count just this test thread, and only after building the synthetic input.
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct IndexAllocator;
#[global_allocator]
static ALLOCATOR: IndexAllocator = IndexAllocator;

fn note_allocation() {
    let _ = ALLOCATIONS.try_with(|count| {
        if let Some(n) = count.get() {
            count.set(Some(n.wrapping_add(1)));
        }
    });
}

// SAFETY: Every request is forwarded unchanged to System. The counter is
// constant-initialized and never allocates or panics in the allocator.
unsafe impl GlobalAlloc for IndexAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_allocation();
        unsafe { System.alloc(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        note_allocation();
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[test]
fn index_matches_the_previous_order_and_limit() {
    let canonical = ('ァ'..='ヺ').chain(['ー']).collect::<String>();
    assert_eq!(reading_key(&canonical), canonical);
    let mut terms: Vec<_> = [
        ("かーど", "Card"),
        ("カード", "Card"),
        ("ｶｰﾄﾞ", "Alias"),
        ("カード", "Zulu"),
        ("ひらがな", "Kana"),
        ("カタカナ", "invalid value"),
        ("a", "Latin"),
        ("", "Empty"),
    ]
    .into_iter()
    .map(|(reading, value)| Term {
        reading: reading.into(),
        value: value.into(),
    })
    .collect();
    terms.extend((terms.len()..50_001).rev().map(|i| Term {
        reading: "プロジェクト".into(),
        value: format!("Value{i}"),
    }));
    let mut old = BTreeMap::<String, Vec<String>>::new();
    for term in terms.iter().take(50_000) {
        let key = reading_key(&term.reading);
        if !term.reading.is_empty()
            && !term.value.chars().any(char::is_whitespace)
            && key.chars().all(|c| matches!(c, 'ァ'..='ヺ' | 'ー'))
        {
            old.entry(key).or_default().push(term.value.clone());
        }
    }
    let expected: Vec<_> = old
        .into_iter()
        .flat_map(|(reading, mut values)| {
            values.sort();
            values.dedup();
            values.into_iter().map(move |value| Term {
                reading: reading.clone(),
                value,
            })
        })
        .collect();
    let index = index_terms(terms);
    assert_eq!(index.len(), expected.len());
    assert!(index.iter().eq(&expected));
}

#[test]
fn canonical_index_reuses_the_generation_strings() {
    let terms = synthetic_terms(1, 10_000);
    ALLOCATIONS.set(Some(0));
    let index = index_terms(terms);
    let allocations = ALLOCATIONS.replace(None).unwrap();
    assert_eq!(index.len(), 10_000);
    // One fifth of the previous 91,358 allocations for 10,000 distinct keys.
    assert!(allocations <= 91_358 / 5, "{allocations} allocations");
}

fn synthetic_terms(number: u64, count: usize) -> Vec<Term> {
    (0..count)
        .map(|n| Term {
            reading: format!("{n:04}")
                .bytes()
                .map(|digit| {
                    "アイウエオカキクケコ"
                        .chars()
                        .nth((digit - b'0') as usize)
                        .unwrap()
                })
                .collect(),
            value: format!("Value{number}_{n}"),
        })
        .collect()
}

fn publish(data: &Path, projects: &[Project], number: u64, count: usize) {
    let terms = synthetic_terms(number, count);
    let mut generation = Generation {
        generation: number,
        approval: 0,
        files: [("source.rs".into(), terms)].into(),
    };
    for project in projects {
        let folder = data.join(&project.id);
        generation.approval = project.approval;
        write_json(
            &folder.join(format!("generation-{number}.json")),
            &generation,
        )
        .unwrap();
        write_json(&folder.join("current.json"), &number).unwrap();
    }
}

fn fixture(projects: usize, count: usize) -> (tempfile::TempDir, Registry, Catalog) {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path();
    let mut registry = Registry::default();
    for n in 0..projects {
        let root = data.join(format!("source{n}"));
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        registry.projects.push(Project {
            id: format!("project{n}"),
            approval: 1 + n as u64,
            directory_binding: Some(directory_binding(&root).unwrap()),
            root,
            monitoring: false,
            enabled: true,
            apps: vec!["editor".into()],
            readings: BTreeMap::new(),
        });
    }
    registry.save(data).unwrap();
    publish(data, &registry.projects, 1, count);
    PARSES.set(0);
    let catalog = Catalog::load(data).unwrap();
    assert_eq!(PARSES.get(), projects);
    (temp, registry, catalog)
}

#[test]
fn refresh_only_parses_changed_generations() {
    let (temp, registry, previous) = fixture(4, 2);
    let data = temp.path();
    for changed in [0, 1, 4] {
        publish(data, &registry.projects[..changed], 2, 2);
        PARSES.set(0);
        let (catalog, retry) = Catalog::refresh(data, &previous).unwrap();
        assert!(!retry);
        assert_eq!(PARSES.get(), changed);
        assert_eq!(catalog.projects.len(), 4);
        for (n, project) in catalog.projects.iter().enumerate() {
            assert_eq!(
                Arc::ptr_eq(&project.index, &previous.projects[n].index),
                n >= changed
            );
        }
    }
    assert_eq!(previous.lookup("editor", "アアアア"), ["Value1_0"]);
}

#[test]
fn shared_index_uses_current_scope_and_rejects_stale_registry() {
    let (temp, mut registry, previous) = fixture(1, 1);
    let data = temp.path();
    let original = registry.clone();
    registry.projects[0].apps = vec!["other".into()];
    registry.save(data).unwrap();
    // The on-disk scope changed between the two registry reads.
    assert!(Catalog::refresh_registry(data, &previous, &original).is_err());
    let (catalog, retry) = Catalog::refresh(data, &previous).unwrap();
    assert!(!retry);
    assert!(Arc::ptr_eq(
        &catalog.projects[0].index,
        &previous.projects[0].index
    ));
    assert!(catalog.lookup("editor", "アアアア").is_empty());
    assert_eq!(catalog.lookup("other", "アアアア"), ["Value1_0"]);

    registry.projects[0].approval += 1;
    registry.save(data).unwrap();
    let (reapproved, _) = Catalog::refresh(data, &catalog).unwrap();
    assert!(reapproved.projects.is_empty());

    registry.projects[0].approval -= 1;
    registry.save(data).unwrap();
    let root = &registry.projects[0].root;
    std::fs::rename(root, data.join("old")).unwrap();
    std::fs::create_dir(root).unwrap();
    let (replaced, _) = Catalog::refresh(data, &catalog).unwrap();
    assert!(replaced.projects.is_empty());
}

#[test]
fn invalid_generation_retries_without_leaking_into_a_new_scope() {
    let (temp, mut registry, previous) = fixture(1, 1);
    let data = temp.path();
    let file = data.join("project0/generation-1.json");
    let saved = std::fs::read(&file).unwrap();
    let mut damaged = saved.clone();
    damaged[0] = b'!';
    std::fs::write(&file, damaged).unwrap();
    let (retained, retry) = Catalog::refresh(data, &previous).unwrap();
    assert!(retry);
    assert!(Arc::ptr_eq(
        &retained.projects[0].index,
        &previous.projects[0].index
    ));

    registry.projects[0].apps = vec!["other".into()];
    registry.save(data).unwrap();
    let (invalid, retry) = Catalog::refresh(data, &retained).unwrap();
    assert!(retry);
    assert!(invalid.projects.is_empty());

    std::fs::write(&file, saved).unwrap();
    let (recovered, retry) = Catalog::refresh(data, &invalid).unwrap();
    assert!(!retry);
    assert_eq!(recovered.lookup("other", "アアアア"), ["Value1_0"]);
}

#[test]
fn legacy_case_collision_rechecks_both_generations() {
    let (temp, registry, previous) = fixture(1, 1);
    let data = temp.path();
    if !storage_ignores_case(data).unwrap() {
        return;
    }
    let mut other = registry.projects[0].clone();
    other.approval += 1;
    publish(data, &[other], 2, 1);
    let (fallback, retry) = Catalog::refresh(data, &previous).unwrap();
    assert!(!retry);
    assert!(Arc::ptr_eq(
        &fallback.projects[0].index,
        &previous.projects[0].index
    ));

    std::fs::remove_file(data.join("project0/generation-1.json")).unwrap();
    let (retained, retry) = Catalog::refresh(data, &fallback).unwrap();
    assert!(retry);
    assert_eq!(retained.lookup("editor", "アアアア"), ["Value1_0"]);
}

// Run each ignored test in its own release test process so a process-level
// peak working set measurement does not include any other scenario.
fn benchmark_refresh(changed: usize) {
    let (temp, registry, previous) = fixture(8, 10_000);
    let data = temp.path();
    publish(data, &registry.projects[..changed], 2, 10_000);
    let run = || {
        PARSES.set(0);
        let start = Instant::now();
        let (catalog, retry) = Catalog::refresh(data, &previous).unwrap();
        assert!(!retry);
        std::hint::black_box(catalog.lookup("editor", "アアアア"));
        drop(catalog);
        let elapsed = start.elapsed();
        assert_eq!(PARSES.get(), changed);
        elapsed
    };
    run();
    let mut samples = std::array::from_fn::<_, 7, _>(|_| run());
    samples.sort_unstable();
    println!(
        "projects=8 changed={changed} parses={} median_us={}",
        PARSES.get(),
        samples[3].as_micros()
    );
}

#[test]
#[ignore = "合成語を使ったプロジェクト辞書再読み込みの計測用"]
fn benchmark_catalog_refresh_unchanged() {
    benchmark_refresh(0);
}

#[test]
#[ignore = "合成語を使ったプロジェクト辞書再読み込みの計測用"]
fn benchmark_catalog_refresh_one() {
    benchmark_refresh(1);
}

#[test]
#[ignore = "合成語を使ったプロジェクト辞書再読み込みの計測用"]
fn benchmark_catalog_refresh_all() {
    benchmark_refresh(8);
}
