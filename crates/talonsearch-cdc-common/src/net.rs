//! The connection to a database, with or without TLS, and when to make it again.

use crate::{build_tls_config, SslMode};
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};
use std::io::{self, BufRead as _, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

const READ_BUFFER: usize = 64 * 1024;
/// The first wait before connecting again. Each one after it is twice as long.
const FIRST_WAIT_MS: u64 = if cfg!(test) { 1 } else { 500 };
/// A stream that lasts this long is worth connecting for again.
const STEADY: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 5_000 });

#[derive(Debug)]
enum Transport {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

/// A connection with buffered reads. Writes go out at once.
#[derive(Debug)]
pub struct DbStream(BufReader<Transport>);

impl DbStream {
    pub fn plain(tcp: TcpStream) -> Self {
        Self(BufReader::with_capacity(READ_BUFFER, Transport::Plain(tcp)))
    }

    /// Starts TLS on a connection whose server has agreed to it. Drops what is still in the read
    /// buffer, as nobody vouches for it.
    pub fn start_tls(
        self,
        host: &str,
        ssl_mode: SslMode,
        root_cert: Option<&Path>,
    ) -> io::Result<Self> {
        let tcp = match self.0.into_inner() {
            Transport::Plain(tcp) => tcp,
            Transport::Tls(_) => return Err(io::Error::other("the connection has TLS already")),
        };
        let config = build_tls_config(ssl_mode, root_cert)?;
        let name = ServerName::try_from(host.to_owned()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("invalid TLS host {host}"))
        })?;
        let conn = ClientConnection::new(config, name).map_err(io::Error::other)?;
        let tls = Transport::Tls(Box::new(StreamOwned::new(conn, tcp)));
        Ok(Self(BufReader::with_capacity(READ_BUFFER, tls)))
    }

    /// Whether something can be read within `wait`, which the end of the connection counts as.
    /// Afterwards a read waits for `timeout` again.
    pub fn is_ready_within(&mut self, wait: Duration, timeout: Duration) -> io::Result<bool> {
        if !self.0.buffer().is_empty() {
            return Ok(true);
        }
        self.set_read_timeout(Some(wait))?;
        let is_ready = match self.0.fill_buf() {
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                false
            }
            read => read.map(|_| true)?,
        };
        self.set_read_timeout(Some(timeout))?;
        Ok(is_ready)
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self.0.get_ref() {
            Transport::Plain(s) => s.set_read_timeout(timeout),
            Transport::Tls(s) => s.get_ref().set_read_timeout(timeout),
        }
    }
}

impl Read for DbStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for DbStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.get_mut() {
            Transport::Plain(s) => s.write(buf),
            Transport::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.0.get_mut() {
            Transport::Plain(s) => s.flush(),
            Transport::Tls(s) => s.flush(),
        }
    }
}

/// What a session tells `keep_connected`. It got somewhere if it applied changes, or if its stream
/// lasted. The time that it took to connect says nothing, as a firewall can let that hang.
#[derive(Debug, Default)]
pub struct Progress {
    pub applied: bool,
    accepted: Option<Instant>,
}

impl Progress {
    /// Call when the server has accepted the stream.
    pub fn accepted(&mut self) {
        self.accepted = Some(Instant::now());
    }
}

/// Runs `session` until it ends well, or with an error that waiting cannot fix. After any other error it
/// waits up to `max_wait_ms` and starts again, at most `max_tries` times in a row. A session that got
/// somewhere starts the count and the waits from the beginning.
pub fn keep_connected(
    program: &str,
    max_wait_ms: u64,
    max_tries: Option<u32>,
    can_retry: impl Fn(&io::Error) -> bool,
    mut session: impl FnMut(&mut Progress) -> io::Result<()>,
) -> io::Result<()> {
    let mut wait_ms = FIRST_WAIT_MS;
    let mut tries = 0u32;
    loop {
        let mut progress = Progress::default();
        let Err(e) = session(&mut progress) else {
            return Ok(());
        };
        if progress.applied || progress.accepted.is_some_and(|at| at.elapsed() >= STEADY) {
            wait_ms = FIRST_WAIT_MS;
            tries = 0;
        }
        if !can_retry(&e) || max_tries.is_some_and(|max| tries >= max) {
            return Err(e);
        }
        tries = tries.saturating_add(1);
        talonsearch_core::log!(
            "{program}: disconnected ({e}); reconnecting in {wait_ms} ms (attempt {tries})"
        );
        std::thread::sleep(Duration::from_millis(wait_ms));
        wait_ms = wait_ms.saturating_mul(2).min(max_wait_ms.max(FIRST_WAIT_MS));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The number of sessions until `keep_connected` gives up, when those in `good` get somewhere.
    fn sessions(max_tries: u32, good: &[u32], last: io::ErrorKind) -> u32 {
        let mut n = 0;
        let ended = keep_connected(
            "test",
            0,
            Some(max_tries),
            |e| e.kind() == io::ErrorKind::ConnectionReset,
            |progress| {
                n += 1;
                progress.applied = good.contains(&n);
                Err(io::Error::from(if n == 2 { last } else { io::ErrorKind::ConnectionReset }))
            },
        );
        assert!(ended.is_err());
        n
    }

    #[test]
    fn it_tries_again_as_often_as_allowed() {
        let lost = io::ErrorKind::ConnectionReset;
        assert_eq!(sessions(0, &[], lost), 1);
        assert_eq!(sessions(1, &[], lost), 2);
        // The second got somewhere, so the count starts again.
        assert_eq!(sessions(1, &[2], lost), 3);
        assert_eq!(sessions(9, &[], io::ErrorKind::PermissionDenied), 2);
        assert!(keep_connected("test", 0, None, |_| true, |_| Ok(())).is_ok());
    }

    #[test]
    fn only_a_stream_that_lasts_starts_the_count_again() {
        for (accepts, sessions) in [(false, 2), (true, 3)] {
            let mut n = 0;
            let ended = keep_connected(
                "test",
                0,
                Some(1),
                |_| true,
                |progress| {
                    n += 1;
                    if accepts && n == 2 {
                        progress.accepted();
                    }
                    // The first and second take long, perhaps only to find that nobody answers.
                    if n <= 2 {
                        std::thread::sleep(STEADY);
                    }
                    Err(io::Error::from(io::ErrorKind::TimedOut))
                },
            );
            assert!(ended.is_err());
            assert_eq!(n, sessions, "accepts: {accepts}");
        }
    }
}
