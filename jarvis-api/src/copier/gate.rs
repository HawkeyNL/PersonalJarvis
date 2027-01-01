//! Decides whether an entry may still leave. Whatever takes that permission
//! away holds the gate while it writes: once a stop, a new approval or a
//! revoked device is confirmed, no entry from before it can leave any more.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Mutex as StdMutex, MutexGuard as StdMutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{Mutex, MutexGuard};

/// Who holds the gate does one database write or hands over one entry.
const WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Stops {
    /// No new entries. Set before the database knows, and kept when it could
    /// not be told. Only a later approval clears it.
    stopped: bool,
    /// Tells an approval that a stop came after it.
    count: u64,
}

#[derive(Default)]
pub struct Gate {
    entries: Mutex<()>,
    /// The channels the owner stopped since the start.
    stops: StdMutex<BTreeMap<String, Stops>>,
}

impl Gate {
    /// Wait for an entry that is leaving. `None` when that takes too long:
    /// then nothing may leave or start, but what only takes permission away
    /// goes on.
    pub async fn enter(&self) -> Option<MutexGuard<'_, ()>> {
        tokio::time::timeout(WAIT, self.entries.lock()).await.ok()
    }

    /// Do a write that takes permission away, such as revoking a device. It is
    /// done in any case. False when an entry that was leaving meanwhile may
    /// still leave after it, so the caller must not say that none does.
    pub async fn revoking<T>(&self, write: impl Future<Output = T>) -> (T, bool) {
        let held = self.enter().await;
        let done = write.await;
        // Whoever held it until now did not know of the write; the next does.
        let settled = held.is_some() || self.enter().await.is_some();
        (done, settled)
    }

    /// Refuse new entries of a channel from now on, before waiting for the
    /// gate. Returns with the gate held, for the write.
    pub async fn stop(&self, channel_id: &str) -> Option<MutexGuard<'_, ()>> {
        {
            let mut stops = self.stops();
            let stop = stops.entry(channel_id.to_owned()).or_default();
            stop.stopped = true;
            stop.count += 1;
        }
        self.enter().await
    }

    /// How often a channel was stopped. An approval reads it before it waits
    /// for the gate, and hands it to [`Self::allow`].
    pub fn stops_of(&self, channel_id: &str) -> u64 {
        self.stops().get(channel_id).map_or(0, |stop| stop.count)
    }

    /// Call with the gate held, after an approval was stored. False, and
    /// nothing changes, when the channel was stopped since `stops`.
    pub fn allow(&self, channel_id: &str, stops: u64) -> bool {
        match self.stops().get_mut(channel_id) {
            Some(stop) if stop.count != stops => false,
            Some(stop) => {
                stop.stopped = false;
                true
            }
            None => true,
        }
    }

    pub fn is_stopped(&self, channel_id: &str) -> bool {
        self.stops()
            .get(channel_id)
            .is_some_and(|stop| stop.stopped)
    }

    /// For a channel that does not exist.
    pub fn forget(&self, channel_id: &str) {
        self.stops().remove(channel_id);
    }

    fn stops(&self) -> StdMutexGuard<'_, BTreeMap<String, Stops>> {
        self.stops.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test(start_paused = true)]
    async fn a_stop_counts_at_once_and_outlives_an_approval_before_it() {
        let gate = Gate::default();
        let approval = gate.stops_of("11");
        let approving = gate.enter().await;
        let mut stopping = Box::pin(gate.stop("11"));
        assert!(stopping.as_mut().now_or_never().is_none());
        assert!(gate.is_stopped("11") && !gate.is_stopped("12"));
        assert!(!gate.allow("11", approval));
        // Also when it waits too long for a slow approval.
        assert!(stopping.await.is_none());
        assert!(!gate.allow("11", approval) && gate.is_stopped("11"));
        drop(approving);
        let later = gate.stops_of("11");
        let _approving = gate.enter().await;
        assert!(gate.allow("11", later) && !gate.is_stopped("11"));
        assert!(gate.allow("12", 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_revocation_is_settled_only_when_nothing_is_leaving() {
        let gate = Gate::default();
        assert_eq!(gate.revoking(async { 1 }).await, (1, true));

        // An entry is leaving. The write does not wait for it for ever, the
        // confirmation does.
        let leaving = gate.enter().await;
        let written = std::cell::Cell::new(false);
        let mut revoking = Box::pin(gate.revoking(async { written.set(true) }));
        assert!(tokio::time::timeout(WAIT + WAIT / 2, revoking.as_mut())
            .await
            .is_err());
        assert!(written.get());
        drop(leaving);
        assert_eq!(revoking.await, ((), true));

        // It never ends: done, but not settled.
        let _leaving = gate.enter().await;
        assert_eq!(gate.revoking(async { 2 }).await, (2, false));
    }
}
