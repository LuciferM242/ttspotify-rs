//! Watchdog for the TeamTalk SDK calls the audio pipeline makes.
//!
//! `TT_InsertAudioBlock` can deadlock inside the SDK: the call drops the last
//! reference to an old input streamer while holding the reactor lock, joins
//! that streamer's thread, and the thread waits for the same lock. The whole
//! client then stops sending and receiving and the server drops the bot,
//! while the process stays alive. A call stuck this long never returns, so
//! `run_bot` abandons the client and returns an error for its supervisor.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A healthy insert returns in microseconds; a block is paced every 20ms.
pub const STALL_LIMIT: Duration = Duration::from_secs(15);
const POLL_EVERY: Duration = Duration::from_secs(1);

/// Live tests: the next watched call hangs for good, like a deadlocked insert.
#[cfg(feature = "live-hooks")]
pub static HANG_NEXT_CALL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// One bot's SDK calls in flight.
pub struct SdkWatch {
    limit: Duration,
    depth: AtomicU32,
    /// Milliseconds since `epoch()` at which the oldest call in flight
    /// started; 0 when idle.
    since_ms: AtomicU64,
}

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    // +1 keeps a call that starts in the first millisecond distinct from idle.
    epoch().elapsed().as_millis() as u64 + 1
}

impl Default for SdkWatch {
    fn default() -> Self {
        Self::new()
    }
}

/// Marks an SDK call in flight until dropped.
pub struct CallGuard<'a>(&'a SdkWatch);

impl SdkWatch {
    pub fn new() -> Self {
        Self::with_limit(STALL_LIMIT)
    }

    fn with_limit(limit: Duration) -> Self {
        let _ = epoch();
        Self { limit, depth: AtomicU32::new(0), since_ms: AtomicU64::new(0) }
    }

    pub fn enter(&self) -> CallGuard<'_> {
        if self.depth.fetch_add(1, Ordering::AcqRel) == 0 {
            self.since_ms.store(now_ms(), Ordering::Release);
        }
        #[cfg(feature = "live-hooks")]
        if HANG_NEXT_CALL.swap(false, Ordering::AcqRel) {
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
        CallGuard(self)
    }

    fn stalled(&self) -> bool {
        stalled(self.since_ms.load(Ordering::Acquire), now_ms(), self.limit)
    }

    /// Resolves once a call has been stuck for the stall limit.
    pub async fn stall(&self) {
        while !self.stalled() {
            tokio::time::sleep(POLL_EVERY).await;
        }
    }
}

impl Drop for CallGuard<'_> {
    fn drop(&mut self) {
        if self.0.depth.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.since_ms.store(0, Ordering::Release);
        }
    }
}

fn stalled(since_ms: u64, now_ms: u64, limit: Duration) -> bool {
    since_ms != 0 && now_ms.saturating_sub(since_ms) >= limit.as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(15);

    #[test]
    fn idle_is_never_stalled() {
        assert!(!stalled(0, 1_000_000, LIMIT));
    }

    #[test]
    fn a_call_inside_the_limit_is_not_stalled() {
        assert!(!stalled(1_000, 1_000 + 14_999, LIMIT));
    }

    #[test]
    fn a_call_past_the_limit_is_stalled() {
        assert!(stalled(1_000, 1_000 + 15_000, LIMIT));
    }

    #[test]
    fn clock_behind_start_does_not_underflow() {
        assert!(!stalled(5_000, 1_000, LIMIT));
    }

    #[test]
    fn guard_marks_in_flight_and_clears_when_idle() {
        let watch = SdkWatch::new();
        assert_eq!(watch.since_ms.load(Ordering::Acquire), 0);
        let outer = watch.enter();
        let started = watch.since_ms.load(Ordering::Acquire);
        assert_ne!(started, 0);
        let inner = watch.enter();
        assert_eq!(watch.since_ms.load(Ordering::Acquire), started, "oldest call keeps the stamp");
        drop(inner);
        assert_eq!(watch.since_ms.load(Ordering::Acquire), started);
        drop(outer);
        assert_eq!(watch.since_ms.load(Ordering::Acquire), 0);
    }

    #[test]
    fn each_bot_has_its_own_watch() {
        let stuck = SdkWatch::with_limit(Duration::ZERO);
        let healthy = SdkWatch::with_limit(Duration::ZERO);
        let _call = stuck.enter();
        assert!(stuck.stalled());
        assert!(!healthy.stalled());
    }

    #[tokio::test]
    async fn stall_resolves_once_a_call_is_stuck() {
        let watch = SdkWatch::with_limit(Duration::ZERO);
        assert!(!watch.stalled(), "an idle watch never reports a stall");
        let _call = watch.enter();
        let stuck = tokio::time::timeout(Duration::from_secs(5), watch.stall()).await;
        assert!(stuck.is_ok());
    }
}
