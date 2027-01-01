// SPDX-License-Identifier: MIT
//! The allocator of the inference worker in a process of its own: a request
//! for memory that the system cannot satisfy ends the process with the exit
//! code kept for that, and nothing else changes.
//!
//! A test of the usual kind runs in a process that the test harness owns.
//! This one is its own program: it runs itself again once for each case and
//! looks at how that process ended.
use kanade_llm::memory::{self, EXIT_OUT_OF_MEMORY, LeaveWhenExhausted};
use std::{
    hint::black_box,
    process::{Command, Stdio, exit},
};

#[global_allocator]
static ALLOCATOR: LeaveWhenExhausted = LeaveWhenExhausted;

/// Names the case that a process of this program is to play.
const CASE: &str = "KANADE_TEST_EXHAUSTION_CASE";
/// More than any system has to give, and still a size that may be asked for.
const TOO_MUCH: usize = isize::MAX as usize / 4;
/// The exit code of a case that got to its end.
const FINISHED: i32 = 0;

fn play(case: &str) -> ! {
    match case {
        // Memory that is to be had is given and given back as ever.
        "ordinary" => {
            let numbers: Vec<u64> = (0..100_000).collect();
            let mut text = String::new();
            for number in &numbers {
                text.push_str(&number.to_string());
            }
            let grown = black_box(text).len();
            let sum = black_box(numbers).iter().sum::<u64>();
            if (grown, sum) != (488_890, 4_999_950_000) {
                exit(3);
            }
        }
        "allocate" => {
            let block: Vec<u8> = Vec::with_capacity(black_box(TOO_MUCH));
            black_box(block.as_ptr());
        }
        "allocate zeroed" => {
            let block = vec![0u8; black_box(TOO_MUCH)];
            black_box(block.as_ptr());
        }
        "grow" => {
            let mut block = vec![1u8; 4096];
            block.reserve(black_box(TOO_MUCH));
            black_box(block.as_ptr());
        }
        // A caller that asks whether the memory is to be had does not learn
        // that it is not: the process has ended by then.
        "ask first" => {
            let mut block = Vec::<u8>::new();
            black_box(block.try_reserve(black_box(TOO_MUCH)).is_err());
            // Keep the allocation observable even when the release build inlines try_reserve.
            black_box(block.as_ptr());
        }
        "leave" => memory::leave(),
        _ => exit(2),
    }
    exit(FINISHED)
}

fn main() {
    if let Ok(case) = std::env::var(CASE) {
        play(&case);
    }
    let program = std::env::current_exe().expect("this program has a path");
    let cases = [
        ("ordinary", FINISHED),
        ("allocate", EXIT_OUT_OF_MEMORY),
        ("allocate zeroed", EXIT_OUT_OF_MEMORY),
        ("grow", EXIT_OUT_OF_MEMORY),
        ("ask first", EXIT_OUT_OF_MEMORY),
        ("leave", EXIT_OUT_OF_MEMORY),
    ];
    let mut failed = 0;
    for (case, expected) in cases {
        let ended = Command::new(&program)
            .env(CASE, case)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.code());
        let passed = matches!(ended, Ok(Some(code)) if code == expected);
        println!("test {case} ... {}", if passed { "ok" } else { "FAILED" });
        if !passed {
            println!("  ended with {ended:?}, expected exit code {expected}");
            failed += 1;
        }
    }
    println!(
        "\ntest result: {}. {} passed; {failed} failed",
        if failed == 0 { "ok" } else { "FAILED" },
        cases.len() - failed
    );
    exit(i32::from(failed != 0));
}
