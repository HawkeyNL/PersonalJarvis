//! Decides whether an entry may still leave. Whatever takes that permission
//! away holds the gate while it writes: once a stop, a new approval or a
//! revoked device is confirmed, no entry from before it can leave any more.

use std::collections::BTreeSet;
use std::sync::{Mutex as StdMutex, PoisonError};
use std::time::Duration;

use tokio::sync::{Mutex, MutexGuard};

/// Who holds the gate does one database write or hands over one entry.
const WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct Gate {
    entries: Mutex<()>,
    /// Channels the owner stopped. Set before the database knows, and kept
    /// when it could not be told. Only a later approval clears it.
    stopped: StdMutex<BTreeSet<String>>,
}

impl Gate {
    /// Wait for an entry that is leaving. `None` when that takes too long:
    /// then nothing may leave or start, but what only takes permission away
    /// goes on.
    pub async fn enter(&self) -> Option<MutexGuard<'_, ()>> {
        tokio::time::timeout(WAIT, self.entries.lock()).await.ok()
    }

    /// Refuse new entries of a channel from now on, before waiting for the
    /// gate. Returns with the gate held, for the write.
    pub async fn stop(&self, channel_id: &str) -> Option<MutexGuard<'_, ()>> {
        self.mark(|stopped| stopped.insert(channel_id.to_owned()));
        let entered = self.enter().await;
        // An approval that held the gate meanwhile cleared it.
        self.mark(|stopped| stopped.insert(channel_id.to_owned()));
        entered
    }

    /// Call with the gate held, after an approval was stored.
    pub fn allow(&self, channel_id: &str) {
        self.mark(|stopped| stopped.remove(channel_id));
    }

    pub fn is_stopped(&self, channel_id: &str) -> bool {
        self.mark(|stopped| stopped.contains(channel_id))
    }

    fn mark<T>(&self, change: impl FnOnce(&mut BTreeSet<String>) -> T) -> T {
        change(&mut self.stopped.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test(start_paused = true)]
    async fn a_stop_counts_at_once_and_outlives_an_approval_before_it() {
        let gate = Gate::default();
        let approving = gate.enter().await;
        let mut stopping = Box::pin(gate.stop("11"));
        assert!(stopping.as_mut().now_or_never().is_none());
        assert!(gate.is_stopped("11") && !gate.is_stopped("12"));
        gate.allow("11");
        drop(approving);
        let stopped = stopping.await;
        assert!(stopped.is_some() && gate.is_stopped("11"));
        // A holder that hangs does not hold up the next stop for ever.
        assert!(gate.stop("12").await.is_none() && gate.is_stopped("12"));
        drop(stopped);
        assert!(gate.enter().await.is_some());
        gate.allow("11");
        assert!(!gate.is_stopped("11"));
    }
}
