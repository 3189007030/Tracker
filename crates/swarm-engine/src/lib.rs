//! Sharded in-memory tracker. IDs are local to one locked shard. Public
//! responses contain owned addresses and counts only. The memory budget
//! covers dynamic state, excluding fixed engine metadata and wire replies.
mod index;
mod members;
mod sample;
mod storage;
#[cfg(test)]
mod tests;
mod wheel;

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bt_protocol::{AnnounceEvent, AnnounceRequest, AnnounceResponse, InfoHash, ScrapeEntry};
use serde::Serialize;

use members::Members;
use storage::{Buffer, Memory, Slab};
use wheel::{Link, Wheel};

const SHARDS: usize = 64;
const MAX_RESPONSE_PEERS: usize = 100;
const INLINE_EXPIRY_BUDGET: usize = 128;
type Id = u32;
const NONE: Id = Id::MAX;

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub interval_secs: u32,
    pub min_interval_secs: u32,
    pub normal_ttl_secs: u64,
    pub cold_seed_ttl_secs: u64,
    pub max_peers: usize,
    pub max_swarms: usize,
    pub max_peers_per_swarm: usize,
    pub memory_budget_bytes: usize,
    pub allow_private_ips: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            interval_secs: 1800,
            min_interval_secs: 300,
            normal_ttl_secs: 3600,
            cold_seed_ttl_secs: 5400,
            max_peers: 1_500_000,
            max_swarms: 400_000,
            max_peers_per_swarm: 10_000,
            memory_budget_bytes: 768 * 1024 * 1024,
            allow_private_ips: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineError {
    InvalidAddress,
    InvalidPort,
    PeerCapacity,
    SwarmCapacity,
    SwarmPeerCapacity,
    MemoryBudget,
    Busy,
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidAddress => "invalid or non-public address",
            Self::InvalidPort => "invalid port",
            Self::PeerCapacity => "peer capacity reached",
            Self::SwarmCapacity => "swarm capacity reached",
            Self::SwarmPeerCapacity => "swarm peer capacity reached",
            Self::MemoryBudget => "memory budget reached",
            Self::Busy => "expiry backlog; please retry",
        })
    }
}
impl std::error::Error for EngineError {}

#[derive(Clone, Debug, Serialize)]
pub struct EngineStats {
    pub peers: usize,
    pub swarms: usize,
    pub estimated_bytes: usize,
    pub announces: u64,
    pub scrapes: u64,
    pub expired: u64,
    pub stopped: u64,
    pub rejected_peers: u64,
    pub rejected_swarms: u64,
    pub rejected_memory: u64,
    pub rejected_swarm_peers: u64,
    pub rejected_busy: u64,
    pub allocations_paused: bool,
    pub rejected_paused: u64,
    pub peak_estimated_bytes: usize,
    pub peer_segments: usize,
    pub swarm_segments: usize,
    pub released_segments: usize,
    pub indexed_swarms: usize,
    pub medium_swarms: usize,
    /// Inline groups include singletons.
    pub inline_swarms: usize,
    pub singleton_swarms: usize,
}

#[repr(align(64))]
#[derive(Default)]
struct CacheLine<T>(T);

impl<T> std::ops::Deref for CacheLine<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

#[derive(Default)]
struct Counters {
    peers: CacheLine<AtomicUsize>,
    swarms: CacheLine<AtomicUsize>,
    rejected_paused: CacheLine<AtomicU64>,
    singletons: CacheLine<AtomicUsize>,
    medium: CacheLine<AtomicUsize>,
    indexed: CacheLine<AtomicUsize>,
    announces: CacheLine<AtomicU64>,
    scrapes: CacheLine<AtomicU64>,
    expired: CacheLine<AtomicU64>,
    stopped: CacheLine<AtomicU64>,
    rejected_peers: CacheLine<AtomicU64>,
    rejected_swarms: CacheLine<AtomicU64>,
    rejected_memory: CacheLine<AtomicU64>,
    rejected_swarm_peers: CacheLine<AtomicU64>,
    rejected_busy: CacheLine<AtomicU64>,
}

fn reserve(counter: &AtomicUsize, n: usize, limit: usize) -> bool {
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            v.checked_add(n).filter(|next| *next <= limit)
        })
        .is_ok()
}

