//! `/indexes/:name/ids`: the IDs of all documents that a search matches.

use crate::{
    bad_search, push_cors, read_query_string, refuse, write_failed, write_json_err,
    write_unanswered, ConnGuard, HttpReply, IndexRegistry, Served, INDEX_DAMAGED,
};
use std::io::{ErrorKind, Write};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use talonsearch_core::{read_asked, DocMapper, IdsRequest, MatchingIds, SearchRequest};

pub(crate) const OPTIONS: &str =
    "q, limit, allow_typos, strict_syntax, default_operator, prefix_last_term, include_private, include_scores, typed_words_first, search_timeout_ms, weights";
/// An answer up to this size is sent like any other. Of a larger one, only so much is made at a time.
const PIECE: usize = 64 * 1024;
/// Large answers under way at once. Each keeps a bit for every document, and the files of its state of
/// the index.
const MOST_AT_ONCE: usize = 64;
/// A client that reads so slowly keeps those for nothing.
const TIME_TO_READ: Duration = Duration::from_secs(300);
/// With what a cache must know: one address has both forms.
const PACKED_TYPE: &str = "Content-Type: application/octet-stream\r\nVary: Accept";
const JSON_TYPE: &str = "Content-Type: application/json\r\nVary: Accept";
const JSON_NUMERIC_TYPE: &str =
    "Content-Type: application/json\r\nVary: Accept\r\nX-TalonSearch-Id-Type: number";

/// An answer over `PIECE`, of which the first piece is made and others follow.
pub(crate) struct Answer {
    found: MatchingIds,
    is_packed: bool,
    /// How long the packed form is.
    length: u64,
    piece: Vec<u8>,
    /// Set by the request that asks.
    pub(crate) close: bool,
    pub(crate) is_http_10: bool,
    _place: ConnGuard,
}

/// How much a client wants each form of an answer, from its `Accept` headers.
#[derive(Clone, Copy, Default)]
pub(crate) struct Accepted {
    packed: f32,
    json: f32,
}

impl Accepted {
    /// Reads one header, such as `application/json, application/octet-stream;q=0.5`.
    pub(crate) fn add(&mut self, header: &str) {
        for range in header.split(',') {
            let mut parts = range.split(';').map(str::trim);
            let name = parts.next().unwrap_or("");
            let wanted = if name.eq_ignore_ascii_case("application/octet-stream") {
                &mut self.packed
            } else if name.eq_ignore_ascii_case("application/json") {
                &mut self.json
            } else {
                continue;
            };
            let weight = parts.find_map(|p| p.strip_prefix("q=").or_else(|| p.strip_prefix("Q=")));
            *wanted = weight.map_or(1.0, |q| q.parse().unwrap_or(0.0));
        }
    }

    /// Only for a client that names the packed form, and does not like JSON better.
    fn is_packed(self) -> bool {
        self.packed > 0.0 && self.packed >= self.json
    }
}

/// Reads the body of `POST /indexes/:name/ids`. The error is the text for the caller.
pub fn parse_http_ids_body(
    body: &[u8],
    mapper: &DocMapper,
) -> Result<(SearchRequest, Option<u64>), String> {
    read_asked::<IdsRequest>(body).map_err(|e| bad_search(&e))?.into_search(mapper)
}

/// Like [`parse_http_ids_body`], also returning whether `include_scores` was requested.
pub fn parse_http_ids_body_with_scores(
    body: &[u8],
    mapper: &DocMapper,
) -> Result<(SearchRequest, Option<u64>, bool), String> {
    read_asked::<IdsRequest>(body).map_err(|e| bad_search(&e))?.into_search_with_scores(mapper)
}

/// Adds the next piece to `out`, which is then no longer than `PIECE`. Returns whether there is more.
fn next_piece(
    found: &mut MatchingIds,
    is_packed: bool,
    out: &mut Vec<u8>,
) -> std::io::Result<bool> {
    if is_packed {
        Ok(found.write_packed(out, PIECE))
    } else {
        found.write_json(out, PIECE)
    }
}

