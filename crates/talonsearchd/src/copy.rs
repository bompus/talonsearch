//! Keeps copies of a leader's indexes in this server's data directory.
//!
//! One thread for each index asks the leader for its files, then for what comes next in its log. Searches
//! read the copy's directory as a live reader reads that of a writer, so they never wait for the leader.
//! Whatever fails is tried again, and until it works searches find the last whole state.

use crate::cluster::{ClusterOptions, Names, LOG_HEAD, MAX_INDEXES, PART};
use crate::fetch::{again, is_again, shown, Client};
use crate::{is_valid_index_name, IndexRegistry, Served};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use talonsearch_core::{
    free_space, CopyDir, CopyPlan, CopyState, Fetch, TalonEngine, COPY_FORMAT, VERSION,
};

const FIRST_PAUSE: Duration = Duration::from_millis(100);
const LONGEST_PAUSE: Duration = Duration::from_secs(5);
/// How often a copy asks for indexes that are new.
const LOOK_FOR_INDEXES: Duration = Duration::from_secs(2);
const MAX_NAMES_BYTES: usize = 1 << 20;
const MAX_STATE_BYTES: usize = 16 << 20;
/// Whether the names of files usually differ in more than upper and lower case here.
const FOLDS_CASE: bool = cfg!(any(windows, target_os = "macos"));

/// How one copy is doing.
#[derive(Default)]
struct Progress {
    /// Everything that the leader had at this moment is here.
    current: Mutex<Option<Instant>>,
    problem: Mutex<Option<String>>,
    failures: AtomicU64,
    /// It has a thread, which never ends.
    is_followed: AtomicBool,
    /// It cannot have a directory here.
    is_refused: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct CopyHealth {
    pub(crate) index: String,
    /// The copy has every write that the leader had taken this long ago. `None` when the leader has not
    /// been seen since this server started.
    pub(crate) behind_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    problem: Option<String>,
    #[serde(skip)]
    pub(crate) failures: u64,
}

/// The copies that this server keeps or is making, by the name of the index.
#[derive(Default)]
pub(crate) struct Copying(Mutex<BTreeMap<String, Arc<Progress>>>);

const NOT_ASKED_YET: &str = "the leader has not answered yet";

/// How the search for the indexes of the leader goes.
pub(crate) struct Looking {
    /// Why it is not known now which indexes the leader has.
    pub(crate) problem: Mutex<Option<String>>,
    pub(crate) failures: AtomicU64,
}

impl Default for Looking {
    fn default() -> Self {
        Self { problem: Mutex::new(Some(NOT_ASKED_YET.to_owned())), failures: AtomicU64::new(0) }
    }
}

impl Copying {
    pub(crate) fn has(&self, name: &str) -> bool {
        self.0.lock().contains_key(name)
    }

    /// Why an index of the leader cannot have a directory here, if it cannot. `on_windows` and
    /// `folds_case` say what kind of system this is.
    fn refusal(&self, name: &str, on_windows: bool, folds_case: bool) -> Option<String> {
        let devices = ["con", "prn", "aux", "nul"];
        let lower = name.to_ascii_lowercase();
        let port = lower.strip_prefix("com").or_else(|| lower.strip_prefix("lpt"));
        let is_port = port.is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit());
        if on_windows && (devices.contains(&&*lower) || is_port) {
            return Some("Windows keeps this name for a device".to_owned());
        }
        let known = self.0.lock();
        let other = known.keys().find(|k| folds_case && k.eq_ignore_ascii_case(name))?;
        Some(format!("this system takes its name for that of index '{other}'"))
    }

    fn is_full(&self) -> bool {
        let all = self.0.lock();
        all.values().filter(|p| p.is_followed.load(Ordering::Relaxed)).count() >= MAX_INDEXES
    }

    /// The indexes that still need a thread.
    fn waiting(&self) -> Vec<String> {
        let all = self.0.lock();
        let waits = |p: &Progress| !p.is_refused && !p.is_followed.load(Ordering::Relaxed);
        all.iter().filter(|(_, p)| waits(p)).map(|(name, _)| name.clone()).collect()
    }

    pub(crate) fn health(&self) -> Vec<CopyHealth> {
        let of = |(name, p): (&String, &Arc<Progress>)| CopyHealth {
            index: name.clone(),
            behind_seconds: p.current.lock().map(|at| {
                // Whole milliseconds: more would only be noise.
                at.elapsed().as_millis() as f64 / 1e3
            }),
            problem: p.problem.lock().clone(),
            failures: p.failures.load(Ordering::Relaxed),
        };
        self.0.lock().iter().map(of).collect()
    }
}

/// Puts back the copies that were being replaced when the server stopped. This server may have become
/// the leader since.
pub(crate) fn recover(data_dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(data_dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        let moved = name.strip_prefix('.').and_then(|n| n.strip_suffix(".copied"));
        if let Some(name) = moved.filter(|n| is_valid_index_name(n)) {
            if let Err(e) = CopyDir::recover(&data_dir.join(name)) {
                talonsearch_core::log!(
                    "talonsearchd: cannot clean up after copy '{name}' was replaced: {e}"
                );
            }
        }
    }
    Ok(())
}

