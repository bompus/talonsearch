//! Reads and writes a store in an S3 bucket.
//!
//! Nothing a service answers is trusted: sizes are limited, and names must be of what was asked for.
//! No key, token or signature gets into a message: `Keys` cannot be printed, and of a refusal only the
//! status, the time and a code that is known here are shown.

use crate::backup::{hex, time_name};
use crate::config::fail;
use ring::{digest, hmac};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::env::{self, VarError};
use std::fmt::Write as _;
use std::hash::{BuildHasher as _, RandomState};
use std::io::{self, ErrorKind, Read, Seek};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use talonsearch_cdc_common::http::{Client, Method, Response};
use talonsearch_cdc_common::percent_decode;

/// For connecting, and for every wait.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Over 100,000 files in the list of a backup.
const MAX_OBJECT: usize = 16 << 20;
/// A page has up to 1000 names of up to 1024 bytes.
const MAX_PAGE: usize = 8 << 20;
/// Of all pages of one listing.
const MAX_LISTING: usize = 256 << 20;
const MAX_PAGES: usize = 10_000;
const MAX_REFUSAL: u64 = 64 << 10;
/// Services refuse a request that is this far from their own time, or a little further.
const CLOCK_OFF: u64 = 5 * 60;
/// What a refusal may say. Any other code is left out, as it could repeat what was sent.
const CODES: [&str; 25] = [
    "AccessDenied",
    "AuthorizationHeaderMalformed",
    "BadDigest",
    "BadRequest",
    "EntityTooLarge",
    "ExpiredToken",
    "InternalError",
    "InvalidAccessKeyId",
    "InvalidArgument",
    "InvalidBucketName",
    "InvalidRequest",
    "InvalidToken",
    "MethodNotAllowed",
    "NoSuchBucket",
    "NoSuchKey",
    "NotImplemented",
    "PermanentRedirect",
    "QuotaExceeded",
    "RequestTimeTooSkewed",
    "RequestTimeout",
    "ServiceUnavailable",
    "SignatureDoesNotMatch",
    "SlowDown",
    "TemporaryRedirect",
    "XAmzContentSHA256Mismatch",
];
/// Of the error for an object that is not there. `NotFound` would pass for a backup that was deleted a
/// moment ago, and it would go unlisted.
pub(crate) const GONE: ErrorKind = ErrorKind::StaleNetworkFileHandle;
/// The SHA-256 of no body.
const NO_BODY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// What a request sends: a reader, how many bytes, and their SHA-256.
type Sent<'a> = (&'a mut dyn Read, u64, &'a str);

type Env<'a> = &'a dyn Fn(&str) -> io::Result<Option<String>>;

/// Everything under one path of a bucket.
pub(crate) struct Bucket {
    name: String,
    /// Empty, or with a slash at its end.
    path: String,
    client: RefCell<Client>,
    /// Whether the service has ever answered. If not, its address may be wrong.
    reached: Cell<bool>,
    keys: Keys,
    /// `thread::sleep`, except in tests.
    pause: fn(Duration),
}

impl Bucket {
    /// `at` is `s3://bucket[/path][?endpoint=https://host&region=name]`. The path is taken as it is
    /// written. What is left out, and the keys, are read from the environment.
    pub(crate) fn new(at: &str) -> io::Result<Self> {
        Self::with_env(at, &|name| match env::var(name) {
            Ok(value) => Ok(Some(value).filter(|v| !v.is_empty())),
            Err(VarError::NotPresent) => Ok(None),
            Err(VarError::NotUnicode(_)) => Err(fail(format!("{name} is not valid text"))),
        })
    }

    fn with_env(at: &str, env: Env) -> io::Result<Self> {
        let (place, query) = at.split_once('?').map_or((at, None), |(p, q)| (p, Some(q)));
        let place = place.strip_prefix("s3://").unwrap_or(place);
        let (name, path) = place.split_once('/').unwrap_or((place, ""));
        // Wrong parts are not repeated, as they may hold a key.
        if name.contains([':', '@']) {
            return Err(fail("the address has a user or a key in it; put the keys in AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY"));
        }
        if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) || !is_plain(name) {
            return Err(fail("the address must start with s3:// and the name of a bucket"));
        }
        let has_path = !path.is_empty();
        let mut path = path.strip_suffix('/').unwrap_or(path).to_owned();
        if has_path {
            if path.split('/').any(|p| matches!(p, "" | "." | ".."))
                || path.contains(char::is_control)
            {
                return Err(fail("the path in the address must not have empty parts, `.`, `..` or control characters"));
            }
            path.push('/');
        }

