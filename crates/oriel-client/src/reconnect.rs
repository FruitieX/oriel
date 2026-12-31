//! Getting a lost session back while its viewer stays open: the last
//! picture remains, dimmed, until the new session's first one.

use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use anyhow::Result;
use oriel_net::Paths;
use parking_lot::Mutex;

use crate::{
    connection::{self, Connected},
    session::{Sink, UiEvent},
    timeline::Timeline,
};

/// How long to wait for the new session's first picture before showing the
/// window as live anyway (a host whose displays are off sends none).
const PICTURE_WAIT: Duration = Duration::from_secs(3);

struct Attempt {
    result: Arc<Mutex<Option<Result<Connected>>>>,
    task: tokio::task::JoinHandle<()>,
}

pub struct Reconnect {
    pub since: Instant,
    /// Attempts that failed.
    failed: u32,
    next: Instant,
    running: Option<Attempt>,
    error: Option<String>,
    restored: Option<Instant>,
}

impl Reconnect {
    /// `since`: when the host was last known to be gone.
    pub fn new(since: Instant) -> Self {
        let now = Instant::now();
        Self {
            since,
            failed: 0,
            next: now + retry_delay(0),
            running: None,
            error: None,
            restored: None,
        }
    }

    /// Start the next attempt when due, and return a new connection once
    /// there is one. `sink` wakes the UI when an attempt ends.
    pub fn poll(
        &mut self,
        rt: &tokio::runtime::Handle,
        paths: &Paths,
        target: &str,
        sink: &Sink,
    ) -> Option<Connected> {
        if self.restored.is_some() {
            return None;
        }
        if let Some(attempt) = &self.running {
            let result = attempt.result.lock().take()?;
            self.running = None;
            match result {
                Ok(connected) => return Some(connected),
                Err(e) => {
                    tracing::info!("cannot reconnect to {target}: {e:#}");
                    self.failed += 1;
                    self.next = Instant::now() + retry_delay(self.failed);
                    self.error = Some(format!("{e:#}"));
                }
            }
        } else if Instant::now() >= self.next {
            tracing::info!(attempt = self.failed + 1, "reconnecting to {target}");
            let result: Arc<Mutex<Option<Result<Connected>>>> = Default::default();
            let (out, paths, target, sink) = (
                result.clone(),
                paths.clone(),
                target.to_string(),
                sink.clone(),
            );
            let task = rt.spawn(async move {
                let connected = connection::connect(&paths, &target, None, Timeline::start()).await;
                *out.lock() = Some(connected);
                sink(UiEvent::Refresh);
            });
            self.running = Some(Attempt { result, task });
        }
        None
    }

    /// When `poll` has something to do again; a running attempt wakes the
    /// UI itself.
    pub fn deadline(&self) -> Option<Instant> {
        match self.restored {
            Some(at) => Some(at + PICTURE_WAIT),
            None => self.running.is_none().then_some(self.next),
        }
    }

    /// A new session runs; its first picture is still to come.
    pub fn restored(&mut self) {
        self.restored = Some(Instant::now());
    }

    pub fn is_restored(&self) -> bool {
        self.restored.is_some()
    }

    /// The new session's picture is not coming (soon).
    pub fn overdue(&self) -> bool {
        self.restored.is_some_and(|at| at.elapsed() >= PICTURE_WAIT)
    }

    /// Why it takes so long, once it does: the first attempts fail while
    /// the network comes back after sleep.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref().filter(|_| self.failed >= 3)
    }
}

impl Drop for Reconnect {
    fn drop(&mut self) {
        if let Some(attempt) = &self.running {
            attempt.task.abort();
        }
    }
}

/// Notices that this computer slept, where `Instant` stands still meanwhile
/// (Linux and macOS; on Windows the host's silence shows it).
#[derive(Default)]
pub struct SleepWatch {
    last: Option<(Instant, SystemTime)>,
    woke: Option<Instant>,
}

impl SleepWatch {
    /// Call regularly.
    pub fn check(&mut self) {
        self.advance(Instant::now(), SystemTime::now());
    }

    fn advance(&mut self, now: Instant, wall: SystemTime) {
        if let Some((then, wall_then)) = self.last.replace((now, wall))
            && let Ok(passed) = wall.duration_since(wall_then)
            && passed.saturating_sub(now.duration_since(then)) > Duration::from_secs(3)
        {
            tracing::info!(?passed, "this computer slept");
            self.woke = Some(now);
        }
    }

    /// Whether it woke up after `at`.
    pub fn woke_since(&self, at: Instant) -> bool {
        self.woke.is_some_and(|woke| woke > at)
    }
}

/// Quick at first (a laptop waking up waits for its Wi-Fi), then easy on
/// a host that stays away.
fn retry_delay(failed: u32) -> Duration {
    Duration::from_secs(match failed {
        0..=1 => 1,
        2..=10 => 3,
        _ => 15,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_the_first_picture_only_so_long() {
        let mut r = Reconnect::new(Instant::now());
        assert!(!r.is_restored() && !r.overdue());
        assert_eq!(r.deadline(), Some(r.next));
        r.restored();
        assert!(r.is_restored() && !r.overdue());
        r.restored = Instant::now().checked_sub(PICTURE_WAIT);
        assert!(r.overdue());
    }

    #[test]
    fn notices_sleep_by_the_wall_clock() {
        let (start, wall) = (Instant::now(), SystemTime::now());
        let secs = Duration::from_secs;
        let mut s = SleepWatch::default();
        s.advance(start, wall);
        s.advance(start + secs(20), wall + secs(20));
        assert!(!s.woke_since(start));
        s.advance(start + secs(21), wall + secs(600));
        assert!(s.woke_since(start + secs(20)));
        assert!(!s.woke_since(start + secs(22)));
        // The clock set back is not sleep.
        let mut s = SleepWatch::default();
        s.advance(start, wall);
        s.advance(start + secs(1), wall - secs(600));
        assert!(!s.woke_since(start));
    }

    #[test]
    fn explains_only_a_lasting_failure() {
        let mut r = Reconnect::new(Instant::now());
        r.error = Some("no answer".into());
        r.failed = 2;
        assert_eq!(r.error(), None);
        r.failed = 3;
        assert_eq!(r.error(), Some("no answer"));
    }
}
