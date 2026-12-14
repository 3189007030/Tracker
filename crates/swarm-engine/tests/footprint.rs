//! Linux-only, single-test process. This file also builds against 1.3.13.
//! For that build set SWARM_MEASURE_BASELINE=1 to lift its admission budget.
//! Pass the reported VmHWM as SWARM_BASELINE_KIB on the redesigned build.
#![cfg(target_os = "linux")]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use bt_protocol::{AnnounceEvent, AnnounceRequest};
use swarm_engine::{EngineConfig, SwarmEngine};

fn peak_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .expect("Linux process high-water mark")
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
#[ignore = "requires a dedicated Linux process with room for two million peers"]
fn mixed_two_million() {
    let baseline = std::env::var("SWARM_MEASURE_BASELINE").as_deref() == Ok("1");
    let engine = SwarmEngine::new(EngineConfig {
        allow_private_ips: true,
        max_peers: 2_000_000,
        max_swarms: 1_050_000,
        memory_budget_bytes: if baseline { usize::MAX } else { 1 << 30 },
        ..EngineConfig::default()
    });
    let mut group = 0u32;
    let mut peer = 0u32;
    for (groups, size) in [(800_000, 1), (200_000, 2), (40_000, 5), (10_000, 60)] {
        for _ in 0..groups {
            let mut hash = [0; 20];
            hash[..4].copy_from_slice(&group.to_be_bytes());
            group += 1;
            for n in 0..size {
                peer += 1;
                let mut peer_id = [0; 20];
                peer_id[..4].copy_from_slice(&peer.to_be_bytes());
                let ip = if peer.is_multiple_of(2) {
                    IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + peer))
                } else {
                    IpAddr::V6(Ipv6Addr::from((0xfd00_u128 << 112) + u128::from(peer)))
                };
                let req = AnnounceRequest {
                    info_hash: hash,
                    peer_id,
                    ip,
                    port: 6881,
                    uploaded: 0,
                    downloaded: 0,
                    left: u64::from((peer / 2) % 2),
                    event: AnnounceEvent::Started,
                    numwant: if n + 1 == size { 50 } else { 0 },
                };
                engine
                    .announce(&req, u64::from(peer) * 1799 / 2_000_000)
                    .unwrap();
            }
        }
    }
    let full = engine.stats();
    assert_eq!((full.peers, full.swarms), (2_000_000, 1_050_000));
    eprintln!("full={full:?}, VmHWM_KiB={}", peak_kib());
    engine.maintenance(8_000, 2_000_000);
    let empty = engine.stats();
    assert_eq!(
        (empty.peers, empty.swarms, empty.estimated_bytes),
        (0, 0, 0)
    );
    let peak = peak_kib();
    eprintln!("empty={empty:?}, VmHWM_KiB={peak}");
    if baseline {
        return;
    }
    assert!(full.estimated_bytes < 1 << 30);
    assert!(peak < 650 * 1024, "VmHWM was {peak} KiB");
    if let Ok(value) = std::env::var("SWARM_BASELINE_KIB") {
        let old = value.parse::<u64>().expect("baseline VmHWM in KiB");
        assert!(
            peak * 10 <= old * 7,
            "VmHWM {peak} KiB vs baseline {old} KiB"
        );
    } else {
        eprintln!("SWARM_BASELINE_KIB unset, relative RSS target remains unverified");
    }
}
