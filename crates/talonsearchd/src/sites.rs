//! Which requests over TCP are refused because a page of another site may have sent them. A browser on
//! this machine reaches the server for any page that it shows, so an address that only this machine
//! reaches does not keep such pages out. Browsers say in `Origin` which site a page is from, and in
//! `Host` by which name they found the server.

use std::net::{Ipv4Addr, Ipv6Addr};

/// What the server answers to.
#[derive(Debug, Default)]
pub(crate) struct Sites {
    cors_origin: Option<String>,
    /// Names besides those that always mean this machine.
    names: Vec<String>,
    checks_host: bool,
}

/// A header of which a request may have one.
#[derive(Debug, Default)]
struct Single {
    value: String,
    is_there: bool,
    has_another: bool,
}

impl Single {
    fn add(&mut self, value: &str) {
        if self.is_there {
            self.has_another |= !self.value.eq_ignore_ascii_case(value);
        } else {
            self.is_there = true;
            self.value.clear();
            self.value.push_str(value);
        }
    }

    fn clear(&mut self) {
        (self.is_there, self.has_another) = (false, false);
    }
}

/// Whether the browser says the request came from the same origin or from another site.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum FetchSite {
    #[default]
    Absent,
    Same,
    Other,
}

/// The headers of a request that say where it comes from.
#[derive(Debug, Default)]
pub(crate) struct Sender {
    host: Single,
    origin: Single,
    fetch_site: FetchSite,
    /// Whether the saved Host was already accepted on this server.
    known: bool,
}

impl Sender {
    pub(crate) fn clear(&mut self) {
        self.host.clear();
        self.origin.clear();
        self.fetch_site = FetchSite::Absent;
    }

    /// A repeated Host line needs no splitting, trimming or copying. Still read all other headers.
    pub(crate) fn repeated_host(&mut self, line: &str) -> bool {
        if !self.host.is_there
            && self.known
            && line.strip_prefix("Host: ") == Some(self.host.value.as_str())
        {
            self.host.is_there = true;
            return true;
        }
        false
    }

    /// Takes a header if it says where the request came from.
    pub(crate) fn takes(&mut self, name: &str, value: &str) -> bool {
        if name.eq_ignore_ascii_case("sec-fetch-site") {
            let value = value.trim();
            let is_same =
                value.eq_ignore_ascii_case("same-origin") || value.eq_ignore_ascii_case("none");
            self.fetch_site = match (self.fetch_site, is_same) {
                (FetchSite::Absent | FetchSite::Same, true) => FetchSite::Same,
                _ => FetchSite::Other,
            };
            return true;
        }
        let header = if name.eq_ignore_ascii_case("host") {
            self.known = false;
            &mut self.host
        } else if name.eq_ignore_ascii_case("origin") {
            &mut self.origin
        } else {
            return false;
        };
        header.add(value);
        true
    }
}

/// Status, code and message of the answer to a request that is refused.
pub(crate) type Refusal = (&'static str, &'static str, String);

/// A name from the setting `allowed_hosts`, as it is compared.
pub fn host_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    let name = name.strip_suffix('.').unwrap_or(name);
    let is_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_');
    if name.is_empty() || !name.bytes().all(is_name) {
        return Err(format!(
            "`allowed_hosts` takes names such as search.example.com, without https:// and without a port, and {raw:?} is not one"
        ));
    }
    Ok(name.to_owned())
}

/// The start of a long text from a request, for a message.
fn shown(text: &str) -> String {
    let start: String = text.chars().take(100).collect();
    if start.len() < text.len() {
        format!("{start}…")
    } else {
        start
    }
}

/// Name and port of `search.example.com:7700`, `127.0.0.1` or `[::1]:7700`.
fn name_and_port(host: &str) -> Option<(&str, Option<u16>)> {
    let end = if host.starts_with('[') {
        host.find(']')? + 1
    } else {
        host.find(':').unwrap_or(host.len())
    };
    let (name, rest) = host.split_at(end);
    let port = match rest.strip_prefix(':') {
        None if rest.is_empty() => None,
        Some("") => None,
        Some(port) if port.bytes().all(|b| b.is_ascii_digit()) => Some(port.parse().ok()?),
        _ => return None,
    };
    // `localhost.` is the same name.
    Some((name.strip_suffix('.').unwrap_or(name), port))
}

/// Name and port of an origin such as `https://app.example.com`, and the port that its scheme stands for.
fn site(origin: &str) -> Option<(&str, u16, u16)> {
    let (scheme, host) = origin.split_once("://")?;
    let usual = if scheme.eq_ignore_ascii_case("https") {
        443
    } else if scheme.eq_ignore_ascii_case("http") {
        80
    } else {
        return None;
    };
    let (name, port) = name_and_port(host)?;
    Some((name, port.unwrap_or(usual), usual))
}

