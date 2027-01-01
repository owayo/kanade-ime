use kanade_indexer::{Catalog, Generation, Registry, read_json, write_json};
use std::{path::Path, process::Command};

fn run(data: &Path, analyzer: &Path, args: &[&str]) {
    let out = Command::new(env!("CARGO_BIN_EXE_kanade-indexer"))
        .env("KANADE_DATA_DIR", data)
        .env("KANADE_ASTRO_SIGHT", analyzer)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(windows)]
#[test]
#[ignore = "requires extended astro-sight; set KANADE_ASTRO_SIGHT"]
fn distinct_windows_project_ids_index_and_revoke_independently() {
    let analyzer = std::env::var_os("KANADE_ASTRO_SIGHT").expect("set KANADE_ASTRO_SIGHT");
    let analyzer = Path::new(&analyzer);
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let projects = data.join("kanade/projects");
    for (id, app, source) in [
        ("Alpha", "editor", "pub struct CacheRequest;"),
        ("Beta", "terminal", "pub struct JsonParser;"),
    ] {
        let root = temp.path().join(app);
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("sample.rs"), source).unwrap();
        run(
            &data,
            analyzer,
            &["approve", id, root.to_str().unwrap(), app],
        );
        run(&data, analyzer, &["index", id]);
    }
    let catalog = Catalog::load(&projects).unwrap();
    assert_eq!(
        catalog.lookup("editor", "キャッシュリクエスト"),
        ["CacheRequest"]
    );
    assert_eq!(
        catalog.lookup("terminal", "ジェイソンパーサー"),
        ["JsonParser"]
    );
    run(&data, analyzer, &["remove", "Alpha"]);
    let catalog = Catalog::load(&projects).unwrap();
    assert!(catalog.lookup("editor", "キャッシュリクエスト").is_empty());
    assert_eq!(
        catalog.lookup("terminal", "ジェイソンパーサー"),
        ["JsonParser"]
    );
}

