// SPDX-License-Identifier: MIT
//! Quantized character probabilities stored in Tsumugi's GGUF metadata.
//!
//! The metadata holds the tables as text: base64 of a zlib stream. They are
//! read from that text as it is decoded and inflated, so the only large
//! memory taken for them is the tables themselves. Decoding the text whole,
//! inflating it whole and then copying the tables out of it held 50 MB more
//! than the 20 MB of Tsumugi's tables while the model was loaded, the last
//! of it as one piece of 32 MiB, and a worker that could not get that much
//! ended there.
use base64::{engine::general_purpose::STANDARD, read::DecoderReader};
use flate2::read::ZlibDecoder;
use kanade_llm::{Job, frame::Fault, profile::Preview};
use std::{
    collections::HashMap,
    io::{self, Read, Take},
};

/// The longest text of the tables, as stored and as inflated.
pub(super) const MAX_BYTES: usize = 32 * 1024 * 1024;

struct Table {
    keys: Vec<u64>,
    costs: Vec<u8>,
}

fn take<const N: usize>(data: &mut impl Read) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    data.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn count(data: &mut impl Read) -> Option<usize> {
    Some(u32::from_le_bytes(take(data)?) as usize)
}

impl Table {
    fn read<R: Read>(data: &mut Take<R>) -> Option<Self> {
        let n = count(data)?;
        // An entry is nine bytes of the text. A count that the rest of the
        // text cannot hold is refused before any memory is taken for it.
        if n.checked_mul(9)? as u64 > data.limit() {
            return None;
        }
        let mut keys = Vec::with_capacity(n);
        let mut block = [0u8; 8 * 512];
        while keys.len() < n {
            let entries = (n - keys.len()).min(block.len() / 8);
            let bytes = &mut block[..entries * 8];
            data.read_exact(bytes).ok()?;
            let (entries, _) = bytes.as_chunks::<8>();
            keys.extend(entries.iter().map(|bytes| u64::from_le_bytes(*bytes)));
        }
        let mut costs = vec![0; n];
        data.read_exact(&mut costs).ok()?;
        if keys.windows(2).any(|pair| pair[0] >= pair[1]) {
            return None;
        }
        Some(Self { keys, costs })
    }

    fn get(&self, key: u64) -> Option<i32> {
        self.keys
            .binary_search(&key)
            .ok()
            .map(|i| i32::from(self.costs[i]))
    }
}

pub(super) struct Prior {
    policy: Policy,
    ids: HashMap<char, u64>,
    unigrams: Vec<u8>,
    // Each level contains the backoff cost for a history and the cost of an observed continuation.
    levels: Vec<(Table, Table)>,
    radix: u64,
    history_modulus: u64,
    /// Later candidates scored besides the first nine, and how far their
    /// cost may exceed the best of those nine.
    extras: usize,
    cutoff: i32,
}

// The four numbers in KNG2 are unsigned quarter-nat units (quarter units for multipliers).
struct Policy {
    neural: f32,
    character: f32,
    gap_eighths: i32,
    first_bias: f32,
}

impl Policy {
    fn read(data: &mut impl Read) -> Option<Self> {
        let values: [u8; 4] = match &take(data)? {
            b"KNG1" => [4, 4, 12, 0],
            b"KNG2" => take(data)?,
            _ => return None,
        };
        let [
            neural @ 1..=16,
            character @ 1..=16,
            gap @ 0..=32,
            bias @ 0..=16,
        ] = values
        else {
            return None;
        };
        Some(Self {
            neural: f32::from(neural) / 4.0,
            character: f32::from(character) / 4.0,
            gap_eighths: i32::from(gap) * 2,
            first_bias: f32::from(bias) / 4.0,
        })
    }
}

impl Prior {
    pub(super) fn decode(encoded: &[u8], preview: &Preview) -> Result<Self, Fault> {
        if encoded.len() > MAX_BYTES {
            return Err(Fault::ModelRejected);
        }
        let inflated = ZlibDecoder::new(DecoderReader::new(encoded, &STANDARD));
        let mut prior = Self::read(inflated, MAX_BYTES)
            .and_then(|(prior, inflated)| {
                // The rest of the text is still to be base64, as when the
                // text was decoded whole before any of it was read.
                io::copy(&mut inflated.into_inner(), &mut io::sink()).ok()?;
                Some(prior)
            })
            .ok_or(Fault::ModelRejected)?;
        prior.extras = usize::from(preview.shortlist);
        prior.cutoff = i32::from(preview.shortlist_cost);
        Ok(prior)
    }

