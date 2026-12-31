//! Deterministic kana-to-surface conversion for offline evaluation.
//! Building the immutable dictionary is separate from searching a reading.
#![forbid(unsafe_code)]

mod dictionary;
mod search;

pub use dictionary::{Dictionary, DictionaryError, Word};
pub use search::{Candidate, Conversion, SearchError, Segment, convert};
