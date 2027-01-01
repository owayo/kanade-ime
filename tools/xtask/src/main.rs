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
mod notices;
mod package;
mod privacy;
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
const IPC_GENERATED: &str = "crates/kanade-ipc/src/generated";

fn generate(root: &Path, output: &Path) -> Result<()> {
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
        .field_attribute("kanade.Management.settings_problem", "#[serde(default)]")
        .field_attribute("kanade.Management.learning_problem", "#[serde(default)]")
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
        .field_attribute(
            "kanade.Management.learning_save_failed",
            "#[serde(default)]",
        )
        .field_attribute(
            "kanade.Management.learning_journal_skipped",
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
    let mut files = generated_files(&root.join(IPC_GENERATED))?;
    for name in generated_files(&temp.path().join(IPC_GENERATED))? {
        let path = Path::new(IPC_GENERATED).join(&name);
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
            Path::new(IPC_GENERATED).join(name).display()
        );
    }
    Ok(())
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
        Some("prepare") => {
            run(Command::new("cargo")
                .args(["fetch", "--locked"])
                .current_dir(&root))?;
            dictionary::unpack(&root)?;
            Ok(())
        }
        Some("install-macos") => install::macos(&root),
        Some("fetch-dictionary") => dictionary::fetch(&root),
        Some("emoji-data") => emoji::generate(&root),
        Some("notices") => notices::collect(&root, &root.join("artifacts/notices")),
        Some("bundle-macos") => {
            let arguments: Vec<_> = std::env::args().skip(2).collect();
            ensure!(
                arguments.is_empty() || arguments == ["--debug"],
                "usage: cargo xtask bundle-macos [--debug]"
            );
            package::macos(&root, !arguments.is_empty())
        }
        Some("stage-windows") => windows_package::stage(&root),
        Some("generate") => generate(&root, &root),
        Some("verify") => {
            privacy::check(&root)?;
            version::check(&root)?;
            emoji::verify(&root)?;
            verify_generated(&root)
        }
        Some("contract") => contract::run(&root),
        Some("check") => {
            privacy::check(&root)?;
            contract::check(&root)?;
            version::check(&root)?;
            emoji::verify(&root)?;
            verify_generated(&root)?;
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
            "usage: cargo xtask <prepare|generate|verify|contract|bundle-macos [--debug]|stage-windows|version|bump-version [--dry-run]|check>"
        ),
    }
}

#[cfg(test)]
mod tool_path_tests {
    use super::windows_tool_path;

    #[test]
    fn canonical_windows_paths_are_portable_tool_arguments() {
        for (path, expected) in [
            (r"\\?\D:\build\ime\analyzer", "D:/build/ime/analyzer"),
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
