//! Tests that clients which send slowly, or not at all, do not keep the threads that searches need.

use crate::metrics::SlowLog;
use crate::{
    read_body, BodyRead, ClusterOptions, ConnStream, IndexRegistry, ServerRuntime, HEAD_TIMEOUT,
};
use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use talonsearch_core::{DocInput, IndexSchema};

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SECRET: &str = "the-secret-of-this-test";

fn server(name: &str) -> (SocketAddr, Dir) {
    let dir = std::env::temp_dir().join(format!("talon_slow_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let slow = SlowLog::new(None, false);
    let cluster = Some(ClusterOptions::new(SECRET, None).unwrap());
    let reg = Arc::new(
        IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow, cluster).unwrap(),
    );
    let docs = reg.create_or_build("docs", IndexSchema::default(), None, 1).unwrap();
    docs.upsert_live(DocInput { id: 1, title: "mug".into(), ..DocInput::default() }).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let runtime = ServerRuntime::start(reg).unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            runtime.accept_stream(ConnStream::Tcp(stream));
        }
    });
    (addr, Dir(dir))
}

fn connect(addr: SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).unwrap();
    s.set_nodelay(true).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s
}

fn answer(mut s: TcpStream) -> String {
    let mut text = Vec::new();
    // A server that has closed the connection may have reset it after its answer.
    let _ = s.read_to_end(&mut text);
    String::from_utf8_lossy(&text).into_owned()
}

fn search(addr: SocketAddr) -> String {
    let mut s = connect(addr);
    let get = b"GET /indexes/docs/search?q=mug HTTP/1.1\r\nConnection: close\r\n\r\n";
    s.write_all(get).unwrap();
    answer(s)
}

