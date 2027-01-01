//! In-memory romaji composition shared by the Rust backend and evaluator.
#![forbid(unsafe_code)]

mod romaji;
pub use romaji::{Composer, InputError};
