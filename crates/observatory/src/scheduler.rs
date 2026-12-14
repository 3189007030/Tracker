//! Admission is evaluated at dispatch. Running requests finish within their
//! original deadlines so a pressure transition cannot erase a Retry-After.
use crate::store::Store;
use anyhow::Result;
use std::sync::Arc;
use tokio::sync::RwLock;

pub(crate) const EXTERNAL_LIMIT: usize = 4;
pub(crate) const MAX_WAVES: usize = 64;
pub(crate) const MONITOR_SECS: u64 = 5;
const GHOST_PERIOD: i64 = 15 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pressure {
    Clear,
    Logical,
    Warning,
    Congested,
    Critical,
    Unknown,
}

pub(crate) type PressureGate = Arc<RwLock<Pressure>>;

impl Pressure {
    pub(crate) fn background(self) -> usize {
        match self {
            Self::Clear => EXTERNAL_LIMIT,
            Self::Logical | Self::Warning => 1,
            _ => 0,
        }
    }

    pub(crate) fn sources(self) -> bool {
        matches!(self, Self::Clear | Self::Logical)
    }

    pub(crate) fn health(self) -> usize {
        match self {
            Self::Clear => EXTERNAL_LIMIT,
            _ => 1,
        }
    }
}

pub(crate) async fn pressure_allows(gate: &PressureGate) -> bool {
    gate.read().await.background() > 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lane {
    Real,
    Ghost,
}

impl Lane {
    pub(crate) fn pool(self) -> &'static str {
        match self {
            Self::Real => "software",
            Self::Ghost => "forum",
        }
    }
}

// One collector can remain in flight across turns. Reserve its global slot
// even when pressure changes after dispatch. Real and ghost waves never overlap.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Plan {
    pub(crate) real: usize,
    pub(crate) ghost: bool,
    pub(crate) health: usize,
    pub(crate) sources: bool,
}

pub(crate) fn available(collecting: bool) -> usize {
    EXTERNAL_LIMIT - usize::from(collecting)
}

