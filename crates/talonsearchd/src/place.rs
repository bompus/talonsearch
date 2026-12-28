//! The place that a request has among the threads that answer. A thread which waits long for its client
//! gives it up, so that another one can answer meanwhile, and takes it again before it goes on.

#[cfg(unix)]
use crate::ServerRuntime;
use crate::{ConnStream, SHORT_WAIT, WRITE_TIMEOUT};
use std::io::{ErrorKind, IoSlice, Write};
#[cfg(unix)]
use std::sync::atomic::Ordering;
#[cfg(unix)]
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long one write waits before it returns with what it has sent.
#[cfg(unix)]
pub(crate) const WRITE_WAIT: Duration = SHORT_WAIT;
/// After a time-out, Windows does not say how much was sent.
#[cfg(not(unix))]
pub(crate) const WRITE_WAIT: Duration = WRITE_TIMEOUT;

/// So much longer than at `WRITE_LEAST` may an answer take.
pub(crate) const WRITE_GRACE: Duration =
    if cfg!(test) { Duration::from_millis(1500) } else { WRITE_TIMEOUT };
/// The longest time without any progress. What a client reads makes room for more only after a megabyte or
/// two, so a slow one shows none for a while.
pub(crate) const WRITE_STALL: Duration = WRITE_GRACE.saturating_mul(2);
/// Bytes of an answer that a client has to read in a second, about as many as it has to send of a body.
const WRITE_LEAST: usize = 34 * 1024;

/// Threads that wait for slow clients. Each can hold a body or an answer in memory.
#[cfg(unix)]
const MOST_ASIDE: usize = 128;

pub(crate) struct Place<'a> {
    #[cfg(unix)]
    pool: Option<&'a Arc<ServerRuntime>>,
    #[cfg(not(unix))]
    pool: std::marker::PhantomData<&'a ()>,
    #[cfg(unix)]
    is_aside: bool,
}

#[cfg(unix)]
impl<'a> Place<'a> {
    pub(crate) const fn in_pool(pool: &'a Arc<ServerRuntime>) -> Self {
        Self { pool: Some(pool), is_aside: false }
    }

    /// Of a thread that nobody else waits for.
    #[cfg(test)]
    pub(crate) const fn alone() -> Self {
        Self { pool: None, is_aside: false }
    }

    /// Lets another thread answer in place of this one. `false` when too many do so already: then the
    /// request has to end, or slow clients would take the places of all others.
    pub(crate) fn leave(&mut self) -> bool {
        let Some(pool) = self.pool.filter(|_| !self.is_aside) else { return true };
        let mut work = pool.work.lock();
        if work.aside >= MOST_ASIDE {
            return false;
        }
        self.is_aside = true;
        work.aside += 1;
        work.workers -= 1;
        pool.busy_workers.fetch_sub(1, Ordering::AcqRel);
        if !work.conns.is_empty() {
            pool.wake_worker(work);
        }
        true
    }

    /// Call it when the client has done its part, before any work for it.
    pub(crate) fn come_back(&mut self) {
        if let Some(pool) = self.pool.filter(|_| self.is_aside) {
            self.is_aside = false;
            let mut work = pool.work.lock();
            work.aside -= 1;
            work.workers += 1;
            pool.busy_workers.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// How long to wait for a client that has kept the server waiting for `waited` and has `left`. `None`
    /// when that is too long.
    pub(crate) fn wait(&mut self, waited: Duration, left: Duration) -> Option<Duration> {
        if left.is_zero() {
            return None;
        }
        if self.pool.is_none() || self.is_aside {
            return Some(left);
        }
        match SHORT_WAIT.checked_sub(waited).filter(|short| !short.is_zero()) {
            Some(short) => Some(short.min(left)),
            None => self.leave().then_some(left),
        }
    }
}

#[cfg(unix)]
impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.come_back();
    }
}

/// Every connection has a thread of its own.
#[cfg(not(unix))]
impl Place<'_> {
    pub(crate) const fn alone() -> Self {
        Self { pool: std::marker::PhantomData }
    }

    pub(crate) const fn leave(&mut self) -> bool {
        true
    }

    pub(crate) const fn come_back(&mut self) {}

    pub(crate) fn wait(&mut self, _waited: Duration, left: Duration) -> Option<Duration> {
        (!left.is_zero()).then_some(left)
    }
}

/// Bytes of one write. The system can wait anew for each part of a longer one, and return only at its end.
const PIECE: usize = 256 * 1024;

/// Sends an answer for as long as its client reads fast enough. Looks at the clock only after a write that
/// was not the last one.
pub(crate) struct Patient<'a, 'p> {
    out: &'a mut ConnStream,
    place: &'a mut Place<'p>,
    sent: usize,
    /// When the first look was, and when the last one that found progress.
    looks: Option<(Instant, Instant)>,
}

impl<'a, 'p> Patient<'a, 'p> {
    pub(crate) const fn new(out: &'a mut ConnStream, place: &'a mut Place<'p>) -> Self {
        Self { out, place, sent: 0, looks: None }
    }

    /// Looks at the clock after a write that has sent so many bytes.
    #[cold]
    fn look(&mut self, sent: usize) -> std::io::Result<()> {
        let now = Instant::now();
        let (first, moved) = self.looks.unwrap_or((now, now));
        let moved = if sent > 0 { now } else { moved };
        self.looks = Some((first, moved));
        let may_take = WRITE_GRACE + Duration::from_secs_f64(self.sent as f64 / WRITE_LEAST as f64);
        let is_too_slow = now - first > may_take || now - moved > WRITE_STALL;
        // Without any progress, one wait has passed already.
        let is_slow = sent == 0 || now - first >= SHORT_WAIT;
        if is_too_slow || is_slow && !self.place.leave() {
            return Err(ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    fn send(
        &mut self,
        len: usize,
        write: impl Fn(&mut ConnStream) -> std::io::Result<usize>,
    ) -> std::io::Result<usize> {
        loop {
            match write(self.out) {
                Ok(n) => {
                    self.sent += n;
                    if n < len {
                        self.look(n)?;
                    }
                    return Ok(n);
                }
                Err(e) if cfg!(unix) && e.kind() == ErrorKind::WouldBlock => self.look(0)?,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Write for Patient<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.send(buf.len(), |out| out.write(&buf[..buf.len().min(PIECE)]))
    }

    /// Of two parts at most, which are the head of an answer and its body.
    fn write_vectored(&mut self, parts: &[IoSlice<'_>]) -> std::io::Result<usize> {
        let part = |n: usize| {
            let part = parts.get(n).map_or(&[][..], |part| &part[..]);
            IoSlice::new(&part[..part.len().min(PIECE)])
        };
        let len = parts.iter().map(|part| part.len()).sum();
        self.send(len, |out| out.write_vectored(&[part(0), part(1)]))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}
