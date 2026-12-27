//! The `cluster` setting, and the routes that a leader has for servers with copies of its indexes.
//!
//! ```text
//! GET /cluster/indexes                     their names
//! GET /cluster/indexes/:name/state         files, sizes, checksums and the length of the log
//! GET /cluster/indexes/:name/file          a part of one file
//! GET /cluster/indexes/:name/log           a part of the log, or what comes next in it
//! ```
//!
//! Copies ask, so one that is slow or gone holds nothing up here. A connection that has given the
//! secret gets a thread of its own before its first request is answered. An answer can wait for a write,
//! for a disk or for a copy that reads slowly, and must not take the threads of searches.

use crate::copy::{CopyHealth, Copying, Looking};
use crate::{write_json_err, IndexRegistry, ServeOutcome, Served, WorkerScratch};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::io::{ErrorKind, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use talonsearch_core::{CopyPosition, CopyState, IndexSchema, COPY_FORMAT, KEEP_FOR};

/// The most that one answer has of a file or a log.
pub(crate) const PART: usize = 4 << 20;
/// How long a leader reads files for their checksums before it asks the copy to come back.
const STATE_WITHIN: Duration = Duration::from_secs(3);
/// How long a leader waits for a write before it says that there was none.
const WAIT: Duration = Duration::from_secs(1);
/// Writes that come this shortly after another go into the same answer.
const GATHER: Duration = Duration::from_millis(1);
const MIN_SECRET: usize = 16;
/// Each index of each copy has one, and each has a thread.
pub(crate) const MAX_CONNECTIONS: usize = if cfg!(test) { 50 } else { 1024 };
/// The most that one copy follows. Each index takes a connection and a thread on both servers, also one
/// that the leader does not have any more. The copy has one more to look for new indexes, and the
/// leader can take a moment to see that one is gone.
pub(crate) const MAX_INDEXES: usize = MAX_CONNECTIONS - 24;
/// Comes before the bytes of a log.
pub(crate) const LOG_HEAD: usize = 32;

/// What only the servers of a cluster know. It is never shown.
#[derive(Clone)]
pub(crate) struct Secret {
    text: String,
    /// Two hashes of it, whose keys are new in each process and known to nobody.
    keys: [RandomState; 2],
    hashes: [u64; 2],
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(secret)")
    }
}

impl Secret {
    fn new(text: &str) -> Self {
        let keys = [RandomState::new(), RandomState::new()];
        let hashes = keys.each_ref().map(|k| k.hash_one(text));
        Self { text: text.to_owned(), keys, hashes }
    }

    pub(crate) fn header(&self) -> String {
        format!("Bearer {}", self.text)
    }

    /// Only compares hashes. How long that takes says nothing about the secret, not even its length,
    /// and which hash a guess has is unknown to whoever makes it.
    fn is_in(&self, header: Option<&str>) -> bool {
        let given = header.and_then(|h| h.strip_prefix("Bearer "));
        given.is_some_and(|given| self.keys.each_ref().map(|k| k.hash_one(given)) == self.hashes)
    }
}

/// Where a server gets its copies from, or that it lets others make copies.
#[derive(Debug, Clone)]
pub struct ClusterOptions {
    pub(crate) secret: Secret,
    /// `http://host:port` of the leader, or `None` on the leader itself.
    leader: Option<String>,
    /// Settings that copied indexes must have. One with others is not copied.
    pub expected: Vec<(String, IndexSchema)>,
}

impl ClusterOptions {
    /// Checks the settings. The error never has the secret in it.
    pub fn new(secret: &str, leader: Option<&str>) -> Result<Self, String> {
        if secret.len() < MIN_SECRET || !secret.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(format!(
                "the cluster secret needs at least {MIN_SECRET} letters, digits or signs, without spaces"
            ));
        }
        let leader = leader.map(leader_url).transpose()?;
        Ok(Self { secret: Secret::new(secret), leader, expected: Vec::new() })
    }

    /// The address of the leader, on a server that has only copies.
    pub fn leader(&self) -> Option<&str> {
        self.leader.as_deref()
    }
}

