use super::*;

pub const UPSTREAM: &str = "https://github.com/google/mozc.git";
pub const GENERATED: &str = "crates/kanade-mozc/src/generated";
pub const LOCK: &str = "locks/mozc.lock.toml";
const SUBMODULE: &str = "third_party/mozc";
pub const PROTOS: [&str; 5] = [
    "commands",
    "candidate_window",
    "config",
    "engine_builder",
    "user_dictionary_storage",
];

pub struct Release {
    tag: String,
    version: [u32; 3],
    pub commit: String,
}

fn version(tag: &str) -> Option<[u32; 3]> {
    let mut fields = tag.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let field = fields.next()?;
        *number = field.parse().ok()?;
        if number.to_string() != field {
            return None;
        }
    }
    fields.next().is_none().then_some(numbers)
}

// Mozc は Stable Release を設けていない。日付や開発版を除き、番号付きタグを数値順で選ぶ。
// 注釈付きタグではタグオブジェクトよりも、その参照先 (^{} の行) を優先する。
fn select(refs: &str) -> Result<Release> {
    let (version, _, tag, commit) = refs
        .lines()
        .filter_map(|line| {
            let (sha, name) = line.split_once("\trefs/tags/")?;
            let peeled = name.strip_suffix("^{}");
            let tag = peeled.unwrap_or(name);
            Some((version(tag)?, peeled.is_some(), tag, sha))
        })
        .max()
        .context("no numeric Mozc release tag found")?;
    ensure!(
        commit.len() == 40 && commit.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid Mozc commit for {tag}"
    );
    Ok(Release {
        tag: tag.into(),
        version,
        commit: commit.into(),
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    output(Command::new("git").current_dir(dir).args(args))
        .with_context(|| format!("git {} failed in {}", args[0], dir.display()))
}

pub fn latest(root: &Path, upstream: &str) -> Result<Release> {
    select(&git(root, &["ls-remote", "--tags", upstream])?)
}

pub fn update(root: &Path, upstream: &str, dry_run: bool) -> Result<()> {
    let src = root.join(SUBMODULE);
    ensure!(src.join(".git").exists(), "initialize Mozc with make setup");
    verify(root)?;
    let lock: toml::Value = toml::from_str(&fs::read_to_string(root.join(LOCK))?)?;
    let pin = &lock["mozc"];
    let tag = pin["tag"].as_str().context("missing Mozc tag")?;
    let old = pin["commit"].as_str().context("missing Mozc commit")?;
    let bazel = pin["bazel"].as_str().context("missing Bazel version")?;
    let new = latest(root, upstream)?;
    if tag == new.tag {
        ensure!(old == new.commit, "upstream moved Mozc tag {tag}");
        println!("Mozc {tag} ({old}) is up to date");
        return Ok(());
    }
    ensure!(
        new.version > version(tag).context("invalid pinned Mozc tag")?,
        "refusing to downgrade Mozc {tag} to {}",
        new.tag
    );
    println!("Mozc {tag} ({old}) -> {} ({})", new.tag, new.commit);
    if dry_run {
        return Ok(());
    }

    ensure!(
        git(
            root,
            &[
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignore-submodules=none",
                "--",
                SUBMODULE,
                LOCK,
                GENERATED
            ]
        )?
        .is_empty(),
        "commit or set aside pending Mozc changes first"
    );
    ensure!(
        git(&src, &["branch", "--show-current"])?.is_empty(),
        "Mozc must be on a detached HEAD"
    );
    let reference = format!("refs/tags/{}", new.tag);
    let mut fetch = Command::new("git");
    fetch
        .current_dir(&src)
        .args(["fetch", "--no-tags", "--no-recurse-submodules"]);
    if git(&src, &["rev-parse", "--is-shallow-repository"])? == "true" {
        fetch.arg("--unshallow");
    }
    run(fetch.args([upstream, &reference])).context("fetching Mozc tag")?;
    ensure!(
        git(&src, &["rev-parse", "FETCH_HEAD^{commit}"])? == new.commit,
        "Mozc tag changed during fetch"
    );
    git(&src, &["merge-base", "--is-ancestor", old, &new.commit])
        .context("cannot fast-forward Mozc")?;

    git(
        &src,
        &["checkout", "--detach", "--no-overwrite-ignore", &new.commit],
    )?;
    if let Err(error) = regenerate(root, &src, &new, bazel) {
        git(
            &src,
            &["checkout", "--detach", "--no-overwrite-ignore", old],
        )
        .with_context(|| format!("{error:#}. Could not restore Mozc {old}"))?;
        return Err(error);
    }
    println!("Mozc updated. Review the unstaged changes and run make ci and make contract.");
    Ok(())
}

fn regenerate(root: &Path, src: &Path, new: &Release, bazel: &str) -> Result<()> {
    let lock = mozc_lock(src, bazel)?;
    ensure!(
        lock["mozc"]["tag"] == new.tag && lock["mozc"]["commit"] == new.commit,
        "Mozc checkout or src/version.bzl differs from tag {}",
        new.tag
    );
    let temp = tempfile::tempdir()?;
    generate_mozc(&src.join("src"), temp.path())?;
    protocol::compare(root, &temp.path().join("mozc-descriptor.bin"))?;

    // 生成ファイルの構成が変わる場合は Rust 側のモジュール構成も手動で確認する。
    let generated = root.join(GENERATED);
    let names = |dir: &Path| -> Result<std::collections::BTreeSet<_>> {
        fs::read_dir(dir)?
            .map(|file| Ok(file?.file_name()))
            .collect()
    };
    let files = names(&generated)?;
    ensure!(
        files == names(temp.path())?,
        "Mozc generated modules changed"
    );
    let mut changes = Vec::new();
    for file in files {
        let path = generated.join(&file);
        let before = fs::read(&path)?;
        let after = fs::read(temp.path().join(file))?;
        if before != after {
            changes.push((path, before, after));
        }
    }
    let path = root.join(LOCK);
    changes.push((
        path.clone(),
        fs::read(&path)?,
        toml::to_string_pretty(&lock)?.into_bytes(),
    ));

    // 互換性を確認してから書き込み、途中で失敗したら変更したファイルを元に戻す。
    let mut written = 0;
    let result = (|| {
        for (path, _, after) in &changes {
            written += 1;
            fs::write(path, after)?;
        }
        verify(root)
    })();
    if let Err(error) = result {
        let mut failures = Vec::new();
        for (path, before, _) in changes[..written].iter().rev() {
            if fs::read(path).ok().as_ref() != Some(before)
                && let Err(e) = fs::write(path, before)
            {
                failures.push(format!("{}: {e}", path.display()));
            }
        }
        if !failures.is_empty() {
            return Err(error.context(format!("Could not restore {}", failures.join(", "))));
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
