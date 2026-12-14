use super::*;
use std::net::Ipv4Addr;
use std::sync::{Arc, Barrier};
use std::thread;

fn request_for(hash: InfoHash, port: u16, seed: bool) -> AnnounceRequest {
    AnnounceRequest {
        info_hash: hash,
        peer_id: [port as u8; 20],
        ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        port,
        uploaded: 0,
        downloaded: 0,
        left: if seed { 0 } else { 1 },
        event: AnnounceEvent::None,
        numwant: 0,
    }
}

#[test]
fn same_deadline_many_swarms_demote_without_losing_timers() {
    const SWARMS: usize = 8;
    const PER_SWARM: usize = 128;
    let engine = SwarmEngine::new(EngineConfig {
        allow_private_ips: true,
        ..EngineConfig::default()
    });
    let target = engine.shard(&[0; 20]);
    let hashes: Vec<InfoHash> = (0..100_000_u32)
        .filter_map(|n| {
            let mut hash = [0; 20];
            hash[..4].copy_from_slice(&n.to_be_bytes());
            (engine.shard(&hash) == target).then_some(hash)
        })
        .take(SWARMS)
        .collect();
    assert_eq!(hashes.len(), SWARMS);
    for hash in &hashes {
        for n in 0..PER_SWARM {
            engine
                .announce(&request_for(*hash, 10_000 + n as u16, false), 0)
                .unwrap();
        }
    }
    check(&engine);
    for hash in &hashes {
        for n in 1..PER_SWARM {
            let mut request = request_for(*hash, 10_000 + n as u16, false);
            request.event = AnnounceEvent::Stopped;
            engine.announce(&request, 1).unwrap();
        }
    }
    check(&engine);
    assert_eq!(engine.stats().peers, SWARMS);
    for hash in &hashes {
        let mut probe = request_for(*hash, 50_000, false);
        probe.numwant = 1;
        let response = engine.announce(&probe, 2).unwrap();
        assert_eq!(response.peers, vec![SocketAddr::new(probe.ip, 10_000)]);
        probe.event = AnnounceEvent::Stopped;
        engine.announce(&probe, 2).unwrap();
    }
    engine.maintenance(3600, 256);
    assert_eq!(engine.stats().peers, 0);
}

#[test]
fn dispersed_deadlines_survive_shrink() {
    const DEADLINES: usize = 8;
    const PER_DEADLINE: usize = 128;
    let engine = SwarmEngine::new(EngineConfig {
        allow_private_ips: true,
        ..EngineConfig::default()
    });
    let hash = [99; 20];
    for group in 0..DEADLINES {
        for n in 0..PER_DEADLINE {
            let port = 10_000 + (group * PER_DEADLINE + n) as u16;
            engine
                .announce(&request_for(hash, port, false), group as u64)
                .unwrap();
        }
    }
    for group in 0..DEADLINES {
        for n in 1..PER_DEADLINE {
            let port = 10_000 + (group * PER_DEADLINE + n) as u16;
            let mut request = request_for(hash, port, false);
            request.event = AnnounceEvent::Stopped;
            engine.announce(&request, 100).unwrap();
        }
    }
    check(&engine);
    let entry = &engine.scrape(&[hash], 100).unwrap()[0];
    assert_eq!((entry.complete, entry.incomplete), (0, DEADLINES as u32));
    engine.maintenance(3600, 256);
    assert_eq!(engine.stats().peers, DEADLINES - 1);
    engine.maintenance(3600 + DEADLINES as u64 - 1, 256);
    assert_eq!(engine.stats().peers, 0);
}

