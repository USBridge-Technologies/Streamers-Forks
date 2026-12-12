//! Shared live monitor-switch override state for a switch scope (owner stream,
//! joined guests, and any capture workers they share across reconnects).
use std::sync::{
    Mutex,
    atomic::{AtomicU64, Ordering},
};

/// Live monitor override shared across all sessions and capture sources in one
/// switch scope.
#[derive(Default)]
pub struct MonitorOverride {
    slot: Mutex<Option<(String, u64)>>,
    revision: AtomicU64,
}

impl MonitorOverride {
    /// Returns the active overridden display name and its revision, if any.
    pub fn current(&self) -> Option<(String, u64)> {
        self.slot.lock().unwrap().clone()
    }

    /// Returns whether an override is currently active.
    pub fn is_set(&self) -> bool {
        self.slot.lock().unwrap().is_some()
    }

    /// Monotonic revision bumped whenever the override changes.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Sets or clears the override, returning `true` only if it changed.
    pub fn set(&self, display: Option<String>) -> bool {
        let mut slot = self.slot.lock().unwrap();
        let changed = match (slot.as_ref().map(|(d, _)| d.as_str()), display.as_deref()) {
            (Some(cur), Some(next)) => !cur.eq_ignore_ascii_case(next),
            (None, None) => false,
            _ => true,
        };
        if changed {
            let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
            *slot = display.map(|d| (d, rev));
        }
        changed
    }

    /// Clears the override only if it still names `expected` (case-insensitively).
    pub fn clear_if(&self, expected: &str) -> bool {
        let mut slot = self.slot.lock().unwrap();
        let matches = slot
            .as_ref()
            .is_some_and(|(cur, _)| cur.eq_ignore_ascii_case(expected));
        if matches {
            self.revision.fetch_add(1, Ordering::AcqRel);
            *slot = None;
        }
        matches
    }
}
