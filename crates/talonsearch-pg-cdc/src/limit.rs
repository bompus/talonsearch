//! How far the indexes may be, on disk before they get there.
//!
//! On disk are, in the order in which they are written:
//! 1. the limit: no index has a change from after it. It is raised before a write that would pass it, by
//!    `AHEAD` more than needed, so that most commits find it high enough.
//! 2. the writes of the indexes, at any moment after that, in their order.
//! 3. the position: the indexes have, on disk, all changes before it, and the limit is past every row that
//!    was read from a table to make them so. The server is told of the position only then, and keeps what
//!    comes after.
//!
//! So always: the indexes have at least all before the position, and nothing from after the limit. While only
//! tables that nobody follows change, the position passes the limit, without a change in between.
//! - A kill or a power cut loses at most writes from after the position. The server sends all of these
//!   changes again, and each one sets a row to what it then was, so the end is the same.
//! - After a failover, the new server has the changes up to the point where it took over, and new ones
//!   take the place of the rest. With a limit before that point, the indexes have nothing that was lost,
//!   and go on from the position, or from that point if it comes first. With a later one they may have, and
//!   the tables are read again. That is sometimes not needed, but a lost change is never kept.
//! - Rows that were read from a table set the limit to the end of the log in the server's memory, since a
//!   query sees a commit with `synchronous_commit = off` before it is on disk. That end can lie after a
//!   record of no transaction, such as the list of the running ones, and nothing tells the two apart. So
//!   when a server is lost before such a record has left it, just after rows were read, they are read again.
//!
//! After a while without changes, and when following ends, the limit is brought back to what the indexes
//! have. Only a kill during changes and a failover before the next start together cost a needless read. A start
//! at a standby keeps the limit that it finds, also one that a kill has left too far ahead, since a standby
//! can be behind what the indexes have from another server. So there, a later failover can cost one too.

use std::cell::Cell;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use talonsearch_cdc_common::write_atomic_file;

/// 64 MiB of the server's log, or hundreds of commits of 1,000 rows, for each time that the disk is
/// waited for.
const AHEAD: u64 = 64 << 20;
/// How long after a change the limit comes back.
pub(crate) const SETTLE: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(crate) struct Limit {
    path: PathBuf,
    /// The system and the timeline that the positions are of.
    server: String,
    on_disk: u64,
    /// How far the indexes may be: by the changes written to them, and by rows read from the tables
    /// themselves, which are ahead of the changes that were sent. The limit never goes back past this.
    read_to: Cell<u64>,
    last_write: Option<Instant>,
    /// How many queries are being read whole. Until that ends, how far the indexes may be is not known.
    open: usize,
}

impl Limit {
    pub(crate) fn new(path: PathBuf, server: String, read_to: u64) -> io::Result<Self> {
        let mut limit = Self {
            path,
            server,
            on_disk: 0,
            read_to: Cell::new(read_to),
            last_write: None,
            open: 0,
        };
        limit.save(read_to)?;
        Ok(limit)
    }

    fn save(&mut self, to: u64) -> io::Result<()> {
        write_atomic_file(&self.path, format!("{} {to}", self.server).as_bytes())?;
        self.on_disk = to;
        Ok(())
    }

    /// Rows were read from a table when the server's log ended at `lsn`.
    pub(crate) fn has_read_to(&self, lsn: u64) {
        self.read_to.set(self.read_to.get().max(lsn));
    }

    /// Call before all rows of a query are read again and written.
    pub(crate) fn open(&mut self) -> io::Result<()> {
        self.open += 1;
        self.save(u64::MAX)
    }

    /// Call when they were, and the end of the server's log after that is noted.
    pub(crate) fn close(&mut self) {
        self.open -= 1;
    }

    /// Call before a position is saved. What was read can also have led to leaving a change out.
    pub(crate) fn cover_reads(&mut self) -> io::Result<()> {
        let read_to = self.read_to.get();
        if read_to > self.on_disk {
            self.save(read_to)?;
        }
        Ok(())
    }

    /// Call before the indexes get changes from before `lsn`.
    pub(crate) fn raise(&mut self, lsn: u64) -> io::Result<()> {
        self.last_write = Some(Instant::now());
        // The position comes later, and only after a reading if a followed query has to read first.
        self.has_read_to(lsn);
        let need = self.read_to.get();
        if need > self.on_disk {
            self.save(need.saturating_add(AHEAD))?;
        }
        Ok(())
    }

    /// How long until the limit is to come back to what the indexes have, if it is ahead.
    pub(crate) fn settles_in(&self) -> Option<Duration> {
        let since = self.last_write.map_or(SETTLE, |at| at.elapsed());
        (self.open == 0 && self.on_disk > self.read_to.get()).then(|| SETTLE.saturating_sub(since))
    }

    pub(crate) fn settle(&mut self) -> io::Result<()> {
        let have = self.read_to.get();
        if self.open == 0 && self.on_disk > have {
            self.save(have)?;
        }
        Ok(())
    }
}