#[test]
fn sequential_swarm_churn_releases_per_swarm_high_water() {
    const SWARMS: usize = 8;
    const PEERS_PER_SWARM: usize = 256;
    let engine = SwarmEngine::new(EngineConfig {
        allow_private_ips: true,
        max_peers: PEERS_PER_SWARM + SWARMS - 1,
        ..EngineConfig::default()
    });
    let target = engine.shard(&[0; 20]);
    let hashes: Vec<InfoHash> = (0..100_000_u32)
        .filter_map(|n| {
            let mut hash = [0; 20];
            hash[..4].copy_from_slice(&n.to_be_bytes());
            (engine.shard(&hash) == target).then_some(hash)
        })
        .take(SWARMS)
        .collect();
    assert_eq!(hashes.len(), SWARMS);

    for hash in &hashes {
        for n in 0..PEERS_PER_SWARM {
            let request = request_for(*hash, 10_000 + n as u16, n == 0);
            engine.announce(&request, n as u64).unwrap();
        }
        for n in 1..PEERS_PER_SWARM {
            let mut request = request_for(*hash, 10_000 + n as u16, false);
            request.event = AnnounceEvent::Stopped;
            engine.announce(&request, 300).unwrap();
        }
        check(&engine);
    }

    let stats = engine.stats();
    assert_eq!(stats.peers, SWARMS);
    assert_eq!(stats.swarms, SWARMS);
    assert_eq!(stats.indexed_swarms, 0);
    for hash in &hashes {
        let mut probe = request_for(*hash, 50_000, false);
        probe.numwant = 1;
        let result = engine.announce(&probe, 301).unwrap();
        assert_eq!(result.peers, vec![SocketAddr::new(probe.ip, 10_000)]);
        probe.event = AnnounceEvent::Stopped;
        engine.announce(&probe, 301).unwrap();
    }

    // Filling the released slab to the configured peer limit must reject
    // the next client rather than evicting any retained anchor.
    for n in 1..PEERS_PER_SWARM {
        engine
            .announce(&request_for(hashes[0], 20_000 + n as u16, false), 302)
            .unwrap();
    }
    assert_eq!(
        engine.announce(&request_for(hashes[0], 30_000, false), 302),
        Err(EngineError::PeerCapacity)
    );
    assert_eq!(engine.stats().peers, PEERS_PER_SWARM + SWARMS - 1);
    for hash in &hashes {
        let shard = lock(&engine.shards[target]);
        let endpoint = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 10_000);
        assert!(
            shard
                .lookup(hash, engine.key(hash))
                .and_then(|sid| shard.groups[sid].find(
                    &shard.peers,
                    endpoint,
                    engine.key(&endpoint)
                ))
                .is_some()
        );
    }
}