/// The client gave up waiting for its batch, and commits on another connection.
#[test]
fn a_commit_is_refused_while_a_batch_is_still_coming() {
    let (addr, _dir) = server("overtaken");
    let post = |path: &str, body: &str| {
        let mut s = connect(addr);
        let len = body.len();
        let head = format!("POST /indexes/docs{path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {len}\r\n\r\n");
        s.write_all(head.as_bytes()).unwrap();
        (s, body.to_owned())
    };
    let send = |path: &str, body: &str| {
        let (mut s, body) = post(path, body);
        s.write_all(body.as_bytes()).unwrap();
        answer(s)
    };
    let begun = send("/sync", "");
    let id = begun.split("sync_id\":\"").nth(1).unwrap().split('"').next().unwrap();
    let session = format!("/sync/{id}");
    assert!(send(&session, r#"[{"id":2,"title":"cup"}]"#).contains("200 OK"));
    let (mut batch, body) = post(&session, r#"[{"id":1,"title":"mug"}]"#);
    batch.write_all(&body.as_bytes()[..5]).unwrap();
    thread::sleep(Duration::from_millis(200));
    let refused = send(&format!("{session}/commit"), "");
    assert!(refused.contains("still on its way"), "{refused}");
    batch.write_all(&body.as_bytes()[5..]).unwrap();
    assert!(answer(batch).contains("200 OK"));
    let done = send(&format!("{session}/commit"), "");
    assert!(done.contains(r#""deleted":0"#), "{done}");
    assert!(search(addr).contains(r#""total_hits":1"#));
}

/// More of each kind than there are threads. Each sends `first`, then `more` now and then.
#[test]
fn slow_clients_do_not_keep_searches_waiting() {
    let post = "POST /indexes/docs/documents HTTP/1.1\r\nContent-Length: 67108864\r\n\r\n";
    for (kind, first, more) in [
        ("line", "G", "G"),
        ("headers", "GET / HTTP/1.1\r\n", "X: y\r\n"),
        ("header", "GET / HTTP/1.1\r\nX: ", "y"),
        ("empty", "\r\n", "\r\n"),
        ("body", post, "x"),
        ("silent", post, ""),
    ] {
        let (addr, _dir) = server(kind);
        let clients: Vec<_> = (0..40)
            .map(|_| {
                let mut s = connect(addr);
                s.write_all(first.as_bytes()).unwrap();
                s
            })
            .collect();
        let sending: Vec<_> = clients.iter().map(|s| s.try_clone().unwrap()).collect();
        let done = Arc::new(AtomicBool::new(false));
        let is_done = Arc::clone(&done);
        let sender = thread::spawn(move || {
            while !is_done.load(Ordering::Relaxed) {
                for mut s in &sending {
                    // Fails once the server has closed the connection.
                    let _ = s.write_all(more.as_bytes());
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        assert!(search(addr).contains("\"total_hits\":1"), "{kind}");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(4), "{kind}: {took:?}");
        done.store(true, Ordering::Relaxed);
        drop(clients);
        sender.join().unwrap();
    }
}

/// Also when the last wait for more begins shortly before the time is over.
#[test]
fn a_head_gets_no_more_time_than_it_may_take() {
    let (addr, _dir) = server("head");
    let took = |_| {
        let mut s = connect(addr);
        let started = Instant::now();
        s.write_all(b"G").unwrap();
        thread::sleep(HEAD_TIMEOUT * 5 / 6);
        s.write_all(b"E").unwrap();
        assert!(answer(s).starts_with("HTTP/1.1 408 "));
        started.elapsed()
    };
    // The shortest of a few, as a busy machine can make any of them late.
    let shortest = (0..5).map(took).min().unwrap();
    assert!(shortest >= HEAD_TIMEOUT, "{shortest:?}");
    assert!(shortest < HEAD_TIMEOUT * 3 / 2, "{shortest:?}");
}

/// Slower than the network, but fast enough, and with pauses.
#[test]
fn an_honest_slow_upload_works() {
    let (addr, _dir) = server("honest");
    let text = "word ".repeat(700_000);
    let body = format!("{{\"id\":2,\"title\":\"mug\",\"body\":\"{text}\"}}");
    let head = "POST /indexes/docs/documents HTTP/1.1\r\nConnection: close\r\n";
    let head = format!("{head}Content-Length: {}\r\n\r\n", body.len());
    let mut s = connect(addr);
    let send = |s: &mut TcpStream, part: &str| {
        s.write_all(part.as_bytes()).unwrap();
        thread::sleep(Duration::from_millis(100));
    };
    // In two parts, after an empty line.
    send(&mut s, "\r\n");
    send(&mut s, &head[..50]);
    send(&mut s, &head[50..]);
    let started = Instant::now();
    for part in body.as_bytes().chunks(320 * 1024) {
        send(&mut s, std::str::from_utf8(part).unwrap());
    }
    assert!(started.elapsed() > Duration::from_secs(1));
    assert!(answer(s).contains("\"count\":1"));
    assert!(search(addr).contains("\"total_hits\":2"));
}

#[test]
fn a_client_is_told_why_its_connection_ends() {
    let (addr, _dir) = server("told");
    for start in
        ["GET / HT", "POST /indexes/docs/documents HTTP/1.1\r\nContent-Length: 9\r\n\r\nabc"]
    {
        let mut s = connect(addr);
        s.write_all(start.as_bytes()).unwrap();
        let text = answer(s);
        assert!(text.starts_with("HTTP/1.1 408 ") && text.contains("request_too_slow"), "{text}");
    }
    // One that has not begun a request may take its time.
    let mut s = connect(addr);
    thread::sleep(Duration::from_millis(800));
    s.write_all(b"\r\nGET /health HTTP/1.1\r\nConnection: close\r\n\r\n").unwrap();
    assert!(answer(s).starts_with("HTTP/1.1 200 "));
}

/// A client can say that 64 MiB will come, and send nothing.
#[test]
fn a_body_takes_memory_as_it_comes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    for (sent, most) in [(0, 1 << 20), (100, 1 << 20), (5 << 20, 16 << 20)] {
        let mut client = connect(listener.local_addr().unwrap());
        let (server, _) = listener.accept().unwrap();
        // Fails when a busy machine is so late that the server has given up.
        let sender = thread::spawn(move || client.write_all(&vec![7; sent]));
        let mut reader = BufReader::with_capacity(4096, ConnStream::Tcp(server));
        let mut body = Vec::new();
        assert!(read_body(&mut reader, &mut body, 64 << 20) != BodyRead::Whole);
        assert!(body.capacity() <= most, "{sent} bytes came, {} are taken", body.capacity());
        drop(reader);
        let _ = sender.join().unwrap();
    }
}

/// A client reads the answer only once it has sent everything.
#[test]
fn a_long_question_is_refused_with_the_limit() {
    let (addr, _dir) = server("question");
    let ask = |route: &str, size: usize| {
        let mut s = connect(addr);
        let body = format!("{{\"q\":\"mug\"{}}}", " ".repeat(size - 11));
        let head = format!("POST {route} HTTP/1.1\r\nConnection: close\r\nContent-Length: {size}");
        s.write_all(format!("{head}\r\n\r\n{body}").as_bytes()).unwrap();
        answer(s)
    };
    let most = 4 << 20;
    assert!(ask("/indexes/docs/search", most).contains("\"total_hits\":1"));
    for route in ["search", "complete", "msearch", "documents/get"] {
        for size in [most + 1, 60 << 20] {
            let text = ask(&format!("/indexes/docs/{route}"), size);
            assert!(text.starts_with("HTTP/1.1 413 "), "{route}: {text}");
            assert!(text.contains("4 MiB at most"), "{route}: {text}");
        }
    }
    for route in ["/search", "/complete", "/indexes/docs/flush", "/nothing"] {
        assert!(ask(route, most + 1).starts_with("HTTP/1.1 413 "), "{route}");
    }
    for route in ["/indexes/docs/documents", "/indexes/docs/sync/1", "/indexes/new"] {
        assert!(!ask(route, most + 1).starts_with("HTTP/1.1 413 "), "{route}");
    }
}

fn cluster_request(route: &str, secret: &str, more: &str) -> String {
    format!("GET /cluster/{route} HTTP/1.1\r\nAuthorization: Bearer {secret}\r\n{more}\r\n")
}

#[test]
fn the_secret_is_checked_before_a_body_is_read() {
    let (addr, _dir) = server("unknown");
    for secret in ["", "wrong", "the-secret-of-this-tesT", "the-secret-of-this-test1"] {
        let mut s = connect(addr);
        let request = cluster_request("indexes", secret, "Content-Length: 67108864\r\n");
        s.write_all(request.as_bytes()).unwrap();
        // Whoever waits for the body, which never comes, answers 408.
        let text = answer(s);
        assert!(text.starts_with("HTTP/1.1 401 "), "{text}");
    }
    // No copy sends one.
    let mut s = connect(addr);
    s.write_all(cluster_request("indexes", SECRET, "Content-Length: 9\r\n").as_bytes()).unwrap();
    assert!(answer(s).starts_with("HTTP/1.1 400 "));
}

/// The first request of a connection too, and one that waits for a write or whose answer is not read.
#[test]
fn copies_never_use_the_threads_of_searches() {
    let (addr, _dir) = server("copies");
    let state = {
        let mut s = connect(addr);
        let ask = cluster_request("indexes/docs/state?copy=1", SECRET, "Connection: close\r\n");
        s.write_all(ask.as_bytes()).unwrap();
        answer(s)
    };
    let number = |name: &str| -> u64 {
        let at = state.find(&format!("\"{name}\":")).unwrap() + name.len() + 3;
        let digits = state[at..].bytes().take_while(u8::is_ascii_digit).count();
        state[at..at + digits].parse().unwrap()
    };
    let (generation, log, len) = (number("generation"), number("log"), number("log_len"));
    let wait = format!(
        "indexes/docs/log?copy=1&wait=1&generation={generation}&log={log}&from={len}&most=9"
    );
    let searches_beside = |_| {
        let sent = Instant::now();
        let ask = |_| {
            let mut s = connect(addr);
            s.write_all(cluster_request(&wait, SECRET, "").as_bytes()).unwrap();
            s
        };
        let clients: Vec<_> = (0..40).map(ask).collect();
        thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        for _ in 0..20 {
            assert!(search(addr).contains("\"total_hits\":1"));
        }
        let took = started.elapsed();
        for mut s in clients {
            let mut head = [0; 15];
            s.read_exact(&mut head).unwrap();
            assert_eq!(&head, b"HTTP/1.1 200 OK");
            assert!(sent.elapsed() > Duration::from_millis(900), "it did not wait");
        }
        took
    };
    // Each client waits for a second. A busy machine can make any of the attempts slow.
    let shortest = (0..5).map(searches_beside).find(|t| *t < Duration::from_millis(500));
    assert!(shortest.is_some());
}

#[test]
fn only_so_many_connections_of_copies_are_taken() {
    let (addr, _dir) = server("many");
    let ask = |s: &mut TcpStream| {
        s.write_all(cluster_request("indexes", SECRET, "").as_bytes()).unwrap();
        let mut head = [0; 12];
        s.read_exact(&mut head).unwrap();
        String::from_utf8_lossy(&head).into_owned()
    };
    // The first ones are closed when the others take longer than `HEAD_TIMEOUT`, as on a busy machine.
    let refuses_one_more = || {
        let mut taken = Vec::new();
        for _ in 0..crate::cluster::MAX_CONNECTIONS {
            taken.push(connect(addr));
            ask(taken.last_mut().unwrap());
        }
        let last = ask(&mut connect(addr));
        assert!(search(addr).contains("\"total_hits\":1"));
        last == "HTTP/1.1 503"
    };
    assert!((0..20).any(|_| refuses_one_more()));
    let started = Instant::now();
    while ask(&mut connect(addr)) != "HTTP/1.1 200" {
        assert!(started.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(10));
    }
}