    /// Reads the tables from their inflated text, which must end with them
    /// and hold at most `limit` bytes. Returns what the text was read from.
    fn read<R: Read>(inflated: R, limit: usize) -> Option<(Self, R)> {
        let mut data = inflated.take(limit as u64);
        let policy = Policy::read(&mut data)?;
        let radix = count(&mut data)?;
        let order = count(&mut data)?;
        if !(4..=7131).contains(&radix) || order != 5 {
            return None;
        }
        let mut ids = HashMap::new();
        for id in 3..radix {
            let code = u32::from_le_bytes(take(&mut data)?);
            if ids.insert(char::from_u32(code)?, id as u64).is_some() {
                return None;
            }
        }
        let mut unigrams = vec![0; radix];
        data.read_exact(&mut unigrams).ok()?;
        let mut levels = Vec::new();
        for _ in 1..order {
            levels.push((Table::read(&mut data)?, Table::read(&mut data)?));
        }
        // Nothing follows the tables. A text longer than the limit shows
        // here too: the limit is lifted for one more byte to tell the two
        // apart from a text that ends exactly at it.
        data.set_limit(1);
        if data.read(&mut [0]).ok()? != 0 {
            return None;
        }
        let prior = Self {
            policy,
            ids,
            unigrams,
            levels,
            radix: radix as u64,
            history_modulus: (radix as u64).pow(order as u32 - 2),
            extras: 0,
            cutoff: 0,
        };
        Some((prior, data.into_inner()))
    }

    fn id(&self, c: char) -> u64 {
        self.ids.get(&c).copied().unwrap_or(2)
    }

    fn advance(&self, history: u64, symbol: u64) -> u64 {
        (history % self.history_modulus) * self.radix + symbol
    }

    fn cost(&self, mut history: u64, candidate: &str) -> i32 {
        let mut total = 0;
        for c in candidate.chars() {
            let symbol = self.id(c);
            let mut loss = i32::from(self.unigrams[symbol as usize]);
            let mut modulus = self.radix;
            for (backoff, gram) in &self.levels {
                let context = history % modulus;
                loss = gram
                    .get(context * self.radix + symbol)
                    .unwrap_or_else(|| loss + backoff.get(context).unwrap_or(0));
                modulus *= self.radix;
            }
            total += loss;
            history = self.advance(history, symbol);
        }
        total
    }

    pub(super) fn shortlist(&self, job: &Job) -> Vec<usize> {
        let keep = kanade_llm::limits::CANDIDATES.min(job.candidates.len());
        let history = job
            .context
            .chars()
            .fold(0, |h, c| self.advance(h, self.id(c)));
        let costs: Vec<_> = job
            .candidates
            .iter()
            .map(|s| self.cost(history, s))
            .collect();
        let cutoff = costs[..keep].iter().min().copied().unwrap_or_default() + self.cutoff;
        let mut extra: Vec<_> = (keep..costs.len())
            .filter(|&i| costs[i] <= cutoff)
            .collect();
        extra.sort_by_key(|&i| costs[i]);
        (0..keep)
            .chain(extra.into_iter().take(self.extras))
            .collect()
    }

    /// Puts scores of texts that follow no context on the scale of combined
    /// scores. The character model has nothing to start from there, so only
    /// the weight of the neural score applies.
    pub(super) fn weigh(&self, scores: &mut [Option<f32>]) {
        for (index, score) in scores.iter_mut().enumerate() {
            if let Some(value) = score {
                *value *= self.policy.neural;
                if index == 0 {
                    *value += self.policy.first_bias;
                }
            }
        }
    }