#[test]
fn concurrent_churn_preserves_dispersed_deadlines_and_discovery() {
    const WORKERS: usize = 6;
    const PER_WORKER: usize = 96;
    let engine = Arc::new(SwarmEngine::new(EngineConfig {
        allow_private_ips: true,
        ..EngineConfig::default()
    }));
    let barrier = Arc::new(Barrier::new(WORKERS));
    let hash = [42; 20];
    let handles: Vec<_> = (0..WORKERS)
        .map(|worker| {
            let engine = Arc::clone(&engine);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let base = 10_000 + (worker * PER_WORKER) as u16;
                for n in 0..PER_WORKER {
                    let request = request_for(hash, base + n as u16, false);
                    engine.announce(&request, n as u64).unwrap();
                }
                barrier.wait();
                for n in 1..PER_WORKER {
                    let mut request = request_for(hash, base + n as u16, false);
                    request.event = AnnounceEvent::Stopped;
                    engine.announce(&request, 500 + worker as u64).unwrap();
                    if n % 16 == 0 {
                        engine
                            .announce(&request_for(hash, base, false), 1000 + worker as u64)
                            .unwrap();
                    }
                }
                engine
                    .announce(&request_for(hash, base, false), 1000 + worker as u64)
                    .unwrap();
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(engine.stats().peers, WORKERS);
    check(&engine);
    for worker in 0..WORKERS {
        let base = 10_000 + (worker * PER_WORKER) as u16;
        let mut request = request_for(hash, base, false);
        request.numwant = 50;
        let result = engine.announce(&request, 2000).unwrap();
        assert_eq!(result.peers.len(), WORKERS - 1);
        for other in 0..WORKERS {
            if other != worker {
                let port = 10_000 + (other * PER_WORKER) as u16;
                assert!(result.peers.contains(&SocketAddr::new(request.ip, port)));
            }
        }
    }
    engine.maintenance(5599, 256);
    assert_eq!(engine.stats().peers, WORKERS);
    engine.maintenance(5600, 256);
    assert_eq!(engine.stats().peers, 0);
}

#[test]
fn shared_deadline_bucket_removal_preserves_other_swarm_index() {
    let engine = SwarmEngine::new(EngineConfig {
        allow_private_ips: true,
        ..EngineConfig::default()
    });
    let mut first = [None; SHARDS];
    let mut pair = None;
    for n in 0..=255u8 {
        let hash = [n; 20];
        let shard = engine.shard(&hash);
        if let Some(old) = first[shard] {
            pair = Some((old, hash));
            break;
        }
        first[shard] = Some(hash);
    }
    let (a, b) = pair.expect("pigeonhole collision");
    let req = |hash, port| AnnounceRequest {
        info_hash: hash,
        peer_id: [port as u8; 20],
        ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        port,
        uploaded: 0,
        downloaded: 0,
        left: 1,
        event: AnnounceEvent::None,
        numwant: 0,
    };
    let mut one = req(a, 1001);
    let two = req(b, 1002);
    engine.announce(&one, 0).unwrap();
    engine.announce(&two, 0).unwrap();
    one.event = AnnounceEvent::Stopped;
    engine.announce(&one, 1).unwrap();
    engine.announce(&two, 2).unwrap();
    engine.maintenance(3600, 512);
    assert_eq!(engine.stats().peers, 1);
    engine.maintenance(3602, 512);
    assert_eq!(engine.stats().peers, 0);
    assert_eq!(engine.stats().estimated_bytes, 0);
}

// Reconcile independent views after promotions, churn, expiry and slot reuse.
fn check(engine: &SwarmEngine) {
    let mut total = 0;
    let mut groups = 0;
    for mutex in &engine.shards {
        let shard = lock(mutex);
        let mut seen = std::collections::HashSet::new();
        let mut first = None;
        for &sid in shard.table.iter().filter(|&&id| id != NONE) {
            let group = &shard.groups[sid];
            assert_eq!(
                shard.lookup(&group.hash, engine.key(&group.hash)),
                Some(sid)
            );
            let ids = group.members.all(group.len());
            let mut counts = [0; 4];
            let mut deadline = u64::MAX;
            for (pos, &id) in ids.iter().enumerate() {
                let peer = &shard.peers[id];
                assert!(seen.insert(id));
                assert_eq!(group.find(&shard.peers, peer.endpoint, peer.key), Some(id));
                counts[peer.pool()] += 1;
                deadline = deadline.min(peer.deadline);
                if let Members::Large(data) = &group.members {
                    assert_eq!(peer.heap as usize, pos);
                    let pool = peer.pool();
                    assert!(peer.pos < group.counts[pool]);
                    assert_eq!(data[pool * (data.len() / 7) + peer.pos as usize], id);
                    if pos > 0 {
                        assert!(shard.peers[ids[(pos - 1) / 2]].deadline <= peer.deadline);
                    }
                }
            }
            assert_eq!(counts, group.counts);
            assert_eq!(deadline, group.timer.deadline);
            first = Some(first.map_or(deadline, |d: u64| d.min(deadline)));
            groups += 1;
        }
        let next = shard.wheel.due(&shard.groups, u64::MAX);
        assert_eq!(next.map(|id| shard.groups[id].timer.deadline), first);
        assert_eq!(seen.len(), shard.peers.len);
        total += seen.len();
    }
    assert_eq!(
        (total, groups),
        (engine.stats().peers, engine.stats().swarms)
    );
}

#[test]
fn released_middle_segments_reuse_ids_and_preserve_other_timers() {
    use storage::SEGMENT;
    let engine = SwarmEngine::new(EngineConfig {
        allow_private_ips: true,
        ..EngineConfig::default()
    });
    let requests: Vec<_> = (0u32..)
        .map(|n| {
            let mut hash = [0; 20];
            hash[..4].copy_from_slice(&n.to_be_bytes());
            request_for(hash, 7777, false)
        })
        .filter(|r| engine.shard(&r.info_hash) == 0)
        .take(3 * SEGMENT)
        .collect();
    for r in &requests {
        engine.announce(r, 0).unwrap();
    }
    let before = engine.stats();
    assert_eq!((before.peer_segments, before.swarm_segments), (3, 3));
    let middle = &requests[SEGMENT..2 * SEGMENT];
    for r in middle {
        let mut stop = r.clone();
        stop.event = AnnounceEvent::Stopped;
        engine.announce(&stop, 1).unwrap();
    }
    check(&engine);
    let shrunk = engine.stats();
    assert_eq!((shrunk.peer_segments, shrunk.swarm_segments), (2, 2));
    assert!(shrunk.estimated_bytes < before.estimated_bytes);
    for r in middle {
        engine.announce(r, 20).unwrap();
    }
    check(&engine);
    assert_eq!(engine.stats().estimated_bytes, before.estimated_bytes);
    engine.maintenance(3600, 3 * SEGMENT);
    assert_eq!(engine.stats().peers, SEGMENT);
    check(&engine);
    engine.maintenance(3620, SEGMENT);
    assert_eq!(engine.stats().estimated_bytes, 0);
}

#[test]
fn staged_table_and_segment_growth_unwind_on_late_failure() {
    let req = request_for([91; 20], 9999, false);
    let make = |memory_budget_bytes| {
        SwarmEngine::new(EngineConfig {
            allow_private_ips: true,
            memory_budget_bytes,
            ..EngineConfig::default()
        })
    };
    let probe = make(usize::MAX);
    probe.announce(&req, 1).unwrap();
    let limited = make(probe.stats().estimated_bytes - 1);
    for _ in 0..3 {
        assert_eq!(limited.announce(&req, 1), Err(EngineError::MemoryBudget));
        let s = limited.stats();
        assert_eq!((s.peers, s.swarms, s.estimated_bytes), (0, 0, 0));
        assert_eq!((s.peer_segments, s.swarm_segments), (0, 0));
    }
    for n in 1u16..=65 {
        let r = request_for([91; 20], 9999 + n, false);
        let before = probe.stats().estimated_bytes;
        probe.announce(&r, 1).unwrap();
        if n == 32 || n == 64 {
            let peak = probe.stats().peak_estimated_bytes;
            assert!(peak > probe.stats().estimated_bytes);
            let constrained = make(peak - 1);
            for i in 0..n {
                constrained
                    .announce(&request_for([91; 20], 9999 + i, false), 1)
                    .unwrap();
            }
            assert_eq!(constrained.announce(&r, 1), Err(EngineError::MemoryBudget));
            assert_eq!(constrained.stats().estimated_bytes, before);
            check(&constrained);
            constrained.announce(&req, 2).unwrap();
            constrained.maintenance(3601, 100);
            assert_eq!(constrained.stats().peers, 1);
        }
    }
}

#[test]
fn wheel_orders_overlapping_revolutions_and_saturated_deadlines() {
    let engine = SwarmEngine::new(EngineConfig {
        allow_private_ips: true,
        normal_ttl_secs: 40_000,
        ..EngineConfig::default()
    });
    let mut entries = (0u32..)
        .map(|n| {
            let mut h = [0; 20];
            h[..4].copy_from_slice(&n.to_be_bytes());
            request_for(h, 5678, false)
        })
        .filter(|r| engine.shard(&r.info_hash) == 0);
    for t in [8192, 24576, 16384, 0, 8192] {
        engine.announce(&entries.next().unwrap(), t).unwrap();
        check(&engine);
    }
    for (time, live) in [(39999, 5), (40000, 4), (48192, 2), (56384, 1), (64576, 0)] {
        engine.maintenance(time, 8);
        check(&engine);
        assert_eq!(engine.stats().peers, live);
    }
    let r = entries.next().unwrap();
    engine.announce(&r, u64::MAX - 1).unwrap();
    assert_eq!(
        engine.scrape(&[r.info_hash], u64::MAX).unwrap()[0].incomplete,
        0
    );
    assert_eq!(engine.stats().estimated_bytes, 0);
}

#[test]
fn concurrent_page_reservations_obey_budget_and_release_after_rejection() {
    let new = |limit| {
        SwarmEngine::new(EngineConfig {
            allow_private_ips: true,
            memory_budget_bytes: limit,
            ..EngineConfig::default()
        })
    };
    let probe = new(usize::MAX);
    probe
        .announce(&request_for([1; 20], 1001, false), 0)
        .unwrap();
    let one = probe.stats().estimated_bytes;
    let limit = one * 3;
    let engine = Arc::new(new(limit));
    let mut hashes = [None; 8];
    for n in 0u32.. {
        let mut hash = [0; 20];
        hash[..4].copy_from_slice(&n.to_be_bytes());
        if let Some(slot) = hashes.get_mut(engine.shard(&hash)) {
            *slot = Some(hash);
        }
        if hashes.iter().all(Option::is_some) {
            break;
        }
    }
    let barrier = Arc::new(Barrier::new(hashes.len()));
    let workers: Vec<_> = hashes
        .into_iter()
        .map(|hash| {
            let engine = Arc::clone(&engine);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                let req = request_for(hash.unwrap(), 1001, false);
                match engine.announce(&req, 0) {
                    Ok(_) => 1usize,
                    Err(EngineError::MemoryBudget) => 0,
                    other => panic!("unexpected admission {other:?}"),
                }
            })
        })
        .collect();
    let admitted: usize = workers.into_iter().map(|w| w.join().unwrap()).sum();
    let stats = engine.stats();
    assert!(admitted <= 3);
    assert_eq!((stats.peers, stats.swarms), (admitted, admitted));
    assert_eq!(stats.estimated_bytes, admitted * one);
    assert!(stats.peak_estimated_bytes <= limit);
    assert_eq!(stats.rejected_memory as usize, 8 - admitted);
    engine.maintenance(3600, 8);
    assert_eq!(engine.stats().estimated_bytes, 0);
}