fn leader_url(given: &str) -> Result<String, String> {
    const EXAMPLE: &str = "write it like http://10.0.0.1:7700";
    let Some(host) = given.strip_prefix("http://") else {
        // Without what was given, which could have a password in it.
        return Err(if given.starts_with("https://") {
            "the address of the leader starts with https://, which copies cannot use: give its http:// address on a private network or tunnel".to_owned()
        } else {
            format!("the address of the leader has no http://: {EXAMPLE}")
        });
    };
    let host = host.strip_suffix('/').unwrap_or(host);
    let is_plain = |b: u8| b.is_ascii_alphanumeric() || b".-_:[]%".contains(&b);
    if host.is_empty() || !host.bytes().all(is_plain) {
        return Err(format!("the address of the leader is more than a host and a port: {EXAMPLE}"));
    }
    // An IPv6 address has colons of its own, and stands in brackets.
    let (name, rest) = match host.find(']') {
        Some(end) if host.starts_with('[') => host.split_at(end + 1),
        _ => host.split_at(host.find(':').unwrap_or(host.len())),
    };
    let port = match rest.strip_prefix(':') {
        Some(port) => port.parse::<u16>().ok().filter(|port| *port > 0),
        None if rest.is_empty() => Some(80),
        None => None,
    };
    let is_name = !name.is_empty() && name.starts_with('[') == name.ends_with(']');
    let Some(port) = port.filter(|_| is_name) else {
        return Err(format!(
            "the address of the leader has no port from 1 to 65535 after its last colon: {EXAMPLE}, and an IPv6 address like http://[fd00::1]:7700"
        ));
    };
    Ok(format!("http://{name}:{port}"))
}

/// This server's part in a cluster.
pub(crate) struct Cluster {
    pub(crate) options: ClusterOptions,
    /// Empty on a leader.
    pub(crate) copying: Copying,
    pub(crate) looking: Looking,
    connections: Arc<AtomicUsize>,
}