fn lock(shard: &Mutex<Shard>) -> MutexGuard<'_, Shard> {
    shard
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
fn is_valid_address(ip: IpAddr, allow_private: bool) -> bool {
    match ip {
        IpAddr::V4(v) => {
            if v.is_unspecified() || v.is_multicast() || v.is_broadcast() {
                return false;
            }
            if allow_private {
                return true;
            }
            let [a, b, c, _] = v.octets();
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 192 && b == 88 && c == 99)
                || (a == 198 && (b == 18 || b == 19)))
        }
        IpAddr::V6(v) => {
            if v.is_unspecified() || v.is_multicast() {
                return false;
            }
            if allow_private {
                return true;
            }
            let s = v.segments();
            // Conservatively accept global-unicast space while excluding IETF
            // special-purpose and documentation ranges; v4-mapped is outside.
            (s[0] & 0xe000) == 0x2000
                && !(s[0] == 0x2001 && (s[1] <= 0x01ff || s[1] == 0x0db8))
                && s[0] != 0x2002
                && !(s[0] == 0x3fff && s[1] <= 0x0fff)
        }
    }
}
pub struct SwarmEngine {
    cfg: EngineConfig,
    memory: Arc<Memory>,
    shards: Vec<Mutex<Shard>>,
    hasher: RandomState,
    counts: Counters,
    maintenance_cursor: AtomicUsize,
    growth_allowance: AtomicUsize,
}
impl SwarmEngine {
    pub fn new(cfg: EngineConfig) -> Self {
        Self {
            memory: Arc::new(Memory {
                limit: cfg.memory_budget_bytes,
                ..Memory::default()
            }),
            cfg,
            shards: (0..SHARDS).map(|_| Mutex::new(Shard::default())).collect(),
            hasher: RandomState::new(),
            counts: Counters::default(),
            maintenance_cursor: AtomicUsize::new(0),
            growth_allowance: AtomicUsize::new(usize::MAX),
        }
    }

    fn shard(&self, hash: &InfoHash) -> usize {
        (self.hasher.hash_one(hash) as usize) % SHARDS
    }

    /// Expire at most `budget` peer records, distributing work across shards.
    pub fn maintenance(&self, now: u64, budget: usize) {
        if budget == 0 {
            return;
        }
        let start = self.maintenance_cursor.fetch_add(1, Ordering::Relaxed) % SHARDS;
        // Inspect each shard once, then spend the work budget only on shards
        // whose exact wheel head is due. A single hot shard gets the full
        // configured allowance instead of 64 tiny slices and thousands of
        // repeated lock acquisitions.
        let mut active = [0usize; SHARDS];
        let mut active_len = 0;
        for offset in 0..SHARDS {
            let index = (start + offset) % SHARDS;
            let shard = lock(&self.shards[index]);
            if shard.wheel.due(&shard.groups, now).is_some() {
                active[active_len] = index;
                active_len += 1;
            }
        }
        let mut remaining = budget;
        while active_len > 0 && remaining > 0 {
            let mut next = [0usize; SHARDS];
            let mut next_len = 0;
            let before = remaining;
            for (position, &index) in active[..active_len].iter().enumerate() {
                // Drop the shard lock between bursts, even when a single bucket is hot.
                let quota = remaining.div_ceil(active_len - position).min(64);
                let mut shard = lock(&self.shards[index]);
                let removed = shard.expire_due(now, quota, self);
                remaining -= removed;
                if remaining > 0 && shard.wheel.due(&shard.groups, now).is_some() {
                    next[next_len] = index;
                    next_len += 1;
                }
                if remaining == 0 {
                    break;
                }
            }
            if remaining == before {
                break;
            }
            active = next;
            active_len = next_len;
        }
    }

