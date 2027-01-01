use std::{
    path::Path,
    process::{Command, Output},
};

#[path = "support/stand_in.rs"]
#[allow(dead_code)]
mod stand_in;

fn command(data: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kanade-indexer"))
        .env("KANADE_DATA_DIR", data)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn approval_rejects_storage_ancestors_and_descendants_without_saving() {
    use kanade_indexer::workflow::{ApprovalRequest, Service};
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let projects = data.join("kanade/projects");
    let file = projects.join("registry.json");
    // The CLI must also check the first approval, before storage exists.
    let approve = |root: &Path| {
        command(
            &data,
            &["approve", "sample", root.to_str().unwrap(), "editor"],
        )
    };
    assert!(!approve(temp.path()).status.success());
    assert!(!file.exists());

    let service = Service::start(projects.clone(), temp.path().join("missing"), || true).unwrap();
    let child = projects.join("child");
    std::fs::create_dir(&child).unwrap();
    for root in [temp.path(), &projects, &child] {
        assert!(
            service
                .prepare(ApprovalRequest {
                    revision: 0,
                    id: "sample".into(),
                    root: root.to_owned(),
                    apps: vec!["editor".into()],
                })
                .is_err()
        );
        assert!(!approve(root).status.success());
        assert!(!file.exists());
    }
}

#[test]
fn reading_rejects_control_characters_but_legacy_overrides_can_be_cleared() {
    use kanade_indexer::{
        Registry,
        management::ScopeQuery,
        overrides::{Query, page},
    };
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let projects = data.join("kanade/projects");
    let root = temp.path().join("source");
    std::fs::create_dir(&root).unwrap();
    assert!(
        command(
            &data,
            &["approve", "sample", root.to_str().unwrap(), "editor"]
        )
        .status
        .success()
    );
    let file = projects.join("registry.json");
    let original = std::fs::read(&file).unwrap();
    let key = "A\u{7f}B";
    assert!(
        !command(&data, &["reading", "sample", key, "ヨミ"])
            .status
            .success()
    );
    assert_eq!(std::fs::read(&file).unwrap(), original);

    let mut registry = Registry::load(&projects).unwrap();
    registry.projects[0]
        .readings
        .insert(key.into(), "ヨミ".into());
    registry.save(&projects).unwrap();
    assert!(
        command(&data, &["clear-reading", "sample", key])
            .status
            .success()
    );
    let query = Query {
        scope: ScopeQuery {
            revision: registry.revision + 1,
            id: "sample".into(),
            approval: registry.projects[0].approval,
        },
        offset: 0,
    };
    assert_eq!(page(&projects, query).unwrap().total, 0);
}

#[test]
fn remove_reports_incomplete_cleanup_and_retries_without_changing_the_registry() {
    use kanade_indexer::Registry;
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let projects = data.join("kanade").join("projects");
    let root = temp.path().join("source");
    std::fs::create_dir(&root).unwrap();
    assert!(
        command(
            &data,
            &["approve", "sample", root.to_str().unwrap(), "editor"]
        )
        .status
        .success()
    );
    let folder = projects.join("sample");
    std::fs::create_dir(&folder).unwrap();
    let unknown = folder.join("unrelated");
    std::fs::write(&unknown, "keep").unwrap();
    let generation = folder.join("generation-1.json");
    std::fs::write(&generation, "fixture").unwrap();
    let remove = || command(&data, &["remove", "sample"]);
    let rejected = remove();
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    let message = String::from_utf8_lossy(&rejected.stderr);
    assert!(message.contains(&folder.display().to_string()));
    assert!(message.contains("unrecognized"));
    assert!(Registry::load(&projects).unwrap().projects.is_empty());
    let file = projects.join("registry.json");
    let revoked = std::fs::read(&file).unwrap();
    assert!(!remove().status.success());
    assert!(generation.is_file() && unknown.is_file());
    std::fs::remove_file(unknown).unwrap();
    assert!(remove().status.success());
    assert!(!folder.exists());
    assert!(root.is_dir());
    assert_eq!(std::fs::read(file).unwrap(), revoked);
}

#[test]
#[ignore = "requires extended astro-sight; set KANADE_ASTRO_SIGHT"]
fn failed_pruning_warns_without_failing_the_published_index() {
    use kanade_indexer::{Catalog, read_json};
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let projects = data.join("kanade/projects");
    let root = temp.path().join("source");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("one.rs"), "pub struct CacheRequest;\n").unwrap();
    assert!(
        command(
            &data,
            &["approve", "sample", root.to_str().unwrap(), "editor"]
        )
        .status
        .success()
    );
    let folder = projects.join("sample");
    let blocked = folder.join("generation-1.json");
    std::fs::create_dir_all(&blocked).unwrap();
    std::fs::write(folder.join("current.json"), "2").unwrap();
    let result = command(&data, &["index", "sample"]);
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("warning"));
    assert!(blocked.is_dir());
    assert_eq!(read_json::<u64>(&folder.join("current.json")).unwrap(), 3);
    assert_eq!(
        Catalog::load(&projects)
            .unwrap()
            .lookup("editor", "キャッシュリクエスト"),
        ["CacheRequest"]
    );
}
#[test]
fn every_command_says_which_file_keeps_it_from_reading_the_approvals() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let root = temp.path().join("source");
    std::fs::create_dir(&root).unwrap();
    let root = root.to_str().unwrap();
    assert!(
        command(&data, &["approve", "sample", root, "editor"])
            .status
            .success()
    );
    // As the system writes it, for whoever looks for the file.
    let file = data.join("kanade").join("projects").join("registry.json");
    let saved = std::fs::read(&file).unwrap();
    let damaged = &saved[..saved.len() / 2];
    std::fs::write(&file, damaged).unwrap();
    for args in [
        &["list"][..],
        &["approve", "other", root, "editor"],
        &["index", "sample"],
        &["monitor", "sample"],
        &["disable", "sample"],
        &["remove", "sample"],
    ] {
        let refused = command(&data, args);
        assert!(!refused.status.success());
        let text = String::from_utf8_lossy(&refused.stderr);
        assert!(text.contains(&file.display().to_string()), "{text}");
        assert!(text.contains("restore that file, or move it away"));
        assert_eq!(std::fs::read(&file).unwrap(), damaged);
    }
    // Both ways out work.
    std::fs::rename(&file, temp.path().join("aside")).unwrap();
    assert!(command(&data, &["list"]).status.success());
    std::fs::write(&file, saved).unwrap();
    assert!(command(&data, &["remove", "sample"]).status.success());
}
#[test]
fn only_the_index_command_names_the_files_that_kept_it_from_completing() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let root = temp.path().join("source");
    std::fs::create_dir(&root).unwrap();
    let approved = command(
        &data,
        &["approve", "sample", root.to_str().unwrap(), "editor"],
    );
    assert!(approved.status.success());
    let analyzer = stand_in::StandIn::new(temp.path());
    let index = || {
        let output = Command::new(env!("CARGO_BIN_EXE_kanade-indexer"))
            .env("KANADE_DATA_DIR", &data)
            .env("KANADE_ASTRO_SIGHT", analyzer.program())
            .args(["index", "sample"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stderr).replace('\r', "");
        (output.status.success(), text)
    };
    let indexed = || {
        let listing = command(&data, &["list"]).stdout;
        let listing: serde_json::Value = serde_json::from_slice(&listing).unwrap();
        listing[0]["indexed"].clone()
    };
    analyzer.answer(
        r#"{"complete":false,"diagnostics":["parse diagnostics: src/one.rs",
            "oversized source: two.rs","parse diagnostics: three.rs"]}"#,
    );
    let (done, text) = index();
    assert!(!done);
    assert_eq!(
        text,
        "Error: source files are larger than the analyzer reads (1)\n  \
         oversized source: two.rs\n  parse diagnostics: src/one.rs\n  \
         parse diagnostics: three.rs\nThe dictionary was left as it was.\n"
    );
    // An approval without a dictionary can be told in the list.
    assert_eq!(indexed(), false);
    analyzer.answer(r#"{"complete":true,"files":[]}"#);
    assert_eq!(index(), (true, String::new()));
    assert_eq!(indexed(), true);
}
#[test]
fn both_approval_paths_reserve_disabled_project_ids_before_indexing() {
    use kanade_indexer::workflow::{ApprovalRequest, Service};
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let root = temp.path().join("first");
    let other = temp.path().join("second");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&other).unwrap();
    assert!(
        command(
            &data,
            &["approve", "Alpha", root.to_str().unwrap(), "editor"]
        )
        .status
        .success()
    );
    assert!(command(&data, &["disable", "Alpha"]).status.success());
    let projects = data.join("kanade/projects");
    let file = projects.join("registry.json");
    let original = std::fs::read(&file).unwrap();
    assert!(!projects.join("Alpha").exists());
    std::fs::create_dir(projects.join("Probe")).unwrap();
    let shared = projects.join("probe").try_exists().unwrap();
    let service = Service::start(projects.clone(), temp.path().join("missing"), || true).unwrap();
    let mut request = ApprovalRequest {
        revision: kanade_indexer::Registry::load(&projects).unwrap().revision,
        id: "alpha".into(),
        root: other.clone(),
        apps: vec!["terminal".into()],
    };
    assert_eq!(service.prepare(request.clone()).is_err(), shared);
    request.id = "Beta".into();
    assert!(service.prepare(request).is_ok());
    assert_eq!(std::fs::read(&file).unwrap(), original);
    let approved = command(
        &data,
        &["approve", "alpha", other.to_str().unwrap(), "terminal"],
    );
    assert_eq!(approved.status.success(), !shared);
    if shared {
        assert_eq!(std::fs::read(&file).unwrap(), original);
    }
}
#[test]
fn project_application_ids_must_fit_the_input_context() {
    use kanade_indexer::workflow::{ApprovalRequest, Service};
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let root = temp.path().join("project");
    std::fs::create_dir(&root).unwrap();
    let projects = data.join("kanade/projects");
    let service = Service::start(projects.clone(), temp.path().join("missing"), || true).unwrap();
    // Same paths as kanade-tip's application_paths_are_bounded_in_utf8_before_reading_context.
    let path = |suffix: &str| format!(r"C:\{}\input{suffix}.exe", "あ".repeat(81));
    let (valid, long) = (path(""), path("2"));
    assert_eq!((valid.len(), long.len()), (256, 257));
    let request = |app: &str| ApprovalRequest {
        revision: 0,
        id: "sample".into(),
        root: root.clone(),
        apps: vec![app.into()],
    };
    assert!(service.prepare(request(&long)).is_err());
    assert_eq!(
        service.prepare(request(&valid)).unwrap().apps,
        [valid.as_str()]
    );

    let folder = root.to_str().unwrap();
    let rejected = command(&data, &["approve", "sample", folder, &long]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("256 UTF-8 bytes"));
    assert!(
        command(&data, &["approve", "sample", folder, &valid])
            .status
            .success()
    );
    let rejected = command(&data, &["apps", "sample", &valid, &long]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("256 UTF-8 bytes"));
    let registry = kanade_indexer::Registry::load(&projects).unwrap();
    assert_eq!(registry.projects[0].apps, [valid]);
}
#[test]
fn project_management_changes_only_approved_state_and_rejects_invalid_edits() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let root = temp.path().join("project");
    std::fs::create_dir(&root).unwrap();
    assert!(
        command(
            &data,
            &[
                "approve",
                "sample",
                root.to_str().unwrap(),
                "com.example.Editor"
            ]
        )
        .status
        .success()
    );
    let list = command(&data, &["list"]);
    let view: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(view[0]["id"], "sample");
    assert_eq!(view[0]["apps"], serde_json::json!(["com.example.Editor"]));
    assert_eq!(view[0]["enabled"], true);
    assert!(view[0].get("approval").is_none());
    let file = data.join("kanade/projects/registry.json");
    let original = std::fs::read(&file).unwrap();
    for args in [
        vec!["reading", "missing", "CacheRequest", "キャッシュ"],
        vec!["reading", "sample", "CacheRequest", "invalid-reading"],
        vec!["reading", "sample", "two words", "キャッシュ"],
        vec!["apps", "sample"],
        vec!["apps", "sample", ""],
        vec!["disable", "sample", "extra"],
        vec!["remove", "sample", "extra"],
    ] {
        assert!(!command(&data, &args).status.success());
        assert_eq!(std::fs::read(&file).unwrap(), original);
    }
    for args in [
        vec!["reading", "sample", "CacheRequest", "キャッシュヨウキュウ"],
        vec![
            "apps",
            "sample",
            "com.example.Terminal",
            "com.example.Editor",
        ],
        vec!["disable", "sample"],
    ] {
        assert!(command(&data, &args).status.success());
    }
    let projects = data.join("kanade/projects");
    let registry = kanade_indexer::Registry::load(&projects).unwrap();
    let project = &registry.projects[0];
    assert!(!project.enabled);
    assert_eq!(project.apps, ["com.example.Terminal", "com.example.Editor"]);
    assert_eq!(project.readings["CacheRequest"], "キャッシュヨウキュウ");
    assert!(command(&data, &["enable", "sample"]).status.success());
    assert!(
        command(&data, &["clear-reading", "sample", "CacheRequest"])
            .status
            .success()
    );
    let project = kanade_indexer::Registry::load(&projects)
        .unwrap()
        .projects
        .remove(0);
    assert!(project.enabled && project.readings.is_empty());
    assert!(command(&data, &["remove", "sample"]).status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&command(&data, &["list"]).stdout).unwrap(),
        serde_json::json!([])
    );
}

