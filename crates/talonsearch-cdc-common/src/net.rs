//! The connection to a database, with or without TLS.

use crate::{build_tls_config, SslMode};
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};
use std::io::{self, BufRead as _, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

const READ_BUFFER: usize = 64 * 1024;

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

    /// Whether others in the network could read what is sent: without TLS, unless it stays on this computer.
    pub fn is_open_to_others(&self) -> bool {
        match self.0.get_ref() {
            Transport::Plain(s) => {
                !s.peer_addr().is_ok_and(|to| to.ip().to_canonical().is_loopback())
            }
            Transport::Tls(_) => false,
        }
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
