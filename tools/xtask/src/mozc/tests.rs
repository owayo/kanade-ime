use super::*;

#[test]
fn only_numeric_tags_are_releases_and_annotated_tags_are_peeled() -> Result<()> {
    let sha = "a".repeat(40);
    let tag = "b".repeat(40);
    let ignored = format!(
        "{tag}\trefs/tags/2018-02-26\n{tag}\trefs/tags/4.0.0-rc1\n\
         {tag}\trefs/tags/4.0.0.102\n{tag}\trefs/heads/5.0.0\n\
         {tag}\trefs/tags/v4.0.1\n{tag}\trefs/tags/4.0.0-beta\n"
    );
    assert!(select(&ignored).is_err());
    let refs = format!(
        "{ignored}{sha}\trefs/tags/3.10.1^{{}}\n\
         {tag}\trefs/tags/3.10.1\n{tag}\trefs/tags/3.9.9999\n"
    );
    let release = select(&refs)?;
    assert_eq!(release.tag, "3.10.1");
    assert_eq!(release.commit, sha);
    let light = select(&format!("{refs}{tag}\trefs/tags/3.10.11\n"))?;
    assert_eq!(light.tag, "3.10.11");
    assert_eq!(light.commit, tag);
    assert!(select("bad\trefs/tags/4.0.0").is_err());
    Ok(())
}

fn init(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    git(dir, &["init", "-q"])?;
    for (key, value) in [
        ("user.name", "Test"),
        ("user.email", "test@example.com"),
        ("commit.gpgsign", "false"),
        ("tag.gpgsign", "false"),
        ("core.autocrlf", "false"),
    ] {
        git(dir, &["config", key, value])?;
    }
    Ok(())
}

fn release(upstream: &Path, build: u32, fields: &str) -> Result<String> {
    let src = upstream.join("src");
    fs::create_dir_all(src.join("protocol"))?;
    fs::write(
        src.join("version.bzl"),
        format!(
            "MAJOR = 3\nMINOR = 1\nBUILD_OSS = {build}\nENGINE_VERSION = 2\nDATA_VERSION = {build}\n"
        ),
    )?;
    for name in PROTOS {
        let message = if name == "commands" {
            format!("message Command {{ {fields} }}")
        } else {
            String::new()
        };
        fs::write(
            src.join(format!("protocol/{name}.proto")),
            format!("syntax = \"proto2\";\npackage mozc;\n{message}\n"),
        )?;
    }
    git(upstream, &["add", "src"])?;
    git(upstream, &["commit", "-qm", "release"])?;
    git(
        upstream,
        &["tag", "-am", "release", &format!("3.1.{build}")],
    )?;
    git(upstream, &["rev-parse", "HEAD"])
}

const FIELD: &str = "optional int32 id = 1;";
const IPC_PROTO: &str =
    "syntax = \"proto3\"; package kanade; message Hello { uint32 version = 1; }";

// 一時リポジトリだけで取得、サブモジュールの切り替え、生成と失敗時の復元を試す。
fn fixture(dir: &Path) -> Result<(PathBuf, String)> {
    let root = dir.join("parent");
    let upstream = dir.join("upstream");
    init(&root)?;
    init(&upstream)?;
    release(&upstream, 1, FIELD)?;
    let url = upstream.to_str().unwrap().replace('\\', "/");
    git(
        &root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &url,
            SUBMODULE,
        ],
    )?;
    let src = root.join(SUBMODULE);
    git(&src, &["checkout", "--detach"])?;
    fs::create_dir(root.join("proto"))?;
    fs::write(root.join("proto/kanade.proto"), IPC_PROTO)?;
    generate(&root, &root)?;
    fs::create_dir(root.join("locks"))?;
    fs::write(
        root.join(LOCK),
        toml::to_string_pretty(&mozc_lock(&src, "9.0.2")?)?,
    )?;
    git(&root, &["add", "locks", "crates", "proto"])?;
    git(&root, &["commit", "-qm", "pin"])?;
    Ok((root, url))
}

#[test]
fn verify_detects_stale_ipc_bindings_without_regenerating_in_place() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (root, _) = fixture(dir.path())?;
    verify(&root)?;
    let bindings = root.join(IPC_GENERATED).join("kanade.rs");
    let original = fs::read(&bindings)?;
    let proto = root.join("proto/kanade.proto");
    let edited = IPC_PROTO.replace('}', "bool feature = 2; }");
    fs::write(&proto, &edited)?;
    let error = verify(&root).unwrap_err();
    assert!(error.to_string().contains("kanade.rs"), "{error:#}");
    assert_eq!(fs::read(&bindings)?, original);
    assert_eq!(fs::read_to_string(&proto)?, edited);
    Ok(())
}

