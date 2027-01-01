//! Keep one copy of each string and preserve the source order of hits per reading.
#[path = "src/data.rs"]
mod data;

use std::{env, error::Error, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    const SOURCE: &str = "data/catalog.json";
    println!("cargo:rerun-if-changed={SOURCE}");
    let bytes = fs::read(SOURCE)?;
    assert!(!bytes.contains(&b'\r'), "{SOURCE} must use LF line endings");
    let source: data::Data = serde_json::from_slice(&bytes)?;
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());

    // Each range uses adjacent u32 offsets, measured in bytes for strings and
    // in u16 elements for hit lists. The first reading follows the last emoji.
    let mut text = String::new();
    let mut entries = vec![0; 4];
    for emoji in &source.entries {
        text.push_str(emoji);
        entries.extend(u32::try_from(text.len())?.to_le_bytes());
    }
    let mut keys = u32::try_from(text.len())?.to_le_bytes().to_vec();
    let mut hits = Vec::new();
    let mut ranges = vec![0; 4];
    for (key, choices) in source.readings {
        text.push_str(&key);
        keys.extend(u32::try_from(text.len())?.to_le_bytes());
        assert!(
            choices.len() <= data::LIMIT,
            "too many emoji for one reading"
        );
        for hit in choices {
            assert!(
                usize::from(hit.emoji) < source.entries.len(),
                "invalid emoji index"
            );
            hits.extend(hit.emoji.to_le_bytes());
        }
        ranges.extend(u32::try_from(hits.len() / 2)?.to_le_bytes());
    }
    fs::write(out.join("catalog.txt"), text)?;
    fs::write(out.join("entries.bin"), entries)?;
    fs::write(out.join("keys.bin"), keys)?;
    fs::write(out.join("hits.bin"), hits)?;
    fs::write(out.join("ranges.bin"), ranges)?;
    Ok(())
}
