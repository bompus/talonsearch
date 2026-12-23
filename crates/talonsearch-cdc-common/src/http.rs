//! A small blocking HTTP/1.1 client for one server, over TLS or plain TCP. It follows no redirects,
//! repeats no request and trusts nothing the server sends.

use crate::{build_tls_config, SslMode};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv6Addr, TcpStream, ToSocketAddrs as _};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// The longest line of an answer's head or between two chunks, with its line break.
const MAX_LINE: usize = 16 << 10;
/// The most bytes before a body, interim (1xx) answers included, and the most after its last chunk.
const MAX_HEAD: usize = 64 << 10;
const MAX_HEADERS: usize = 100;
/// The most encrypted bytes in a row that bring no data, such as session tickets and empty records.
/// One full record is about a quarter of this.
const MAX_TLS_EXTRA: usize = 64 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Head,
    Put,
    Post,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Put => "PUT",
            Self::Post => "POST",
            Self::Delete => "DELETE",
        }
    }
}

/// A client for one server. It keeps at most one connection open between requests.
#[derive(Debug)]
pub struct Client {
    authority: String,
    host: String,
    port: u16,
    tls: Option<(Arc<ClientConfig>, ServerName<'static>)>,
    timeout: Duration,
    idle: Option<BufReader<Stream>>,
}

impl Client {
    /// `address` is `https://host[:port]` or `http://host[:port]`. The certificates in the PEM file
    /// `ca` are trusted beside the public ones. `timeout` limits the connection attempt to each of
    /// the host's addresses and every single wait for the server to send or take data, not a whole
    /// request.
    pub fn new(address: &str, ca: Option<&Path>, timeout: Duration) -> io::Result<Self> {
        // The address is not repeated here: a wrong one may have a password in it.
        let invalid = || invalid_input("invalid address: expected https://host[:port]".to_owned());
        let (scheme, rest) = address.split_once("://").ok_or_else(invalid)?;
        let default_port = match scheme {
            "https" => 443,
            "http" => 80,
            _ => return Err(invalid()),
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (name, port) = match rest.rsplit_once(':') {
            Some((name, port)) if !port.ends_with(']') => (name, Some(port)),
            _ => (rest, None),
        };
        let port = match port {
            Some(p) if p.bytes().all(|b| b.is_ascii_digit()) => p.parse().map_err(|_| invalid())?,
            Some(_) => return Err(invalid()),
            None => default_port,
        };
        let host = match name.strip_prefix('[').and_then(|n| n.strip_suffix(']')) {
            Some(ip) if ip.parse::<Ipv6Addr>().is_ok() => ip,
            None if !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)) =>
            {
                name
            }
            _ => return Err(invalid()),
        };
        let tls = if scheme == "https" {
            let config = build_tls_config(SslMode::Require, ca).map_err(|e| match ca {
                Some(path) => io::Error::new(e.kind(), format!("{}: {e}", path.display())),
                None => e,
            })?;
            Some((config, ServerName::try_from(host.to_owned()).map_err(|_| invalid())?))
        } else {
            None
        };
        let authority =
            if port == default_port { name.to_owned() } else { format!("{name}:{port}") };
        Ok(Self { authority, host: host.to_owned(), port, tls, timeout, idle: None })
    }

    /// A client for the same server, with no connection yet.
    #[must_use]
    pub fn another(&self) -> Self {
        Self {
            authority: self.authority.clone(),
            host: self.host.clone(),
            port: self.port,
            tls: self.tls.clone(),
            timeout: self.timeout,
            idle: None,
        }
    }

