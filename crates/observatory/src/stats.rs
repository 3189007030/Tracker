//! Bounded loopback-only native metrics. Missing data stays missing.
use crate::scheduler::{Pressure, PressureGate};
use std::time::Duration;
use tracker_model::StatsPoint;

fn parse(body: &[u8], now: i64) -> Option<StatsPoint> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let instance = value.get("instance_id")?.as_str()?;
    if instance.is_empty()
        || instance.len() > 128
        || !instance
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let mut point = StatsPoint {
        at: now,
        instance: instance.to_owned(),
        ..Default::default()
    };
    if let Some(engine) = value.get("engine") {
        for name in ["peers", "swarms"] {
            if let Some(v) = engine.get(name).and_then(|x| x.as_u64()) {
                point.gauges.insert(name.into(), v as f64);
            }
        }
    }
    if let Some(v) = value.get("rss_bytes").and_then(|x| x.as_u64()) {
        point.gauges.insert("rss_bytes".into(), v as f64);
    }
    if let Some(requests) = value.get("requests") {
        for name in [
            "accepted_announces",
            "business_failures",
            "http_announces",
            "udp_announces",
            "accepted_ipv4",
            "accepted_ipv6",
        ] {
            if let Some(v) = requests.get(name).and_then(|x| x.as_u64()) {
                point.counters.insert(name.into(), v);
            }
        }
    }
    Some(point)
}

pub(crate) fn pressure_from_json(body: &[u8]) -> Pressure {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Pressure::Unknown;
    };
    let state = &value["pressure"];
    let active = state["active"].as_bool();
    let reason = state["reason"].as_str();
    if state["critical"] == true {
        return Pressure::Critical;
    }
    let required = ["host_warning", "critical", "http_congested"];
    let legacy = required.iter().all(|key| state.get(*key).is_none());
    if !legacy {
        if !required.iter().all(|key| state[*key].is_boolean()) {
            return Pressure::Unknown;
        }
        if state["http_congested"] == true {
            return Pressure::Congested;
        }
        if state["host_warning"] == true {
            return Pressure::Warning;
        }
    }
    match (active, reason) {
        (Some(false), Some("none")) => Pressure::Clear,
        (Some(true), Some("memory_admission")) if !legacy => Pressure::Logical,
        (Some(true), Some("http_concurrency")) => Pressure::Congested,
        _ => Pressure::Unknown,
    }
}

pub(crate) fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(200))
        .build()
}

async fn fetch(client: &reqwest::Client) -> anyhow::Result<Vec<u8>> {
    let mut response = client
        .get("http://127.0.0.1:8081/stats.json")
        .send()
        .await?;
    anyhow::ensure!(response.status().is_success(), "native metrics unavailable");
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            data.len().saturating_add(chunk.len()) <= 16384,
            "native metrics too large"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

pub(crate) async fn refresh_pressure(client: &reqwest::Client, gate: &PressureGate) {
    let state = match tokio::time::timeout(Duration::from_millis(200), fetch(client)).await {
        Ok(Ok(body)) => pressure_from_json(&body),
        _ => Pressure::Unknown,
    };
    *gate.write().await = state;
}

pub async fn collect(store: &crate::store::Store) -> anyhow::Result<()> {
    let now = tracker_model::unix_now();
    if store
        .value("native_stats_last")?
        .is_some_and(|last| now.saturating_sub(last) < 60)
    {
        return Ok(());
    }
    let data = fetch(&client()?).await?;
    let point = parse(&data, tracker_model::unix_now())
        .ok_or_else(|| anyhow::anyhow!("invalid native metrics"))?;
    store.record_stats(&point)?;
    store.set_value("native_stats_last", point.at)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pressure_prioritizes_host_and_http_flags_over_memory_admission() {
        let parse = |flags: serde_json::Value| {
            pressure_from_json(&serde_json::to_vec(&serde_json::json!({"pressure":flags})).unwrap())
        };
        let base = serde_json::json!({"active":true,"reason":"memory_admission","memory_admission":true,"host_warning":false,"critical":false,"http_congested":false});
        assert_eq!(parse(base.clone()), Pressure::Logical);
        let mut flags = base.clone();
        flags.as_object_mut().unwrap().remove("memory_admission");
        assert_eq!(parse(flags), Pressure::Logical);
        let mut flags = base.clone();
        flags["host_warning"] = true.into();
        assert_eq!(parse(flags), Pressure::Warning);
        let mut flags = base.clone();
        flags["http_congested"] = true.into();
        assert_eq!(parse(flags), Pressure::Congested);
        let mut flags = base.clone();
        flags["critical"] = true.into();
        assert_eq!(parse(flags), Pressure::Critical);
        let mut flags = base.clone();
        flags["critical"] = "false".into();
        assert_eq!(parse(flags), Pressure::Unknown);
        assert_eq!(
            parse(
                serde_json::json!({"active":false,"reason":"none","host_warning":false,"critical":false,"http_congested":false})
            ),
            Pressure::Clear
        );
    }

    #[test]
    fn allowlist_rejects_unknown_and_preserves_instance() {
        let point=parse(br#"{"instance_id":"abc123","engine":{"peers":3,"swarms":2,"secret":"x"},"requests":{"accepted_ipv4":9,"raw":"x"},"rss_bytes":100}"#,100).unwrap();
        assert_eq!(point.instance, "abc123");
        assert_eq!(point.gauges.get("peers"), Some(&3.0));
        assert_eq!(point.counters.get("accepted_ipv4"), Some(&9));
        assert!(!point.counters.contains_key("raw"));
        assert!(parse(br#"{"instance_id":"bad/key"}"#, 100).is_none());
    }
}