#[test]
fn public_size_tiers_promote_and_demote_at_exact_boundaries() {
    let engine = SwarmEngine::new(EngineConfig {
        allow_private_ips: true,
        ..EngineConfig::default()
    });
    let hash = [73; 20];
    let counts = |n: usize| {
        let s = engine.stats();
        assert_eq!(s.peers, n);
        if n == 0 {
            assert_eq!(
                (
                    s.singleton_swarms,
                    s.inline_swarms,
                    s.medium_swarms,
                    s.indexed_swarms
                ),
                (0, 0, 0, 0)
            );
        } else if n == 1 {
            assert_eq!(
                (
                    s.singleton_swarms,
                    s.inline_swarms,
                    s.medium_swarms,
                    s.indexed_swarms
                ),
                (1, 1, 0, 0)
            );
        } else if n <= 4 {
            assert_eq!(
                (
                    s.singleton_swarms,
                    s.inline_swarms,
                    s.medium_swarms,
                    s.indexed_swarms
                ),
                (0, 1, 0, 0)
            );
        } else if n <= 32 {
            assert_eq!(
                (
                    s.singleton_swarms,
                    s.inline_swarms,
                    s.medium_swarms,
                    s.indexed_swarms
                ),
                (0, 0, 1, 0)
            );
        } else {
            assert_eq!(
                (
                    s.singleton_swarms,
                    s.inline_swarms,
                    s.medium_swarms,
                    s.indexed_swarms
                ),
                (0, 0, 0, 1)
            );
        }
    };
    for n in 1u16..=65 {
        let r = request_for(hash, 10_000 + n, n.is_multiple_of(2));
        engine.announce(&r, n as u64).unwrap();
        counts(n as usize);
        if [1, 2, 4, 5, 32, 33, 64, 65].contains(&n) {
            check(&engine);
        }
    }
    for n in (1u16..=65).rev() {
        let mut r = request_for(hash, 10_000 + n, false);
        r.event = AnnounceEvent::Stopped;
        engine.announce(&r, 100).unwrap();
        counts((n - 1) as usize);
        if [1, 2, 4, 5, 32, 33, 64, 65].contains(&n) {
            check(&engine);
        }
    }
    assert_eq!(engine.stats().estimated_bytes, 0);
}

