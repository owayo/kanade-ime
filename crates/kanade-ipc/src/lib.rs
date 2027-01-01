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
//! Versioned, bounded local IPC. No conversion dictionaries or async runtime.
use prost::Message;
use std::io::{self, Read, Write};

mod generated {
    include!("generated/kanade.rs");
}
pub use generated::*;
#[cfg(any(windows, test))]
mod app;
pub mod diagnostics;
pub mod frontend;
pub mod frontend_panic;
pub mod lock_file;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

/// The newest version supported by this peer.
pub const CURRENT_VERSION: u32 = LIVE_REFINEMENT_VERSION;
/// A live preview can request a second, hidden round of sentence polling.
pub const LIVE_REFINEMENT_VERSION: u32 = 9;
pub const SELECT_PRIVACY_VERSION: u32 = 8;
pub const CONVERSION_KEYS_VERSION: u32 = 7;
pub const RESTORE_CURSOR_VERSION: u32 = 6;
pub const LIVE_VERSION: u32 = 5;
pub const SUGGESTION_VERSION: u32 = 4;
pub const RESTORE_VERSION: u32 = 3;
pub const OLDEST_VERSION: u32 = 1;
pub const MAX_FRAME: usize = 1 << 20;
pub const MAX_CONTEXT: usize = 2048;
/// Maximum UTF-8 byte length of a complete application identity on the wire.
pub const MAX_APP_BYTES: usize = 256;
pub const MAX_PREEDIT: usize = 4096;
pub const PAGE_SIZE: usize = 9;
// These limits detect a peer that stopped answering. They are not latency
// targets: a reply inside its limit is delivered, however slow. Each outer
// layer waits longer than the layers inside it, with a margin, so a failure
// normally arrives as an explicit reply. Scheduling can still exceed any finite
// limit; recovery must stay correct when an outer limit expires first.
/// All worker calls made for one key, selection, restore or acknowledgement.
pub const WORKER_KEY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(400);
/// Worker calls for session open or close, settings and administration.
/// Input has a shorter limit. Only background history sync can take longer.
pub const WORKER_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1000);
/// A request the engine has not started by now is refused unprocessed. Once the
/// engine has been on the same piece of work for as long, whatever arrives is
/// refused at once. Nobody waits for an acknowledgement, which is never refused
/// for its age.
pub const QUEUE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1100);
/// How long a connection waits for the engine to answer its request.
pub const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1750);
/// A frontend's whole exchange, including fragmented reads and blocked writes.
pub const KEY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2000);
/// A frame that has begun must arrive completely within this time. A
/// connection with no frame in progress has no limit: being idle is healthy.
pub const FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2000);

