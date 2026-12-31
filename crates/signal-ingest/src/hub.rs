//! Bounded in-memory event ring between the gateway and the subscriber. The
//! gateway only ever takes the short lock to push; a slow subscriber loses
//! its place in the ring and gets a gap marker.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
};

use tokio::sync::watch;
use uuid::Uuid;

use crate::{Event, EventKind, Gap, GapReason, Line, Message, Snowflake};

/// At most about 25 MiB of worst-case text.
pub const RING_EVENTS: usize = 1024;

pub struct Hub {
    /// New for every start: sequence numbers restart with it.
    pub instance_id: Uuid,
    ring: Mutex<Ring>,
    /// Sequence number of the newest entry.
    pub latest: watch::Sender<u64>,
}

/// Sequence numbers are contiguous; the last entry has `next_seq - 1`.
struct Ring {
    next_seq: u64,
    entries: VecDeque<Entry>,
}

struct Entry {
    line: Arc<str>,
    seen: Option<Seen>,
}

/// What duplicate detection needs of an event.
struct Seen {
    id: Snowflake,
    kind: EventKind,
    backfilled: bool,
    edited_at_ms: Option<i64>,
}

pub struct Batch {
    /// Set when entries after the asked position are gone: the last lost
    /// sequence number.
    pub lost_until: Option<u64>,
    pub lines: Vec<Arc<str>>,
    /// The position after this batch.
    pub last: u64,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            instance_id: Uuid::now_v7(),
            ring: Mutex::new(Ring {
                next_seq: 1,
                entries: VecDeque::new(),
            }),
            latest: watch::Sender::new(0),
        }
    }
}

impl Hub {
    fn ring(&self) -> MutexGuard<'_, Ring> {
        self.ring.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn next_seq(&self) -> u64 {
        self.ring().next_seq
    }

    /// Append one event unless the ring shows it is a repeat. A live event
    /// is still sent after its backfilled copy, so a race with the backfill
    /// never makes a fresh message look stale.
    pub fn publish(&self, mut kind: EventKind, backfilled: bool, message: Message) {
        let mut ring = self.ring();
        // ponytail: linear scan of the ring per event; index by id if message
        // rates ever make 1024 comparisons matter.
        for seen in ring.entries.iter().filter_map(|e| e.seen.as_ref()) {
            if seen.id != message.message_id {
                continue;
            }
            // Nothing follows a delete: a late create or edit is a repeat.
            if seen.kind == EventKind::Delete {
                return;
            }
            let superseded = seen.backfilled && !backfilled;
            let known_edit = seen.edited_at_ms >= message.edited_at_ms;
            match kind {
                EventKind::Create if backfilled => {
                    if known_edit {
                        return;
                    }
                    // Known, but edited while the session was lost.
                    kind = EventKind::Update;
                }
                EventKind::Create if seen.kind == EventKind::Create && !superseded => return,
                // Link previews repeat the previous edit's timestamp.
                EventKind::Update if known_edit && !superseded => return,
                _ => {}
            }
        }
        let seen = Seen {
            id: message.message_id,
            kind,
            backfilled,
            edited_at_ms: message.edited_at_ms,
        };
        let event = Event {
            seq: ring.next_seq,
            kind,
            backfilled,
            message,
        };
        self.push(&mut ring, Line::Event(event), Some(seen));
    }

    pub fn gap(&self, reason: GapReason, channel_id: Snowflake) {
        let mut ring = self.ring();
        let gap = Gap {
            seq: ring.next_seq,
            reason,
            channel_id: Some(channel_id),
        };
        self.push(&mut ring, Line::Gap(gap), None);
    }

    fn push(&self, ring: &mut Ring, line: Line<()>, seen: Option<Seen>) {
        let mut line = serde_json::to_string(&line).expect("plain data serializes");
        line.push('\n');
        if ring.entries.len() == RING_EVENTS {
            ring.entries.pop_front();
        }
        ring.entries.push_back(Entry {
            line: line.into(),
            seen,
        });
        ring.next_seq += 1;
        self.latest.send_replace(ring.next_seq - 1);
    }

    /// Up to `max` lines after sequence number `after`.
    pub fn read(&self, after: u64, max: usize) -> Batch {
        let ring = self.ring();
        let evicted = ring.next_seq - 1 - ring.entries.len() as u64;
        let start = after.max(evicted);
        let lines: Vec<_> = ring
            .entries
            .iter()
            .skip((start - evicted) as usize)
            .take(max)
            .map(|entry| entry.line.clone())
            .collect();
        Batch {
            lost_until: (after < evicted).then_some(evicted),
            last: start + lines.len() as u64,
            lines,
        }
    }
}