#[test]
fn one_hot_shard_uses_work_budget_without_global_expiry_scan() {
    let engine = SwarmEngine::new(EngineConfig {
        allow_private_ips: true,
        ..EngineConfig::default()
    });
    let hash = [111; 20];
    for n in 0..1000u16 {
        engine
            .announce(&request_for(hash, 10_000 + n, false), 0)
            .unwrap();
    }
    engine.maintenance(3600, 256);
    assert_eq!(engine.stats().peers, 744);
    assert_eq!(engine.stats().expired, 256);
    check(&engine);
    assert_eq!(engine.scrape(&[hash], 3600), Err(EngineError::Busy));
    engine.maintenance(3600, 744);
    assert_eq!(engine.stats().peers, 0);
}

#[test]
fn staged_swarm_table_rehash_failure_preserves_existing_groups() {
    let make = |memory_budget_bytes| {
        SwarmEngine::new(EngineConfig {
            allow_private_ips: true,
            memory_budget_bytes,
            ..EngineConfig::default()
        })
    };
    // RandomState is keyed per engine. Reusing the probe's hashes could
    // charge another shard's first pages and wheel before the rehash.
    let fill = |engine: &SwarmEngine| {
        let hashes: Vec<InfoHash> = (1u32..)
            .filter_map(|n| {
                let mut hash = [0; 20];
                hash[..4].copy_from_slice(&n.to_be_bytes());
                (engine.shard(&hash) == 0).then_some(hash)
            })
            .take(13)
            .collect();
        for hash in &hashes[..12] {
            engine
                .announce(&request_for(*hash, 7777, false), 0)
                .unwrap();
        }
        assert_eq!(lock(&engine.shards[0]).table.len(), 16);
        hashes
    };
    let probe = make(usize::MAX);
    let hashes = fill(&probe);
    let before = probe.stats().estimated_bytes;
    probe
        .announce(&request_for(hashes[12], 7777, false), 0)
        .unwrap();
    assert_eq!(lock(&probe.shards[0]).table.len(), 32);
    let peak = probe.stats().peak_estimated_bytes;
    assert!(peak > probe.stats().estimated_bytes);

    let constrained = make(peak - 1);
    let hashes = fill(&constrained);
    let original = constrained.scrape(&hashes, 0).unwrap();
    for entry in &original[..12] {
        assert_eq!(
            (entry.complete, entry.downloaded, entry.incomplete),
            (0, 0, 1)
        );
    }
    assert_eq!(original[12].incomplete, 0);
    assert_eq!(constrained.stats().estimated_bytes, before);
    assert_eq!(
        constrained.announce(&request_for(hashes[12], 7777, false), 0),
        Err(EngineError::MemoryBudget)
    );
    let stats = constrained.stats();
    assert_eq!(
        (stats.peers, stats.swarms, stats.rejected_memory),
        (12, 12, 1)
    );
    assert_eq!(stats.estimated_bytes, before);
    assert_eq!(lock(&constrained.shards[0]).table.len(), 16);
    assert_eq!(constrained.scrape(&hashes, 0).unwrap(), original);
    check(&constrained);
}

