// SPDX-License-Identifier: MIT
//! Produce the uncompressed image from a local source directory.
use kanade_converter::Dictionary;
use std::{env, fs, io::Write, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let (Some(source), Some(destination), None) = (args.next(), args.next(), args.next()) else {
        return Err("expected a dictionary source directory and a new output file".into());
    };
    let source = PathBuf::from(source);
    let matrix = fs::read_to_string(source.join("connection_single_column.txt"))?;
    let parts = (0..10)
        .map(|index| fs::read_to_string(source.join(format!("dictionary{index:02}.txt"))))
        .collect::<std::io::Result<Vec<_>>>()?;
    let shards = parts.iter().map(String::as_str).collect::<Vec<_>>();
    let dict = Dictionary::parse(&matrix, &shards)?;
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