    pub fn stats(&self) -> EngineStats {
        let c = &self.counts;
        EngineStats {
            peers: c.peers.load(Ordering::Acquire),
            swarms: c.swarms.load(Ordering::Acquire),
            estimated_bytes: self
                .memory
                .used
                .load(Ordering::Acquire)
                .max(self.memory.slot_floor.load(Ordering::Acquire)),
            peak_estimated_bytes: self.memory.peak.load(Ordering::Relaxed),
            allocations_paused: self.memory.paused.load(Ordering::Acquire),
            rejected_paused: c.rejected_paused.load(Ordering::Relaxed),
            peer_segments: self.memory.peer_segments.load(Ordering::Relaxed),
            swarm_segments: self.memory.swarm_segments.load(Ordering::Relaxed),
            released_segments: self.memory.released_segments.load(Ordering::Relaxed),
            singleton_swarms: c.singletons.load(Ordering::Relaxed),
            indexed_swarms: c.indexed.load(Ordering::Relaxed),
            medium_swarms: c.medium.load(Ordering::Relaxed),
            inline_swarms: c
                .swarms
                .load(Ordering::Relaxed)
                .saturating_sub(c.medium.load(Ordering::Relaxed))
                .saturating_sub(c.indexed.load(Ordering::Relaxed)),
            announces: c.announces.load(Ordering::Relaxed),
            scrapes: c.scrapes.load(Ordering::Relaxed),
            expired: c.expired.load(Ordering::Relaxed),
            stopped: c.stopped.load(Ordering::Relaxed),
            rejected_peers: c.rejected_peers.load(Ordering::Relaxed),
            rejected_swarms: c.rejected_swarms.load(Ordering::Relaxed),
            rejected_memory: c.rejected_memory.load(Ordering::Relaxed),
            rejected_swarm_peers: c.rejected_swarm_peers.load(Ordering::Relaxed),
            rejected_busy: c.rejected_busy.load(Ordering::Relaxed),
        }
    }
}

struct Peer {
    endpoint: SocketAddr,
    peer_id: [u8; 20],
    updated: u64,
    deadline: u64,
    key: u32,
    pos: Id,
    heap: Id,
    seed: bool,
    reported: bool,
}

impl Peer {
    fn pool(&self) -> usize {
        usize::from(self.endpoint.is_ipv6()) * 2 + usize::from(self.seed)
    }
}

#[derive(Default)]
struct Swarm {
    hash: InfoHash,
    key: u32,
    members: Members,
    counts: [u32; 4],
    completed: u32,
    timer: Link,
}

impl Swarm {
    fn len(&self) -> usize {
        self.counts.iter().sum::<u32>() as usize
    }

    fn totals(&self) -> (u32, u32) {
        (
            self.counts[1] + self.counts[3],
            self.counts[0] + self.counts[2],
        )
    }

    fn tier(&self) -> usize {
        match self.members {
            Members::One(_) => 3,
            Members::Inline(_) => 0,
            Members::Medium(_) => 1,
            Members::Large(_) => 2,
        }
    }
}

