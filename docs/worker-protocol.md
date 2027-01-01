# Private worker protocol (historical)

Kanade no longer uses this protocol. Releases up to v26.12.109 converted with Mozc in a separate worker process, and `kanade-mozc` and `worker_main.cc` exchanged the frames described below. Kanade now converts in the engine process with its own Rust converter, so there is no worker, manifest or control frame. The reasons are in [ADR 0031](adr/0031-rust-only.md). [Architecture](architecture.md) describes the current engine, and [dictionary management](dictionary-management.md) describes how personal dictionary edits are saved and applied now.

The rest of this page records the protocol as it was in v26.12.109.

## Frames

Only `kanade-mozc` and `worker_main.cc` used this protocol. Frontends used, and still use, the separate Kanade IPC protocol. Worker manifests required `worker_protocol = 2` in addition to the pinned Mozc commit, tag and binary hash.

Frames kept the little-endian 32-bit length, with a one-MiB limit. Ordinary frames contained unmodified Mozc `Input` and `Output` protobuf messages. Generated Mozc types stayed private to the adapter.

## Dictionary controls

Dictionary controls had a 17-byte body. Their prefix was `00 4b 41 4e 41 44 45 01` (`NUL`, `KANADE`, version 1). A zero protobuf field tag is invalid, so these frames could not be mistaken for ordinary Mozc messages.

| Bytes | Request | Reply |
|---|---|---|
| 0–7 | Prefix | Prefix |
| 8 | Operation: 1 started a load, 2 read status | State: 0 idle, 1 loading, 2 ready, 3 failed, 4 busy |
| 9–16 | Nonzero generation for a load; zero for status | Current generation, as a little-endian `u64` |

The worker accepted one load at a time. Repeating its generation returned the current or completed result without loading a changed file again. A different generation received `busy` while a load was running. A restarted worker began with generation zero, so callers could not take that for completion of an earlier operation.

The background thread read only `user_dictionary.db` in the worker's private profile, with an eight-MiB limit. It waited for the initial upstream dictionary reloader, parsed the private storage protobuf and called the dictionary interface's loader. Token-index publication used Mozc's existing atomic shared snapshot. `ready` meant that this load completed, not that every possible entry was valid or reachable during conversion. Management code validated entries before publication.

This path did not invoke the general `Engine::Reload` or reload conversion or prediction history, and needed no history synchronization. A general Mozc reload still required `SYNC_DATA` first. The loader was joined before the owning engine was destroyed. Control frames and diagnostic output contained no vocabulary or input text.

The protocol did not itself authorize or publish dictionary edits. The authenticated management service compared the expected file revision, staged writes away from the key path and refused publication while a composition or an unacknowledged edit was active. It waited for two seconds without input, kept the writer lock through loading, and prevented publication while a previous dictionary load was active. A failed load was retried with a fresh generation, at most three attempts over thirty seconds. The saved revision was kept if loading or directory synchronization failed.

## Starting and replacing the worker

A worker was ready once its artifact matched the lock, it reported the locked version and it held the configuration of an unknown input context. The adapter verified the full SHA-256 digest in 1 MiB reads before launching the worker. When the saved input settings or the legacy learning settings differed, it flushed the history before writing the corrected configuration. Even a matching configuration needed one final sync, which waited for Mozc to read its history back. The adapter then sent an incognito request and waited for its acknowledgement before exposing the worker. The engine's first worker and every replacement became ready the same way.

The process had one budget of 30 seconds to answer the calls of its start, counted from the moment it existed. Before that budget was introduced, each of these calls had one second. A replacement whose sync answered later was stopped, and after three such replacements the engine exited. A test that held back that reply of the real worker reproduced this. The engine that kept exiting on a loaded Mac (#83) recorded its failures without the name of the call, so the call that was late there is not known.

The budget did not count reading the artifact to verify it, or creating the process. At one sign-in reading the artifact took 37 seconds. The budget then started before that reading, so the start discarded the verified artifact and the engine exited. The supervisor started another, which was ready within two seconds.

The profile admitted one worker, so a replacement began by stopping and reaping the old process. Its lock on the profile was unlocked rather than only closed: on Unix a process that another thread was creating at that moment held a copy of the open file until it ran its own program. A lock that was merely closed stayed taken that long and failed the replacement. While the new worker started, the thread that owned the engine served nobody. A failed replacement was tried again after 200 ms and then after 400 ms. The third failure ended the engine with `fatal-worker-restart`, and the LaunchAgent or the supervisor started a new one.

The worker calls made for one key shared 400 ms, and an ordinary sync had one second. Only an idle history sync could occupy the worker for ten seconds. It waited while any composition was displayed, for at most five minutes. Exceeding a limit killed the worker, which ended every session. See [ADR 0019](adr/0019-idle-sync.md).

## Learning and history

The worker had one privacy setting: it learned from what was typed, or it kept none of it. Unknown and private contexts shared the second. A change sent one in-memory Mozc `SET_REQUEST` with `is_incognito_mode`, which avoided a profile write and a prediction-history reload within the key deadline. The engine waited for the acknowledgement before sending input. A failed switch left the mode unknown and disabled explicit history insertion until a new switch succeeded.

`Ctrl` + `Delete` erased the displayed Mozc choice from the conversion history. Only the first upstream candidate could be erased, because the pinned segment-history rewriter ignored other indexes. An unacknowledged commit was reverted in Mozc when the document rejected an edit or the frontend left.

## Diagnostic records

Logs written by these releases can contain records of the worker. The names are `worker-started`, `worker-restarted`, `worker-restart-failed`, `worker-exited`, `worker-call-timed-out`, `worker-request-expired-before-send`, `worker-call-failed`, `worker-transport-lost`, `worker-call-slow`, `fatal-worker-start`, `fatal-worker-restart` and `sync-failed`. The names `probe-call-timed-out`, `probe-request-expired-before-send`, `probe-call-failed` and `probe-transport-lost` came from a second Mozc process that explored whole sentences.

- A call record held the predefined name of the call in `call`, how it ended in `result`, the milliseconds its caller waited in `elapsed_ms` and the milliseconds it was allowed in `budget_ms`.
- `expired` meant that the request was never handed over because its time was up, and `timed-out` that no reply arrived in time. `write-io` and `read-io` were failures on the worker's pipe. `read-eof` was a pipe that the worker had closed. `submit-disconnected`, `reply-disconnected` and `submit-full` came from the thread that carried the requests.
- A start record held the milliseconds of the whole attempt, `verify_ms` for reading and checking the executable and its manifest, `verify_open_ms` for the part of that spent opening the file, and `spawn_ms` for creating the process. After a failure, `stage` named the step where it stopped: `verify-artifact`, `spawn`, `version`, `get-config`, `sync-before-config`, `set-config`, `sync-after-config` or `set-request`.
- `worker-call-slow` was a call answered in time that took half or more of its limit. At most 16 of these were written in ten minutes.