/// Opens the copies that are here from before, without the leader.
pub(crate) fn open_local(data_dir: &Path) -> io::Result<Vec<(String, CopyDir)>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(data_dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if is_valid_index_name(&name) && data_dir.join(&name).join("manifest.json").exists() {
            names.push(name);
        }
    }
    names.sort_unstable();
    let mut dirs = Vec::with_capacity(names.len());
    for name in names {
        match CopyDir::open(&data_dir.join(&name)) {
            Ok(dir) => dirs.push((name, dir)),
            Err(e) => talonsearch_core::log!("talonsearchd: skipping copy '{name}': {e}"),
        }
    }
    Ok(dirs)
}

/// Starts to follow the leader, for the copies in `dirs` and every index that it has or gets.
pub(crate) fn start(reg: &Arc<IndexRegistry>, dirs: Vec<(String, CopyDir)>) -> io::Result<()> {
    for (name, dir) in dirs {
        follow(reg, name, Some(dir));
    }
    let reg = Arc::clone(reg);
    let look = move || {
        let Some(cluster) = &reg.cluster else { return };
        let Some(leader) = cluster.options.leader().map(str::to_owned) else { return };
        let mut client = Client::new(leader, cluster.options.secret.clone());
        loop {
            find_indexes(&reg, &mut client);
            thread::sleep(LOOK_FOR_INDEXES);
        }
    };
    thread::Builder::new().name("talon-look".into()).spawn(look).map(drop)
}

/// Asks the leader once for the names of its indexes, and follows the new ones.
fn find_indexes(reg: &Arc<IndexRegistry>, client: &mut Client) {
    let Some(cluster) = &reg.cluster else { return };
    for name in cluster.copying.waiting() {
        follow(reg, name, None);
    }
    let names = client.get("/cluster/indexes", MAX_NAMES_BYTES).and_then(|raw| {
        check_format(&raw)?;
        let names: Names = serde_json::from_slice(&raw)?;
        for name in names.indexes {
            if !is_valid_index_name(&name) || cluster.copying.has(&name) {
                continue;
            }
            if cluster.copying.is_full() {
                return Err(io::Error::other(format!(
                    "copies work for up to {MAX_INDEXES} indexes; '{name}' is not copied"
                )));
            }
            if let Some(why) = cluster.copying.refusal(&name, cfg!(windows), FOLDS_CASE) {
                talonsearch_core::log!("talonsearchd: index '{name}' cannot be copied: {why}");
                let problem = Mutex::new(Some(why));
                let refused = Progress { problem, is_refused: true, ..Progress::default() };
                cluster.copying.0.lock().insert(name, Arc::new(refused));
                continue;
            }
            follow(reg, name, None);
        }
        Ok(())
    });
    let now = names.err().map(|e| e.to_string());
    let look = &cluster.looking;
    if now.is_some() {
        look.failures.fetch_add(1, Ordering::Relaxed);
    }
    let was = std::mem::replace(&mut *look.problem.lock(), now.clone());
    if let Some(e) = now {
        if was.as_ref() != Some(&e) {
            talonsearch_core::log!("talonsearchd: {e}");
        }
    } else if was.is_some_and(|was| was != NOT_ASKED_YET) {
        let leader = cluster.options.leader().unwrap_or_default();
        talonsearch_core::log!("talonsearchd: {leader} answers again");
    }
}

/// Gives an index a thread that follows the leader. When there is none to have, it gets one later.
fn follow(reg: &Arc<IndexRegistry>, name: String, dir: Option<CopyDir>) {
    let Some(cluster) = &reg.cluster else { return };
    let Some(leader) = cluster.options.leader().map(str::to_owned) else { return };
    let progress = Arc::clone(cluster.copying.0.lock().entry(name.clone()).or_default());
    let client = Client::new(leader, cluster.options.secret.clone());
    let copy = Copy::new(client, Arc::clone(reg), name.clone(), dir, Arc::clone(&progress));
    let started = if cluster.copying.is_full() {
        Err(io::Error::other(format!("copies work for up to {MAX_INDEXES} indexes")))
    } else {
        // Before the thread, which takes back the problem.
        progress.is_followed.store(true, Ordering::Relaxed);
        start_thread(copy)
    };
    if let Err(e) = started {
        progress.is_followed.store(false, Ordering::Relaxed);
        let problem = Some(format!("not followed yet: {e}"));
        let mut last = progress.problem.lock();
        if *last != problem {
            talonsearch_core::log!("talonsearchd: copy '{name}': not followed yet: {e}");
            *last = problem;
        }
    }
}

fn start_thread(copy: Copy) -> io::Result<()> {
    #[cfg(test)]
    {
        let mut none = tests::NO_THREAD.lock();
        if let Some(at) = none.iter().position(|n| *n == copy.name) {
            none.remove(at);
            return Err(io::Error::other("injected"));
        }
    }
    thread::Builder::new().name("talon-follow".into()).spawn(move || copy.run()).map(drop)
}

/// The number of the format is read first, as nothing else may mean the same in another one.
fn check_format(raw: &[u8]) -> io::Result<()> {
    let bad = |e: String| io::Error::new(ErrorKind::InvalidData, e);
    let v: serde_json::Value =
        serde_json::from_slice(raw).map_err(|e| bad(format!("the leader sent bad JSON: {e}")))?;
    if v["format"].as_u64() == Some(u64::from(COPY_FORMAT)) {
        return Ok(());
    }
    let other = shown(v["version"].as_str().unwrap_or("another version"));
    Err(bad(format!(
        "the leader runs TalonSearch {other}, whose files {VERSION} cannot copy: install the same version on both servers"
    )))
}

