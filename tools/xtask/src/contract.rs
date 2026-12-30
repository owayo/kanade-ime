// SPDX-License-Identifier: MIT
//! Real Mozc contracts, selected independently of the host's cfg attributes.
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path, process::Command};

const MOZC: &[&str] = &["learning", "symbols"];
const ENGINE: &[&str] = &[
    "continuous_input",
    "contracts",
    "dictionary",
    "recovery",
    "sandboxed_session",
    "selection_learning",
    "socket",
    "windows_pipe",
    "windows_sandbox",
    "windows_supervisor",
];

// These targets need an installed IME or an inference worker and model, or
// contain only manual measurements. Never run them as ordinary Mozc contracts.
const OTHER_ENGINE_TESTS: &[&str] = &[
    "candidate_navigation",
    "installed_windows_model",
    "live_model",
    "llm_socket",
    "refine",
    "windows_inference",
];

pub(super) fn run(root: &Path) -> Result<()> {
    check(root)?;
    super::run(Command::new("cargo").current_dir(root).args([
        "run",
        "--locked",
        "-p",
        "kanade-eval",
        "--",
        "contract",
    ]))?;
    for (package, targets) in [
        ("kanade-eval", &[][..]),
        ("kanade-mozc", MOZC),
        ("kanade-engine", ENGINE),
    ] {
        let mut cargo = Command::new("cargo");
        cargo
            .current_dir(root)
            .args(["test", "--locked", "-p", package]);
        if !targets.is_empty() {
            cargo.arg("--lib");
            for target in targets {
                cargo.args(["--test", target]);
            }
        }
        cargo.args([
            "--",
            "--ignored",
            "--test-threads",
            "1",
            "--skip",
            "benchmark_",
        ]);
        if package == "kanade-engine" {
            // These cases belong to learning-contract and project-contract.
            cargo.args([
                "--skip",
                "dictionary_correction_persists_after_ack_and_is_revoked_after_deletion",
                "--skip",
                "project_approval_and_rebuild_do_not_end_an_active_composition",
            ]);
        }
        super::run(&mut cargo).with_context(|| format!("{package} worker contracts"))?;
    }
    Ok(())
}

pub(super) fn check(root: &Path) -> Result<()> {
    // kanade-eval runs all targets. The other packages select integration tests by name.
    check_targets(&root.join("crates/kanade-mozc/tests"), MOZC, &[])?;
    check_targets(
        &root.join("crates/kanade-engine/tests"),
        ENGINE,
        OTHER_ENGINE_TESTS,
    )
}

fn check_targets(dir: &Path, contracts: &[&str], other: &[&str]) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .context("invalid test target")?;
        if contracts.contains(&name) || other.contains(&name) {
            continue;
        }
        let source = if path.extension().is_some_and(|ext| ext == "rs") {
            path
        } else if path.join("main.rs").is_file() {
            path.join("main.rs")
        } else {
            continue;
        };
        ensure!(
            !fs::read_to_string(&source)?
                .lines()
                .any(|line| line.trim_start().starts_with("#[") && line.contains("#[ignore")),
            "{} has ignored tests but is missing from the contract targets in tools/xtask/src/contract.rs",
            source.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_worker_test_target_is_registered_even_on_other_platforms() {
        check(&crate::root().unwrap()).unwrap();
    }

    #[test]
    fn new_ignored_integration_tests_need_a_contract_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reconnect.rs");
        fs::write(&path, "#[test]\nfn local() {}").unwrap();
        check_targets(dir.path(), &[], &[]).unwrap();
        fs::write(
            &path,
            "#![cfg(unix)]\n#[test]\n#[ignore = \"requires the locked worker\"]\nfn reconnect() {}",
        )
        .unwrap();
        let error = check_targets(dir.path(), &[], &[]).unwrap_err();
        assert!(error.to_string().contains("reconnect.rs"));
        check_targets(dir.path(), &["reconnect"], &[]).unwrap();
        check_targets(dir.path(), &[], &["reconnect"]).unwrap();
        let nested = dir.path().join("delayed");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("main.rs"), "#[test] #[ignore] fn delayed() {}").unwrap();
        assert!(check_targets(dir.path(), &["reconnect"], &[]).is_err());
        check_targets(dir.path(), &["reconnect", "delayed"], &[]).unwrap();
    }
}
