//! Independent, scan-based reference. No slot IDs, wheel, sampling pools,
//! deadline index or engine helper calls are shared with the implementation.
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use bt_protocol::{AnnounceEvent, AnnounceRequest, ScrapeEntry};
use rand::{Rng, SeedableRng, rngs::StdRng};
use swarm_engine::{EngineConfig, EngineError, SwarmEngine};

fn engine() -> SwarmEngine {
    SwarmEngine::new(EngineConfig {
        normal_ttl_secs: 60,
        cold_seed_ttl_secs: 90,
        allow_private_ips: true,
        ..EngineConfig::default()
    })
}

fn request(n: u16) -> AnnounceRequest {
    AnnounceRequest {
        info_hash: [7; 20],
        ip: if n.is_multiple_of(3) {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        } else {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        },
        port: 1000 + n,
        peer_id: [n as u8; 20],
        event: AnnounceEvent::None,
        left: u64::from(n % 2),
        uploaded: 0,
        downloaded: 0,
        numwant: 0,
    }
}

struct Live {
    last: u64,
    deadline: u64,
    peer_id: [u8; 20],
    seed: bool,
    completed: bool,
}

#[derive(Default)]
struct Reference {
    peers: HashMap<SocketAddr, Live>,
    downloaded: u32,
}

impl Reference {
    fn clean(&mut self, now: u64) {
        loop {
            self.peers.retain(|_, p| p.deadline > now);
            if self.peers.is_empty() {
                self.downloaded = 0;
            }
            let rare = self.peers.len() <= 3;
            for peer in self.peers.values_mut() {
                peer.deadline = peer.last + if rare && peer.seed { 90 } else { 60 };
            }
            if self.peers.values().all(|p| p.deadline > now) {
                break;
            }
        }
    }

    fn apply(&mut self, r: &AnnounceRequest, now: u64) {
        self.clean(now);
        let addr = SocketAddr::new(r.ip, r.port);
        let previous = self.peers.remove(&addr);
        if r.event != AnnounceEvent::Stopped {
            let done = previous.is_some_and(|p| p.peer_id == r.peer_id && p.completed);
            let completed = r.event == AnnounceEvent::Completed;
            if completed && !done {
                self.downloaded += 1;
            }
            self.peers.insert(
                addr,
                Live {
                    last: now,
                    deadline: now + 90,
                    peer_id: r.peer_id,
                    seed: r.left == 0,
                    completed: done || completed,
                },
            );
        }
        self.clean(now);
    }

    fn verify(&self, engine: &SwarmEngine, r: &AnnounceRequest, now: u64, udp: bool) {
        let response = if udp {
            engine.announce_udp(r, now)
        } else {
            engine.announce(r, now)
        }
        .unwrap();
        let complete = self.peers.values().filter(|p| p.seed).count() as u32;
        let incomplete = self.peers.len() as u32 - complete;
        assert_eq!(
            (response.complete, response.incomplete),
            (complete, incomplete)
        );
        let me = SocketAddr::new(r.ip, r.port);
        let eligible: HashSet<_> = self
            .peers
            .keys()
            .copied()
            .filter(|p| *p != me && (!udp || p.is_ipv4() == me.is_ipv4()))
            .collect();
        let actual: HashSet<_> = response.peers.iter().copied().collect();
        let expected = eligible
            .len()
            .min(r.numwant)
            .min(if udp { 50 } else { 100 })
            .min(self.peers.len().saturating_sub(1));
        assert_eq!(actual.len(), response.peers.len());
        assert_eq!(actual.len(), expected);
        assert!(actual.is_subset(&eligible));
        let entry = ScrapeEntry {
            info_hash: r.info_hash,
            complete,
            incomplete,
            downloaded: self.downloaded,
        };
        assert_eq!(
            engine.scrape(&[r.info_hash, r.info_hash], now).unwrap(),
            vec![entry.clone(), entry]
        );
        assert_eq!(engine.stats().peers, self.peers.len());
    }
}

