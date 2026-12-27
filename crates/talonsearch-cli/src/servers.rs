//! Which of the PostgreSQL servers in an address is followed, and through which slot.
//!
//! A position in the log is the same on every server of a cluster, so following can go on at another one. It
//! needs a slot there that begins before that position:
//! - A server with such a slot is followed at once.
//! - Without one, but while the server that was followed still works, a slot is made on the other one, and
//!   following goes on here until its position is past where that slot begins.
//! - Otherwise a slot is made and the tables are read again. Without a position, no slot is used that is there.
//!   One of another server is good again from the new position on: a new slot begins only when all transactions
//!   from before it have ended, so the old one does not send any that a change may be missing from.
//!
//! When two servers say that they are the primary, the one that took over is followed, and the standbys of
//! the other one are left alone.
//!
//! A slot that is no longer used is dropped, as it would make its server keep changes for ever. Only a slot
//! of this data directory: its name has a number that no other directory has, and its place is on disk
//! before it is made. One primary alone has the slot with the configured name, which is never dropped.

use std::fs;
use std::hash::BuildHasher as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, UNIX_EPOCH};
use talonsearch_cdc_common::write_atomic_file;
use talonsearch_pg_cdc::pgoutput::parse_lsn;
use talonsearch_pg_cdc::wire::{self as pg, PgReplConfig, ServerIdentity, Servers, Slot};

/// How often to look for a server that the address prefers, or that took over.
const LOOK_EVERY: Duration = Duration::from_secs(30);

/// A server that answered.
#[derive(Debug, Clone)]
struct Seen {
    at: PgReplConfig,
    is_standby: bool,
    timeline: u32,
    slots: Vec<Slot>,
    /// Where following can go on there, or why it cannot.
    resume: Result<u64, &'static str>,
}

/// The server to follow now.
#[derive(Debug, PartialEq, Eq)]
struct Choice {
    /// Its place among those that were seen.
    at: usize,
    slot: String,
    /// The server to go on to, when that is not all as it should be.
    next: Option<usize>,
}

impl Seen {
    /// Timelines tell nothing between the servers of two clusters.
    fn system(&self) -> &str {
        self.at.expect_server.as_ref().map_or("", |s| &s.system)
    }

    /// A primary copies its slot to standbys under the same name, where it cannot be used.
    fn slot_name(&self, name: &str) -> String {
        if self.is_standby {
            format!("{name}_standby")
        } else {
            name.to_owned()
        }
    }

    /// The slot through which following goes on without a gap, the one with the right name first.
    fn usable(&self, name: &str) -> Option<String> {
        let resume = self.resume.ok()?;
        // The other one is left when a standby became the primary.
        let names = [self.slot_name(name), format!("{name}_standby")];
        names
            .into_iter()
            .find(|n| begins(&self.slots, n).is_some_and(|position| position <= resume))
    }
}

/// Where a slot begins, if it can be used.
fn begins(slots: &[Slot], name: &str) -> Option<u64> {
    slots.iter().find(|s| s.name == name && s.is_usable).map(|s| s.position)
}

/// Picks the server. `None` when no server is of the kind that is wanted.
fn choose(seen: &[Seen], servers: Servers, slot: &str) -> Option<Choice> {
    let of_kind = |is_standby: bool| {
        let found = (0..seen.len()).filter(|&i| seen[i].is_standby == is_standby);
        found.min_by_key(|&i| seen[i].usable(slot).is_none())
    };
    let wanted = match servers {
        Servers::Primary => of_kind(false),
        Servers::Standby => of_kind(true),
        Servers::PreferStandby => of_kind(true).or_else(|| of_kind(false)),
        Servers::Any => (0..seen.len())
            .find(|&i| seen[i].usable(slot).is_some())
            .or((!seen.is_empty()).then_some(0)),
    }?;
    let right = seen[wanted].slot_name(slot);
    if seen[wanted].usable(slot).as_ref() == Some(&right) {
        return Some(Choice { at: wanted, slot: right, next: None });
    }
    // One that only has to be kept until the other is ready.
    let others = (0..seen.len()).filter(|&i| i != wanted);
    let here = std::iter::once(wanted).chain(others);
    let mut usable = here.filter_map(|i| Some((i, seen[i].usable(slot)?)));
    Some(match usable.next() {
        Some((at, slot)) => Choice { at, slot, next: Some(wanted) },
        None => Choice { at: wanted, slot: right, next: None },
    })
}