/// The installer must allow for artifact verification, a 30 s worker startup
/// and dictionary preparation before the first connection can succeed.
pub const ENGINE_STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// Only retry a read-only readiness check. The probe receives the remaining
/// budget so a subprocess cannot extend the wait by its own timeout.
pub fn wait_for_engine<T, E>(
    elapsed: impl Fn() -> std::time::Duration,
    mut pause: impl FnMut(std::time::Duration),
    mut probe: impl FnMut(std::time::Duration) -> Result<T, E>,
) -> Result<T, E> {
    use std::time::Duration;
    let remaining = || ENGINE_STARTUP_TIMEOUT.saturating_sub(elapsed());
    let mut limit = remaining();
    loop {
        let error = match probe(limit) {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let delay = remaining();
        if delay.is_zero() {
            return Err(error);
        }
        pause(delay.min(Duration::from_millis(400)));
        limit = remaining();
        if limit.is_zero() {
            return Err(error);
        }
    }
}
const _: () = assert!(
    WORKER_KEY_TIMEOUT.as_millis() < WORKER_TIMEOUT.as_millis()
        && WORKER_TIMEOUT.as_millis() < QUEUE_TIMEOUT.as_millis()
        && QUEUE_TIMEOUT.as_millis() + WORKER_KEY_TIMEOUT.as_millis() < REQUEST_TIMEOUT.as_millis()
        && REQUEST_TIMEOUT.as_millis() < KEY_TIMEOUT.as_millis()
);
pub const MOD_SHIFT: u32 = 1;
pub const MOD_CONTROL: u32 = 2;
pub const MOD_ALT: u32 = 4;
pub const MOD_META: u32 = 8;

/// A menu can still show its commands if the engine is busy or unreachable.
pub const MENU_STATUS_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

impl RuntimeStatus {
    /// Reads a snapshot over a fresh, peer-verified stream with a menu deadline.
    pub fn query(stream: &mut (impl Read + Write)) -> io::Result<Self> {
        send(
            stream,
            &Request {
                body: Some(request::Body::RuntimeStatus(RuntimeStatusRequest {})),
            },
        )?;
        match receive::<Response, _>(stream)?.body {
            Some(response::Body::RuntimeStatus(status)) => Ok(status),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    pub fn menu_labels(&self) -> [&'static str; 2] {
        let engine = match self.engine_running {
            Some(true) => "変換エンジンの動作：動作中",
            Some(false) => "変換エンジンの動作：停止中",
            None => "変換エンジンの動作：状態不明",
        };
        let ai = match self.ai() {
            AiState::Off => "AI：オフ",
            AiState::Preparing => "AI：準備中",
            AiState::Running => "AI：動作中",
            AiState::Idle => "AI：待機中",
            AiState::Retrying => "AI：再試行待ち",
            AiState::SetupRequired => "AI：要設定",
            AiState::Stopped => "AI：停止中",
            AiState::Unspecified => "AI：状態不明",
        };
        [engine, ai]
    }

    /// Each native menu shows a green indicator beside the components that are running.
    pub fn menu_rows(&self) -> [(&'static str, bool); 2] {
        let [engine, ai] = self.menu_labels();
        [
            (engine, self.engine_running == Some(true)),
            (ai, self.ai() == AiState::Running),
        ]
    }
}

impl SpecialKey {
    pub fn is_page_key(self) -> bool {
        matches!(self, Self::PageUp | Self::PageDown)
    }

    /// Candidate paging and the Japanese keyboard's two conversion keys.
    pub fn is_conversion_key(self) -> bool {
        self.is_page_key() || matches!(self, Self::Henkan | Self::Muhenkan)
    }
}

impl CandidatePage {
    /// Include the final poll just beyond the 700 ms score lifetime.
    pub const REFINEMENT_POLLS: u8 = 24;

    /// One delayed poll starts live conversion. The returned page can arm
    /// bounded model polling even while the candidate list stays hidden.
    pub fn poll_interval_ms(&self) -> Option<u32> {
        if self.live_delay_ms != 0 {
            Some(self.live_delay_ms)
        } else {
            self.refinement_pending.then_some(30)
        }
    }

    /// A suggestion is initially only displayed. Enter still commits the typed reading.
    pub fn highlighted_row(&self) -> Option<u32> {
        if self.suggestion && !self.suggestion_selected {
            return None;
        }
        self.selected
            .checked_sub(self.start)
            .filter(|&row| (row as usize) < self.items.len())
    }

    /// Visible feedback for this list. The footer field on the wire holds the reading.
    pub fn status_line(&self) -> String {
        if self.suggestion {
            return if self.suggestion_selected {
                "サジェスト　Enter で確定".into()
            } else {
                "サジェスト　Tab・↓で選択".into()
            };
        }
        let status = if self.refinement_pending {
            "AI 評価中…"
        } else {
            match self.refinement_outcome() {
                RefinementOutcome::Evaluated => "AI 評価済み",
                RefinementOutcome::Unavailable => "AI 評価できず・通常候補",
                RefinementOutcome::TimedOut => "AI 時間切れ・通常候補",
                RefinementOutcome::SetupRequired => "AI は設定が必要・通常候補",
                RefinementOutcome::Unspecified => "通常候補",
            }
        };
        format!(
            "{} / {}　{}",
            self.selected.saturating_add(1),
            self.total,
            status
        )
    }

    pub fn mark_refinement_timeout(&mut self) {
        self.refinement_pending = false;
        self.refinement_outcome = RefinementOutcome::TimedOut as i32;
    }
}

impl Privacy {
    /// The stricter of the two. What either rules out stays ruled out.
    pub fn stricter(self, other: Self) -> Self {
        let rank = |privacy| match privacy {
            Self::Normal => 0,
            Self::Unknown => 1,
            Self::Private => 2,
            Self::Password => 3,
        };
        if rank(other) > rank(self) {
            other
        } else {
            self
        }
    }
}

/// Known applications learn by default, unless explicitly excluded. An absent
/// or malformed identity never upgrades an unknown input context to normal.
pub fn learning_app_allowed(app: &str, excluded: &[String]) -> bool {
    !app.is_empty()
        && app.len() <= MAX_APP_BYTES
        && app.trim() == app
        && !app.chars().any(char::is_control)
        && !learning_app_excluded(app, excluded)
}
/// Whether one of the exclusions names this application. On Windows, where an
/// application is the path of its program, an exclusion outlives an update
/// that moves the program; see `app::names`. An application whose name cannot
/// be told may be any of them.
pub fn learning_app_excluded(app: &str, excluded: &[String]) -> bool {
    if app.is_empty() {
        return !excluded.is_empty();
    }
    #[cfg(windows)]
    let names = app::names;
    #[cfg(not(windows))]
    let names = |entry: &str, app: &str| entry == app;
    excluded.iter().any(|entry| names(entry, app))
}

impl Hello {
    /// Input clients offer the full supported range on every connection.
    /// A replacement engine may predate live previews or even restore.
    pub fn for_input() -> Self {
        Self {
            min_version: OLDEST_VERSION,
            max_version: CURRENT_VERSION,
            management_only: false,
        }
    }
}

pub fn negotiate(hello: &Hello) -> Option<u32> {
    let low = hello.min_version.max(OLDEST_VERSION);
    let high = hello.max_version.min(CURRENT_VERSION);
    (low <= high).then_some(high)
}
pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<Vec<u8>> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    read_body(reader, header)
}
fn read_body(reader: &mut impl Read, header: [u8; 4]) -> io::Result<Vec<u8>> {
    let len = u32::from_le_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    Ok(body)
}
pub fn write_frame<W: Write>(writer: &mut W, body: &[u8]) -> io::Result<()> {
    if body.is_empty() || body.len() > MAX_FRAME {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    writer.write_all(&(body.len() as u32).to_le_bytes())?;
    writer.write_all(body)?;
    writer.flush()
}
pub fn receive<M: Message + Default, R: Read>(reader: &mut R) -> io::Result<M> {
    decode(&read_frame(reader)?)
}
pub fn decode<M: Message + Default>(frame: &[u8]) -> io::Result<M> {
    M::decode(frame).map_err(|_| io::ErrorKind::InvalidData.into())
}
/// Reads one frame from a long-lived connection. `Ok(None)` is an orderly
/// close between frames. `started` runs once the first byte arrived and must
/// bound the rest of the frame; before that the caller's reader may wait
/// without limit, because a quiet peer is not a failed one.
pub fn read_idle_frame<R: Read>(
    reader: &mut R,
    started: impl FnOnce(&mut R) -> io::Result<()>,
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    let received = loop {
        match reader.read(&mut header) {
            Ok(0) => return Ok(None),
            Ok(n) => break n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    };
    started(reader)?;
    if received < header.len() {
        reader.read_exact(&mut header[received..])?;
    }
    read_body(reader, header).map(Some)
}
pub fn send<M: Message, W: Write>(writer: &mut W, message: &M) -> io::Result<()> {
    write_frame(writer, &message.encode_to_vec())
}
/// A name of fixed length for something that is not told itself, such as a
/// user or a path (FNV-1a). It tells two apart; it does not protect either.
pub(crate) fn fingerprint(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}
pub fn utf16_len(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}
pub fn scalar_to_utf16(s: &str, scalar: usize) -> u32 {
    s.chars().take(scalar).map(char::len_utf16).sum::<usize>() as u32
}
/// Reject offsets past the end or between a surrogate pair.
pub fn utf16_to_scalar(s: &str, mut offset: u32) -> Option<u32> {
    let mut chars = s.chars();
    let mut position = 0;
    while offset > 0 {
        offset = offset.checked_sub(chars.next()?.len_utf16() as u32)?;
        position += 1;
    }
    Some(position)
}
impl Preedit {
    /// A converted segment has a caret in its spelling, not in its reading.
    pub fn reading_cursor(&self) -> Option<u32> {
        self.segments
            .iter()
            .all(|segment| !segment.focused && segment.value == segment.reading)
            .then_some(self.cursor_utf16)
    }

    pub fn matches_reading(&self, expected: &str, cursor_utf16: u32) -> bool {
        self.reading_cursor() == Some(cursor_utf16) && reading(self) == expected
    }
}
pub fn reading(preedit: &Preedit) -> String {
    preedit
        .segments
        .iter()
        .map(|s| s.reading.as_str())
        .collect()
}
pub fn surface(preedit: &Preedit) -> String {
    preedit.segments.iter().map(|s| s.value.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_running_components_have_a_menu_indicator() {
        for engine_running in [None, Some(false), Some(true)] {
            for ai in [
                AiState::Running,
                AiState::Idle,
                AiState::Off,
                AiState::Preparing,
                AiState::Retrying,
                AiState::SetupRequired,
                AiState::Stopped,
                AiState::Unspecified,
            ] {
                let status = RuntimeStatus {
                    engine_running,
                    ai: ai as i32,
                };
                let [engine_row, ai_row] = status.menu_rows();
                assert_eq!(engine_row.1, engine_running == Some(true));
                assert_eq!(ai_row.1, ai == AiState::Running);
                for (label, marked) in [engine_row, ai_row] {
                    assert_eq!(label.ends_with("：動作中"), marked);
                }
            }
        }
    }
    #[test]
    fn halfwidth_kana_do_not_start_composition() {
        for kana in 'ｦ'..='ﾟ' {
            assert!(!frontend::starts_composition(&Key {
                text: kana.to_string(),
                ..Default::default()
            }));
        }
    }
    #[test]
    fn fragmented_truncated_and_oversized_frames() {
        let mut data = Vec::new();
        write_frame(&mut data, b"abc").unwrap();
        assert_eq!(read_frame(&mut data.as_slice()).unwrap(), b"abc");
        assert!(read_frame(&mut &data[..6]).is_err());
        assert!(read_frame(&mut &(MAX_FRAME as u32 + 1).to_le_bytes()[..]).is_err());
        assert!(read_frame(&mut &[0, 0, 0, 0][..]).is_err());
    }
    #[test]
    fn utf16_positions_are_not_utf8_or_scalar_offsets() {
        assert_eq!(scalar_to_utf16("あ😀い", 2), 3);
        assert_eq!(utf16_len("あ😀い"), 4);
        assert_eq!(utf16_to_scalar("あ😀い", 0), Some(0));
        assert_eq!(utf16_to_scalar("あ😀い", 2), None);
        assert_eq!(utf16_to_scalar("あ😀い", 3), Some(2));
        assert_eq!(utf16_to_scalar("あ😀い", 4), Some(3));
        assert_eq!(utf16_to_scalar("あ😀い", 5), None);
    }
    #[test]
    fn accepts_previous_protocol_rejects_disjoint_ranges() {
        let input = Hello::for_input();
        assert!(!input.management_only);
        assert_eq!(input.min_version, 1);
        assert_eq!(negotiate(&input), Some(CURRENT_VERSION));
        let offer = |min_version, max_version| {
            negotiate(&Hello {
                min_version,
                max_version,
                ..Default::default()
            })
        };
        assert_eq!(offer(1, 1), Some(1));
        // A peer from before `RestoreRequest` keeps its own version.
        assert_eq!(offer(1, 2), Some(2));
        assert_eq!(offer(1, 3), Some(RESTORE_VERSION));
        assert_eq!(offer(1, 4), Some(SUGGESTION_VERSION));
        assert_eq!(offer(1, 5), Some(LIVE_VERSION));
        assert_eq!(offer(1, 6), Some(RESTORE_CURSOR_VERSION));
        assert_eq!(offer(1, 7), Some(CONVERSION_KEYS_VERSION));
        assert_eq!(offer(1, 8), Some(SELECT_PRIVACY_VERSION));
        assert_eq!(offer(2, 9), Some(CURRENT_VERSION));
        assert_eq!(offer(CURRENT_VERSION + 1, CURRENT_VERSION + 2), None);
        assert_eq!(offer(2, 1), None);
    }
    #[test]
    fn suggestions_distinguish_an_unselected_list_from_the_first_highlight() {
        let mut page = CandidatePage {
            items: vec![CandidateItem::default(); 2],
            total: 2,
            ..Default::default()
        };
        let old_page = page.encode_to_vec();
        assert_eq!(
            CandidatePage::decode(old_page.as_slice())
                .unwrap()
                .highlighted_row(),
            Some(0)
        );
        assert!(page.status_line().contains("通常候補"));
        page.suggestion = true;
        assert_eq!(page.highlighted_row(), None);
        assert!(page.status_line().contains("Tab"));
        page.suggestion_selected = true;
        assert_eq!(page.highlighted_row(), Some(0));
        assert!(page.status_line().contains("Enter"));
        let bytes = page.encode_to_vec();
        assert!(bytes.ends_with(&[0x50, 1, 0x58, 1]));
        assert_eq!(CandidatePage::decode(bytes.as_slice()).unwrap(), page);
    }
    #[test]
    fn restore_request_has_a_stable_wire_form() {
        let request = Request {
            body: Some(request::Body::Restore(RestoreRequest {
                revision: Some(Revision {
                    connection: 5,
                    context: 1,
                    composition: 0,
                }),
                event_seq: 1,
                reading: "か".into(),
                cursor_utf16: None,
                context: Some(Context {
                    privacy: Privacy::Private as i32,
                    ..Default::default()
                }),
            })),
        };
        let bytes = request.encode_to_vec();
        // Field 9 of the request, then revision, sequence, reading, context.
        assert_eq!(
            bytes,
            [
                0x4a, 0x11, 0x0a, 0x04, 0x08, 0x05, 0x10, 0x01, 0x10, 0x01, 0x1a, 0x03, 0xe3, 0x81,
                0x8b, 0x22, 0x02, 0x08, 0x02
            ]
        );
        assert_eq!(Request::decode(bytes.as_slice()).unwrap(), request);
        // The first position must not disappear as a protobuf default.
        let mut at_start = request;
        let Some(request::Body::Restore(restore)) = &mut at_start.body else {
            unreachable!()
        };
        restore.cursor_utf16 = Some(0);
        let bytes = at_start.encode_to_vec();
        assert!(bytes.ends_with(&[0x28, 0]));
        assert_eq!(Request::decode(bytes.as_slice()).unwrap(), at_start);
        // Earlier requests keep their field numbers.
        let key = Request {
            body: Some(request::Body::Key(KeyRequest::default())),
        };
        assert_eq!(key.encode_to_vec(), [0x12, 0x00]);
        let poll = Request {
            body: Some(request::Body::Poll(CandidatePoll::default())),
        };
        assert_eq!(poll.encode_to_vec(), [0x42, 0x00]);
    }
    #[test]
    fn a_peer_without_restore_reads_it_as_an_empty_request() {
        // Version 2 decoders skip the unknown field; the engine then answers
        // a request without a body as invalid instead of misreading it.
        #[derive(Clone, PartialEq, prost::Message)]
        struct VersionTwo {
            #[prost(message, optional, tag = "2")]
            key: Option<KeyRequest>,
            #[prost(message, optional, tag = "8")]
            poll: Option<CandidatePoll>,
        }
        let request = Request {
            body: Some(request::Body::Restore(RestoreRequest {
                reading: "か".into(),
                ..Default::default()
            })),
        };
        let old = VersionTwo::decode(request.encode_to_vec().as_slice()).unwrap();
        assert_eq!(old, VersionTwo::default());
    }
    #[test]
    fn idle_read_starts_the_deadline_before_completing_a_split_header() {
        struct Fragmented<'a> {
            data: &'a [u8],
            first: usize,
            calls: usize,
        }
        impl Read for Fragmented<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.calls += 1;
                match self.calls {
                    1 => Err(io::ErrorKind::Interrupted.into()),
                    2 => {
                        let n = self.first.min(buf.len());
                        self.data.read(&mut buf[..n])
                    }
                    _ => self.data.read(buf),
                }
            }
        }
        let mut data = vec![];
        write_frame(&mut data, b"abc").unwrap();
        write_frame(&mut data, b"next").unwrap();
        for first in 1..=4 {
            let mut reader = Fragmented {
                data: &data,
                first,
                calls: 0,
            };
            let body = read_idle_frame(&mut reader, |r| {
                assert_eq!(r.calls, 2);
                assert_eq!(r.data.len(), data.len() - first);
                Ok(())
            })
            .unwrap()
            .unwrap();
            assert_eq!(body, b"abc");
            assert_eq!(reader.calls, if first == 4 { 3 } else { 4 });
            assert_eq!(read_frame(&mut reader).unwrap(), b"next");
        }
        for end in 1..7 {
            let error = read_idle_frame(&mut &data[..end], |_| Ok(())).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        }
        for invalid in [0, MAX_FRAME as u32 + 1] {
            let error =
                read_idle_frame(&mut invalid.to_le_bytes().as_slice(), |_| Ok(())).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn idle_frames_report_an_orderly_close_and_bound_the_rest() {
        let mut data = Vec::new();
        write_frame(&mut data, b"abc").unwrap();
        let mut reader = data.as_slice();
        let mut started = 0;
        let frame = read_idle_frame(&mut reader, |_| {
            started += 1;
            Ok(())
        });
        assert_eq!(frame.unwrap().unwrap(), b"abc");
        assert!(
            read_idle_frame(&mut reader, |_| unreachable!())
                .unwrap()
                .is_none()
        );
        assert_eq!(started, 1);
        let refused = read_idle_frame(
            &mut data.as_slice(),
            |_| Err(io::ErrorKind::TimedOut.into()),
        );
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
#[cfg(target_os = "macos")]
pub mod settings_log;
