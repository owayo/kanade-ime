// SPDX-License-Identifier: MIT
//! Read immutable prefix links and suggestion blocks computed by the dictionary builder.
//! The index belongs to the executable. No untrusted file supplies links or ranks.
use super::{Block, Dictionary, Rank};
use crate::dictionary::{Entry, Key};
use sha2::{Digest, Sha256};
use std::{io, sync::OnceLock};

const INDEX: &[u8] = include_bytes!("../../../../../data/kanade.idx");
const INVALID: io::ErrorKind = io::ErrorKind::InvalidData;

impl Dictionary {
    /// Generate only from a fully decoded and validated distribution.
    pub fn startup_index(&self) -> Result<Vec<u8>, crate::DictionaryError> {
        self.prepare_predictions();
        let image = self.image()?;
        let mut out = Vec::from(Sha256::digest(&image).as_slice());
        let mut number = |n: u32| out.extend_from_slice(&n.to_le_bytes());
        number(image.len() as u32);
        number(self.dimension as u32);
        number(self.keys.len() as u32);
        number(self.entries.len() as u32);
        number(self.text.len() as u32);
        for key in &self.keys[1..] {
            number(key.parent);
        }
        for block in self
            .predictions
            .get()
            .ok_or(crate::DictionaryError::Packed)?
        {
            number(block.keys.end as u32);
            number(block.choices.len() as u32);
            for choice in &block.choices {
                number(choice.cost as u32);
                number(choice.key);
                number(choice.entry);
                number(choice.start);
            }
        }
        Ok(out)
    }

    pub(crate) fn verify_index(&self) -> io::Result<()> {
        let index = self.startup_index().map_err(|_| INVALID)?;
        if index != INDEX {
            return Err(io::Error::new(
                INVALID,
                "dictionary prediction index mismatch",
            ));
        }
        Ok(())
    }

    /// Hash exactly the bytes we decode. Never publish a partially verified dictionary.
    pub(crate) fn open_indexed(bytes: &[u8]) -> io::Result<Self> {
        let (digest, index) = INDEX.split_at_checked(32).ok_or(INVALID)?;
        let mut index = index
            .as_chunks::<4>()
            .0
            .iter()
            .map(|v| u32::from_le_bytes(*v) as usize);
        if index.next() != Some(bytes.len()) || !crate::image::pinned(digest) {
            return Err(INVALID.into());
        }
        std::thread::scope(|scope| {
            let hash = std::thread::Builder::new().spawn_scoped(scope, || Sha256::digest(bytes));
            let dict = Self::decode_indexed(bytes, &mut index);
            let actual = match hash {
                Ok(handle) => handle.join().map_err(|_| INVALID)?,
                Err(_) => Sha256::digest(bytes),
            };
            if &actual[..] != digest {
                return Err(INVALID.into());
            }
            dict
        })
    }

