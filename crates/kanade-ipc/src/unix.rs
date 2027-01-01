use crate::diagnostics::Reason;
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        io::AsRawFd,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub fn socket_path() -> io::Result<PathBuf> {
    let tmp = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = tmp.join("kanade-ime");
    if dir.as_os_str().as_bytes().len() + 12 > 103 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(dir.join("engine.sock"))
}
pub fn secure_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(0o700).create(path)?;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}
pub fn verify_peer(stream: &UnixStream) -> io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    {
        let mut uid = 0;
        let mut gid = 0;
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if uid != unsafe { libc::geteuid() } {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    #[cfg(target_os = "macos")]
    signature::verify(stream)?;
    #[cfg(target_os = "linux")]
    {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if cred.uid != unsafe { libc::geteuid() } {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}
#[cfg(target_os = "macos")]
mod signature;

/// Why `Listener::accept` returned no connection.
#[derive(Debug)]
pub enum Refusal {
    /// This peer only: it left before it was accepted. The listener is
    /// unaffected.
    Peer(io::Error),
    /// No connection could be taken. Nobody can connect until a later call
    /// succeeds.
    Listener(io::Error),
    /// The path leads nowhere, or to something else. Nobody will connect to
    /// this listener again.
    Lost(Reason),
}
/// The socket the engine is reached by. Peers find it by its path, and that
/// can go away while the socket stays open: it lies among temporary files,
/// which are cleaned up. The system reports nothing then. Connections that
/// exist go on, and every new one fails.
pub struct Listener {
    socket: UnixListener,
    path: PathBuf,
    /// The device and the inode that the path led to when the socket was made.
    identity: (u64, u64),
    /// How long no peer may arrive before the path is looked at.
    quiet: Duration,
    /// An open file in reserve. It is closed with each refusal: a process that
    /// may open no more files can take no connection, and could not open its
    /// log to record that either.
    spare: Option<fs::File>,
}
impl Listener {
    pub fn bind(path: &Path) -> io::Result<Self> {
        let socket = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        // A peer can leave between its arrival and its acceptance, and a call
        // that then waited for the next one would not look at the path again.
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            path: path.to_owned(),
            identity: identity(path)?,
            quiet: Duration::from_secs(5),
            spare: None,
        })
    }
    /// Waits for the next peer. A refusal other than `Lost` never ends the
    /// listener: call again.
    ///
    /// A peer that arrives came by the path, so the path is looked at only
    /// while none does. That is asked of the path and not of the time that has
    /// passed: a machine that wakes up finds the socket where it was.
    pub fn accept(&mut self) -> Result<UnixStream, Refusal> {
        if self.spare.is_none() {
            self.spare = fs::File::open("/dev/null").ok();
        }
        self.next_peer().inspect_err(|_| self.spare = None)
    }
    fn next_peer(&self) -> Result<UnixStream, Refusal> {
        while !self.arrived().map_err(Refusal::Listener)? {
            // A failure to look is no answer yet, so it is asked twice.
            if self.found().is_some() {
                std::thread::sleep(self.quiet / 5);
                if let Some(reason) = self.found() {
                    return Err(Refusal::Lost(reason));
                }
            }
        }
        match self.socket.accept() {
            Ok((stream, _)) => {
                // macOS hands the mode of the listener on to the connection.
                stream.set_nonblocking(false).map_err(Refusal::Peer)?;
                Ok(stream)
            }
            Err(error) => Err(match error.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionAborted => {
                    Refusal::Peer(error)
                }
                _ => Refusal::Listener(error),
            }),
        }
    }
    /// Whether a peer arrived within the time that none may.
    fn arrived(&self) -> io::Result<bool> {
        let mut socket = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let limit = self.quiet.as_millis() as i32;
        if unsafe { libc::poll(&mut socket, 1, limit) } >= 0 {
            return Ok(socket.revents != 0);
        }
        match io::Error::last_os_error() {
            error if error.kind() == io::ErrorKind::Interrupted => Ok(false),
            error => Err(error),
        }
    }
    /// What the path leads to if not to this socket.
    fn found(&self) -> Option<Reason> {
        match identity(&self.path) {
            Ok(found) => (found != self.identity).then_some(Reason::Replaced),
            Err(error) => Some(Reason::of(&error)),
        }
    }
}
fn identity(path: &Path) -> io::Result<(u64, u64)> {
    let found = fs::metadata(path)?;
    Ok((found.dev(), found.ino()))
}