fn no_space(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded)
}

fn check_space(dir: &Path, needed: u64) -> io::Result<()> {
    let free = free_space(dir).unwrap_or(u64::MAX);
    if free / 20 * 19 >= needed {
        return Ok(());
    }
    let mib = |n: u64| n.div_ceil(1 << 20);
    Err(io::Error::new(
        ErrorKind::StorageFull,
        format!("the disk is too full: {} MiB have to come, {} are free", mib(needed), mib(free)),
    ))
}

/// Keeps one index like the leader's.
struct Copy {
    client: Client,
    reg: Arc<IndexRegistry>,
    id: u64,
    name: String,
    dir: Option<CopyDir>,
    /// The leader's generation and log that are here, or `None` when a new state has to come.
    at: Option<(u64, u64)>,
    progress: Arc<Progress>,
    /// Files that have arrived whole.
    fetched: u64,
    /// The directory in place has no reader for searches yet. They may still use the one of a directory
    /// that is gone.
    needs_reader: bool,
}

/// What the leader says about its log.
struct LogPart {
    raw: Vec<u8>,
    /// How long the log is that was asked for, or `None` when it is gone.
    len: Option<u64>,
    /// Where the leader is now.
    now: (u64, u64),
}

impl LogPart {
    fn bytes(&self) -> &[u8] {
        &self.raw[LOG_HEAD..]
    }
}

