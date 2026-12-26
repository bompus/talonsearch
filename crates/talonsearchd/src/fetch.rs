//! The requests that a copy makes to its leader. What comes back is not trusted: no length makes this
//! read or allocate more than was asked for, and no answer takes longer than `WHOLE_ANSWER`.

use crate::cluster::Secret;
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const CONNECT: Duration = Duration::from_secs(5);
/// Between two parts of an answer. Longer than a leader waits or reads before it answers.
const SILENCE: Duration = Duration::from_secs(10);
/// Shorter than a leader keeps files (`KEEP_FOR`).
const WHOLE_ANSWER: Duration = Duration::from_secs(90);
/// Well before a leader closes an idle connection (`HEAD_TIMEOUT`).
const MAX_IDLE: Duration = Duration::from_secs(5);
const MAX_HEAD: usize = 16 * 1024;
const MAX_ERROR: usize = 16 * 1024;

pub(crate) struct Client {
    /// `http://host:port`
    leader: String,
    secret: Secret,
    conn: Option<(BufReader<TcpStream>, Instant)>,
}

/// Nothing is wrong: the leader is not ready, or has newer files. Ask it for its state again.
#[derive(Debug)]
struct Again;

impl std::fmt::Display for Again {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the leader has newer files")
    }
}

impl std::error::Error for Again {}

pub(crate) fn again() -> io::Error {
    io::Error::other(Again)
}

pub(crate) fn is_again(e: &io::Error) -> bool {
    e.get_ref().is_some_and(<dyn std::error::Error + Send + Sync>::is::<Again>)
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, format!("the leader sent {what}"))
}

/// A text from another server, for a log or `GET /health`.
pub(crate) fn shown(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(200).collect()
}

impl Client {
    pub(crate) const fn new(leader: String, secret: Secret) -> Self {
        Self { leader, secret, conn: None }
    }