        let (mut endpoint, mut region) = (None, None);
        for part in query.into_iter().flat_map(|q| q.split('&')) {
            let (setting, value) = part.split_once('=').unwrap_or((part, ""));
            let slot = match setting {
                "endpoint" => &mut endpoint,
                "region" => &mut region,
                _ => return Err(fail("after `?` the address takes only `endpoint` and `region`; keys go in AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY")),
            };
            if value.is_empty() || slot.is_some() {
                return Err(fail(format!("the address needs one value for `{setting}`")));
            }
            *slot = Some((percent_decode(value), format!("`{setting}` in the address")));
        }
        for (slot, names) in [
            (&mut endpoint, ["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"]),
            (&mut region, ["AWS_REGION", "AWS_DEFAULT_REGION"]),
        ] {
            for name in names {
                if slot.is_none() {
                    *slot = env(name)?.map(|v| (v, name.to_owned()));
                }
            }
        }
        let (region, from) = region.unwrap_or_else(|| ("us-east-1".to_owned(), String::new()));
        if !is_plain(&region) {
            return Err(fail(format!("{from} is not the name of a region")));
        }
        let (endpoint, from) = endpoint.unwrap_or_else(|| {
            (format!("https://s3.{region}.amazonaws.com"), "the region".to_owned())
        });
        let mut client = Client::new(&endpoint, None, TIMEOUT).map_err(|_| {
            fail(format!(
                "{from} must give https://host[:port], or http:// for a server on your own network"
            ))
        })?;
        if let Some(ca) = env("AWS_CA_BUNDLE")? {
            client = Client::new(&endpoint, Some(&PathBuf::from(ca)), TIMEOUT)
                .map_err(|e| fail(format!("cannot use AWS_CA_BUNDLE: {e}")))?;
        }
        let keys = Keys::new(region, env)?;
        Ok(Self {
            name: name.to_owned(),
            path,
            client: RefCell::new(client),
            reached: Cell::new(false),
            keys,
            pause: std::thread::sleep,
        })
    }

    /// The same with a connection of its own, for another thread.
    pub(crate) fn another(&self) -> Self {
        Self {
            name: self.name.clone(),
            path: self.path.clone(),
            client: RefCell::new(self.client.borrow().another()),
            reached: self.reached.clone(),
            keys: self.keys.clone(),
            pause: self.pause,
        }
    }

    pub(crate) fn shown(&self, key: &str) -> String {
        format!("s3://{}/{}{key}", self.name, self.path)
    }

    pub(crate) fn get(&self, key: &str) -> io::Result<Vec<u8>> {
        self.request(&format!("{}{key}", self.path), &[], MAX_OBJECT)
            .map_err(|e| self.cannot_read(key, &e))
    }

    /// Stores all of `from` as an object, in place of one that is there. The service compares it with
    /// the hash, and has the whole object or none of it.
    pub(crate) fn put(
        &self,
        key: &str,
        from: &mut (impl Read + Seek),
        sha256: &str,
    ) -> io::Result<()> {
        let object = format!("{}{key}", self.path);
        let done = self.retry(&|| Ok(()), || {
            let size = from.seek(io::SeekFrom::End(0))?;
            from.rewind()?;
            let mut client = self.client.borrow_mut();
            let answer = self.send(&mut client, &object, &[], None, Some((from, size, sha256)))?;
            // Or the connection could not serve the next request.
            io::copy(&mut answer.take(MAX_REFUSAL), &mut io::sink()).map(drop)
        });
        done.map_err(|e| io::Error::new(e.kind(), format!("cannot write {}: {e}", self.shown(key))))
    }

    /// Gives `sink` the bytes of an object from `have` on, and adds them to `have`. After a broken
    /// connection it goes on from there. Stops soon after `max` bytes, or where the object ends. The
    /// inner error is the one of `sink`. `NotSeekable` means that only the whole object can be had.
    /// An error of `go_on` ends it between two reads, and before or during a pause.
    pub(crate) fn fetch(
        &self,
        key: &str,
        max: u64,
        have: &mut u64,
        go_on: &dyn Fn() -> io::Result<()>,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<io::Result<()>> {
        self.retry(go_on, || self.fetch_once(key, max, have, go_on, sink))
            .map_err(|e| self.cannot_read(key, &e))
    }

    fn fetch_once(
        &self,
        key: &str,
        max: u64,
        have: &mut u64,
        go_on: &dyn Fn() -> io::Result<()>,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<io::Result<()>> {
        let mut client = self.client.borrow_mut();
        let range = (*have > 0).then(|| format!("bytes={have}-"));
        let object = format!("{}{key}", self.path);
        let mut answer = self.send(&mut client, &object, &[], range.as_deref(), None)?;
        let mut skip = 0;
        if answer.status() == 200 {
            // The whole object, also when a part was asked for.
            skip = *have;
        } else if !answer.header("content-range").is_some_and(|range| is_rest(range, *have)) {
            let text = "the service sent another part of the file than was asked for";
            return Err(io::Error::new(ErrorKind::NotSeekable, text));
        }
        let mut buf = vec![0; 64 << 10];
        while *have <= max {
            go_on()?;
            let n = match answer.read(&mut buf) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                // Only the end of the answer is missing, not of the object.
                Err(_) if *have == max => break,
                n => n?,
            };
            if n == 0 {
                break;
            }
            let known = skip.min(n as u64);
            skip -= known;
            let new = &buf[known as usize..n];
            if let Err(e) = sink(new) {
                return Ok(Err(e));
            }
            *have += new.len() as u64;
        }
        Ok(Ok(()))
    }

    /// Tries again after what may pass: a broken connection, a timeout, 429 or 5xx.
    fn retry<T>(
        &self,
        go_on: &dyn Fn() -> io::Result<()>,
        mut once: impl FnMut() -> io::Result<T>,
    ) -> io::Result<T> {
        for mut left in pauses() {
            go_on()?;
            match once() {
                Err(e) if self.may_pass(e.kind()) => {}
                done => return done,
            }
            while !left.is_zero() {
                go_on()?;
                let part = left.min(Duration::from_millis(50));
                (self.pause)(part);
                left -= part;
            }
        }
        go_on()?;
        once()
    }

    fn may_pass(&self, kind: ErrorKind) -> bool {
        match kind {
            ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::NotConnected
            | ErrorKind::UnexpectedEof
            | ErrorKind::TimedOut
            | ErrorKind::ResourceBusy => true,
            ErrorKind::ConnectionRefused
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::NetworkDown => self.reached.get(),
            _ => false,
        }
    }

    /// The names right under a key, sorted, or none when nothing is there.
    pub(crate) fn names(&self, key: &str) -> io::Result<Vec<String>> {
        let found = self.list(key, true).map_err(|e| self.cannot_read(key, &e))?;
        Ok(found.into_keys().collect())
    }

    /// The sizes of all objects under a key, however deep, by the last part of their names.
    pub(crate) fn sizes(&self, key: &str) -> io::Result<BTreeMap<String, u64>> {
        let found = self.list(key, false).map_err(|e| self.cannot_read(key, &e))?;
        let last = |name: String| name.rsplit('/').next().unwrap_or_default().to_owned();
        Ok(found.into_iter().map(|(name, size)| (last(name), size)).collect())
    }

    fn cannot_read(&self, key: &str, e: &io::Error) -> io::Error {
        io::Error::new(e.kind(), format!("cannot read {}: {e}", self.shown(key)))
    }

    /// Names after `key`, with sizes: those right under it, or all.
    fn list(&self, key: &str, only_next: bool) -> io::Result<BTreeMap<String, u64>> {
        let slash = if key.is_empty() { "" } else { "/" };
        let prefix = format!("{}{key}{slash}", self.path);
        let mut names = BTreeMap::new();
        let mut token: Option<String> = None;
        let mut seen = BTreeSet::new();
        let mut left = MAX_LISTING;
        for _ in 0..MAX_PAGES {
            let mut query = vec![("list-type", "2"), ("prefix", &prefix)];
            query.extend(only_next.then_some(("delimiter", "/")));
            query.extend(token.as_deref().map(|t| ("continuation-token", t)));
            let page = self.request("", &query, MAX_PAGE.min(left))?;
            left -= page.len();
            token = read_page(&page, &prefix, only_next, &mut names)?;
            let Some(next) = &token else {
                return Ok(names);
            };
            if !seen.insert(next.clone()) {
                return Err(bad("the listing does not advance"));
            }
        }
        Err(bad("the listing does not end"))
    }

    /// The body of what `object` is, or of the bucket itself when that is empty.
    fn request(&self, object: &str, query: &[(&str, &str)], max: usize) -> io::Result<Vec<u8>> {
        self.retry(&|| Ok(()), || {
            let mut client = self.client.borrow_mut();
            let mut body = Vec::new();
            let answer = self.send(&mut client, object, query, None, None)?;
            answer.take(max as u64 + 1).read_to_end(&mut body)?;
            if body.len() > max {
                return Err(bad(format!("the service sent more than {max} bytes")));
            }
            Ok(body)
        })
    }

    /// Asks once, or stores `sent`, and makes an error of every answer but 200, and 206 when `range`
    /// is given.
    fn send<'c>(
        &self,
        client: &'c mut Client,
        object: &str,
        query: &[(&str, &str)],
        range: Option<&str>,
        sent: Option<Sent>,
    ) -> io::Result<Response<'c>> {
        let host = client.authority().to_owned();
        let path = format!("/{}/{}", self.name, escape(object, true));
        let query = query_string(query);
        let now = SystemTime::now();
        let stamp = time_name(now).replace('-', "");
        let (method, sha256, body) = match sent {
            Some((from, size, sha256)) => (Method::Put, sha256, Some((from, size))),
            None => (Method::Get, NO_BODY, None),
        };
        let mut headers = vec![("host", &*host)];
        headers.extend(range.map(|r| ("range", r)));
        headers.extend([("x-amz-content-sha256", sha256), ("x-amz-date", &stamp)]);
        headers.extend(self.keys.token.as_deref().map(|t| ("x-amz-security-token", t)));
        let authorization = self.keys.sign(&stamp, method, &path, &query, &headers);
        // The client sends `host` itself.
        headers[0] = ("authorization", &authorization);
        let target = if query.is_empty() { path } else { format!("{path}?{query}") };
        let mut answer = client.send(method, &target, &headers, body)?;
        self.reached.set(true);
        let status = answer.status();
        if status == 200 || status == 206 && range.is_some() {
            return Ok(answer);
        }

        let mut body = Vec::new();
        // The status says enough if the rest does not come whole.
        let mut code = "";
        let read = answer.by_ref().take(MAX_REFUSAL).read_to_end(&mut body).and_then(|_| {
            elements(&body, |path, text| {
                if path == ["Error", "Code"] {
                    code = CODES.into_iter().find(|known| *known == text).unwrap_or_default();
                }
                Ok(())
            })
        });
        if read.is_err() {
            code = "";
        }
        let mut text = format!("{host} answered {status} {code}");
        text.truncate(text.trim_end().len());
        if matches!(code, "PermanentRedirect" | "AuthorizationHeaderMalformed") {
            text += "; the bucket may be in another `region`";
        }
        let here = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        if let Some(there) = answer.header("date").and_then(http_date) {
            if here.abs_diff(there) > CLOCK_OFF {
                let there = time_name(UNIX_EPOCH + Duration::from_secs(there));
                let _ = write!(text, "; the clock here says {}, and there {there}", time_name(now));
            }
        }
        let kind = match status {
            404 if code == "NoSuchKey" => GONE,
            416 if range.is_some() => ErrorKind::NotSeekable,
            // The second when what was sent came too slowly.
            429 | 500.. | 400 if status != 400 || code == "RequestTimeout" => {
                ErrorKind::ResourceBusy
            }
            _ => ErrorKind::Other,
        };
        Err(io::Error::new(kind, text))
    }
}