#[test]
fn differential_mixed_announces_expiry_stops_and_identity_changes() {
    let mut rng = StdRng::seed_from_u64(0x1400_1313);
    let engine = engine();
    let mut model = Reference::default();
    let mut now = 0;
    for width in [4u16, 5, 32, 33, 96, 3, 125, 2] {
        for step in 0..1200 {
            let mut r = request(rng.random_range(0..width));
            r.peer_id[0] = rng.random_range(0..3);
            r.left = rng.random_range(0..3);
            r.event = match rng.random_range(0..8) {
                0 => AnnounceEvent::Started,
                1 | 2 => AnnounceEvent::Stopped,
                3 | 4 => AnnounceEvent::Completed,
                _ => AnnounceEvent::None,
            };
            r.numwant = [0, 1, 7, 50, 100, 500][rng.random_range(0..6)];
            now += if step % 307 == 0 {
                91
            } else {
                rng.random_range(0..=1)
            };
            if step % 7 == 0 {
                engine.maintenance(now, rng.random_range(0..8));
            }
            model.apply(&r, now);
            model.verify(&engine, &r, now, step % 2 == 0);
        }
    }
    engine.maintenance(now + 100, 1000);
    assert_eq!(engine.stats().estimated_bytes, 0);
}

#[test]
fn udp_rare_family_and_paused_refresh_keep_shared_counts() {
    let engine = engine();
    for n in 1..=512 {
        let mut r = request(n);
        r.ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        engine.announce(&r, 0).unwrap();
    }
    let mut rare = request(3);
    let other = request(6);
    engine.announce_udp(&rare, 1).unwrap();
    engine.announce(&other, 1).unwrap();
    let before = engine.stats().estimated_bytes;
    engine.set_allocations_paused(true);
    let fresh = request(999);
    assert_eq!(engine.announce(&fresh, 2), Err(EngineError::MemoryBudget));
    rare.numwant = 100;
    rare.left = 0;
    rare.event = AnnounceEvent::Completed;
    for now in 2..10 {
        let response = engine.announce_udp(&rare, now).unwrap();
        assert_eq!(response.peers, [SocketAddr::new(other.ip, other.port)]);
        assert_eq!((response.complete, response.incomplete), (258, 256));
        assert_eq!(engine.announce(&rare, now).unwrap().peers.len(), 100);
    }
    let stats = engine.stats();
    assert!(stats.allocations_paused);
    assert_eq!(stats.rejected_paused, 1);
    assert_eq!(stats.estimated_bytes, before);
    assert_eq!(
        engine.scrape(&[rare.info_hash], 10).unwrap()[0].downloaded,
        1
    );
    rare.event = AnnounceEvent::Stopped;
    engine.announce_udp(&rare, 10).unwrap();
    engine.maintenance(60, 600);
    assert_eq!(engine.stats().peers, 1);
    engine.set_allocations_paused(false);
    engine.announce(&fresh, 60).unwrap();
    assert_eq!(engine.stats().peers, 2);
}

#[test]
fn fourth_peer_shortens_old_seed_without_reviving_it() {
    let engine = engine();
    engine.announce(&request(2), 0).unwrap();
    for n in [1, 3, 5] {
        engine.announce(&request(n), 70).unwrap();
    }
    let entry = &engine.scrape(&[[7; 20]], 70).unwrap()[0];
    assert_eq!((entry.complete, entry.incomplete), (0, 3));
    assert_eq!(engine.stats().expired, 1);
    assert_eq!(engine.scrape(&[[7; 20]], 130).unwrap()[0].incomplete, 0);
}

#[test]
fn scrape_budget_is_shared_across_hashes() {
    let engine = engine();
    for hash in [1, 2] {
        for n in 1..=80 {
            let mut r = request(n);
            r.info_hash = [hash; 20];
            engine.announce(&r, 0).unwrap();
        }
    }
    let hashes = [[1; 20], [2; 20]];
    assert_eq!(engine.scrape(&hashes, 60), Err(EngineError::Busy));
    assert_eq!(engine.stats().expired, 128);
    assert!(
        engine
            .scrape(&hashes, 60)
            .unwrap()
            .iter()
            .all(|e| e.complete + e.incomplete == 0)
    );
    assert_eq!(engine.stats().estimated_bytes, 0);
}