#[test]
#[ignore = "requires extended astro-sight; set KANADE_ASTRO_SIGHT"]
fn approved_external_project_uses_word_readings_and_override_precedence() {
    let analyzer = std::env::var_os("KANADE_ASTRO_SIGHT").expect("set KANADE_ASTRO_SIGHT");
    let analyzer = Path::new(&analyzer);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let data = temp.path().join("data");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("sample.rs"), "pub struct CacheRequest;\npub struct DatabaseConnection;\npub struct HTTPClient;\npub struct Utf8;\npub struct JsonParser;\n").unwrap();
    run(
        &data,
        analyzer,
        &[
            "approve",
            "sample",
            root.to_str().unwrap(),
            "com.example.Editor",
        ],
    );
    let projects = data.join("kanade/projects");
    let mut registry = Registry::load(&projects).unwrap();
    registry.projects[0]
        .readings
        .insert("CacheRequest".into(), "キャッシュヨウキュウ".into());
    registry.save(&projects).unwrap();
    std::fs::write(root.join("baseline.rs"), "pub struct SettingsRegistry;\n").unwrap();
    // With no complete base, a requested incremental update must inventory all files.
    run(&data, analyzer, &["index", "sample", "sample.rs"]);
    let catalog = Catalog::load(&projects).unwrap();
    assert_eq!(
        catalog.lookup("com.example.Editor", "セッティングレジストリー"),
        ["SettingsRegistry"]
    );
    for (value, reading) in [
        ("CacheRequest", "キャッシュヨウキュウ"),
        ("DatabaseConnection", "データベースコネクション"),
        ("HTTPClient", "エイチティーティーピークライアント"),
        ("Utf8", "ユーティーエフエイト"),
        ("JsonParser", "ジェイソンパーサー"),
    ] {
        assert_eq!(catalog.lookup("com.example.Editor", reading), [value]);
        assert!(catalog.lookup("com.example.Other", reading).is_empty());
    }
    std::fs::remove_file(root.join("baseline.rs")).unwrap();
    run(&data, analyzer, &["index", "sample", "baseline.rs"]);
    std::fs::write(root.join("extra.rs"), "pub struct SettingsRegistry;\n").unwrap();
    run(&data, analyzer, &["index", "sample", "extra.rs"]);
    let catalog = Catalog::load(&projects).unwrap();
    assert_eq!(
        catalog.lookup("com.example.Editor", "セッティングレジストリー"),
        ["SettingsRegistry"]
    );
    assert_eq!(
        catalog.lookup("com.example.Editor", "キャッシュヨウキュウ"),
        ["CacheRequest"]
    );
    std::fs::remove_file(root.join("extra.rs")).unwrap();
    run(&data, analyzer, &["index", "sample", "extra.rs"]);
    assert!(
        Catalog::load(&projects)
            .unwrap()
            .lookup("com.example.Editor", "セッティングレジストリー")
            .is_empty()
    );
    let pointer = projects.join("sample/current.json");
    let before = std::fs::read(&pointer).unwrap();
    let failed = Command::new(env!("CARGO_BIN_EXE_kanade-indexer"))
        .env("KANADE_DATA_DIR", &data)
        .env("KANADE_ASTRO_SIGHT", temp.path().join("missing-analyzer"))
        .args(["index", "sample"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert_eq!(std::fs::read(pointer).unwrap(), before);
    run(&data, analyzer, &["remove", "sample"]);
    assert!(
        Catalog::load(&projects)
            .unwrap()
            .lookup("com.example.Editor", "キャッシュヨウキュウ")
            .is_empty()
    );
}

#[test]
#[ignore = "requires extended astro-sight; set KANADE_ASTRO_SIGHT"]
fn unchanged_cli_scan_restores_a_temporarily_missing_project() {
    let analyzer = std::env::var_os("KANADE_ASTRO_SIGHT").expect("set KANADE_ASTRO_SIGHT");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let data = temp.path().join("data");
    let projects = data.join("kanade/projects");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("sample.rs"), "pub struct CacheRequest;\n").unwrap();
    let cli = |args: &[&str]| run(&data, Path::new(&analyzer), args);
    cli(&["approve", "sample", root.to_str().unwrap(), "editor"]);
    cli(&["index", "sample"]);
    let before = Catalog::load(&projects).unwrap();
    let away = temp.path().join("away");
    std::fs::rename(&root, &away).unwrap();
    let (missing, _) = Catalog::refresh(&projects, &before).unwrap();
    assert!(missing.lookup("editor", "キャッシュリクエスト").is_empty());
    std::fs::rename(&away, &root).unwrap();

    #[cfg(not(windows))]
    let changes = kanade_indexer::watch::catalog_changes(&projects).unwrap();
    cli(&["index", "sample"]);
    #[cfg(not(windows))]
    assert!(changes.wait(std::time::Duration::from_secs(30)).unwrap());
    let current: u64 = read_json(&projects.join("sample/current.json")).unwrap();
    assert_eq!(current, 1);
    let (restored, retry) = Catalog::refresh(&projects, &missing).unwrap();
    assert!(!retry);
    assert_eq!(
        restored.lookup("editor", "キャッシュリクエスト"),
        ["CacheRequest"]
    );
}