/// Has no `Debug`, so that nothing can print it.
#[derive(Clone)]
struct Keys {
    id: String,
    secret: String,
    token: Option<String>,
    region: String,
}

impl Keys {
    fn new(region: String, env: Env) -> io::Result<Self> {
        let read = |name: &str| {
            let value = env(name)?;
            // Or a pasted line break would come back as a puzzling 403.
            if value.as_ref().is_some_and(|v| !v.bytes().all(|b| b.is_ascii_graphic())) {
                return Err(fail(format!(
                    "{name} has a line break, a space or another character that does not belong in it"
                )));
            }
            Ok(value)
        };
        let need = |name: &str| read(name)?.ok_or_else(|| fail(format!("{name} is not set")));
        Ok(Self {
            id: need("AWS_ACCESS_KEY_ID")?,
            secret: need("AWS_SECRET_ACCESS_KEY")?,
            token: read("AWS_SESSION_TOKEN")?,
            region,
        })
    }

    /// The `authorization` header, by Signature Version 4. `path` and `query` are escaped, and
    /// `headers` are sorted and have the hash of the body.
    fn sign(
        &self,
        stamp: &str,
        method: Method,
        path: &str,
        query: &str,
        headers: &[(&str, &str)],
    ) -> String {
        let mut request = format!("{}\n{path}\n{query}\n", method.as_str());
        let mut sha256 = "";
        for (name, value) in headers {
            if *name == "x-amz-content-sha256" {
                sha256 = value;
            }
            let _ = writeln!(request, "{name}:{value}");
        }
        let signed = headers.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(";");
        let _ = write!(request, "\n{signed}\n{sha256}");

        let scope = [&stamp[..8], &self.region, "s3", "aws4_request"];
        let key = scope
            .iter()
            .fold(format!("AWS4{}", self.secret).into_bytes(), |key, part| hmac_sha256(&key, part));
        let scope = scope.join("/");
        let hash = hex(digest::digest(&digest::SHA256, request.as_bytes()).as_ref());
        let signature =
            hex(&hmac_sha256(&key, &format!("AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{hash}")));
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
            self.id
        )
    }
}

