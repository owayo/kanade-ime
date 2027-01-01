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
    let stale = Catalog::refresh_registry(data, &previous, &original, &|| true);
    let ended = stale.err().unwrap().downcast::<LoadEnded>().unwrap();
    assert_eq!(ended, LoadEnded::ApprovalsChanged);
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

#[test]
fn an_approval_without_a_generation_is_no_reason_to_retry() {
    let (temp, registry, first) = fixture(2, 1);
    let data = temp.path();
    let values = |catalog: &Catalog| catalog.lookup("editor", "アアアア");
    assert_eq!(values(&first), ["Value1_0"]);
    let pending = data.join("project1");
    // Its first scan failed or has not run: the approval is saved and there
    // is no dictionary, whether or not its directory was created.
    for directory in [true, false] {
        std::fs::remove_dir_all(&pending).unwrap();
        if directory {
            std::fs::create_dir(&pending).unwrap();
        }
        let (catalog, retry) = Catalog::refresh(data, &Catalog::default()).unwrap();
        assert!(!retry, "directory={directory}");
        assert_eq!(catalog.projects.len(), 1);
        assert_eq!(values(&catalog), ["Value1_0"]);
        if directory {
            continue;
        }
        // The next reload takes up what the first scan publishes.
        publish(data, &registry.projects[1..], 2, 1);
        let (catalog, retry) = Catalog::refresh(data, &catalog).unwrap();
        assert!(!retry);
        assert_eq!(values(&catalog), ["Value1_0", "Value2_0"]);
        // Terms in use that lose their pointer are another matter: they are
        // kept, and the pointer is looked for again.
        std::fs::remove_file(pending.join("current.json")).unwrap();
        for _ in 0..2 {
            let (kept, retry) = Catalog::refresh(data, &catalog).unwrap();
            assert!(retry);
            assert_eq!(values(&kept), ["Value1_0", "Value2_0"]);
        }
        // So is a pointer that cannot be followed, even before any term of
        // the approval was in use.
        for pointer in ["3", "{"] {
            std::fs::write(pending.join("current.json"), pointer).unwrap();
            let (fresh, retry) = Catalog::refresh(data, &Catalog::default()).unwrap();
            assert!(retry, "pointer={pointer}");
            assert_eq!(values(&fresh), ["Value1_0"]);
        }
    }
}

#[test]
fn what_is_left_out_is_counted_apart_from_what_may_come_back() {
    let (temp, mut registry, first) = fixture(3, 1);
    let data = temp.path();
    // How many are loaded and left out, and whether looking again can help.
    let load = || {
        let (catalog, _) = Catalog::refresh(data, &Catalog::default()).unwrap();
        let loaded = catalog.projects.len();
        (loaded, catalog.left_out(), catalog.pending())
    };
    assert_eq!(load(), (3, 0, false));
    assert!(!first.pending() && first.left_out() == 0);
    // The folder is away, as one on a volume that is not connected is.
    let root = registry.projects[0].root.clone();
    std::fs::rename(&root, data.join("away")).unwrap();
    assert_eq!(load(), (2, 1, true));
    // Another folder in its place does not become the approved one again.
    std::fs::create_dir(&root).unwrap();
    assert_eq!(load(), (2, 1, false));
    // A dictionary that cannot be read counts, also while its terms stay in
    // use.
    let file = data.join("project1/generation-1.json");
    std::fs::write(&file, "{").unwrap();
    assert_eq!(load(), (1, 2, true));
    let (kept, _) = Catalog::refresh(data, &first).unwrap();
    assert_eq!((kept.projects.len(), kept.left_out()), (2, 2));
    // An approval that is switched off does not, and neither does one that
    // has never been indexed.
    registry.projects[0].enabled = false;
    registry.save(data).unwrap();
    assert_eq!(load(), (1, 1, true));
    std::fs::remove_dir_all(data.join("project1")).unwrap();
    assert_eq!(load(), (1, 0, false));
}