#[test]
fn monitoring_is_explicit_bound_to_the_approval_and_visible_without_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    assert!(
        command(
            &data,
            &["approve", "sample", source.to_str().unwrap(), "editor"]
        )
        .status
        .success()
    );
    let saved = || {
        let status = command(&data, &["monitor", "sample", "status"]);
        assert!(status.status.success());
        serde_json::from_slice::<serde_json::Value>(&status.stdout).unwrap()
    };
    assert_eq!(saved()["monitoring"], false);
    let registry = data.join("kanade/projects/registry.json");
    let original = std::fs::read(&registry).unwrap();
    for args in [
        &["monitor", "unknown", "on"][..],
        &["monitor", "sample", "yes"],
        &["monitor", "sample", "on", "extra"],
    ] {
        assert!(!command(&data, args).status.success());
        assert_eq!(std::fs::read(&registry).unwrap(), original);
    }
    let on = || {
        command(&data, &["monitor", "sample", "on"])
            .status
            .success()
    };
    if cfg!(windows) {
        assert!(!on());
        assert_eq!(std::fs::read(&registry).unwrap(), original);
        return;
    }
    assert!(on());
    assert_eq!(saved()["monitoring"], true);
    assert!(command(&data, &["disable", "sample"]).status.success());
    assert!(!on());
    assert_eq!(saved()["enabled"], false);
    assert!(command(&data, &["enable", "sample"]).status.success());
    let list: serde_json::Value =
        serde_json::from_slice(&command(&data, &["list"]).stdout).unwrap();
    assert_eq!(list[0]["monitoring"], true);
    assert!(
        command(&data, &["monitor", "sample", "off"])
            .status
            .success()
    );
    assert_eq!(saved()["monitoring"], false);
    std::fs::rename(&source, dir.path().join("previous")).unwrap();
    std::fs::create_dir(&source).unwrap();
    assert!(!on());
    assert!(
        !command(&data, &["reading", "sample", "Cache", "キャッシュ"])
            .status
            .success()
    );
}

#[test]
fn the_cli_rejects_control_characters_and_edits_to_disabled_projects() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    assert!(
        command(
            &data,
            &["approve", "sample", source.to_str().unwrap(), "editor"]
        )
        .status
        .success()
    );
    assert!(
        !command(&data, &["reading", "sample", "A\u{7f}B", "エー"])
            .status
            .success()
    );
    let projects = data.join("kanade/projects");
    let mut old = kanade_indexer::Registry::load(&projects).unwrap();
    old.projects[0]
        .readings
        .insert("A\u{7f}B".into(), "エー".into());
    old.save(&projects).unwrap();
    assert!(
        command(&data, &["clear-reading", "sample", "A\u{7f}B"])
            .status
            .success()
    );
    assert!(
        kanade_indexer::Registry::load(&projects).unwrap().projects[0]
            .readings
            .is_empty()
    );
    assert!(command(&data, &["disable", "sample"]).status.success());
    assert!(
        !command(&data, &["reading", "sample", "Cache", "キャッシュ"])
            .status
            .success()
    );
}
