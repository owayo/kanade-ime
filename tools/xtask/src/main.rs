use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};
mod analyzer;
mod contract;
mod dictionary;
mod emoji;
mod install;
mod mozc;
mod notices;
mod package;
mod privacy;
mod protocol;
mod version;
mod windows_package;

fn run(command: &mut Command) -> Result<()> {
    ensure!(command.status()?.success(), "command failed");
    Ok(())
}
fn output(command: &mut Command) -> Result<String> {
    let out = command.output()?;
    ensure!(out.status.success(), "command failed");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}
/// The checkout every task reads, writes and runs Cargo in.
///
/// `.cargo/config.toml` sets `KANADE_WORKSPACE_ROOT` to the checkout Cargo was
/// started in, and reading it at compile time makes Cargo rebuild xtask when
/// it changes. Freshness is otherwise judged by modification times, so a
/// target directory shared with or copied from another checkout could run that
/// checkout's xtask, with its own root compiled in, against this one.
fn root() -> Result<PathBuf> {
    let started = std::env::var_os("CARGO_MANIFEST_DIR");
    checkout(
        option_env!("KANADE_WORKSPACE_ROOT"),
        Path::new(env!("CARGO_MANIFEST_DIR")),
        started.as_deref().map(Path::new),
    )
}
/// Confirms that xtask was compiled from the sources of the checkout that
/// `.cargo/config.toml` named (`configured`), and that Cargo started it for
/// that checkout. `built` is the manifest directory compiled in; `started` is
/// the one Cargo sets for `cargo run`, absent when xtask is started directly.
fn checkout(configured: Option<&str>, built: &Path, started: Option<&Path>) -> Result<PathBuf> {
    let configured = configured.context(
        "KANADE_WORKSPACE_ROOT was not set when xtask was compiled; run `cargo xtask` inside the checkout",
    )?;
    // Cargo gives an absolute path ending in `.`. Keep its ordinary Windows
    // spelling for protoc rather than the canonical one.
    let root: PathBuf = Path::new(configured).components().collect();
    let canonical = fs::canonicalize(&root)
        .with_context(|| format!("xtask was compiled for {}", root.display()))?;
    let workspace = |manifest: &Path| {
        manifest
            .ancestors()
            .nth(2)
            .map(Path::to_owned)
            .context("xtask manifest outside a workspace")
    };
    let same = |workspace: &Path| fs::canonicalize(workspace).is_ok_and(|path| path == canonical);
    let built = workspace(built)?;
    ensure!(
        same(&built),
        "xtask was compiled from {} to check {}; run `cargo xtask` inside the checkout to check",
        built.display(),
        root.display()
    );
    if let Some(started) = started {
        let started = workspace(started)?;
        ensure!(
            same(&started),
            "Cargo started an xtask compiled for {} to check {}; run `cargo xtask` inside the checkout to check",
            root.display(),
            started.display()
        );
    }
    Ok(root)
}
/// Where `check` builds Clippy and test output: a directory of its own for
/// each checkout. Output that Cargo judges fresh by modification time was then
/// built from this checkout, even in a target directory shared with or copied
/// from another one. On Windows it also keeps the tests, which build the xtask
/// executable, from replacing the copy that is running.
fn check_target(target: &Path, root: &Path) -> Result<PathBuf> {
    let digest = Sha256::digest(fs::canonicalize(root)?.as_os_str().as_encoded_bytes());
    let name: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    Ok(target.join("xtask-check").join(name))
}
fn hash(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut file = fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let len = file.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        digest.update(&buffer[..len]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}
fn generate_mozc(src: &Path, target: &Path) -> Result<()> {
    let compiler = protoc_bin_vendored::protoc_bin_path()?;
    fs::create_dir_all(target)?;
    let protos: Vec<_> = mozc::PROTOS
        .iter()
        .map(|p| src.join(format!("protocol/{p}.proto")))
        .collect();
    prost_build::Config::new()
        .protoc_executable(compiler)
        .out_dir(target)
        .file_descriptor_set_path(target.join("mozc-descriptor.bin"))
        .compile_protos(&protos, &[src])?;
    Ok(())
}
const IPC_GENERATED: &str = "crates/kanade-ipc/src/generated";

fn generate(root: &Path, output: &Path) -> Result<()> {
    generate_mozc(
        &root.join("third_party/mozc/src"),
        &output.join(mozc::GENERATED),
    )?;
    let target = output.join(IPC_GENERATED);
    fs::create_dir_all(&target)?;
    prost_build::Config::new()
        .protoc_executable(protoc_bin_vendored::protoc_bin_path()?)
        .out_dir(target)
        .type_attribute(".", "#[derive(serde::Serialize, serde::Deserialize)]")
        .field_attribute(
            "kanade.Management.correction_dictionary",
            "#[serde(default)]",
        )
        .field_attribute("kanade.Hello.management_only", "#[serde(default)]")
        .field_attribute("kanade.Welcome.space_event", "#[serde(default)]")
        .field_attribute("kanade.KeyPolicySummary.idle_space", "#[serde(default)]")
        .field_attribute("kanade.Key.keypad", "#[serde(default)]")
        .field_attribute("kanade.KeyPolicySummary.keypad_policy", "#[serde(default)]")
        .field_attribute("kanade.CandidateItem.ai_recommended", "#[serde(default)]")
        .field_attribute("kanade.CandidatePage.suggestion", "#[serde(default)]")
        .field_attribute("kanade.CandidatePage.live_delay_ms", "#[serde(default)]")
        .field_attribute(
            "kanade.CandidatePage.suggestion_selected",
            "#[serde(default)]",
        )
        .field_attribute(
            "kanade.CandidatePage.refinement_outcome",
            "#[serde(default)]",
        )
        .field_attribute(
            "kanade.CandidateUpdate.refinement_outcome",
            "#[serde(default)]",
        )
        .compile_protos(&[root.join("proto/kanade.proto")], &[root.join("proto")])?;
    Ok(())
}
fn generated_files(dir: &Path) -> Result<BTreeSet<OsString>> {
    fs::read_dir(dir)
        .with_context(|| format!("cannot read generated files in {}", dir.display()))?
        .map(|file| Ok(file?.file_name()))
        .collect()
}

fn verify_generated(root: &Path) -> Result<()> {
    let temp = tempfile::tempdir()?;
    generate(root, temp.path())?;
    for dir in [mozc::GENERATED, IPC_GENERATED] {
        let mut files = generated_files(&root.join(dir))?;
        for name in generated_files(&temp.path().join(dir))? {
            let path = Path::new(dir).join(&name);
            ensure!(
                files.remove(&name)
                    && fs::read(root.join(&path))? == fs::read(temp.path().join(&path))?,
                "missing or outdated generated file {}. Run `cargo xtask generate`",
                path.display()
            );
        }
        if let Some(name) = files.first() {
            bail!(
                "unexpected generated file {}",
                Path::new(dir).join(name).display()
            );
        }
    }
    Ok(())
}

fn verify(root: &Path) -> Result<()> {
    let lock: toml::Value = toml::from_str(&fs::read_to_string(root.join(mozc::LOCK))?)?;
    let src = root.join("third_party/mozc");
    let commit = output(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&src),
    )?;
    ensure!(
        lock["mozc"]["commit"].as_str() == Some(&commit),
        "Mozc commit differs from lock"
    );
    ensure!(
        output(
            Command::new("git")
                .args(["status", "--porcelain", "--untracked-files=all"])
                .current_dir(&src)
        )?
        .is_empty(),
        "Mozc working tree is modified"
    );
    for (path, expected) in lock["proto"].as_table().context("proto hashes missing")? {
        ensure!(
            Some(hash(&src.join("src").join(path))?.as_str()) == expected.as_str(),
            "proto hash mismatch: {path}"
        );
    }
    verify_generated(root)
}
fn windows_tool_path(path: &str) -> String {
    let path = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
    };
    path.replace('\\', "/")
}

