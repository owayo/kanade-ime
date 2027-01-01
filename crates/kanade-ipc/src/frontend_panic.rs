//! What the Windows input DLL tells the engine after it caught a panic.
//!
//! The DLL runs inside applications and keeps no log of its own. Once it has
//! given up what it was doing, it sends one report on a connection of its
//! own, and the engine may record it.
//!
//! A report is numbers: the version of the DLL, and the place that the
//! compiler recorded for the panic, as a position in the list below and a
//! line. No field takes text, so neither the message of a panic nor anything
//! typed can be sent. The engine cannot check what it is told, since every
//! application of the user may connect. It takes a place only if this very
//! version can have a line there.
use crate::{FrontendPanic, Request, Response, receive, request, response, send};
use std::io::{self, Read, Write};

/// The source files of the input DLL. A position in this list means the same
/// file to both sides only if both are of the same version.
pub const FILES: &[&str] = &[
    "kanade-tip/src/lib.rs",
    "kanade-tip/src/native.rs",
    "kanade-tip/src/native/attributes.rs",
    "kanade-tip/src/native/candidates.rs",
    "kanade-tip/src/native/entry.rs",
    "kanade-tip/src/native/input_mode.rs",
    "kanade-tip/src/native/language_bar.rs",
    "kanade-tip/src/native/mode_hint.rs",
    "kanade-tip/src/native/mode_icon.rs",
    "kanade-tip/src/native/programs.rs",
    "kanade-tip/src/native/registration.rs",
    "kanade-tip/src/native/uiless.rs",
    "kanade-ipc/src/app.rs",
    "kanade-ipc/src/diagnostics.rs",
    "kanade-ipc/src/frontend.rs",
    "kanade-ipc/src/frontend_panic.rs",
    "kanade-ipc/src/generated/kanade.rs",
    "kanade-ipc/src/lib.rs",
    "kanade-ipc/src/lock_file.rs",
    "kanade-ipc/src/windows.rs",
];

/// No file in the list has more lines.
pub const MAX_LINE: u32 = 10_000;

const fn number(digits: &str) -> u32 {
    let digits = digits.as_bytes();
    let (mut value, mut index) = (0, 0);
    while index < digits.len() {
        value = value * 10 + (digits[index] - b'0') as u32;
        index += 1;
    }
    value
}
const VERSION: [u32; 3] = [
    number(env!("CARGO_PKG_VERSION_MAJOR")),
    number(env!("CARGO_PKG_VERSION_MINOR")),
    number(env!("CARGO_PKG_VERSION_PATCH")),
];
const _: () = assert!(VERSION[0] < 1 << 8 && VERSION[1] < 1 << 8 && VERSION[2] < 1 << 16);
/// The version of this build as one number.
const BUILD: u32 = VERSION[0] << 24 | VERSION[1] << 16 | VERSION[2];

/// A line of the source of the input DLL.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Place {
    file: &'static str,
    line: u32,
}

impl Place {
    /// Where a panic started, if that is in a file of the list. The panic
    /// hook calls this: it allocates nothing.
    pub fn of(location: &std::panic::Location<'_>) -> Option<Self> {
        Self::named(location.file(), location.line())
    }
    fn named(path: &str, line: u32) -> Option<Self> {
        let file = FILES.iter().find(|file| ends_in(path, file))?;
        Some(Self { file, line })
    }
    pub fn file(&self) -> &'static str {
        self.file
    }
    pub fn line(&self) -> u32 {
        self.line
    }
}

/// Whether `path`, as the compiler wrote it on any system, ends in `file`.
fn ends_in(path: &str, file: &str) -> bool {
    let (path, file) = (path.as_bytes(), file.as_bytes());
    let separator = |byte: &u8| matches!(byte, b'/' | b'\\');
    let Some((folder, tail)) = path
        .len()
        .checked_sub(file.len())
        .map(|start| path.split_at(start))
    else {
        return false;
    };
    folder.last().is_none_or(separator)
        && tail
            .iter()
            .zip(file)
            .all(|(a, b)| a == b || (separator(a) && separator(b)))
}

impl FrontendPanic {
    /// The report of this build. Without a place it says that a panic was
    /// caught and no more.
    pub fn at(place: Option<Place>) -> Self {
        let (file, line) = place
            .and_then(|place| {
                let position = FILES.iter().position(|file| *file == place.file)?;
                Some((position as u32 + 1, place.line))
            })
            .unwrap_or_default();
        Self {
            build: BUILD,
            file,
            line,
        }
    }

    /// The place, if the numbers name a line that this version can have.
    pub fn place(&self) -> Option<Place> {
        if self.build != BUILD || !(1..=MAX_LINE).contains(&self.line) {
            return None;
        }
        let position = self.file.checked_sub(1)?;
        Some(Place {
            file: FILES.get(position as usize)?,
            line: self.line,
        })
    }

