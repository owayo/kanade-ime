//! Experimental evaluation cache. All integers are little-endian.
//! The signature includes the version, followed by four u32 sizes, the square
//! i16 matrix, the index and finally the concatenated UTF-8 text. Each reading
//! stores two u16s (byte length, word count) followed by its words (left,
//! right, signed cost, surface byte length, all 16 bits).

use super::{Dictionary, DictionaryError, DictionaryError::Packed, Entry, Key, longest_prefix};

const SIGNATURE: &[u8; 8] = b"KNDC\x01\0\0\0";
// Bound even a structurally correct cache. Each non-root key needs at least
// one word, so the expanded index stays below twice the packed size.
const MAX_BYTES: usize = 128 * 1024 * 1024;

fn packed_len([dimension, keys, words, text]: [usize; 4]) -> Result<usize, DictionaryError> {
    if dimension == 0 || keys > words || (keys == 0) != (words == 0) {
        return Err(Packed);
    }
    // Every reading and surface consumes at least one byte.
    if keys.checked_add(words).ok_or(Packed)? > text || (words == 0 && text != 0) {
        return Err(Packed);
    }
    let cells = dimension.checked_mul(dimension).ok_or(Packed)?;
    let mut len = SIGNATURE.len() + 4 * 4;
    for (count, width) in [(cells, 2), (keys, 4), (words, 8), (text, 1)] {
        let bytes = count.checked_mul(width).ok_or(Packed)?;
        len = len.checked_add(bytes).ok_or(Packed)?;
    }
    (len <= MAX_BYTES).then_some(len).ok_or(Packed)
}

fn reserved<T>(count: usize) -> Result<Vec<T>, DictionaryError> {
    let mut items = Vec::new();
    items.try_reserve_exact(count).map_err(|_| Packed)?;
    Ok(items)
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], DictionaryError> {
    let (field, rest) = bytes.split_first_chunk().ok_or(Packed)?;
    *bytes = rest;
    Ok(*field)
}

fn take_text<'a>(text: &mut &'a str, len: u16) -> Result<&'a str, DictionaryError> {
    if len == 0 {
        return Err(Packed);
    }
    let (field, rest) = text.split_at_checked(usize::from(len)).ok_or(Packed)?;
    *text = rest;
    Ok(field)
}

impl Dictionary {
    /// Encodes a deterministic evaluation cache of at most 128 MiB.
    pub fn pack(&self) -> Result<Vec<u8>, DictionaryError> {
        let keys = self.keys.get(1..).ok_or(Packed)?;
        let sizes = [
            self.dimension,
            keys.len(),
            self.entries.len(),
            self.text.len(),
        ];
        let mut bytes = reserved(packed_len(sizes)?)?;
        bytes.extend_from_slice(SIGNATURE);
        for size in sizes {
            bytes.extend_from_slice(&u32::try_from(size).map_err(|_| Packed)?.to_le_bytes());
        }
        for cost in &self.connections {
            bytes.extend_from_slice(&cost.to_le_bytes());
        }
        let mut words = self.entries.iter();
        for key in keys {
            bytes.extend_from_slice(&key.len.to_le_bytes());
            bytes.extend_from_slice(&key.count.to_le_bytes());
            for word in words.by_ref().take(usize::from(key.count)) {
                bytes.extend_from_slice(&word.left.to_le_bytes());
                bytes.extend_from_slice(&word.right.to_le_bytes());
                bytes.extend_from_slice(&word.cost.to_le_bytes());
                bytes.extend_from_slice(&word.len.to_le_bytes());
            }
        }
        bytes.extend_from_slice(self.text.as_bytes());
        Ok(bytes)
    }

