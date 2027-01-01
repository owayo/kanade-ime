//! A million synthetic editing events split across independent composers.
//! Rebuilding the current keys must agree with undo and edits inside syllables.
use kanade_composer::{Composer, InputError};

#[test]
fn incremental_edits_match_retyping_after_undo_clear_and_rejection() {
    const KEYS: &[u8] = b"abcdefghijklmnopqrstuvwxyznnnyyxtshaiueo',.-0139";
    for seed in 1..=32_u32 {
        let mut state = seed;
        let mut composer = Composer::default();
        let mut keys = String::new();
        for step in 0..31_250 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            match state >> 24 {
                0 => {
                    keys.clear();
                    composer.clear();
                }
                1..=64 => assert_eq!(composer.backspace(), keys.pop().is_some()),
                65..=70 => assert_eq!(composer.push('🦀'), Err(InputError::UnsupportedKey)),
                71..=74 => {
                    let at = state as usize % (keys.len() + 1);
                    let end = (at + (state as usize >> 12) % 4).min(keys.len());
                    let replacement = ["", "n'", "sh", "a"][(state as usize >> 20) % 4];
                    let result = composer.replace_keys(at..end, replacement);
                    if keys.len() - (end - at) + replacement.len() > 256 {
                        assert_eq!(result, Err(InputError::TooLong));
                    } else {
                        result.unwrap();
                        keys.replace_range(at..end, replacement);
                    }
                }
                _ => {
                    let key = char::from(KEYS[state as usize % KEYS.len()]);
                    if keys.len() == 256 {
                        assert_eq!(composer.push(key), Err(InputError::TooLong));
                    } else {
                        composer.push(key).unwrap();
                        keys.push(key);
                    }
                }
            }
            assert_eq!(composer.key_count(), keys.len());
            if step % 127 == 0 || step == 31_249 || (71..=74).contains(&(state >> 24)) {
                let mut fresh = Composer::default();
                for key in keys.chars() {
                    fresh.push(key).unwrap();
                }
                assert!(
                    fresh.preedit() == composer.preedit(),
                    "seed {seed}, step {step}"
                );
                assert!(
                    fresh.reading() == composer.reading(),
                    "seed {seed}, step {step}"
                );
            }
        }
    }
}
