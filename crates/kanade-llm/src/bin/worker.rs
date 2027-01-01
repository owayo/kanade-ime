// SPDX-License-Identifier: MIT
#![cfg_attr(
    not(test),
    deny(
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_types
    )
)]
//! Isolated inference worker. It speaks only the private frame protocol on its
//! standard streams, writes no diagnostics and stores nothing.
#[path = "worker/char_prior.rs"]
mod char_prior;
#[path = "worker/lattice.rs"]
mod lattice;
#[path = "worker/threads.rs"]
mod threads;
use kanade_llm::{
    Job, Lattice, Path, SPAN_STEP, cpu,
    frame::{self, Fault, Loaded, Reply, Request},
    limits,
    memory::{self, LeaveWhenExhausted},
    profile::{self, Profile},
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read},
    time::{Duration, Instant},
};

/// A request for memory that cannot be satisfied ends the worker at once
/// with the exit code kept for that. See `kanade_llm::memory`.
#[global_allocator]
static ALLOCATOR: LeaveWhenExhausted = LeaveWhenExhausted;

fn main() {
    #[cfg(windows)]
    kanade_ipc::windows::leave_no_crash_record();
    // The runtime does not look at the processor and would be ended by the
    // system. Nothing of it may run before this, nor afterwards: what it
    // registered for an exit is compiled like the rest of it.
    if !cpu::supported() {
        memory::leave_with(cpu::EXIT_UNSUPPORTED);
    }
    // The runtime's allocations get the same end as this program's.
    memory::leave_when_the_runtime_is_exhausted();
    let mut input = io::stdin().lock();
    let Some(mut output) = private_output() else {
        return;
    };
    // Without its restrictions the worker does not serve anything.
    if !isolate() {
        return;
    }
    if send(
        &mut output,
        &Reply::Hello {
            protocol: frame::PROTOCOL,
            runtime: profile::RUNTIME.into(),
            accelerators: llama::accelerators(),
        },
    )
    .is_err()
    {
        return;
    }
    // The loaded model together with the one profile registered for it.
    let mut runtime: Option<(llama::Runtime, &'static Profile)> = None;
    // A closed pipe means the parent is gone: stop immediately.
    while let Ok(body) = frame::read(&mut input) {
        let Some(request) = Request::decode(&body) else {
            let _ = send(
                &mut output,
                &Reply::Error {
                    id: 0,
                    fault: Fault::Malformed,
                },
            );
            break;
        };
        let reply = match request {
            Request::Shutdown => break,
            Request::Load {
                path,
                threads,
                model,
            } => {
                if runtime.is_some() {
                    Reply::Error {
                        id: 0,
                        fault: Fault::AlreadyLoaded,
                    }
                } else {
                    match load(&path, threads, &model) {
                        Ok((loaded, profile, report)) => {
                            runtime = Some((loaded, profile));
                            Reply::Loaded(report)
                        }
                        Err(fault) => Reply::Error { id: 0, fault },
                    }
                }
            }
            Request::Score {
                id,
                budget_ms,
                job,
                sentence,
            } => match runtime.as_mut() {
                None => Reply::Error {
                    id,
                    fault: Fault::NotLoaded,
                },
                Some((runtime, profile)) => {
                    let budget = Duration::from_millis(budget_ms.min(limits::BUDGET_MS) as u64);
                    let indices = if sentence && job.candidates.len() > limits::CANDIDATES {
                        runtime
                            .prior
                            .as_ref()
                            .map(|p| p.shortlist(&job))
                            .unwrap_or_else(|| (0..limits::CANDIDATES).collect())
                    } else {
                        (0..job.candidates.len()).collect()
                    };
                    let mut selected = job.clone();
                    selected.candidates =
                        indices.iter().map(|&i| job.candidates[i].clone()).collect();
                    match score(runtime, profile, &selected, budget) {
                        Ok((mut local, tokens)) => {
                            if sentence && let Some(prior) = &runtime.prior {
                                prior.combine(&selected, &mut local);
                            }
                            let mut scores = vec![None; job.candidates.len()];
                            for (index, value) in indices.into_iter().zip(local) {
                                scores[index] = value;
                            }
                            Reply::Scores { id, scores, tokens }
                        }
                        Err(fault) => Reply::Error { id, fault },
                    }
                }
            },
            Request::Search {
                id,
                budget_ms,
                lattice,
            } => match runtime.as_mut() {
                None => Reply::Error {
                    id,
                    fault: Fault::NotLoaded,
                },
                Some((runtime, profile)) => {
                    let budget = Duration::from_millis(budget_ms.min(limits::BUDGET_MS) as u64);
                    match search(runtime, profile, &lattice, budget) {
                        Ok((paths, tokens)) => Reply::Paths { id, paths, tokens },
                        Err(fault) => Reply::Error { id, fault },
                    }
                }
            },
            Request::Tokenize { id, texts } => match runtime.as_ref() {
                None => Reply::Error {
                    id,
                    fault: Fault::NotLoaded,
                },
                Some((runtime, _)) => {
                    match texts
                        .iter()
                        .map(|text| {
                            runtime
                                .tokenize(text)
                                .map(|ids| ids.map(|ids| ids.iter().map(|t| *t as u32).collect()))
                        })
                        .collect::<Result<Vec<_>, _>>()
                    {
                        Ok(ids) => Reply::Tokens { id, ids },
                        Err(fault) => Reply::Error { id, fault },
                    }
                }
            },
        };
        if send(&mut output, &reply).is_err() {
            break;
        }
    }
}

fn send(output: &mut File, reply: &Reply) -> io::Result<()> {
    frame::write(output, &reply.encode())
}

/// Keeps the frame channel private: anything the runtime prints to the standard
/// output or error stream goes to the null device instead of the parent.
#[cfg(unix)]
fn private_output() -> Option<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let null = File::options().write(true).open("/dev/null").ok()?;
    // SAFETY: the descriptors are valid for the whole process and the duplicate
    // is owned by exactly one `File`.
    unsafe {
        let channel = libc::dup(1);
        if channel < 0 || libc::dup2(null.as_raw_fd(), 1) < 0 || libc::dup2(null.as_raw_fd(), 2) < 0
        {
            return None;
        }
        libc::fcntl(channel, libc::F_SETFD, libc::FD_CLOEXEC);
        Some(File::from_raw_fd(channel))
    }
}
#[cfg(windows)]
fn private_output() -> Option<File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    // The parent already sends the error stream to the null device.
    // SAFETY: the standard output handle is valid for the whole process and
    // this `File` is its only user.
    Some(unsafe { File::from_raw_handle(io::stdout().as_raw_handle()) })
}

/// Drops what inference never needs: the network, writing files and starting
/// processes. Reading the model and using the already open pipes still work.
#[cfg(target_os = "macos")]
fn isolate() -> bool {
    use std::ffi::{c_char, c_int};
    unsafe extern "C" {
        fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
    }
    let profile = c"(version 1)(allow default)(deny network*)(deny file-write*)(deny process-fork)(deny process-exec)";
    let mut error = std::ptr::null_mut();
    // SAFETY: a NUL-terminated profile and a valid out-pointer. The message
    // buffer of a failed call is deliberately neither read nor freed.
    unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) == 0 }
}
/// Other systems rely on the private pipes and the cleared environment only.
#[cfg(not(target_os = "macos"))]
fn isolate() -> bool {
    true
}