    /// Restores a cache without sorting. The caller verifies its digest.
    pub fn unpack(bytes: &[u8]) -> Result<Self, DictionaryError> {
        let mut data = bytes.strip_prefix(SIGNATURE).ok_or(Packed)?;
        let mut sizes = [0; 4];
        for size in &mut sizes {
            *size = usize::try_from(u32::from_le_bytes(take(&mut data)?)).map_err(|_| Packed)?;
        }
        // Prove all section lengths and allocation bounds before reserving.
        if packed_len(sizes)? != bytes.len() {
            return Err(Packed);
        }
        let [dimension, key_count, word_count, text_len] = sizes;
        let (matrix, data) = data.split_at(dimension * dimension * 2);
        let (mut index, raw) = data.split_at(data.len() - text_len);
        let text = str::from_utf8(raw).map_err(|_| Packed)?;
        if text.contains(char::is_control) {
            return Err(Packed);
        }

        let mut keys = reserved(key_count + 1)?;
        let mut entries = reserved(word_count)?;
        keys.push(Key::default());
        let mut remaining = text;
        let mut previous = "";
        for _ in 0..key_count {
            let len = u16::from_le_bytes(take(&mut index)?);
            let count = u16::from_le_bytes(take(&mut index)?);
            if count == 0 || usize::from(count) > word_count - entries.len() {
                return Err(Packed);
            }
            let offset = text.len() - remaining.len();
            let reading = take_text(&mut remaining, len)?;
            if reading <= previous {
                return Err(Packed);
            }
            previous = reading;
            // Only validated, strictly earlier keys can become parents.
            // MAX_BYTES bounds both offsets and every index below u32::MAX.
            let parent = longest_prefix(&keys, text, keys.len() - 1, reading);
            keys.push(Key {
                text: offset as u32,
                words: entries.len() as u32,
                parent: parent as u32,
                len,
                count,
            });

            let mut last = None;
            for _ in 0..count {
                let left = u16::from_le_bytes(take(&mut index)?);
                let right = u16::from_le_bytes(take(&mut index)?);
                let cost = i16::from_le_bytes(take(&mut index)?);
                let len = u16::from_le_bytes(take(&mut index)?);
                if usize::from(left) >= dimension || usize::from(right) >= dimension {
                    return Err(Packed);
                }
                let surface = take_text(&mut remaining, len)?;
                let order = (cost, surface, left, right);
                if last.is_some_and(|prior| prior > order) {
                    return Err(Packed);
                }
                last = Some(order);
                entries.push(Entry {
                    left,
                    right,
                    cost,
                    len,
                });
            }
        }
        if !index.is_empty() || !remaining.is_empty() || entries.len() != word_count {
            return Err(Packed);
        }

        let (cells, _) = matrix.as_chunks::<2>();
        let mut connections = reserved(cells.len())?;
        connections.extend(cells.iter().copied().map(i16::from_le_bytes));
        let mut owned = String::new();
        owned.try_reserve_exact(text_len).map_err(|_| Packed)?;
        owned.push_str(text);
        Ok(Self {
            dimension,
            connections: connections.into_boxed_slice(),
            text: owned.into_boxed_str(),
            keys: keys.into_boxed_slice(),
            entries: entries.into_boxed_slice(),
            predictions: Default::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MATRIX: &str = "2\n-32768\n-1\n2\n32767\n";

    fn pack(shards: &[&str]) -> Vec<u8> {
        Dictionary::parse(MATRIX, shards).unwrap().pack().unwrap()
    }

    fn reject(bytes: &[u8]) {
        assert_eq!(Dictionary::unpack(bytes).err(), Some(Packed));
    }

    #[test]
    fn deterministic_round_trip_rebuilds_branching_prefixes() {
        let a = "あいえ\t0\t1\t32767\t𠮷\nあ\t1\t0\t-32768\t亜\nあい\t0\t0\t0\t愛\n";
        let b = "あいう\t1\t1\t4\t語\nあい\t0\t0\t0\t愛\nあお\t0\t0\t1\t青\n";
        let bytes = pack(&[a, b]);
        assert!(bytes == pack(&[b, a]));
        let restored = Dictionary::unpack(&bytes).unwrap();
        assert!(restored.pack().unwrap() == bytes);
        let original = Dictionary::parse(MATRIX, &[a, b]).unwrap();
        assert_eq!(restored.len(), 6);
        for right in 0..2 {
            for left in 0..2 {
                assert_eq!(
                    restored.connection(right, left),
                    original.connection(right, left)
                );
            }
        }
        for input in ["", "あ", "あいう", "あいえお", "あお", "い"] {
            let collect = |dictionary: &Dictionary| {
                let mut rows = Vec::new();
                dictionary.visit_prefixes(input, |w| {
                    rows.push((
                        w.reading.to_owned(),
                        w.surface.to_owned(),
                        w.left,
                        w.right,
                        w.cost,
                    ));
                    true
                });
                rows
            };
            assert!(collect(&original) == collect(&restored));
        }
    }

    #[test]
    fn empty_vocabulary_keeps_the_root() {
        let restored = Dictionary::unpack(&pack(&[])).unwrap();
        assert!(restored.is_empty());
        restored.visit_prefixes("a", |_| panic!());
    }

    #[test]
    fn rejects_truncation_trailing_data_and_impossible_sizes() {
        let mut bytes = pack(&["あ\t0\t1\t0\t亜\n"]);
        for end in 0..bytes.len() {
            reject(&bytes[..end]);
        }
        for offset in [8, 12, 16, 20] {
            for size in [0u32, u32::MAX] {
                let mut damaged = bytes.clone();
                damaged[offset..offset + 4].copy_from_slice(&size.to_le_bytes());
                reject(&damaged);
            }
        }
        bytes.push(0);
        reject(&bytes);
        bytes[20] += 1;
        *bytes.last_mut().unwrap() = b'x';
        reject(&bytes);
        assert_eq!(packed_len([1, 1, 1, MAX_BYTES]), Err(Packed));
        assert_eq!(packed_len([usize::MAX, 0, 0, 0]), Err(Packed));
    }

    #[test]
    fn rejects_corrupt_index_text_and_noncanonical_order() {
        // Header + matrix occupy 32 bytes. Two identical words for a, one for b.
        let bytes = pack(&["a\t0\t0\t0\tA\na\t0\t0\t0\tA\nb\t0\t0\t0\tB\n"]);
        let key = 32;
        let word = key + 4;
        let text = key + 2 * 4 + 3 * 8;
        for (at, value) in [
            (0, 0),
            (4, 2), // signature and version
            (key, 0),
            (key, 255),
            (key + 2, 0),
            (key + 2, 4),
            (word, 2),
            (word + 2, 2), // IDs
            (word + 6, 0),
            (word + 6, 255), // surface length
            (word + 4, 1),
            (text + 1, b'B'),
            (word, 1),
            (word + 2, 1), // word order
            (text + 3, b'a'),
            (text + 3, b'Z'), // duplicate or descending readings
            (text, 0xff),
            (text, 0),
            (text + 1, b'\n'),
        ] {
            let mut damaged = bytes.clone();
            damaged[at] = value;
            reject(&damaged);
        }
        for start in [text, text + 1] {
            let mut damaged = bytes.clone();
            damaged[start..start + 2].copy_from_slice("é".as_bytes());
            reject(&damaged);
        }
    }
}