    fn connect(&self) -> io::Result<BufReader<TcpStream>> {
        let host = self.leader.trim_start_matches("http://");
        let mut last = io::Error::other("its name has no address");
        for addr in host.to_socket_addrs()? {
            match TcpStream::connect_timeout(&addr, CONNECT) {
                Ok(s) => {
                    s.set_nodelay(true)?;
                    s.set_read_timeout(Some(SILENCE))?;
                    s.set_write_timeout(Some(SILENCE))?;
                    return Ok(BufReader::with_capacity(64 * 1024, s));
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Gets `path`, whose answer may have up to `most` bytes.
    pub(crate) fn get(&mut self, path: &str, most: usize) -> io::Result<Vec<u8>> {
        let conn = self.conn.take().filter(|(_, used)| used.elapsed() < MAX_IDLE);
        let mut conn = match conn {
            Some((conn, _)) => conn,
            None => self.connect().map_err(|e| self.unreachable(&e))?,
        };
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: {}\r\n\r\n",
            self.leader.trim_start_matches("http://"),
            self.secret.header()
        );
        let answer = conn
            .get_mut()
            .write_all(request.as_bytes())
            .and_then(|()| read_answer(&mut conn, most, Instant::now() + WHOLE_ANSWER));
        let (status, keep, body) = match answer {
            Err(e) if e.kind() == ErrorKind::InvalidData => return Err(e),
            answer => answer.map_err(|e| self.unreachable(&e))?,
        };
        if keep {
            self.conn = Some((conn, Instant::now()));
        }
        if status == 200 {
            return Ok(body);
        }
        let error: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        let (code, why) = (error["code"].as_str(), error["error"].as_str().unwrap_or(""));
        Err(match (status, code) {
            (401, _) => io::Error::new(
                ErrorKind::PermissionDenied,
                "the leader has another secret than this server",
            ),
            (404, Some("not_found") | None) => io::Error::other(
                "the leader does not let others copy: give it the same cluster secret, or update it",
            ),
            (410, _) | (503, Some("preparing")) => again(),
            _ => io::Error::other(format!("the leader answered {status}: {}", shown(why))),
        })
    }

    fn unreachable(&self, e: &io::Error) -> io::Error {
        let why = match e.kind() {
            ErrorKind::WouldBlock | ErrorKind::TimedOut => "it does not answer".to_owned(),
            ErrorKind::UnexpectedEof => "it closed the connection".to_owned(),
            _ => e.to_string(),
        };
        io::Error::new(ErrorKind::NotConnected, format!("cannot reach {}: {why}", self.leader))
    }
}

/// What has come and is not used yet. Fails at the end, and once an answer has taken too long.
fn next_part(conn: &mut impl BufRead, deadline: Instant) -> io::Result<&[u8]> {
    if Instant::now() > deadline {
        return Err(ErrorKind::TimedOut.into());
    }
    let part = conn.fill_buf()?;
    if part.is_empty() {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(part)
}

/// Reads a line of the head, of which `left` bytes may still come.
fn next_line(conn: &mut impl BufRead, left: &mut usize, deadline: Instant) -> io::Result<String> {
    let mut line = Vec::new();
    loop {
        let part = next_part(conn, deadline)?;
        let end = part.iter().position(|&b| b == b'\n');
        let n = end.map_or(part.len(), |at| at + 1);
        if n > *left {
            return Err(invalid("a long head"));
        }
        line.extend_from_slice(&part[..n]);
        conn.consume(n);
        *left -= n;
        if end.is_some() {
            return String::from_utf8(line).map_err(|_| invalid("a bad header"));
        }
    }
}

/// The status, whether the connection stays open, and the body.
fn read_answer(
    conn: &mut impl BufRead,
    most: usize,
    deadline: Instant,
) -> io::Result<(u16, bool, Vec<u8>)> {
    let mut left = MAX_HEAD;
    let status = next_line(conn, &mut left, deadline)?
        .strip_prefix("HTTP/1.1 ")
        .and_then(|l| l.get(..3)?.parse::<u16>().ok())
        .ok_or_else(|| invalid("something else than HTTP/1.1"))?;
    let (mut len, mut keep) = (None, true);
    loop {
        let line = next_line(conn, &mut left, deadline)?;
        let text = line.trim_end();
        if text.is_empty() {
            break;
        }
        let (name, value) = text.split_once(':').ok_or_else(|| invalid("a bad header"))?;
        if name.eq_ignore_ascii_case("content-length") {
            len = Some(value.trim().parse::<usize>().map_err(|_| invalid("a bad length"))?);
        } else if name.eq_ignore_ascii_case("connection") {
            keep = !value.trim().eq_ignore_ascii_case("close");
        }
    }
    let len = len.ok_or_else(|| invalid("no length"))?;
    if len > if status == 200 { most } else { MAX_ERROR } {
        return Err(invalid("more than it was asked for"));
    }
    let mut body = Vec::with_capacity(len.min(1 << 20));
    while body.len() < len {
        let part = next_part(conn, deadline)?;
        let n = part.len().min(len - body.len());
        body.extend_from_slice(&part[..n]);
        conn.consume(n);
    }
    Ok((status, keep, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_answer_makes_a_copy_read_more_than_it_asked_for() {
        let read = |raw: &str| {
            read_answer(&mut raw.as_bytes(), 10, Instant::now() + SILENCE).map_err(|e| e.kind())
        };
        let ok = read("HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nabcdef").unwrap();
        assert_eq!(ok, (200, true, b"abc".to_vec()));
        let long = format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "x".repeat(20_000));
        let many = "HTTP/1.1 200 OK\r\nContent-Length: ".to_owned() + &"9".repeat(20) + "\r\n\r\n";
        for (raw, want) in [
            ("HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n12345678901", ErrorKind::InvalidData),
            (&many, ErrorKind::InvalidData),
            ("HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\n", ErrorKind::InvalidData),
            ("HTTP/1.1 200 OK\r\n\r\nabc", ErrorKind::InvalidData),
            ("HTTP/1.1 500 X\r\nContent-Length: 99999\r\n\r\n", ErrorKind::InvalidData),
            ("SSH-2.0-OpenSSH\r\n", ErrorKind::InvalidData),
            (&long, ErrorKind::InvalidData),
            ("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabc", ErrorKind::UnexpectedEof),
            ("HTTP/1.1 200 OK\r\nConte", ErrorKind::UnexpectedEof),
            ("", ErrorKind::UnexpectedEof),
        ] {
            assert_eq!(read(raw).unwrap_err(), want, "{:?}", &raw[..raw.len().min(60)]);
        }
        assert_eq!(shown("a\r\nb\u{1b}[31m"), "ab[31m");
    }

    /// Each byte comes soon enough, but all of them together would take a minute.
    #[test]
    fn an_answer_that_drips_ends_at_the_deadline() {
        struct Drip(&'static [u8]);
        impl io::Read for Drip {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                std::thread::sleep(Duration::from_millis(4));
                buf[0] = self.0.first().copied().unwrap_or(b'x');
                self.0 = self.0.get(1..).unwrap_or(&[]);
                Ok(1)
            }
        }
        for start in ["", "HTTP/1.1 200 OK\r\n", "HTTP/1.1 200 OK\r\nContent-Length: 9999\r\n\r\n"]
        {
            let mut conn = BufReader::new(Drip(start.as_bytes()));
            let started = Instant::now();
            let got = read_answer(&mut conn, 9999, started + Duration::from_millis(300));
            assert_eq!(got.unwrap_err().kind(), ErrorKind::TimedOut, "{start}");
            assert!(started.elapsed() < Duration::from_secs(2));
        }
    }
}