#[test]
fn small_budget_rejections_preserve_endpoints_and_allow_slot_reuse() {
    let engine = SwarmEngine::new(EngineConfig {
        allow_private_ips: true,
        memory_budget_bytes: 1_424,
        ..EngineConfig::default()
    });
    let hash = [93; 20];
    let mut a = request_for(hash, 1001, false);
    let mut b = request_for(hash, 1002, false);
    let mut c = request_for(hash, 1003, false);
    engine.announce(&a, 0).unwrap();
    engine.announce(&b, 1).unwrap();
    let used = engine.memory.used.load(Ordering::Acquire);
    for attempt in 1..=3 {
        assert_eq!(engine.announce(&c, 2), Err(EngineError::MemoryBudget));
        let stats = engine.stats();
        assert_eq!(
            (stats.peers, stats.swarms, stats.estimated_bytes),
            (2, 1, 1_424)
        );
        assert_eq!(stats.rejected_memory, attempt);
        assert_eq!(engine.memory.used.load(Ordering::Acquire), used);
    }
    b.numwant = 1;
    let reply = engine.announce(&b, 3).unwrap();
    assert_eq!(reply.peers, vec![SocketAddr::new(a.ip, a.port)]);
    a.event = AnnounceEvent::Stopped;
    engine.announce(&a, 4).unwrap();
    engine.announce(&c, 5).unwrap();
    let reply = engine.announce(&b, 6).unwrap();
    assert_eq!(reply.peers, vec![SocketAddr::new(c.ip, c.port)]);
    assert_eq!(engine.memory.used.load(Ordering::Acquire), used);
    assert_eq!(engine.stats().peak_estimated_bytes, 1_424);
    check(&engine);
    b.event = AnnounceEvent::Stopped;
    c.event = AnnounceEvent::Stopped;
    engine.announce(&b, 7).unwrap();
    engine.announce(&c, 8).unwrap();
    let stats = engine.stats();
    assert_eq!(
        (stats.peers, stats.swarms, stats.estimated_bytes),
        (0, 0, 0)
    );
    assert_eq!((stats.peer_segments, stats.swarm_segments), (0, 0));
}
