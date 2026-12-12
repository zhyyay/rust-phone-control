//! Pause-aware scheduling policy for periodic OCR monitoring.
//!
//! The UI executor performs the actual asynchronous sleeps; this module keeps
//! interval and pause policy out of the view layer.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

#[derive(Clone)]
pub struct TaskScheduler {
    interval: Duration,
    paused: Arc<AtomicBool>,
}

impl TaskScheduler {
    pub fn new(interval_seconds: u64, paused: Arc<AtomicBool>) -> Self {
        Self {
            interval: Duration::from_secs(interval_seconds.clamp(1, 30)),
            paused,
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Polling cadence while paused; no screenshots or OCR should run then.
    pub fn pause_poll_interval(&self) -> Duration {
        Duration::from_millis(200)
    }
}

#[cfg(test)]
mod tests {
    use super::TaskScheduler;
    use std::sync::{atomic::AtomicBool, Arc};
    use std::time::Duration;

    #[test]
    fn clamps_interval_and_exposes_pause_poll_cadence() {
        let scheduler = TaskScheduler::new(0, Arc::new(AtomicBool::new(false)));
        assert_eq!(scheduler.interval(), Duration::from_secs(1));
        assert_eq!(scheduler.pause_poll_interval(), Duration::from_millis(200));
        let scheduler = TaskScheduler::new(99, Arc::new(AtomicBool::new(false)));
        assert_eq!(scheduler.interval(), Duration::from_secs(30));
    }

    #[test]
    fn pause_state_is_shared_with_worker_clone() {
        let flag = Arc::new(AtomicBool::new(false));
        let scheduler = TaskScheduler::new(3, Arc::clone(&flag));
        let worker = scheduler.clone();
        scheduler.set_paused(true);
        assert!(worker.is_paused());
        worker.set_paused(false);
        assert!(!scheduler.is_paused());
        assert_eq!(scheduler.interval(), Duration::from_secs(3));
    }
}
