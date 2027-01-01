// SPDX-License-Identifier: MIT
//! Engine contracts, selected independently of the host's cfg attributes, and
//! the check that no test with `#[ignore]` is left out of every CI step.
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// The engine's integration tests that need only the dictionary and a debug
/// engine. The others need an installed IME or an inference worker and its
/// model, or contain only manual measurements: never run them as ordinary
/// contracts.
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

/// Cases in these targets that need more. They belong to learning-contract and
/// project-contract.
const ELSEWHERE: &[&str] = &[
    "dictionary_correction_persists_after_ack_and_is_revoked_after_deletion",
    "project_approval_and_rebuild_do_not_end_an_active_composition",
];

/// Ignored tests that are only run by hand, besides every `benchmark_`: one
/// needs the installed product, the other is a measurement.
const MANUAL: &[&str] = &[
    "installed_engine_refines_a_conversion_over_the_native_pipe",
    "measure_selection_batches",
];

/// Packages whose ignored tests are not checked. Nearly all of them measure
/// something, or need the installed product or the system's input method.
const UNCHECKED: &[&str] = &["kanade-ipc", "kanade-tip"];

/// What `cargo test --locked` is given for the contracts.
fn commands() -> [Vec<&'static str>; 2] {
    let ignored = [
        "--",
        "--ignored",
        "--test-threads",
        "1",
        "--skip",
        "benchmark_",
    ];
    // kanade-eval runs all targets. The engine selects them by name.
    let mut eval = vec!["-p", "kanade-eval"];
    eval.extend(ignored);
    let mut engine = vec!["-p", "kanade-engine", "--lib"];
    engine.extend(ENGINE.iter().flat_map(|target| ["--test", target]));
    engine.extend(ignored);
    engine.extend(ELSEWHERE.iter().flat_map(|case| ["--skip", case]));
    [eval, engine]
}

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
    for arguments in commands() {
        let mut cargo = Command::new("cargo");
        cargo.current_dir(root).args(["test", "--locked"]);
        super::run(cargo.args(&arguments))
            .with_context(|| format!("{} contracts", arguments[1]))?;
    }
    Ok(())
}

pub(super) fn check(root: &Path) -> Result<()> {
    check_packages(&root.join("crates"), &steps(root)?)
}

/// Every test with `#[ignore]` is run by a step of CI, or known to be only run
/// by hand. A new package is checked from the start.
fn check_packages(crates: &Path, steps: &[Step]) -> Result<()> {
    let mut forgotten = Vec::new();
    for entry in fs::read_dir(crates)? {
        let directory = entry?.path();
        let package = name(&directory)?;
        if UNCHECKED.contains(&package) {
            continue;
        }
        for (target, source) in sources(&directory)? {
            for test in ignored(&fs::read_to_string(&source)?) {
                let by_hand = test.name.starts_with("benchmark_") || MANUAL.contains(&&*test.name);
                if !by_hand && !steps.iter().any(|step| step.runs(package, &target, &test)) {
                    forgotten.push(format!("\n  {} in {}", test.name, source.display()));
                }
            }
        }
    }
    forgotten.sort();
    ensure!(
        forgotten.is_empty(),
        "no CI step runs these ignored tests. Select them in a step, or name them in \
         tools/xtask/src/contract.rs if they are only run by hand:{}",
        forgotten.concat()
    );
    Ok(())
}

