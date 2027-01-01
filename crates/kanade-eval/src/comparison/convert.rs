//! Line-oriented offline conversion. Only the requested response contains
//! candidate text. Never include the input in an error or a command argument.
use super::dictionary;
use crate::romaji;
use anyhow::Result;
use kanade_composer::{Composer, InputError};
use kanade_converter::{Dictionary, SearchError, ranked as convert};
use serde_json::{Value, json};
use std::io::{self, BufRead, Read, Write};

const USAGE: &str = "usage: kanade-eval convert-core [--kana] [--limit 1..9]";
const MAX_BYTES: usize = 256 * 4;

pub(crate) fn run(args: &[String]) -> Result<()> {
    let mut args = args.iter();
    let (mut kana, mut limit) = (false, None);
    while let Some(option) = args.next() {
        match option.as_str() {
            "--kana" if !kana => kana = true,
            "--limit" if limit.is_none() => {
                limit = args.next().and_then(|s| s.parse::<usize>().ok());
                anyhow::ensure!(matches!(limit, Some(1..=9)), USAGE);
            }
            _ => anyhow::bail!(USAGE),
        }
    }
    serve(
        &dictionary()?,
        kana,
        limit.unwrap_or(9),
        io::stdin().lock(),
        io::stdout().lock(),
    )
}

fn serve(
    dict: &Dictionary,
    kana: bool,
    limit: usize,
    mut input: impl BufRead,
    mut output: impl Write,
) -> Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        // Allow a full reading plus CRLF. Drain an oversized record without
        // ever allocating the rest or treating it as a second request.
        let count = input
            .by_ref()
            .take((MAX_BYTES + 3) as u64)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Ok(());
        }
        if count == MAX_BYTES + 3 && !line.ends_with(b"\n") {
            input.skip_until(b'\n')?;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        let response =
            decode(dict, kana, limit, &line).unwrap_or_else(|reason| json!({"error": reason}));
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

fn decode(
    dict: &Dictionary,
    kana: bool,
    limit: usize,
    bytes: &[u8],
) -> Result<Value, &'static str> {
    if bytes.len() > MAX_BYTES {
        return Err("too_long");
    }
    let text = str::from_utf8(bytes).map_err(|_| "invalid_utf8")?;
    if text.contains(char::is_control) {
        return Err("invalid_input");
    }
    let reading = if kana {
        romaji::hiragana(text)
    } else {
        let mut composer = Composer::default();
        for key in text.chars() {
            composer.push(key).map_err(|error| match error {
                InputError::TooLong => "too_long",
                _ => "invalid_input",
            })?;
        }
        composer.reading()
    };
    let result = convert(dict, &reading, limit).map_err(|error| match error {
        SearchError::EmptyReading => "empty",
        SearchError::ReadingTooLong => "too_long",
        SearchError::InvalidLimit => "invalid_limit",
    })?;
    let candidates: Vec<_> = result
        .candidates
        .iter()
        .map(|c| {
            json!({"value": c.surface, "cost": c.cost,
            "unknown_chars": c.segments.iter().filter(|s| s.unknown).count()})
        })
        .collect();
    Ok(json!({"candidates": candidates, "truncated": result.truncated}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_response_per_line_even_after_malformed_or_oversized_input() {
        let dict = Dictionary::parse("1\n0\n", &["あ\t0\t0\t2\t亜\n"]).unwrap();
        let mut input = vec![b'a'; 100_000];
        input.extend_from_slice(b"\n\xff\n\nA\na\r\na");
        let mut output = Vec::new();
        serve(&dict, false, 1, &input[..], &mut output).unwrap();
        let rows: Vec<Value> = serde_json::Deserializer::from_slice(&output)
            .into_iter()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), 6);
        for (row, code) in rows
            .iter()
            .zip(["too_long", "invalid_utf8", "empty", "invalid_input"])
        {
            assert!(*row == json!({"error": code}));
        }
        assert!(rows[4] == rows[5] && rows[4] == decode(&dict, true, 1, "ア".as_bytes()).unwrap());
        assert!(rows[4]["candidates"][0]["value"] == "亜");
        assert!(rows[4]["candidates"].as_array().unwrap().len() == 1);
    }
}