/// Before the second try of a request, the third, and so on: 1, 2, 4 and 8 seconds, each up to a
/// quarter less or more, so that the threads do not all come back at once.
fn pauses() -> [Duration; 4] {
    [1, 2, 4, 8]
        .map(|secs| Duration::from_millis(secs * (750 + RandomState::new().hash_one(secs) % 501)))
}

/// Whether a `Content-Range` goes from `have` to the end of the object.
fn is_rest(range: &str, have: u64) -> bool {
    let rest = range.strip_prefix(&format!("bytes {have}-")).and_then(|r| r.split_once('/'));
    rest.is_some_and(|(last, size)| {
        size.parse::<u64>().is_ok_and(|size| last == size.saturating_sub(1).to_string())
    })
}

fn hmac_sha256(key: &[u8], text: &str) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), text.as_bytes()).as_ref().to_vec()
}

fn bad(text: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, text.into())
}

/// Whether this can be the name of a bucket or region.
fn is_plain(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
}

fn escape(text: &str, keep_slash: bool) -> String {
    text.bytes().fold(String::with_capacity(text.len()), |mut out, b| {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || (keep_slash && b == b'/') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        out
    })
}

/// Escaped, and in the order that a signature needs.
fn query_string(query: &[(&str, &str)]) -> String {
    let mut parts: Vec<_> =
        query.iter().map(|(name, value)| (escape(name, false), escape(value, false))).collect();
    parts.sort_unstable();
    parts.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("&")
}

/// Seconds since 1970 of a time such as `Wed, 23 Dec 2026 17:00:00 GMT`.
fn http_date(text: &str) -> Option<u64> {
    let parts: Vec<_> = text.split([' ', ':']).collect();
    let &[_, day, month, year, h, m, s, "GMT"] = &parts[..] else {
        return None;
    };
    let number = |text: &str, max: u64| text.parse::<u64>().ok().filter(|n| *n <= max);
    let months = "Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec";
    let month = months.split(' ').position(|name| name == month)? as u64;
    let (day, year) = (number(day, 31)?, number(year, 9999)?);
    // Years from March, so that a leap day comes last.
    let (year, month) =
        if month < 2 { (year.checked_sub(1)?, month + 10) } else { (year, month - 2) };
    let days = 365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day;
    let time = number(h, 23)? * 3600 + number(m, 59)? * 60 + number(s, 60)?;
    Some(days.checked_sub(719_469)? * 86_400 + time)
}

/// Adds the names and sizes in one page of a listing, without `prefix`, and returns the token for the
/// next. With `only_next`, a name with a slash in it was not asked for.
fn read_page(
    page: &[u8],
    prefix: &str,
    only_next: bool,
    names: &mut BTreeMap<String, u64>,
) -> io::Result<Option<String>> {
    let (mut more, mut token) = (None, None);
    // Of the object that is being read. One begins where a part comes for the second time.
    let mut object = (None, None);
    let mut add = |(name, size): (Option<String>, Option<u64>)| {
        let name = name.ok_or_else(|| bad("the listing has an object without a name"))?;
        let size = match size {
            None if !only_next => return Err(bad("the listing has an object without a size")),
            size => size.unwrap_or_default(),
        };
        match name.strip_prefix(prefix) {
            // The object that some tools make for an empty directory.
            Some("") => {}
            Some(name) if !(only_next && name.contains('/')) => {
                names.insert(name.to_owned(), size);
            }
            _ => return Err(bad("the listing has a name that was not asked for")),
        }
        Ok(())
    };
    elements(page, |path, text| {
        match path {
            ["ListBucketResult", "IsTruncated"] if more.is_none() => {
                more = Some(text.to_owned());
            }
            ["ListBucketResult", "NextContinuationToken"] if token.is_none() => {
                token = Some(unescape(text)?);
            }
            ["ListBucketResult", "IsTruncated" | "NextContinuationToken"] => {
                return Err(bad("the listing says twice whether it is complete"));
            }
            ["ListBucketResult", "Contents", "Key"] => {
                if object.0.is_some() {
                    add(std::mem::take(&mut object))?;
                }
                object.0 = Some(unescape(text)?);
            }
            ["ListBucketResult", "Contents", "Size"] => {
                if object.1.is_some() {
                    add(std::mem::take(&mut object))?;
                }
                let size = text.parse().map_err(|_| bad("the listing has a wrong size"))?;
                object.1 = Some(size);
            }
            ["ListBucketResult", "CommonPrefixes", "Prefix"] if only_next => {
                let mut name = unescape(text)?;
                if name.pop() != Some('/') {
                    return Err(bad("the listing has a directory without a slash"));
                }
                add((Some(name), None))?;
            }
            _ => {}
        }
        Ok(())
    })?;
    if object != (None, None) {
        add(object)?;
    }
    match (more.as_deref(), token) {
        (Some("false"), None) => Ok(None),
        (Some("true"), Some(token)) if !token.is_empty() => Ok(Some(token)),
        _ => Err(bad("the answer does not say whether the listing is complete")),
    }
}