/// The option of `cargo test` that selects a target, and its value.
type Target = (&'static str, String);

/// The source files of a package, each with the target that has its tests.
fn sources(package: &Path) -> Result<Vec<(Target, PathBuf)>> {
    let mut sources = Vec::new();
    let src = package.join("src");
    for file in rust_files(&src)? {
        let program = file == src.join("main.rs") || file.starts_with(src.join("bin"));
        let option = if program { "--bin" } else { "--lib" };
        sources.push(((option, String::new()), file));
    }
    let tests = package.join("tests");
    for file in rust_files(&tests)? {
        // A directory is a target only with its own main file. Without one it
        // has what the files beside it share.
        let inside = file.strip_prefix(&tests)?;
        let target = tests.join(inside.iter().next().context("invalid test target")?);
        if target == file || target.join("main.rs").is_file() {
            sources.push((("--test", name(&target)?.to_owned()), file));
        }
    }
    Ok(sources)
}
fn rust_files(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if directory.is_dir() {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                files.extend(rust_files(&path)?);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }
    Ok(files)
}
fn name(path: &Path) -> Result<&str> {
    path.file_stem()
        .and_then(|name| name.to_str())
        .context("invalid package or test target")
}

/// Whether something exists on Windows, and whether on any other system.
type Systems = [bool; 2];
/// Reads the systems named by a `cfg`, or by the `runs-on` or `if` of CI.
fn systems(text: &str) -> Systems {
    let text = text.to_lowercase().replace("not(windows)", "unix");
    let windows = text.contains("windows");
    let others = ["unix", "linux", "ubuntu", "macos"]
        .iter()
        .any(|name| text.contains(name));
    [windows || !others, others || !windows]
}
fn both(a: Systems, b: Systems) -> Systems {
    [a[0] && b[0], a[1] && b[1]]
}

/// A test with `#[ignore]`.
struct Ignored {
    name: String,
    systems: Systems,
}
fn ignored(source: &str) -> Vec<Ignored> {
    let file = source
        .lines()
        .filter(|line| line.starts_with("#![cfg("))
        .fold([true; 2], |file, line| both(file, systems(line)));
    let mut tests = Vec::new();
    let (mut skipped, mut on) = (false, file);
    for line in source.lines().map(str::trim_start) {
        if line.starts_with("//") {
            continue;
        }
        if line.starts_with("#[") {
            skipped |= line.contains("#[ignore");
            if line.starts_with("#[cfg(") {
                on = both(on, systems(line));
            }
        }
        // The attributes end with what they belong to, which can stand on the
        // same line.
        if let Some((_, rest)) = line.split_once("fn ") {
            if skipped {
                let name = rest.split(|c: char| !(c.is_alphanumeric() || c == '_'));
                tests.push(Ignored {
                    name: name.take(1).collect(),
                    systems: on,
                });
            }
            (skipped, on) = (false, file);
        }
    }
    tests
}

/// One `cargo test` command of CI.
struct Step {
    systems: Systems,
    /// Each option with its value, which is empty where none is taken.
    options: Vec<(String, String)>,
    /// The tests it is limited to.
    names: Vec<String>,
}
impl Step {
    /// Reads what follows `cargo test`. The options of Cargo and of the test
    /// program have different names, so `--` needs no attention.
    fn new<'a>(systems: Systems, words: impl IntoIterator<Item = &'a str>) -> Self {
        let mut step = Self {
            systems,
            options: Vec::new(),
            names: Vec::new(),
        };
        // The Makefile quotes the command, and both files have variables.
        let mut words = words.into_iter().map(|word| word.trim_matches(['\'', '"']));
        while let Some(word) = words.next() {
            let value = match word {
                "-p" | "--test" | "--bin" | "--features" | "--target" | "--skip"
                | "--test-threads" => words.next().unwrap_or_default(),
                _ if word.starts_with('-') => "",
                _ if word.is_empty() || word.starts_with('$') => continue,
                _ => {
                    step.names.push(word.to_owned());
                    continue;
                }
            };
            step.options.push((word.to_owned(), value.to_owned()));
        }
        step
    }
    /// Whether it runs this test. The features of the build are not compared.
    fn runs(&self, package: &str, target: &Target, test: &Ignored) -> bool {
        let with = |option: &str, value: &str| {
            let mut options = self.options.iter();
            options.any(|(name, given)| name == option && (value.is_empty() || given == value))
        };
        let limited = ["--lib", "--bin", "--test"]
            .iter()
            .any(|option| with(option, ""));
        let skipped = |(option, name): &(String, String)| {
            option == "--skip" && test.name.contains(name.as_str())
        };
        // A name given here is the path of the test in its target.
        let named = |name: &String| {
            if with("--exact", "") {
                name.rsplit("::").next() == Some(&*test.name)
            } else {
                test.name.contains(name.as_str())
            }
        };
        with("-p", package)
            && (!limited || with(target.0, &target.1))
            && (with("--ignored", "") || with("--include-ignored", ""))
            && !self.options.iter().any(skipped)
            && (self.names.is_empty() || self.names.iter().any(named))
            && both(self.systems, test.systems) != [false; 2]
    }
}

