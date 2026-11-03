// SPDX-License-Identifier: GPL-3.0-only
//! Purpose-state storage (`purpose-outreach.json`). Only an in-memory
//! implementation lives here; kovi keeps the real state in Postgres (P3).

use crate::js::Val;

/// Loads and saves the purpose-outreach state as a JS-shaped value.
pub trait PurposeStateStore {
    /// The persisted state, or `None` when nothing has been stored yet.
    fn load(&self) -> Option<Val>;
    /// Persist the latest state.
    fn save(&mut self, state: &Val);
}

/// In-memory store used by tests and by callers that own their own snapshot.
#[derive(Clone, Debug, Default)]
pub struct InMemoryPurposeStateStore {
    state: Option<Val>,
}

impl InMemoryPurposeStateStore {
    pub fn new() -> Self {
        Self { state: None }
    }

    pub fn with_state(state: Val) -> Self {
        Self { state: Some(state) }
    }
}

impl PurposeStateStore for InMemoryPurposeStateStore {
    fn load(&self) -> Option<Val> {
        self.state.clone()
    }

    fn save(&mut self, state: &Val) {
        self.state = Some(state.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::purpose_engine::{create_purpose_state, ensure_purpose_day};

    #[test]
    fn round_trips_state() {
        let mut store = InMemoryPurposeStateStore::new();
        assert!(store.load().is_none());
        let mut state = create_purpose_state(1_793_000_000_000.0);
        state.set("countToday", Val::Num(3.0));
        store.save(&state);
        let loaded = store.load().expect("saved state");
        assert_eq!(loaded.get("countToday").to_number(), 3.0);
        ensure_purpose_day(&mut state, 1_793_086_400_000.0);
        assert_ne!(
            state.get("day").to_string_or_empty(),
            loaded.get("day").to_string_or_empty()
        );
    }
}
