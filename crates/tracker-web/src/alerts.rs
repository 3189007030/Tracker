//! Log each operational condition at most once per minute, even during overload.
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

pub(crate) static READ_LIMIT: Alert = Alert::new();
pub(crate) static FEED_LIMIT: Alert = Alert::new();
pub(crate) static STALE: Alert = Alert::new();
pub(crate) static OVERSIZE: Alert = Alert::new();

pub(crate) struct Alert(Mutex<Option<Instant>>);

impl Alert {
    const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn admit(&self, now: Instant) -> bool {
        let Ok(mut last) = self.0.try_lock() else {
            return false;
        };
        if last.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(60)) {
            return false;
        }
        *last = Some(now);
        true
    }

    pub(crate) fn warn(&self, reason: &'static str) {
        if self.admit(Instant::now()) {
            tracing::warn!(reason = reason, "public web read alert");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_conditions_have_independent_cooldowns() {
        let first = Alert::new();
        let second = Alert::new();
        let now = Instant::now();
        assert!(first.admit(now));
        assert!(second.admit(now));
        assert!(!first.admit(now + Duration::from_secs(59)));
        assert!(first.admit(now + Duration::from_secs(60)));
    }
}