    /// The value of the `Host` header that every request carries.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// Sends a request and reads the answer up to its body, whatever its status. `target` is the
    /// path and query, already escaped. `body` is a reader and how many of its bytes to send. `Host`
    /// and `Content-Length` are added to `headers`.
    pub fn send(
        &mut self,
        method: Method,
        target: &str,
        headers: &[(&str, &str)],
        body: Option<(&mut dyn Read, u64)>,
    ) -> io::Result<Response<'_>> {
        let mut head = format!("{} {target} HTTP/1.1\r\n", method.as_str());
        if !target.starts_with('/') || !target.bytes().all(|b| b.is_ascii_graphic()) {
            // Not repeated here: it may hold a signature or a password.
            return Err(invalid_input("invalid request path".to_owned()));
        }
        let _ = write!(head, "host: {}\r\n", self.authority);
        for (name, value) in headers {
            // `Connection` too, or the client would have to follow what it says.
            let ours = ["host", "content-length", "transfer-encoding", "connection"];
            if !is_token(name.as_bytes()) || ours.iter().any(|o| name.eq_ignore_ascii_case(o)) {
                // Not repeated here: it may be a whole line, with its value.
                return Err(invalid_input("invalid request header name".to_owned()));
            }
            if !is_text(value.as_bytes()) {
                return Err(invalid_input(format!(
                    "the value of the request header {name} has a line break or control character"
                )));
            }
            let _ = write!(head, "{name}: {value}\r\n");
        }
        if body.is_some() || matches!(method, Method::Put | Method::Post) {
            let _ = write!(head, "content-length: {}\r\n", body.as_ref().map_or(0, |b| b.1));
        }
        head.push_str("\r\n");

        let (conn, answer) =
            self.exchange(method, &head, body).map_err(|e| with_host(&self.authority, &e))?;
        let mut response = Response {
            status: answer.status,
            headers: answer.headers,
            body: answer.body,
            keep: answer.keep,
            conn: Some(conn),
            idle: &mut self.idle,
            host: &self.authority,
        };
        if matches!(response.body, Body::Done) {
            response.finish();
        }
        Ok(response)
    }

    fn exchange(
        &mut self,
        method: Method,
        head: &str,
        body: Option<(&mut dyn Read, u64)>,
    ) -> io::Result<(BufReader<Stream>, Answer)> {
        let mut conn = match self.idle.take().filter(is_idle) {
            Some(conn) => conn,
            None => BufReader::new(self.connect()?),
        };
        let mut sent = conn.get_mut().write_all(head.as_bytes());
        if let Some((from, len)) = body {
            let mut buf = vec![0; len.min(64 << 10) as usize];
            let mut left = len;
            while left > 0 && sent.is_ok() {
                let want = left.min(buf.len() as u64) as usize;
                match from.read(&mut buf[..want]) {
                    Ok(0) => {
                        return Err(invalid_input(format!(
                            "the body to send is {left} bytes short"
                        )))
                    }
                    Ok(n) => {
                        sent = conn.get_mut().write_all(&buf[..n]);
                        left -= n as u64;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        let text = format!("cannot read the body to send: {e}");
                        return Err(io::Error::new(e.kind(), text));
                    }
                }
            }
        }
        let Err(error) = sent.and_then(|()| conn.get_mut().flush()) else {
            let answer = read_answer(&mut conn, method)?;
            return Ok((conn, answer));
        };
        // A server that refuses a request may answer it and then hang up or stop reading.
        if conn.get_ref().handshake_done() {
            if let Ok(answer) = read_answer(&mut conn, method) {
                if answer.status >= 300 {
                    return Ok((conn, Answer { keep: false, ..answer }));
                }
            }
        }
        Err(error)
    }

    fn connect(&self) -> io::Result<Stream> {
        let unreachable = |text| io::Error::new(io::ErrorKind::HostUnreachable, text);
        let addrs = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(|e| unreachable(format!("cannot look up the host: {e}")))?;
        let mut last = unreachable("the host has no address".to_owned());
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, self.timeout) {
                Ok(tcp) => {
                    tcp.set_nodelay(true)?;
                    tcp.set_read_timeout(Some(self.timeout))?;
                    tcp.set_write_timeout(Some(self.timeout))?;
                    let Some((config, name)) = &self.tls else {
                        return Ok(Stream::Plain(tcp));
                    };
                    let tls = ClientConnection::new(Arc::clone(config), name.clone())
                        .map_err(io::Error::other)?;
                    return Ok(Stream::Tls(Box::new(StreamOwned::new(tls, tcp))));
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }
}

/// An answer. Reading gives its body, and an error if the connection ends before the body does.
/// Only a body without a length over plain `http://` ends wherever the server hangs up. The
/// connection serves the next request if the body was read to its end, and is closed otherwise.
#[derive(Debug)]
pub struct Response<'a> {
    status: u16,
    headers: Vec<(String, String)>,
    body: Body,
    keep: bool,
    conn: Option<BufReader<Stream>>,
    idle: &'a mut Option<BufReader<Stream>>,
    host: &'a str,
}