/// Loads `path` as the registered model `id`. The profile comes from this
/// build's registry and from nowhere else; a file or vocabulary that is not
/// the registered one is refused.
fn load(
    path: &str,
    threads: u8,
    id: &str,
) -> Result<(llama::Runtime, &'static Profile, Loaded), Fault> {
    let model = profile::model(id).ok_or(Fault::UnknownModel)?;
    let profile = model.profile;
    if !profile.well_formed() {
        return Err(Fault::Internal);
    }
    let identity = |file: &File| {
        let meta = file.metadata().map_err(|_| Fault::ModelUnreadable)?;
        if !meta.is_file() {
            return Err(Fault::ModelUnreadable);
        }
        Ok((meta.len(), meta.modified().ok()))
    };
    let mut file = File::open(path).map_err(|_| Fault::ModelUnreadable)?;
    let before = identity(&file)?;
    if before.0 != model.size {
        return Err(Fault::ProfileMismatch);
    }
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let len = file.read(&mut buffer).map_err(|_| Fault::ModelUnreadable)?;
        if len == 0 {
            break;
        }
        size += len as u64;
        digest.update(&buffer[..len]);
    }
    let model_sha256: [u8; 32] = digest.finalize().into();
    // Only the registered file reaches the runtime's parser.
    if size != model.size || profile::hex(&model_sha256) != model.sha256 {
        return Err(Fault::ProfileMismatch);
    }
    let threads = threads::for_worker(threads);
    let runtime = llama::Runtime::load(path, threads, profile, &model.preview)?;
    // The runtime reads the same path again. Refuse a file replaced meanwhile.
    let after = identity(&File::open(path).map_err(|_| Fault::ModelUnreadable)?)?;
    if before != after || before.0 != size {
        return Err(Fault::ModelChanged);
    }
    let vocab_sha256 = runtime.vocab_digest();
    if runtime.vocab_size() as u32 != profile.vocab_size
        || profile::hex(&vocab_sha256) != profile.vocab_sha256
    {
        return Err(Fault::ProfileMismatch);
    }
    let report = Loaded {
        model_sha256,
        model_size: size,
        vocab_sha256,
        vocab_size: runtime.vocab_size() as u32,
        profile_sha256: profile.digest(),
        start: profile.start,
        end: runtime.end() as u32,
        context_tokens: limits::CONTEXT_TOKENS,
        threads,
    };
    Ok((runtime, profile, report))
}

fn score(
    runtime: &mut llama::Runtime,
    profile: &Profile,
    job: &Job,
    budget: Duration,
) -> Result<(Vec<Option<f32>>, u32), Fault> {
    let prompt = &profile.prompt;
    // Text that contains a marker of this profile is refused as a whole.
    // Nothing is removed from a reading or a surface.
    if !prompt.admits(job) {
        return Err(Fault::Reserved);
    }
    let deadline = Instant::now() + budget;
    let unscored = || Ok((vec![None; job.candidates.len()], 0));
    let Some(mut conditioning) = conditioning(runtime, profile, &job.context, &job.reading)? else {
        return unscored();
    };
    let Some(prefix) = runtime.tokenize(&prompt.normalize(&job.prefix))? else {
        return unscored();
    };
    conditioning.extend(prefix);
    if conditioning.len() > limits::PROMPT_TOKENS {
        return Err(Fault::TooLong);
    }
    let mut continuations = Vec::with_capacity(job.candidates.len());
    for candidate in &job.candidates {
        let mut text = prompt.normalize(candidate);
        text.push_str(&prompt.normalize(&job.suffix));
        continuations.push(
            runtime
                .tokenize(&text)?
                .filter(|ids| !ids.is_empty() && ids.len() < limits::CONTINUATION_TOKENS),
        );
    }
    runtime.score(&conditioning, &continuations, deadline)
}

/// Tokens of the context and the reading that a spelling is written after.
/// `None` when the tokenizer reproduces nothing of a context that was given.
fn conditioning(
    runtime: &llama::Runtime,
    profile: &Profile,
    context: &str,
    reading: &str,
) -> Result<Option<Vec<i32>>, Fault> {
    let prompt = &profile.prompt;
    // Keep the longest trailing context the tokenizer reproduces exactly.
    let normalized = prompt.normalize(context);
    let mut from = normalized.len();
    for (index, c) in normalized.char_indices().rev() {
        let mut bytes = [0; 4];
        if runtime.tokenize(c.encode_utf8(&mut bytes))?.is_none() {
            break;
        }
        from = index;
    }
    let kept = &normalized[from..];
    if kept.is_empty() && !context.is_empty() {
        return Ok(None);
    }
    // A start token only where the profile names one.
    let mut tokens = Vec::new();
    tokens.extend(profile.start.map(|start| start as i32));
    tokens.extend(
        runtime
            .tokenize(&prompt.conditioning(kept, &prompt.reading(reading)))?
            .ok_or(Fault::Tokenizer)?,
    );
    Ok(Some(tokens))
}

/// Characters decoded at once in a search, besides those of the displayed text.
const SEARCH_WIDTH: usize = 12;
/// A beginning this far below the best one cannot become one of the texts
/// that are compared with the display.
const SEARCH_SLACK: f64 = 12.0;
/// Decoded tokens after which a search only completes what it has.
const SEARCH_TOKENS: usize = 480;