/// The slots of a data directory that are not dropped yet: `host port name` on each line of a file. The
/// first line has the number of the directory, and what tells it from a copy of it.
#[derive(Debug, Clone)]
pub(crate) struct Slots {
    file: PathBuf,
    first: String,
    /// The name on a primary.
    pub name: String,
}

impl Slots {
    /// `slot` is the configured name.
    pub(crate) fn open(file: PathBuf, slot: &str, data_dir: &Path) -> io::Result<Self> {
        let birth = birth(data_dir)?;
        // With the number and `_standby`, a name has at most 63 letters.
        let slot = slot.get(..46).unwrap_or(slot);
        let text = match fs::read_to_string(&file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            text => text?,
        };
        let (first, others) = text.split_once('\n').unwrap_or((&text, ""));
        if let Some((number, _)) = first.split_once(' ').filter(|(_, of)| *of == birth) {
            let name = format!("{slot}_{number}");
            return Ok(Self { first: first.to_owned(), file, name });
        }
        if !others.is_empty() {
            talonsearch_core::log!(
                "talonsearch: {} is a copy of another folder, so it gets slots of its own. Those of the other one stay; if that is gone, drop them: {}",
                data_dir.display(),
                others.replace('\n', ", ")
            );
        }
        let number = std::hash::RandomState::new().hash_one(&birth) as u32;
        let first = format!("{number:08x} {birth}");
        write_atomic_file(&file, format!("{first}\n").as_bytes())?;
        Ok(Self { file, first, name: format!("{slot}_{number:08x}") })
    }

    fn line(at: &PgReplConfig, slot: &str) -> String {
        format!("{} {} {slot}", at.host, at.port)
    }

    fn lines(&self) -> io::Result<Vec<String>> {
        Ok(fs::read_to_string(&self.file)?.lines().skip(1).map(str::to_owned).collect())
    }

    fn write(&self, lines: &[String]) -> io::Result<()> {
        write_atomic_file(&self.file, format!("{}\n{}", self.first, lines.join("\n")).as_bytes())
    }

    /// Call before a slot is made or used.
    fn note(&self, at: &PgReplConfig, slot: &str) -> io::Result<()> {
        let mut lines = self.lines()?;
        let line = Self::line(at, slot);
        if lines.contains(&line) {
            return Ok(());
        }
        lines.push(line);
        self.write(&lines)
    }

    /// Drops all but the ones in `keep`. Returns whether some are left for later.
    fn drop_others(&self, any: &PgReplConfig, keep: &[String]) -> io::Result<bool> {
        let lines = self.lines()?;
        let is_dropped = |line: &String| {
            let mut words = line.split(' ');
            let (Some(host), Some(Ok(port)), Some(slot)) =
                (words.next(), words.next().map(str::parse), words.next())
            else {
                return false;
            };
            let at = PgReplConfig { host: host.to_owned(), port, ..any.clone() };
            slot.starts_with(&self.name) && pg::drop_unused_slot(&at, slot).is_ok()
        };
        let left: Vec<String> =
            lines.iter().filter(|line| keep.contains(line) || !is_dropped(line)).cloned().collect();
        if left != lines {
            self.write(&left)?;
        }
        Ok(left.iter().any(|line| !keep.contains(line)))
    }
}

/// When a folder was made, which its copy does not share. Where the system does not keep that, its number.
fn birth(dir: &Path) -> io::Result<String> {
    let meta = fs::metadata(dir)?;
    if let Some(at) = meta.created().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
        return Ok(at.as_nanos().to_string());
    }
    #[cfg(unix)]
    return Ok(std::os::unix::fs::MetadataExt::ino(&meta).to_string());
    #[cfg(not(unix))]
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// The server to follow.
pub(crate) struct Place {
    pub at: PgReplConfig,
    /// Where following can go on there, or why it cannot.
    pub resume: Result<u64, &'static str>,
    /// The primary, if the address names it.
    pub primary: Option<PgReplConfig>,
    /// `None` for one primary alone.
    several: Option<Slots>,
}

