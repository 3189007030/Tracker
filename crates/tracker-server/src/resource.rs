//! Host safety is independent of registry admission. Never do procfs I/O on a request.
use super::App;
use std::{
    collections::VecDeque,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Default)]
pub(super) struct Signals {
    flags: AtomicU64,
    available: AtomicU64,
    current: AtomicU64,
    rejection_ppm: AtomicU64,
}
const WARNING: u64 = 1;
const CRITICAL: u64 = 2;
const UNKNOWN: u64 = 4;
const STALLED: u64 = 8;

impl Signals {
    pub(super) fn pressure(&self, reason: &str, http: bool) -> serde_json::Value {
        let flags = self.flags.load(Ordering::Acquire);
        let actual = if flags & UNKNOWN != 0 {
            "telemetry_unknown"
        } else if flags & CRITICAL != 0 {
            "host_critical"
        } else if flags & STALLED != 0 {
            "resource_stall"
        } else if flags & WARNING != 0 {
            "host_warning"
        } else {
            reason
        };
        serde_json::json!({"active":actual!="none", "reason":actual,
            "host_warning":flags&WARNING!=0, "critical":flags&(CRITICAL|UNKNOWN)!=0,
            "http_congested":http||flags&STALLED!=0, "memory_admission":reason=="memory_admission"})
    }
    pub(super) fn diagnostics(&self) -> serde_json::Value {
        serde_json::json!({"mem_available_kib":self.available.load(Ordering::Relaxed),
          "service_memory_bytes":self.current.load(Ordering::Relaxed),
          "capacity_rejections_ppm_5m":self.rejection_ppm.load(Ordering::Relaxed)})
    }
    pub(super) fn ppm(&self) -> u64 {
        self.rejection_ppm.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
struct Hysteresis {
    flags: u64,
    recovery: Option<u64>,
}
impl Hysteresis {
    fn update(&mut self, now: u64, available: Option<u64>, high: bool, stalled: bool) -> u64 {
        let next = match available {
            None => UNKNOWN,
            Some(kib) if high || kib < 640 * 1024 => CRITICAL | WARNING,
            Some(kib) if kib < 768 * 1024 => WARNING,
            Some(_) => 0,
        } | if stalled { STALLED } else { 0 };
        // A stalled CPU must neither clear the memory latch nor hold it forever.
        let memory = next & !STALLED;
        let mut held = self.flags & !STALLED;
        if memory != 0 {
            self.recovery = None;
            held = memory | (held & CRITICAL);
        } else if available.is_some_and(|k| k >= 832 * 1024) {
            if now.saturating_sub(*self.recovery.get_or_insert(now)) >= 60 {
                held = 0;
            }
        } else {
            self.recovery = None;
        }
        self.flags = held | (next & STALLED);
        self.flags
    }
}
fn cgroup_file(name: &str) -> Option<PathBuf> {
    let text = fs::read_to_string("/proc/self/cgroup").ok()?;
    let relative = text.lines().find_map(|s| s.strip_prefix("0::/"))?;
    Some(PathBuf::from("/sys/fs/cgroup").join(relative).join(name))
}
fn group_value(name: &str) -> Option<u64> {
    fs::read_to_string(cgroup_file(name)?)
        .ok()?
        .trim()
        .parse()
        .ok()
}
fn some_pressure(kind: &str) -> f32 {
    fs::read_to_string(format!("/proc/pressure/{kind}"))
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|l| l.starts_with("some "))?
                .split_whitespace()
                .find_map(|s| s.strip_prefix("avg60=")?.parse().ok())
        })
        .unwrap_or_default()
}
#[derive(Default)]
pub(super) struct Watch {
    state: Hysteresis,
    counters: VecDeque<(u64, u64, u64)>,
    recent_alarm: u64,
}
impl Watch {
    pub(super) fn sample(&mut self, app: &App) {
        let now = app.tick();
        let available = fs::read_to_string("/proc/meminfo").ok().and_then(|text| {
            text.lines().find_map(|s| {
                s.strip_prefix("MemAvailable:")?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
        });
        let current = group_value("memory.current");
        let high = current
            .zip(group_value("memory.high"))
            .is_some_and(|(used, cap)| used >= cap);
        let stalled = some_pressure("cpu") >= 70.0 || some_pressure("io") >= 20.0;
        let flags = self.state.update(now, available, high, stalled);
        app.engine
            .set_allocations_paused(flags & (CRITICAL | UNKNOWN) != 0);
        app.engine.set_growth_allowance(if flags & WARNING != 0 {
            Some(2048)
        } else {
            None
        });
        let signal = &app.signals;
        signal
            .current
            .store(current.unwrap_or(0), Ordering::Relaxed);
        signal
            .available
            .store(available.unwrap_or(0), Ordering::Relaxed);
        let prev = signal.flags.swap(flags, Ordering::AcqRel);
        if prev != flags {
            tracing::info!(flags, available, "resource level changed");
        }
        let stats = app.engine.stats();
        let rejected = stats.rejected_memory
            + stats.rejected_peers
            + stats.rejected_swarms
            + stats.rejected_swarm_peers;
        self.counters.push_back((now, stats.announces, rejected));
        while self.counters.len() > 1 && now.saturating_sub(self.counters[1].0) >= 300 {
            self.counters.pop_front();
        }
        let (start, first, total) = self.counters[0];
        let ppm = rejected.saturating_sub(total).saturating_mul(1_000_000)
            / stats.announces.saturating_sub(first).max(1);
        signal.rejection_ppm.store(ppm, Ordering::Relaxed);
        if ppm > 1000
            && now.saturating_sub(start) >= 300
            && now.saturating_sub(self.recent_alarm) >= 300
        {
            self.recent_alarm = now;
            tracing::warn!(
                ppm,
                critical = ppm > 10_000,
                "capacity rejections in the last five minutes"
            );
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn admission_does_not_starve_measurements() {
        let value = Signals::default().pressure("memory_admission", false);
        assert_eq!(value["critical"], false);
        assert_eq!(value["active"], true);
        assert_eq!(
            Signals::default().pressure("memory_admission", true)["http_congested"],
            true
        );
    }
    #[test]
    fn critical_requires_sustained_recovery() {
        let mut h = Hysteresis::default();
        assert_eq!(h.update(1, Some(768 * 1024), false, false), 0);
        assert_ne!(h.update(2, Some(600 * 1024), false, false) & CRITICAL, 0);
        for t in [3, 62] {
            assert_ne!(h.update(t, Some(900 * 1024), false, false) & CRITICAL, 0);
        }
        assert_eq!(h.update(63, Some(900 * 1024), false, false), 0);
        assert_ne!(h.update(70, Some(1000 * 1024), true, false) & CRITICAL, 0);
        assert_ne!(h.update(75, None, false, false) & UNKNOWN, 0);
        assert_ne!(h.update(80, Some(700 * 1024), false, true) & CRITICAL, 0);
        assert_ne!(h.update(85, Some(850 * 1024), false, true) & CRITICAL, 0);
        assert_eq!(h.update(145, Some(850 * 1024), false, true), STALLED);
        assert_eq!(h.update(150, Some(850 * 1024), false, false), 0);
    }
}
