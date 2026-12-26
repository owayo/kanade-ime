// SPDX-License-Identifier: MIT
//! GPUI loads icon group 1 from the executable when registering its Windows class.
#[cfg(feature = "native")]
#[path = "src/native/icon/artwork.rs"]
mod artwork;

#[cfg(feature = "native")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use kanade_winres::{icon::Image, res};
    use std::{env, fs, path::PathBuf};

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/native/icon/artwork.rs");
    if env::var("CARGO_CFG_TARGET_OS")? != "windows" {
        return Ok(());
    }
    if env::var("CARGO_CFG_TARGET_ENV")? != "msvc" {
        return Err("linking the settings icon requires an MSVC target".into());
    }
    let path = "../../assets/icons/app.png";
    println!("cargo:rerun-if-changed={path}");
    let source = artwork::linear_premultiplied(&image::open(path)?.into_rgba8());
    let images = [16, 20, 24, 32, 40, 48, 64, 256]
        .into_iter()
        .map(|size| Image::new(size, artwork::resample(&source, size).into_raw()))
        .collect::<Result<Vec<_>, _>>()?;
    let file = PathBuf::from(env::var("OUT_DIR")?).join("kanade-ui.res");
    fs::write(&file, res::file(&res::icon_group(1, 1, &images)?)?)?;
    println!("cargo:rustc-link-arg-bin=kanade-ui={}", file.display());
    Ok(())
}

#[cfg(not(feature = "native"))]
fn main() {}