impl Response<'_> {
    pub fn status(&self) -> u16 {
        self.status
    }

    /// The value of the first header with this name, in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn finish(&mut self) {
        self.body = Body::Done;
        *self.idle = self.conn.take().filter(|_| self.keep);
    }

    fn read_body(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(conn) = &mut self.conn else {
            return match self.body {
                Body::Done => Ok(0),
                _ => Err(io::Error::new(io::ErrorKind::NotConnected, "the answer broke off")),
            };
        };
        loop {
            match &mut self.body {
                Body::Length(left) | Body::Chunk(left) => {
                    let want = usize::try_from(*left).map_or(buf.len(), |l| l.min(buf.len()));
                    let n = conn.read(&mut buf[..want])?;
                    if n == 0 {
                        return Err(cut_off());
                    }
                    *left -= n as u64;
                    if *left == 0 {
                        if matches!(self.body, Body::Chunk(_)) {
                            self.body = Body::ChunkEnd;
                        } else {
                            self.finish();
                        }
                    }
                    return Ok(n);
                }
                Body::ChunkEnd => {
                    read_line(conn, &mut 2)?;
                    self.body = Body::ChunkSize;
                }
                Body::ChunkSize => match chunk_size(&read_line(conn, &mut { MAX_LINE })?)? {
                    0 => {
                        let mut left = MAX_HEAD;
                        loop {
                            let line = read_line(conn, &mut left)?;
                            if line.is_empty() {
                                self.finish();
                                return Ok(0);
                            }
                            parse_header(&line)?;
                        }
                    }
                    size => self.body = Body::Chunk(size),
                },
                Body::UntilClose => {
                    let n = conn.read(buf)?;
                    if n == 0 {
                        self.finish();
                    }
                    return Ok(n);
                }
                Body::Done => return Ok(0),
            }
        }
    }
}

impl Read for Response<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.read_body(buf).map_err(|e| {
            if e.kind() == io::ErrorKind::Interrupted {
                return e;
            }
            // No later read may take a broken answer for a complete one.
            self.conn = None;
            with_host(self.host, &e)
        })
    }
}

/// What is left of a body.
#[derive(Debug)]
enum Body {
    /// This many bytes, at least one.
    Length(u64),
    ChunkSize,
    /// This many bytes of the current chunk, at least one.
    Chunk(u64),
    /// The line break after a chunk.
    ChunkEnd,
    UntilClose,
    Done,
}

struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Body,
    keep: bool,
}

fn read_answer(conn: &mut impl BufRead, method: Method) -> io::Result<Answer> {
    let mut left = MAX_HEAD;
    loop {
        let (http11, status) = parse_status(&read_line(conn, &mut left)?)?;
        let mut headers = Vec::new();
        loop {
            let line = read_line(conn, &mut left)?;
            if line.is_empty() {
                break;
            }
            if headers.len() == MAX_HEADERS {
                return Err(bad("the answer has too many headers"));
            }
            headers.push(parse_header(&line)?);
        }
        if status == 101 {
            return Err(bad("the server switched to another protocol"));
        }
        if status < 200 {
            let of_body = |n: &str| ["content-length", "transfer-encoding"].contains(&n);
            if headers.iter().any(|(name, _)| of_body(&name.to_ascii_lowercase())) {
                return Err(bad("an interim answer announces a body"));
            }
            continue;
        }
        let body = body_of(&headers, http11)?;
        let mut keep = http11
            && !headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
                .any(|(_, v)| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close")));
        let body = if method == Method::Head || matches!(status, 204 | 304) {
            // A 204 that announces a body may send one, which would pass for the next answer.
            keep &= status != 204 || matches!(body, Body::Done | Body::UntilClose);
            Body::Done
        } else {
            keep &= !matches!(body, Body::UntilClose);
            body
        };
        return Ok(Answer { status, headers, body, keep });
    }
}

/// How the headers say the body ends. Two that could disagree are refused.
fn body_of(headers: &[(String, String)], http11: bool) -> io::Result<Body> {
    let all = |name: &str| {
        let found = headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name));
        found.map(|(_, v)| v.as_str()).collect::<Vec<_>>()
    };
    match (&all("transfer-encoding")[..], &all("content-length")[..]) {
        ([], []) => Ok(Body::UntilClose),
        ([], [length]) if length.bytes().all(|b| b.is_ascii_digit()) => match length.parse() {
            Ok(0) => Ok(Body::Done),
            Ok(length) => Ok(Body::Length(length)),
            Err(_) => Err(bad("the answer has an invalid Content-Length")),
        },
        ([], [_]) => Err(bad("the answer has an invalid Content-Length")),
        ([], _) => Err(bad("the answer has more than one Content-Length")),
        ([coding], []) if http11 && coding.eq_ignore_ascii_case("chunked") => Ok(Body::ChunkSize),
        (_, []) => Err(bad("the answer has an unknown Transfer-Encoding")),
        _ => Err(bad("the answer has both Content-Length and Transfer-Encoding")),
    }
}