/// Finds the IDs and writes a small answer to `out`. A large one comes back in `large`.
pub(crate) fn dispatch(
    reg: &IndexRegistry,
    (name, index, mapper): (&str, &Served, &DocMapper),
    asked: Result<&[u8], &str>,
    accepted: Accepted,
    out: &mut Vec<u8>,
    large: &mut Option<Answer>,
) -> HttpReply {
    let asked = match asked {
        Ok(body) => parse_http_ids_body_with_scores(body, mapper),
        Err(query) => read_query_string::<IdsRequest>(query, mapper, OPTIONS)
            .and_then(|asked| asked.into_search_with_scores(mapper)),
    };
    let (mut req, limit, include_scores) = match asked {
        Ok(asked) => asked,
        Err(msg) => {
            write_json_err(out, "invalid_query", &msg);
            return refuse(reg);
        }
    };
    let started = Instant::now();
    req.deadline = Some(reg.deadline());
    let mut found = match if include_scores {
        index.search_ids_scored(&req, limit)
    } else {
        index.search_ids(&req, limit)
    } {
        Ok(found) => found,
        Err(e) => {
            reg.slow.add(name, mapper, &req, started.elapsed(), Err(&e));
            return write_unanswered(reg, out, &e);
        }
    };
    let took = started.elapsed();
    index.times.add(&req.query, took);
    req.limit = found.left() as usize;
    reg.slow.add(name, mapper, &req, took, Ok(found.total()));

    // Scored IDs always stream as JSON so large score arrays stay within the `PIECE` budget.
    let is_packed = accepted.is_packed() && !found.are_texts() && !found.has_scores();
    let is_numeric = !found.are_texts();
    let mut length = 0;
    if is_packed {
        let head = found.packed_head();
        length = 8 * (head.len() as u64 + found.left());
        out.extend(head.iter().flat_map(|word| word.to_ne_bytes()));
    }
    let has_more = match next_piece(&mut found, is_packed, out) {
        Ok(has_more) => has_more,
        Err(e) => return write_failed(out, INDEX_DAMAGED, &e),
    };
    if has_more {
        let before = reg.id_answers.fetch_add(1, Ordering::AcqRel);
        let place = ConnGuard(Arc::clone(&reg.id_answers));
        if before >= MOST_AT_ONCE {
            write_json_err(
                out,
                "server_busy",
                "too many large answers with IDs at once; try again, or narrow the search",
            );
            return ("503 Service Unavailable", None);
        }
        *large = Some(Answer {
            found,
            is_packed,
            length,
            piece: std::mem::take(out),
            close: false,
            is_http_10: false,
            _place: place,
        });
    }
    (
        "200 OK",
        Some(if is_packed {
            PACKED_TYPE
        } else if is_numeric {
            JSON_NUMERIC_TYPE
        } else {
            JSON_TYPE
        }),
    )
}

impl Answer {
    /// Sends the answer and says whether the connection can be used again. After an error it must be
    /// closed, which tells the client that the answer is not whole.
    pub(crate) fn send(self, out: &mut impl Write, cors: Option<&str>) -> std::io::Result<bool> {
        self.send_until(out, cors, Instant::now() + TIME_TO_READ)
    }