impl Copy {
    fn new(
        client: Client,
        reg: Arc<IndexRegistry>,
        name: String,
        dir: Option<CopyDir>,
        progress: Arc<Progress>,
    ) -> Self {
        // Random, so that a leader does not take two copies for one.
        let id = std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), 0);
        Self { client, reg, id, name, dir, at: None, progress, fetched: 0, needs_reader: false }
    }

    fn run(mut self) {
        let (mut pause, mut fetched) = (FIRST_PAUSE, 0);
        loop {
            match self.guarded_round() {
                Ok(()) => {
                    pause = FIRST_PAUSE;
                    if self.progress.problem.lock().take().is_some() {
                        talonsearch_core::log!("talonsearchd: copy '{}' follows again", self.name);
                    }
                }
                Err(e) if is_again(&e) => {
                    self.at = None;
                    thread::sleep(FIRST_PAUSE);
                }
                Err(e) => {
                    self.at = None;
                    self.progress.failures.fetch_add(1, Ordering::Relaxed);
                    let problem = Some(e.to_string());
                    let mut last = self.progress.problem.lock();
                    if *last != problem {
                        talonsearch_core::log!("talonsearchd: copy '{}': {e}", self.name);
                        *last = problem;
                    }
                    drop(last);
                    if self.fetched > fetched {
                        // It goes on, so a bad network need not make it slow as well.
                        (pause, fetched) = (FIRST_PAUSE, self.fetched);
                    }
                    thread::sleep(pause);
                    pause = (pause * 2).min(LONGEST_PAUSE);
                }
            }
        }
    }

    /// A round in which a panic, too, is only something to try again. Otherwise nothing would follow the
    /// leader any more, while searches went on.
    fn guarded_round(&mut self) -> io::Result<()> {
        catch_unwind(AssertUnwindSafe(|| self.round())).unwrap_or_else(|_| {
            // It is read from the disk again.
            self.dir = None;
            Err(io::Error::other("following failed in a way that it should not; see the log"))
        })
    }

    fn round(&mut self) -> io::Result<()> {
        // Before anything that needs the leader.
        self.serve()?;
        if self.at.is_none() {
            self.take_state()?;
        }
        self.take_log(true).map(drop)
    }

    /// The route for `what`. More of its query can follow.
    fn path(&self, what: &str) -> String {
        format!("/cluster/indexes/{}/{what}?copy={}", self.name, self.id)
    }

    fn get_log(&mut self, log: u64, from: u64, most: u64, wait: bool) -> io::Result<LogPart> {
        let most = most.min(PART as u64);
        let wait = match self.at.filter(|_| wait) {
            Some((generation, _)) => format!("&wait=1&generation={generation}"),
            None => String::new(),
        };
        let path = format!("{}&log={log}&from={from}&most={most}{wait}", self.path("log"));
        let raw = self.client.get(&path, LOG_HEAD + most as usize)?;
        let mut head = raw.as_chunks::<8>().0.iter().map(|n| u64::from_le_bytes(*n));
        let mut next = || {
            let short = || io::Error::new(ErrorKind::InvalidData, "the leader sent half an answer");
            head.next().ok_or_else(short)
        };
        let (len, now) = (next()?, (next()?, next()?));
        next()?;
        Ok(LogPart { raw, len: Some(len).filter(|l| *l != u64::MAX), now })
    }

    /// Takes what is new in the log, up to where the leader was when it answered first. With `wait`, the
    /// leader waits a second for something new. Returns whether the leader still writes to this log.
    fn take_log(&mut self, wait: bool) -> io::Result<bool> {
        let asked = Instant::now();
        let position = self.dir.as_ref().and_then(CopyDir::log_position);
        let Some((log, from)) = position else {
            self.at = None;
            return Ok(false);
        };
        let mut part = self.get_log(log, from, u64::MAX, wait)?;
        let now = part.now;
        let Some(len) = part.len else {
            self.at = None;
            return Ok(false);
        };
        let taken = loop {
            let Some(dir) = &mut self.dir else { return Ok(false) };
            let had = dir.log_position().map_or(len, |(_, from)| from);
            let left = len.checked_sub(had).filter(|left| part.bytes().len() as u64 <= *left);
            let Some(left) = left else {
                break Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "the leader sent more log than it has",
                ));
            };
            // Little is not worth asking the system each time. It says so itself when it is too much.
            let room = if left > PART as u64 { check_space(dir.root(), left) } else { Ok(()) };
            if let Err(e) = room.and_then(|()| dir.add_log(part.bytes())) {
                break Err(e);
            }
            let from = dir.log_position().map_or(len, |(_, from)| from);
            if from >= len {
                // Only here does a write of the leader end for certain.
                break if len == dir.published() { Ok(()) } else { dir.publish(len) };
            }
            if part.bytes().is_empty() {
                break Err(io::Error::new(ErrorKind::InvalidData, "the leader sent no more log"));
            }
            part = self.get_log(log, from, len - from, false)?;
        };
        if let Err(e) = taken {
            // More of it would not make it right.
            if let Some(dir) = self.dir.as_mut().filter(|_| e.kind() == ErrorKind::InvalidData) {
                dir.forget_log();
            }
            return Err(e);
        }
        self.show()?;
        // Also after a merge, which changes no document.
        let goes_on = now.1 == log;
        if goes_on {
            *self.progress.current.lock() = Some(asked);
        }
        self.at.take_if(|at| *at != now);
        Ok(goes_on)
    }

    /// Lets the reader that answers searches take up what is new, before a search has to wait for it.
    fn show(&self) -> io::Result<()> {
        match self.reg.get(&self.name) {
            Some(served) if !served.catch_up() => {
                Err(io::Error::other("the new files cannot be read; searches use the old ones"))
            }
            _ => Ok(()),
        }
    }

    fn get_state(&mut self) -> io::Result<CopyState> {
        #[derive(serde::Deserialize)]
        struct Answer {
            state: CopyState,
        }
        let raw = self.client.get(&self.path("state"), MAX_STATE_BYTES)?;
        check_format(&raw)?;
        let answer: Answer = serde_json::from_slice(&raw).map_err(|e| {
            let e = shown(&e.to_string());
            io::Error::new(ErrorKind::InvalidData, format!("the leader sent a bad state: {e}"))
        })?;
        Ok(answer.state)
    }

    /// Copies what is missing of the leader's index, then puts it in place.
    fn take_state(&mut self) -> io::Result<()> {
        let asked = Instant::now();
        let state = self.get_state()?;
        self.check_settings(&state)?;
        let at = (state.generation, state.log);
        let root = self.reg.data_dir.join(&self.name);
        let next = CopyDir::beside(&root)?.0;
        // When the last replacement failed in the middle and could not be undone.
        CopyDir::recover(&root)?;
        if self.dir.is_none() {
            self.dir = Some(CopyDir::open(&root)?);
        }
        let Some(dir) = &mut self.dir else { return Ok(()) };
        if !dir.has_state() || dir.schema()?.differences(&state.schema).is_empty() {
            if next.exists() {
                CopyDir::open(&next)?.delete()?;
            }
            let plan = dir.plan(state)?;
            self.fetch_and_finish(plan, None)?;
            self.needs_reader = self.reg.get(&self.name).is_none();
            self.serve()?;
            self.show()?;
        } else {
            // Readers keep the settings that they were opened with, so they need a new directory.
            let mut new = CopyDir::open_private(&next, &root)?;
            if new.has_state() && !new.schema()?.differences(&state.schema).is_empty() {
                // Of an attempt before the leader changed the settings again.
                new.delete()?;
                new = CopyDir::open_private(&next, &root)?;
            }
            let plan = new.plan(state)?;
            self.fetch_and_finish(plan, Some(&mut new))?;
            #[cfg(test)]
            if tests::FAIL_TO_MOVE.replace(false) {
                return Err(io::Error::other("injected"));
            }
            new.move_to(&root)?;
            self.dir = Some(new);
            self.needs_reader = true;
            self.serve()?;
        }
        self.at = Some(at);
        // The log may have been followed since, while the files came.
        let mut current = self.progress.current.lock();
        *current = (*current).max(Some(asked));
        Ok(())
    }

    /// Opens the copy for searches, in place of the one with other settings if there is one.
    fn serve(&mut self) -> io::Result<()> {
        if !self.needs_reader {
            return Ok(());
        }
        #[cfg(test)]
        assert!(!tests::PANIC_TO_SERVE.replace(false), "injected");
        #[cfg(test)]
        if tests::FAIL_TO_SERVE.replace(false) {
            return Err(io::Error::other("injected"));
        }
        let root = self.reg.data_dir.join(&self.name);
        let engine = Arc::new(TalonEngine::open_read_only_live(&root)?);
        self.reg.put(&self.name, Served::new(engine));
        self.needs_reader = false;
        Ok(())
    }

    fn check_settings(&self, state: &CopyState) -> io::Result<()> {
        let expected = self.options().expected.iter().find(|(name, _)| *name == self.name);
        let differ = expected.map_or_else(Vec::new, |(_, s)| s.differences(&state.schema));
        if differ.is_empty() {
            return Ok(());
        }
        Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("this server's config has a different {} than the leader", differ.join(", ")),
        ))
    }

    fn options(&self) -> &ClusterOptions {
        // Only a server with these options makes copies.
        &self.reg.cluster.as_ref().expect("a copy without a cluster").options
    }

    /// `new` is the directory that `plan` is for, when it is not the one in use.
    fn fetch_and_finish(
        &mut self,
        plan: CopyPlan,
        mut new: Option<&mut CopyDir>,
    ) -> io::Result<()> {
        let done = self.fetch_all(plan, new.as_deref().map(|d| d.root().to_path_buf()));
        let done = done.and_then(|plan| {
            let dir = new.as_deref_mut().or(self.dir.as_mut());
            dir.map_or(Ok(()), |dir| dir.finish(plan))
        });
        if let Err(e) = &done {
            if no_space(e) {
                // Or the disk would stay full for everything else on this server.
                if let Some(dir) = new.or(self.dir.as_mut()) {
                    dir.remove_unused();
                }
            }
        }
        done
    }

    fn fetch_all(&mut self, mut plan: CopyPlan, new: Option<PathBuf>) -> io::Result<CopyPlan> {
        let needed = plan.bytes_missing();
        let root = new.clone().unwrap_or_else(|| self.reg.data_dir.join(&self.name));
        check_space(&root, needed)?;
        // After a merge the log goes on, so searches can have new writes before all files are here.
        let mut goes_on = new.is_none() && plan.keeps_log();
        for f in std::mem::take(&mut plan.missing) {
            self.fetch_file(&f, &mut goes_on)?;
        }
        while let Some((from, left)) = plan.log_missing() {
            let part = self.get_log(plan.state().log, from, left, false)?;
            if part.len.is_none() || part.bytes().is_empty() {
                return Err(again());
            }
            plan.add_log(part.bytes())?;
        }
        if plan.keeps_log() {
            let wanted = plan.state().log_len;
            while self.dir.as_ref().is_some_and(|d| d.published() < wanted) {
                let before = self.dir.as_ref().map(CopyDir::published);
                self.take_log(false)?;
                if self.dir.as_ref().map(CopyDir::published) == before {
                    return Err(again());
                }
            }
        }
        Ok(plan)
    }

    fn fetch_file(&mut self, f: &Fetch, goes_on: &mut bool) -> io::Result<()> {
        let mut file = f.open()?;
        let mut from = f.received();
        while from < f.size {
            let most = (f.size - from).min(PART as u64);
            let path = format!("{}&name={}&from={from}&most={most}", self.path("file"), f.name);
            let part = self.client.get(&path, most as usize)?;
            if part.is_empty() {
                return Err(io::Error::new(ErrorKind::InvalidData, "the leader sent a short file"));
            }
            file.write_all(&part)?;
            from += part.len() as u64;
            if *goes_on {
                // Not after a flush, which replaces the log. The next state has the new one.
                *goes_on = self.take_log(false)?;
            }
        }
        drop(file);
        f.finish()?;
        self.fetched += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::Cluster;
    use crate::metrics::SlowLog;
    use crate::{dispatch_http, ConnStream, ServerRuntime};
    use std::cell::Cell;
    use std::net::TcpListener;
    use talonsearch_core::{DocInput, IndexSchema, StemmerMode};

    thread_local! {
        /// The next attempt on this thread to open a copy for searches fails.
        pub(super) static FAIL_TO_SERVE: Cell<bool> = const { Cell::new(false) };
        /// The same, with a panic.
        pub(super) static PANIC_TO_SERVE: Cell<bool> = const { Cell::new(false) };
        /// The next copy with other settings is not put in place once it is whole.
        pub(super) static FAIL_TO_MOVE: Cell<bool> = const { Cell::new(false) };
    }

    /// The next thread for each of these indexes cannot be had.
    pub(super) static NO_THREAD: Mutex<Vec<String>> = Mutex::new(Vec::new());

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn registry(dir: &Path, leader: Option<&str>) -> Arc<IndexRegistry> {
        let options = ClusterOptions::new("the-secret-of-this-test", leader).unwrap();
        let (dir, slow) = (dir.to_path_buf(), SlowLog::new(None, false));
        let is_copy = leader.is_some();
        let reg = IndexRegistry::open(dir, false, is_copy, Vec::new(), None, slow, Some(options));
        Arc::new(reg.unwrap())
    }

    /// A leader in this process, and what keeps one of its indexes like it. Nothing runs by itself.
    fn leader_and_copy(name: &str) -> (Arc<IndexRegistry>, Copy, Dir) {
        leader_and_copy_of(new_dir(name))
    }

    fn new_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("talon_puller_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// The same with the indexes that are in `leader` and `copy` of the directory.
    fn leader_and_copy_of(dir: PathBuf) -> (Arc<IndexRegistry>, Copy, Dir) {
        let leader = registry(&dir.join("leader"), None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let runtime = ServerRuntime::start(Arc::clone(&leader)).unwrap();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                runtime.accept_stream(ConnStream::Tcp(stream));
            }
        });
        let reg = registry(&dir.join("copy"), Some(&url));
        let Cluster { options, .. } = reg.cluster.as_ref().unwrap();
        let client = Client::new(url, options.secret.clone());
        let copy = Copy::new(client, Arc::clone(&reg), "docs".into(), None, Arc::default());
        (leader, copy, Dir(dir))
    }

    /// Again when the server has closed the connection, as `Copy::run` does. In a test it does so after
    /// 0.3 seconds without a request, which can pass at any point on a busy machine.
    fn connected<T>(copy: &mut Copy, step: impl Fn(&mut Copy) -> io::Result<T>) -> io::Result<T> {
        loop {
            match step(copy) {
                Err(e) if e.kind() == ErrorKind::NotConnected => copy.at = None,
                done => return done,
            }
        }
    }

    fn doc(id: u64, title: &str) -> DocInput {
        DocInput { id, title: title.into(), ..DocInput::default() }
    }

    #[test]
    fn a_panic_does_not_end_the_following() {
        let (leader, mut copy, _dir) = leader_and_copy("panic");
        let docs = leader.create_or_build("docs", IndexSchema::default(), None, 1).unwrap();
        docs.upsert_live(doc(1, "one")).unwrap();
        PANIC_TO_SERVE.set(true);
        assert!(connected(&mut copy, Copy::guarded_round)
            .unwrap_err()
            .to_string()
            .contains("see the log"));
        copy.at = None;
        connected(&mut copy, Copy::guarded_round).unwrap();
        docs.upsert_live(doc(2, "two")).unwrap();
        connected(&mut copy, Copy::guarded_round).unwrap();
        assert_eq!(copy.reg.get("docs").unwrap().get_doc(2).unwrap().unwrap().title, "two");
    }

    #[test]
    fn names_that_the_system_cannot_tell_apart_are_not_copied() {
        let copying = Copying::default();
        for name in ["docs", "aux1", "Notes"] {
            assert_eq!(copying.refusal(name, true, true), None, "{name}");
            copying.0.lock().insert(name.to_owned(), Arc::default());
        }
        for name in ["DOCS", "Docs", "notes"] {
            assert!(copying.refusal(name, false, true).is_some(), "{name}");
            assert_eq!(copying.refusal(name, false, false), None, "{name}");
        }
        for name in ["CON", "nul", "Com1", "LPT9", "aux"] {
            assert!(copying.refusal(name, true, false).is_some(), "{name}");
            assert_eq!(copying.refusal(name, false, true), None, "{name}");
        }
        for name in ["com", "com10", "console", "lptx"] {
            assert_eq!(copying.refusal(name, true, true), None, "{name}");
        }
    }

    #[test]
    fn a_reader_that_could_not_be_replaced_is_replaced_later() {
        let (leader, mut copy, _dir) = leader_and_copy("reader");
        for (round, block) in [4u16, 8, 16].into_iter().enumerate() {
            let schema = IndexSchema { docstore_block_size: block, ..IndexSchema::default() };
            leader.delete("docs").unwrap();
            let docs = leader.create_or_build("docs", schema, None, 1).unwrap();
            docs.upsert_live(doc(1, &format!("round{round}"))).unwrap();
            // Of the first copy, or of one with other settings than the one before.
            copy.at = None;
            FAIL_TO_SERVE.set(true);
            assert!(connected(&mut copy, Copy::round)
                .unwrap_err()
                .to_string()
                .contains("injected"));
            copy.at = None;
            connected(&mut copy, Copy::round).unwrap();
            docs.upsert_live(doc(2, &format!("later{round}"))).unwrap();
            connected(&mut copy, Copy::round).unwrap();
            let served = copy.reg.get("docs").unwrap();
            assert_eq!(served.schema().docstore_block_size, block);
            assert_eq!(served.get_doc(1).unwrap().unwrap().title, format!("round{round}"));
            assert_eq!(served.get_doc(2).unwrap().unwrap().title, format!("later{round}"));
        }
    }

    fn copy_files(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap().map(Result::unwrap) {
            let to = to.join(entry.file_name());
            if entry.path().is_dir() {
                copy_files(&entry.path(), &to);
            } else {
                fs::copy(entry.path(), to).unwrap();
            }
        }
    }

    /// Both servers have a new version, and the files of the index that an earlier one made.
    #[test]
    fn a_copy_waits_for_the_leader_to_build_an_old_index_again() {
        let dir = new_dir("upgrade");
        let old = concat!(env!("CARGO_MANIFEST_DIR"), "/../talonsearch-core/tests/formats/1/index");
        for server in ["leader", "copy"] {
            copy_files(Path::new(old), &dir.join(server).join("docs"));
        }
        let (leader, mut copy, dir) = leader_and_copy_of(dir);
        let manifest = || fs::read(dir.0.join("copy/docs/manifest.json")).unwrap();
        let before = manifest();
        let search = |reg: &IndexRegistry| {
            let (mut out, how) = (Vec::new(), Default::default());
            let path = "/indexes/docs/search";
            let (status, _) =
                dispatch_http("POST", path, "", br#"{"q":"a"}"#, how, reg, &mut out, &mut None);
            (status, String::from_utf8(out).unwrap())
        };
        // As the server's own thread does. A copy leaves it to the leader.
        copy.reg.bring_in_outdated();
        for _ in 0..2 {
            let e = connected(&mut copy, Copy::round).unwrap_err().to_string();
            assert!(e.contains("503") && e.contains("is being built again"), "{e}");
        }
        assert!(search(&leader).1.contains("index_upgrading"));
        let (status, text) = search(&copy.reg);
        assert!(status.starts_with("503") && text.contains("index_outdated"), "{text}");
        assert!(text.contains(copy.reg.leader().unwrap()), "{text}");
        assert_eq!((manifest(), copy.reg.outdated(false).len()), (before, 1));

        leader.bring_in_outdated();
        connected(&mut copy, Copy::round).unwrap();
        let (here, there) = (copy.reg.get("docs").unwrap(), leader.get("docs").unwrap());
        assert!(here.sizes().documents > 50 && here.sizes().documents == there.sizes().documents);
        assert_eq!(search(&copy.reg).0, "200 OK");
        assert_eq!(copy.reg.outdated(false), Vec::<String>::new());
    }

    /// A new copy knows no index yet, so none can tell what is wrong.
    #[test]
    fn a_copy_that_cannot_find_out_the_indexes_says_so() {
        let (_leader, copy, dir) = leader_and_copy("looking");
        let url = copy.reg.leader().unwrap().to_owned();
        let told = || {
            let mut out = Vec::new();
            let get = |path, out: &mut Vec<u8>| {
                dispatch_http("GET", path, "", b"", Default::default(), &copy.reg, out, &mut None);
                String::from_utf8(out.clone()).unwrap()
            };
            let health: serde_json::Value =
                serde_json::from_str(&get("/health", &mut out)).unwrap();
            (
                health["ok"] == true,
                health["problem"].as_str().map(str::to_owned),
                get("/metrics", &mut out),
            )
        };
        assert_eq!(told().1.as_deref(), Some(NOT_ASKED_YET));
        let options = |secret| ClusterOptions::new(secret, Some(&url)).unwrap();
        let mut wrong = Client::new(url.clone(), options("not-the-secret-of-it").secret);
        find_indexes(&copy.reg, &mut wrong);
        let (ok, problem, metrics) = told();
        assert!(
            !ok && problem.as_ref().is_some_and(|p| p.contains("another secret")),
            "{problem:?}"
        );
        assert!(metrics.contains("talonsearch_leader_answers 0\n"), "{metrics}");
        assert!(metrics.contains("talonsearch_leader_failures_total 1\n"), "{metrics}");

        let mut right = Client::new(url.clone(), options("the-secret-of-this-test").secret);
        find_indexes(&copy.reg, &mut right);
        let (ok, problem, metrics) = told();
        assert!(ok && problem.is_none(), "{problem:?}");
        assert!(metrics.contains("talonsearch_leader_answers 1\n"), "{metrics}");

        // With something to search it is of use without its leader, and nobody should take it away.
        let engine = TalonEngine::create_empty(&dir.0.join("alone"), IndexSchema::default());
        copy.reg.put("docs", Served::new(Arc::new(engine.unwrap())));
        find_indexes(&copy.reg, &mut wrong);
        let (ok, problem, _) = told();
        assert!(ok && problem.is_some());
    }

    /// By the routes of one index and by those of several.
    #[test]
    fn an_index_that_is_not_here_yet_is_told_from_one_that_does_not_exist() {
        let (_leader, copy, _dir) = leader_and_copy("notyet");
        let cluster = copy.reg.cluster.as_ref().unwrap();
        cluster.copying.0.lock().insert("coming".to_owned(), Arc::default());
        for (name, status, code) in [
            ("coming", "503 Service Unavailable", "index_copying"),
            ("none", "404 Not Found", "index_not_found"),
        ] {
            let one = (format!("/indexes/{name}/search"), r#"{"q":"mug"}"#.to_owned());
            let several = ("/search".to_owned(), format!(r#"{{"q":"mug","indexes":["{name}"]}}"#));
            for (path, body) in [one, several] {
                let mut out = Vec::new();
                let reply = dispatch_http(
                    "POST",
                    &path,
                    "",
                    body.as_bytes(),
                    Default::default(),
                    &copy.reg,
                    &mut out,
                    &mut None,
                );
                assert_eq!(reply, (status, None), "{path}");
                assert!(String::from_utf8(out).unwrap().contains(code), "{path}");
            }
        }
    }

    /// The leader was built again twice, and the first of those copies was never put in place.
    #[test]
    fn a_copy_that_was_left_beside_takes_no_documents_of_other_settings() {
        let (leader, mut copy, _dir) = leader_and_copy("beside");
        let build = |stemmer: StemmerMode, title: &str| {
            let _ = leader.delete("docs");
            let schema = IndexSchema { stemmer, ..IndexSchema::default() };
            let docs = leader.create_or_build("docs", schema, None, 1).unwrap();
            docs.upsert_live(doc(1, title)).unwrap();
            docs.flush_l0(1).unwrap();
        };
        build(StemmerMode::English, "one");
        connected(&mut copy, Copy::round).unwrap();
        build(StemmerMode::None, "two");
        copy.at = None;
        FAIL_TO_MOVE.set(true);
        connected(&mut copy, Copy::round).unwrap_err();
        build(StemmerMode::Spanish, "gatos");
        copy.at = None;
        connected(&mut copy, Copy::round).unwrap();
        let served = copy.reg.get("docs").unwrap();
        assert_eq!(served.schema().stemmer, StemmerMode::Spanish);
        assert_eq!(served.search_parsed("gato", 9).unwrap().total_hits, 1);
    }

    /// A large batch becomes a segment, which takes a while to arrive. A later write is in the log at once.
    #[test]
    fn a_later_write_is_not_shown_before_an_earlier_batch() {
        let (leader, mut copy, _dir) = leader_and_copy("order");
        let docs = leader.create_or_build("docs", IndexSchema::default(), None, 1).unwrap();
        for round in 0..3u64 {
            // Otherwise the batch replaces the log.
            docs.flush_l0(1).unwrap();
            copy.at = None;
            connected(&mut copy, Copy::round).unwrap();
            let batch: Vec<_> = (100..200).map(|i| doc(round * 1000 + i, "batch")).collect();
            docs.ingest_segment_from_docs(&batch, 1).unwrap();
            docs.upsert_live(doc(round + 2, "later")).unwrap();
            let served = copy.reg.get("docs").unwrap();
            let seen = || {
                (
                    served.get_doc(round * 1000 + 100).unwrap().is_some(),
                    served.get_doc(round + 2).unwrap(),
                )
            };
            let current = *copy.progress.current.lock();
            // As it is while files arrive, and between two rounds.
            assert!(!connected(&mut copy, |c| c.take_log(round % 2 == 0)).unwrap());
            assert_eq!(seen(), (false, None), "{round}");
            assert_eq!(*copy.progress.current.lock(), current);
            connected(&mut copy, Copy::round).unwrap();
            assert!(matches!(seen(), (true, Some(_))), "{round}");
        }
    }

    /// As many as one copy can have, two of which get no thread at first, one that is new and one
    /// that was here.
    #[test]
    fn a_copy_follows_as_many_indexes_as_it_says() {
        let (leader, copy, _dir) = leader_and_copy("many");
        let make = |name: &str| {
            let index = leader.create_or_build(name, IndexSchema::default(), None, 1).unwrap();
            index.upsert_live(doc(1, name)).unwrap();
        };
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(20);
            while !done() {
                assert!(
                    Instant::now() < end,
                    "{what}: {:?}",
                    copy.reg.cluster.as_ref().unwrap().copying.health()
                );
                thread::sleep(Duration::from_millis(20));
            }
        };
        let name = |i: usize| format!("i{i}");
        let has = |i| copy.reg.get(&name(i)).is_some_and(|x| x.get_doc(1).unwrap().is_some());
        (0..MAX_INDEXES - 1).for_each(|i| make(&name(i)));
        *NO_THREAD.lock() = vec![name(3), name(5)];
        let here = CopyDir::open(&copy.reg.data_dir.join(name(5))).unwrap();
        start(&copy.reg, vec![(name(5), here)]).unwrap();
        until("all but one", &|| (0..MAX_INDEXES - 1).all(has));
        make(&name(MAX_INDEXES - 1));
        until("the last one", &|| has(MAX_INDEXES - 1));
        make("one-more");
        thread::sleep(LOOK_FOR_INDEXES + Duration::from_millis(500));
        assert!(copy.reg.get("one-more").is_none());
        // All of them still follow.
        for name in ["i0", "i3", "i5"] {
            leader.get(name).unwrap().upsert_live(doc(2, "new")).unwrap();
        }
        until("new writes", &|| {
            ["i0", "i3", "i5"]
                .iter()
                .all(|n| copy.reg.get(n).unwrap().get_doc(2).unwrap().is_some())
        });
    }

    /// The old copy was moved away, and neither the new one nor the old one could be moved in.
    #[test]
    fn a_copy_that_lost_its_place_gets_it_back() {
        let (leader, mut copy, dir) = leader_and_copy("place");
        let docs = leader.create_or_build("docs", IndexSchema::default(), None, 1).unwrap();
        docs.upsert_live(doc(1, "one")).unwrap();
        connected(&mut copy, Copy::round).unwrap();
        let root = dir.0.join("copy/docs");
        fs::rename(&root, CopyDir::beside(&root).unwrap().1).unwrap();
        copy.at = None;
        docs.upsert_live(doc(2, "two")).unwrap();
        connected(&mut copy, Copy::round).unwrap();
        assert!(copy.reg.get("docs").unwrap().get_doc(2).unwrap().is_some());
        assert!(TalonEngine::open_read_only_live(&root).unwrap().get_doc(2).unwrap().is_some());
    }

    /// Files can take long to arrive, and the log is followed meanwhile.
    #[test]
    fn new_files_do_not_make_a_copy_look_further_behind() {
        let (leader, mut copy, _dir) = leader_and_copy("behind");
        let docs = leader.create_or_build("docs", IndexSchema::default(), None, 1).unwrap();
        docs.upsert_live(doc(1, "one")).unwrap();
        connected(&mut copy, Copy::round).unwrap();
        // As if the log had been followed after the state was asked for.
        let later = Some(Instant::now() + Duration::from_secs(60));
        *copy.progress.current.lock() = later;
        docs.upsert_live(doc(2, "two")).unwrap();
        docs.compact(1).unwrap();
        connected(&mut copy, Copy::take_state).unwrap();
        assert_eq!(*copy.progress.current.lock(), later);
    }
}