/// The likeliest combinations of a window's spellings, the displayed one
/// first, scored like the candidates of a sentence.
fn search(
    runtime: &mut llama::Runtime,
    profile: &Profile,
    lattice: &Lattice,
    budget: Duration,
) -> Result<(Vec<Path>, u32), Fault> {
    let prompt = &profile.prompt;
    // Text that contains a marker of this profile is refused as a whole.
    if !prompt.admits_lattice(lattice) {
        return Err(Fault::Reserved);
    }
    let Some(beam) = runtime.beam() else {
        return Err(Fault::Internal);
    };
    let deadline = Instant::now() + budget;
    let Some(conditioning) = conditioning(runtime, profile, &lattice.context, &lattice.reading)?
    else {
        return Err(Fault::Tokenizer);
    };
    // The search writes a text one character at a time, so a spelling is
    // usable only when its characters tokenize as the whole does.
    // A path is reported in the characters that the engine sent.
    let spell = |text: &str| -> Result<Option<lattice::Tokens>, Fault> {
        let Some(whole) = runtime.tokenize(&prompt.normalize(text))? else {
            return Ok(None);
        };
        let mut tokens = Vec::with_capacity(whole.len());
        for c in text.chars() {
            let mut bytes = [0; 4];
            let Some(ids) = runtime.tokenize(&prompt.normalize(c.encode_utf8(&mut bytes)))? else {
                return Ok(None);
            };
            // A character that the format drops would vanish from the path.
            if ids.is_empty() {
                return Ok(None);
            }
            tokens.extend(
                ids.iter()
                    .enumerate()
                    .map(|(index, id)| (*id, (index == 0).then_some(c))),
            );
        }
        let same = !tokens.is_empty() && tokens.iter().map(|token| token.0).eq(whole);
        Ok(same.then_some(tokens))
    };
    let mut graph = Vec::with_capacity(lattice.segments.len());
    for (index, choices) in lattice.segments.iter().enumerate() {
        let mut edges = Vec::new();
        for (rank, choice) in choices.iter().enumerate() {
            match spell(choice)? {
                Some(tokens) => edges.push(lattice::Edge {
                    to: index + 1,
                    step: rank as u16,
                    tokens,
                }),
                // Without the displayed spelling there is nothing to compare with.
                None if rank == 0 => return Err(Fault::Tokenizer),
                None => {}
            }
        }
        for (number, span) in lattice.spans.iter().enumerate() {
            if usize::from(span.first) == index
                && let Some(tokens) = spell(&span.text)?
            {
                edges.push(lattice::Edge {
                    to: usize::from(span.end),
                    step: SPAN_STEP | number as u16,
                    tokens,
                });
            }
        }
        graph.push(edges);
    }
    let bounds = lattice::Bounds {
        beam,
        width: SEARCH_WIDTH,
        slack: SEARCH_SLACK,
        paths: limits::SEARCH_PATHS,
        tokens: SEARCH_TOKENS,
        end: runtime.end(),
        dot: runtime.dot(),
    };
    let last = prompt.normalize(&lattice.context).chars().last();
    let found = runtime
        .open(&conditioning, deadline)
        .and_then(|first| lattice::search(runtime, first, last, &graph, &bounds));
    runtime.close();
    let (found, tokens) = found.map_err(|fault| match fault {
        Fault::Decode if Instant::now() >= deadline => Fault::Deadline,
        other => other,
    })?;
    let mut scores: Vec<_> = found.iter().map(|text| Some(text.neural as f32)).collect();
    if let Some(prior) = &runtime.prior {
        let job = Job {
            context: lattice.context.clone(),
            reading: lattice.reading.clone(),
            prefix: String::new(),
            suffix: String::new(),
            candidates: found.iter().map(|text| text.text.clone()).collect(),
        };
        if job.context.is_empty() {
            prior.weigh(&mut scores);
        } else {
            prior.combine(&job, &mut scores);
        }
    }
    let mut paths = Vec::with_capacity(found.len());
    for (text, score) in found.into_iter().zip(scores) {
        let score = score
            .filter(|value| value.is_finite())
            .ok_or(Fault::Internal)?;
        paths.push(Path {
            score,
            text: text.text,
            steps: text.steps,
        });
    }
    Ok((paths, tokens + conditioning.len() as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine and `main` look for the extensions that `cpu::features`
    /// lists. The runtime tells what it was compiled for.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn the_processor_is_asked_for_all_that_the_runtime_is_compiled_for() {
        use llama_cpp_sys_2 as sys;
        let asked: Vec<_> = cpu::features().iter().map(|(name, _)| *name).collect();
        // SAFETY: each only returns a constant of the build.
        let (listed, others) = unsafe {
            (
                [
                    ("avx", sys::ggml_cpu_has_avx()),
                    ("avx2", sys::ggml_cpu_has_avx2()),
                    ("fma", sys::ggml_cpu_has_fma()),
                    ("f16c", sys::ggml_cpu_has_f16c()),
                    ("bmi2", sys::ggml_cpu_has_bmi2()),
                ],
                [
                    sys::ggml_cpu_has_avx_vnni(),
                    sys::ggml_cpu_has_avx512(),
                    sys::ggml_cpu_has_avx512_vbmi(),
                    sys::ggml_cpu_has_avx512_vnni(),
                    sys::ggml_cpu_has_avx512_bf16(),
                    sys::ggml_cpu_has_amx_int8(),
                ],
            )
        };
        for (name, compiled) in listed {
            assert!(compiled == 1 && asked.contains(&name), "{name}");
        }
        assert_eq!(others, [0; 6]);
    }

    /// Candidates decoded in one batch and candidates decoded one after the
    /// other get the same scores. They are compared below the request loop,
    /// which allows a request `limits::BUDGET_MS` whatever it asks for: the
    /// second way decodes more tokens than one batch holds, and a slow
    /// machine needs longer than that for them.
    #[test]
    #[ignore = "needs KANADE_LLM_MODEL"]
    fn batched_and_sequential_scores_agree_however_long_they_take() {
        let path = std::env::var("KANADE_LLM_MODEL").expect("KANADE_LLM_MODEL");
        // As `main` does before anything else of the runtime.
        assert_eq!(llama::accelerators(), 0);
        // One thread, like the comparison in `tests/real_model.rs`.
        let (mut runtime, profile, _) = load(&path, 1, profile::CATALOG[0].id).unwrap();
        // No machine takes this long. The deadline plays no part.
        let patient = Duration::from_secs(600);
        let sample = Job {
            context: "明日は市民ホールで有名な作家の".into(),
            reading: kanade_llm::katakana("こうえんをきく"),
            prefix: String::new(),
            suffix: "を聞く".into(),
            candidates: [
                "公園",
                "講演",
                "公演",
                "後援",
                "口演",
                "好演",
                "こうえん",
                "高円",
                "コウエン",
            ]
            .map(String::from)
            .to_vec(),
        };
        assert_eq!(sample.candidates.len(), limits::CANDIDATES);
        // What a request decodes besides its spellings.
        let shared = conditioning(&runtime, profile, &sample.context, &sample.reading)
            .unwrap()
            .unwrap()
            .len();
        let mut score = |job: &Job| {
            let (scores, decoded) = score(&mut runtime, profile, job, patient).unwrap();
            let scores: Vec<f32> = scores.into_iter().map(Option::unwrap).collect();
            assert!(scores.iter().all(|score| score.is_finite()));
            (scores, decoded as usize - shared)
        };
        let batch = limits::CONTEXT_TOKENS as usize;
        let (batched, decoded) = score(&sample);
        assert!(decoded <= batch, "{decoded} tokens");

        // Six long spellings beside three of the sample are more than a
        // batch holds, so these requests take the other way.
        let padding: Vec<_> = (0..6)
            .map(|i| format!("{}{i}", profile.oversize.repeat(26)))
            .collect();
        let mut sequential = Vec::new();
        for chunk in sample.candidates.chunks(limits::CANDIDATES - padding.len()) {
            let (scores, decoded) = score(&Job {
                candidates: chunk.iter().chain(&padding).cloned().collect(),
                ..sample.clone()
            });
            assert!(decoded > batch, "{decoded} tokens");
            sequential.extend_from_slice(&scores[..chunk.len()]);
        }
        assert_eq!(batched.len(), sequential.len());
        for (a, b) in batched.iter().zip(&sequential) {
            assert!((a - b).abs() <= 0.02, "{a} {b}");
        }
        let order = |scores: &[f32]| {
            let mut indices: Vec<_> = (0..scores.len()).collect();
            indices.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
            indices
        };
        assert_eq!(order(&batched), order(&sequential));
    }
}

mod llama {
    use super::*;
    use llama_cpp_sys_2 as sys;
    use std::{
        ffi::{CString, c_char, c_void},
        ops::Range,
        ptr,
        sync::atomic::{AtomicU64, Ordering},
    };

    unsafe extern "C" fn silent(_: sys::ggml_log_level, _: *const c_char, _: *mut c_void) {}

    struct Clock {
        base: Instant,
        /// Microseconds after `base`; `u64::MAX` means no deadline.
        limit: AtomicU64,
    }
    unsafe extern "C" fn expired(data: *mut c_void) -> bool {
        // SAFETY: `data` is the boxed `Clock` owned by the runtime, which
        // outlives its context.
        let clock = unsafe { &*(data as *const Clock) };
        clock.base.elapsed().as_micros() as u64 >= clock.limit.load(Ordering::Relaxed)
    }

    /// Silences the runtime and counts compute devices other than the CPU.
    /// The pinned build has none; the parent refuses a worker that reports any.
    pub fn accelerators() -> u8 {
        // SAFETY: plain C calls; device handles are owned by the registry.
        unsafe {
            sys::llama_log_set(Some(silent), ptr::null_mut());
            sys::llama_backend_init();
            (0..sys::ggml_backend_dev_count())
                .filter(|index| {
                    sys::ggml_backend_dev_type(sys::ggml_backend_dev_get(*index))
                        != sys::GGML_BACKEND_DEVICE_TYPE_CPU
                })
                .count()
                .min(255) as u8
        }
    }

    /// The tokens handed to the runtime at once, each with its position, its
    /// sequence and whether what follows it is wanted. The arrays are this
    /// program's own memory. The runtime's constructor for them takes each
    /// piece with `malloc` and checks none, so a piece it did not get would
    /// be written through; an allocation of this program that fails ends
    /// the worker with the exit code kept for that.
    struct Batch {
        tokens: Vec<sys::llama_token>,
        positions: Vec<sys::llama_pos>,
        /// How many sequences an entry belongs to: its own, and those of the
        /// entries that go on from it in the same batch.
        counts: Vec<i32>,
        sequences: Vec<[sys::llama_seq_id; SHARED]>,
        /// For each entry, where its sequence stands in `sequences`; filled
        /// in when the batch is handed over. One more entry, always null,
        /// ends the list as the runtime's own does.
        places: Vec<*mut sys::llama_seq_id>,
        wanted: Vec<i8>,
    }
    impl Batch {
        fn new(entries: usize) -> Self {
            Self {
                tokens: vec![0; entries],
                positions: vec![0; entries],
                counts: vec![1; entries],
                sequences: vec![[0; SHARED]; entries],
                places: vec![ptr::null_mut(); entries + 1],
                wanted: vec![0; entries],
            }
        }
        /// Puts one token at `index`.
        fn set(&mut self, index: usize, token: i32, position: usize, sequence: i32, wanted: bool) {
            self.tokens[index] = token;
            self.positions[index] = position as i32;
            self.sequences[index][0] = sequence;
            self.counts[index] = 1;
            self.wanted[index] = wanted as i8;
        }
        /// Makes the token at `index` part of another sequence, whose own
        /// token comes later in the batch.
        fn share(&mut self, index: usize, sequence: i32) {
            let count = &mut self.counts[index];
            self.sequences[index][*count as usize] = sequence;
            *count += 1;
        }
        /// Sequence zero holds the shared prompt. Each candidate starts at
        /// the same position, but its logits occupy consecutive batch rows.
        /// On overflow the caller can still use sequence zero unchanged.
        fn pack_candidates(
            &mut self,
            base: usize,
            cells: usize,
            continuations: &[Option<Vec<i32>>],
        ) -> Option<usize> {
            if continuations.len() > limits::CANDIDATES || continuations.len() >= SEQUENCES as usize
            {
                return None;
            }
            let mut entries = 0;
            for (index, tokens) in continuations.iter().enumerate() {
                let Some(tokens) = tokens else { continue };
                if !(1..limits::CONTINUATION_TOKENS).contains(&tokens.len())
                    || base + tokens.len() > limits::CONTEXT_TOKENS as usize
                    || entries + tokens.len() > self.tokens.len()
                    || base + entries + tokens.len() > cells
                {
                    return None;
                }
                for (position, &token) in tokens.iter().enumerate() {
                    self.set(entries, token, base + position, index as i32 + 1, true);
                    entries += 1;
                }
            }
            Some(entries)
        }
        /// The tokens at `rows` as the runtime reads them. What is returned
        /// points into this batch and is for the call that follows.
        fn rows(&mut self, rows: Range<usize>) -> sys::llama_batch {
            assert!(rows.start <= rows.end && rows.end <= self.tokens.len());
            for (place, sequences) in self.places.iter_mut().zip(&mut self.sequences[..rows.end]) {
                *place = sequences.as_mut_ptr();
            }
            self.places[rows.end] = ptr::null_mut();
            sys::llama_batch {
                n_tokens: rows.len() as i32,
                token: self.tokens[rows.start..].as_mut_ptr(),
                embd: ptr::null_mut(),
                pos: self.positions[rows.start..].as_mut_ptr(),
                n_seq_id: self.counts[rows.start..].as_mut_ptr(),
                seq_id: self.places[rows.start..].as_mut_ptr(),
                logits: self.wanted[rows.start..].as_mut_ptr(),
            }
        }
        /// Forgets the tokens of the request that used the batch last.
        fn clear(&mut self) {
            self.tokens.fill(0);
        }
    }

    /// Rows with which one decode writes texts. The runtime chooses its
    /// kernels by the number of rows. On Apple silicon they add up products
    /// in half precision: fewer than eight rows are multiplied in another
    /// order than more, and from sixty-four rows attention is summed in
    /// single precision. A rounding that differs once spreads through the
    /// layers, and the same text got another score in a search than among
    /// whole candidates. Within these bounds a row is computed alike
    /// whatever stands beside it. The kernels for x64 add up in single
    /// precision, where the number of rows hardly matters.
    const ROWS: (usize, usize) = if cfg!(all(target_vendor = "apple", target_arch = "aarch64")) {
        (8, 63)
    } else {
        (1, limits::CONTEXT_TOKENS as usize)
    };
    /// Splits `entries` rows into even parts within the upper bound.
    fn parts(entries: usize) -> impl Iterator<Item = Range<usize>> {
        let count = entries.div_ceil(ROWS.1);
        (0..count).map(move |part| entries * part / count..entries * (part + 1) / count)
    }

    /// Sequences that one token of a batch can belong to. Only a decode that
    /// is filled up to the lower bound of `ROWS` has tokens of several.
    const SHARED: usize = 8;
    const _: () = assert!(ROWS.0 <= SHARED && 2 * ROWS.0 <= ROWS.1);

    /// Sequences of one context. A search holds one for every text it is
    /// still writing; they share the cells of what they have in common.
    const SEQUENCES: u32 = 128;
    /// Holds the rows that only fill up a decode, and nothing between two.
    const FILLER: i32 = SEQUENCES as i32 - 1;
    /// Holds every token of a search, so that no cell becomes free before its
    /// end. The next token would take a free cell in front of the token that
    /// it follows, and attention sums a text in the order of its cells.
    const KEPT: i32 = SEQUENCES as i32 - 2;
    /// Cells of the context: the conditioning and every token that a search
    /// asks for, even if none of them were released. Where tokens decoded ahead
    /// would exceed them, the search stops keeping and decoding those.
    const CELLS: u32 = 1024;

    /// A token that a search has not asked for yet, decoded where a decode had
    /// rows to fill.
    struct Ready {
        /// The number of the token that it follows.
        after: u32,
        token: i32,
        sequence: i32,
        logits: Vec<f32>,
    }

    pub struct Runtime {
        pub(super) prior: Option<char_prior::Prior>,
        model: *mut sys::llama_model,
        context: *mut sys::llama_context,
        vocab: *const sys::llama_vocab,
        batch: Batch,
        clock: Box<Clock>,
        vocab_size: usize,
        end: i32,
        /// Sequences that hold nothing.
        free: Vec<i32>,
        /// For each sequence of a search, the number of its last token.
        tips: Vec<Option<u32>>,
        ready: Vec<Ready>,
        /// Cells that the search has filled, as long as it keeps them all.
        kept: Option<usize>,
        /// Tokens that the search has decoded.
        numbered: u32,
        /// Tokens of the conditioning of the search in progress.
        base: usize,
        /// The token of the middle dot and the lead that writes one.
        dot: Option<(i32, f32)>,
        beam: usize,
        backoff: threads::Backoff,
    }
    impl Drop for Runtime {
        fn drop(&mut self) {
            // SAFETY: each pointer was returned by the matching constructor and
            // is released exactly once.
            unsafe {
                sys::llama_free(self.context);
                sys::llama_model_free(self.model);
            }
        }
    }
    impl Runtime {
        /// Loads the file with the tokenizer overrides and the end token of
        /// `profile`.
        pub fn load(
            path: &str,
            threads: u8,
            profile: &Profile,
            preview: &profile::Preview,
        ) -> Result<Self, Fault> {
            let started = Instant::now();
            let path = CString::new(path).map_err(|_| Fault::ModelUnreadable)?;
            // SAFETY: plain C calls with valid, NUL-terminated arguments. The
            // override array ends with an empty key as the API requires.
            unsafe {
                // Only the CPU device, as a null-terminated list: nothing else
                // may be initialized even if another backend were present.
                let cpu = sys::ggml_backend_dev_by_type(sys::GGML_BACKEND_DEVICE_TYPE_CPU);
                if cpu.is_null() {
                    return Err(Fault::Internal);
                }
                let mut devices = [cpu, ptr::null_mut()];
                // One more entry than a profile may have: the terminator.
                let mut overrides: [sys::llama_model_kv_override; profile::MAX_OVERRIDES + 1] =
                    std::mem::zeroed();
                let wanted = profile.tokenizer.overrides;
                if wanted.len() > profile::MAX_OVERRIDES {
                    return Err(Fault::Internal);
                }
                for (slot, (key, value)) in overrides.iter_mut().zip(wanted) {
                    if !copy(&mut slot.key, key) || !copy(&mut slot.__bindgen_anon_1.val_str, value)
                    {
                        return Err(Fault::Internal);
                    }
                    slot.tag = sys::LLAMA_KV_OVERRIDE_TYPE_STR;
                }
                let mut params = sys::llama_model_default_params();
                params.n_gpu_layers = 0;
                params.devices = devices.as_mut_ptr();
                if !wanted.is_empty() {
                    params.kv_overrides = overrides.as_ptr();
                }
                let model = sys::llama_model_load_from_file(path.as_ptr(), params);
                if model.is_null() {
                    return Err(Fault::ModelRejected);
                }
                let clock = Box::new(Clock {
                    base: Instant::now(),
                    limit: AtomicU64::new(u64::MAX),
                });
                let mut params = sys::llama_context_default_params();
                params.n_ctx = CELLS;
                params.n_batch = limits::CONTEXT_TOKENS;
                params.n_ubatch = limits::CONTEXT_TOKENS;
                params.n_seq_max = SEQUENCES;
                // One buffer for all sequences: a copy shares the cells.
                params.kv_unified = true;
                params.n_threads = threads as i32;
                params.n_threads_batch = threads as i32;
                params.no_perf = true;
                params.embeddings = false;
                params.offload_kqv = false;
                params.op_offload = false;
                params.abort_callback = Some(expired);
                params.abort_callback_data = &*clock as *const Clock as *mut c_void;
                let context = sys::llama_init_from_model(model, params);
                if context.is_null() {
                    sys::llama_model_free(model);
                    return Err(Fault::ModelRejected);
                }
                let vocab = sys::llama_model_get_vocab(model);
                let batch = Batch::new(limits::CONTEXT_TOKENS as usize);
                let mut runtime = Self {
                    prior: None,
                    model,
                    context,
                    vocab,
                    batch,
                    clock,
                    vocab_size: sys::llama_vocab_n_tokens(vocab).max(0) as usize,
                    end: profile.end as i32,
                    free: Vec::new(),
                    tips: vec![None; SEQUENCES as usize],
                    ready: Vec::new(),
                    kept: None,
                    numbered: 0,
                    base: 0,
                    dot: None,
                    beam: usize::from(preview.beam),
                    backoff: threads::Backoff::new(threads),
                };
                if runtime.vocab_size == 0
                    || runtime.end as usize >= runtime.vocab_size
                    || profile
                        .start
                        .is_some_and(|start| start as usize >= runtime.vocab_size)
                    || sys::llama_n_ctx(context) < limits::CONTEXT_TOKENS
                {
                    return Err(Fault::ModelRejected);
                }
                // Decoding the character prior is expensive even on an idle CPU.
                // Measure model and context setup only, but start any backoff
                // when the worker is ready to score.
                let setup = started.elapsed();
                let key = c"tsumugi.char_prior.v1".as_ptr();
                // SAFETY: the model is live and the first call only queries the length.
                let size = sys::llama_model_meta_val_str(model, key, ptr::null_mut(), 0);
                if size >= 0 {
                    if size as usize > char_prior::MAX_BYTES {
                        return Err(Fault::ModelRejected);
                    }
                    let mut encoded = vec![0u8; size as usize + 1];
                    let written = sys::llama_model_meta_val_str(
                        model,
                        key,
                        encoded.as_mut_ptr().cast(),
                        encoded.len(),
                    );
                    if written != size {
                        return Err(Fault::ModelRejected);
                    }
                    runtime.prior = Some(char_prior::Prior::decode(
                        &encoded[..size as usize],
                        preview,
                    )?);
                }
                // A negative lead never writes a dot.
                if preview.dot >= 0.0
                    && let Some(&[dot]) = runtime.tokenize("・")?.as_deref()
                {
                    runtime.dot = Some((dot, preview.dot));
                }
                if let Some(n) = runtime.backoff.loaded(setup, Instant::now()) {
                    runtime.set_threads(n);
                }
                Ok(runtime)
            }
        }
        pub fn vocab_size(&self) -> usize {
            self.vocab_size
        }
        pub fn end(&self) -> i32 {
            self.end
        }
        pub fn dot(&self) -> Option<(i32, f32)> {
            self.dot
        }
        /// Texts that a search continues, where the weights are registered for one.
        pub fn beam(&self) -> Option<usize> {
            (self.beam > 0).then_some(self.beam)
        }
        pub fn vocab_digest(&self) -> [u8; 32] {
            let mut digest = Sha256::new();
            digest.update((self.vocab_size as u32).to_le_bytes());
            for token in 0..self.vocab_size as i32 {
                // SAFETY: the token is in range and the vocabulary owns the text.
                let text = unsafe {
                    let text = sys::llama_vocab_get_text(self.vocab, token);
                    if text.is_null() {
                        &[][..]
                    } else {
                        std::ffi::CStr::from_ptr(text).to_bytes()
                    }
                };
                digest.update(text);
                digest.update([0]);
            }
            digest.finalize().into()
        }
        /// Tokenizes without special-token parsing. Returns `None` unless the
        /// tokens reproduce the text byte for byte.
        pub fn tokenize(&self, text: &str) -> Result<Option<Vec<i32>>, Fault> {
            if text.is_empty() {
                return Ok(Some(Vec::new()));
            }
            if text.len() > limits::TEXT_BYTES * 4 {
                return Err(Fault::TooLong);
            }
            let mut tokens = vec![0i32; text.len() + 8];
            let mut bytes = Vec::with_capacity(text.len());
            // SAFETY: the buffers are valid for the stated lengths.
            unsafe {
                let count = sys::llama_tokenize(
                    self.vocab,
                    text.as_ptr() as *const c_char,
                    text.len() as i32,
                    tokens.as_mut_ptr(),
                    tokens.len() as i32,
                    false,
                    false,
                );
                if count < 0 {
                    return Err(Fault::Tokenizer);
                }
                tokens.truncate(count as usize);
                for token in &tokens {
                    let mut piece = [0 as c_char; 64];
                    let len = sys::llama_token_to_piece(
                        self.vocab,
                        *token,
                        piece.as_mut_ptr(),
                        piece.len() as i32,
                        0,
                        false,
                    );
                    if len < 0 {
                        return Err(Fault::Tokenizer);
                    }
                    bytes.extend(piece[..len as usize].iter().map(|b| *b as u8));
                }
            }
            if tokens
                .iter()
                .any(|t| *t < 0 || *t as usize >= self.vocab_size)
            {
                return Err(Fault::Tokenizer);
            }
            Ok((bytes == text.as_bytes()).then_some(tokens))
        }
        /// Sum of log probabilities of each continuation and the end token.
        pub fn score(
            &mut self,
            conditioning: &[i32],
            continuations: &[Option<Vec<i32>>],
            deadline: Instant,
        ) -> Result<(Vec<Option<f32>>, u32), Fault> {
            let limit = deadline
                .saturating_duration_since(self.clock.base)
                .as_micros() as u64;
            self.clock.limit.store(limit, Ordering::Relaxed);
            let result = self.score_before_deadline(conditioning, continuations);
            self.close();
            match result {
                Err(Fault::Decode) if Instant::now() >= deadline => Err(Fault::Deadline),
                other => other,
            }
        }
        /// Begins a search: decodes the conditioning into sequence zero and
        /// returns the log-probabilities of what follows it.
        pub fn open(
            &mut self,
            conditioning: &[i32],
            deadline: Instant,
        ) -> Result<lattice::Next, Fault> {
            let limit = deadline
                .saturating_duration_since(self.clock.base)
                .as_micros() as u64;
            self.clock.limit.store(limit, Ordering::Relaxed);
            // SAFETY: the memory handle belongs to the live context.
            unsafe { sys::llama_memory_clear(sys::llama_get_memory(self.context), true) };
            self.free = (1..KEPT).rev().collect();
            self.tips.fill(None);
            self.tips[0] = Some(0);
            self.kept = (ROWS.0 > 1).then_some(conditioning.len());
            self.numbered = 0;
            self.base = conditioning.len();
            Ok(self.condition(conditioning)?.into())
        }
        /// Ends a request. No later request reuses this context: the KV data
        /// and the input batch are cleared after success, refusal and aborted
        /// decoding alike.
        pub fn close(&mut self) {
            self.clock.limit.store(u64::MAX, Ordering::Relaxed);
            self.free.clear();
            self.ready.clear();
            self.base = 0;
            // SAFETY: the live context owns its memory.
            unsafe { sys::llama_memory_clear(sys::llama_get_memory(self.context), true) };
            self.batch.clear();
        }
        fn score_before_deadline(
            &mut self,
            conditioning: &[i32],
            continuations: &[Option<Vec<i32>>],
        ) -> Result<(Vec<Option<f32>>, u32), Fault> {
            let base = conditioning.len();
            let mut evaluated = base as u32;
            // SAFETY: the memory handle belongs to the live context.
            unsafe { sys::llama_memory_clear(sys::llama_get_memory(self.context), true) };
            let first = self.condition(conditioning)?;
            let mut scores = vec![None; continuations.len()];
            // SAFETY: the live context owns the unified KV buffer.
            let cells = unsafe { sys::llama_n_ctx(self.context) } as usize;
            if let Some(entries) = self.batch.pack_candidates(base, cells, continuations) {
                if entries > 0 {
                    self.score_batch(continuations, entries, &first, &mut scores)?;
                }
                return Ok((scores, evaluated + entries as u32));
            }

            let mut groups = std::collections::BTreeMap::<i32, Vec<(usize, &[i32])>>::new();
            for (i, tokens) in continuations.iter().enumerate() {
                if let Some(t) = tokens
                    && (1..limits::CONTINUATION_TOKENS).contains(&t.len())
                {
                    groups.entry(t[0]).or_default().push((i, t));
                }
            }
            for group in groups.values() {
                let reference = group[0].1;
                let common = if group.len() > 1 && continuations.len() > limits::CANDIDATES {
                    group[1..].iter().fold(reference.len(), |n, (_, t)| {
                        reference[..n]
                            .iter()
                            .zip(*t)
                            .take_while(|(a, b)| a == b)
                            .count()
                    })
                } else {
                    0
                };
                let mut prefix_sum = 0.0;
                let mut branch = &first;
                let mut distribution = Vec::new();
                let shared = if common >= 2 { common } else { 0 };
                if shared > 0 {
                    let prefix = &reference[..shared];
                    prefix_sum = f64::from(first[prefix[0] as usize]);
                    self.write(prefix, base, |runtime, row, output| {
                        match prefix.get(row + 1) {
                            Some(token) => {
                                prefix_sum += f64::from(runtime.log_probability(output, *token)?);
                            }
                            None => distribution = runtime.log_probabilities(output)?,
                        }
                        Ok(())
                    })?;
                    evaluated += shared as u32;
                    branch = &distribution;
                }
                let end = self.end;
                for &(i, tokens) in group {
                    let tail = &tokens[shared..];
                    let head = tail.first().copied().unwrap_or(end);
                    let mut total = prefix_sum + f64::from(branch[head as usize]);
                    self.write(tail, base + shared, |runtime, row, output| {
                        let token = tail.get(row + 1).copied().unwrap_or(end);
                        total += f64::from(runtime.log_probability(output, token)?);
                        Ok(())
                    })?;
                    evaluated += tail.len() as u32;
                    scores[i] = Some(checked_score(total)?);
                }
            }
            Ok((scores, evaluated))
        }
        fn score_batch(
            &mut self,
            continuations: &[Option<Vec<i32>>],
            entries: usize,
            first: &[f32],
            scores: &mut [Option<f32>],
        ) -> Result<(), Fault> {
            for (index, tokens) in continuations.iter().enumerate() {
                if tokens.is_some() {
                    // SAFETY: pack_candidates checked the sequence bound.
                    // Unified KV shares the prompt cells until close().
                    unsafe {
                        sys::llama_memory_seq_cp(
                            sys::llama_get_memory(self.context),
                            0,
                            index as i32 + 1,
                            -1,
                            -1,
                        );
                    }
                }
            }
            // What follows each row: the next token of its text, or the end.
            let end = self.end;
            let mut totals = vec![0.0; continuations.len()];
            let mut following = Vec::with_capacity(entries);
            for (index, tokens) in continuations.iter().enumerate() {
                if let Some((&head, rest)) = tokens.as_deref().and_then(<[i32]>::split_first) {
                    totals[index] = f64::from(first[head as usize]);
                    following.extend(rest.iter().chain([&end]).map(|token| (index, *token)));
                }
            }
            self.decode_rows(entries, |runtime, row, output| {
                let (index, token) = following[row];
                totals[index] += f64::from(runtime.log_probability(output, token)?);
                Ok(())
            })?;
            for ((score, tokens), total) in scores.iter_mut().zip(continuations).zip(totals) {
                if tokens.is_some() {
                    *score = Some(checked_score(total)?);
                }
            }
            Ok(())
        }
        fn trim(&mut self, position: usize) -> Result<(), Fault> {
            // SAFETY: the context owns its KV memory. Sequence zero is the sole active sequence.
            if unsafe {
                sys::llama_memory_seq_rm(
                    sys::llama_get_memory(self.context),
                    0,
                    position as i32,
                    -1,
                )
            } {
                Ok(())
            } else {
                Err(Fault::Decode)
            }
        }
        /// Decodes the conditioning into sequence zero and returns the
        /// log-probabilities of what follows it. A search and whole candidates
        /// begin with the same call, so its rows need no bounds.
        fn condition(&mut self, tokens: &[i32]) -> Result<Vec<f32>, Fault> {
            if tokens.is_empty() || tokens.len() > limits::PROMPT_TOKENS {
                return Err(Fault::TooLong);
            }
            for (index, token) in tokens.iter().enumerate() {
                let last = index + 1 == tokens.len();
                self.batch.set(index, *token, index, 0, last);
            }
            if let Some(threads) = self.backoff.begin(Instant::now()) {
                self.set_threads(threads);
            }
            self.decode(0..tokens.len())?;
            self.log_probabilities(-1)
        }
        /// Writes `tokens` into sequence zero in place of what it holds from
        /// `position`. `read` is called as by `decode_rows`.
        fn write(
            &mut self,
            tokens: &[i32],
            position: usize,
            read: impl FnMut(&mut Self, usize, i32) -> Result<(), Fault>,
        ) -> Result<(), Fault> {
            if tokens.is_empty() {
                return Ok(());
            }
            if position + tokens.len() > limits::CONTEXT_TOKENS as usize {
                return Err(Fault::TooLong);
            }
            self.trim(position)?;
            for (index, token) in tokens.iter().enumerate() {
                self.batch.set(index, *token, position + index, 0, true);
            }
            self.decode_rows(tokens.len(), read)
        }
        /// Decodes the first `entries` rows of the batch, each of which wants
        /// its output, within the bounds of `ROWS`. Before the next decode
        /// replaces the outputs, `read` gets every row with the index of its
        /// output.
        fn decode_rows(
            &mut self,
            entries: usize,
            mut read: impl FnMut(&mut Self, usize, i32) -> Result<(), Fault>,
        ) -> Result<(), Fault> {
            for part in parts(entries) {
                // Only a batch that is not split can be short of rows. What
                // fills it up stands last, so that no cell between two rows of
                // a text becomes free.
                let filler = ROWS.0.saturating_sub(part.len());
                for index in 0..filler {
                    self.batch
                        .set(part.end + index, self.end, index, FILLER, true);
                }
                self.decode(part.start..part.end + filler)?;
                if filler > 0 {
                    // SAFETY: the sequence is below SEQUENCES. Removing a
                    // whole sequence never fails.
                    unsafe {
                        sys::llama_memory_seq_rm(
                            sys::llama_get_memory(self.context),
                            FILLER,
                            -1,
                            -1,
                        );
                    }
                }
                for (output, row) in part.enumerate() {
                    read(self, row, output as i32)?;
                }
            }
            Ok(())
        }
        fn set_threads(&mut self, threads: u8) {
            // SAFETY: the context is live and exclusively owned. Change both
            // pool sizes only between synchronous CPU decode calls.
            let count = i32::from(threads);
            unsafe { sys::llama_set_n_threads(self.context, count, count) };
        }
        fn decode(&mut self, rows: Range<usize>) -> Result<(), Fault> {
            let entries = rows.len();
            let batch = self.batch.rows(rows);
            let start = Instant::now();
            // SAFETY: all callers initialized `rows` in the owned arrays and
            // checked that they fit.
            let result = unsafe { sys::llama_decode(self.context, batch) };
            if let Some(threads) = self.backoff.observe(start, Instant::now(), entries) {
                self.set_threads(threads);
            }
            if result != 0 {
                return Err(Fault::Decode);
            }
            Ok(())
        }
        fn logits(&mut self, index: i32) -> Result<&[f32], Fault> {
            // SAFETY: the runtime returns a pointer to `vocab_size` values for a
            // batch position that requested logits, or null.
            unsafe {
                let logits = sys::llama_get_logits_ith(self.context, index);
                if logits.is_null() {
                    return Err(Fault::Decode);
                }
                Ok(std::slice::from_raw_parts(logits, self.vocab_size))
            }
        }
        fn log_probabilities(&mut self, index: i32) -> Result<Vec<f32>, Fault> {
            self.logits(index).map(normalize)
        }
        fn log_probability(&mut self, index: i32, token: i32) -> Result<f32, Fault> {
            let logits = self.logits(index)?;
            Ok((logits[token as usize] as f64 - log_sum_exp(logits)) as f32)
        }
    }
    impl Runtime {
        /// Makes `to` hold what `from` does, or only its token at `position`.
        fn join(&mut self, from: i32, to: i32, position: Option<usize>) {
            let (first, last) = position.map_or((-1, -1), |p| (p as i32, p as i32 + 1));
            // SAFETY: both sequences are below SEQUENCES.
            unsafe {
                let memory = sys::llama_get_memory(self.context);
                sys::llama_memory_seq_cp(memory, from, to, first, last);
            }
        }
        fn forget(&mut self, sequence: i32) {
            // SAFETY: the sequence is below SEQUENCES. Removing a whole
            // sequence never fails.
            unsafe {
                sys::llama_memory_seq_rm(sys::llama_get_memory(self.context), sequence, -1, -1);
            }
        }
        /// A sequence that holds nothing. What no step has asked for yet
        /// gives way.
        fn vacant(&mut self) -> Result<i32, Fault> {
            while self.free.is_empty()
                && let Some(ready) = self.ready.pop()
            {
                lattice::Decoder::release(self, ready.sequence);
            }
            self.free.pop().ok_or(Fault::TooLong)
        }
        /// Stops keeping every cell when `rows` more would not fit. From then
        /// on tokens take the cells of the texts that were given up.
        fn keep(&mut self, rows: usize) {
            if self.kept.is_some_and(|cells| cells + rows > CELLS as usize) {
                self.kept = None;
                while let Some(ready) = self.ready.pop() {
                    lattice::Decoder::release(self, ready.sequence);
                }
                self.forget(KEPT);
            }
        }
        fn found(&self, parent: i32, token: i32) -> Option<usize> {
            let tip = self.tips[parent as usize];
            self.ready
                .iter()
                .position(|ready| Some(ready.after) == tip && ready.token == token)
        }
    }
    /// What a step or a guess wrote.
    #[derive(Clone, Copy)]
    struct Written {
        sequence: i32,
        position: usize,
        /// Its entry in the batch, unless it was decoded before.
        entry: Option<usize>,
    }
    impl lattice::Decoder for Runtime {
        fn room(&self) -> usize {
            // Guesses take cells that only the end of the search frees.
            if self.kept.is_some() { ROWS.0 } else { 0 }
        }
        fn extend(
            &mut self,
            steps: &[lattice::Step],
            guesses: &[lattice::Guess],
        ) -> Result<Vec<(i32, lattice::Next)>, Fault> {
            if steps.len() > limits::CONTEXT_TOKENS as usize {
                return Err(Fault::TooLong);
            }
            self.keep(steps.len().max(ROWS.0));
            let fits = |base: usize, position: usize| {
                position < limits::CONTEXT_TOKENS as usize
                    && position - base + 1 < limits::CONTINUATION_TOKENS
            };
            let mut written: Vec<Option<Written>> = Vec::with_capacity(steps.len() + guesses.len());
            let mut answers: Vec<Option<lattice::Next>> = Vec::with_capacity(steps.len());
            // For each entry of the batch, the sequence that it goes on from,
            // the step that it answers, and what it wrote.
            let mut entries: Vec<(i32, Option<usize>, Written)> = Vec::new();
            for (index, step) in steps.iter().enumerate() {
                let position = self.base + step.at;
                if !fits(self.base, position) {
                    return Err(Fault::TooLong);
                }
                if let Some(ready) = self.found(step.parent, step.token) {
                    let ready = self.ready.swap_remove(ready);
                    answers.push(Some(normalize(&ready.logits).into()));
                    written.push(Some(Written {
                        sequence: ready.sequence,
                        position,
                        entry: None,
                    }));
                    continue;
                }
                let sequence = self.vacant()?;
                self.join(step.parent, sequence, None);
                let own = Written {
                    sequence,
                    position,
                    entry: Some(entries.len()),
                };
                self.batch
                    .set(entries.len(), step.token, position, sequence, true);
                entries.push((step.parent, Some(index), own));
                answers.push(None);
                written.push(Some(own));
            }
            let room = if entries.is_empty() { 0 } else { self.room() };
            for guess in guesses {
                if entries.len() >= room || self.free.is_empty() {
                    break;
                }
                let Some(parent) = written[guess.after] else {
                    written.push(None);
                    continue;
                };
                let position = parent.position + 1;
                if let Some(ready) = self.found(parent.sequence, guess.token) {
                    written.push(Some(Written {
                        sequence: self.ready[ready].sequence,
                        position,
                        entry: None,
                    }));
                    continue;
                }
                if !fits(self.base, position) {
                    written.push(None);
                    continue;
                }
                let sequence = self.vacant()?;
                self.join(parent.sequence, sequence, None);
                let own = Written {
                    sequence,
                    position,
                    entry: Some(entries.len()),
                };
                self.batch
                    .set(entries.len(), guess.token, position, sequence, true);
                // The tokens before it in this batch are part of its text.
                let mut before = parent.entry;
                while let Some(entry) = before {
                    self.batch.share(entry, sequence);
                    let from = entries[entry].0;
                    before = entries[..entry].iter().position(|e| e.2.sequence == from);
                }
                entries.push((parent.sequence, None, own));
                written.push(Some(own));
            }
            self.decode_rows(entries.len(), |runtime, row, output| {
                let (parent, step, own) = entries[row];
                runtime.numbered += 1;
                runtime.tips[own.sequence as usize] = Some(runtime.numbered);
                if let Some(cells) = &mut runtime.kept {
                    *cells += 1;
                    runtime.join(own.sequence, KEPT, Some(own.position));
                }
                if let Some(step) = step {
                    answers[step] = Some(runtime.log_probabilities(output)?.into());
                } else {
                    let ready = Ready {
                        after: runtime.tips[parent as usize].ok_or(Fault::Internal)?,
                        token: runtime.batch.tokens[row],
                        sequence: own.sequence,
                        logits: runtime.logits(output)?.to_vec(),
                    };
                    runtime.ready.push(ready);
                }
                Ok(())
            })?;
            written
                .into_iter()
                .zip(answers)
                .map(|(own, next)| Some((own?.sequence, next?)))
                .collect::<Option<_>>()
                .ok_or(Fault::Internal)
        }
        fn copy(&mut self, sequence: i32) -> Result<i32, Fault> {
            let copy = self.vacant()?;
            self.join(sequence, copy, None);
            self.tips[copy as usize] = self.tips[sequence as usize];
            Ok(copy)
        }
        fn release(&mut self, sequence: i32) {
            let mut gone = vec![sequence];
            while let Some(sequence) = gone.pop() {
                self.forget(sequence);
                self.free.push(sequence);
                // What was decoded ahead of a text goes with the last
                // sequence that holds the text.
                let tip = self.tips[sequence as usize].take();
                if !self.tips.contains(&tip) {
                    while let Some(index) = self.ready.iter().position(|r| Some(r.after) == tip) {
                        gone.push(self.ready.swap_remove(index).sequence);
                    }
                }
            }
        }
    }
    fn checked_score(total: f64) -> Result<f32, Fault> {
        let score = total as f32;
        if !score.is_finite() || score > 0.0 {
            return Err(Fault::Internal);
        }
        Ok(score)
    }
    fn normalize(logits: &[f32]) -> Vec<f32> {
        let norm = log_sum_exp(logits);
        logits.iter().map(|l| (*l as f64 - norm) as f32).collect()
    }
    fn log_sum_exp(logits: &[f32]) -> f64 {
        let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max) as f64;
        max + logits
            .iter()
            .map(|l| (*l as f64 - max).exp())
            .sum::<f64>()
            .ln()
    }
    /// Copies a NUL-terminated string; refuses one that does not fit whole.
    fn copy<const N: usize>(target: &mut [c_char; N], value: &str) -> bool {
        if value.len() >= N || value.bytes().any(|byte| byte == 0) {
            return false;
        }
        for (slot, byte) in target.iter_mut().zip(value.bytes()) {
            *slot = byte as c_char;
        }
        true
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn candidates_share_one_batch_with_independent_positions() {
            let mut batch = Batch::new(limits::CONTEXT_TOKENS as usize);
            let continuations = [Some(vec![5, 6]), None, Some(vec![5]), Some(vec![7, 8, 9])];
            assert_eq!(batch.pack_candidates(20, 26, &continuations), Some(6));
            assert_eq!(&batch.tokens[..6], &[5, 6, 5, 7, 8, 9]);
            assert_eq!(&batch.positions[..6], &[20, 21, 20, 20, 21, 22]);
            assert_eq!(
                batch.sequences[..6]
                    .iter()
                    .map(|s| s[0])
                    .collect::<Vec<_>>(),
                [1, 1, 3, 4, 4, 4]
            );
            assert_eq!(&batch.counts[..6], &[1; 6]);
            assert_eq!(&batch.wanted[..6], &[1; 6]);
            assert_eq!(batch.pack_candidates(20, 25, &continuations), None);
            assert_eq!(batch.pack_candidates(20, 25, &[None, None]), Some(0));
        }

        #[test]
        fn a_token_belongs_to_the_texts_that_go_on_from_it_until_it_is_replaced() {
            let mut batch = Batch::new(4);
            batch.set(0, 5, 20, 1, true);
            batch.set(1, 6, 21, 2, true);
            batch.set(2, 7, 22, 3, true);
            batch.share(0, 2);
            batch.share(1, 3);
            batch.share(0, 3);
            assert_eq!(&batch.counts[..3], &[3, 2, 1]);
            assert_eq!(&batch.sequences[0][..3], &[1, 2, 3]);
            assert_eq!(&batch.sequences[1][..2], &[2, 3]);
            batch.set(0, 8, 20, 4, true);
            assert_eq!((batch.counts[0], batch.sequences[0][0]), (1, 4));
        }

        #[test]
        fn parts_cover_every_row_and_only_a_whole_batch_is_short_of_rows() {
            for entries in 0..=limits::CONTEXT_TOKENS as usize {
                let parts: Vec<_> = parts(entries).collect();
                let least = if parts.len() > 1 { ROWS.0 } else { 1 };
                assert!(
                    parts
                        .iter()
                        .all(|part| (least..=ROWS.1).contains(&part.len()))
                );
                assert!(parts.into_iter().flatten().eq(0..entries));
            }
        }

        #[test]
        fn batch_limits_never_truncate_a_candidate() {
            let mut batch = Batch::new(limits::CONTEXT_TOKENS as usize);
            let mut candidates = vec![Some(vec![1; 35]); limits::CANDIDATES];
            candidates[0] = Some(vec![1; 40]);
            assert_eq!(batch.pack_candidates(192, 512, &candidates), Some(320));
            candidates[0] = Some(vec![1; 41]);
            assert_eq!(batch.pack_candidates(192, 1024, &candidates), None);
            let too_many = vec![Some(vec![1]); limits::CANDIDATES + 1];
            assert_eq!(batch.pack_candidates(1, 1024, &too_many), None);
        }

        #[test]
        fn invalid_score_refuses_the_request() {
            for score in [f64::NAN, f64::NEG_INFINITY, f64::INFINITY, -f64::MAX, 0.5] {
                assert_eq!(checked_score(score), Err(Fault::Internal));
            }
            assert_eq!(checked_score(-3.0), Ok(-3.0));
        }
    }
}