pub(crate) fn plan(
    pressure: Pressure,
    full: bool,
    collecting: bool,
    now: i64,
    last_ghost: Option<i64>,
) -> Plan {
    let available = available(collecting);
    let ghost_due = last_ghost.is_none_or(|at| now.saturating_sub(at) >= GHOST_PERIOD);
    Plan {
        real: if full {
            pressure.background().min(available)
        } else {
            0
        },
        ghost: full
            && (pressure == Pressure::Clear || (pressure == Pressure::Logical && ghost_due)),
        health: pressure.health().min(available),
        sources: full && pressure.sources() && !collecting,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alert {
    SampleLate,
    SampleStalled,
    NoHandshake,
}

impl Alert {
    fn key(self) -> &'static str {
        match self {
            Self::SampleLate => "scheduler_warn_30m",
            Self::SampleStalled => "scheduler_warn_2h",
            Self::NoHandshake => "scheduler_warn_handshake_24h",
        }
    }

    fn period(self) -> i64 {
        match self {
            Self::SampleLate => 1800,
            Self::SampleStalled => 7200,
            Self::NoHandshake => 86400,
        }
    }
}

// Persist the first observation and the per-level cooldowns across restarts.
// A ghost, tracker-list refresh or health result cannot reset a real-sample alarm.
pub(crate) fn alerts(store: &Store, now: i64) -> Result<Vec<Alert>> {
    let start = match store.value("scheduler_started_at")? {
        Some(start) => start,
        None => {
            store.set_value("scheduler_started_at", now)?;
            now
        }
    };
    let real = store.value("scheduler_real_at")?.unwrap_or(start);
    let handshake = store.value("scheduler_handshakes_at")?.unwrap_or(start);
    let sample = if now.saturating_sub(real) >= 7200 {
        Alert::SampleStalled
    } else {
        Alert::SampleLate
    };
    let mut due = Vec::new();
    let mut alerts = vec![(sample, real)];
    if now.saturating_sub(handshake) >= Alert::NoHandshake.period() {
        alerts.push((Alert::NoHandshake, handshake));
    }
    for (alert, last) in alerts {
        let age = now.saturating_sub(last);
        if age >= alert.period()
            && store
                .value(alert.key())?
                .is_none_or(|at| now.saturating_sub(at) >= alert.period())
        {
            store.set_value(alert.key(), now)?;
            tracing::warn!(?alert, age_seconds = age, "observatory progress delayed");
            due.push(alert);
        }
    }
    Ok(due)
}

/// Only aggregates go into diagnostics. A committed attempt and a successful
/// peer handshake are different measures of forward progress.
#[derive(Default, Debug)]
pub(crate) struct Progress {
    pub(crate) health: usize,
    pub(crate) real: usize,
    pub(crate) ghost: usize,
    pub(crate) handshakes: usize,
    pub(crate) real_replies: usize,
    pub(crate) lists: usize,
    pub(crate) sources: usize,
    pub(crate) deferred: usize,
}

impl Progress {
    pub(crate) fn report(&self, store: &Store, pressure: Pressure, now: i64) -> Result<()> {
        for (key, count) in [
            ("scheduler_health", self.health),
            ("scheduler_real", self.real),
            ("scheduler_ghost", self.ghost),
            ("scheduler_handshakes", self.handshakes),
            ("scheduler_real_replies", self.real_replies),
            ("scheduler_lists", self.lists),
            ("scheduler_sources", self.sources),
            ("scheduler_deferred", self.deferred),
        ] {
            if count != 0 {
                let total = store.value(key)?.unwrap_or(0).saturating_add(count as i64);
                store.set_value(key, total)?;
                store.set_value(&format!("{key}_at"), now)?;
            }
        }
        tracing::info!(?pressure, progress = ?self, "observatory scheduler");
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Work {
    Sources,
    Real(usize),
    Health(usize),
    Ghost,
    Publish,
}

impl Plan {
    /// The collector runs independently and retains one external permit until
    /// its result is consumed. Sample work gets first choice of a shared host.
    pub(crate) fn work(self) -> impl Iterator<Item = Work> {
        [
            self.sources.then_some(Work::Sources),
            (self.real > 0).then_some(Work::Real(self.real)),
            Some(Work::Health(self.health)),
            self.ghost.then_some(Work::Ghost),
            Some(Work::Publish),
        ]
        .into_iter()
        .flatten()
    }
}

#[derive(Default)]
pub(crate) struct Clock {
    full_at: u64,
}

impl Clock {
    pub(crate) fn full_due(&mut self, seconds: u64) -> bool {
        if seconds < self.full_at {
            return false;
        }
        self.full_at = seconds.saturating_add(60);
        true
    }

    pub(crate) fn wait(&self, seconds: u64, health: u64, collecting: bool) -> u64 {
        let max_wait = if collecting { MONITOR_SECS } else { 15 };
        health
            .min(self.full_at.saturating_sub(seconds))
            .clamp(1, max_wait)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_and_critical_keep_bounded_sample_or_health_lanes() {
        let warning = plan(Pressure::Warning, true, false, 0, None);
        assert_eq!(warning.real, 1);
        assert_eq!(warning.health, 1);
        assert!(!warning.sources);
        let critical = plan(Pressure::Critical, true, false, 0, None);
        assert_eq!(critical.real, 0);
        assert_eq!(critical.health, 1);
        assert!(!critical.sources);
        let logical = plan(Pressure::Logical, true, false, 900, Some(0));
        assert_eq!(logical.real, 1);
        assert!(logical.ghost);
        assert!(!plan(Pressure::Logical, true, false, 899, Some(0)).ghost);
        assert!(!plan(Pressure::Congested, true, false, 900, None).ghost);
    }

    #[test]
    fn production_clock_and_dispatch_cover_72_mock_hours() {
        let mut clock = Clock::default();
        let mut now = 0;
        let mut last_ghost = None;
        let mut busy_until = 0;
        let mut next_source = 0;
        let mut published_during_collection = 0;
        let mut progress = Progress::default();
        // 32 mock endpoints with independent 30-minute announce deadlines.
        let mut deadlines = [0; 32];
        while now < 72 * 3600 {
            let pressure = match now / 3600 {
                24 => Pressure::Warning,
                48 => Pressure::Critical,
                _ => Pressure::Logical,
            };
            let full = clock.full_due(now);
            let turn = plan(pressure, full, now < busy_until, now as i64, last_ghost);
            for work in turn.work() {
                match work {
                    Work::Sources => {
                        assert!(now >= busy_until);
                        if now >= next_source {
                            busy_until = now + 90;
                            next_source = now + 6 * 3600;
                            progress.sources += 1;
                        }
                    }
                    Work::Real(width) => {
                        assert_eq!(width, 1);
                        assert_ne!(pressure, Pressure::Critical);
                        let due = deadlines.iter_mut().find(|at| **at <= now).unwrap();
                        *due = now + 1800;
                        progress.real += 1;
                    }
                    Work::Health(width) => {
                        assert_eq!(width, 1);
                        assert!(width <= available(now < busy_until));
                        progress.health += width;
                    }
                    Work::Ghost => {
                        assert_eq!(pressure, Pressure::Logical);
                        last_ghost = Some(now as i64);
                        progress.ghost += 1;
                    }
                    Work::Publish => published_during_collection += usize::from(now < busy_until),
                }
            }
            let wait = clock.wait(now, 60, now < busy_until);
            if now < busy_until {
                assert!(wait <= MONITOR_SECS);
            }
            now += wait;
        }
        assert_eq!(progress.real, 71 * 60);
        assert_eq!(progress.ghost, 70 * 4);
        assert_eq!(progress.sources, 12);
        assert!(progress.health >= 72 * 3600 / 15);
        assert!(published_during_collection >= 12 * 18);
        // At the exact boundary the full turn is already due. The monitor
        // interval caps sleep only after the new turn has been scheduled.
        assert_eq!(now, 72 * 3600);
        assert_eq!(clock.wait(now, 60, true), 1);
        assert!(clock.full_due(now));
        assert_eq!(clock.wait(now, 60, true), MONITOR_SECS);
        assert_eq!(clock.wait(now, 2, true), 2);
    }

    #[test]
    fn alerts_use_independent_persistent_cooldowns() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("tracker-alerts-{}", rand::random::<u64>()));
        let store = Store::open(&dir)?;
        assert!(alerts(&store, 0)?.is_empty());
        Progress {
            ghost: 1,
            ..Default::default()
        }
        .report(&store, Pressure::Logical, 1799)?;
        assert!(alerts(&store, 1799)?.is_empty());
        assert_eq!(alerts(&store, 1800)?, [Alert::SampleLate]);
        drop(store);
        let store = Store::open(&dir)?;
        assert!(alerts(&store, 1801)?.is_empty());
        assert_eq!(alerts(&store, 7200)?, [Alert::SampleStalled]);
        assert!(alerts(&store, 7201)?.is_empty());
        let real = Progress {
            real: 1,
            ..Default::default()
        };
        real.report(&store, Pressure::Warning, 86399)?;
        assert!(alerts(&store, 86399)?.is_empty());
        assert_eq!(alerts(&store, 86400)?, [Alert::NoHandshake]);
        assert!(alerts(&store, 86401)?.is_empty());
        real.report(&store, Pressure::Logical, 172800)?;
        assert_eq!(alerts(&store, 172800)?, [Alert::NoHandshake]);
        Progress {
            real: 1,
            handshakes: 1,
            ..Default::default()
        }
        .report(&store, Pressure::Clear, 259199)?;
        assert!(alerts(&store, 259200)?.is_empty());
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
