# Local reranking model

An optional local language model reorders the converter's candidates for the focused segment, using the text before the cursor. It is off by default. The Windows and macOS installers include the pinned Tsumugi GGUF. The installers offer per-user activation with the bundled model’s license and local-processing terms. Setup checks that the engine recognizes the accepted terms digest and waits for the model to be qualified and enabled. Users can also opt in later in Settings. The engine enables reranking after qualification succeeds, even if the window has closed. The settings window reads saved consent for the current model and terms from the engine.

Each importable file is registered together with a profile that fixes how it is loaded, prompted, scored and qualified. Registrations are compiled into Kanade. One model is installed at a time.

Tsumugi can reconsider several segments together, including the first segment of a conversion at the beginning of a field. See [Candidate updates](#candidate-updates) for the limits and fallback behavior.

## Components

```mermaid
flowchart LR
  FE[native frontend] -- Key / Select / Ack --> ENG[engine key loop]
  FE -- CandidatePoll --> ENG
  ENG -- queue job / take result --> SVC[service thread]
  SVC -- bounded binary frames over private pipes --> W[kanade-llm-worker]
  W --> RT[llama.cpp, CPU only]
  UI[CLI / settings] -- Manage LLM_* --> ADM[administration]
  ADM --> MGR[management thread]
  MGR -- qualification --> W2[kanade-llm-worker]
```

| Part | Location | Role |
|---|---|---|
| Policy, records, service, qualification | `crates/kanade-llm` (default build) | No inference and no native code |
| Registry of models and profiles | `crates/kanade-llm/src/profile.rs`, `prompt.rs` | Compiled-in identities, formats, corpora and gates |
| Worker | `crates/kanade-llm/src/bin/worker.rs`, feature `llama` | The only process that loads the model |
| Engine integration | `crates/kanade-engine/src/refine.rs` | Queues jobs, answers polls, applies an order |
| Management | `crates/kanade-engine/src/server/admin.rs` | `LLM_STATUS`, `LLM_IMPORT`, `LLM_QUALIFY`, `LLM_REMOVE` |

`models status` reports current consent as `installed.consent_current`. A settings job reports phase `activating` while saving the preference to enable AI conversion. When `enabled` is true, the engine starts qualification in the background if the approved model has missing or obsolete evidence. The model is usable when `ready` is also true. An `activation_failed` error means the job could not confirm the settings update.

The service holds up to two runnable jobs and two reserved segment jobs. The key loop copies a few short strings and later looks up the result. Both operations take a lock that is only held for a few memory operations. Spawning, loading, hashing, timeouts and restarts happen on the service and management threads.

With reranking enabled and a qualified model available, a key in an eligible normal context can signal the inference and sentence-search threads to start in parallel. The signal carries no text. The sentence search runs inside the engine on its own session over the same read-only dictionary. Each of the two idles out ten minutes after the latest eligible key, completed start or completed work. After failure, a new scoring request must arrive after the retry delay before inference restarts. See [ADR 0011](adr/0011-probe-lifetime.md).

When a sentence preview is possible, the service validates the focused segment immediately and reserves its ticket. The search thread waits for a score or cancellation. If the search leaves the conversion unchanged it asks the service to run the reserved job immediately. A list-only poll can also start the job. When the queue is full a later poll can retry. Native frontends check every 30 ms for up to 24 polls. The 700 ms result lifetime still applies. A preview that replaces the conversion needs no segment score. A reservation keeps its original expiry and cannot displace a full queue. Cancel, reset and worker failure also discard reservations. See [ADR 0004](adr/0004-segment-fallback.md).

### Processor requirements

The inference runtime is compiled for a fixed set of instructions and does not look at the processor it runs on. The Windows x64 build uses AVX, AVX2, FMA, F16C, BMI1, BMI2 and LZCNT. On a processor without AVX the worker used to end at its first such instruction before it greeted, and on one with AVX alone while it loaded the model. The other programs of Kanade are compiled for every x86-64 processor.

The worker looks for these extensions before it touches the runtime and leaves with exit code 8 when one is missing. The engine takes this code, and the one the system gives a program that it ended for an illegal instruction, for one failure: the job ends with `runtime_unsupported`. The engine starts the worker once at the beginning of an import and before it saves a requested activation. If that start fails this way it saves neither the setting nor the consent and copies no model.

The engine looks for the same extensions itself. Where one is missing it starts no worker to measure an installed model and serves none, `models status` reports the runtime as `unsupported`, and the settings name the processor and do not offer to switch the model on. Nothing of this is stored. Data that moves to another computer and an update that needs other extensions are judged anew at the next start. A worker that ends for an instruction outside the list is tried once by each engine, because a fault of its own can end it the same way. See [the decision](adr/0044-inference-cpu.md).

A unit test of the worker compares the list with what the runtime was compiled for. The Apple silicon build names no extension, so the compiler assumes what every Apple silicon Mac has.

### Building the worker on Windows

For `x86_64-pc-windows-msvc` the llama.cpp runtime is compiled with clang-cl under Ninja, whichever Visual Studio is installed. `.cargo/config.toml` hands `CMAKE_GENERATOR_x86_64_pc_windows_msvc` and `CMAKE_TOOLCHAIN_FILE_x86_64_pc_windows_msvc` to the build script of `llama-cpp-sys-2`, and the [toolchain file](../crates/kanade-llm/toolchain/x86_64-pc-windows-msvc.cmake) chooses the compiler. Other targets read neither. The Microsoft headers, libraries and linker are still those of the installed Visual Studio.

The compiler of Visual Studio 2022 (MSVC 19.44), which the release and CI images have, keeps the accumulators of the runtime's matrix kernel in memory and loads and stores them in every step. Visual Studio 2026 (MSVC 19.51) keeps them in registers. A released worker therefore scored about 40 % slower than one built on a machine with Visual Studio 2026. clang-cl keeps them in registers once its instruction scheduler leaves the kernel in source order (`-enable-misched=false`). It compiles without contracting a multiplication and an addition into one rounding (`-ffp-contract=off`), so its scores equal those of an MSVC build bit for bit.

On the development PC, each worker answered the 85 ranking requests of the qualification 16 times, 1,360 requests in all, in one run with the model bundled at the time, Tsumugi 26.11.105:

| Worker | Median | 95th percentile |
|---|---:|---:|
| Release 26.11.118-preview.8 | 19.6 ms | 30.4 ms |
| Built with MSVC 19.44 (Visual Studio 2022) | 19.1 ms | 29.7 ms |
| Built with MSVC 19.51 (Visual Studio 2026) | 13.8 ms | 20.1 ms |
| clang-cl, in the Visual Studio 2022 environment | 13.3 ms | 19.2 ms |
| clang-cl, in the Visual Studio 2026 environment | 13.4 ms | 19.2 ms |

All five returned the same scores for every request.

The build needs clang-cl from LLVM, found on `PATH`, in `LIBCLANG_PATH`, under `Program Files\LLVM` or in Visual Studio's own copy of LLVM, and Ninja, found on `PATH` or among the C++ CMake tools of Visual Studio. A target directory that already holds the runtime keeps its earlier build when either setting changes: remove it with `cargo clean -p llama-cpp-sys-2`, with the profile and target options of the build.

## Tsumugi model

Kanade accepts one local reranker, **Tsumugi 26.12.101**. This version fine-tunes selected rows of the shared embedding in 26.12.100 using synthetic homophone examples. Model versions use Japan time and the form `yy.mm.counter`. The counter starts at 100 each month and increases for each model release, independently of the IME version. Its F16 GGUF contains 28,058,112 parameters and occupies 66,507,360 bytes. The weights learned to write Japanese text from its reading, and then to compare the spellings Mozc offers. Most of that text is Japanese Wikipedia. Since 26.11.107 it also holds everyday sentences and chat utterances, which an encyclopedia lacks. The last 18,000 training steps of 26.11.107 hardly read the older sources, Aozora Bunko, statutes and generated sentences, and of 1,280 measured inputs from those sources it converted 964 where 26.11.105 had converted 978. Tsumugi 26.12.100 is the average, value by value, of two sets of weights: those of 26.11.107, and weights trained again from the state that 26.11.107 had before its last 2,000 steps, with a fifth of the text taken from the older sources. No source was added. The original training corpus excluded the articles, sentences and dialogues used for evaluation. Errors in earlier evaluations informed the design of the additional examples. The engine, worker and settings use the same pinned identity. The Windows EXE installs the GGUF in the application’s `models` directory. The macOS DMG includes it under `Settings.app/Contents/Resources/models` inside Kanade.app. Model distribution terms are separate from the Kanade source license. [GGUF identity and qualification profile](../locks/llm.lock.toml) · [Training data](third-party.md#tsumugi-training-data)

A Windows x64 build of the engine and worker matched all 373 tokenizer references and ranked the expected candidate first in 85 of 85 context tests, up from 81 with 26.12.100. Every case received a score. Repeated runs agreed. During qualification at normal process priority, CPU scoring took 10 ms at the median and 14 ms at the 95th percentile on the development PC. The 85 examples exercise selected homophones. Through the engine’s Windows pipe, an empty field displayed 車に乗ります and 雑誌に載ります after one press of Space, with and without punctuation. The measurement closes each conversion without recording a selection.

For an initial conversion with confirmed text before the caret, the worker also scores candidate spellings with a character model trained on Japanese text. It reads up to four preceding characters for each character it predicts. Tsumugi 26.12.101 weights neural log scores by 4 and character log scores by 1.5, as 26.11.105 and 26.11.107 did, and its file holds the same character model. The GGUF stores both weights and character probabilities. Focused-segment scoring, conversion in an empty field and the neural qualification suite use the original neural scores.

## Prompt and score

Tsumugi scores a replacement for the focused segment using the last 40 characters of left context, the composition reading in katakana and the complete displayed surface. It removes line breaks and maps ASCII spaces to ideographic spaces. Its 7,680-token vocabulary supports UTF-8 byte fallback.

```text
U+E080 context U+E081 KATAKANA-READING U+E082 surface END
```

The worker sums continuation log probabilities, including end token 259. For segment ranking it shares the context across candidate sequences and evaluates their continuations in one batch if both the batch and the cache have room. Larger sets use the sequential path. It omits the context marker for empty context and adds no start token. Request fields reserve U+E080–U+E08F.

On Apple Silicon the worker splits continuation batches into groups of 8 to 63 rows. This keeps the order and precision of the runtime's calculations consistent between search and whole-candidate scoring. When a search step needs fewer than eight rows, the worker can use spare rows to compute likely continuations. It reuses a result only for the same token after the same history. [ADR 0037](adr/0037-apple-silicon-scores.md) records the measurements and the limits on cache reuse.

## Privacy and bounds

A job is queued only when all of the following hold. Otherwise nothing leaves the key loop.

- `llm` is enabled and a qualified model is being served.
- The context is `NORMAL` after the engine applies learning exclusions. Password input is refused earlier; private and unknown contexts, excluded applications and a disabled learning switch all yield no job.
- The frontend can read surrounding text. With no confirmed text, the engine needs context within the conversion itself. A single segment followed only by punctuation supplies none.
- The reading is 2–64 kana. To rerank the focused segment, at least two of the first nine choices must be visible converter candidates of at most 32 characters each.
- No text of the job contains a marker or reserved character of the served model's profile.
- The user has not picked a candidate in this conversion.

The engine scores only the visible choices for a candidate update. It keeps the selected choice in place and preserves the displayed page size and font size. Changes to those settings take effect on the next key.

On the first conversion, the focused segment and sentence search use the same checked window of committed text. The engine scans backwards from the caret until it has enough characters for the safety check. Line breaks do not count towards either limit.

Of the text before the caret, a job carries a window of the last 40 characters, without line breaks. The window is sent only when the text does not look like it holds an address, a path, a URL or a credential. The engine examines the last 80 characters, twice the window, for `@`, `/`, `\` and `:`, for a control character other than a line break, and for 32 or more ASCII characters in a row with no space between them. Such a run counts wherever it stands, also directly between kana or kanji, and whatever signs it holds. A time such as 10:30 and a date such as 2026/11/29 are refused like a path: the engine does not tell them apart.

Where the text fails, no part of it is sent. Japanese is written without spaces, so the end of a path cannot be told from the words that follow it, and the value of a label stands behind the label. The conversion is then searched and scored like one at the beginning of a field: from its reading and its own spellings, with an empty context. The candidates of the focused segment are compared in their context only, so their list keeps the converter's order there.

| Bound | Value |
|---|---|
| Candidates per job | 9 |
| Search | 8 segments of at most 64 spellings, 16 spans, 9 returned texts |
| Prompt / continuation tokens | 192 / 112; a longer request is refused, not truncated |
| Context size, threads | 320 tokens for one text. Qualification and live inference use half the logical CPUs available to the worker, rounded down, with a minimum of one thread and a maximum of four. When a CPU decode takes at least 32 ms (70 ms for more than 16 tokens), the worker uses one thread for the remaining batches and nearby requests. If loading the model and preparing the inference context take at least 125 ms, the worker starts in this mode too. This timing excludes decoding the character prior. After at least three seconds, a gap of 400 ms since the last batch allows the next request to try the original thread count. During continuous input the worker tries again after 30 seconds at the next request boundary. The deadlines and search width stay the same. The texts of a search share 1,024 stored tokens in at most 128 sequences |
| Time budget inside the worker | 500 ms, enforced by the runtime's abort callback |
| Hard timeout in the parent | 900 ms, then the process is killed |
| Result lifetime | 700 ms from submission |
| Queue | 2 jobs; the oldest is dropped |
| Frame size | 64 KiB |
| Restarts | After a worker fails, none is started for 1 s; after the next failures in a row for 10 s, 60 s and then 10 minutes each time. Jobs are refused meanwhile, and the first job after the wait starts a worker. A request that a worker answered ends the row |
| Idle | The worker is stopped after ten minutes without a job |

A worker that fails is not started again at once. A worker that loads the model has not shown that it can score, so a start alone does not end a row of failures: one that loaded and then failed its first request would otherwise be started again for every conversion. Only an answer does, scores or a refusal that the worker itself gives. The service does not stop for good after such failures, because their cause can pass, as a shortage of memory does; it stops only when the worker is not the registered runtime or did not load the registered model, which the user resolves in the settings. While the service waits, the engine starts no search of a conversion either.

The worker has a cleared environment and private pipes. On Unix its frame channel is duplicated before standard output and error are redirected to the null device; the runtime's log callback discards everything. On macOS it additionally denies itself network access, file writes and process creation before reading any request. Errors are fixed enumeration values. A request for memory that the system cannot satisfy ends the worker at once with exit code 12, whether the worker or, on Windows, the runtime's C library made it. Every allocation of the worker has a fixed bound, so one that fails means that no memory is left for it. The default reaction is an abort, which the system's error reporting takes up: a worker that aborted stayed for 8 to 19 seconds on a machine that had no memory to spare. The engine records the call that failed, how it ended and the exit code of a worker that ended by itself in its event log. The tables of the character model are read as their text is decoded and inflated; decoded whole, they added 39 MB to the peak of loading the model. KV memory and the input batch are cleared after every scoring request and every search, including failures. A search that has decoded 480 tokens only completes its best text and the displayed one. The in-memory cache holds up to 32 results keyed by a digest of the request, model and profile. It stores scores, candidate and span indices, and middle-dot positions. A cache hit rebuilds the text from the current candidates. Results awaiting collection can still contain text. Changing the active model clears the cache. Records on disk contain identities, counts and durations. The status reply contains no path.

## Candidate updates

When live conversion and local AI are both on, protocol 9 peers can score a sentence before Space. The first live edit carries a pending page without candidate rows. Its acknowledgement starts the search. A changed spelling updates only the marked text. No segment job is reserved while the list is closed. Enter commits the visible spelling. Editing cancels any pending search and resumes from the original reading. [Live conversion decision](adr/0027-live-refinement.md)

The additions to `proto/kanade.proto` are `CandidatePoll`, `CandidateUpdate` and `CandidatePage.refinement_pending`.

1. A key reply sets `refinement_pending` when evaluation was queued or reserved for its page.
2. After acknowledging the event, the frontend sends `CandidatePoll` with the reply's revision and the page's candidate revision.
3. A candidate-only poll receives a `CandidateUpdate`. A focused native editor may also provide its next event sequence to accept a revised preedit. The editor acknowledges that edit through the same path as a key reply.
4. A new page replaces the displayed one. It has a new candidate revision and new handles; handles of the old page are refused as stale.

With preceding document text, the following rules govern the candidate list.

- Only ordinary converter choices among the first nine slots move. Learned, project, date and emoji choices keep their slots.
- The selected choice keeps its slot, so Enter commits the surface that was displayed.
- The source of every choice stays `MOZC`, the protocol's name for an ordinary converter choice, kept for compatibility. Selection resolves the current candidate again.
- A model recommendation marked `文脈` also carries an AI badge in the native candidate window. The engine identifies the recommended row independently of its annotation and candidate source.
- Any key, selection, reset, close, setting or model change cancels the job. A result is applied only to the exact revision and candidate identities it was computed for, and only after the acknowledgement.
- An applied order stays while the same candidates are on screen. After a manual choice nothing is reordered until the conversion ends.
- A repeated poll or key event returns the applied page again without new work.

Kanade considers conversions of up to 24 segments. It splits the reading at punctuation and divides long clauses into windows of up to eight segments and 32 characters, with at most four windows per conversion. A separate conversion session over the same read-only dictionary supplies the choices of each segment: at most nine from the converter, and its hiragana and katakana forms. An undivided reading of up to four characters also has its other dictionary spellings and single kanji. The engine tries up to four alternative reading boundaries, including ones learned from Microsoft IME analyses that agreed with the source spelling. The preview combines the accepted changes across windows and preserves the separators. The engine starts no new window after 350 ms.

The search session looks up each displayed segment by reading and surface. A matching spelling can serve as the baseline at any dictionary rank, since only the live session has the words the user registered and the choices Kanade has learned.

Weights that are registered with a beam have the inference worker search each window. The engine sends the window as a lattice: its segments with up to 64 distinct spellings each, the displayed one first, and up to 16 spans. A span is a spelling that replaces a run of segments, such as a number read across them or another division of their reading. The worker writes the window from the left. The spellings that leave a segment boundary are merged where they begin alike, so every character is decoded once for all the texts that begin with it, and the texts share the stored state of what they have in common. After each segment only the likeliest texts are continued, two for Tsumugi 26.12.100, and the displayed text beside them: it is always completed, so that every other text can be compared with it. A text that respells several segments at once costs no more than one that respells a single segment. The worker returns up to nine texts, the displayed one first, with the score that the same texts get when they are scored whole: the log probabilities of their characters and the end token, combined with the character model as for a sentence. The service hands a result to the engine only when every text is made of spellings of the lattice it sent, in an order that leads from the first segment to the last. A worker cannot have anything else displayed.

A reading has no key for the dot between the parts of a transliterated name, so the converter returns ジョンスミス for a name that is written ジョン・スミス. While the search writes katakana after katakana, it also writes a middle dot where the dot is likelier than the katakana that follows by the registered lead, and continues both texts. After a dot it continues with katakana alone. Dots are the only characters of a returned text that no spelling of the lattice holds, and the service hands a text on only if each of them stands between katakana; for a dot at the beginning of a window, the katakana before it is the end of the context.

A changed segment normally costs the registered change penalty. In a single-segment window a spelling outside the first three dictionary choices costs one additional change penalty. In a longer window with preceding context, if just one alternative scores above the display before costs, it can switch a single kanji stem to or from hiragana without the change penalty. The ending must stay the same, the spelling must be among the first three, and every other segment must keep its spelling. In a multi-segment window, the first alternative for a single segment costs half the usual penalty if it is the only path above the display and either changes one kanji while keeping another in a compound or spells a repeated word such as 時々 in hiragana. A partial edit of a compound containing katakana gets no discount. A span always incurs both the change penalty and its own cost. If a segment starts with one kanji followed only by hiragana, replacing the kanji with its reading while keeping the ending costs twice the window margin on top of the change penalty. This applies in a single-segment window or when a path changing multiple segments leads the displayed text by at least the window margin before costs. When a multi-segment change clears that margin, the same protection also applies to a standalone kanji replaced with hiragana or katakana. All paths in that window pay the same extra cost for the same change to kana. For example, in a single-segment window, changing 取って to とって carries the extra cost, while changing it to 撮って carries only the usual penalty. After costs, even a change of script alone needs the full lead of a text or a clause over the display. The window is searched once; the engine does not look at it again around an accepted spelling. Windows are taken from the left, and each follows the text as the windows before it have settled it. A text that differs from the display only in dots is kept, and so is every other text unless the registration names an amount of katakana beside which kanji keep their spelling. The safeguards for single respellings below do not apply to a searched text: they refused more right texts than wrong ones.

For a single segment, inserting kanji after an unchanged kanji stem or spelling out the start of a prefixed compound costs four additional margins and one change penalty. A third or later choice for two kanji followed by hiragana costs two more margins when the left context has at most two characters. These two adjustments never stack.

The engine also considers how much of a word changes script. A late phonetic spelling of a whole compound or name pays a rank-dependent penalty capped at 16 change penalties. An attached ending must match. The first two alternatives in a single segment keep their ordinary cost. A change from digits to kanji numerals costs extra when a late alternative also replaces kana in the following word with kanji. In phrases, converting the middle of a kana expression to kanji or dropping a stem with a long ending needs more evidence. These adjustments affect preview scores only. The dictionary choices remain available for manual selection.

In a longer window without preceding context, one extra change penalty applies to converting a hiragana word of at least four characters into a kanji stem with the same ending. It also applies when the first word changes both kanji before a bare compound. If a competitive multi-segment path replaces a standalone kanji with the fourth or a later kana spelling, every changed dictionary segment in the window costs one more change penalty. The low-ranked reading itself costs another two margins. This last check uses only paths without joined spans.

The search also preserves a polite prefix when a segment starts with お or ご followed by kanji. If only the prefix would change to 御, the engine omits that spelling from the search. Manual selection still offers the original candidates.

The lattice protects kana next to katakana names. Tsumugi 26.11.105 learned mostly from encyclopedic text, where a katakana name is followed by another name, a number or a noun far more often than by an honorific or a polite ending. Beside katakana it scored ジョン・スミス・サンデス far above ジョン・スミスさんです, and ウィリアムズ3に above ウィリアムズさんに; no lead stops a difference of that size. Tsumugi 26.11.107 also learned everyday sentences and chat utterances, and by itself it scores ジョン・スミスさんです far above ジョン・スミス・サンデス. So does 26.12.100. The safeguard stays for both: every conversion measured with them passed through the safeguard, and the engine has not been measured without it. The converter's dictionary knows those words, so the engine does not offer the worker their other spellings. No spelling writes in katakana two or more hiragana that the converter attached to a word: hiragana of a display that shows other characters as well, and a segment of hiragana directly after katakana. They are counted from either end of the two spellings as far as these agree otherwise, and a spelling in katakana throughout counts for all of them. The honorific さん directly after katakana keeps its spelling: a spelling is offered only if it holds さん there, whatever it writes for the name before it. With those kept, the weights turn to the name and write アリシア as ありしあ, so no spelling writes two or more katakana of the display in hiragana either. A span is held to the same rules against the displayed spellings of its segments. Everything else is left to the weights: one kana, where the converter often cuts a foreign word that it does not know; a segment displayed in hiragana alone and not after katakana, which can be a word that the dictionary lacks; and kanji for hiragana, as 市内 for しない after a katakana place name.

Where no search is served, as for weights registered without a beam or a window outside the bounds of a lattice, the engine lists up to 96 full spellings of the window itself. Tsumugi retains the first nine alternatives and uses its character model to shortlist more for neural scoring. An original alternative needs a clear score lead over the displayed spelling, and an added alternative a further lead over the runner-up. A close challenger leaves the original comparison in effect. Manual choices, learned preferences and the spelling safeguards for names still take precedence.

The converter can read a number as unrelated words. Mozc, which releases up to v26.12.109 used, returned せんきゅうひゃくろくじゅうきゅう as four segments, none of them a number. The engine looks for two or more numeral words in the kana of consecutive segments of a clause, wherever the segment boundaries fall. No window begins inside such a number. In a searched window the number is a span over those segments, written with kanji numerals; whether it is written with digits is compared after the words are chosen, as described below. The rest of this paragraph describes a window whose texts the engine lists. Its window gets that range cut again as one segment, written with kanji numerals and with ASCII digits. The kana of the first and last segment outside the number keep their displayed spelling. Both spellings take places among the first nine, which are always scored. They are one alternative: the notation that the registered lead for digits prefers needs the same lead over the displayed spelling as any other alternative. Digits are compared with digits. Where the display shows a numeral in that range, the model favors any spelling with digits over it, so the number's digits must also lead the display written with digits: 49 is weighed against 4級, not against 四級. That spelling of the display is scored for the comparison even where the converter does not offer it, and the comparison alone never selects it. It takes a free place among the nine or the place of a second or third alternative. The first alternative of every segment keeps its place: where no other place is left, the number's kanji numerals give theirs, and the number is compared in digits alone. Where the spelling safeguards would refuse the digits, as beside a long katakana name with weights that keep kanji there, the kanji numerals stand for the number instead. While a window is looked at again, an accepted number keeps its kanji numerals, and so it does where they were not scored beside the digits. Its digits are compared once the words are settled, as for every number, also where no counter follows. A word that only reads like a number stays as displayed: a reading within one segment such as 二重に or 三銃士, 二重 and 三重 before another word, に and さん that Mozc wrote in kana after a numeral, a row of digit words none of which Mozc wrote as a numeral, and a range that already shows a number.

After the words of a window are chosen, the same text is compared with its numbers written in ASCII digits. Kanji numerals and wide digits followed by a counter or a katakana word are offered; vague amounts such as 数十 and words such as 十分 are not. Committed text that shows ASCII digits settles a tie for digits. A calendar year spoken across segments is written in digits before scoring and is not scored again. It needs no score: when the search or a score is still pending 600 ms after the conversion, the year is displayed with what has been decided by then. A year before 1100 that follows に is the exception. に can be the first digit of 20xx there, so both readings are offered as numbers and scored. When the conversion contains ASCII digits and the committed text has no wide digit, remaining wide digits are made ASCII too.

The leads, the number of shortlisted candidates, the number of spellings accepted per window and the amount of katakana beside which kanji keep their spelling are registered with each model file in `kanade-llm`'s catalogue and recorded as `preview` in `locks/llm.lock.toml`. They describe how sharply one set of weights separates spellings and where it is trusted, and change only together with the file. Tsumugi 26.12.100 keeps the values that were fitted to 26.11.105, as 26.11.107 did, and its conversions were measured with them: a lead of 3.0 for a text and for a clause, 2.0 more for an added alternative, six shortlisted candidates, a lead of 4.0 for digits without committed digits, and up to two accepted spellings per window. Its registration sets no amount of katakana, so it may respell kanji beside a transliterated name. For the search it registers a beam of two texts, a cost of 1.5 for every respelled segment and a lead of 2.0 for a middle dot. The cost and the two leads are in the units of the combined score, in which all three sets of weights count a nat of the neural log probability as 4. Where the engine lists the texts itself, spellings with a middle dot, kana written for a compound of two or more kanji, and katakana words of three or more characters stay as displayed for every model.

At the beginning of a field, the search can compare the first segment even when the last word ends in ます or ました. A learned preference or a displayed word missing from the search session stays fixed while the engine compares the other segments. If the readings or segment boundaries disagree, the engine skips the comparison. A model without search support or a declined search can fall back to comparing the final verb with the preceding segments fixed.

The engine waits for the frontend to acknowledge the original edit before showing a preview. Typing, navigating or changing focus supersedes the job. Enter commits the visible spelling. An automatic preview creates no dictionary entry.

## Installing a model

Import the supplied Tsumugi GGUF after reviewing the displayed model and local-processing terms. The engine qualifies the file through its CPU worker. Qualification records bind the file, vocabulary, prompt and worker digests.

The installer reads `kanade-ui models bundled-terms` from its own payload when the package is built. After the user accepts those terms, setup runs `kanade-ui models activate FILE --accept-terms SHA256` in that user's session. The command checks the accepted digest against the running engine and returns success once the approved model is qualified and enabled.

```bash
kanade-ui models import /path/to/tsumugi.gguf --accept-license --accept-local-processing
kanade-ui models status
```

Each Kanade release carries the model its installers bundle. The command below finds that file among the release assets by its SHA-256, checks it against `locks/llm.lock.toml`, keeps the copy in `artifacts/models/` and prints its path. Packaging runs the same step when no copy is there.

```bash
python3 .github/scripts/bundled_model.py --fetch
```

## Qualification

The worker must reproduce 373 independent tokenizer examples. On the 85 context-dependent ranking fixtures it must score every candidate, produce deterministic results, respect request bounds, choose at least 77 expected spellings and finish 95 percent of requests within 300 ms.

```bash
KANADE_LLM_MODEL=/path/to/tsumugi.gguf cargo test --release -p kanade-llm --features llama --bin kanade-llm-worker --test real_model -- --ignored --test-threads 1
```

The real-model tests compare scores from the two paths. Run them on Apple Silicon after updating the runtime. The row limits depend on the pinned runtime's CPU kernels. The tests require a difference below 0.001 on Apple Silicon and below 0.05 elsewhere.

The worker's own test compares the scores of one batch with those of the sequential path without a deadline. The same comparison through the protocol uses spellings that cost little more than one batch, so a slow machine does not run out of the 500 ms of a request.

## After an update

A qualification record names the worker binary that made it. Every release builds the worker again, so after an update the record names another worker and no longer applies (`runtime_changed`). The engine compares the worker before the profile, the prompt and the corpora. The reason therefore does not say that the worker is all that changed: the rest of the build may differ as well.

When reranking is switched on, the engine qualifies the installed model again by itself. It needs no new consent for that. The engine has already established that the installed file is the registered one and that the stored consent covers the current terms; otherwise the reason is `model_changed` or `consent_changed`. The measurement uses the profile of the installed build and the fixtures compiled into it, reads no text of the user and stays on the computer. This holds whatever else of the build changed, so the engine does not try to tell a changed worker from a changed profile.

The engine reserves qualification when it reads the installation records. If an import is already in progress, the engine checks the records again when it finishes. With reranking enabled, the engine starts a fresh qualification after an interruption. A failed attempt needs manual intervention. The engine checks the worker identity before starting it. A replacement invalidates the previous result and can start a new qualification cycle. With reranking disabled, the settings ask for qualification before enabling it.

A release that bundles another model needs that model imported again, with its terms (`model_changed`).

For the Windows installer’s consent and waiting behavior, see the [distribution guide](distribution.md).

## Asking for the settings

Reranking can be switched on while nothing is served and only the user can change that: the bundled model or its terms changed, a qualification failed, the installed model was removed while the setting stayed on, or the service stopped after the worker refused the model. The candidate window then says `AI は設定が必要・通常候補`, and the settings show the reason. `REFINEMENT_OUTCOME_SETUP_REQUIRED` carries this in `CandidatePage` and `CandidateUpdate`; a frontend that does not know the value shows the ordinary candidate status. A worker that failed in any other way is started again by the engine after a wait, so nothing is asked of the user; until then the window says `AI 評価できず・通常候補`.

The window says so for a conversion that would have been scored: one whose focused segment forms a job, or one whose whole text would be compared, as at the beginning of a field. For such a conversion no search is started and no further job is offered to the service. A calendar year needs no model and is still shown. A conversion that is not scored anyway, as in a private context, keeps the ordinary status.

While an import or a qualification is running, the user is not asked for anything, and the window says `AI 評価できず・通常候補`.

On a processor that [cannot run the worker](#processor-requirements) nothing the user does would help. The window then shows the ordinary status, as with reranking switched off, also where an earlier version left it switched on. The input menu says `AI：停止中`.