impl Place {
    pub(crate) fn find(
        base: &PgReplConfig,
        position: &Position,
        slots_file: PathBuf,
        data_dir: &Path,
    ) -> io::Result<Self> {
        let servers = base.servers.unwrap_or_default();
        if base.others.is_empty() && servers == Servers::Primary {
            let alone = PgReplConfig { servers: None, ..base.clone() };
            let now = pg::server_identity(&alone)?;
            if now.is_standby {
                return Err(none_of_kind(1, servers));
            }
            let at = PgReplConfig { expect_server: Some(now.clone()), ..alone };
            let resume = position.at(&at, &now)?;
            return Ok(Self { resume, primary: Some(at.clone()), at, several: None });
        }
        let slots = Slots::open(slots_file, &base.slot, data_dir)?;
        pg::validate_pg_ident(&format!("{}_standby", slots.name), "slot")?;
        let seen = look(base, position)?;
        let choice =
            choose(&seen, servers, &slots.name).ok_or_else(|| none_of_kind(seen.len(), servers))?;
        let here = &seen[choice.at];
        talonsearch_core::log!(
            "talonsearch: taking the {} {}:{}",
            if here.is_standby { "standby" } else { "primary" },
            here.at.host,
            here.at.port
        );
        slots.note(&here.at, &choice.slot)?;
        Ok(Self {
            at: PgReplConfig { slot: choice.slot, ..here.at.clone() },
            resume: here.resume,
            primary: seen.iter().find(|s| !s.is_standby).map(|s| s.at.clone()),
            several: Some(slots),
        })
    }

    /// Makes a slot to read all again with, in place of one that is there.
    pub(crate) fn make_slot(&self) -> io::Result<()> {
        make_slot(&self.at, self.primary.as_ref(), &AtomicBool::new(false))
    }

    /// The limit to go on with. After a kill, the one on disk may be further than the log. Only a primary of the
    /// same history tells where that ends: a standby can be behind the indexes, and take over before it has
    /// what they have.
    pub(crate) fn limit(&self, on_disk: u64) -> u64 {
        let timeline = |at: &PgReplConfig| at.expect_server.as_ref().map(|s| s.timeline);
        let primary = self.primary.as_ref().filter(|p| timeline(p) == timeline(&self.at));
        primary.and_then(|p| pg::log_end(p).ok()).map_or(on_disk, |end| on_disk.min(end))
    }

    /// Waits until a standby has replayed all that its primary has now. Returns whether it is one whose primary
    /// is known.
    pub(crate) fn catch_up(&self) -> io::Result<bool> {
        let is_standby = self.at.expect_server.as_ref().is_some_and(|s| s.is_standby);
        let Some(primary) = self.primary.as_ref().filter(|_| is_standby) else { return Ok(false) };
        pg::wait_for_replay(&self.at, pg::log_end(primary)?)?;
        Ok(true)
    }

    /// See `Beside`. `base` has the whole address.
    pub(crate) fn beside(
        &self,
        base: PgReplConfig,
        ckpt: PathBuf,
        server_file: PathBuf,
    ) -> Option<Beside> {
        Some(Beside::start(base, self.at.clone(), self.several.clone()?, ckpt, server_file))
    }
}

/// Makes a slot, and lets the primary write what a standby needs for it.
fn make_slot(
    at: &PgReplConfig,
    primary: Option<&PgReplConfig>,
    is_over: &AtomicBool,
) -> io::Result<()> {
    if at.expect_server.as_ref().is_none_or(|s| !s.is_standby) {
        return pg::make_slot(at, false, is_over);
    }
    talonsearch_core::log!(
        "talonsearch: making a slot on the standby {}:{}, which waits for snapshots that its primary writes every 15s, for up to a minute; this on the primary, a few times, ends the wait: SELECT pg_log_standby_snapshot()",
        at.host,
        at.port
    );
    let is_done = Arc::new(AtomicBool::new(false));
    if let Some(primary) = primary.cloned() {
        let is_done = Arc::clone(&is_done);
        thread::spawn(move || {
            while !is_done.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(300));
                pg::ask_for_snapshot(&primary);
                thread::sleep(Duration::from_secs(2));
            }
        });
    }
    let made = pg::make_slot(at, true, is_over);
    is_done.store(true, Ordering::Relaxed);
    made
}

/// How far the indexes are, on disk: the position, the server that it is from, and the limit.
#[derive(Debug, Clone)]
pub(crate) struct Position {
    pub saved: Option<u64>,
    system: String,
    timeline: u32,
    /// See `limit.rs` of the follower.
    pub limit: u64,
}