#[test]
fn verify_rejects_modified_missing_and_extra_generated_files_without_writing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (root, _) = fixture(dir.path())?;
    for path in [
        root.join(IPC_GENERATED).join("kanade.rs"),
        root.join(GENERATED).join("mozc.rs"),
        root.join(GENERATED).join("mozc-descriptor.bin"),
    ] {
        let name = path.file_name().unwrap().to_str().unwrap();
        let original = fs::read(&path)?;
        fs::write(&path, "local edits")?;
        let error = verify(&root).unwrap_err();
        assert!(error.to_string().contains(name), "{error:#}");
        assert_eq!(fs::read_to_string(&path)?, "local edits");
        fs::remove_file(&path)?;
        let error = verify(&root).unwrap_err();
        assert!(error.to_string().contains(name), "{error:#}");
        assert!(!path.exists());
        fs::write(&path, original)?;
    }
    let extra = root.join(GENERATED).join("obsolete.rs");
    fs::write(&extra, "obsolete")?;
    let error = verify(&root).unwrap_err();
    assert!(error.to_string().contains("obsolete.rs"), "{error:#}");
    assert_eq!(fs::read_to_string(&extra)?, "obsolete");
    Ok(())
}

#[test]
fn updates_only_the_tagged_commit_lock_and_generated_bindings() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (root, url) = fixture(dir.path())?;
    let upstream = Path::new(&url);
    let new = release(
        upstream,
        2,
        &format!("{FIELD} optional string label = 2; message New {{ required int32 id = 1; }}"),
    )?;
    git(upstream, &["commit", "--allow-empty", "-qm", "unreleased"])?;
    git(upstream, &["tag", "3.1.3-rc1"])?;
    update(&root, &url, true)?;
    assert!(git(&root, &["status", "--porcelain"])?.is_empty());
    update(&root, &url, false)?;
    assert_eq!(git(&root.join(SUBMODULE), &["rev-parse", "HEAD"])?, new);
    let lock: toml::Value = toml::from_str(&fs::read_to_string(root.join(LOCK))?)?;
    assert_eq!(lock["mozc"]["tag"].as_str(), Some("3.1.2"));
    assert_eq!(lock["mozc"]["data_version"].as_integer(), Some(2));
    assert_eq!(lock["mozc"]["bazel"].as_str(), Some("9.0.2"));
    assert!(fs::read_to_string(root.join(GENERATED).join("mozc.rs"))?.contains("pub label:"));
    assert!(git(&root, &["diff", "--cached", "--name-only"])?.is_empty());
    verify(&root)?;
    update(&root, &url, false)?;
    Ok(())
}

#[test]
fn rejects_a_new_required_field_in_an_existing_message_and_restores_the_pin() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (root, url) = fixture(dir.path())?;
    release(
        Path::new(&url),
        2,
        &format!("{FIELD} required string label = 2;"),
    )?;
    let error = update(&root, &url, false).unwrap_err();
    assert!(error.to_string().contains("mozc.Command.2"), "{error:#}");
    verify(&root)?;
    assert!(git(&root, &["status", "--porcelain"])?.is_empty());
    Ok(())
}

#[test]
fn probe_checks_new_fields_in_existing_nested_messages() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let upstream = root.join("upstream");
    init(&upstream)?;
    let fields = |extra: &str| format!("message Detail {{ required int32 id = 1; {extra} }}");
    release(&upstream, 1, &fields(""))?;
    generate_mozc(&upstream.join("src"), &root.join(GENERATED))?;

    release(&upstream, 2, &fields("optional string label = 2;"))?;
    protocol::check(root, &upstream)?;
    release(&upstream, 3, &fields("required string label = 2;"))?;
    let error = protocol::check(root, &upstream).unwrap_err();
    assert!(
        error.to_string().contains("mozc.Command.Detail.2"),
        "{error:#}"
    );
    Ok(())
}

#[test]
fn refuses_a_retargeted_or_older_tag() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (root, url) = fixture(dir.path())?;
    let upstream = Path::new(&url);
    git(upstream, &["commit", "--allow-empty", "-qm", "changed"])?;
    git(upstream, &["tag", "-f", "3.1.1"])?;
    let error = update(&root, &url, false).unwrap_err();
    assert!(error.to_string().contains("moved Mozc tag"), "{error:#}");
    git(upstream, &["tag", "-d", "3.1.1"])?;
    git(upstream, &["tag", "3.1.0"])?;
    let error = update(&root, &url, false).unwrap_err();
    assert!(error.to_string().contains("downgrade"), "{error:#}");
    assert!(git(&root, &["status", "--porcelain"])?.is_empty());
    Ok(())
}

#[test]
fn rejects_dirty_outputs_and_restores_the_pin_on_incompatible_protocol() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (root, url) = fixture(dir.path())?;
    release(Path::new(&url), 2, "optional string id = 1;")?;
    let file = root.join(GENERATED).join("mozc.rs");
    let before = fs::read(&file)?;
    fs::write(&file, "local edits")?;
    let error = update(&root, &url, false).unwrap_err();
    assert!(error.to_string().contains("mozc.rs"), "{error:#}");
    assert_eq!(fs::read_to_string(&file)?, "local edits");
    fs::write(file, before)?;

    let lock = root.join(LOCK);
    let before = fs::read_to_string(&lock)?;
    fs::write(&lock, format!("{before}\n# local edits\n"))?;
    let error = update(&root, &url, false).unwrap_err();
    assert!(
        error.to_string().contains("pending Mozc changes"),
        "{error:#}"
    );
    fs::write(lock, before)?;
    let error = update(&root, &url, false).unwrap_err();
    assert!(
        error.to_string().contains("incompatible protocol"),
        "{error:#}"
    );
    verify(&root)?;
    assert!(git(&root, &["status", "--porcelain"])?.is_empty());
    Ok(())
}