impl Counters {
    fn transition(&self, old: usize, new: usize) {
        if old == new {
            return;
        }
        for (tier, count) in [(1, &self.medium), (2, &self.indexed), (3, &self.singletons)] {
            if old == tier {
                count.fetch_sub(1, Ordering::Relaxed);
            }
            if new == tier {
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[derive(Default)]
struct Shard {
    groups: Slab<Swarm>,
    peers: Slab<Peer>,
    table: Buffer<Id>,
    wheel: Wheel,
}

impl Shard {
    fn lookup(&self, hash: &InfoHash, key: u32) -> Option<Id> {
        index::find(&self.table, key, |id| self.groups[id].hash == *hash)
    }

    fn rehash(&self, memory: &Arc<Memory>, size: usize) -> Result<Buffer<Id>, EngineError> {
        let mut new = Buffer::ids(memory, size)?;
        for &id in self.table.iter().filter(|&&id| id != NONE) {
            index::add(&mut new, self.groups[id].key, id);
        }
        Ok(new)
    }

    fn schedule(&mut self, sid: Id) {
        let first = self.groups[sid].earliest(&self.peers);
        self.wheel
            .schedule(&mut self.groups, sid, self.peers[first].deadline);
    }

    fn adjust_small(&mut self, sid: Id, now: u64, engine: &SwarmEngine) {
        let group = &self.groups[sid];
        let len = group.len();
        for &id in group.members.all(len) {
            let peer = &mut self.peers[id];
            let new = engine.deadline(peer.updated, peer.seed, len);
            if new <= peer.deadline || peer.deadline > now {
                peer.deadline = new;
            }
        }
    }

    fn remove(&mut self, sid: Id, id: Id, now: u64, engine: &SwarmEngine) {
        let memory = &engine.memory;
        let counts = &engine.counts;
        let group = &mut self.groups[sid];
        let old = group.tier();
        group.erase(&mut self.peers, id, memory);
        counts.transition(old, group.tier());
        self.peers.remove(id, &memory.peer_segments, memory);
        counts.peers.fetch_sub(1, Ordering::AcqRel);
        let len = group.len();
        memory.release_slots(len == 0);
        if len == 0 {
            self.wheel.unlink(&mut self.groups, sid);
            index::remove(&mut self.table, sid, |other| self.groups[other].key);
            self.groups.remove(sid, &memory.swarm_segments, memory);
            counts.swarms.fetch_sub(1, Ordering::AcqRel);
            if self.groups.len == 0 {
                self.table = Buffer::default();
                self.wheel = Wheel::default();
            } else if self.table.len() > 16
                && self.groups.len <= self.table.len() / 8
                && !memory.paused.load(Ordering::Acquire)
                && let Ok(new) = self.rehash(memory, self.table.len() / 2)
            {
                self.table = new;
            }
        } else {
            if len <= 3 {
                self.adjust_small(sid, now, engine);
            }
            self.schedule(sid);
        }
    }

    fn expire_one(&mut self, sid: Id, now: u64, engine: &SwarmEngine) {
        let id = self.groups[sid].earliest(&self.peers);
        self.remove(sid, id, now, engine);
        engine.counts.expired.fetch_add(1, Ordering::Relaxed);
    }

    fn expire_due(&mut self, now: u64, budget: usize, engine: &SwarmEngine) -> usize {
        let mut used = 0;
        while used < budget
            && let Some(sid) = self.wheel.due(&self.groups, now)
        {
            self.expire_one(sid, now, engine);
            used += 1;
        }
        used
    }

    fn clean(
        &mut self,
        hash: &InfoHash,
        now: u64,
        remaining: &mut usize,
        engine: &SwarmEngine,
    ) -> Result<Option<Id>, EngineError> {
        let key = engine.key(hash);
        while let Some(sid) = self.lookup(hash, key) {
            if self.groups[sid].timer.deadline > now {
                return Ok(Some(sid));
            }
            if *remaining == 0 {
                engine.counts.rejected_busy.fetch_add(1, Ordering::Relaxed);
                return Err(EngineError::Busy);
            }
            self.expire_one(sid, now, engine);
            *remaining -= 1;
        }
        Ok(None)
    }

    // All fallible growth is staged before the first published mutation.
    fn insert(
        &mut self,
        sid: Option<Id>,
        req: &AnnounceRequest,
        now: u64,
        engine: &SwarmEngine,
    ) -> Result<Id, EngineError> {
        let memory = &engine.memory;
        let peer_growth = self.peers.prepare(memory)?;
        let (sid, growth) = if let Some(sid) = sid {
            (sid, self.groups[sid].prepare(memory)?)
        } else {
            let group_growth = self.groups.prepare(memory)?;
            let table = if self.groups.len >= self.table.len() / 4 * 3 {
                let size = self
                    .table
                    .len()
                    .checked_mul(2)
                    .ok_or(EngineError::MemoryBudget)?;
                Some(self.rehash(memory, size.max(16))?)
            } else {
                None
            };
            if self.groups.len == 0 {
                self.wheel = Wheel::new(memory)?;
            }
            if let Some(new) = table {
                self.table = new;
            }
            let key = engine.key(&req.info_hash);
            let group = Swarm {
                hash: req.info_hash,
                key,
                ..Swarm::default()
            };
            let sid = self
                .groups
                .insert(group, group_growth, &memory.swarm_segments);
            index::add(&mut self.table, key, sid);
            (sid, None)
        };
        let group = &mut self.groups[sid];
        let len = group.len() + 1;
        let endpoint = SocketAddr::new(req.ip, req.port);
        let seed = req.left == 0;
        let reported = req.event == AnnounceEvent::Completed;
        let peer = Peer {
            endpoint,
            peer_id: req.peer_id,
            key: engine.key(&endpoint),
            seed,
            reported,
            updated: now,
            deadline: engine.deadline(now, seed, len),
            pos: 0,
            heap: 0,
        };
        let id = self.peers.insert(peer, peer_growth, &memory.peer_segments);
        let old = group.tier();
        group.push(&mut self.peers, id, growth);
        engine.counts.transition(old, group.tier());
        if reported {
            group.completed = group.completed.saturating_add(1);
        }
        if len == 4 {
            self.adjust_small(sid, now, engine);
        }
        self.schedule(sid);
        Ok(id)
    }

    fn admit(
        &mut self,
        sid: Option<Id>,
        req: &AnnounceRequest,
        now: u64,
        engine: &SwarmEngine,
    ) -> Result<Id, EngineError> {
        let c = &engine.counts;
        if sid.map_or(0, |id| self.groups[id].len()) >= engine.cfg.max_peers_per_swarm {
            c.rejected_swarm_peers.fetch_add(1, Ordering::Relaxed);
            return Err(EngineError::SwarmPeerCapacity);
        }
        if engine.memory.paused.load(Ordering::Acquire)
            || (engine.growth_allowance.load(Ordering::Relaxed) != usize::MAX
                && engine
                    .growth_allowance
                    .try_update(Ordering::AcqRel, Ordering::Relaxed, |n| {
                        if n == usize::MAX {
                            Some(n)
                        } else {
                            n.checked_sub(1)
                        }
                    })
                    .is_err())
        {
            c.rejected_paused.fetch_add(1, Ordering::Relaxed);
            c.rejected_memory.fetch_add(1, Ordering::Relaxed);
            return Err(EngineError::MemoryBudget);
        }
        if !reserve(&c.peers, 1, engine.cfg.max_peers) {
            c.rejected_peers.fetch_add(1, Ordering::Relaxed);
            return Err(EngineError::PeerCapacity);
        }
        if sid.is_none() && !reserve(&c.swarms, 1, engine.cfg.max_swarms) {
            c.peers.fetch_sub(1, Ordering::AcqRel);
            c.rejected_swarms.fetch_add(1, Ordering::Relaxed);
            return Err(EngineError::SwarmCapacity);
        }
        engine
            .memory
            .claim_slots(sid.is_none())
            .and_then(|()| {
                self.insert(sid, req, now, engine).inspect_err(|_| {
                    engine.memory.release_slots(sid.is_none());
                })
            })
            .inspect_err(|_| {
                c.peers.fetch_sub(1, Ordering::AcqRel);
                if sid.is_none() {
                    c.swarms.fetch_sub(1, Ordering::AcqRel);
                }
                c.rejected_memory.fetch_add(1, Ordering::Relaxed);
            })
    }
}

impl SwarmEngine {
    fn key<T: std::hash::Hash>(&self, value: &T) -> u32 {
        // Sharding consumes the low bits of the hash.
        (self.hasher.hash_one(value) >> 32) as u32
    }

    fn deadline(&self, updated: u64, seed: bool, size: usize) -> u64 {
        updated.saturating_add(if seed && size <= 3 {
            self.cfg.cold_seed_ttl_secs
        } else {
            self.cfg.normal_ttl_secs
        })
    }

    /// Bound new registration attempts until the next resource sample.
    /// Existing registrations, stops and scrapes do not consume this allowance.
    pub fn set_growth_allowance(&self, remaining: Option<usize>) {
        self.growth_allowance
            .store(remaining.unwrap_or(usize::MAX), Ordering::Release);
    }

    /// Reject new endpoints (including reuse of free slots) under host pressure.
    /// Existing live endpoints may refresh, change roles or stop. In-flight
    /// admissions can finish. Temporary response buffers remain available.
    pub fn set_allocations_paused(&self, paused: bool) {
        self.memory.paused.store(paused, Ordering::Release);
    }

    pub fn announce(
        &self,
        req: &AnnounceRequest,
        now: u64,
    ) -> Result<AnnounceResponse, EngineError> {
        self.announce_inner(req, now, false)
    }

    /// Use the caller's family for discovery, keeping shared dual-stack totals.
    pub fn announce_udp(
        &self,
        req: &AnnounceRequest,
        now: u64,
    ) -> Result<AnnounceResponse, EngineError> {
        self.announce_inner(req, now, true)
    }

    fn announce_inner(
        &self,
        req: &AnnounceRequest,
        now: u64,
        udp: bool,
    ) -> Result<AnnounceResponse, EngineError> {
        let c = &self.counts;
        c.announces.fetch_add(1, Ordering::Relaxed);
        if req.port == 0 {
            return Err(EngineError::InvalidPort);
        }
        if !is_valid_address(req.ip, self.cfg.allow_private_ips) {
            return Err(EngineError::InvalidAddress);
        }
        let endpoint = SocketAddr::new(req.ip, req.port);
        let hash = &req.info_hash;
        let key = self.key(&endpoint);
        let mut guard = lock(&self.shards[self.shard(hash)]);
        let shard = &mut *guard;
        shard.expire_due(now, INLINE_EXPIRY_BUDGET, self);
        let stopped = req.event == AnnounceEvent::Stopped;
        let mut sid = shard.lookup(hash, self.key(hash));
        let mut caller = sid.and_then(|s| shard.groups[s].find(&shard.peers, endpoint, key));
        // A stop takes effect even when the remaining backlog yields Busy.
        // Never refresh a stale completion identity behind a full wheel slice.
        if let (Some(group), Some(id)) = (sid, caller) {
            let expired = shard.peers[id].deadline <= now;
            if expired || stopped {
                shard.remove(group, id, now, self);
                caller = None;
                sid = shard.lookup(hash, self.key(hash));
                let counter = if expired { &c.expired } else { &c.stopped };
                counter.fetch_add(1, Ordering::Relaxed);
            }
        }
        if sid.is_some_and(|s| shard.groups[s].timer.deadline <= now) {
            let mut budget = INLINE_EXPIRY_BUDGET;
            sid = shard.clean(hash, now, &mut budget, self)?;
            caller = sid.and_then(|s| shard.groups[s].find(&shard.peers, endpoint, key));
        }
        if !stopped {
            if let (Some(group), Some(id)) = (sid, caller) {
                let swarm = &mut shard.groups[group];
                let peer = &mut shard.peers[id];
                let reported = peer.reported && peer.peer_id == req.peer_id;
                let completed = req.event == AnnounceEvent::Completed;
                if completed && !reported {
                    swarm.completed = swarm.completed.saturating_add(1);
                }
                peer.reported = reported || completed;
                peer.peer_id = req.peer_id;
                peer.updated = now;
                let seed = req.left == 0;
                let deadline = self.deadline(now, seed, swarm.len());
                swarm.refresh(&mut shard.peers, id, seed, deadline);
                shard.schedule(group);
            } else {
                caller = Some(shard.admit(sid, req, now, self)?);
                if sid.is_none() {
                    sid = shard.lookup(hash, self.key(hash));
                }
            }
            // A fourth member can shorten a seed's deadline into the past.
            // Only re-resolve IDs if the target could lose a member.
            let due = sid.is_some_and(|s| shard.groups[s].timer.deadline <= now);
            shard.expire_due(now, INLINE_EXPIRY_BUDGET, self);
            if due {
                let mut budget = INLINE_EXPIRY_BUDGET;
                sid = shard.clean(hash, now, &mut budget, self)?;
                caller = sid.and_then(|s| shard.groups[s].find(&shard.peers, endpoint, key));
            }
        }
        let mut result = AnnounceResponse {
            interval: self.cfg.interval_secs,
            min_interval: self.cfg.min_interval_secs,
            ..AnnounceResponse::default()
        };
        if let Some(sid) = sid {
            let swarm = &mut shard.groups[sid];
            (result.complete, result.incomplete) = swarm.totals();
            if req.numwant != 0 && swarm.len() > 1 {
                swarm.sample(&mut shard.peers, req, caller, udp, &mut result);
            }
        }
        Ok(result)
    }

    pub fn scrape(&self, hashes: &[InfoHash], now: u64) -> Result<Vec<ScrapeEntry>, EngineError> {
        self.counts.scrapes.fetch_add(1, Ordering::Relaxed);
        let mut remaining = INLINE_EXPIRY_BUDGET;
        let mut result = Vec::with_capacity(hashes.len());
        for hash in hashes {
            let mut shard = lock(&self.shards[self.shard(hash)]);
            let mut entry = ScrapeEntry {
                info_hash: *hash,
                ..ScrapeEntry::default()
            };
            if let Some(sid) = shard.clean(hash, now, &mut remaining, self)? {
                let swarm = &shard.groups[sid];
                (entry.complete, entry.incomplete) = swarm.totals();
                entry.downloaded = swarm.completed;
            }
            result.push(entry);
        }
        Ok(result)
    }
}