fn external_tool_path(path: &Path) -> Result<String> {
    let path = path.to_str().context("external tool path must be UTF-8")?;
    Ok(if cfg!(windows) {
        windows_tool_path(path)
    } else {
        path.to_owned()
    })
}

fn bazel_value_line(stdout: &str) -> Result<&str> {
    // The pinned Windows wrapper prints these diagnostics on stdout.
    let mut paths = stdout.lines().filter(|line| {
        !line.is_empty()
            && !["BAZEL_LLVM=", "BAZEL_REAL=", "BAZEL_VC="]
                .iter()
                .any(|prefix| line.starts_with(prefix))
    });
    let path = paths.next().context("Bazel did not return a value")?;
    ensure!(
        paths.next().is_none(),
        "Bazel returned ambiguous value output"
    );
    Ok(path)
}

fn bazel_command(workspace: &Path, version: &str) -> Command {
    let mut command = Command::new("bazelisk");
    command
        .env("USE_BAZEL_VERSION", version)
        .current_dir(workspace);
    if cfg!(windows) {
        // Override Mozc's startup flag before the subcommand, including for
        // info and shutdown, so every invocation uses the same Bazel server.
        command.arg("--nowindows_enable_symlinks");
        if std::env::var_os("BAZEL_LLVM").is_none()
            && let Some(bin) = std::env::var_os("LIBCLANG_PATH").map(PathBuf::from)
            && let Some(llvm) = bin.parent()
            && llvm.join("bin/clang-cl.exe").is_file()
        {
            command.env("BAZEL_LLVM", llvm);
        }
    }
    command
}

