use super::*;
use std::io::Write;

/// 変換辞書の配布条件が求める、`data` にあるライセンス表示。
pub const NOTICES: [&str; 2] = ["LICENSE.mozc", "NOTICE.dictionary.txt"];

/// 固定した変換辞書を検証し、ビルドで使う場所に展開する。
pub fn unpack(root: &Path) -> Result<PathBuf> {
    let bytes = kanade_converter::Dictionary::unpack_distribution(&root.join("data/kanade.knd.gz"))
        .context("data/kanade.knd.gz does not match the pinned conversion dictionary")?;
    let target = root.join("artifacts/dict/kanade.knd");
    publish(&target, &bytes)?;
    println!("conversion dictionary verified");
    Ok(target)
}

/// 書き終えたファイルだけを置き、使用中の辞書を途中の内容で上書きしない。
fn publish(target: &Path, bytes: &[u8]) -> Result<()> {
    let folder = target.parent().context("missing dictionary directory")?;
    fs::create_dir_all(folder)?;
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(bytes)?;
    // 一時ファイルは所有者しか読めない。梱包したコピーは導入先の利用者も読む。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    file.as_file().sync_all()?;
    file.persist(target)?;
    Ok(())
}

pub fn fetch(root: &Path) -> Result<()> {
    let data = PathBuf::from(
        std::env::var_os("KANADE_DATA_DIR")
            .context("set KANADE_DATA_DIR to the application data directory")?,
    )
    .join("dict");
    prepare(root, &data, None)
}

/// 変換辞書と学習用の辞書を、エンジンが探す `dict` に入れる。
pub fn package(root: &Path, resources: &Path) -> Result<()> {
    package_learning(root, resources)?;
    let staged = resources.join("dict/kanade.knd");
    fs::copy(unpack(root)?, &staged)?;
    let expected = fs::read_to_string(root.join("data/kanade.knd.sha256"))?;
    ensure!(
        hash(&staged)? == expected.trim(),
        "packaged kanade.knd checksum mismatch"
    );
    Ok(())
}

/// 配布用のキャッシュはユーザーのデータ領域から独立させる。
fn package_learning(root: &Path, resources: &Path) -> Result<()> {
    prepare(
        root,
        &root.join("target/dict"),
        Some(&resources.join("dict")),
    )
}

fn prepare(root: &Path, data: &Path, destination: Option<&Path>) -> Result<()> {
    fs::create_dir_all(data)?;
    if let Some(destination) = destination {
        fs::create_dir_all(destination)?;
    }
    let lock: toml::Value = toml::from_str(&fs::read_to_string(
        root.join("locks/dictionary.lock.toml"),
    )?)?;
    let lock = &lock["dictionary"];
    for (name, url, expected) in [
        ("ipadic.hsd", "url", "sha256"),
        ("THIRD_PARTY_LICENSES.md", "notices_url", "notices_sha256"),
    ] {
        let target = data.join(name);
        let expected = lock[expected]
            .as_str()
            .context("dictionary checksum missing")?;
        if !target.is_file() || hash(&target)? != expected {
            download(
                &target,
                lock[url].as_str().context("dictionary URL missing")?,
                expected,
            )?;
        }
        if let Some(destination) = destination {
            let staged = destination.join(name);
            fs::copy(target, &staged)?;
            ensure!(
                hash(&staged)? == expected,
                "packaged {name} checksum mismatch"
            );
        }
    }
    println!("dictionary and license notices verified");
    Ok(())
}

fn download(target: &Path, url: &str, expected: &str) -> Result<()> {
    let temp = target.with_extension("download");
    run(Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--max-time",
            "120",
            "--max-filesize",
            "16000000",
            "--output",
        ])
        .arg(&temp)
        .arg(url))?;
    if hash(&temp)? != expected {
        let _ = fs::remove_file(temp);
        bail!("dictionary checksum mismatch");
    }
    fs::rename(temp, target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishing_replaces_the_whole_file_and_leaves_no_temporary_one() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("artifacts/dict/kanade.knd");
        for text in ["an earlier and longer dictionary", "current"] {
            publish(&target, text.as_bytes()).unwrap();
            assert_eq!(fs::read_to_string(&target).unwrap(), text);
        }
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o644);
        }
    }

    #[test]
    fn package_uses_the_locked_cache_in_both_layouts() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("target/dict");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("ipadic.hsd"), b"dictionary").unwrap();
        fs::write(cache.join("THIRD_PARTY_LICENSES.md"), b"notices").unwrap();
        fs::create_dir(root.join("locks")).unwrap();
        fs::write(
            root.join("locks/dictionary.lock.toml"),
            format!(
                "[dictionary]\nsha256 = \"{}\"\nnotices_sha256 = \"{}\"\n",
                hash(&cache.join("ipadic.hsd")).unwrap(),
                hash(&cache.join("THIRD_PARTY_LICENSES.md")).unwrap()
            ),
        )
        .unwrap();
        for layout in ["payload", "Kanade.app/Contents/Resources"] {
            let destination = root.join(layout);
            package_learning(root, &destination).unwrap();
            let dict = destination.join("dict");
            assert_eq!(fs::read(dict.join("ipadic.hsd")).unwrap(), b"dictionary");
            assert_eq!(
                fs::read(dict.join("THIRD_PARTY_LICENSES.md")).unwrap(),
                b"notices"
            );
        }
    }
}