#[test]
fn a_load_that_nobody_wants_any_more_ends_before_the_next_folder() {
    let (temp, _, previous) = fixture(3, 1);
    let data = temp.path();
    for looks in 0..=6 {
        let asked = Cell::new(0);
        let wanted = || asked.replace(asked.get() + 1) < looks;
        PARSES.set(0);
        let ended = Catalog::refresh_while(data, &Catalog::default(), &wanted);
        // It is asked before and after each look at a folder, and a
        // dictionary is read only after both.
        assert_eq!(PARSES.get(), looks / 2);
        if looks == 6 {
            let (catalog, _) = ended.unwrap();
            assert_eq!(catalog.projects.len(), previous.projects.len());
        } else {
            let ended = ended.err().unwrap().downcast::<LoadEnded>().unwrap();
            assert_eq!(ended, LoadEnded::Unwanted);
        }
    }
}

#[test]
fn terms_are_the_same_only_for_the_same_dictionaries_and_applications() {
    let (temp, mut registry, previous) = fixture(2, 1);
    let data = temp.path();
    let again = |previous: &Catalog| Catalog::refresh(data, previous).unwrap().0;
    let unchanged = again(&previous);
    assert!(unchanged.same_terms(&previous));
    // Monitoring offers nothing else to anybody.
    registry.projects[0].monitoring = true;
    registry.save(data).unwrap();
    assert!(again(&previous).same_terms(&previous));
    registry.projects[0].apps = vec!["other".into()];
    registry.save(data).unwrap();
    let rescoped = again(&previous);
    assert!(!rescoped.same_terms(&previous));
    publish(data, &registry.projects[..1], 2, 1);
    assert!(!again(&rescoped).same_terms(&rescoped));
    registry.projects[1].enabled = false;
    registry.save(data).unwrap();
    assert!(!again(&rescoped).same_terms(&rescoped));
}

#[test]
fn what_is_not_approved_any_more_leaves_without_a_look_at_any_folder() {
    let (temp, mut registry, _) = fixture(3, 1);
    registry.projects[1].apps.push("viewer".into());
    // An approval from before folders were bound.
    registry.projects[2].directory_binding = None;
    registry.save(temp.path()).unwrap();
    let (catalog, _) = Catalog::refresh(temp.path(), &Catalog::default()).unwrap();
    // Nothing below can come from a folder or a dictionary.
    drop(temp);
    let narrowed = |change: &dyn Fn(&mut Vec<Project>)| {
        let mut registry = registry.clone();
        change(&mut registry.projects);
        let left = catalog.narrowed(&registry)?;
        let left = left.projects.iter().map(|terms| {
            let number = terms.project.id.strip_prefix("project").unwrap();
            format!("{number}:{}", terms.project.apps.join(","))
        });
        Some(left.collect::<Vec<_>>().join(" "))
    };
    assert_eq!(catalog.projects.len(), 3);
    // None of these takes anything away, and nothing is added for them.
    assert_eq!(narrowed(&|_| ()), None);
    assert_eq!(narrowed(&|all| all[0].monitoring = true), None);
    assert_eq!(narrowed(&|all| all[0].apps.push("viewer".into())), None);
    assert_eq!(
        narrowed(&|all| {
            let readings = &mut all[0].readings;
            readings.insert("CacheRequest".into(), "キャッシュ".into());
        }),
        None
    );
    assert_eq!(
        narrowed(&|all| all[2].directory_binding = Some("bound".into())),
        None
    );
    let without_first = Some("1:editor,viewer 2:editor".to_owned());
    for change in [
        &(|all: &mut Vec<Project>| drop(all.remove(0))) as &dyn Fn(&mut Vec<Project>),
        &|all| all[0].enabled = false,
        &|all| all[0].apps = vec!["viewer".into()],
        // Another approval, or another folder, under the same name.
        &|all| all[0].approval = 91,
        &|all| all[0].root.push("other"),
        &|all| all[0].directory_binding = Some("other".into()),
    ] {
        assert_eq!(narrowed(change), without_first);
    }
    assert_eq!(
        narrowed(&|all| all[1].apps = vec!["terminal".into(), "viewer".into()]).unwrap(),
        "0:editor 1:viewer 2:editor"
    );
    assert_eq!(narrowed(&|all| all.clear()).unwrap(), "");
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