fn build_bazel_target(
    workspace: &Path,
    version: &str,
    target: &str,
    options: &[&str],
) -> Result<PathBuf> {
    let mut options = options.to_vec();
    if cfg!(windows) {
        // Use manifests for runfiles. The pinned rules_cc also takes the last
        // word of clang-cl -v as its version, which can be a Git hash. In that
        // case /showIncludes rejects Clang's own headers as undeclared inputs.
        options.extend([
            "--noenable_runfiles",
            "--features=-parse_showincludes",
            "--host_features=-parse_showincludes",
        ]);
    }
    run(bazel_command(workspace, version)
        .args(["build", target])
        .args(&options))?;
    let files = output(
        bazel_command(workspace, version)
            .args(["cquery", target, "--output=files"])
            .args(&options),
    )?;
    let execution_root =
        output(bazel_command(workspace, version).args(["info", "execution_root"]))?;
    let file = bazel_value_line(&files).context("cannot read Bazel target output")?;
    let execution_root =
        bazel_value_line(&execution_root).context("cannot read Bazel execution root")?;
    let path = PathBuf::from(execution_root).join(file);
    path.canonicalize().with_context(|| {
        format!("cannot resolve Bazel output: execution_root={execution_root:?}, file={file:?}")
    })
}

#[cfg(windows)]
fn clear_readonly(path: &Path) -> Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    if permissions.readonly() {
        // On Windows this changes FILE_ATTRIBUTE_READONLY only.
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

// Explicit build-tool rehearsal; ordinary Cargo builds and tests never run it.
fn check_bazel_paths(root: &Path) -> Result<()> {
    let lock: toml::Value = toml::from_str(&fs::read_to_string(root.join(mozc::LOCK))?)?;
    let version = lock["mozc"]["bazel"]
        .as_str()
        .context("Bazel lock missing")?;
    let fixture = root.join("artifacts/bazel path fixture");
    fs::create_dir_all(&fixture)?;
    // Reuse the unchanged upstream wrapper so Windows exercises its stdout.
    for file in [
        ".bazeliskrc",
        "bazel/bazel_wrapper/bazel.bat",
        "build_tools/vs_util.py",
    ] {
        let destination = fixture.join(file);
        fs::create_dir_all(destination.parent().context("fixture parent missing")?)?;
        fs::copy(root.join("third_party/mozc/src").join(file), destination)?;
    }
    fs::write(
        fixture.join("MODULE.bazel"),
        "module(name = \"path_fixture\")\n",
    )?;
    if cfg!(windows) {
        // Reproduce the upstream settings even on machines without Developer Mode.
        fs::write(
            fixture.join(".bazelrc"),
            "startup --windows_enable_symlinks\ncommon --enable_runfiles\n",
        )?;
    }
    fs::write(fixture.join("input.txt"), b"build fixture\n")?;
    fs::write(
        fixture.join("BUILD.bazel"),
        r#"genrule(
    name = "worker",
    srcs = ["input.txt"],
    outs = ["external/+local_repository+kanade_worker/kanade-mozc-worker.exe"],
    cmd = "cat $(location input.txt) > $@",
    cmd_bat = "type \"$(location input.txt)\" > \"$@\"",
)
"#,
    )?;
    let result = (|| -> Result<()> {
        let git_source = fixture.join("git source");
        let git_clone = fixture.join("git clone");
        fs::create_dir_all(&git_source)?;
        run(Command::new("git")
            .args(["init", "--quiet"])
            .arg(external_tool_path(&git_source)?))?;
        run(Command::new("git")
            .args(["clone", "--no-checkout"])
            .arg(external_tool_path(&git_source)?)
            .arg(external_tool_path(&git_clone)?))?;
        ensure!(
            git_clone.join(".git").is_dir(),
            "Git clone fixture is missing"
        );
        println!("Git clone accepted external tool paths");
        let source = build_bazel_target(
            &fixture,
            version,
            "//:worker",
            &["--symlink_prefix=/", "--jobs=2"],
        )?;
        let stage = fixture.join("staged/artifacts/mozc");
        fs::create_dir_all(&stage)?;
        let staged = stage.join("kanade-mozc-worker.exe.next");
        fs::copy(&source, &staged)
            .with_context(|| format!("cannot copy {source:?} to {staged:?}"))?;
        ensure!(
            fs::read_to_string(&staged)?.replace("\r\n", "\n") == "build fixture\n",
            "staged fixture differs"
        );
        #[cfg(windows)]
        clear_readonly(&staged)?;
        Ok(())
    })();
    let shutdown = run(bazel_command(&fixture, version).arg("shutdown"));
    result?;
    shutdown?;
    fs::remove_dir_all(fixture)?;
    println!("Bazel output staging without workspace links passed");
    Ok(())
}

