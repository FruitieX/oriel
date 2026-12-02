//! Auto-repeat of held keys, for platforms that do not repeat injected ones.

use std::time::{Duration, Instant};

/// Repeats pause when the client has not confirmed its held keys for this
/// long, and resume when it does.
const HELD_TIMEOUT: Duration = Duration::from_millis(300);

#[derive(Default)]
pub struct Repeat {
    /// The key held last, when it next repeats, and how often.
    key: Option<(u16, Instant, Duration)>,
    /// When the client last said which keys it holds; clients that never
    /// do (older ones) get repeats without the check.
    held_at: Option<Instant>,
}

impl Repeat {
    /// `usage` went down (or repeated). `timing` gives the delay before the
    /// first repeat and the interval after it.
    pub fn down(&mut self, usage: u16, now: Instant, timing: impl Fn() -> (Duration, Duration)) {
        if self.held_at.is_some() {
            self.held_at = Some(now);
        }
        // Modifiers (left/right Ctrl, Shift, Alt, GUI) do not repeat.
        if !(0xE0..=0xE7).contains(&usage) && self.key.is_none_or(|(u, ..)| u != usage) {
            let (delay, interval) = timing();
            self.key = Some((usage, now + delay, interval));
        }
    }

    pub fn up(&mut self, usage: u16) {
        if self.key.is_some_and(|(u, ..)| u == usage) {
            self.key = None;
        }
    }

    /// The client holds exactly these keys.
    pub fn held(&mut self, usages: &[u16], now: Instant) {
        self.held_at = Some(now);
        // A release lost on the way (or never sent) ends the repeat.
        if self.key.is_some_and(|(u, ..)| !usages.contains(&u)) {
            self.key = None;
        }
    }

    pub fn stop(&mut self) {
        self.key = None;
    }

    pub fn next(&self) -> Option<Instant> {
        self.key.map(|(_, at, _)| at)
    }

    /// The key to repeat now, if one is due.
    pub fn due(&mut self, now: Instant) -> Option<u16> {
        let (usage, at, interval) = self.key?;
        if now < at {
            return None;
        }
        // Keep to the schedule, unless far behind it.
        let next = if at + interval > now {
            at + interval
        } else {
            now + interval
        };
        self.key = Some((usage, next, interval));
        // The client went quiet: wait for it.
        let quiet = self
            .held_at
            .is_some_and(|held| now.saturating_duration_since(held) > HELD_TIMEOUT);
        (!quiet).then_some(usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const TIMING: fn() -> (Duration, Duration) = || (500 * MS, 30 * MS);

    #[test]
    fn repeats_the_last_key_until_released() {
        let t = Instant::now();
        let mut r = Repeat::default();
        r.down(4, t, TIMING);
        assert_eq!(r.due(t + 499 * MS), None);
        assert_eq!(r.due(t + 500 * MS), Some(4));
        // The repeat itself does not start the delay over.
        r.down(4, t + 500 * MS, TIMING);
        assert_eq!(r.next(), Some(t + 530 * MS));
        r.down(5, t + 510 * MS, TIMING);
        assert_eq!(r.due(t + 530 * MS), None);
        r.up(4);
        assert_eq!(r.due(t + 1010 * MS), Some(5));
        r.up(5);
        assert_eq!(r.next(), None);
        r.down(0xE1, t, TIMING);
        assert_eq!(r.next(), None);
    }

    #[test]
    fn pauses_while_the_client_is_quiet() {
        let t = Instant::now();
        let mut r = Repeat::default();
        r.held(&[], t);
        r.down(4, t, TIMING);
        assert_eq!(r.due(t + 500 * MS), None);
        r.held(&[4], t + 520 * MS);
        assert_eq!(r.due(t + 530 * MS), Some(4));
        r.held(&[], t + 540 * MS);
        assert_eq!(r.next(), None);
    }
}