/// Calls `found` with the path and the raw text of each element that has no others in it. Knows only
/// the XML that S3 services send: comments, CDATA, document types and names with a prefix are errors.
fn elements(xml: &[u8], mut found: impl FnMut(&[&str], &str) -> io::Result<()>) -> io::Result<()> {
    let broken = || bad("the answer is not the XML of an S3 service");
    let mut rest = std::str::from_utf8(xml).map_err(|_| broken())?;
    if let Some(declaration) = rest.strip_prefix("<?xml ") {
        rest = declaration.split_once("?>").ok_or_else(broken)?.1;
    }
    let mut path = Vec::new();
    let (mut is_leaf, mut done) = (false, false);
    while let Some((text, after)) = rest.split_once('<') {
        let (tag, after) = after.split_once('>').ok_or_else(broken)?;
        rest = after;
        let closes = tag.strip_prefix('/');
        // Text beside elements would be left out: S3 sends one or the other.
        if !(text.trim().is_empty() || is_leaf && closes.is_some()) {
            return Err(broken());
        }
        if let Some(name) = closes {
            if path.last() != Some(&name.trim_end()) {
                return Err(broken());
            }
            if is_leaf {
                found(&path, text)?;
            }
            path.pop();
            is_leaf = false;
        } else {
            let whole = tag.strip_suffix('/');
            let name = whole.unwrap_or(tag).split_ascii_whitespace().next().unwrap_or_default();
            let valid = |b: u8| b.is_ascii_alphanumeric() || b"-._".contains(&b);
            if done || path.len() == 16 || name.is_empty() || !name.bytes().all(valid) {
                return Err(broken());
            }
            path.push(name);
            is_leaf = whole.is_none();
            if whole.is_some() {
                found(&path, "")?;
                path.pop();
            }
        }
        done = path.is_empty();
    }
    if done && rest.trim().is_empty() {
        Ok(())
    } else {
        Err(broken())
    }
}