/// Reads one line and takes off its line break. `left` is how many bytes may still come.
fn read_line(conn: &mut impl BufRead, left: &mut usize) -> io::Result<Vec<u8>> {
    let max = MAX_LINE.min(*left);
    let mut line = Vec::new();
    conn.by_ref().take(max as u64).read_until(b'\n', &mut line)?;
    *left -= line.len();
    if line.ends_with(b"\r\n") {
        line.truncate(line.len() - 2);
        if !is_text(&line) {
            return Err(bad("the answer has a control character in a line"));
        }
        Ok(line)
    } else if line.len() == max || line.ends_with(b"\n") {
        Err(bad("the answer has a line that is too long or ends wrongly"))
    } else {
        Err(cut_off())
    }
}

/// Whether the version is 1.1 rather than 1.0, and the status.
fn parse_status(line: &[u8]) -> io::Result<(bool, u16)> {
    // The reason after the second space may be missing.
    let end = line.iter().skip(9).position(|&b| b == b' ').map_or(line.len(), |i| 9 + i);
    match &line[..end] {
        [b'H', b'T', b'T', b'P', b'/', b'1', b'.', minor @ (b'0' | b'1'), b' ', a @ b'1'..=b'5', b @ b'0'..=b'9', c @ b'0'..=b'9'] =>
        {
            let digit = |d: &u8| u16::from(d - b'0');
            Ok((*minor == b'1', digit(a) * 100 + digit(b) * 10 + digit(c)))
        }
        _ => Err(bad("the answer is not HTTP/1.1")),
    }
}

fn parse_header(line: &[u8]) -> io::Result<(String, String)> {
    let colon = line.iter().position(|&b| b == b':').unwrap_or(0);
    let (name, value) = line.split_at(colon);
    if !is_token(name) {
        return Err(bad("the answer has an invalid header"));
    }
    let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
    Ok((text(name), text(value[1..].trim_ascii())))
}

fn chunk_size(line: &[u8]) -> io::Result<u64> {
    let digits = line.split(|&b| b == b';').next().unwrap_or_default().trim_ascii_end();
    // 16 digits always fit.
    if !(1..=16).contains(&digits.len()) || !digits.iter().all(u8::is_ascii_hexdigit) {
        return Err(bad("the answer has an invalid chunk size"));
    }
    Ok(digits.iter().fold(0, |n, &d| n << 4 | u64::from(char::from(d).to_digit(16).unwrap_or(0))))
}

/// Whether these bytes can be a header's name.
fn is_token(name: &[u8]) -> bool {
    let ok = |b: &u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b);
    !name.is_empty() && name.iter().all(ok)
}

/// Whether these bytes have no line break or other control character except tabs.
fn is_text(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| *b == b'\t' || !b.is_ascii_control())
}

#[derive(Debug)]
enum Stream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Stream {
    fn handshake_done(&self) -> bool {
        match self {
            Self::Plain(_) => true,
            Self::Tls(tls) => !tls.conn.is_handshaking(),
        }
    }
}