fn build_worker(root: &Path) -> Result<()> {
    verify(root)?;
    let lock: toml::Value = toml::from_str(&fs::read_to_string(root.join(mozc::LOCK))?)?;
    let bazel = lock["mozc"]["bazel"]
        .as_str()
        .context("Bazel lock missing")?;
    let injected = format!(
        "--inject_repository=kanade_worker={}",
        external_tool_path(&root.join("mozc-worker"))?
    );
    let src = root.join("third_party/mozc/src");
    let path = build_bazel_target(
        &src,
        bazel,
        "@kanade_worker//:kanade-mozc-worker",
        &[
            &injected,
            "--check_visibility=false",
            "--compilation_mode=opt",
            "--jobs=6",
            "--symlink_prefix=/",
        ],
    )?;
    let name = if cfg!(windows) {
        "kanade-mozc-worker.exe"
    } else {
        "kanade-mozc-worker"
    };
    let target = root.join("artifacts/mozc");
    fs::create_dir_all(&target)?;
    let temporary = target.join(format!("{name}.next"));
    if temporary.exists() {
        fs::remove_file(&temporary)?;
    }
    fs::copy(&path, &temporary).with_context(|| {
        format!("cannot stage the Bazel worker output: {path:?} to {temporary:?}")
    })?;
    #[cfg(windows)]
    if target.join(name).is_file() {
        clear_readonly(&target.join(name))?;
    }
    fs::rename(temporary, target.join(name))?;
    fs::copy(
        root.join("third_party/mozc/LICENSE"),
        target.join("LICENSE.mozc"),
    )?;
    let credits = src.join("data/installer/credits_en.html");
    if credits.is_file() {
        fs::copy(credits, target.join("credits_en.html"))?;
    }
    let manifest = serde_json::json!({"worker_protocol":2, "mozc_commit":lock["mozc"]["commit"].as_str(), "tag":lock["mozc"]["tag"].as_str(), "bazel":lock["mozc"]["bazel"].as_str(), "platform":format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH), "sha256":hash(&target.join(name))?});
    fs::write(
        target.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    verify(root)?;
    println!("worker: {}", target.join(name).display());
    Ok(())
}

fn lock(root: &Path) -> Result<()> {
    let src = root.join("third_party/mozc");
    let bazel = output(
        Command::new("bazelisk")
            .arg("--version")
            .current_dir(src.join("src")),
    )?;
    let bazel = bazel_value_line(&bazel)?
        .strip_prefix("bazel ")
        .context("Bazel version missing")?;
    let value = mozc_lock(&src, bazel)?;
    fs::create_dir_all(root.join("locks"))?;
    fs::write(root.join(mozc::LOCK), toml::to_string_pretty(&value)?)?;
    Ok(())
}