impl Position {
    pub(crate) fn read(ckpt: &Path, server: &Path) -> Self {
        let saved = fs::read_to_string(ckpt).ok().and_then(|t| parse_lsn(&t).ok());
        let text = fs::read_to_string(server).unwrap_or_default();
        let mut words = text.split_whitespace();
        let system = words.next().unwrap_or_default().to_owned();
        Self {
            saved,
            system,
            timeline: words.next().and_then(|w| w.parse().ok()).unwrap_or(0),
            limit: words.next().and_then(|w| w.parse().ok()).unwrap_or(0),
        }
    }

    /// The beginning of the file that `read` reads, before the limit.
    pub(crate) fn server_text(s: &ServerIdentity) -> String {
        format!("{} {}", s.system, s.timeline)
    }

    /// Where following goes on at a server, or why the tables must be read again.
    fn at(
        &self,
        cfg: &PgReplConfig,
        now: &ServerIdentity,
    ) -> io::Result<Result<u64, &'static str>> {
        let Some(saved) = self.saved else { return Ok(Err("nothing is saved")) };
        Ok(if self.system.is_empty() {
            Err("the position was saved without naming its server")
        } else if self.system != now.system {
            Err("this is a different database server")
        } else if self.timeline == now.timeline {
            Ok(saved)
        } else {
            // Changes this index took after the point where the new primary branched off were lost in the
            // failover, and new ones reuse their positions. A standby that was followed can also have taken
            // over before it had what the index has from another server.
            let end = pg::timeline_end(cfg, now, self.timeline)?;
            // Between that point and the position, only other tables had changed.
            end.filter(|end| self.limit <= *end)
                .map(|end| saved.min(end))
                .ok_or("the failover lost changes this index already had")
        })
    }
}

/// Asks every server of the address, at the same time. Fails when none of them answers.
fn look(cfg: &PgReplConfig, position: &Position) -> io::Result<Vec<Seen>> {
    let look_at = |at: PgReplConfig| -> io::Result<Seen> {
        let now = pg::server_identity(&at)?;
        let at = PgReplConfig { expect_server: Some(now.clone()), ..at };
        Ok(Seen {
            is_standby: now.is_standby,
            timeline: now.timeline,
            slots: pg::slots(&at)?,
            resume: position.at(&at, &now)?,
            at,
        })
    };
    let answers: Vec<io::Result<Seen>> = thread::scope(|s| {
        let asked: Vec<_> = cfg.each().into_iter().map(|at| s.spawn(|| look_at(at))).collect();
        let failed = |_| Err(io::Error::other("a thread ended early"));
        asked.into_iter().map(|t| t.join().unwrap_or_else(failed)).collect()
    });
    let mut last = None;
    let mut seen = Vec::new();
    for answer in answers {
        match answer {
            // An old primary that is there again. The one that took over may only be away for now.
            Ok(s)
                if !cfg.others.is_empty()
                    && s.system() == position.system
                    && s.timeline < position.timeline =>
            {
                last.get_or_insert_with(|| {
                    io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!(
                            "{}:{} is behind a server that took over from it",
                            s.at.host, s.at.port
                        ),
                    )
                });
            }
            Ok(s) => seen.push(s),
            // One that waiting cannot fix says more than one that is away.
            Err(e) if last.is_none() || !pg::is_retryable_stream_error(&e) => last = Some(e),
            Err(_) => {}
        }
    }
    // In a split, an old primary and its standbys go on with changes of their own.
    let mut left = Vec::new();
    for s in &seen {
        let primaries = seen.iter().filter(|p| !p.is_standby && p.system() == s.system());
        let new = primaries.max_by_key(|p| p.timeline).filter(|p| p.timeline > s.timeline);
        // A standby can also be late to hear of the new primary.
        let is_left = match new {
            Some(new) => s.is_standby && pg::is_before_split(&s.at, &new.at, s.timeline)?,
            None => true,
        };
        if is_left {
            left.push(s.clone());
        }
    }
    match last {
        Some(e) if left.is_empty() => Err(e),
        _ => Ok(left),
    }
}

/// Works beside the following of one server: gets ready to go on at a better one, and drops the slots that
/// are no longer used. Following only goes on elsewhere once this has ended, so one thread at a time changes
/// the slots and the file that names them.
pub(crate) struct Beside {
    is_over: Arc<AtomicBool>,
    /// The position from which another server can be followed, or 0.
    pub leave_at: Arc<AtomicU64>,
    /// Closing the channel ends the wait between two looks.
    worker: Option<(JoinHandle<()>, mpsc::Sender<()>)>,
}