    pub(super) fn combine(&self, job: &Job, scores: &mut [Option<f32>]) {
        if job.context.is_empty()
            || !job.prefix.is_empty()
            || !job.suffix.is_empty()
            || scores.len() < 2
            || scores.iter().filter(|s| s.is_some()).count() < 2
        {
            return;
        }
        let history = job
            .context
            .chars()
            .fold(0, |h, c| self.advance(h, self.id(c)));
        let costs: Vec<_> = job
            .candidates
            .iter()
            .map(|text| self.cost(history, text))
            .collect();
        let mut ordered: Vec<_> = costs
            .iter()
            .zip(scores.iter())
            .filter_map(|(c, s)| s.map(|_| *c))
            .collect();
        ordered.sort_unstable();
        let use_character = ordered[1] - ordered[0] >= self.policy.gap_eighths;
        for (index, (score, cost)) in scores.iter_mut().zip(costs).enumerate() {
            if let Some(value) = score {
                *value *= self.policy.neural;
                if use_character {
                    *value -= self.policy.character * (cost - ordered[0]) as f32 / 8.0;
                }
                if index == 0 {
                    *value += self.policy.first_bias;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    #[test]
    fn original_policy_and_encoded_policy_consume_their_own_header() {
        let mut original = b"KNG1table".as_slice();
        let policy = Policy::read(&mut original).unwrap();
        assert_eq!(
            (policy.neural, policy.character, policy.gap_eighths),
            (1.0, 1.0, 24)
        );
        assert_eq!(original, b"table");
        let mut encoded = b"KNG2\x03\x0c\0\0table".as_slice();
        let policy = Policy::read(&mut encoded).unwrap();
        assert_eq!(
            (policy.neural, policy.character, policy.gap_eighths),
            (0.75, 3.0, 0)
        );
        assert_eq!(encoded, b"table");
        for data in [b"KNG2\0\x0c\0\0".as_slice(), b"KNG2\x03", b"KNG3"] {
            assert!(Policy::read(&mut &data[..]).is_none());
        }
    }

    /// The characters with identifiers of their own; the radix is three more.
    const KNOWN: [char; 3] = ['あ', 'い', '亜'];
    type Tables = Vec<(Vec<u64>, Vec<u8>)>;

    /// Eight tables with ascending keys. The sizes differ, and some are
    /// longer than what is read of a table at once.
    fn tables() -> Tables {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        [3usize, 700, 0, 1500, 512, 513, 1, 1024]
            .into_iter()
            .map(|entries| {
                let mut key = 0;
                let keys: Vec<u64> = (0..entries)
                    .map(|_| {
                        key += 1 + next() % 97;
                        key
                    })
                    .collect();
                let costs = (0..entries).map(|_| (next() % 251) as u8).collect();
                (keys, costs)
            })
            .collect()
    }
    /// The inflated text of a prior with these tables.
    fn text(tables: &Tables) -> Vec<u8> {
        let radix = KNOWN.len() as u32 + 3;
        let mut text = b"KNG2\x04\x06\x02\x01".to_vec();
        text.extend(radix.to_le_bytes());
        text.extend(5u32.to_le_bytes());
        for known in KNOWN {
            text.extend((known as u32).to_le_bytes());
        }
        text.extend((0..radix as u8).map(|id| 40 + id));
        for (keys, costs) in tables {
            text.extend((keys.len() as u32).to_le_bytes());
            for key in keys {
                text.extend(key.to_le_bytes());
            }
            text.extend(costs);
        }
        text
    }
    /// The text as the model file stores it.
    fn stored(text: &[u8]) -> Vec<u8> {
        let mut deflated = ZlibEncoder::new(Vec::new(), Compression::default());
        deflated.write_all(text).unwrap();
        STANDARD.encode(deflated.finish().unwrap()).into_bytes()
    }
    fn preview() -> Preview {
        kanade_llm::profile::CATALOG[0].preview
    }
    fn held(prior: &Prior) -> Tables {
        prior
            .levels
            .iter()
            .flat_map(|(backoff, gram)| [backoff, gram])
            .map(|table| (table.keys.clone(), table.costs.clone()))
            .collect()
    }

    #[test]
    fn the_tables_read_from_the_stored_text_are_the_ones_it_holds() {
        let tables = tables();
        let prior = Prior::decode(&stored(&text(&tables)), &preview()).unwrap();
        assert_eq!(held(&prior), tables);
        assert_eq!(prior.radix, 6);
        assert_eq!(prior.history_modulus, 6 * 6 * 6);
        assert_eq!(prior.unigrams, [40, 41, 42, 43, 44, 45]);
        let mut ids: Vec<_> = prior.ids.iter().map(|(c, id)| (*c, *id)).collect();
        ids.sort_unstable();
        assert_eq!(ids, [('あ', 3), ('い', 4), ('亜', 5)]);
        let policy = &prior.policy;
        assert_eq!(
            (
                policy.neural,
                policy.character,
                policy.gap_eighths,
                policy.first_bias
            ),
            (1.0, 1.5, 4, 0.25)
        );
        // What the registration of the model adds to them.
        assert_eq!(prior.extras, usize::from(preview().shortlist));
        assert_eq!(prior.cutoff, i32::from(preview().shortlist_cost));
        // Every entry is found under its key, and nothing under another.
        for (table, (keys, costs)) in prior
            .levels
            .iter()
            .flat_map(|(backoff, gram)| [backoff, gram])
            .zip(&tables)
        {
            for (key, cost) in keys.iter().zip(costs) {
                assert_eq!(table.get(*key), Some(i32::from(*cost)));
            }
            assert_eq!(table.get(0), None);
        }
        assert_eq!(prior.cost(0, ""), 0);
        // An unknown character has the identifier kept for all of them.
        assert_eq!(prior.id('ん'), 2);
        // The original header has the policy that it stood for.
        let mut original = text(&tables);
        original.drain(4..8);
        original[..4].copy_from_slice(b"KNG1");
        let prior = Prior::decode(&stored(&original), &preview()).unwrap();
        assert_eq!(held(&prior), tables);
        assert_eq!(prior.policy.gap_eighths, 24);
    }

    #[test]
    fn a_text_that_ends_early_or_goes_on_or_claims_too_much_is_refused() {
        let tables = tables();
        let whole = text(&tables);
        let refused = |text: &[u8]| Prior::decode(&stored(text), &preview()).is_err();
        assert!(!refused(&whole));
        // Cut anywhere: in the header, the characters, the keys of a table,
        // its costs, and just before the end.
        let cuts = [0, 3, 7, 11, 20, 30, 40, 60, 5000, whole.len() / 2];
        for cut in cuts.into_iter().chain([whole.len() - 1]) {
            assert!(refused(&whole[..cut]), "{cut}");
        }
        // Anything after the last table.
        let mut longer = whole.clone();
        longer.push(0);
        assert!(refused(&longer));
        // A table that claims more entries than the rest of the text holds
        // is refused before memory is taken for them: this count would ask
        // for 36 GB.
        let first_table = 8 + 8 + 4 * KNOWN.len() + KNOWN.len() + 3;
        let mut greedy = whole.clone();
        greedy[first_table..first_table + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(refused(&greedy));
        // The same holds to the byte for the limit of the whole text: the
        // first table has three entries of nine bytes after its count.
        let table = |limit: u64| Table::read(&mut (&whole[first_table..]).take(limit));
        assert!(table(4 + 27).is_some());
        assert!(table(4 + 26).is_none());
        // Keys out of order, and one key twice.
        let key = first_table + 4;
        for swap in [16, 8] {
            let mut unordered = whole.clone();
            let (first, second) = (key, key + swap);
            let earlier: [u8; 8] = unordered[first..first + 8].try_into().unwrap();
            unordered.copy_within(second..second + 8, first);
            if swap == 16 {
                unordered[second..second + 8].copy_from_slice(&earlier);
            }
            assert!(refused(&unordered), "{swap}");
        }
        // A character twice, no character at all, an order or a header that
        // this reader does not know.
        let mut twice = whole.clone();
        twice.copy_within(16..20, 20);
        assert!(refused(&twice));
        let mut surrogate = whole.clone();
        surrogate[16..20].copy_from_slice(&0xd800u32.to_le_bytes());
        assert!(refused(&surrogate));
        for (at, value) in [(8, 3u32), (8, 7132), (12, 4), (12, 6)] {
            let mut other = whole.clone();
            other[at..at + 4].copy_from_slice(&value.to_le_bytes());
            assert!(refused(&other), "{at} {value}");
        }
        let mut unknown = whole.clone();
        unknown[..4].copy_from_slice(b"KNG3");
        assert!(refused(&unknown));
    }

    #[test]
    fn stored_text_that_is_not_base64_of_a_zlib_stream_is_refused() {
        let whole = stored(&text(&tables()));
        let refused = |stored: &[u8]| Prior::decode(stored, &preview()).is_err();
        assert!(!refused(&whole));
        // Not base64 where the tables are, and not base64 after them: the
        // text is decoded to its end, as when it was decoded whole.
        let mut damaged = whole.clone();
        damaged[whole.len() / 2] = b'!';
        assert!(refused(&damaged));
        let mut trailing = whole.clone();
        trailing.extend(b"!!!!");
        assert!(refused(&trailing));
        // Base64 of something that is no zlib stream, and nothing at all.
        assert!(refused(STANDARD.encode(b"KNG2 and no stream").as_bytes()));
        assert!(refused(b""));
        // More text than is ever stored.
        assert!(refused(&vec![b'A'; MAX_BYTES + 4]));
    }

    #[test]
    fn inflated_text_beyond_the_limit_is_refused_wherever_it_ends() {
        // A reader that gives the valid text and then zeros without end.
        struct Endless<'a>(&'a [u8]);
        impl Read for Endless<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() {
                    buffer.fill(0);
                    return Ok(buffer.len());
                }
                self.0.read(buffer)
            }
        }
        let whole = text(&tables());
        let read = |text: &[u8], limit: usize| Prior::read(text, limit).is_some();
        // A text that ends exactly at the limit is read. One byte less of
        // limit, or one byte more of text, is not.
        assert!(read(&whole, whole.len()));
        assert!(read(&whole, whole.len() + 1));
        assert!(!read(&whole, whole.len() - 1));
        let mut longer = whole.clone();
        longer.push(0);
        assert!(!read(&longer, whole.len()));
        assert!(!read(&longer, MAX_BYTES));
        assert!(Prior::read(Endless(&whole), whole.len()).is_none());
        assert!(Prior::read(Endless(&whole), MAX_BYTES).is_none());
    }
}