#[test]
#[ignore = "requires extended astro-sight; set KANADE_ASTRO_SIGHT"]
fn partial_index_matches_full_after_changing_and_clearing_shared_readings() {
    let analyzer = std::env::var_os("KANADE_ASTRO_SIGHT").expect("set KANADE_ASTRO_SIGHT");
    let analyzer = Path::new(&analyzer);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let data = temp.path().join("data");
    let projects = data.join("kanade/projects");
    let folder = projects.join("sample");
    let current = || {
        let number = read_json::<u64>(&folder.join("current.json")).unwrap();
        folder.join(format!("generation-{number}.json"))
    };
    let snapshot = || read_json::<Generation>(&current()).unwrap();
    std::fs::create_dir(&root).unwrap();
    for file in ["a.rs", "b.rs"] {
        std::fs::write(root.join(file), "pub struct CacheRequest;\n").unwrap();
    }
    let cli = |args: &[&str]| run(&data, analyzer, args);
    cli(&["approve", "sample", root.to_str().unwrap(), "editor"]);
    cli(&["index", "sample"]);
    for (override_reading, expected, stale) in [
        (Some("キャッシュ"), "キャッシュ", "キャッシュリクエスト"),
        (Some("ヨウキュウ"), "ヨウキュウ", "キャッシュ"),
        (None, "キャッシュリクエスト", "ヨウキュウ"),
    ] {
        if let Some(reading) = override_reading {
            cli(&["reading", "sample", "CacheRequest", reading]);
        } else {
            cli(&["clear-reading", "sample", "CacheRequest"]);
        }
        cli(&["index", "sample", "a.rs"]);
        let partial = snapshot();
        let catalog = Catalog::load(&projects).unwrap();
        assert_eq!(catalog.lookup("editor", expected), ["CacheRequest"]);
        assert!(catalog.lookup("editor", stale).is_empty());
        cli(&["index", "sample"]);
        assert_eq!(partial.files, snapshot().files);
        assert_eq!(partial.generation, snapshot().generation);
    }

    // With matching overrides the unrequested file is reused.
    let previous = snapshot();
    std::fs::write(root.join("b.rs"), "pub struct JsonParser;\n").unwrap();
    cli(&["index", "sample", "a.rs"]);
    assert_eq!(snapshot().files, previous.files);
    assert_eq!(snapshot().generation, previous.generation);

    // Rewriting only the public fields simulates a generation without the digest.
    write_json(&current(), &snapshot()).unwrap();
    cli(&["index", "sample", "a.rs"]);
    assert_eq!(
        Catalog::load(&projects)
            .unwrap()
            .lookup("editor", "ジェイソンパーサー"),
        ["JsonParser"]
    );
}

#[test]
#[ignore = "requires extended astro-sight; make project-contract"]
fn reapproval_never_uses_orphaned_terms_and_missing_base_triggers_full_scan() {
    let analyzer = std::env::var_os("KANADE_ASTRO_SIGHT").expect("set KANADE_ASTRO_SIGHT");
    let analyzer = Path::new(&analyzer);
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first");
    let second = temp.path().join("second");
    let data = temp.path().join("data");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    std::fs::write(first.join("old.rs"), "pub struct CacheRequest;\n").unwrap();
    std::fs::write(second.join("one.rs"), "pub struct JsonParser;\n").unwrap();
    std::fs::write(second.join("two.rs"), "pub struct SettingsRegistry;\n").unwrap();
    run(
        &data,
        analyzer,
        &[
            "approve",
            "sample",
            first.to_str().unwrap(),
            "com.example.Editor",
        ],
    );
    run(&data, analyzer, &["index", "sample"]);
    let projects = data.join("kanade/projects");
    let mut registry = Registry::load(&projects).unwrap();
    let old_approval = registry.projects[0].approval;
    // Simulate a crash after durable revocation but before generation cleanup.
    registry.projects.clear();
    registry.save(&projects).unwrap();
    run(
        &data,
        analyzer,
        &[
            "approve",
            "sample",
            second.to_str().unwrap(),
            "com.example.Editor",
        ],
    );
    assert_ne!(
        Registry::load(&projects).unwrap().projects[0].approval,
        old_approval
    );
    assert!(
        Catalog::load(&projects)
            .unwrap()
            .lookup("com.example.Editor", "キャッシュリクエスト")
            .is_empty()
    );
    run(&data, analyzer, &["index", "sample", "one.rs"]);
    let catalog = Catalog::load(&projects).unwrap();
    assert_eq!(
        catalog.lookup("com.example.Editor", "ジェイソンパーサー"),
        ["JsonParser"]
    );
    assert_eq!(
        catalog.lookup("com.example.Editor", "セッティングレジストリー"),
        ["SettingsRegistry"]
    );
    let pointer = projects.join("sample/current.json");
    std::fs::write(&pointer, "{").unwrap();
    run(&data, analyzer, &["index", "sample", "one.rs"]);
    assert_eq!(
        Catalog::load(&projects)
            .unwrap()
            .lookup("com.example.Editor", "セッティングレジストリー"),
        ["SettingsRegistry"]
    );
}