    fn send_until(
        mut self,
        out: &mut impl Write,
        cors: Option<&str>,
        end: Instant,
    ) -> std::io::Result<bool> {
        // HTTP/1.0 has no chunks. There the end of the connection ends the answer.
        let in_chunks = !self.is_packed && !self.is_http_10;
        let close = self.close || !self.is_packed && self.is_http_10;
        let mut head = Vec::with_capacity(512);
        let connection = if close { "close" } else { "keep-alive" };
        write!(head, "HTTP/1.1 200 OK\r\nConnection: {connection}\r\n")?;
        if self.is_packed {
            write!(head, "{PACKED_TYPE}\r\nContent-Length: {}\r\n", self.length)?;
        } else {
            let content = if self.found.are_texts() { JSON_TYPE } else { JSON_NUMERIC_TYPE };
            write!(head, "{content}\r\n")?;
            if in_chunks {
                head.extend(b"Transfer-Encoding: chunked\r\n");
            }
        }
        push_cors(&mut head, cors);
        head.extend(b"\r\n");

        let mut write = |mut bytes: &[u8]| {
            while !bytes.is_empty() {
                if Instant::now() > end {
                    return Err(ErrorKind::TimedOut.into());
                }
                match out.write(bytes) {
                    Ok(0) => return Err(ErrorKind::WriteZero.into()),
                    Ok(n) => bytes = &bytes[n..],
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        };
        let mut more = true;
        // In one piece with what goes around it, as TCP can hold small writes back.
        let mut frame = head;
        loop {
            let piece = std::mem::take(&mut self.piece);
            if in_chunks {
                frame.extend(format!("{:x}\r\n", piece.len()).as_bytes());
            }
            frame.extend(piece);
            if in_chunks {
                frame.extend(b"\r\n");
                if !more {
                    frame.extend(b"0\r\n\r\n");
                }
            }
            write(&frame)?;
            if !more {
                break;
            }
            frame.clear();
            more = next_piece(&mut self.found, self.is_packed, &mut self.piece)?;
        }
        Ok(!close)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use talonsearch_core::{DocInput, FieldList, IndexSchema, TalonEngine};

    fn schema(texts: bool) -> IndexSchema {
        let id = if texts { "text_id" } else { "id" };
        let fields = [("id", id), ("title", "title"), ("body", "text")];
        IndexSchema { fields: FieldList::new(fields).unwrap(), ..IndexSchema::default() }
    }

    /// What a client gets: the head, and the body without what goes around its chunks.
    fn read(raw: &[u8]) -> (String, Vec<u8>) {
        let end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let (head, mut rest) = (String::from_utf8(raw[..end].to_vec()).unwrap(), &raw[end..]);
        if !head.contains("chunked") {
            return (head, rest.to_vec());
        }
        let mut body = Vec::new();
        loop {
            let line = rest.windows(2).position(|w| w == b"\r\n").unwrap();
            let size = std::str::from_utf8(&rest[..line]).unwrap();
            let size = usize::from_str_radix(size, 16).unwrap();
            body.extend(&rest[line + 2..][..size]);
            assert_eq!(&rest[line + 2 + size..][..2], b"\r\n");
            rest = &rest[line + 4 + size..];
            if size == 0 {
                assert_eq!(rest, b"");
                return (head, body);
            }
        }
    }

    #[test]
    fn a_large_answer_arrives_whole_or_ends_with_an_error() {
        let dir = std::env::temp_dir().join(format!("talon_http_ids_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let ids: Vec<u64> = (0..30_000).map(|i| i * 1_000_003).collect();
        let doc = |&id| DocInput { id, title: "mug".to_owned(), ..DocInput::default() };
        engine.upsert_batch_live(ids.iter().map(doc).collect()).unwrap();
        let answer = |is_packed: bool, is_http_10| {
            let asked = br#"{"q":"mug"}"#;
            let (req, limit) = parse_http_ids_body(asked, engine.mapper()).unwrap();
            let mut found = engine.search_ids(&req, limit).unwrap();
            let (mut piece, head) = (Vec::new(), found.packed_head());
            let length = 8 * (head.len() as u64 + found.left());
            if is_packed {
                piece.extend(head.iter().flat_map(|w| w.to_ne_bytes()));
            }
            assert!(next_piece(&mut found, is_packed, &mut piece).unwrap());
            let place = ConnGuard(Arc::new(AtomicUsize::new(1)));
            Answer { found, is_packed, length, piece, close: false, is_http_10, _place: place }
        };
        let mut out = Vec::new();
        assert!(answer(false, false).send(&mut out, Some("https://a.test")).unwrap());
        let (head, json) = read(&out);
        assert!(head.contains("Access-Control-Allow-Origin: https://a.test\r\n"), "{head}");
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(json, serde_json::json!({ "total_hits": 30_000, "ids": ids }));

        let mut old = Vec::new();
        assert!(!answer(false, true).send(&mut old, None).unwrap());
        let (head, body) = read(&old);
        assert!(head.contains("Connection: close\r\n") && !head.contains("chunked"), "{head}");
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap(), json);

        let mut packed = Vec::new();
        assert!(answer(true, false).send(&mut packed, None).unwrap());
        let (head, body) = read(&packed);
        assert!(head.contains(&format!("Content-Length: {}\r\n", body.len())), "{head}");
        let words: Vec<u64> =
            body.chunks(8).map(|w| u64::from_le_bytes(w.try_into().unwrap())).collect();
        assert_eq!(words[1 + words[0] as usize / 8..], ids);

        let late = answer(true, false).send_until(&mut Vec::new(), None, Instant::now());
        assert_eq!(late.unwrap_err().kind(), ErrorKind::TimedOut);
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Neither the thread nor the documents of an answer wait for a client that is gone.
    #[cfg(unix)]
    #[test]
    fn a_client_that_gives_up_ends_its_answer_at_once() {
        use crate::{metrics::SlowLog, ConnStream, ServerRuntime};
        use std::io::Read;
        use std::os::unix::net::UnixStream;
        let dir = std::env::temp_dir().join(format!("talon_gives_up_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let slow = SlowLog::new(None, false);
        let reg = IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow);
        let mut reg = reg.unwrap();
        // A machine that stands still for a moment must not end the searches.
        reg.search_timeout_ms = 60_000;
        let reg = Arc::new(reg);
        let docs = reg.create_or_build("a", IndexSchema::default(), None, 1).unwrap();
        // More than the buffers of a connection hold.
        for part in 0..6 {
            let doc = |i| DocInput { id: u64::MAX - part * 100_000 - i, ..DocInput::default() };
            docs.upsert_batch_live((0..100_000).map(doc).collect()).unwrap();
        }
        let runtime = ServerRuntime::start(Arc::clone(&reg)).unwrap();
        let under_way = || reg.id_answers.load(Ordering::Relaxed);
        for reads in [0, 1_000_000] {
            let clients: Vec<UnixStream> = (0..8)
                .map(|_| {
                    let (mut client, server) = UnixStream::pair().unwrap();
                    runtime.accept_stream(ConnStream::Unix(server));
                    client.write_all(b"GET /indexes/a/ids?q=* HTTP/1.1\r\n\r\n").unwrap();
                    client.read_exact(&mut vec![0; reads]).unwrap();
                    client
                })
                .collect();
            let started = Instant::now();
            while under_way() < 8 && started.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(100));
            if under_way() != 8 {
                let got = clients.iter().map(|mut client| {
                    client.set_nonblocking(true).unwrap();
                    let mut head = [0; 300];
                    let n = client.read(&mut head).unwrap_or(0);
                    String::from_utf8_lossy(&head[..n]).into_owned()
                });
                panic!("not all of them wait for their clients: {:#?}", got.collect::<Vec<_>>());
            }
            let gave_up = Instant::now();
            drop(clients);
            while under_way() > 0 && gave_up.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(gave_up.elapsed() < Duration::from_secs(2), "{:?}", gave_up.elapsed());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A server that is asked over sockets of its own, with an index `a`.
    #[cfg(unix)]
    struct Server {
        reg: Arc<IndexRegistry>,
        runtime: Arc<crate::ServerRuntime>,
        dir: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl Server {
        fn new(name: &str, schema: IndexSchema, mut docs: Vec<DocInput>) -> Self {
            let dir = std::env::temp_dir().join(format!("talon_{name}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let slow = crate::metrics::SlowLog::new(None, false);
            let reg = IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow);
            let reg = Arc::new(reg.unwrap());
            let index = reg.create_or_build("a", schema, None, 1).unwrap();
            if index.mapper().has_string_ids() {
                for doc in &mut docs {
                    doc.id = index
                        .mapper()
                        .parse_id(&serde_json::Value::String(doc.key.clone()))
                        .unwrap()
                        .0;
                }
            }
            index.upsert_batch_live(docs).unwrap();
            index.flush_l0(1).unwrap();
            let runtime = crate::ServerRuntime::start(Arc::clone(&reg)).unwrap();
            Self { reg, runtime, dir }
        }

        /// The head and the body of the answer to `GET /indexes/a/ids`.
        fn get(&self, query: &str, header: &str) -> (String, Vec<u8>) {
            use std::io::Read;
            let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            self.runtime.accept_stream(crate::ConnStream::Unix(server));
            let head = format!("GET /indexes/a/ids?{query} HTTP/1.1\r\nConnection: close\r\n");
            client.write_all(format!("{head}{header}\r\n").as_bytes()).unwrap();
            let mut raw = Vec::new();
            client.read_to_end(&mut raw).unwrap();
            read(&raw)
        }
    }

    #[cfg(unix)]
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Also one whose last piece is what makes it large, as it can keep a thread as long as any other.
    #[cfg(unix)]
    #[test]
    fn every_answer_over_64_kib_needs_a_place() {
        let packed = "Accept: application/octet-stream\r\n";
        let docs = (0..9_000).map(|id| DocInput { id, ..DocInput::default() }).collect();
        let numbers = Server::new("places", IndexSchema::default(), docs);
        let key = |i| format!("{i:0>500}");
        let docs = (0..300).map(|i| DocInput { id: i, key: key(i), ..DocInput::default() });
        let schema = schema(true);
        let texts = Server::new("places_texts", schema, docs.collect());
        // 32 bytes come before the IDs.
        let most = (PIECE - 32) / 8;
        for (places, over) in [(0, "200 OK"), (MOST_AT_ONCE, "503 Service Unavailable")] {
            numbers.reg.id_answers.store(places, Ordering::Relaxed);
            texts.reg.id_answers.store(places, Ordering::Relaxed);
            let (head, body) = numbers.get(&format!("q=*&limit={most}"), packed);
            assert!(head.contains("200 OK") && body.len() == PIECE, "{} {head}", body.len());
            let (head, body) = numbers.get(&format!("q=*&limit={}", most + 1), packed);
            assert!(head.contains(over), "{head}");
            assert!(places > 0 || head.contains("\r\nVary: Accept\r\n"), "{head}");
            assert!(places > 0 || body.len() == PIECE + 8, "{} {head}", body.len());
            let (head, body) = texts.get("q=*", "");
            assert!(head.contains(over), "{head}");
            let answer: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(places > 0 || answer["ids"].as_array().unwrap().len() == 300);
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_answer_has_the_form_that_the_client_takes() {
        let doc = DocInput { id: 7, ..DocInput::default() };
        let server = Server::new("accept", IndexSchema::default(), vec![doc]);
        for (accept, is_packed) in [
            ("", false),
            ("Accept: */*\r\n", false),
            ("Accept: application/octet-stream\r\n", true),
            ("accept: text/html, Application/Octet-Stream ; q=0.5\r\n", true),
            ("Accept: application/json, application/octet-stream;q=0\r\n", false),
            ("Accept: application/json, application/octet-stream;q=0.5\r\n", false),
            ("Accept: application/json;q=0.5\r\nAccept: application/octet-stream\r\n", true),
            ("Accept: application/octet-stream;q=0.000\r\n", false),
            ("Accept: application/octet-streams\r\n", false),
        ] {
            let (head, _) = server.get("q=*", accept);
            assert_eq!(head.contains(PACKED_TYPE), is_packed, "{accept}{head}");
            assert!(head.contains("\r\nVary: Accept\r\n"), "{head}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_limit_in_a_query_string_can_be_encoded() {
        let docs = (0..5).map(|id| DocInput { id, ..DocInput::default() }).collect();
        let server = Server::new("encoded", IndexSchema::default(), docs);
        for (limit, ids) in [("%31", Some(1)), ("1", Some(1)), ("%30", Some(0)), ("", Some(5))] {
            let (head, body) = server.get(&format!("q=*&limit={limit}"), "");
            let answer: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(answer["ids"].as_array().map(Vec::len), ids, "{limit}: {head}{answer}");
        }
        for limit in ["%3", "%zz", "%2D1", "x"] {
            let (head, _) = server.get(&format!("q=*&limit={limit}"), "");
            assert!(head.contains("400 Bad Request"), "{limit}: {head}");
        }
    }

    /// While a client reads slowly, one piece waits in memory for each answer under way.
    #[test]
    fn no_piece_is_larger_than_64_kib() {
        let dir = std::env::temp_dir().join(format!("talon_pieces_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Many bytes that JSON escapes, and numbers that lie between those of other segments.
        let key = |i: u64| format!("{i:0>8}{}", "\u{1}\"".repeat(252));
        for texts in [true, false] {
            let schema = schema(texts);
            let engine = TalonEngine::create_empty(&dir, schema).unwrap();
            let count = if texts { 700 } else { 9_000 };
            let doc = |i: u64| {
                if texts {
                    let (id, key) =
                        engine.mapper().parse_id(&serde_json::Value::String(key(i))).unwrap();
                    DocInput { id, key, ..DocInput::default() }
                } else {
                    DocInput { id: u64::MAX - i, ..DocInput::default() }
                }
            };
            for part in 0..4 {
                let docs = (0..count).map(|i| doc(i * 4 + part)).collect();
                engine.upsert_batch_live(docs).unwrap();
                if part < 3 {
                    engine.flush_l0(1).unwrap();
                }
            }
            let (req, limit) = parse_http_ids_body(br#"{"q":"*"}"#, engine.mapper()).unwrap();
            for is_packed in [false, true].into_iter().filter(|p| !p || !texts) {
                let mut found = engine.search_ids(&req, limit).unwrap();
                let (mut all, mut more) = (Vec::new(), true);
                while more {
                    let mut piece = Vec::new();
                    more = next_piece(&mut found, is_packed, &mut piece).unwrap();
                    assert!(piece.len() <= PIECE, "{} bytes", piece.len());
                    assert!(!more || piece.len() > PIECE / 2, "{} bytes", piece.len());
                    all.extend(piece);
                }
                if is_packed {
                    let ids = all.chunks(8).map(|w| u64::from_le_bytes(w.try_into().unwrap()));
                    assert!(ids.eq((0..count * 4).rev().map(|i| u64::MAX - i)));
                    continue;
                }
                let answer: serde_json::Value = serde_json::from_slice(&all).unwrap();
                let ids = answer["ids"].as_array().unwrap();
                if texts {
                    let mut got: Vec<&str> = ids.iter().filter_map(|id| id.as_str()).collect();
                    got.sort_unstable();
                    assert!(got.into_iter().map(str::to_owned).eq((0..count * 4).map(key)));
                } else {
                    let ids = ids.iter().filter_map(serde_json::Value::as_u64);
                    assert!(ids.eq((0..count * 4).rev().map(|i| u64::MAX - i)));
                }
            }
            drop(engine);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// They come before the IDs and count as part of the first piece.
    #[test]
    fn near_words_do_not_make_an_answer_large() {
        let dir = std::env::temp_dir().join(format!("talon_long_words_{}", std::process::id()));
        let marks = "\u{301}".repeat(40_000);
        // The marks are gone before a word is looked up, in a search and in a document.
        for (typed, written) in [(&*marks, ""), ("", &*marks), ("", "")] {
            let _ = std::fs::remove_dir_all(&dir);
            let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
            let title = format!("a{written}ttendance");
            engine.upsert_live(DocInput { id: 1, title, ..DocInput::default() }).unwrap();
            let q = format!("a{typed}tendance");
            let asked = serde_json::json!({ "q": q, "allow_typos": true, "limit": 0 });
            let asked = serde_json::to_vec(&asked).unwrap();
            let (req, limit) = parse_http_ids_body(&asked, engine.mapper()).unwrap();
            let find = || engine.search_ids(&req, limit).unwrap();
            assert_eq!(find().total(), u64::from(typed.is_empty()));
            let mut json = Vec::new();
            assert!(!next_piece(&mut find(), false, &mut json).unwrap());
            let packed = 8 * find().packed_head().len();
            assert!(json.len() < PIECE && packed < PIECE, "{} and {packed} bytes", json.len());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn scored_ids_return_ranked_packed_or_json() {
        let docs = vec![
            DocInput {
                id: 1,
                title: "Plain cup".into(),
                body: "a mug".into(),
                ..Default::default()
            },
            DocInput {
                id: 9,
                title: "Ceramic mug".into(),
                body: "hot mug".into(),
                ..Default::default()
            },
        ];
        let server = Server::new("scored_ids", IndexSchema::default(), docs);
        let (head, body) = server.get("q=mug&include_scores=true", "");
        assert!(head.contains("200 OK"), "{head}");
        assert!(head.contains(JSON_TYPE), "{head}");
        let answer: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(answer["total_hits"], 2);
        assert_eq!(answer["ids"], serde_json::json!([9, 1]));
        let scores = answer["scores"].as_array().unwrap();
        assert_eq!(scores.len(), 2);
        assert!(scores[0].as_f64().unwrap() > scores[1].as_f64().unwrap());

        // Clients requesting packed format still receive streamed JSON for scored queries so
        // large score arrays stay within the `PIECE` streaming budget.
        let (head, body) =
            server.get("q=mug&include_scores=true", "Accept: application/octet-stream\r\n");
        assert!(head.contains("200 OK"), "{head}");
        assert!(head.contains(JSON_NUMERIC_TYPE), "{head}");
        let packed_req_answer: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(packed_req_answer["total_hits"], 2);
        assert_eq!(packed_req_answer["ids"], serde_json::json!([9, 1]));
        let pscores = packed_req_answer["scores"].as_array().unwrap();
        assert_eq!(pscores.len(), 2);
        assert!(pscores[0].as_f64().unwrap() > pscores[1].as_f64().unwrap());

        // Empty numeric scored response still advertises numeric IDs via header.
        let (head, body) =
            server.get("q=nomatch&include_scores=true", "Accept: application/octet-stream\r\n");
        assert!(head.contains("200 OK"), "{head}");
        assert!(head.contains(JSON_NUMERIC_TYPE), "{head}");
        let empty: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(empty["ids"], serde_json::json!([]));
        assert_eq!(empty["scores"], serde_json::json!([]));

        // Primary `id` filter works via query string on `/ids` too.
        let (head, body) = server.get("q=mug&id=1&include_scores=true", "");
        assert!(head.contains("200 OK"), "{head}");
        let filtered: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(filtered["ids"], serde_json::json!([1]));
    }

    #[test]
    fn large_scored_answer_stays_within_piece_budget() {
        let dir =
            std::env::temp_dir().join(format!("talon_ids_large_scored_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let eng = TalonEngine::open_or_create(&dir, IndexSchema::default()).unwrap();
        let docs: Vec<DocInput> = (1..=12_000u64)
            .map(|id| DocInput { id, title: format!("mug {id}"), ..Default::default() })
            .collect();
        eng.upsert_batch_live(docs).unwrap();
        let asked =
            serde_json::to_vec(&serde_json::json!({ "q": "mug", "include_scores": true })).unwrap();
        let (req, limit, include_scores) =
            parse_http_ids_body_with_scores(&asked, eng.mapper()).unwrap();
        assert!(include_scores);
        let mut found = eng.search_ids_scored(&req, limit).unwrap();
        let mut full = Vec::new();
        let mut pieces = 0usize;
        loop {
            let mut piece = Vec::new();
            let more = next_piece(&mut found, false, &mut piece).unwrap();
            assert!(piece.len() <= PIECE, "piece exceeded PIECE: {}", piece.len());
            full.extend_from_slice(&piece);
            pieces += 1;
            if !more {
                break;
            }
        }
        assert!(pieces > 1, "expected multi-piece streaming");
        let parsed: serde_json::Value = serde_json::from_slice(&full).unwrap();
        assert_eq!(parsed["ids"].as_array().unwrap().len(), 12_000);
        assert_eq!(parsed["scores"].as_array().unwrap().len(), 12_000);
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn cors_exposes_numeric_id_type_header_on_scored_ids() {
        use std::io::Read;
        let dir =
            std::env::temp_dir().join(format!("talon_ids_cors_expose_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let slow = crate::metrics::SlowLog::new(None, false);
        let reg = Arc::new(
            IndexRegistry::open(
                dir.clone(),
                false,
                false,
                Vec::new(),
                Some("https://app.example.com".to_owned()),
                slow,
            )
            .unwrap(),
        );
        let index = reg.create_or_build("a", IndexSchema::default(), None, 1).unwrap();
        index
            .upsert_batch_live(vec![DocInput { id: 1, title: "mug".into(), ..DocInput::default() }])
            .unwrap();
        let runtime = crate::ServerRuntime::start(Arc::clone(&reg)).unwrap();
        let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        runtime.accept_stream(crate::ConnStream::Unix(server));
        client
            .write_all(
                b"GET /indexes/a/ids?q=nomatch&include_scores=true HTTP/1.1\r\nHost: 127.0.0.1:7700\r\nOrigin: https://app.example.com\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut raw = Vec::new();
        client.read_to_end(&mut raw).unwrap();
        let (head, body) = read(&raw);
        assert!(head.contains("200 OK"), "{head}");
        assert!(head.contains("X-TalonSearch-Id-Type: number\r\n"), "{head}");
        assert!(
            head.contains("Access-Control-Expose-Headers: X-TalonSearch-Id-Type\r\n"),
            "{head}"
        );
        let answer: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(answer["ids"], serde_json::json!([]));
        assert_eq!(answer["scores"], serde_json::json!([]));
        drop((runtime, reg));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
