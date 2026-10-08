//! Last-turn retrieval trace, so replay / `decision_reason` can cite it.
//!
//! The store writes the candidate/score/cutoff line; replay append copies it
//! onto `decision_reason` (additive text, does not replace the neuro reason).

use std::sync::Mutex;

static LAST_TRACE: Mutex<Option<String>> = Mutex::new(None);

pub(super) fn record(trace: impl Into<String>) {
    let trace = trace.into();
    if let Ok(mut slot) = LAST_TRACE.lock() {
        match slot.as_mut() {
            Some(existing) => {
                existing.push_str(" | ");
                existing.push_str(&trace);
            }
            None => *slot = Some(trace),
        }
    }
}

pub(super) fn take() -> Option<String> {
    LAST_TRACE.lock().ok().and_then(|mut slot| slot.take())
}

#[cfg(test)]
mod tests {
    use super::{record, take};

    #[test]
    fn traces_accumulate_then_clear() {
        let _ = take();
        record("first");
        record("second");
        assert_eq!(take().as_deref(), Some("first | second"));
        assert_eq!(take(), None);
    }
}
