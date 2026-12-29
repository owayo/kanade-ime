use super::*;
pub fn fetch(root: &Path) -> Result<()> {
    let data = PathBuf::from(
        std::env::var_os("KANADE_DATA_DIR")
            .context("set KANADE_DATA_DIR to the application data directory")?,
    )
    .join("dict");
    prepare(root, &data, None)
}

/// 配布用のキャッシュはユーザーのデータ領域から独立させる。
pub fn package(root: &Path, resources: &Path) -> Result<()> {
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
            package(root, &destination).unwrap();
            let dict = destination.join("dict");
            assert_eq!(fs::read(dict.join("ipadic.hsd")).unwrap(), b"dictionary");
            assert_eq!(
                fs::read(dict.join("THIRD_PARTY_LICENSES.md")).unwrap(),
                b"notices"
            );
        }
    }
}