/// Whether the server has neither hung up nor sent anything after its last answer.
fn is_idle(conn: &BufReader<Stream>) -> bool {
    let tcp = match conn.get_ref() {
        Stream::Plain(tcp) => tcp,
        // False if it holds more of the server's bytes or the server has ended the session.
        Stream::Tls(tls) if tls.conn.wants_read() => tls.get_ref(),
        Stream::Tls(_) => return false,
    };
    conn.buffer().is_empty()
        && tcp.set_nonblocking(true).is_ok()
        && tcp.peek(&mut [0]).is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock)
        && tcp.set_nonblocking(false).is_ok()
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let tls = match self {
            Self::Plain(tcp) => return tcp.read(buf),
            Self::Tls(tls) => &mut **tls,
        };
        // `StreamOwned::read` first sends what is waiting, so after a failed write it would not get
        // to an answer that has arrived. The first write has finished the handshake.
        let mut extra = 0;
        loop {
            match tls.conn.reader().read(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(cut_off()),
                done => return done,
            }
            if extra > MAX_TLS_EXTRA {
                return Err(bad("the server sends TLS messages without data"));
            }
            extra += tls.conn.read_tls(&mut tls.sock)?;
            tls.conn
                .process_new_packets()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.write(buf),
            Self::Tls(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(tcp) => tcp.flush(),
            Self::Tls(tls) => tls.flush(),
        }
    }
}

fn bad(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text)
}

fn invalid_input(text: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, text)
}

fn cut_off() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "the connection closed before the answer ended")
}

/// A socket that hits its timeout returns `WouldBlock` on Unix.
fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