fn mozc_lock(src: &Path, bazel: &str) -> Result<serde_json::Value> {
    ensure!(
        output(
            Command::new("git")
                .args(["status", "--porcelain", "--untracked-files=all"])
                .current_dir(src)
        )?
        .is_empty(),
        "cannot lock a modified Mozc working tree"
    );
    let commit = output(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(src),
    )?;
    let mut hashes = BTreeMap::new();
    for entry in fs::read_dir(src.join("src/protocol"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|v| v == "proto") {
            hashes.insert(
                format!(
                    "protocol/{}",
                    path.file_name().context("filename")?.to_string_lossy()
                ),
                hash(&path)?,
            );
        }
    }
    let versions = fs::read_to_string(src.join("src/version.bzl"))?;
    let number = |name: &str| -> Result<u32> {
        let value = versions
            .lines()
            .filter_map(|line| line.split_once('='))
            .find_map(|(key, value)| (key.trim() == name).then_some(value))
            .with_context(|| format!("missing upstream version: {name}"))?;
        value
            .split('#')
            .next()
            .unwrap_or_default()
            .trim()
            .parse()
            .with_context(|| format!("upstream version must be an integer: {name}"))
    };
    let tag = format!(
        "{}.{}.{}",
        number("MAJOR")?,
        number("MINOR")?,
        number("BUILD_OSS")?
    );
    Ok(serde_json::json!({
        "mozc": {
            "tag": tag,
            "commit": commit,
            "bazel": bazel,
            "engine_version": number("ENGINE_VERSION")?,
            "data_version": number("DATA_VERSION")?
        },
        "proto": hashes
    }))
}
fn main() -> std::process::ExitCode {
    install::exit(task())
}
fn task() -> Result<()> {
    let root = root()?;
    match std::env::args().nth(1).as_deref() {
        Some("version") => {
            println!("{}", version::check(&root)?);
            Ok(())
        }
        Some("bump-version") => {
            let arguments: Vec<_> = std::env::args().skip(2).collect();
            ensure!(
                arguments.is_empty() || arguments == ["--dry-run"],
                "usage: cargo xtask bump-version [--dry-run]"
            );
            version::bump(&root, !arguments.is_empty())
        }
        Some("prepare") => run(Command::new("cargo")
            .args(["fetch", "--locked"])
            .current_dir(&root)),
        Some("install-macos") => install::macos(&root),
        Some("fetch-dictionary") => dictionary::fetch(&root),
        Some("emoji-data") => emoji::generate(&root),
        Some("notices") => notices::collect(&root, &root.join("artifacts/notices")),
        Some("proto-check") => protocol::check(
            &root,
            &PathBuf::from(
                std::env::args()
                    .nth(2)
                    .context("candidate Mozc checkout required")?,
            ),
        ),
        Some("bundle-macos") => package::macos(
            &root,
            std::env::args().any(|a| a == "--debug"),
            std::env::args().any(|a| a == "--rust-core"),
        ),
        Some("stage-windows") => windows_package::stage(&root),
        Some("generate") => generate(&root, &root),
        Some("lock") => lock(&root),
        Some("mozc-latest") => {
            println!("{}", mozc::latest(&root, mozc::UPSTREAM)?.commit);
            Ok(())
        }
        Some("update-mozc") => {
            let arguments: Vec<_> = std::env::args().skip(2).collect();
            ensure!(
                arguments.is_empty() || arguments == ["--dry-run"],
                "usage: cargo xtask update-mozc [--dry-run]"
            );
            mozc::update(&root, mozc::UPSTREAM, !arguments.is_empty())
        }
        Some("verify") => {
            privacy::check(&root)?;
            version::check(&root)?;
            emoji::verify(&root)?;
            verify(&root)
        }
        Some("build-worker") => build_worker(&root),
        Some("contract") => contract::run(&root),
        Some("check-bazel-paths") => check_bazel_paths(&root),
        Some("check") => {
            privacy::check(&root)?;
            contract::check(&root)?;
            version::check(&root)?;
            emoji::verify(&root)?;
            verify(&root)?;
            run(Command::new("cargo")
                .args(["fmt", "--all", "--", "--check"])
                .current_dir(&root))?;
            let target = check_target(
                &std::env::var_os("CARGO_TARGET_DIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| root.join("target")),
                &root,
            )?;
            run(Command::new("cargo")
                .args(["clippy", "--workspace", "--all-targets", "--target-dir"])
                .arg(&target)
                .args(["--", "-D", "warnings"])
                .current_dir(&root))?;
            run(Command::new("cargo")
                .args(["test", "--workspace", "--target-dir"])
                .arg(&target)
                .current_dir(&root))
        }
        _ => bail!(
            "usage: cargo xtask <prepare|generate|lock|mozc-latest|update-mozc [--dry-run]|verify|build-worker|contract|check-bazel-paths|bundle-macos|version|bump-version [--dry-run]|check>"
        ),
    }
}

#[cfg(test)]
mod worker_path_tests {
    use super::{bazel_value_line, windows_tool_path};

    #[test]
    fn upstream_windows_wrapper_diagnostics_are_not_paths() {
        let diagnostics = "BAZEL_LLVM=\r\nBAZEL_REAL=C:\\Tools\\Bazel\\bazel.exe\r\nBAZEL_VC=C:\\Program Files\\Visual Studio\\VC\r\n";
        for path in [
            "bazel-out/x64_windows-opt/bin/external/+local_repository+kanade_worker/kanade-mozc-worker.exe",
            r"C:\build cache\execroot\_main",
            "bazel 9.0.2",
        ] {
            assert_eq!(
                bazel_value_line(&format!("{diagnostics}{path}\r\n")).unwrap(),
                path
            );
            assert_eq!(bazel_value_line(path).unwrap(), path);
        }
        assert!(bazel_value_line(diagnostics).is_err());
        assert!(bazel_value_line("").is_err());
        assert!(bazel_value_line("first/path\nsecond/path").is_err());
        assert!(bazel_value_line("unexpected output\nactual/path").is_err());
    }

    #[test]
    fn canonical_windows_paths_are_portable_tool_arguments() {
        for (path, expected) in [
            (r"\\?\D:\build\ime\mozc-worker", "D:/build/ime/mozc-worker"),
            (r"D:\build folder\日本語", "D:/build folder/日本語"),
            (
                r"\\?\UNC\build-server\share\ime",
                "//build-server/share/ime",
            ),
            (r"\\build-server\share\ime", "//build-server/share/ime"),
        ] {
            assert_eq!(windows_tool_path(path), expected);
        }
    }
}

#[cfg(test)]
mod checkout_tests {
    use super::{check_target, checkout, root};
    use std::{
        fs,
        path::{MAIN_SEPARATOR, Path, PathBuf},
    };

    /// Two checkouts, each with the xtask manifest directory.
    struct Checkouts(PathBuf);
    impl Checkouts {
        fn new(test: &str) -> Self {
            let base = std::env::temp_dir().join(format!("xtask-{test}-{}", std::process::id()));
            for name in ["first", "second"] {
                fs::create_dir_all(base.join(name).join("tools/xtask")).unwrap();
            }
            Self(base)
        }
        fn root(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
        fn manifest(&self, name: &str) -> PathBuf {
            self.root(name).join("tools/xtask")
        }
    }
    impl Drop for Checkouts {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_checkout_is_the_one_cargo_runs_in() {
        let expected = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap();
        assert_eq!(
            fs::canonicalize(root().unwrap()).unwrap(),
            fs::canonicalize(expected).unwrap()
        );
    }

    #[test]
    fn the_configured_checkout_keeps_its_spelling_without_the_trailing_dot() {
        let checkouts = Checkouts::new("spelling");
        let first = checkouts.root("first");
        let configured = format!("{}{MAIN_SEPARATOR}.", first.display());
        let manifest = checkouts.manifest("first");
        assert_eq!(
            checkout(Some(&configured), &manifest, Some(&manifest)).unwrap(),
            first
        );
    }

    #[test]
    fn an_xtask_compiled_or_started_for_another_checkout_is_refused() {
        let checkouts = Checkouts::new("refused");
        let first = checkouts.root("first").display().to_string();
        let (own, other) = (checkouts.manifest("first"), checkouts.manifest("second"));
        assert!(checkout(Some(&first), &own, None).is_ok());
        assert!(checkout(Some(&first), &other, Some(&own)).is_err());
        assert!(checkout(Some(&first), &own, Some(&other)).is_err());
        assert!(checkout(None, &own, Some(&own)).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn checkouts_are_compared_as_directories_rather_than_spellings() {
        let checkouts = Checkouts::new("case");
        let configured = checkouts.root("first").display().to_string().to_uppercase();
        let manifest = checkouts.manifest("first");
        assert!(checkout(Some(&configured), &manifest, Some(&manifest)).is_ok());
    }

    #[test]
    fn each_checkout_builds_its_checks_apart() {
        let checkouts = Checkouts::new("target");
        let target = Path::new("shared-target");
        let first = check_target(target, &checkouts.root("first")).unwrap();
        assert!(first.starts_with(target.join("xtask-check")));
        assert_eq!(
            first,
            check_target(target, &checkouts.root("first").join(".")).unwrap()
        );
        assert_ne!(
            first,
            check_target(target, &checkouts.root("second")).unwrap()
        );
    }
}