/// Whether no other site can have this name. It takes a name to lead a browser that shows another site to
/// this machine, so an address will do.
fn is_ours(name: &str) -> bool {
    let is_ip6 = |name: &str| {
        let inner = name.strip_prefix('[').and_then(|name| name.strip_suffix(']'));
        inner.is_some_and(|ip| ip.parse::<Ipv6Addr>().is_ok())
    };
    let last = name.rsplit('.').next().unwrap_or(name);
    last.eq_ignore_ascii_case("localhost") || name.parse::<Ipv4Addr>().is_ok() || is_ip6(name)
}

impl Sites {
    /// `is_local`: the server listens on an address that only this machine reaches.
    pub(crate) fn new(
        cors_origin: Option<String>,
        allowed_hosts: &[String],
        is_local: bool,
    ) -> Result<Self, String> {
        let mut names: Vec<_> =
            allowed_hosts.iter().map(|name| host_name(name)).collect::<Result<_, _>>()?;
        let checks_host = is_local || !names.is_empty();
        names.extend(cors_origin.as_deref().and_then(site).map(|(name, ..)| name.to_owned()));
        Ok(Self { cors_origin, names, checks_host })
    }

    /// Why a request is not answered, if it is not.
    pub(crate) fn refuses(&self, sender: &mut Sender) -> Option<Refusal> {
        let Sender { host, origin, fetch_site, known } = sender;
        let is_cross_site = *fetch_site == FetchSite::Other;
        let is_plain = !origin.is_there && !host.has_another && !is_cross_site;
        if is_plain && (!host.is_there || *known) {
            return None;
        }
        if host.has_another {
            let why = "the request has two different Host headers".to_owned();
            return Some(("400 Bad Request", "invalid_host", why));
        }
        let to = host.is_there.then(|| name_and_port(&host.value)).flatten();
        if self.checks_host && host.is_there && !to.is_some_and(|(name, _)| self.answers_to(name)) {
            let name = shown(to.map_or(&host.value, |(name, _)| name));
            let why = format!(
                "this server does not answer to the name {name}. If you use that name for it, add it to `allowed_hosts` in talonsearch.json, `--allowed-hosts` or TALONSEARCH_ALLOWED_HOSTS"
            );
            return Some(("403 Forbidden", "host_not_allowed", why));
        }
        if is_plain {
            *known = true;
            return None;
        }
        let allowed = if is_cross_site {
            !origin.has_another
                && self.cors_origin.as_deref().is_some_and(|set| {
                    set == "*" || (origin.is_there && set.eq_ignore_ascii_case(&origin.value))
                })
        } else {
            !origin.has_another && self.may_ask(&origin.value, to)
        };
        if allowed {
            return None;
        }
        let why = if !origin.is_there {
            "a page of another site sent this request, and this server answers no pages of other sites. If that site is yours, send a CORS request and set `cors_origin` in talonsearch.json, `--cors-origin` or TALONSEARCH_CORS_ORIGIN".to_owned()
        } else if origin.value.eq_ignore_ascii_case("null") {
            "a page that belongs to no site sent this request, such as a file or a frame in a sandbox. Open the page from a web server".to_owned()
        } else {
            format!(
                "a page of {0} sent this request, and this server answers no pages of other sites. If that site is yours, set `cors_origin` in talonsearch.json, `--cors-origin` or TALONSEARCH_CORS_ORIGIN to {0}. Or have the proxy between them pass on the Host header as it came",
                shown(&origin.value)
            )
        };
        Some(("403 Forbidden", "origin_not_allowed", why))
    }

    fn answers_to(&self, name: &str) -> bool {
        is_ours(name) || self.names.iter().any(|ours| ours.eq_ignore_ascii_case(name))
    }