fn unescape(text: &str) -> io::Result<String> {
    let mut parts = text.split('&');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let (entity, text) = part.split_once(';').unwrap_or_default();
        let number = |digits: &str, radix| {
            let valid = digits.bytes().all(|b| char::from(b).is_digit(radix));
            u32::from_str_radix(digits, radix).ok().filter(|n| valid && *n > 0)
        };
        let c = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => match entity.strip_prefix("#x") {
                Some(digits) => number(digits, 16),
                None => entity.strip_prefix('#').and_then(|digits| number(digits, 10)),
            }
            .and_then(char::from_u32),
        };
        out.push(c.ok_or_else(|| bad("the answer has an unknown XML entity"))?);
        out.push_str(text);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    const ID: &str = "AKIAIOSFODNN7EXAMPLE";
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";

    /// The keys, the time and the first three requests are in the examples of AWS's "Authenticating
    /// Requests: Using the Authorization Header". The other signatures were made with botocore and are
    /// from `test/corpus.json` of <https://github.com/bompus/sigflint> (MIT).
    #[test]
    fn signs_like_aws_and_botocore() {
        let token = "IQoJb3JpZ2luX2VjEXAMPLE//////////wEaCXVzLWVhc3QtMSJHMEUCIQDEXAMPLE+token==";
        let aws = "examplebucket.s3.amazonaws.com";
        let sign = |host, path, query: &[(&str, &str)], more: Option<(&'static str, &str)>| {
            let region = "us-east-1".to_owned();
            let keys = Keys { id: ID.into(), secret: SECRET.into(), token: None, region };
            let stamp = "20130524T000000Z";
            let mut headers =
                vec![("host", host), ("x-amz-content-sha256", NO_BODY), ("x-amz-date", stamp)];
            headers.extend(more);
            headers.sort_unstable();
            keys.sign(stamp, Method::Get, &escape(path, true), &query_string(query), &headers)
        };
        assert_eq!(
            sign(aws, "/test.txt", &[], Some(("range", "bytes=0-9"))),
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        for (host, path, query, more, signature) in [
            (
                aws,
                "/",
                &[("lifecycle", "")][..],
                None,
                "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543",
            ),
            (
                aws,
                "/",
                &[("prefix", "J"), ("max-keys", "2")],
                None,
                "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7",
            ),
            (
                aws,
                "/a b.txt",
                &[],
                None,
                "a35594712ada9d2eb1f9e01d484a10e499c3abedbafb014e1dc572de2e7a74fa",
            ),
            (
                aws,
                "/a+b.txt",
                &[],
                None,
                "7aa8d7f6791446057aa8744f5ffd91fa6489d1c731efc181e0e3ff737981156c",
            ),
            (
                aws,
                "/ünï.txt",
                &[],
                None,
                "34b96729e011e46b28c8b89b5ba9eee9e7af7155cad48b4cd1de49c5b002d4f1",
            ),
            (
                aws,
                "/a~b.txt",
                &[],
                None,
                "2155f39bd3d4e7345ce8ca644e812f807f475c4fa70e11733d9720b2d1430310",
            ),
            (
                aws,
                "/f!'()*,;=:@$&.txt",
                &[],
                None,
                "031d7854e4be47f497aa432bede73febedce28f3c6bfcd36f4c4996afc14914e",
            ),
            (
                aws,
                "/a//b.txt",
                &[],
                None,
                "a051c19de0c24aeb7da116b738a729dcb2acafb90ef6f7cc9c3575ec4af5f7e7",
            ),
            (
                aws,
                "/",
                &[("prefix", "a+b")],
                None,
                "6764a1b250a55b3c307fd0b12668813fc492af27ae14612bddda1b3fa261bcf6",
            ),
            (
                aws,
                "/",
                &[("prefix", "a/b")],
                None,
                "485cd236fb5f5584b7096058ed9bfa12472f902911756952075aa0d04a9147c6",
            ),
            (
                aws,
                "/",
                &[("a-b", "1"), ("a", "2")],
                None,
                "6db62b462e19a8f703fc26b3ea60639392275ec6108e6ca9b11acf1491cf4fa3",
            ),
            (
                aws,
                "/",
                &[("a", "2"), ("a", "1")],
                None,
                "20d469e0b9dcca727bfbc704a1148071191b9e4636b147a0ba65cf42e710787f",
            ),
            (
                "us-sea-1.linodeobjects.com",
                "/bucket/dir/file.txt",
                &[],
                None,
                "773f46f4d4d606d652bb1bf7aba0f224721e172963038a2e108544f29306454b",
            ),
            (
                "127.0.0.1:9000",
                "/bucket/key",
                &[],
                None,
                "ec9b356007a7d76857c11df553f061c0bcb68794401b0426ff97edcdab31977d",
            ),
            (
                aws,
                "/test.txt",
                &[],
                Some(("x-amz-security-token", token)),
                "7bfd2d58862200603341d03ee7f6b4539fbdffaa7d40eefeef92e518cbc0bcbc",
            ),
        ] {
            let made = sign(host, path, query, more);
            assert!(made.ends_with(&format!("Signature={signature}")), "{host}{path} {query:?}");
        }
    }

    /// Also from the examples of AWS.
    #[test]
    fn signs_what_is_sent() {
        let region = "us-east-1".to_owned();
        let keys = Keys { id: ID.into(), secret: SECRET.into(), token: None, region };
        let sha256 = hex(digest::digest(&digest::SHA256, b"Welcome to Amazon S3.").as_ref());
        let headers = [
            ("date", "Fri, 24 May 2013 00:00:00 GMT"),
            ("host", "examplebucket.s3.amazonaws.com"),
            ("x-amz-content-sha256", &sha256),
            ("x-amz-date", "20130524T000000Z"),
            ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
        ];
        let path = escape("/test$file.text", true);
        let made = keys.sign("20130524T000000Z", Method::Put, &path, "", &headers);
        assert!(made.ends_with(
            "Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        ));
    }

    fn open(at: &str, set: &[(&str, &str)]) -> Result<Bucket, String> {
        let keys = [("AWS_ACCESS_KEY_ID", ID), ("AWS_SECRET_ACCESS_KEY", SECRET)];
        Bucket::with_env(at, &|name| {
            let found = set.iter().chain(&keys).find(|(n, _)| *n == name);
            Ok(found.map(|(_, v)| (*v).to_owned()).filter(|v| !v.is_empty()))
        })
        .map_err(|e| e.to_string())
    }

    #[test]
    fn takes_the_address_before_the_environment() {
        let env = [
            ("AWS_ENDPOINT_URL_S3", "https://one.example"),
            ("AWS_ENDPOINT_URL", "https://two.example"),
            ("AWS_REGION", "r1"),
            ("AWS_DEFAULT_REGION", "r2"),
        ];
        for (at, set, shown, host, region) in [
            ("s3://b", &[][..], "s3://b/k", "s3.us-east-1.amazonaws.com", "us-east-1"),
            ("s3://b/", &env[2..], "s3://b/k", "s3.r1.amazonaws.com", "r1"),
            ("s3://b.c/a/é +%20/", &env[3..], "s3://b.c/a/é +%20/k", "s3.r2.amazonaws.com", "r2"),
            ("s3://b/a", &env, "s3://b/a/k", "one.example", "r1"),
            ("s3://b/a", &env[1..], "s3://b/a/k", "two.example", "r1"),
            ("s3://b?region=x&endpoint=https%3A%2F%2Fh:99/", &env, "s3://b/k", "h:99", "x"),
            (
                "s3://b?endpoint=http://localhost:9000",
                &[],
                "s3://b/k",
                "localhost:9000",
                "us-east-1",
            ),
        ] {
            let bucket = open(at, set).unwrap_or_else(|e| panic!("{at}: {e}"));
            assert_eq!(bucket.shown("k"), shown);
            assert_eq!(bucket.client.borrow().authority(), host, "{at}");
            assert_eq!(bucket.keys.region, region, "{at}");
        }
    }

    #[test]
    fn refuses_a_wrong_address_or_key_without_repeating_it() {
        let refused = |at: &str, set: &[(&str, &str)], why: &str| {
            let Err(e) = open(at, set) else { panic!("took {at}") };
            assert!(e.contains(why), "{at}: {e}");
            assert!(!e.contains("hush"), "{at}: {e}");
        };
        for (at, why) in [
            ("s3://", "name of a bucket"),
            ("s3:///path", "name of a bucket"),
            ("s3://../path", "name of a bucket"),
            ("s3://hush hush/path", "name of a bucket"),
            ("s3://hush:hush/hush@bucket/path", "a user or a key in it"),
            ("s3://hush@bucket", "a user or a key in it"),
            ("s3://b/a//c", "empty parts"),
            ("s3://b//", "empty parts"),
            ("s3://b/a/../c", "`..`"),
            ("s3://b/a\nc", "control"),
            ("s3://b?hush", "only `endpoint` and `region`"),
            ("s3://b?", "only `endpoint` and `region`"),
            ("s3://b?secret_access_key=hush", "AWS_SECRET_ACCESS_KEY"),
            ("s3://b?region=x&region=y", "one value for `region`"),
            ("s3://b?region=", "one value for `region`"),
            ("s3://b?region=hush/hush", "`region` in the address is not"),
            ("s3://b?endpoint=hush.example", "`endpoint` in the address must give https://"),
            ("s3://b?endpoint=https://hush:hush@h", "`endpoint` in the address must give"),
        ] {
            refused(at, &[], why);
        }
        refused(
            "s3://b",
            &[("AWS_ENDPOINT_URL", "hush:9000")],
            "AWS_ENDPOINT_URL must give https://",
        );
        refused("s3://b", &[("AWS_REGION", "hush\nhush")], "AWS_REGION is not");
        refused("s3://b", &[("AWS_ACCESS_KEY_ID", "")], "AWS_ACCESS_KEY_ID is not set");
        refused("s3://b", &[("AWS_SECRET_ACCESS_KEY", "")], "AWS_SECRET_ACCESS_KEY is not set");
        for name in ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"] {
            refused("s3://b", &[(name, "hush\n")], &format!("{name} has a line break"));
        }
    }

    thread_local!(static PAUSED: Cell<Duration> = const { Cell::new(Duration::ZERO) });

    /// Fetches the ten digits from a service that gives these answers and hangs up after each.
    /// Returns what came, the ranges asked for, and the seconds of all pauses.
    fn fetch(answers: Vec<String>) -> (io::Result<String>, Vec<String>, f64) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let at = format!("s3://b?endpoint=http://{address}");
        let mut bucket = open(&at, &[]).unwrap_or_else(|e| panic!("{e}"));
        bucket.pause = |time| PAUSED.set(PAUSED.get() + time);
        PAUSED.take();
        let service = thread::spawn(move || {
            let mut ranges = Vec::new();
            for answer in answers {
                let mut conn = BufReader::new(listener.accept().unwrap().0);
                let (mut line, mut range) = (String::new(), String::new());
                while line != "\r\n" {
                    line.clear();
                    if conn.read_line(&mut line).unwrap_or(0) == 0 {
                        return ranges;
                    }
                    if let Some(value) = line.strip_prefix("range: bytes=") {
                        value.trim_end().clone_into(&mut range);
                    }
                }
                conn.get_mut().write_all(answer.as_bytes()).unwrap();
                ranges.push(range);
            }
            ranges
        });
        let (mut have, mut got) = (0, Vec::new());
        let done = bucket.fetch("k", 10, &mut have, &|| Ok(()), &mut |part| {
            got.extend_from_slice(part);
            Ok(())
        });
        // Ends the service if it still waits for a request.
        drop(TcpStream::connect(address));
        assert_eq!(have, got.len() as u64);
        let done = done.map(|sunk| sunk.map(|()| String::from_utf8(got).unwrap()).unwrap());
        (done, service.join().unwrap(), PAUSED.take().as_secs_f64())
    }

    fn answer(status: u16, headers: &str, length: usize, body: &str) -> String {
        format!("HTTP/1.1 {status} x\r\n{headers}connection: close\r\ncontent-length: {length}\r\n\r\n{body}")
    }

    #[test]
    fn goes_on_after_a_broken_connection() {
        let part = |from: usize, body| {
            answer(206, &format!("content-range: bytes {from}-9/10\r\n"), 10 - from, body)
        };
        let (got, ranges, paused) = fetch(vec![
            answer(200, "", 10, "012"),
            part(3, "34"),
            answer(503, "", 0, ""),
            // The whole, although a part was asked for.
            answer(200, "", 10, "0123456"),
            part(7, "789"),
        ]);
        assert_eq!(got.unwrap(), "0123456789");
        assert_eq!(ranges, ["", "3-", "5-", "5-", "7-"]);
        assert!((11.25..=18.75).contains(&paused), "{paused}");
        for (pause, secs) in pauses().iter().zip([1.0, 2.0, 4.0, 8.0]) {
            assert!((0.75..=1.25).contains(&(pause.as_secs_f64() / secs)), "{pause:?}");
        }
    }

    #[test]
    fn needs_only_the_bytes_and_not_the_end_of_the_answer() {
        let cut = "HTTP/1.1 200 x\r\ntransfer-encoding: chunked\r\n\r\na\r\n0123456789\r\n";
        let (got, ranges, paused) = fetch(vec![cut.to_owned(), answer(403, "", 0, "")]);
        assert_eq!((got.unwrap().as_str(), ranges.len(), paused), ("0123456789", 1, 0.0));
    }

    #[test]
    fn gives_up_after_five_tries_or_at_once() {
        for status in [429, 500, 599] {
            let (got, ranges, _) = fetch(vec![answer(status, "", 0, ""); 6]);
            assert!(got.unwrap_err().to_string().contains(&format!("answered {status}")));
            assert_eq!(ranges.len(), 5);
        }
        let first = || answer(200, "", 10, "012");
        let range = |r: &str| answer(206, &format!("content-range: {r}\r\n"), 7, "3456789");
        for (answers, kind) in [
            (vec![answer(403, "", 0, "")], ErrorKind::Other),
            (vec![answer(416, "", 0, "")], ErrorKind::Other),
            (vec![answer(206, "", 10, "0123456789")], ErrorKind::Other),
            (vec![first(), answer(416, "", 0, "")], ErrorKind::NotSeekable),
            (vec![first(), answer(206, "", 7, "3456789")], ErrorKind::NotSeekable),
            (vec![first(), range("bytes 2-9/10")], ErrorKind::NotSeekable),
            (vec![first(), range("bytes 3-9/11")], ErrorKind::NotSeekable),
            (vec![first(), range("bytes 3-8/10")], ErrorKind::NotSeekable),
        ] {
            let tries = answers.len();
            let more = answer(200, "", 10, "0123456789");
            let (got, ranges, _) = fetch(answers.into_iter().chain([more]).collect());
            assert_eq!(got.unwrap_err().kind(), kind);
            assert_eq!(ranges.len(), tries);
        }
    }

    fn page(inside: &str) -> io::Result<(Vec<String>, Option<String>)> {
        page_of(inside, true).map(|(names, next)| (names.into_keys().collect(), next))
    }

    fn page_of(
        inside: &str,
        only_next: bool,
    ) -> io::Result<(BTreeMap<String, u64>, Option<String>)> {
        let mut names = BTreeMap::new();
        let page = format!("<?xml version=\"1.0\"?>\n<ListBucketResult xmlns=\"http://s3/\">{inside}</ListBucketResult>\n");
        let next = read_page(page.as_bytes(), "a&b/", only_next, &mut names)?;
        Ok((names, next))
    }

    #[test]
    fn reads_sizes_in_any_order() {
        let sizes = |inside: &str| {
            page_of(&format!("<IsTruncated>false</IsTruncated>{inside}"), false)
                .map(|(names, _)| names.into_iter().collect::<Vec<_>>())
        };
        let (key, size) = (|k| format!("<Key>a&amp;b/{k}</Key>"), |n| format!("<Size>{n}</Size>"));
        let object = |parts: [String; 2]| format!("<Contents>{}</Contents>", parts.concat());
        for objects in [
            [object([key("c/d"), size("7")]), object([key("e"), size("0")])],
            [object([size("7"), key("c/d")]), object([size("0"), key("e")])],
            [object([key("c/d"), size("7")]), object([size("0"), key("e")])],
        ] {
            assert_eq!(sizes(&objects.concat()).unwrap(), [("c/d".into(), 7), ("e".into(), 0)]);
        }
        for wrong in [
            object([key("c"), String::new()]),
            object([size("1"), String::new()]),
            object([key("c"), size("-1")]),
            object([key("c"), size("")]),
            [object([key("c"), String::new()]), object([key("d"), size("1")])].concat(),
            object(["<Key>other</Key>".into(), size("1")]),
        ] {
            assert!(sizes(&wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn reads_a_page() {
        let (names, next) = page(
            "<Prefix>other/</Prefix><IsTruncated>true</IsTruncated><StartAfter/>
             <Contents><Key>a&amp;b/</Key></Contents>
             <Contents><Key>a&#38;b/&lt;&gt;&quot;&apos;&#xe9;</Key><Owner><ID>&no;</ID></Owner></Contents>
             <CommonPrefixes><Prefix>a&#x26;b/dir/</Prefix></CommonPrefixes>
             <CommonPrefixes><Prefix>a&amp;b//</Prefix></CommonPrefixes>
             <NextContinuationToken>1+/=&amp;</NextContinuationToken>",
        )
        .unwrap();
        assert_eq!(names, ["<>\"'é", "dir"]);
        assert_eq!(next.as_deref(), Some("1+/=&"));
        assert_eq!(page("<IsTruncated>false</IsTruncated>").unwrap(), (vec![], None));
    }

    #[test]
    fn refuses_a_broken_page() {
        let key = |k: &str| {
            format!("<IsTruncated>false</IsTruncated><Contents><Key>{k}</Key></Contents>")
        };
        for inside in [
            String::new(),
            "<IsTruncated>yes</IsTruncated>".into(),
            "<IsTruncated>true</IsTruncated>".into(),
            "<IsTruncated>true</IsTruncated><NextContinuationToken/>".into(),
            "<IsTruncated>false</IsTruncated><NextContinuationToken>a</NextContinuationToken>".into(),
            "<IsTruncated>true</IsTruncated><IsTruncated>false</IsTruncated>".into(),
            "<IsTruncated>yes</IsTruncated><IsTruncated>false</IsTruncated>".into(),
            "<IsTruncated>true</IsTruncated><NextContinuationToken/><NextContinuationToken>a</NextContinuationToken>".into(),
            "<IsTruncated>false</IsTruncated><NextContinuationToken/>".into(),
            "<IsTruncated>false</IsTruncated></ListBucketResult><ListBucketResult>".into(),
            "<IsTruncated>false</IsTruncated><CommonPrefixes><Prefix>a&amp;b/c</Prefix></CommonPrefixes>".into(),
            "<IsTruncated>false</IsTruncated><!-- -->".into(),
            "<IsTruncated>false</IsTruncated><a></b>".into(),
            "<IsTruncated>false</IsTruncated><a>".into(),
            format!("<IsTruncated>false</IsTruncated>{}{}", "<a>".repeat(16), "</a>".repeat(16)),
            "<IsTruncated>false</IsTruncated><s:Contents><s:Key>a</s:Key></s:Contents>".into(),
            key("c/x"),
            key("a&amp;b/x<B/>"),
            key("<B/>a&amp;b/x"),
            key("a&amp;b/x<B>y</B>"),
            "<IsTruncated>false</IsTruncated><CommonPrefixes><Prefix>a&amp;b/x/<B/></Prefix></CommonPrefixes>".into(),
            key("a&amp;b/c/d"),
            key("a&amp;b/&file;"),
            key("a&amp;b/&#0;"),
            key("a&amp;b/&#xd800;"),
            key("a&amp;b/&#+65;"),
            key("a&amp;b/&#99999999999;"),
            key("a&amp;b/&amp"),
            key("<![CDATA[a&b/c]]>"),
        ] {
            assert!(page(&inside).is_err(), "{inside}");
        }
        for whole in [
            "",
            "text",
            "<!DOCTYPE a [<!ENTITY b \"c\">]><ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
            "<html><IsTruncated>false</IsTruncated></html>",
            "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult> more",
            "<ListBucketResult",
        ] {
            assert!(read_page(whole.as_bytes(), "", true, &mut BTreeMap::new()).is_err(), "{whole}");
        }
        assert!(elements(b"<a>\xff</a>", |_, _| Ok(())).is_err());
    }

    #[test]
    fn reads_the_time_of_an_answer() {
        for (text, secs) in [
            ("Thu, 01 Jan 1970 00:00:00 GMT", Some(0)),
            ("Tue, 29 Feb 2000 00:00:01 GMT", Some(951_782_401)),
            ("Fri, 01 Jan 2027 00:00:00 GMT", Some(1_798_761_600)),
            ("Wed, 31 Dec 1969 23:59:59 GMT", None),
            ("Fri, 01 Foo 2027 00:00:00 GMT", None),
            ("Fri, 01 Jan 99999999999999999999 00:00:00 GMT", None),
            ("hush", None),
        ] {
            assert_eq!(http_date(text), secs, "{text}");
        }
    }
}