/// The `cargo test` commands of the CI workflow, with those of the make
/// targets, the contracts and the script that it calls.
fn steps(root: &Path) -> Result<Vec<Step>> {
    let read = |path: &str| {
        fs::read_to_string(root.join(path)).with_context(|| format!("cannot read {path}"))
    };
    let workflow = read(".github/workflows/ci.yml")?;
    let makefile = read("Makefile")?;
    let mut lines = Vec::new();
    let (mut job, mut step) = ([true; 2], [true; 2]);
    for line in workflow.lines().map(str::trim_start) {
        if line.starts_with('#') {
            continue;
        }
        if line.starts_with("runs-on:") {
            job = systems(line);
        } else if line.starts_with("- ") {
            step = job;
        } else if line.starts_with("if: runner.os ==") {
            step = systems(line);
        }
        lines.push((step, line));
        let targets = line.split_once("make ").map_or("", |(_, targets)| targets);
        for target in targets.split_whitespace() {
            // A recipe is the indented lines below its target, with blank ones
            // among them.
            let recipe = makefile
                .lines()
                .skip_while(|line| !line.starts_with(&format!("{target}:")))
                .skip(1)
                .take_while(|line| line.is_empty() || line.starts_with('\t'));
            lines.extend(recipe.map(|line| (step, line)));
        }
    }
    let script = read(".github/scripts/feature_tests.py")?;
    let mut steps = Vec::new();
    for (on, line) in lines {
        if let Some((_, arguments)) = line.split_once("cargo test ") {
            // An expression in the workflow is one word, as a variable is.
            let arguments = arguments.replace("${{ ", "$").replace(" }}", "");
            steps.push(Step::new(on, arguments.split_whitespace()));
        } else if line.contains("xtask contract") || line.contains("$(XTASK) contract") {
            steps.extend(commands().map(|arguments| Step::new(on, arguments)));
        } else if let Some((_, suites)) = line.split_once("feature_tests.py ") {
            for suite in suites.split_whitespace() {
                // Each name there has the list of its arguments.
                let arguments = script
                    .split_once(&format!("\"{suite}\": ["))
                    .and_then(|(_, rest)| rest.split(']').next())
                    .with_context(|| format!("feature_tests.py has no suite {suite}"))?;
                steps.push(Step::new(on, arguments.split('"').skip(1).step_by(2)));
            }
        }
    }
    Ok(steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_ignored_test_is_run_by_ci_or_known_to_be_run_by_hand() {
        check(&crate::root().unwrap()).unwrap();
    }

    #[test]
    fn an_ignored_test_is_found_with_its_name_and_its_systems() {
        let source = "\
//! Names a fn in a comment.
#[cfg(windows)]
fn helper() {}
#[test]
fn ordinary() {}
#[test]
#[ignore = \"needs more on Windows\"]
fn everywhere() {}
    #[cfg(windows)]
    #[test]
    #[ignore]
    // An fn is mentioned between them.
    async fn on_windows() {}
#[cfg(not(windows))]
#[test]
#[ignore]
fn elsewhere() {}
#[test] #[ignore] fn at_once() {}
";
        let found = |source: &str| -> Vec<(String, Systems)> {
            let tests = ignored(source).into_iter();
            tests.map(|test| (test.name, test.systems)).collect()
        };
        let expected = [
            ("everywhere", [true, true]),
            ("on_windows", [true, false]),
            ("elsewhere", [false, true]),
            ("at_once", [true, true]),
        ];
        assert_eq!(
            found(source),
            expected.map(|(name, on)| (name.to_owned(), on))
        );
        let whole = found(&format!("#![cfg(unix)]\n{source}"));
        let on: Vec<_> = whole.into_iter().map(|(_, on)| on).collect();
        assert_eq!(
            on,
            [[false, true], [false, false], [false, true], [false, true]]
        );
        // The forms that the workflow has.
        for (text, on) in [
            ("runs-on: windows-latest", [true, false]),
            ("runs-on: ubuntu-latest", [false, true]),
            ("runs-on: ${{ matrix.os }}", [true, true]),
            ("if: runner.os == 'macOS'", [false, true]),
            ("if: runner.os == 'Windows'", [true, false]),
        ] {
            assert_eq!(systems(text), on, "{text}");
        }
    }

    #[test]
    fn a_step_runs_only_what_its_command_selects() {
        let test = |name: &str, systems| Ignored {
            name: name.into(),
            systems,
        };
        let runs = |command: &str, (option, value): (&'static str, &str), name: &str| {
            let step = Step::new([true; 2], command.split_whitespace());
            step.runs(
                "sample",
                &(option, value.to_owned()),
                &test(name, [true; 2]),
            )
        };
        let (lib, bin) = (("--lib", ""), ("--bin", ""));
        let (one, two) = (("--test", "one"), ("--test", "two"));
        // The form that the Makefile has.
        let quoted =
            "$(CARGO_FLAGS) -p sample --lib --test one -- --include-ignored --test-threads 1'";
        assert!(runs(quoted, lib, "a") && runs(quoted, one, "a"));
        assert!(!runs(quoted, bin, "a") && !runs(quoted, two, "a"));
        let program = "--target $name -p sample --features more --bin worker -- --ignored";
        assert!(runs(program, bin, "a") && !runs(program, lib, "a"));
        // Every target, when none is named.
        let whole = "-p sample -- --ignored";
        assert!(runs(whole, lib, "a") && runs(whole, bin, "a") && runs(whole, one, "a"));
        // Not without being asked, nor for another package.
        assert!(!runs("-p sample --test one", one, "a"));
        assert!(!runs("-p other --test one -- --ignored", one, "a"));
        // A name in the command leaves out the others of the same file.
        let limited = "--locked -p sample --test one -- --ignored on_its_own";
        assert!(runs(limited, one, "a_worker_on_its_own_is_quiet"));
        assert!(!runs(limited, one, "a_worker_without_memory"));
        let exact = "-p sample --lib -- --ignored --exact service::tests::kept";
        assert!(runs(exact, lib, "kept") && !runs(exact, lib, "kept_longer"));
        let skipping = "-p sample --lib -- --ignored --skip slow_";
        assert!(runs(skipping, lib, "a") && !runs(skipping, lib, "slow_a"));
        // It has to run on a system that has the test.
        for (on, has, expected) in [
            ([true, false], [true, false], true),
            ([false, true], [true, false], false),
            ([true, false], [false, true], false),
            ([false, true], [true, true], true),
        ] {
            let step = Step::new(on, whole.split_whitespace());
            let ran = step.runs("sample", &("--lib", String::new()), &test("a", has));
            assert_eq!(ran, expected, "{on:?} {has:?}");
        }
    }

    #[test]
    fn a_test_that_no_step_of_ci_selects_is_refused() {
        let steps = steps(&crate::root().unwrap()).unwrap();
        // Checks files that are all there is.
        let check = |files: &[(&str, &str)]| {
            let crates = tempfile::tempdir().unwrap();
            for (file, source) in files {
                let path = crates.path().join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, source).unwrap();
            }
            check_packages(crates.path(), &steps)
        };
        let skipped =
            |name: &str| format!("#[test]\n#[ignore = \"needs more\"]\nfn {name}() {{}}\n");
        let forgotten = skipped("forgotten");
        for file in [
            "kanade-learn/src/service.rs",
            "kanade-learn/src/service/deeper.rs",
            "kanade-learn/tests/forgotten.rs",
            "kanade-indexer/tests/forgotten.rs",
            "kanade-session/src/dictionary.rs",
            "kanade-converter/tests/exhaustive.rs",
            "kanade-engine/src/main.rs",
            "kanade-engine/tests/installed_windows_model.rs",
            "kanade-engine/tests/reconnect.rs",
            "kanade-engine/tests/reconnect/main.rs",
            "kanade-new/src/lib.rs",
        ] {
            check(&[(file, "#[test]\nfn ordinary() {}")]).unwrap();
            let error = check(&[(file, &forgotten)]).unwrap_err().to_string();
            assert!(error.contains("\n  forgotten in "), "{error}");
        }
        // All of them are named at once.
        let (here, there) = (skipped("here"), skipped("there"));
        let error = check(&[
            ("kanade-learn/src/service.rs", &here),
            ("kanade-session/src/lib.rs", &there),
        ]);
        let error = error.unwrap_err().to_string();
        assert!(error.contains("\n  here in ") && error.contains("\n  there in "));
        // A directory has tests of its own only with a main file.
        let deeper = ("kanade-engine/tests/reconnect/deeper.rs", &*forgotten);
        check(&[deeper]).unwrap();
        check(&[deeper, ("kanade-engine/tests/reconnect/main.rs", "")]).unwrap_err();
        // These are selected together with everything beside them.
        for file in [
            "kanade-engine/src/server.rs",
            "kanade-engine/tests/contracts.rs",
            "kanade-engine/tests/live_model.rs",
            "kanade-engine/tests/llm_socket.rs",
            "kanade-engine/tests/refine.rs",
            "kanade-engine/tests/windows_inference.rs",
            "kanade-eval/src/main.rs",
            "kanade-eval/src/comparison/session.rs",
            "kanade-indexer/src/workflow.rs",
            "kanade-indexer/tests/management.rs",
            "kanade-llm/src/bin/worker.rs",
            "kanade-llm/tests/real_model.rs",
        ] {
            check(&[(file, &forgotten)]).unwrap();
        }
        // The native notifications are not tested on Windows.
        let windows = format!("#[cfg(windows)]\n{forgotten}");
        check(&[("kanade-indexer/tests/watching.rs", &forgotten)]).unwrap();
        check(&[("kanade-indexer/tests/watching.rs", &windows)]).unwrap_err();
        check(&[("kanade-indexer/tests/indexing.rs", &windows)]).unwrap();
        check(&[("kanade-engine/tests/windows_pipe.rs", &windows)]).unwrap();
        // Measurements stay out, whatever selects the rest.
        let (pages, batches) = (skipped("benchmark_pages"), skipped(MANUAL[1]));
        check(&[("kanade-session/src/dictionary.rs", &pages)]).unwrap();
        check(&[("kanade-learn/src/service.rs", &batches)]).unwrap();
        // What the contracts skip is run elsewhere, in the file that has it.
        let [learning, project] = ELSEWHERE else {
            panic!("one case for each make target");
        };
        let (learning, project) = (skipped(learning), skipped(project));
        let (contracts, dictionary) = (
            "kanade-engine/tests/contracts.rs",
            "kanade-engine/tests/dictionary.rs",
        );
        check(&[(contracts, &learning), (dictionary, &project)]).unwrap();
        check(&[(contracts, &project)]).unwrap_err();
        check(&[(dictionary, &learning)]).unwrap_err();
    }
}