/// One of the connections that copies may have, until it is dropped.
pub(crate) struct Place(Arc<AtomicUsize>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The status, a code and a text for whoever asked.
pub(crate) type Refused = (&'static str, &'static str, String);

impl Cluster {
    pub(crate) fn new(options: ClusterOptions) -> Self {
        Self {
            options,
            copying: Copying::default(),
            looking: Looking::default(),
            connections: Arc::default(),
        }
    }

    pub(crate) fn place(&self) -> Result<Place, Refused> {
        let place = Place(Arc::clone(&self.connections));
        if self.connections.fetch_add(1, Ordering::AcqRel) < MAX_CONNECTIONS {
            return Ok(place);
        }
        let why = format!("copies have {MAX_CONNECTIONS} connections already, which is the most");
        Err(("503 Service Unavailable", "too_many_copies", why))
    }

    /// Whether the head of a request is one that a copy sends. Nothing else of it is read before.
    pub(crate) fn check(
        &self,
        method: &str,
        authorization: Option<&str>,
        body_len: usize,
    ) -> Result<(), Refused> {
        if !self.options.secret.is_in(authorization) {
            let why = "this needs the secret of the cluster".to_owned();
            return Err(("401 Unauthorized", "wrong_secret", why));
        }
        if let Some(leader) = self.options.leader() {
            let why = format!("this server has copies itself; its leader is {leader}");
            return Err(("409 Conflict", "not_leader", why));
        }
        if method != "GET" || body_len > 0 {
            return Err(("400 Bad Request", "invalid_param", "no copy asks for this".to_owned()));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Names {
    pub(crate) format: u32,
    pub(crate) version: String,
    pub(crate) indexes: Vec<String>,
}

/// A copy reads `state` only when it knows `format`.
#[derive(Serialize)]
struct Sent<'a> {
    format: u32,
    version: &'a str,
    state: &'a CopyState,
}

/// What a request asks for.
#[derive(Default)]
struct Asked<'a> {
    copy: u64,
    name: &'a str,
    from: u64,
    most: usize,
    generation: u64,
    log: u64,
    wait: bool,
}

impl<'a> Asked<'a> {
    fn parse(query: &'a str) -> Option<Self> {
        let mut asked = Self { most: PART, ..Self::default() };
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=')?;
            match k {
                "copy" => asked.copy = v.parse().ok()?,
                "name" => asked.name = v,
                "from" => asked.from = v.parse().ok()?,
                "most" => asked.most = v.parse::<usize>().ok()?.min(PART),
                "generation" => asked.generation = v.parse().ok()?,
                "log" => asked.log = v.parse().ok()?,
                "wait" => asked.wait = v == "1",
                _ => {}
            }
        }
        Some(asked)
    }
}

/// A request that `Cluster::check` has let through.
pub(crate) struct Request {
    /// What follows `/cluster/`.
    pub(crate) path: String,
    pub(crate) query: String,
    pub(crate) close: bool,
}

type Status = (&'static str, &'static str);

const JSON: &str = "application/json";
const BYTES: &str = "application/octet-stream";

/// Answers a request for `/cluster/...`, on a thread that no search needs.
pub(crate) fn answer(
    reg: &IndexRegistry,
    req: &Request,
    out: &mut impl Write,
    s: &mut WorkerScratch,
) -> ServeOutcome {
    s.json_buf.clear();
    let (status, kind) = route(reg, req, &mut s.json_buf);
    s.head.clear();
    let _ = write!(
        s.head,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
        s.json_buf.len(),
        if req.close { "close" } else { "keep-alive" }
    );
    // One packet when there is little.
    let sent = if s.json_buf.len() < 64 * 1024 {
        s.head.extend_from_slice(&s.json_buf);
        out.write_all(&s.head)
    } else {
        out.write_all(&s.head).and_then(|()| out.write_all(&s.json_buf))
    };
    if req.close || sent.is_err() {
        ServeOutcome::Close
    } else {
        ServeOutcome::KeepHot
    }
}

fn route(reg: &IndexRegistry, req: &Request, out: &mut Vec<u8>) -> Status {
    let fail = |out: &mut Vec<u8>, status, code: &str, why: &str| {
        write_json_err(out, code, why);
        (status, JSON)
    };
    let Some(asked) = Asked::parse(&req.query) else {
        return fail(out, "400 Bad Request", "invalid_param", "no copy asks for this");
    };
    let mut path = req.path.split('/');
    let (Some("indexes"), name, what, None) = (path.next(), path.next(), path.next(), path.next())
    else {
        return fail(out, "404 Not Found", "not_found", "route not found");
    };
    let Some(name) = name else {
        let ready = |n: &String| reg.get(n).is_some_and(|i| !i.is_filling());
        let names = Names {
            format: COPY_FORMAT,
            version: talonsearch_core::VERSION.to_owned(),
            indexes: reg.list().into_iter().filter(ready).collect(),
        };
        let _ = serde_json::to_writer(out, &names);
        return ("200 OK", JSON);
    };
    let Some(index) = reg.get(name) else {
        // With the reason when it is damaged, or is being built again. Its copies keep what they have.
        let (status, _) = reg.write_missing(out, name, "");
        if status.starts_with("404") {
            return fail(out, status, "index_not_found", "the leader has no index of this name");
        }
        return (status, JSON);
    };
    // Its copies keep what they have until it is whole again.
    if index.is_filling() {
        let why = "the index is being filled from its database";
        return fail(out, "503 Service Unavailable", "index_filling", why);
    }
    let sent = match what {
        Some("state") => send_state(&index, &asked, out),
        Some("file") => index
            .copy_file(asked.copy, asked.name, asked.from, asked.most, out)
            .map(|()| ("200 OK", BYTES)),
        Some("log") => send_log(&index, &asked, out),
        _ => return fail(out, "404 Not Found", "not_found", "route not found"),
    };
    sent.unwrap_or_else(|e| {
        if e.kind() == ErrorKind::NotFound {
            let why = "this file is no longer kept; ask for the state again";
            return fail(out, "410 Gone", "gone", why);
        }
        if e.kind() == ErrorKind::ResourceBusy {
            return fail(out, "503 Service Unavailable", "too_many_copies", &e.to_string());
        }
        // Its text can have a path in it, which is for this server's own log.
        talonsearch_core::log!("talonsearchd: cannot send index '{name}' to a copy: {e}");
        let why = "the leader could not read the index; see its log";
        fail(out, "500 Internal Server Error", "copy_failed", why)
    })
}

fn send_state(index: &Served, asked: &Asked<'_>, out: &mut Vec<u8>) -> std::io::Result<Status> {
    let Some(state) = index.copy_state(asked.copy, STATE_WITHIN)? else {
        write_json_err(out, "preparing", "the leader is still reading its files; ask again");
        return Ok(("503 Service Unavailable", JSON));
    };
    let version = talonsearch_core::VERSION;
    serde_json::to_writer(out, &Sent { format: COPY_FORMAT, version, state: &state })?;
    Ok(("200 OK", JSON))
}

fn send_log(index: &Served, asked: &Asked<'_>, out: &mut Vec<u8>) -> std::io::Result<Status> {
    if asked.wait {
        // A copy waits only when it has every file.
        index.copy_done(asked.copy)?;
        let seen =
            CopyPosition { generation: asked.generation, log: asked.log, log_len: asked.from };
        if index.copy_position() == seen {
            index.wait_for_news(seen, Instant::now() + WAIT);
            if index.copy_position() != seen {
                std::thread::sleep(GATHER);
            }
        }
    }
    out.resize(LOG_HEAD, 0);
    let (len, now) = index.copy_log(asked.copy, asked.log, asked.from, asked.most, out)?;
    let head = [len.unwrap_or(u64::MAX), now.generation, now.log, now.log_len];
    for (to, n) in out.as_chunks_mut::<8>().0.iter_mut().zip(head) {
        *to = n.to_le_bytes();
    }
    Ok(("200 OK", BYTES))
}

/// Lets go of what is kept for copies that are gone, also when nothing is written any more.
pub(crate) fn tend(reg: &Arc<IndexRegistry>) {
    let reg = Arc::clone(reg);
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(5));
        for index in reg.indexes.load().values() {
            index.forget_idle_copies(KEEP_FOR);
        }
    });
}

