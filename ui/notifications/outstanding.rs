//! What a notification still has going after it was sent: a banner to take down, a sound to finish.
//! Quitting goes through `settle`, so a banner over a game is never left behind.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long `settle` gives what is left once it has asked it to end.
const WIND_DOWN: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
struct State {
    count: usize,
    ending: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Outstanding(Arc<(Mutex<State>, Condvar)>);

/// One thing still going; over when dropped.
#[derive(Debug)]
pub struct Running(Outstanding);

impl Outstanding {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0 .0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn begin(&self) -> Running {
        self.state().count += 1;
        Running(self.clone())
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.state().count
    }

    /// Waits until `done` or the deadline; returns whether it was `done`.
    fn wait_until(&self, deadline: Instant, done: impl Fn(&State) -> bool) -> bool {
        let mut state = self.state();
        while !done(&state) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = match self.0 .1.wait_timeout(state, left) {
                Ok((next, _)) => next,
                Err(e) => e.into_inner().0,
            };
        }
        true
    }

    /// Holds a banner on screen for `time`, or less if the app is quitting.
    pub fn hold(&self, time: Duration) {
        self.wait_until(Instant::now() + time, |s| s.ending);
    }

    /// Gives everything `time` to end by itself, then asks it to. Returns whether all of it ended.
    pub fn settle(&self, time: Duration) -> bool {
        if self.wait_until(Instant::now() + time, |s| s.count == 0) {
            return true;
        }
        self.state().ending = true;
        self.0 .1.notify_all();
        self.wait_until(Instant::now() + WIND_DOWN, |s| s.count == 0)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.state().count -= 1;
        self.0 .0 .1.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn quitting_ends_a_held_banner_at_once() {
        let outstanding = Outstanding::default();
        assert!(outstanding.settle(Duration::ZERO), "nothing to wait for");
        let outstanding = Outstanding::default();
        let running = outstanding.begin();
        let held = outstanding.clone();
        let banner = thread::spawn(move || {
            held.hold(Duration::from_secs(60));
            drop(running);
        });
        let started = Instant::now();
        assert!(outstanding.settle(Duration::ZERO));
        assert!(started.elapsed() < Duration::from_secs(10));
        banner.join().unwrap();
    }

    #[test]
    fn something_stuck_does_not_hold_up_quitting() {
        let outstanding = Outstanding::default();
        let _stuck = outstanding.begin();
        assert!(!outstanding.settle(Duration::ZERO));
    }
}
