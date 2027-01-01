//! The shared frontend represents F6 through F10 as control letters.
pub(super) fn form(command: &str, reading: &str, raw: &str) -> String {
    match command {
        "i" => katakana(reading),
        "o" => half_kana(&katakana(reading)),
        "p" => full_width(raw),
        "t" => raw.to_owned(),
        _ => reading.to_owned(),
    }
}

pub(super) fn full_width(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '!'..='~' => char::from_u32(c as u32 + 0xfee0).unwrap_or(c),
            ' ' => '　',
            _ => c,
        })
        .collect()
}

fn katakana(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'ぁ'..='ゖ' | 'ゝ'..='ゞ' => char::from_u32(c as u32 + 0x60).unwrap_or(c),
            _ => c,
        })
        .collect()
}

fn half_kana(kana: &str) -> String {
    // The base characters are ordered exactly as U+FF61 through U+FF9F.
    const FULL: &str = "。「」、・ヲァィゥェォャュョッーアイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワン゛゜";
    let mut output = String::new();
    for ch in kana.chars() {
        let (base, mark) = match ch {
            'ヴ' => ('ウ', Some('ﾞ')),
            'ガ' | 'ギ' | 'グ' | 'ゲ' | 'ゴ' | 'ザ' | 'ジ' | 'ズ' | 'ゼ' | 'ゾ' | 'ダ' | 'ヂ'
            | 'ヅ' | 'デ' | 'ド' | 'バ' | 'ビ' | 'ブ' | 'ベ' | 'ボ' => {
                (char::from_u32(ch as u32 - 1).unwrap_or(ch), Some('ﾞ'))
            }
            'パ' | 'ピ' | 'プ' | 'ペ' | 'ポ' => {
                (char::from_u32(ch as u32 - 2).unwrap_or(ch), Some('ﾟ'))
            }
            _ => (ch, None),
        };
        let half = FULL
            .chars()
            .position(|c| c == base)
            .and_then(|index| char::from_u32(0xff61 + index as u32));
        output.push(half.unwrap_or(base));
        output.extend(mark);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn function_keys_preserve_letters_and_voicing() {
        assert!(form("o", "ぱん、がっこう。ゔぁ", "") == "ﾊﾟﾝ､ｶﾞｯｺｳ｡ｳﾞｧ");
        assert!(form("p", "", "a9+z") == "ａ９＋ｚ");
        assert!(form("i", "にほんご", "") == "ニホンゴ");
    }
}