    fn decode_indexed(bytes: &[u8], index: &mut impl Iterator<Item = usize>) -> io::Result<Self> {
        let dimension = index.next().ok_or(INVALID)?;
        let keys_len = index.next().ok_or(INVALID)?;
        let words_len = index.next().ok_or(INVALID)?;
        let text_len = index.next().ok_or(INVALID)?;
        // All allocation sizes and section boundaries come from the compiled index.
        let data = bytes
            .get(24..bytes.len().saturating_sub(32))
            .ok_or(INVALID)?;
        let cells = dimension
            .checked_mul(dimension)
            .and_then(|n| n.checked_mul(2))
            .ok_or(INVALID)?;
        let (matrix, records) = data.split_at_checked(cells).ok_or(INVALID)?;
        let (records, text) = records.split_at(records.len().checked_sub(text_len).ok_or(INVALID)?);
        // UTF-8 validation and table expansion touch disjoint regions.
        std::thread::scope(|scope| {
            let validate = || {
                String::from_utf8(text.to_vec())
                    .map(String::into_boxed_str)
                    .map_err(|_| INVALID)
            };
            let utf8 = std::thread::Builder::new().spawn_scoped(scope, validate);
            let connections = matrix
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(i16::from_le_bytes)
                .collect();
            if keys_len == 0
                || keys_len > words_len + 1
                || words_len > records.len() / 8
                || text_len > u32::MAX as usize
            {
                return Err(INVALID.into());
            }
            let mut keys = Vec::with_capacity(keys_len);
            let mut entries = Vec::with_capacity(words_len);
            keys.push(Key::default());
            let mut offset = 0usize;
            let mut records = records.as_chunks::<4>().0.iter();
            for _ in 1..keys_len {
                let &[a, b, c, d] = records.next().ok_or(INVALID)?;
                let len = u16::from_le_bytes([a, b]);
                let count = u16::from_le_bytes([c, d]);
                if count as usize > words_len - entries.len() {
                    return Err(INVALID.into());
                }
                keys.push(Key {
                    text: offset as u32,
                    words: entries.len() as u32,
                    parent: index.next().ok_or(INVALID)? as u32,
                    len,
                    count,
                });
                offset += len as usize;
                for _ in 0..count {
                    let &[a, b, c, d] = records.next().ok_or(INVALID)?;
                    let &[e, f, g, h] = records.next().ok_or(INVALID)?;
                    let len = u16::from_le_bytes([g, h]);
                    entries.push(Entry {
                        left: u16::from_le_bytes([a, b]),
                        right: u16::from_le_bytes([c, d]),
                        cost: i16::from_le_bytes([e, f]),
                        len,
                    });
                    offset += len as usize;
                }
            }
            if offset != text_len || entries.len() != words_len || records.len() != 0 {
                return Err(INVALID.into());
            }
            let mut start = 0;
            let mut blocks = Vec::new();
            while let Some(end) = index.next() {
                let len = index.next().ok_or(INVALID)?;
                if len > super::MAX_CHOICES || end <= start || end > keys_len {
                    return Err(INVALID.into());
                }
                let mut choices = Vec::with_capacity(len);
                for _ in 0..len {
                    choices.push(Rank {
                        cost: index.next().ok_or(INVALID)? as i32,
                        key: index.next().ok_or(INVALID)? as u32,
                        entry: index.next().ok_or(INVALID)? as u32,
                        start: index.next().ok_or(INVALID)? as u32,
                    });
                }
                blocks.push(Block {
                    keys: start..end,
                    choices: choices.into_boxed_slice(),
                });
                start = end;
            }
            if start != keys_len {
                return Err(INVALID.into());
            }
            let text = match utf8 {
                Ok(worker) => worker.join().map_err(|_| INVALID)??,
                Err(_) => validate()?,
            };
            Ok(Self {
                dimension,
                connections,
                keys: keys.into_boxed_slice(),
                entries: entries.into_boxed_slice(),
                text,
                predictions: OnceLock::from(blocks),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ranked;
    use std::path::Path;

    #[test]
    fn distribution_index_is_reproducible_and_rejects_corruption() {
        let archive = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/kanade.knd.gz");
        let mut bytes = Dictionary::unpack_distribution(&archive).unwrap();
        let fast = Dictionary::open_indexed(&bytes).unwrap();
        let full = Dictionary::from_image(&bytes).unwrap();
        assert!(fast.image().unwrap() == bytes);
        assert_eq!(fast.len(), full.len());
        for prefix in [
            "あ",
            "きょう",
            "おはよう",
            "こうせい",
            "にほんご",
            "ん",
            "えーぴーあい",
            "かんじへん",
            "せいせいえー",
        ] {
            assert!(ranked(&fast, prefix, 9).unwrap() == ranked(&full, prefix, 9).unwrap());
            let keys = |dict: &Dictionary| {
                dict.completions(prefix, 9)
                    .iter()
                    .map(|word| (word.reading.to_owned(), word.surface.to_owned()))
                    .collect::<Vec<_>>()
            };
            assert!(keys(&fast) == keys(&full));
        }
        assert!(Dictionary::open_indexed(&bytes[..bytes.len() - 1]).is_err());
        for i in [0, bytes.len() / 2, bytes.len() - 1] {
            bytes[i] ^= 1;
            assert!(Dictionary::open_indexed(&bytes).is_err());
            bytes[i] ^= 1;
        }
    }
}