    /// Reports over a fresh, peer-verified stream. An engine from before this
    /// request reads one without a body and closes the connection. Waits for
    /// the answer: a connection that is gone before the engine has accepted
    /// it is not read.
    pub fn report(&self, stream: &mut (impl Read + Write)) -> io::Result<()> {
        let body = Some(request::Body::FrontendPanic(*self));
        send(stream, &Request { body })?;
        match receive::<Response, _>(stream)?.body {
            Some(response::Body::Ack(true)) => Ok(()),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[test]
    fn a_place_is_found_by_the_end_of_the_path_that_the_compiler_wrote() {
        for path in [
            r"crates\kanade-tip\src\native\candidates.rs",
            "crates/kanade-tip/src/native/candidates.rs",
            r"D:\a\checkout\crates\kanade-tip\src\native\candidates.rs",
            "kanade-tip/src/native/candidates.rs",
        ] {
            let place = Place::named(path, 7).unwrap();
            assert_eq!(place.file(), "kanade-tip/src/native/candidates.rs");
            assert_eq!(place.line(), 7);
        }
        for path in [
            "/rustc/0/library/core/src/cell.rs",
            "crates/not-kanade-tip/src/native.rs",
            "src/native.rs",
            "crates/kanade-tip/src/native.rs.bak",
            "",
        ] {
            assert_eq!(Place::named(path, 7), None, "{path}");
        }
        let here = Place::of(std::panic::Location::caller()).unwrap();
        assert_eq!(here.file(), "kanade-ipc/src/frontend_panic.rs");
    }

    #[test]
    fn every_listed_file_survives_the_way_to_the_engine() {
        for file in FILES {
            let place = Place::named(file, 12).unwrap();
            let report = FrontendPanic::at(Some(place));
            let read = FrontendPanic::decode(report.encode_to_vec().as_slice()).unwrap();
            assert_eq!(read.place(), Some(place));
        }
        assert_eq!(FrontendPanic::at(None).place(), None);
    }

    #[test]
    fn only_a_line_that_this_version_can_have_is_taken() {
        let good = FrontendPanic::at(Place::named(FILES[1], 1));
        assert!(good.place().is_some());
        for bad in [
            FrontendPanic { file: 0, ..good },
            FrontendPanic {
                file: FILES.len() as u32 + 1,
                ..good
            },
            FrontendPanic {
                file: u32::MAX,
                ..good
            },
            FrontendPanic { line: 0, ..good },
            FrontendPanic {
                line: MAX_LINE + 1,
                ..good
            },
            FrontendPanic {
                build: good.build + 1,
                ..good
            },
            FrontendPanic { build: 0, ..good },
        ] {
            assert_eq!(bad.place(), None, "{bad:?}");
        }
        let last = FrontendPanic {
            line: MAX_LINE,
            ..good
        };
        assert!(last.place().is_some());
    }

    #[test]
    fn an_engine_from_before_the_request_reads_it_as_an_empty_one() {
        // It closes such a connection before it opens a session.
        #[derive(Clone, PartialEq, prost::Message)]
        struct Before {
            #[prost(message, optional, tag = "1")]
            hello: Option<crate::Hello>,
            #[prost(message, optional, tag = "10")]
            runtime_status: Option<crate::RuntimeStatusRequest>,
        }
        let request = Request {
            body: Some(request::Body::FrontendPanic(FrontendPanic {
                build: 1,
                file: 2,
                line: 3,
            })),
        };
        let bytes = request.encode_to_vec();
        // Field 11 of the request, then the three numbers.
        assert_eq!(bytes, [0x5a, 0x06, 0x08, 0x01, 0x10, 0x02, 0x18, 0x03]);
        assert_eq!(Before::decode(bytes.as_slice()).unwrap(), Before::default());
    }

    #[test]
    fn a_report_is_one_exchange() {
        struct Peer {
            sent: Vec<u8>,
            answer: io::Cursor<Vec<u8>>,
        }
        impl Read for Peer {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.answer.read(buffer)
            }
        }
        impl Write for Peer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.sent.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        for (body, taken) in [
            (Some(response::Body::Ack(true)), true),
            (Some(response::Body::Ack(false)), false),
            (None, false),
        ] {
            let mut answer = Vec::new();
            send(&mut answer, &Response { body }).unwrap_or_default();
            let mut peer = Peer {
                sent: Vec::new(),
                answer: io::Cursor::new(answer),
            };
            let report = FrontendPanic::at(Place::named(FILES[0], 5));
            assert_eq!(report.report(&mut peer).is_ok(), taken);
            let sent: Request = receive(&mut peer.sent.as_slice()).unwrap();
            assert_eq!(sent.body, Some(request::Body::FrontendPanic(report)));
        }
    }
}