    /// Whether pages of `origin` may send requests to this server, which they reach as `to`.
    fn may_ask(&self, origin: &str, to: Option<(&str, Option<u16>)>) -> bool {
        let is_set = |set: &String| set == "*" || set.eq_ignore_ascii_case(origin);
        self.cors_origin.as_ref().is_some_and(is_set)
            || site(origin).zip(to).is_some_and(|((name, port, usual), (to, to_port))| {
                name.eq_ignore_ascii_case(to) && port == to_port.unwrap_or(usual)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(sites: &Sites, headers: &[(&str, &str)]) -> &'static str {
        let mut sender = Sender::default();
        for (name, value) in headers {
            assert!(sender.takes(name, value));
        }
        sites.refuses(&mut sender).map_or("answered", |(_, code, _)| code)
    }

    #[test]
    fn a_local_server_answers_to_names_of_this_machine() {
        let sites = Sites::new(
            Some("https://App.example.com:8443".to_owned()),
            &["search.example.com.".to_owned()],
            true,
        );
        let sites = sites.unwrap();
        for host in [
            "localhost",
            "LocalHost:7700",
            "localhost.",
            "localhost.:7700",
            "localhost:",
            "shop.localhost:7700",
            "127.0.0.1",
            "127.0.0.1:7700",
            "10.0.0.7:7700",
            "[::1]",
            "[::1]:7700",
            "[::FFFF:127.0.0.1]:7700",
            "search.example.com",
            "SEARCH.example.com.:80",
            "app.example.com",
        ] {
            assert_eq!(answer(&sites, &[("Host", host)]), "answered", "{host}");
        }
        for host in [
            "",
            ".",
            ":7700",
            "evil.example",
            "evil.example:7700",
            "localhost.evil.example",
            "127.0.0.1.evil.example",
            "127.0.0.1.evil.example:7700",
            "evil-localhost",
            "a.search.example.com",
            "search.example.com.evil.example",
            "search.example.com..",
            "localhost:77000",
            "localhost:7700:1",
            "localhost:+80",
            "localhost@evil.example",
            "evil.example/localhost",
            "evil.example localhost",
            "::1",
            "[::1",
            "[::1]evil.example",
            "[::1].evil.example",
            "[evil.example]:7700",
            "[localhost]",
            &"a".repeat(16_000),
            &format!("{}.example", "ä".repeat(4_000)),
        ] {
            assert_eq!(answer(&sites, &[("host", host)]), "host_not_allowed", "{host}");
        }
        assert_eq!(answer(&sites, &[]), "answered");
        let twice = |second| answer(&sites, &[("Host", "localhost"), ("HOST", second)]);
        assert_eq!(twice("LOCALHOST"), "answered");
        assert_eq!(twice("127.0.0.1"), "invalid_host");
    }

    /// One sender takes the headers of one request after another.
    #[test]
    fn a_host_that_was_answered_before_says_nothing_about_the_rest() {
        let sites = Sites::new(None, &[], true).unwrap();
        let mut sender = Sender::default();
        let mut ask = |headers: &[(&str, &str)]| {
            sender.clear();
            for (name, value) in headers {
                if !sender.repeated_host(&format!("{name}: {value}")) {
                    assert!(sender.takes(name, value));
                }
            }
            sites.refuses(&mut sender).map_or("answered", |(_, code, _)| code)
        };
        let ours = ("Host", "localhost:7700");
        for _ in 0..2 {
            assert_eq!(ask(&[ours]), "answered");
            assert_eq!(ask(&[("Origin", "http://localhost:7700")]), "origin_not_allowed");
            assert_eq!(ask(&[ours, ("Origin", "https://evil.example")]), "origin_not_allowed");
            assert_eq!(ask(&[ours, ("Origin", "")]), "origin_not_allowed");
            assert_eq!(ask(&[ours, ("Host", "evil.example")]), "invalid_host");
            assert_eq!(ask(&[("Host", "evil.example")]), "host_not_allowed");
            assert_eq!(ask(&[("Host", "")]), "host_not_allowed");
            assert_eq!(ask(&[]), "answered");
            assert_eq!(ask(&[("Host", "")]), "host_not_allowed");
        }
    }

    #[test]
    fn only_a_page_of_the_same_site_or_of_the_one_set_may_ask() {
        let open = |cors: Option<&str>| Sites::new(cors.map(str::to_owned), &[], false).unwrap();
        let ask = |cors, host, origin| answer(&open(cors), &[("Host", host), ("Origin", origin)]);
        let set = Some("https://app.example.com");
        for (cors, host, origin) in [
            (None, "search.example.com", "https://search.example.com"),
            (None, "search.example.com:443", "https://search.example.com"),
            (None, "search.example.com:80", "http://search.example.com"),
            (None, "search.example.com:8443", "https://Search.example.com:8443"),
            (None, "localhost:7700", "http://localhost:7700"),
            (None, "[::1]:7700", "http://[::1]:7700"),
            (set, "127.0.0.1:7700", "https://app.example.com"),
            (set, "127.0.0.1:7700", "HTTPS://APP.example.com"),
            (set, "search.example.com", "https://search.example.com"),
            (Some("*"), "127.0.0.1:7700", "https://evil.example"),
            (Some("*"), "127.0.0.1:7700", "null"),
        ] {
            assert_eq!(ask(cors, host, origin), "answered", "{cors:?} {host} {origin}");
        }
        for (cors, host, origin) in [
            (None, "127.0.0.1:7700", "https://evil.example"),
            (None, "localhost:7700", "http://localhost:3000"),
            (None, "localhost:7700", "http://localhost"),
            (None, "localhost:7700", "http://127.0.0.1:7700"),
            (None, "search.example.com", "https://search.example.com:8443"),
            (None, "search.example.com:80", "https://search.example.com"),
            (None, "search.example.com", "https://search.example.com.evil.example"),
            (None, "localhost:7700", "null"),
            (None, "null", "null"),
            (None, "localhost:7700", ""),
            (None, "localhost:7700", "localhost:7700"),
            (None, "localhost:7700", "http://localhost:7700/"),
            (None, "localhost:7700", "http://localhost:7700 http://evil.example"),
            (None, "localhost:7700", "ftp://localhost:7700"),
            (set, "127.0.0.1:7700", "http://app.example.com"),
            (set, "127.0.0.1:7700", "https://app.example.com:8443"),
            (set, "127.0.0.1:7700", "https://app.example.com.evil.example"),
            (set, "127.0.0.1:7700", "null"),
        ] {
            assert_eq!(ask(cors, host, origin), "origin_not_allowed", "{cors:?} {host} {origin}");
        }
        let origins = [("Origin", "https://app.example.com"), ("Origin", "https://evil.example")];
        assert_eq!(answer(&open(set), &origins), "origin_not_allowed");
        assert_eq!(answer(&open(set), &origins[..1]), "answered");
        assert_eq!(answer(&open(None), &origins[..1]), "origin_not_allowed", "without a Host");
    }

    #[test]
    fn a_server_that_others_reach_checks_names_only_when_it_has_a_list() {
        let ask = |names: &[&str], host| {
            let names: Vec<_> = names.iter().map(|&name| name.to_owned()).collect();
            answer(&Sites::new(None, &names, false).unwrap(), &[("Host", host)])
        };
        assert_eq!(ask(&[], "evil.example"), "answered");
        assert_eq!(ask(&["search"], "evil.example"), "host_not_allowed");
        assert_eq!(ask(&["search"], "search:7700"), "answered");
        assert_eq!(ask(&["search"], "10.0.0.7:7700"), "answered");
        for wrong in ["", ".", "https://a.example", "a.example:80", "a.example/", "*", "a b"] {
            assert!(host_name(wrong).unwrap_err().contains(&format!("{wrong:?}")), "{wrong}");
        }
    }

    #[test]
    fn cross_site_fetch_metadata_is_refused_unless_cors_allows_it() {
        let local = |cors: Option<&str>| Sites::new(cors.map(str::to_owned), &[], true).unwrap();
        let open = |cors: Option<&str>| Sites::new(cors.map(str::to_owned), &[], false).unwrap();
        let set = Some("https://app.example.com");

        // Cross-site or same-site without Origin is refused unless cors_origin is "*".
        for site in ["cross-site", "same-site", "Cross-Site", "other", ""] {
            let h = [("Host", "127.0.0.1:7700"), ("Sec-Fetch-Site", site)];
            assert_eq!(answer(&local(None), &h), "origin_not_allowed", "{site}");
            assert_eq!(answer(&local(set), &h), "origin_not_allowed", "{site}");
            assert_eq!(answer(&local(Some("*")), &h), "answered", "{site}");
        }
        // Conflicting Sec-Fetch-Site headers are refused.
        let mixed = [
            ("Host", "127.0.0.1:7700"),
            ("Sec-Fetch-Site", "same-origin"),
            ("Sec-Fetch-Site", "cross-site"),
        ];
        assert_eq!(answer(&local(None), &mixed), "origin_not_allowed");

        // Scheme mismatch behind a TLS proxy: Host lacks port, Origin is http, Sec-Fetch-Site is cross-site.
        let proxy = [
            ("Host", "search.example.com"),
            ("Origin", "http://search.example.com"),
            ("Sec-Fetch-Site", "cross-site"),
        ];
        assert_eq!(answer(&open(None), &proxy), "origin_not_allowed");

        // Allowed cases: same-origin, none, absent, or matching cors_origin.
        for site in ["same-origin", "none", "Same-Origin"] {
            let h = [("Host", "127.0.0.1:7700"), ("Sec-Fetch-Site", site)];
            assert_eq!(answer(&local(None), &h), "answered", "{site}");
        }
        let cors_ok = [
            ("Host", "127.0.0.1:7700"),
            ("Origin", "https://app.example.com"),
            ("Sec-Fetch-Site", "cross-site"),
        ];
        assert_eq!(answer(&local(set), &cors_ok), "answered");

        // Clear resets fetch_site between requests on the same connection.
        let sites = local(None);
        let mut sender = Sender::default();
        sender.takes("Host", "127.0.0.1:7700");
        assert!(sites.refuses(&mut sender).is_none());
        sender.clear();
        assert!(sender.repeated_host("Host: 127.0.0.1:7700"));
        sender.takes("Sec-Fetch-Site", "cross-site");
        assert_eq!(sites.refuses(&mut sender).unwrap().1, "origin_not_allowed");
        sender.clear();
        assert!(sender.repeated_host("Host: 127.0.0.1:7700"));
        assert!(sites.refuses(&mut sender).is_none());
    }
}
