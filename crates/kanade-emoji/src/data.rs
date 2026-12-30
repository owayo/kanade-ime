//! Source format shared by the catalogue generator and the build script.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const LIMIT: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Hit {
    pub emoji: u16,
    pub sources: u16,
}

#[derive(Serialize, Deserialize)]
pub struct Data {
    pub format: u8,
    pub unicode: String,
    pub entries: Vec<String>,
    pub readings: BTreeMap<String, Vec<Hit>>,
    pub sources: BTreeMap<String, String>,
    pub dictionary_sha256: String,
}
