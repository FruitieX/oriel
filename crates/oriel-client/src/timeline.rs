//! How long connecting takes, from the click to the first picture: one log
//! line per connection, with when each step was reached.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::Mutex;

/// What was reached, and when since the start.
type Steps = Vec<(&'static str, Duration)>;

/// Shared by everything that takes part in connecting.
#[derive(Clone)]
pub struct Timeline {
    start: Instant,
    /// `None` once reported.
    steps: Arc<Mutex<Option<Steps>>>,
}

impl Timeline {
    /// Starts now.
    pub fn start() -> Self {
        Self {
            start: Instant::now(),
            steps: Arc::new(Mutex::new(Some(Vec::new()))),
        }
    }

    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    /// `step` is reached now. Only the first time counts.
    pub fn mark(&self, step: &'static str) {
        self.mark_at(step, Instant::now());
    }

    pub fn mark_at(&self, step: &'static str, at: Instant) {
        if let Some(steps) = self.steps.lock().as_mut()
            && !steps.iter().any(|(s, _)| *s == step)
        {
            steps.push((step, at.saturating_duration_since(self.start)));
        }
    }

    /// The first picture is on the screen: log the steps and return how
    /// long it took (the first time only).
    pub fn finish(&self) -> Option<Duration> {
        let mut steps = self.steps.lock().take()?;
        let total = self.start.elapsed();
        steps.sort_by_key(|(_, at)| *at);
        let steps: Vec<String> = steps
            .iter()
            .map(|(step, at)| format!("{step} {}", at.as_millis()))
            .collect();
        tracing::info!(
            "first picture after {} ms ({})",
            total.as_millis(),
            steps.join(", ")
        );
        Some(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_count_once_and_the_report_comes_once() {
        let t = Timeline::start();
        t.mark_at("b", t.start + Duration::from_millis(20));
        t.mark_at("a", t.start + Duration::from_millis(10));
        t.mark_at("b", t.start + Duration::from_millis(30));
        assert_eq!(
            t.steps.lock().as_ref().unwrap()[..],
            [
                ("b", Duration::from_millis(20)),
                ("a", Duration::from_millis(10))
            ]
        );
        assert!(t.clone().finish().is_some());
        assert!(t.finish().is_none());
        t.mark("late");
    }
}