impl Drop for Beside {
    fn drop(&mut self) {
        self.is_over.store(true, Ordering::Relaxed);
        if let Some((worker, open)) = self.worker.take() {
            drop(open);
            let _ = worker.join();
        }
    }
}

impl Beside {
    /// `all` has the whole address, and `at` is the server that is followed.
    fn start(
        all: PgReplConfig,
        at: PgReplConfig,
        slots: Slots,
        ckpt: PathBuf,
        server_file: PathBuf,
    ) -> Self {
        let is_over = Arc::new(AtomicBool::new(false));
        let leave_at = Arc::new(AtomicU64::new(0));
        let mut beside =
            Self { is_over: Arc::clone(&is_over), leave_at: Arc::clone(&leave_at), worker: None };
        let (open, closed) = mpsc::channel();
        let worker = thread::spawn(move || {
            let here = Slots::line(&at, &at.slot);
            let timeline = at.expect_server.as_ref().map_or(0, |s| s.timeline);
            // Returns whether nothing is left to do.
            let work = || -> io::Result<bool> {
                let seen = look(&all, &Position::read(&ckpt, &server_file))?;
                let servers = all.servers.unwrap_or_default();
                // As if nothing were followed yet, which tells where it should be.
                let Some(choice) = choose(&seen, servers, &slots.name) else { return Ok(false) };
                let to = &seen[choice.next.unwrap_or(choice.at)];
                let slot = to.slot_name(&slots.name);
                let there = Slots::line(&to.at, &slot);
                if there == here {
                    let is_left = slots.drop_others(&at, std::slice::from_ref(&here))?;
                    return Ok(!is_left && all.others.is_empty());
                }
                let is_here = (&to.at.host, to.at.port) == (&at.host, at.port);
                if !is_here && to.timeline > timeline {
                    // It took over from this one, whose further changes are lost.
                    leave_at.store(1, Ordering::Relaxed);
                    return Ok(false);
                }
                slots.note(&to.at, &slot)?;
                slots.drop_others(&at, &[here.clone(), there])?;
                if begins(&to.slots, &slot).is_none() {
                    let primary = seen.iter().find(|s| !s.is_standby).map(|s| &s.at);
                    let at = PgReplConfig { slot: slot.clone(), ..to.at.clone() };
                    make_slot(&at, primary, &is_over)?;
                }
                if let Some(from) = begins(&pg::slots(&to.at)?, &slot) {
                    leave_at.store(from.max(1), Ordering::Relaxed);
                }
                Ok(false)
            };
            loop {
                match work() {
                    Ok(true) => return,
                    Ok(false) => {}
                    Err(_) if is_over.load(Ordering::Relaxed) => return,
                    Err(e) => talonsearch_core::log!(
                        "talonsearch: cannot get another database server ready yet: {e}"
                    ),
                }
                if closed.recv_timeout(LOOK_EVERY) != Err(mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
            }
        });
        beside.worker = Some((worker, open));
        beside
    }
}

/// The error when no server is of the kind that is wanted, which waiting can fix.
fn none_of_kind(seen: usize, servers: Servers) -> io::Error {
    let text = match servers {
        Servers::Standby => "no server is a standby",
        _ if seen == 1 => "this server is a standby; waiting for the primary. To follow a standby, add target_session_attrs=prefer-standby to the url",
        _ => "all servers are standbys; waiting for a primary. To follow a standby, add target_session_attrs=prefer-standby to the url",
    };
    io::Error::new(io::ErrorKind::ConnectionAborted, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(is_standby: bool, timeline: u32, resume: u64, slots: &[(&str, u64, bool)]) -> Seen {
        let crate::db::Database::Pg(at) =
            crate::db::Database::connect_info("postgres://u@h/d").unwrap()
        else {
            unreachable!()
        };
        let slot = |&(name, position, is_usable): &(&str, u64, bool)| Slot {
            name: name.to_owned(),
            position,
            is_usable,
        };
        let slots = slots.iter().map(slot).collect();
        let resume = if resume == 0 { Err("new") } else { Ok(resume) };
        Seen { at, is_standby, timeline, slots, resume }
    }

    fn pick(seen: &[Seen], servers: Servers) -> Option<(usize, String, Option<usize>)> {
        choose(seen, servers, "s").map(|c| (c.at, c.slot, c.next))
    }

    #[test]
    fn a_server_is_chosen_by_its_kind_and_by_where_following_can_go_on() {
        use Servers::{Any, PreferStandby, Primary, Standby};
        let to = |at, slot: &str, next| Some((at, slot.to_owned(), next));
        // Nothing is followed yet.
        let new = [seen(false, 1, 0, &[]), seen(true, 1, 0, &[])];
        assert_eq!(pick(&new, Primary), to(0, "s", None));
        assert_eq!(pick(&new, PreferStandby), to(1, "s_standby", None));
        assert_eq!(pick(&new, Any), to(0, "s", None));
        assert_eq!(pick(&new[..1], Standby), None);
        assert_eq!(pick(&new[1..], Primary), None);
        assert_eq!(pick(&new[..1], PreferStandby), to(0, "s", None));

        // The primary is followed, and the standby has only the copy of its slot, or one that begins later.
        let copied =
            [seen(false, 1, 90, &[("s", 80, true)]), seen(true, 1, 90, &[("s", 70, false)])];
        assert_eq!(pick(&copied, Primary), to(0, "s", None));
        assert_eq!(pick(&copied, PreferStandby), to(0, "s", Some(1)));
        let late =
            [seen(false, 1, 90, &[("s", 80, true)]), seen(true, 1, 90, &[("s_standby", 95, true)])];
        assert_eq!(pick(&late, PreferStandby), to(0, "s", Some(1)));
        let ready =
            [seen(false, 1, 95, &[("s", 80, true)]), seen(true, 1, 95, &[("s_standby", 95, true)])];
        assert_eq!(pick(&ready, PreferStandby), to(1, "s_standby", None));

        // The standby that was followed has become the primary: with the copy, and without one.
        let promoted = [seen(false, 2, 90, &[("s_standby", 85, true), ("s", 80, true)])];
        assert_eq!(pick(&promoted, PreferStandby), to(0, "s", None));
        let alone = [seen(false, 2, 90, &[("s_standby", 85, true)])];
        assert_eq!(pick(&alone, Primary), to(0, "s_standby", Some(0)));

        // Nothing can go on: the slot is lost.
        let lost = [seen(true, 1, 90, &[("s_standby", 80, false)])];
        assert_eq!(pick(&lost, Standby), to(0, "s_standby", None));
    }

    #[test]
    fn each_server_of_several_has_a_time_to_answer_in_and_says_what_it_is() {
        let connect = |url| {
            let Ok(crate::db::Database::Pg(cfg)) = crate::db::Database::connect_info(url) else {
                unreachable!()
            };
            cfg
        };
        for at in connect("postgres://u@a,b/d?target_session_attrs=standby").each() {
            assert!(at.within().is_some());
            assert_eq!((at.others.len(), at.servers), (0, None));
        }
        assert!(connect("postgres://u@a/d").within().is_none());
    }

    #[test]
    fn slots_are_remembered_until_they_are_dropped() {
        let dirs = ["a", "b"].map(|n| {
            let dir = std::env::temp_dir().join(format!("talon_slots_{n}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir(&dir).unwrap();
            // A file system counts time in steps.
            thread::sleep(Duration::from_millis(20));
            dir
        });
        let open = |dir: &Path| Slots::open(dir.join("slots"), "s", dir).unwrap();
        let slots = open(&dirs[0]);
        // Nothing listens at this address.
        let at = PgReplConfig { host: "127.0.0.1".into(), port: 1, ..seen(false, 1, 0, &[]).at };
        let [a, b] = [slots.name.clone(), format!("{}_standby", slots.name)];
        for name in [&a, &a, &b] {
            slots.note(&at, name).unwrap();
        }
        let lines = [format!("127.0.0.1 1 {a}"), format!("127.0.0.1 1 {b}")];
        assert_eq!(slots.lines().unwrap(), lines);
        assert!(slots.drop_others(&at, &lines[1..]).unwrap());
        assert!(!slots.drop_others(&at, &lines).unwrap());
        let again = open(&dirs[0]);
        assert_eq!((&again.name, again.lines().unwrap()), (&a, lines.to_vec()));

        // A copy of the folder has slots of its own.
        fs::copy(dirs[0].join("slots"), dirs[1].join("slots")).unwrap();
        let copy = open(&dirs[1]);
        assert!(copy.name != a && copy.lines().unwrap().is_empty());
        assert_eq!(open(&dirs[1]).name, copy.name);
        for dir in dirs {
            fs::remove_dir_all(dir).unwrap();
        }
    }
}
