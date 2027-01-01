// SPDX-License-Identifier: MIT
//! Index the bundled TSV in place. Both indexes hold little-endian byte offsets.
use std::{collections::BTreeMap, env, error::Error, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    const SOURCE: &str = "data/english-spellings.tsv";
    println!("cargo:rerun-if-changed={SOURCE}");
    let text = fs::read_to_string(SOURCE)?;
    assert!(!text.contains('\r'), "{SOURCE} must use LF line endings");
    let mut readings = Vec::new();
    let mut latin = BTreeMap::new();
    let mut offset = 0;
    let mut previous = "";
    for row in text.lines() {
        let (reading, words) = row.split_once('\t').expect("invalid spelling entry");
        assert!(
            reading > previous,
            "{SOURCE} must be sorted by unique reading"
        );
        previous = reading;
        readings.extend(u32::try_from(offset)?.to_le_bytes());
        offset += reading.len() + 1;
        for word in words.split('\t') {
            assert!(!word.is_empty(), "empty spelling in {SOURCE}");
            let position = u32::try_from(offset)?;
            let key = word.to_ascii_lowercase();
            // The last capitalized spelling wins. If none exists, keep the first.
            if word != key {
                latin.insert(key, position);
            } else {
                latin.entry(key).or_insert(position);
            }
            offset += word.len() + 1;
        }
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("readings.bin"), readings)?;
    let positions: Vec<_> = latin.into_values().flat_map(u32::to_le_bytes).collect();
    fs::write(out.join("latin.bin"), positions)?;
    Ok(())
}