/// For `GET /health`.
#[derive(Debug, Serialize)]
pub(crate) struct ClusterHealth<'a> {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    leader: Option<&'a str>,
    /// Why a copy does not know now which indexes the leader has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) problem: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    copies: Option<Vec<CopyHealth>>,
}

impl Cluster {
    pub(crate) fn health(&self) -> ClusterHealth<'_> {
        let leader = self.options.leader();
        ClusterHealth {
            role: if leader.is_some() { "copy" } else { "leader" },
            leader,
            problem: leader.and_then(|_| self.looking.problem.lock().clone()),
            copies: leader.map(|_| self.copying.health()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_secret_is_checked_whole_and_never_shown() {
        let secret = "correct-horse-battery";
        let opts = ClusterOptions::new(secret, Some("http://10.0.0.1:7700/")).unwrap();
        assert!(!format!("{opts:?}").contains("horse"));
        let is_in = |h: Option<&str>| opts.secret.is_in(h);
        assert!(is_in(Some("Bearer correct-horse-battery")));
        for wrong in [
            None,
            Some(""),
            Some("correct-horse-battery"),
            Some("Bearer "),
            Some("Bearer correct-horse-batter"),
            Some("Bearer correct-horse-battery1"),
            Some("Bearer Correct-horse-battery"),
            Some("Basic correct-horse-battery"),
        ] {
            assert!(!is_in(wrong), "{wrong:?}");
        }
        for bad in ["", "short-horse", "with a space in it, long", "new\nline-in-the-secret"] {
            let e = ClusterOptions::new(bad, None).unwrap_err();
            assert!(bad.is_empty() || !e.contains(bad), "{e}");
        }
    }

    #[test]
    fn the_address_is_a_host_and_a_port() {
        let url = |u| ClusterOptions::new("0123456789abcdef", Some(u)).map(|o| o.leader.unwrap());
        assert_eq!(url("http://a.example:7700").unwrap(), "http://a.example:7700");
        assert_eq!(url("http://a.example/").unwrap(), "http://a.example:80");
        assert_eq!(url("http://[::1]").unwrap(), "http://[::1]:80");
        assert_eq!(url("http://[::1]:7700").unwrap(), "http://[::1]:7700");
        assert_eq!(url("http://a.example:65535").unwrap(), "http://a.example:65535");
        for bad in
            ["a:65536", "a:", "a:0", "a:http", "a:7700:80", "[::1]:", "[::1]:65536", "[::1]7700"]
        {
            let e = leader_url(&format!("http://{bad}")).unwrap_err();
            assert!(e.contains("no port from 1 to 65535"), "{bad}: {e}");
        }
        for bad in ["::1", ":7700", "[::1", "a]"] {
            leader_url(&format!("http://{bad}")).unwrap_err();
        }
        for bad in [
            "",
            "a:7700",
            "https://a",
            "http://",
            "http://u:hunter2@a",
            "http://a/x",
            "http://a\r\nb",
        ] {
            let e = url(bad).unwrap_err();
            assert!(!e.contains("hunter2"), "{e}");
        }
    }
}
