//! Deterministic kana-to-surface conversion for the Rust backend and evaluator.
//! Building the immutable dictionary is separate from searching a reading.
#![forbid(unsafe_code)]

mod dictionary;
mod image;
mod ranking;
mod search;

pub use dictionary::{Dictionary, DictionaryError, Word};
pub use ranking::ranked;
pub use search::{Candidate, Conversion, SearchError, Segment, convert};