/// Server side of a long-lived connection: waits without limit for a frame to
/// begin, then requires the whole frame within `limit`. A stalled or
/// fragmented frame is therefore bounded while an idle connection is kept.
pub fn read_idle_frame(stream: &UnixStream, limit: Duration) -> io::Result<Option<Vec<u8>>> {
    struct Bounded<'a> {
        stream: &'a UnixStream,
        deadline: Option<Instant>,
    }
    impl Read for Bounded<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let left = match self.deadline {
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    Some(left)
                }
                None => None,
            };
            let timeout = self.stream.set_read_timeout(left);
            // On macOS a peer that closed just after sending its ACK can
            // leave bytes to read but make SO_RCVTIMEO fail with EINVAL.
            // Drain only bytes already available, never a blocking read
            // with a stale timeout. A partial frame still ends in EOF.
            #[cfg(target_os = "macos")]
            if let Err(error) = &timeout
                && error.raw_os_error() == Some(libc::EINVAL)
            {
                // SAFETY: the stream and the entire writable slice stay
                // borrowed for the duration of this call.
                let read = unsafe {
                    libc::recv(
                        self.stream.as_raw_fd(),
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if read >= 0 {
                    return Ok(read as usize);
                }
                return Err(io::Error::last_os_error());
            }
            timeout?;
            self.stream.read(buffer).map_err(|error| {
                if error.kind() == io::ErrorKind::WouldBlock {
                    io::ErrorKind::TimedOut.into()
                } else {
                    error
                }
            })
        }
    }
    let mut reader = Bounded {
        stream,
        deadline: None,
    };
    crate::read_idle_frame(&mut reader, |reader| {
        reader.deadline = Some(Instant::now() + limit);
        Ok(())
    })
}

/// A whole-exchange deadline, including fragmented reads and blocked writes.
pub struct DeadlineStream {
    stream: UnixStream,
    deadline: Instant,
}
impl DeadlineStream {
    pub fn connect(path: &Path, timeout: Duration) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        verify_peer(&stream)?;
        Self::new(stream, timeout)
    }
    pub fn new(stream: UnixStream, timeout: Duration) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            deadline: Instant::now() + timeout,
        })
    }
    pub fn begin(&mut self, timeout: Duration) {
        self.deadline = Instant::now() + timeout;
    }
    /// Whether the peer still holds its end. Reads nothing and never blocks.
    /// Unread bytes outside an exchange are not a reply to anything, so they
    /// count as a broken connection too.
    pub fn peer_open(&self) -> bool {
        let mut byte = 0u8;
        let read = unsafe {
            libc::recv(
                self.stream.as_raw_fd(),
                (&raw mut byte).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        read < 0
            && matches!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            )
    }
    fn wait(&self, events: i16) -> io::Result<()> {
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let mut fds = libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events,
                revents: 0,
            };
            let ms = left.as_millis().saturating_add(1).min(i32::MAX as u128) as i32;
            let rc = unsafe { libc::poll(&mut fds, 1, ms) };
            if rc > 0 {
                return Ok(());
            }
            if rc == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}
impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            self.wait(libc::POLLIN)?;
            match self.stream.read(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                other => return other,
            }
        }
    }
}
impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            self.wait(libc::POLLOUT)?;
            match self.stream.write(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                other => return other,
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closing_after_a_one_way_message_keeps_complete_frames_only() {
        let limit = Duration::from_secs(1);
        for partial in [false, true] {
            let (server, mut client) = UnixStream::pair().unwrap();
            crate::write_frame(&mut client, b"ack").unwrap();
            if partial {
                client.write_all(&[3, 0, 0, 0, b'a']).unwrap();
            }
            drop(client);

            assert_eq!(read_idle_frame(&server, limit).unwrap().unwrap(), b"ack");
            let next = read_idle_frame(&server, limit);
            if partial {
                assert_eq!(next.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            } else {
                assert!(next.unwrap().is_none());
            }
        }
    }

    #[test]
    fn an_idle_connection_outlives_the_frame_limit() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let limit = Duration::from_millis(40);
        let writer = std::thread::spawn(move || {
            // Quiet for several frame limits, then one whole frame.
            std::thread::sleep(limit * 5);
            crate::write_frame(&mut client, b"key").unwrap();
            client
        });
        let started = Instant::now();
        assert_eq!(read_idle_frame(&server, limit).unwrap().unwrap(), b"key");
        assert!(started.elapsed() >= limit * 5);
        // A second quiet period on the same connection, then an orderly close.
        let client = writer.join().unwrap();
        let closer = std::thread::spawn(move || {
            std::thread::sleep(limit * 3);
            drop(client);
        });
        assert!(read_idle_frame(&server, limit).unwrap().is_none());
        closer.join().unwrap();
    }
    #[test]
    fn a_frame_that_stalls_after_it_began_is_bounded() {
        let limit = Duration::from_millis(40);
        for sent in [&[3u8][..], &[3, 0, 0, 0][..], &[3, 0, 0, 0, b'k'][..]] {
            let (server, mut client) = UnixStream::pair().unwrap();
            client.write_all(sent).unwrap();
            let started = Instant::now();
            assert_eq!(
                read_idle_frame(&server, limit).unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
            assert!(started.elapsed() < limit * 5);
        }
    }
    #[test]
    fn a_trickled_frame_cannot_extend_its_own_limit() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let limit = Duration::from_millis(60);
        let writer = std::thread::spawn(move || {
            // Each byte arrives inside the limit; the frame as a whole does not.
            for byte in [8u8, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8] {
                if client.write_all(&[byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        });
        let started = Instant::now();
        assert_eq!(
            read_idle_frame(&server, limit).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(started.elapsed() < Duration::from_millis(250));
        drop(server);
        writer.join().unwrap();
    }
    #[test]
    fn malformed_frames_end_the_connection_at_once() {
        for header in [[0u8; 4], ((crate::MAX_FRAME as u32) + 1).to_le_bytes()] {
            let (server, mut client) = UnixStream::pair().unwrap();
            client.write_all(&header).unwrap();
            assert_eq!(
                read_idle_frame(&server, Duration::from_secs(5))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
    }
    /// A listener that looks at its path every few milliseconds, in a folder
    /// that the caller removes.
    fn listener(name: &str) -> (Listener, PathBuf) {
        let folder = std::env::temp_dir().join(format!("kanade-{name}-{}", std::process::id()));
        secure_directory(&folder).unwrap();
        let path = folder.join("engine.sock");
        let mut listener = Listener::bind(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
        listener.quiet = Duration::from_millis(20);
        (listener, path)
    }
    #[test]
    fn a_listener_whose_path_is_there_waits_on_and_gives_an_ordinary_connection() {
        let (mut listener, path) = listener("waits");
        let peer = std::thread::spawn({
            let (path, quiet) = (path.clone(), listener.quiet);
            move || {
                // Nobody comes while the path is looked at many times.
                std::thread::sleep(quiet * 10);
                let mut stream = UnixStream::connect(path).unwrap();
                std::thread::sleep(quiet);
                stream.write_all(b"x").unwrap();
                stream
            }
        });
        let mut stream = listener.accept().unwrap();
        // A read waits for what the peer sends, as on any other connection.
        stream.read_exact(&mut [0]).unwrap();
        drop(peer.join().unwrap());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn a_listener_notices_that_its_path_is_gone_or_leads_elsewhere() {
        let (mut listener, path) = listener("gone");
        // The same socket by another way is still this listener's.
        let moved = path.with_file_name("moved.sock");
        fs::rename(&path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &path).unwrap();
        assert!(listener.found().is_none());
        drop(UnixStream::connect(&path).unwrap());
        listener.accept().unwrap();
        // Another engine's socket took its place. It is made while this one
        // exists, so the two have different numbers.
        let other = path.with_file_name("other.sock");
        let _other = UnixListener::bind(&other).unwrap();
        fs::rename(&other, &path).unwrap();
        assert!(matches!(
            listener.accept(),
            Err(Refusal::Lost(Reason::Replaced))
        ));
        fs::remove_file(&path).unwrap();
        assert!(matches!(
            listener.accept(),
            Err(Refusal::Lost(Reason::NotFound))
        ));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
        assert!(matches!(
            listener.accept(),
            Err(Refusal::Lost(Reason::NotFound))
        ));
    }
    #[test]
    fn a_closed_peer_is_noticed_without_sending() {
        let (a, b) = UnixStream::pair().unwrap();
        let io = DeadlineStream::new(a, Duration::from_secs(1)).unwrap();
        assert!(io.peer_open());
        assert!(io.peer_open());
        drop(b);
        // Closing the other descriptor need not make EOF visible immediately.
        // Wait for readiness without sending or consuming anything.
        io.wait(libc::POLLIN).unwrap();
        assert!(!io.peer_open());
    }
    #[test]
    fn stalled_peer_has_a_deadline() {
        let (a, _b) = UnixStream::pair().unwrap();
        let mut io = DeadlineStream::new(a, Duration::from_millis(5)).unwrap();
        assert_eq!(
            io.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
