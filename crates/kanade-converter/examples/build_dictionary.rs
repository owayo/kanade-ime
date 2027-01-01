// SPDX-License-Identifier: MIT
//! Add Kanade's vocabulary to the pinned base, from source or a saved image.
use kanade_converter::Dictionary;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

fn from_source(source: &Path) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let matrix = fs::read_to_string(source.join("connection_single_column.txt"))?;
    let parts = (0..10)
        .map(|index| fs::read_to_string(source.join(format!("dictionary{index:02}.txt"))))
        .collect::<std::io::Result<Vec<_>>>()?;
    let shards = parts.iter().map(String::as_str).collect::<Vec<_>>();
    Ok(Dictionary::parse(&matrix, &shards)?.image()?)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let (Some(source), Some(destination), None) = (args.next(), args.next(), args.next()) else {
        return Err(
            "expected a dictionary source directory or base image and a new output file".into(),
        );
    };
    let source = PathBuf::from(source);
    let base = if source.is_dir() {
        from_source(&source)?
    } else {
        fs::read(source)?
    };
    if Sha256::digest(&base)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        != include_str!("../../../data/kanade-base.sha256").trim()
    {
        return Err("unexpected base dictionary".into());
    }
    let dict = Dictionary::from_image(&base)?
        .with_new_readings(include_str!("../../../data/kanade-words.tsv"))?;
    let bytes = dict.image()?;
    if Dictionary::from_image(&bytes)?.len() != dict.len() {
        return Err("dictionary verification failed".into());
    }
    let destination = PathBuf::from(destination);
    let mut output = fs::File::create_new(&destination)?;
    let mut index = fs::File::create_new(destination.with_extension("idx"))?;
    index.write_all(&dict.startup_index()?)?;
    index.sync_all()?;
    output.write_all(&bytes)?;
    output.sync_all()?;
    Ok(())
}
