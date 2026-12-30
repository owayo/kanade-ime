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
    Job, Lattice, Path, SPAN_STEP,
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

mod llama {
    use super::*;
    use llama_cpp_sys_2 as sys;
    use std::{
        ffi::{CString, c_char, c_void},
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
        /// How many sequences an entry belongs to: always one.
        counts: Vec<i32>,
        sequences: Vec<sys::llama_seq_id>,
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
                sequences: vec![0; entries],
                places: vec![ptr::null_mut(); entries + 1],
                wanted: vec![0; entries],
            }
        }
        /// Puts one token at `index`.
        fn set(&mut self, index: usize, token: i32, position: usize, sequence: i32, wanted: bool) {
            self.tokens[index] = token;
            self.positions[index] = position as i32;
            self.sequences[index] = sequence;
            self.wanted[index] = wanted as i8;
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
        /// The first `entries` tokens as the runtime reads them. What is
        /// returned points into this batch and is for the call that follows.
        fn first(&mut self, entries: usize) -> sys::llama_batch {
            assert!(entries <= self.tokens.len());
            let sequences = self.sequences.as_mut_ptr();
            for (index, place) in self.places[..entries].iter_mut().enumerate() {
                // SAFETY: `index` is inside the allocation of `sequences`.
                *place = unsafe { sequences.add(index) };
            }
            sys::llama_batch {
                n_tokens: entries as i32,
                token: self.tokens.as_mut_ptr(),
                embd: ptr::null_mut(),
                pos: self.positions.as_mut_ptr(),
                n_seq_id: self.counts.as_mut_ptr(),
                seq_id: self.places.as_mut_ptr(),
                logits: self.wanted.as_mut_ptr(),
            }
        }
        /// Forgets the tokens of the request that used the batch last.
        fn clear(&mut self) {
            self.tokens.fill(0);
        }
    }

    /// Sequences of one context. A search holds one for every text it is
    /// still writing; they share the cells of what they have in common.
    const SEQUENCES: u32 = 128;
    /// Cells of the context: the conditioning and every token that a search
    /// decodes, even if none of them were released.
    const CELLS: u32 = 1024;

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
            if conditioning.is_empty() || conditioning.len() > limits::PROMPT_TOKENS {
                return Err(Fault::TooLong);
            }
            let limit = deadline
                .saturating_duration_since(self.clock.base)
                .as_micros() as u64;
            self.clock.limit.store(limit, Ordering::Relaxed);
            // SAFETY: the memory handle belongs to the live context.
            unsafe { sys::llama_memory_clear(sys::llama_get_memory(self.context), true) };
            self.free = (1..SEQUENCES as i32).rev().collect();
            self.base = conditioning.len();
            self.decode(conditioning, 0, false)?;
            Ok(self.log_probabilities(-1)?.into())
        }
        /// Ends a request. No later request reuses this context: the KV data
        /// and the input batch are cleared after success, refusal and aborted
        /// decoding alike.
        pub fn close(&mut self) {
            self.clock.limit.store(u64::MAX, Ordering::Relaxed);
            self.free.clear();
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
            if conditioning.is_empty() || conditioning.len() > limits::PROMPT_TOKENS {
                return Err(Fault::TooLong);
            }
            let base = conditioning.len();
            let mut evaluated = base as u32;
            // SAFETY: the memory handle belongs to the live context.
            unsafe { sys::llama_memory_clear(sys::llama_get_memory(self.context), true) };
            self.decode(conditioning, 0, false)?;
            let first = self.log_probabilities(-1)?;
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
                let distribution;
                if common >= 2 {
                    self.trim(base)?;
                    self.decode(&reference[..common], base, true)?;
                    evaluated += common as u32;
                    prefix_sum = first[reference[0] as usize] as f64;
                    for (i, t) in reference[1..common].iter().enumerate() {
                        prefix_sum += self.log_probability(i as i32, *t)? as f64;
                    }
                    distribution = self.log_probabilities(-1)?;
                    branch = &distribution;
                }
                let shared = if common >= 2 { common } else { 0 };
                for &(i, tokens) in group {
                    let tail = &tokens[shared..];
                    if !tail.is_empty() {
                        self.trim(base + shared)?;
                        self.decode(tail, base + shared, true)?;
                        evaluated += tail.len() as u32;
                    }
                    scores[i] = Some(self.score_tail(branch, prefix_sum, tail, 0)?);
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
            self.decode_batch(entries, false)?;
            let mut offset = 0;
            for (score, tokens) in scores.iter_mut().zip(continuations) {
                if let Some(tokens) = tokens {
                    *score = Some(self.score_tail(first, 0.0, tokens, offset)?);
                    offset += tokens.len();
                }
            }
            Ok(())
        }
        /// The prompt or shared prefix predicts the first token. The last
        /// row of this candidate predicts END, even for a single token.
        fn score_tail(
            &mut self,
            branch: &[f32],
            mut total: f64,
            tail: &[i32],
            offset: usize,
        ) -> Result<f32, Fault> {
            let end = self.end;
            if let Some((&head, rest)) = tail.split_first() {
                total += branch[head as usize] as f64;
                for (j, &token) in rest.iter().chain(std::iter::once(&end)).enumerate() {
                    total += self.log_probability((offset + j) as i32, token)? as f64;
                }
            } else {
                total += branch[end as usize] as f64;
            }
            checked_score(total)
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
        fn decode(
            &mut self,
            tokens: &[i32],
            position: usize,
            all_logits: bool,
        ) -> Result<(), Fault> {
            if position + tokens.len() > limits::CONTEXT_TOKENS as usize {
                return Err(Fault::TooLong);
            }
            for (index, token) in tokens.iter().enumerate() {
                let wanted = all_logits || index + 1 == tokens.len();
                self.batch.set(index, *token, position + index, 0, wanted);
            }
            self.decode_batch(tokens.len(), position == 0)
        }
        fn set_threads(&mut self, threads: u8) {
            // SAFETY: the context is live and exclusively owned. Change both
            // pool sizes only between synchronous CPU decode calls.
            let count = i32::from(threads);
            unsafe { sys::llama_set_n_threads(self.context, count, count) };
        }
        fn decode_batch(&mut self, entries: usize, first: bool) -> Result<(), Fault> {
            if first && let Some(threads) = self.backoff.begin(Instant::now()) {
                self.set_threads(threads);
            }
            let batch = self.batch.first(entries);
            let start = Instant::now();
            // SAFETY: all callers initialized the first `entries` in the
            // owned arrays and checked that they fit.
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
            let logits = self.logits(index)?;
            let norm = log_sum_exp(logits);
            Ok(logits.iter().map(|l| (*l as f64 - norm) as f32).collect())
        }
        fn log_probability(&mut self, index: i32, token: i32) -> Result<f32, Fault> {
            let logits = self.logits(index)?;
            Ok((logits[token as usize] as f64 - log_sum_exp(logits)) as f32)
        }
    }
    impl lattice::Decoder for Runtime {
        fn extend(&mut self, steps: &[lattice::Step]) -> Result<Vec<(i32, lattice::Next)>, Fault> {
            if steps.len() > limits::CONTEXT_TOKENS as usize || steps.len() > self.free.len() {
                return Err(Fault::TooLong);
            }
            let mut sequences = Vec::with_capacity(steps.len());
            for (index, step) in steps.iter().enumerate() {
                let position = self.base + step.at;
                if position >= limits::CONTEXT_TOKENS as usize
                    || step.at + 1 >= limits::CONTINUATION_TOKENS
                {
                    return Err(Fault::TooLong);
                }
                let sequence = self.free.pop().ok_or(Fault::TooLong)?;
                // SAFETY: both sequences are below SEQUENCES.
                unsafe {
                    sys::llama_memory_seq_cp(
                        sys::llama_get_memory(self.context),
                        step.parent,
                        sequence,
                        -1,
                        -1,
                    );
                }
                self.batch.set(index, step.token, position, sequence, true);
                sequences.push(sequence);
            }
            self.decode_batch(steps.len(), false)?;
            let mut out = Vec::with_capacity(sequences.len());
            for (index, sequence) in sequences.into_iter().enumerate() {
                out.push((sequence, self.log_probabilities(index as i32)?.into()));
            }
            Ok(out)
        }
        fn copy(&mut self, sequence: i32) -> Result<i32, Fault> {
            let copy = self.free.pop().ok_or(Fault::TooLong)?;
            // SAFETY: both sequences are below SEQUENCES.
            unsafe {
                sys::llama_memory_seq_cp(
                    sys::llama_get_memory(self.context),
                    sequence,
                    copy,
                    -1,
                    -1,
                );
            }
            Ok(copy)
        }
        fn release(&mut self, sequence: i32) {
            // SAFETY: the sequence is below SEQUENCES. Removing a whole
            // sequence never fails.
            unsafe {
                sys::llama_memory_seq_rm(sys::llama_get_memory(self.context), sequence, -1, -1);
            }
            self.free.push(sequence);
        }
    }
    fn checked_score(total: f64) -> Result<f32, Fault> {
        let score = total as f32;
        if !score.is_finite() || score > 0.0 {
            return Err(Fault::Internal);
        }
        Ok(score)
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
            assert_eq!(&batch.sequences[..6], &[1, 1, 3, 4, 4, 4]);
            assert_eq!(&batch.wanted[..6], &[1; 6]);
            assert_eq!(batch.pack_candidates(20, 25, &continuations), None);
            assert_eq!(batch.pack_candidates(20, 25, &[None, None]), Some(0));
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