fn with_host(host: &str, e: &io::Error) -> io::Error {
    if is_timeout(e) {
        return io::Error::new(io::ErrorKind::TimedOut, format!("{host}: timed out"));
    }
    io::Error::new(e.kind(), format!("{host}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};

    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";

    fn client(listener: &TcpListener, timeout: Duration) -> Client {
        let address = format!("http://{}", listener.local_addr().unwrap());
        Client::new(&address, None, timeout).unwrap()
    }

    /// Reads a request with the body its `Content-Length` announces.
    fn read_request(conn: &mut impl BufRead) -> String {
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert_ne!(conn.read_line(&mut request).unwrap(), 0, "{request:?}");
        }
        let length = request.split_once("content-length: ").map_or("0", |(_, rest)| rest);
        let length = length.split("\r\n").next().unwrap().parse().unwrap();
        conn.take(length).read_to_string(&mut request).unwrap();
        request
    }

    /// A server that takes one connection per entry and gives its answers one per request. It hangs
    /// up on all of them after the last answer, and returns the requests.
    fn serve(connections: Vec<Vec<String>>) -> (Client, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = client(&listener, Duration::from_secs(5));
        let server = thread::spawn(move || {
            let (mut requests, mut open) = (Vec::new(), Vec::new());
            for answers in connections {
                let mut conn = BufReader::new(listener.accept().unwrap().0);
                for answer in answers {
                    requests.push(read_request(&mut conn));
                    conn.get_mut().write_all(answer.as_bytes()).unwrap();
                }
                open.push(conn);
            }
            requests
        });
        (client, server)
    }

    fn fetch(client: &mut Client, method: Method) -> io::Result<(u16, String)> {
        let mut response = client.send(method, "/", &[], None)?;
        let mut body = String::new();
        let read = response.read_to_string(&mut body);
        if read.is_err() {
            // The end of a broken answer never looks like the end of a body.
            assert!(response.read(&mut [0]).is_err());
        }
        read.map(|_| (response.status(), body))
    }

    fn fetch_once(method: Method, answer: &str) -> io::Result<(u16, String)> {
        let (mut client, server) = serve(vec![vec![answer.to_owned()]]);
        let result = fetch(&mut client, method);
        server.join().unwrap();
        result
    }

    #[test]
    fn requests_carry_what_was_given_and_share_a_connection() {
        let (mut client, server) = serve(vec![vec![OK.to_owned(); 4]]);
        let headers = [("x-amz-date", "20260102T030405Z"), ("range", "bytes=3-")];
        let mut response =
            client.send(Method::Get, "/b/a%20b?list-type=2", &headers, None).unwrap();
        assert_eq!(response.header("Content-Length"), Some("2"));
        assert_eq!(response.header("etag"), None);
        // Reading as many bytes as announced is reading to the end.
        response.read_exact(&mut [0; 2]).unwrap();
        // More than one buffer, from a reader that has more than is sent.
        let mut file = io::repeat(b'x');
        let body: Option<(&mut dyn Read, u64)> = Some((&mut file, 200_000));
        io::copy(&mut client.send(Method::Put, "/b/k", &[], body).unwrap(), &mut io::sink())
            .unwrap();
        fetch(&mut client, Method::Post).unwrap();
        fetch(&mut client, Method::Delete).unwrap();
        let host = format!("host: {}\r\n", client.authority());
        let expected = [
            format!("GET /b/a%20b?list-type=2 HTTP/1.1\r\n{host}x-amz-date: 20260102T030405Z\r\nrange: bytes=3-\r\n\r\n"),
            format!("PUT /b/k HTTP/1.1\r\n{host}content-length: 200000\r\n\r\n{}", "x".repeat(200_000)),
            format!("POST / HTTP/1.1\r\n{host}content-length: 0\r\n\r\n"),
            format!("DELETE / HTTP/1.1\r\n{host}\r\n"),
        ];
        assert_eq!(server.join().unwrap(), expected);
    }

    #[test]
    fn answers_end_where_they_say() {
        let interim = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nlink: x\r\n\r\n";
        for (method, answer, status, body) in [
            (Method::Get, OK.to_owned(), 200, "ok"),
            (Method::Get, format!("{interim}{OK}"), 200, "ok"),
            (Method::Get, "HTTP/1.1 404\r\nContent-Length: 0\r\n\r\n".into(), 404, ""),
            (Method::Get, "HTTP/1.0 200 OK\r\n\r\nto the end".into(), 200, "to the end"),
            (
                Method::Get,
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\n4;a=b\r\nwiki\r\n00A \r\n0123456789\r\n0\r\nx: y\r\n\r\n".into(),
                200,
                "wiki0123456789",
            ),
            (Method::Head, "HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n".into(), 200, ""),
            (Method::Head, "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n".into(), 200, ""),
            (Method::Get, "HTTP/1.1 304 Not Modified\r\ncontent-length: 9\r\n\r\n".into(), 304, ""),
            (
                Method::Delete,
                "HTTP/1.1 204 No Content\r\ncontent-length: 9\r\n\r\n".into(),
                204,
                "",
            ),
        ] {
            assert_eq!(fetch_once(method, &answer).unwrap(), (status, body.to_owned()), "{answer}");
        }
    }

    #[test]
    fn a_cut_answer_is_an_error() {
        let chunked = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n";
        for answer in [OK, chunked] {
            assert_eq!(fetch_once(Method::Get, answer).unwrap().1, "ok");
            for end in 0..answer.len() {
                let error = fetch_once(Method::Get, &answer[..end]).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{end}: {error}");
                assert!(error.to_string().starts_with("127.0.0.1:"), "{error}");
            }
        }
    }

    #[test]
    fn malformed_answers_are_refused() {
        let head = |rest: &str| format!("HTTP/1.1 200 OK\r\n{rest}\r\n\r\nsecret");
        let chunk = |rest: &str| head(&format!("transfer-encoding: chunked\r\n\r\n{rest}"));
        for (answer, reason) in [
            ("SSH-2.0-secret\r\n".to_owned(), "not HTTP/1.1"),
            ("HTTP/2 200 OK\r\n\r\n".into(), "not HTTP/1.1"),
            ("HTTP/1.1 20 OK\r\n\r\n".into(), "not HTTP/1.1"),
            ("HTTP/1.1 2000 OK\r\n\r\n".into(), "not HTTP/1.1"),
            ("HTTP/1.1 200 OK\n\n".into(), "line"),
            (format!("HTTP/1.1 200 {}", "x".repeat(MAX_LINE)), "too long"),
            ("HTTP/1.1 101 Switching Protocols\r\n\r\n".into(), "another protocol"),
            (
                format!("HTTP/1.1 103 Early Hints\r\nContent-Length: 0\r\n\r\n{OK}"),
                "interim answer",
            ),
            ("HTTP/1.1 100 Continue\r\n\r\n".repeat(MAX_HEAD / 25 + 1), "too long"),
            (head(&format!("a: {}", "x".repeat(MAX_LINE))), "too long"),
            (head(&vec!["a: b"; MAX_HEADERS + 1].join("\r\n")), "too many headers"),
            (head(&vec!["x".repeat(9000).replacen('x', "a:", 1); 8].join("\r\n")), "too long"),
            (head("no colon"), "invalid header"),
            (head(": secret"), "invalid header"),
            (head("a : secret"), "invalid header"),
            (head("a: b\r\n folded"), "invalid header"),
            (head("a: b\rsecret"), "control character"),
            ("HTTP/1.1 200 O\rK\r\n\r\n".into(), "control character"),
            (chunk("1\x0c"), "control character"),
            (chunk("1;a\rb"), "control character"),
            (chunk(&format!("0\r\n{OK}")), "invalid header"),
            (head("content-length: 6\r\nContent-Length: 6"), "more than one Content-Length"),
            (head("content-length: 6\r\ncontent-length: 7"), "more than one Content-Length"),
            (head("content-length: 6, 6"), "invalid Content-Length"),
            (head("content-length: +6"), "invalid Content-Length"),
            (head("content-length:"), "invalid Content-Length"),
            (head("content-length: 18446744073709551616"), "invalid Content-Length"),
            (head("content-length: 6\r\ntransfer-encoding: chunked"), "both"),
            (head("transfer-encoding: gzip, chunked"), "unknown Transfer-Encoding"),
            (head("transfer-encoding: chunked\r\ntransfer-encoding: chunked"), "unknown"),
            ("HTTP/1.0 200 OK\r\ntransfer-encoding: chunked\r\n\r\n".into(), "unknown"),
            (chunk(""), "invalid chunk size"),
            (chunk("-1"), "invalid chunk size"),
            (chunk("0x1"), "invalid chunk size"),
            (chunk("10000000000000000"), "invalid chunk size"),
            (chunk(&format!("1;{}", "x".repeat(MAX_LINE))), "too long"),
            (chunk("1\r\nok\r\n0"), "ends wrongly"),
            (chunk(&format!("0\r\n{}", "a: b\r\n".repeat(MAX_HEAD / 6 + 1))), "too long"),
        ] {
            let shown = &answer[..answer.len().min(120)];
            let error = fetch_once(Method::Get, &answer).expect_err(shown);
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{shown}: {error}");
            let error = error.to_string();
            assert!(error.contains(reason) && !error.contains("secret"), "{shown}: {error}");
        }
    }

    #[test]
    fn a_connection_is_reused_only_after_a_complete_answer() {
        let closing = "HTTP/1.1 200 OK\r\nconnection: x, Close\r\ncontent-length: 0\r\n\r\n";
        let old = "HTTP/1.0 200 OK\r\ncontent-length: 0\r\n\r\n";
        // Announces a body that has not come yet.
        let no_content = "HTTP/1.1 204 No Content\r\ncontent-length: 2\r\n\r\n";
        let two = format!("{OK}{}", OK.replace("ok", "no"));
        for first in [closing, old, no_content, &two] {
            // The server keeps the first connection open, but reads nothing more from it.
            let (mut client, server) = serve(vec![vec![first.into()], vec![OK.into()]]);
            fetch(&mut client, Method::Get).unwrap();
            assert_eq!(fetch(&mut client, Method::Get).unwrap(), (200, "ok".into()), "{first}");
            server.join().unwrap();
        }
        // A body that has not come to its end.
        let part = OK.replace("length: 2", "length: 3");
        let (mut client, server) = serve(vec![vec![part], vec![OK.into()]]);
        client.send(Method::Get, "/", &[], None).unwrap().read_exact(&mut [0; 2]).unwrap();
        fetch(&mut client, Method::Get).unwrap();
        server.join().unwrap();
        // A body that ended because the server hung up.
        let (mut client, server) = serve(vec![vec!["HTTP/1.1 200 OK\r\n\r\nok".into()]]);
        assert_eq!(fetch(&mut client, Method::Get).unwrap().1, "ok");
        assert!(client.idle.is_none());
        server.join().unwrap();
    }

    #[test]
    fn a_connection_that_the_server_closed_is_replaced() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = client(&listener, Duration::from_secs(5));
        let (closed, wait) = mpsc::channel();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let mut conn = BufReader::new(listener.accept().unwrap().0);
                read_request(&mut conn);
                conn.get_mut().write_all(OK.as_bytes()).unwrap();
                drop(conn);
                closed.send(()).unwrap();
            }
        });
        for _ in 0..2 {
            fetch(&mut client, Method::Get).unwrap();
            wait.recv().unwrap();
        }
        server.join().unwrap();
    }

    #[test]
    fn an_early_refusal_is_the_answer() {
        for hang_up in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut client = client(&listener, Duration::from_millis(500));
            let (done, wait) = mpsc::channel::<()>();
            let server = thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                conn.read_exact(&mut [0; 100]).unwrap();
                conn.write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 2\r\n\r\nno").unwrap();
                if !hang_up {
                    let _ = wait.recv();
                }
            });
            let mut file = io::repeat(0);
            let mut response =
                client.send(Method::Put, "/", &[], Some((&mut file, 1 << 30))).unwrap();
            assert_eq!(response.status(), 403);
            assert_eq!(io::read_to_string(&mut response).unwrap(), "no");
            drop(response);
            assert!(client.idle.is_none());
            drop(done);
            server.join().unwrap();
        }
    }

    #[test]
    fn a_silent_server_times_out() {
        // The system accepts the connection; nobody reads from it or answers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = client(&listener, Duration::from_millis(100));
        let read = client.send(Method::Get, "/", &[], None).unwrap_err();
        let mut file = io::repeat(0);
        let write = client.send(Method::Put, "/", &[], Some((&mut file, 1 << 30))).unwrap_err();
        for error in [read, write] {
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert_eq!(error.to_string(), format!("{}: timed out", client.authority()));
        }
        drop(listener);
        let error = client.send(Method::Get, "/", &[], None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused, "{error}");
    }

    #[test]
    fn a_body_that_cannot_be_read_is_not_the_servers_fault() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("disk gone"))
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = client(&listener, Duration::from_secs(5));
        let error = client.send(Method::Put, "/", &[], Some((&mut Broken, 1))).unwrap_err();
        assert!(error.to_string().ends_with("cannot read the body to send: disk gone"), "{error}");
        let error = client.send(Method::Put, "/", &[], Some((&mut &b"abc"[..], 5))).unwrap_err();
        assert!(error.to_string().ends_with("the body to send is 2 bytes short"), "{error}");
        assert!(client.idle.is_none());
    }

    #[test]
    fn a_request_cannot_be_split() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = client(&listener, Duration::from_secs(5));
        for (target, name, value) in [
            ("/a b", "a", "b"),
            ("/a\r\nb: c", "a", "b"),
            ("a", "a", "b"),
            ("/a?signature=secret b", "a", "b"),
            ("https://user:secret@example.com/object", "a", "b"),
            ("/", "a\r\nb", "c"),
            ("/", "a:", "b"),
            ("/", "", "b"),
            ("/", "a", "secret\r\nb: c"),
            ("/", "a", "secret\n"),
            ("/", "Host", "b"),
            ("/", "content-length", "1"),
            ("/", "Transfer-Encoding", "chunked"),
            ("/", "Connection", "close"),
            ("/", "authorization: secret", "b"),
        ] {
            let error = client.send(Method::Get, target, &[(name, value)], None).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(!error.to_string().contains("secret"), "{error}");
        }
        listener.set_nonblocking(true).unwrap();
        assert!(listener.accept().is_err());
    }

    #[test]
    fn addresses() {
        let new = |address: &str| Client::new(address, None, Duration::from_secs(1));
        for (address, host, port, authority) in [
            ("https://s3.example.com", "s3.example.com", 443, "s3.example.com"),
            ("https://s3.example.com:443/", "s3.example.com", 443, "s3.example.com"),
            ("http://localhost:3900", "localhost", 3900, "localhost:3900"),
            ("http://[::1]", "::1", 80, "[::1]"),
            ("https://[::1]:9000", "::1", 9000, "[::1]:9000"),
        ] {
            let client = new(address).unwrap();
            assert_eq!((&*client.host, client.port, client.authority()), (host, port, authority));
            assert_eq!(client.tls.is_some(), address.starts_with("https"));
        }
        for address in [
            "s3.example.com",
            "ftp://a",
            "https://",
            "https://:443",
            "https://a:",
            "https://a:+1",
            "https://a:65536",
            "https://a/secret",
            "https://a?secret",
            "https://user:secret@a",
            "https://a b",
            "https://a\r\nb",
            "https://[::1",
            "https://[a]",
            "https://::1",
        ] {
            let error = new(address).expect_err(address);
            assert_eq!(error.to_string(), "invalid address: expected https://host[:port]");
        }
    }
}
