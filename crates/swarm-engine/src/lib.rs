//! Bounded, process-local BitTorrent swarm state shared by protocol frontends.
//!
//! Each peer has exactly one entry in a sparse second-granularity timing wheel.
//! The wheel is a map from a deadline to a compact bucket of slab indices;
//! refreshing or removing a peer removes its old timer in O(log buckets).
//! Maintenance is incremental. The memory budget is an admission estimate, not
//! an operating-system RSS limit; production must also set a cgroup limit.

use std::collections::{BTreeMap, HashMap, HashSet, hash_map::RandomState};
use std::hash::BuildHasher;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use bt_protocol::{AnnounceEvent, AnnounceRequest, AnnounceResponse, InfoHash, ScrapeEntry};
use rand::Rng;
use serde::Serialize;

const SHARDS: usize = 64;
const MAX_RESPONSE_PEERS: usize = 100;
const INLINE_SWARM_PEERS: usize = 4;
// Conservative admission accounting, including estimated index/allocator cost.
const PEER_BYTES: usize = 512;
const SWARM_BYTES: usize = 400;
// The per-swarm deadline index duplicates peer IDs and owns map nodes and
// bucket allocations. Keep a fixed map allowance plus a conservative charge
// for each high-water indexed peer. Charges remain until the swarm demotes.
const SWARM_TIMER_INDEX_BASE_BYTES: usize = 128;
const SWARM_TIMER_INDEX_PEER_BYTES: usize = 192;
const SWARM_TIMER_INDEX_BUCKET_BYTES: usize = 128;
const INLINE_EXPIRY_BUDGET: usize = 128;
// Keep a gap between promotion and demotion so a four/five peer swarm can churn
// without rebuilding its endpoint index each time.
const ENDPOINT_INDEX_PROMOTE_AT: usize = 5;
const ENDPOINT_INDEX_DEMOTE_AT: usize = 3;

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
}

/// One counter per cache line.
///
/// Every `Counters` field used to sit in the same two cache lines as unrelated
/// counters written by other tasks, so each `fetch_add` invalidated the line
/// under a concurrent writer. `Deref` keeps every existing `counts.field` path
/// working unchanged (including `&counts.field` arguments to `reserve`), so
/// only the layout and its padding change: no counter moves between update
/// sites and no count changes meaning. One line per counter costs 832 bytes
/// per engine, which is negligible beside the admission budget.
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
    estimated_bytes: CacheLine<AtomicUsize>,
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

struct Peer {
    hash: InfoHash,
    endpoint: SocketAddr,
    peer_id: [u8; 20],
    seed: bool,
    completed_reported: bool,
    updated: u64,
    swarm_pos: usize,
    deadline: u64,
    wheel_pos: usize,
    swarm_timer_pos: usize,
}

/// Avoid a heap allocation for the overwhelmingly common one-to-four peer
/// swarms. Larger swarms promote to a vector and demote below the low-water
/// mark so a four/five peer swarm can churn without repeated reallocations.
enum PeerIds {
    Inline {
        len: u8,
        ids: [usize; INLINE_SWARM_PEERS],
    },
    Heap(Vec<usize>),
}

impl Default for PeerIds {
    fn default() -> Self {
        Self::Inline {
            len: 0,
            ids: [0; INLINE_SWARM_PEERS],
        }
    }
}

impl PeerIds {
    fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => *len as usize,
            Self::Heap(ids) => ids.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[cfg(test)]
    fn is_inline(&self) -> bool {
        matches!(self, Self::Inline { .. })
    }

    fn capacity(&self) -> usize {
        match self {
            Self::Inline { .. } => INLINE_SWARM_PEERS,
            Self::Heap(ids) => ids.capacity(),
        }
    }

    fn as_slice(&self) -> &[usize] {
        match self {
            Self::Inline { len, ids } => &ids[..*len as usize],
            Self::Heap(ids) => ids,
        }
    }

    fn push(&mut self, id: usize) {
        match self {
            Self::Inline { len, ids } if (*len as usize) < INLINE_SWARM_PEERS => {
                ids[*len as usize] = id;
                *len += 1;
            }
            Self::Heap(ids) => ids.push(id),
            Self::Inline { .. } => {
                let old = std::mem::take(self);
                let Self::Inline { len, ids } = old else {
                    unreachable!();
                };
                let mut heap = Vec::with_capacity(INLINE_SWARM_PEERS * 2);
                heap.extend_from_slice(&ids[..len as usize]);
                heap.push(id);
                *self = Self::Heap(heap);
            }
        }
    }

    fn swap_remove(&mut self, index: usize) {
        match self {
            Self::Inline { len, ids } => {
                let old_len = *len as usize;
                ids[index] = ids[old_len - 1];
                *len -= 1;
            }
            Self::Heap(ids) => {
                ids.swap_remove(index);
            }
        }
    }

    fn needs_compaction(&self) -> bool {
        matches!(self, Self::Heap(ids) if ids.len() <= ENDPOINT_INDEX_DEMOTE_AT || ids.capacity() > ids.len().saturating_mul(4))
    }

    fn compact(&mut self) {
        let should_inline =
            matches!(self, Self::Heap(ids) if ids.len() <= ENDPOINT_INDEX_DEMOTE_AT);
        if should_inline {
            let Self::Heap(ids) = std::mem::take(self) else {
                unreachable!();
            };
            let mut inline = Self::default();
            for id in ids {
                inline.push(id);
            }
            *self = inline;
            return;
        }
        if let Self::Heap(ids) = self
            && ids.capacity() > ids.len().saturating_mul(4)
        {
            *ids = ids.to_vec();
        }
    }
}

impl std::ops::Deref for PeerIds {
    type Target = [usize];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

struct EndpointIndex {
    endpoints: HashMap<SocketAddr, usize>,
    // HashMap::capacity() can fall after removals because of tombstones even
    // while its old allocation remains. Preserve the observed allocation
    // high-water until a rebuild actually replaces the old table.
    capacity_high_water: usize,
}

impl EndpointIndex {
    fn from_ids(ids: &[usize], peers: &[Option<Peer>]) -> Self {
        let mut endpoints = HashMap::with_capacity(ids.len());
        for &id in ids {
            let peer = peers[id].as_ref().expect("live peer");
            endpoints.insert(peer.endpoint, id);
        }
        Self {
            capacity_high_water: endpoints.capacity(),
            endpoints,
        }
    }

    fn insert(&mut self, endpoint: SocketAddr, id: usize) {
        self.endpoints.insert(endpoint, id);
        self.capacity_high_water = self.capacity_high_water.max(self.endpoints.capacity());
    }
}

#[derive(Default)]
struct Swarm {
    ids: PeerIds,
    endpoint_index: Option<EndpointIndex>,
    // Tiny swarms scan their at-most-four inline peer IDs when expiring.
    // Larger swarms promote to an indexed deadline map for bounded lookup.
    timers: Option<BTreeMap<u64, Vec<usize>>>,
    timer_index_peer_slots: usize,
    timer_index_bucket_slots: usize,
    v4: usize,
    v6: usize,
    seeders: u32,
    completed: u32,
}

impl Swarm {
    fn existing_id(&self, peers: &[Option<Peer>], endpoint: &SocketAddr) -> Option<usize> {
        match &self.endpoint_index {
            Some(index) => index.endpoints.get(endpoint).copied(),
            None => self
                .ids
                .as_slice()
                .iter()
                .copied()
                .find(|&id| peers[id].as_ref().expect("live peer").endpoint == *endpoint),
        }
    }

    fn promote_timers(&mut self, peers: &mut [Option<Peer>]) {
        if self.timers.is_some() {
            return;
        }
        let mut timers = BTreeMap::<u64, Vec<usize>>::new();
        for &id in self.ids.as_slice() {
            let deadline = peers[id].as_ref().expect("live swarm peer").deadline;
            let bucket = timers.entry(deadline).or_default();
            let position = bucket.len();
            bucket.push(id);
            peers[id].as_mut().expect("live swarm peer").swarm_timer_pos = position;
        }
        self.timers = Some(timers);
    }

    fn due_peer(&self, peers: &[Option<Peer>], now: u64) -> Option<usize> {
        if let Some(timers) = &self.timers {
            let (&deadline, bucket) = timers.first_key_value()?;
            return (deadline <= now).then(|| *bucket.last().expect("nonempty timer bucket"));
        }
        self.ids
            .iter()
            .copied()
            .find(|&id| peers[id].as_ref().expect("live swarm peer").deadline <= now)
    }

    fn first_deadline(&self, peers: &[Option<Peer>]) -> Option<u64> {
        if let Some(timers) = &self.timers {
            return timers.first_key_value().map(|(&deadline, _)| deadline);
        }
        self.ids
            .iter()
            .map(|&id| peers[id].as_ref().expect("live swarm peer").deadline)
            .min()
    }
}

#[derive(Default)]
struct Shard {
    swarms: HashMap<InfoHash, Swarm>,
    // Retained table capacity is accounted until the whole shard empties.
    swarm_slots: usize,
    peers: Vec<Option<Peer>>,
    free: Vec<usize>,
    // Each live peer occurs exactly once, including when its deadline changes.
    wheel: BTreeMap<u64, Vec<usize>>,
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

/// Keep live timer buckets proportional to their remaining entries. The copy
/// preserves ordering, so stored per-peer positions remain valid. A shard-wide
/// bucket may contain peers from many swarms and may be as large as the total
/// global peer limit; this deliberately makes no constant-latency claim.
fn compact_timer_bucket(bucket: &mut Vec<usize>) {
    let len = bucket.len();
    if len > 0 && bucket.capacity() > len.saturating_mul(4) {
        *bucket = bucket.to_vec();
    }
}

impl Shard {
    /// Rebuild oversized per-swarm indexes only after substantial deletion.
    /// A still-live swarm must not retain every historical peak forever: its
    /// peer slots can be reused by another swarm in this shard. Rebuilding
    /// reads only this swarm's live IDs, preserves their order/positions, and
    /// occurs under its existing shard lock. No deferred work queue is needed.
    fn compact_surviving_swarm(&mut self, hash: &InfoHash) {
        let Some(swarm) = self.swarms.get(hash) else {
            return;
        };
        let len = swarm.ids.len();
        if len == 0 {
            return;
        }
        let threshold = len.saturating_mul(4);
        let compact_ids = swarm.ids.capacity() > threshold || swarm.ids.needs_compaction();
        let compact_endpoints = swarm
            .endpoint_index
            .as_ref()
            .is_some_and(|index| index.capacity_high_water > threshold);
        if !compact_ids && !compact_endpoints {
            return;
        }

        // At the low-water mark the copied live set is at most one quarter
        // of the old capacity. Both old and new buffers coexist temporarily;
        // accounting is deliberately left conservative until the shard empties.
        let endpoints = compact_endpoints.then(|| EndpointIndex::from_ids(&swarm.ids, &self.peers));
        let swarm = self.swarms.get_mut(hash).expect("live swarm");
        if compact_ids {
            swarm.ids.compact();
        }
        if let Some(endpoints) = endpoints {
            swarm.endpoint_index = Some(endpoints);
        }
    }

    fn unschedule(&mut self, id: usize) {
        let peer = self.peers[id].as_ref().expect("live peer");
        let (deadline, pos, hash, swarm_pos) = (
            peer.deadline,
            peer.wheel_pos,
            peer.hash,
            peer.swarm_timer_pos,
        );
        let (moved, empty) = {
            let bucket = self.wheel.get_mut(&deadline).expect("peer timer exists");
            bucket.swap_remove(pos);
            compact_timer_bucket(bucket);
            (bucket.get(pos).copied(), bucket.is_empty())
        };
        if let Some(moved) = moved {
            self.peers[moved].as_mut().expect("live peer").wheel_pos = pos;
        }
        if empty {
            self.wheel.remove(&deadline);
        }
        let swarm = self.swarms.get_mut(&hash).expect("live swarm");
        if let Some(timers) = &mut swarm.timers {
            let (moved, empty) = {
                let bucket = timers.get_mut(&deadline).expect("swarm timer exists");
                bucket.swap_remove(swarm_pos);
                compact_timer_bucket(bucket);
                (bucket.get(swarm_pos).copied(), bucket.is_empty())
            };
            if let Some(moved) = moved {
                self.peers[moved]
                    .as_mut()
                    .expect("live peer")
                    .swarm_timer_pos = swarm_pos;
            }
            if empty {
                timers.remove(&deadline);
            }
        }
    }

    fn schedule(&mut self, id: usize, deadline: u64) {
        let bucket = self.wheel.entry(deadline).or_default();
        let pos = bucket.len();
        bucket.push(id);
        let peer = self.peers[id].as_mut().expect("live peer");
        peer.deadline = deadline;
        peer.wheel_pos = pos;
        let hash = peer.hash;
        if let Some(timers) = &mut self.swarms.get_mut(&hash).expect("live swarm").timers {
            let bucket = timers.entry(deadline).or_default();
            let swarm_pos = bucket.len();
            bucket.push(id);
            self.peers[id].as_mut().expect("live peer").swarm_timer_pos = swarm_pos;
        }
    }

    // Only called on the boundary between <=3 and >=4 members; at most four
    // peers need their seed expiry recalculated, regardless of swarm size.
    fn adjust_small(&mut self, hash: &InfoHash, now: u64, cfg: &EngineConfig) {
        let Some(swarm) = self.swarms.get(hash) else {
            return;
        };
        if swarm.ids.len() > 4 {
            return;
        }
        let rare = swarm.ids.len() <= 3;
        let ids = swarm.ids.as_slice().to_vec();
        for id in ids {
            let p = self.peers[id].as_ref().expect("live peer");
            let ttl = if p.seed && rare {
                cfg.cold_seed_ttl_secs
            } else {
                cfg.normal_ttl_secs
            };
            let new_deadline = p.updated.saturating_add(ttl);
            // A seed that was already due cannot be resurrected just because
            // removal of another expired peer made the swarm small again.
            if p.deadline != new_deadline && !(new_deadline > p.deadline && p.deadline <= now) {
                self.unschedule(id);
                self.schedule(id, new_deadline);
            }
        }
    }

    fn remove(&mut self, id: usize, now: u64, cfg: &EngineConfig, counts: &Counters) {
        self.unschedule(id);
        let peer = self.peers[id].take().expect("live peer");
        let (moved, empty, size, timer_index_bytes) = {
            let swarm = self.swarms.get_mut(&peer.hash).expect("live swarm");
            swarm.ids.swap_remove(peer.swarm_pos);
            if let Some(index) = &mut swarm.endpoint_index {
                if swarm.ids.len() <= ENDPOINT_INDEX_DEMOTE_AT {
                    swarm.endpoint_index = None;
                } else {
                    index.endpoints.remove(&peer.endpoint);
                }
            }
            if peer.endpoint.is_ipv4() {
                swarm.v4 -= 1;
            } else {
                swarm.v6 -= 1;
            }
            if peer.seed {
                swarm.seeders = swarm.seeders.saturating_sub(1);
            }
            let size = swarm.ids.len();
            let timer_index_bytes = if size <= ENDPOINT_INDEX_DEMOTE_AT && swarm.timers.is_some() {
                SWARM_TIMER_INDEX_BASE_BYTES
                    .saturating_add(
                        swarm
                            .timer_index_peer_slots
                            .saturating_mul(SWARM_TIMER_INDEX_PEER_BYTES),
                    )
                    .saturating_add(
                        swarm
                            .timer_index_bucket_slots
                            .saturating_mul(SWARM_TIMER_INDEX_BUCKET_BYTES),
                    )
            } else {
                0
            };
            if timer_index_bytes > 0 {
                swarm.timer_index_peer_slots = 0;
                swarm.timer_index_bucket_slots = 0;
            }
            (
                swarm.ids.get(peer.swarm_pos).copied(),
                swarm.ids.is_empty(),
                size,
                timer_index_bytes,
            )
        };
        if let Some(moved) = moved {
            self.peers[moved].as_mut().expect("live peer").swarm_pos = peer.swarm_pos;
        }
        if timer_index_bytes > 0 {
            counts
                .estimated_bytes
                .fetch_sub(timer_index_bytes, Ordering::AcqRel);
        }
        self.free.push(id);
        counts.peers.fetch_sub(1, Ordering::AcqRel);
        if empty {
            self.swarms.remove(&peer.hash);
            counts.swarms.fetch_sub(1, Ordering::AcqRel);
        } else {
            let swarm = self.swarms.get_mut(&peer.hash).expect("live swarm");
            if size <= ENDPOINT_INDEX_DEMOTE_AT {
                swarm.timers = None;
            }
            swarm.ids.compact();
            if size <= 3 {
                self.adjust_small(&peer.hash, now, cfg);
            }
            self.compact_surviving_swarm(&peer.hash);
        }
        if self.swarms.is_empty() {
            // Reclaim a fully idle shard rather than retaining slab high-water
            // allocations forever when load shifts between shards.
            let slots = self.peers.len();
            self.peers = Vec::new();
            self.free = Vec::new();
            self.swarms = HashMap::new();
            let retained = slots
                .saturating_mul(PEER_BYTES)
                .saturating_add(self.swarm_slots.saturating_mul(SWARM_BYTES));
            self.swarm_slots = 0;
            counts.estimated_bytes.fetch_sub(retained, Ordering::AcqRel);
        }
    }

    fn expire_due(
        &mut self,
        now: u64,
        budget: usize,
        cfg: &EngineConfig,
        counts: &Counters,
    ) -> usize {
        let mut done = 0;
        while done < budget {
            let Some((&deadline, bucket)) = self.wheel.first_key_value() else {
                break;
            };
            if deadline > now {
                break;
            }
            let id = *bucket.last().expect("nonempty timer bucket");
            self.remove(id, now, cfg, counts);
            counts.expired.fetch_add(1, Ordering::Relaxed);
            done += 1;
        }
        done
    }

    fn existing_id(&self, hash: &InfoHash, endpoint: &SocketAddr) -> Option<usize> {
        self.swarms.get(hash)?.existing_id(&self.peers, endpoint)
    }

    fn expire_swarm(
        &mut self,
        hash: &InfoHash,
        now: u64,
        budget: usize,
        cfg: &EngineConfig,
        counts: &Counters,
    ) -> (bool, usize) {
        let mut used = 0;
        for _ in 0..budget {
            let Some(swarm) = self.swarms.get(hash) else {
                return (true, used);
            };
            let Some(id) = swarm.due_peer(&self.peers, now) else {
                return (true, used);
            };
            self.remove(id, now, cfg, counts);
            counts.expired.fetch_add(1, Ordering::Relaxed);
            used += 1;
        }
        let complete = self
            .swarms
            .get(hash)
            .and_then(|swarm| swarm.first_deadline(&self.peers))
            .is_none_or(|deadline| deadline > now);
        (complete, used)
    }
}

pub struct SwarmEngine {
    cfg: EngineConfig,
    shards: Vec<Mutex<Shard>>,
    hasher: RandomState,
    counts: Counters,
    maintenance_cursor: AtomicUsize,
}

impl SwarmEngine {
    pub fn new(cfg: EngineConfig) -> Self {
        Self {
            cfg,
            shards: (0..SHARDS).map(|_| Mutex::new(Shard::default())).collect(),
            hasher: RandomState::new(),
            counts: Counters::default(),
            maintenance_cursor: AtomicUsize::new(0),
        }
    }

    fn shard(&self, hash: &InfoHash) -> usize {
        (self.hasher.hash_one(hash) as usize) % SHARDS
    }

    fn reserve_peer(&self, needs_slot: bool) -> Result<(), EngineError> {
        if !reserve(&self.counts.peers, 1, self.cfg.max_peers) {
            self.counts.rejected_peers.fetch_add(1, Ordering::Relaxed);
            return Err(EngineError::PeerCapacity);
        }
        if needs_slot
            && !reserve(
                &self.counts.estimated_bytes,
                PEER_BYTES,
                self.cfg.memory_budget_bytes,
            )
        {
            self.counts.peers.fetch_sub(1, Ordering::AcqRel);
            self.counts.rejected_memory.fetch_add(1, Ordering::Relaxed);
            return Err(EngineError::MemoryBudget);
        }
        Ok(())
    }

    fn reserve_swarm(&self, needs_slot: bool) -> Result<(), EngineError> {
        if !reserve(&self.counts.swarms, 1, self.cfg.max_swarms) {
            self.counts.rejected_swarms.fetch_add(1, Ordering::Relaxed);
            return Err(EngineError::SwarmCapacity);
        }
        if needs_slot
            && !reserve(
                &self.counts.estimated_bytes,
                SWARM_BYTES,
                self.cfg.memory_budget_bytes,
            )
        {
            self.counts.swarms.fetch_sub(1, Ordering::AcqRel);
            self.counts.rejected_memory.fetch_add(1, Ordering::Relaxed);
            return Err(EngineError::MemoryBudget);
        }
        Ok(())
    }

    pub fn announce(
        &self,
        req: &AnnounceRequest,
        now: u64,
    ) -> Result<AnnounceResponse, EngineError> {
        self.counts.announces.fetch_add(1, Ordering::Relaxed);
        if req.port == 0 {
            return Err(EngineError::InvalidPort);
        }
        if !is_valid_address(req.ip, self.cfg.allow_private_ips) {
            return Err(EngineError::InvalidAddress);
        }
        let endpoint = SocketAddr::new(req.ip, req.port);
        let mut shard = lock(&self.shards[self.shard(&req.info_hash)]);
        shard.expire_due(now, INLINE_EXPIRY_BUDGET, &self.cfg, &self.counts);
        // If the wheel has a backlog, do not revive the requesting peer's old
        // identity or return it as live merely because the timer has not run.
        if let Some(id) = shard.existing_id(&req.info_hash, &endpoint)
            && shard.peers[id].as_ref().expect("live peer").deadline <= now
        {
            shard.remove(id, now, &self.cfg, &self.counts);
            self.counts.expired.fetch_add(1, Ordering::Relaxed);
        }
        if req.event == AnnounceEvent::Stopped {
            if let Some(id) = shard.existing_id(&req.info_hash, &endpoint) {
                shard.remove(id, now, &self.cfg, &self.counts);
                self.counts.stopped.fetch_add(1, Ordering::Relaxed);
            }
            if !shard
                .expire_swarm(
                    &req.info_hash,
                    now,
                    INLINE_EXPIRY_BUDGET,
                    &self.cfg,
                    &self.counts,
                )
                .0
            {
                self.counts.rejected_busy.fetch_add(1, Ordering::Relaxed);
                return Err(EngineError::Busy);
            }
            return Ok(self.response(&shard, req, now));
        }

        if !shard
            .expire_swarm(
                &req.info_hash,
                now,
                INLINE_EXPIRY_BUDGET,
                &self.cfg,
                &self.counts,
            )
            .0
        {
            self.counts.rejected_busy.fetch_add(1, Ordering::Relaxed);
            return Err(EngineError::Busy);
        }

        let old = shard.existing_id(&req.info_hash, &endpoint);
        if let Some(id) = old {
            let (old_seed, old_id, completed_already, old_deadline) = {
                let peer = shard.peers[id].as_ref().expect("live peer");
                (
                    peer.seed,
                    peer.peer_id,
                    peer.completed_reported,
                    peer.deadline,
                )
            };
            let seed = req.left == 0;
            let rare = shard.swarms[&req.info_hash].ids.len() <= 3;
            let ttl = if seed && rare {
                self.cfg.cold_seed_ttl_secs
            } else {
                self.cfg.normal_ttl_secs
            };
            let deadline = now.saturating_add(ttl);
            let reschedule = deadline != old_deadline;
            let timer_bucket_growth = if reschedule {
                let swarm = &shard.swarms[&req.info_hash];
                if let Some(timers) = &swarm.timers {
                    let removes_old_bucket = timers
                        .get(&old_deadline)
                        .is_some_and(|bucket| bucket.len() == 1);
                    let projected_buckets = timers
                        .len()
                        .saturating_sub(usize::from(removes_old_bucket))
                        .saturating_add(usize::from(!timers.contains_key(&deadline)));
                    projected_buckets.saturating_sub(swarm.timer_index_bucket_slots)
                } else {
                    0
                }
            } else {
                0
            };
            let timer_bucket_bytes =
                timer_bucket_growth.saturating_mul(SWARM_TIMER_INDEX_BUCKET_BYTES);
            if timer_bucket_bytes > 0
                && !reserve(
                    &self.counts.estimated_bytes,
                    timer_bucket_bytes,
                    self.cfg.memory_budget_bytes,
                )
            {
                self.counts.rejected_memory.fetch_add(1, Ordering::Relaxed);
                return Err(EngineError::MemoryBudget);
            }
            if timer_bucket_growth > 0 {
                shard
                    .swarms
                    .get_mut(&req.info_hash)
                    .expect("live swarm")
                    .timer_index_bucket_slots += timer_bucket_growth;
            }
            if reschedule {
                shard.unschedule(id);
            }
            let completed = completed_already && old_id == req.peer_id;
            {
                let swarm = shard.swarms.get_mut(&req.info_hash).expect("live swarm");
                if old_seed != seed {
                    if seed {
                        swarm.seeders = swarm.seeders.saturating_add(1);
                    } else {
                        swarm.seeders = swarm.seeders.saturating_sub(1);
                    }
                }
                if req.event == AnnounceEvent::Completed && !completed {
                    swarm.completed = swarm.completed.saturating_add(1);
                }
            }
            let p = shard.peers[id].as_mut().expect("live peer");
            p.peer_id = req.peer_id;
            p.seed = seed;
            p.updated = now;
            p.completed_reported = completed || req.event == AnnounceEvent::Completed;
            if reschedule {
                shard.schedule(id, deadline);
            }
        } else {
            let new_swarm = !shard.swarms.contains_key(&req.info_hash);
            if !new_swarm && shard.swarms[&req.info_hash].ids.len() >= self.cfg.max_peers_per_swarm
            {
                self.counts
                    .rejected_swarm_peers
                    .fetch_add(1, Ordering::Relaxed);
                return Err(EngineError::SwarmPeerCapacity);
            }
            if self.cfg.max_peers_per_swarm == 0 {
                self.counts
                    .rejected_swarm_peers
                    .fetch_add(1, Ordering::Relaxed);
                return Err(EngineError::SwarmPeerCapacity);
            }
            let needs_swarm_slot = new_swarm && shard.swarms.len() >= shard.swarm_slots;
            let current_swarm_size = if new_swarm {
                0
            } else {
                shard.swarms[&req.info_hash].ids.len()
            };
            let next_swarm_size = current_swarm_size + 1;
            let seed = req.left == 0;
            let rare = next_swarm_size <= 3;
            let ttl = if seed && rare {
                self.cfg.cold_seed_ttl_secs
            } else {
                self.cfg.normal_ttl_secs
            };
            let deadline = now.saturating_add(ttl);
            let swarm = (!new_swarm).then(|| &shard.swarms[&req.info_hash]);
            let (promotes_timer_index, timer_peer_growth, timer_bucket_growth) = match swarm {
                Some(swarm) if swarm.timers.is_some() => {
                    let peer_growth = next_swarm_size.saturating_sub(swarm.timer_index_peer_slots);
                    let projected_buckets = swarm
                        .timers
                        .as_ref()
                        .expect("indexed swarm has timer map")
                        .len()
                        .saturating_add(usize::from(
                            !swarm
                                .timers
                                .as_ref()
                                .expect("indexed swarm has timer map")
                                .contains_key(&deadline),
                        ));
                    (
                        false,
                        peer_growth,
                        projected_buckets.saturating_sub(swarm.timer_index_bucket_slots),
                    )
                }
                Some(swarm) if next_swarm_size == ENDPOINT_INDEX_PROMOTE_AT => {
                    let mut deadlines: HashSet<u64> = swarm
                        .ids
                        .iter()
                        .map(|id| shard.peers[*id].as_ref().expect("live peer").deadline)
                        .collect();
                    deadlines.insert(deadline);
                    (true, next_swarm_size, deadlines.len())
                }
                _ => (false, 0, 0),
            };
            let timer_index_bytes = if promotes_timer_index {
                SWARM_TIMER_INDEX_BASE_BYTES
            } else {
                0
            }
            .saturating_add(timer_peer_growth.saturating_mul(SWARM_TIMER_INDEX_PEER_BYTES))
            .saturating_add(timer_bucket_growth.saturating_mul(SWARM_TIMER_INDEX_BUCKET_BYTES));
            if timer_index_bytes > 0
                && !reserve(
                    &self.counts.estimated_bytes,
                    timer_index_bytes,
                    self.cfg.memory_budget_bytes,
                )
            {
                self.counts.rejected_memory.fetch_add(1, Ordering::Relaxed);
                return Err(EngineError::MemoryBudget);
            }
            let needs_slot = shard.free.is_empty();
            if let Err(error) = self.reserve_peer(needs_slot) {
                if timer_index_bytes > 0 {
                    self.counts
                        .estimated_bytes
                        .fetch_sub(timer_index_bytes, Ordering::AcqRel);
                }
                return Err(error);
            }
            if new_swarm {
                if let Err(error) = self.reserve_swarm(needs_swarm_slot) {
                    if needs_slot {
                        self.counts.peers.fetch_sub(1, Ordering::AcqRel);
                        self.counts
                            .estimated_bytes
                            .fetch_sub(PEER_BYTES, Ordering::AcqRel);
                    } else {
                        self.counts.peers.fetch_sub(1, Ordering::AcqRel);
                    }
                    if timer_index_bytes > 0 {
                        self.counts
                            .estimated_bytes
                            .fetch_sub(timer_index_bytes, Ordering::AcqRel);
                    }
                    return Err(error);
                }
            }
            if new_swarm {
                shard.swarms.insert(req.info_hash, Swarm::default());
                if needs_swarm_slot {
                    shard.swarm_slots += 1;
                }
            }
            let swarm = shard.swarms.get_mut(&req.info_hash).expect("live swarm");
            let pos = swarm.ids.len();
            let seed = req.left == 0;
            let completed = req.event == AnnounceEvent::Completed;
            if seed {
                swarm.seeders = swarm.seeders.saturating_add(1);
            }
            if completed {
                swarm.completed = swarm.completed.saturating_add(1);
            }
            // Reserve slab position after dropping the mutable swarm borrow.
            let _ = swarm;
            let id = if let Some(id) = shard.free.pop() {
                id
            } else {
                shard.peers.push(None);
                shard.peers.len() - 1
            };
            shard.peers[id] = Some(Peer {
                hash: req.info_hash,
                endpoint,
                peer_id: req.peer_id,
                seed,
                completed_reported: completed,
                updated: now,
                swarm_pos: pos,
                deadline: 0,
                wheel_pos: 0,
                swarm_timer_pos: 0,
            });
            let Shard { swarms, peers, .. } = &mut *shard;
            let swarm = swarms.get_mut(&req.info_hash).expect("live swarm");
            swarm.timer_index_peer_slots += timer_peer_growth;
            swarm.timer_index_bucket_slots += timer_bucket_growth;
            swarm.ids.push(id);
            if let Some(index) = &mut swarm.endpoint_index {
                index.insert(endpoint, id);
            } else if swarm.ids.len() >= ENDPOINT_INDEX_PROMOTE_AT {
                swarm.endpoint_index = Some(EndpointIndex::from_ids(&swarm.ids, peers));
            }
            if endpoint.is_ipv4() {
                swarm.v4 += 1;
            } else {
                swarm.v6 += 1;
            }
            let rare = swarm.ids.len() <= 3;
            let ttl = if seed && rare {
                self.cfg.cold_seed_ttl_secs
            } else {
                self.cfg.normal_ttl_secs
            };
            let deadline = now.saturating_add(ttl);
            shard.schedule(id, deadline);
            if shard.swarms[&req.info_hash].ids.len() == ENDPOINT_INDEX_PROMOTE_AT {
                let Shard { swarms, peers, .. } = &mut *shard;
                swarms
                    .get_mut(&req.info_hash)
                    .expect("live swarm")
                    .promote_timers(peers);
            }
            if pos == 3 {
                shard.adjust_small(&req.info_hash, now, &self.cfg);
            }
        }
        // Growth from a rare to a regular swarm can make old seed timers due.
        shard.expire_due(now, INLINE_EXPIRY_BUDGET, &self.cfg, &self.counts);
        if !shard
            .expire_swarm(
                &req.info_hash,
                now,
                INLINE_EXPIRY_BUDGET,
                &self.cfg,
                &self.counts,
            )
            .0
        {
            self.counts.rejected_busy.fetch_add(1, Ordering::Relaxed);
            return Err(EngineError::Busy);
        }
        Ok(self.response(&shard, req, now))
    }

    fn response(&self, shard: &Shard, req: &AnnounceRequest, now: u64) -> AnnounceResponse {
        let mut result = AnnounceResponse {
            interval: self.cfg.interval_secs,
            min_interval: self.cfg.min_interval_secs,
            complete: 0,
            incomplete: 0,
            peers: Vec::new(),
        };
        let Some(swarm) = shard.swarms.get(&req.info_hash) else {
            return result;
        };
        result.complete = swarm.seeders;
        result.incomplete = (swarm.ids.len() as u32).saturating_sub(swarm.seeders);
        let wanted = req
            .numwant
            .min(MAX_RESPONSE_PEERS)
            .min(swarm.ids.len().saturating_sub(1));
        if wanted == 0 {
            return result;
        }
        let self_endpoint = SocketAddr::new(req.ip, req.port);
        if let [first, second] = swarm.ids.as_slice() {
            let first = shard.peers[*first].as_ref().expect("live peer");
            let second = shard.peers[*second].as_ref().expect("live peer");
            let other = if first.endpoint == self_endpoint {
                Some(second)
            } else if second.endpoint == self_endpoint {
                Some(first)
            } else {
                None
            };
            if let Some(other) = other {
                if other.deadline > now {
                    result.peers.push(other.endpoint);
                }
                return result;
            }
        }
        result.peers.reserve_exact(wanted);
        let mut rng = rand::rng();
        // Bounded sampling avoids scanning arbitrarily large hot swarms. Small
        // swarms are scanned fully to guarantee their only candidate is found.
        let self_present = swarm.existing_id(&shard.peers, &self_endpoint).is_some();
        let v4_available = swarm
            .v4
            .saturating_sub(usize::from(self_present && self_endpoint.is_ipv4()));
        let v6_available = swarm
            .v6
            .saturating_sub(usize::from(self_present && self_endpoint.is_ipv6()));
        let v4_target = v4_available.min(wanted);
        let v6_target = v6_available.min(wanted);
        let mut v4 = Vec::with_capacity(v4_target);
        let mut v6 = Vec::with_capacity(v6_target);
        if swarm.ids.len() <= MAX_RESPONSE_PEERS * 2 + 1 {
            let start = rng.random_range(0..swarm.ids.len());
            let mut v4_other = Vec::new();
            let mut v6_other = Vec::new();
            for offset in 0..swarm.ids.len() {
                let peer = shard.peers[swarm.ids[(start + offset) % swarm.ids.len()]]
                    .as_ref()
                    .expect("live peer");
                if peer.endpoint != self_endpoint && peer.deadline > now {
                    let complementary = peer.seed != (req.left == 0);
                    let bucket = match (peer.endpoint.is_ipv4(), complementary) {
                        (true, true) => &mut v4,
                        (false, true) => &mut v6,
                        (true, false) => &mut v4_other,
                        (false, false) => &mut v6_other,
                    };
                    if bucket.len() < wanted {
                        bucket.push(peer.endpoint);
                    }
                }
            }
            fn mix<R: Rng>(
                primary: &mut Vec<SocketAddr>,
                other: &mut Vec<SocketAddr>,
                count: usize,
                rng: &mut R,
            ) {
                let mut output = Vec::with_capacity(count);
                while output.len() < count && (!primary.is_empty() || !other.is_empty()) {
                    let next = if rng.random_range(0..4) != 0 {
                        primary.pop().or_else(|| other.pop())
                    } else {
                        other.pop().or_else(|| primary.pop())
                    };
                    if let Some(endpoint) = next {
                        output.push(endpoint);
                    }
                }
                *primary = output;
            }
            mix(&mut v4, &mut v4_other, v4_target, &mut rng);
            mix(&mut v6, &mut v6_other, v6_target, &mut rng);
        } else {
            let mut selected = HashSet::with_capacity(v4_target.saturating_add(v6_target));
            for _ in 0..wanted.saturating_mul(16).max(32) {
                // Each endpoint has one slab ID in this swarm while the shard is locked.
                let id = swarm.ids[rng.random_range(0..swarm.ids.len())];
                let peer = shard.peers[id].as_ref().expect("live peer");
                if peer.endpoint == self_endpoint || peer.deadline <= now || selected.contains(&id)
                {
                    continue;
                }
                let complementary = peer.seed != (req.left == 0);
                if !complementary && rng.random_range(0..4) != 0 {
                    continue;
                }
                let bucket = if peer.endpoint.is_ipv4() {
                    &mut v4
                } else {
                    &mut v6
                };
                if bucket.len() >= wanted {
                    continue;
                }
                bucket.push(peer.endpoint);
                selected.insert(id);
                if v4.len() == v4_target && v6.len() == v6_target {
                    break;
                }
            }
        }
        // Total output never exceeds numwant. Alternate families where both
        // exist, starting with the caller's family for UDP compatibility.
        let mut prefer_v4 = req.ip.is_ipv4();
        while result.peers.len() < wanted && (!v4.is_empty() || !v6.is_empty()) {
            let next = if prefer_v4 {
                v4.pop().or_else(|| v6.pop())
            } else {
                v6.pop().or_else(|| v4.pop())
            };
            if let Some(endpoint) = next {
                result.peers.push(endpoint);
            }
            prefer_v4 = !prefer_v4;
        }
        result
    }

    pub fn scrape(&self, hashes: &[InfoHash], now: u64) -> Result<Vec<ScrapeEntry>, EngineError> {
        self.counts.scrapes.fetch_add(1, Ordering::Relaxed);
        let mut remaining = INLINE_EXPIRY_BUDGET;
        let mut result = Vec::with_capacity(hashes.len());
        for hash in hashes {
            let mut shard = lock(&self.shards[self.shard(hash)]);
            let (complete, used) =
                shard.expire_swarm(hash, now, remaining, &self.cfg, &self.counts);
            remaining -= used;
            if !complete {
                self.counts.rejected_busy.fetch_add(1, Ordering::Relaxed);
                return Err(EngineError::Busy);
            }
            let mut entry = ScrapeEntry {
                info_hash: *hash,
                complete: 0,
                downloaded: 0,
                incomplete: 0,
            };
            if let Some(swarm) = shard.swarms.get(hash) {
                entry.complete = swarm.seeders;
                entry.downloaded = swarm.completed;
                entry.incomplete = (swarm.ids.len() as u32).saturating_sub(swarm.seeders);
            }
            result.push(entry);
        }
        Ok(result)
    }

    /// Expire at most `budget` peer records, distributing work across shards.
    pub fn maintenance(&self, now: u64, budget: usize) {
        if budget == 0 {
            return;
        }
        let start = self.maintenance_cursor.fetch_add(1, Ordering::Relaxed) % SHARDS;
        let mut remaining = budget;
        let slice = (budget / SHARDS).clamp(1, 64);
        loop {
            let before = remaining;
            for offset in 0..SHARDS {
                if remaining == 0 {
                    break;
                }
                let mut shard = lock(&self.shards[(start + offset) % SHARDS]);
                // Round-robin batches let a hot shard use spare capacity after
                // other shards have had an opportunity to make progress.
                remaining -= shard.expire_due(now, remaining.min(slice), &self.cfg, &self.counts);
            }
            if remaining == 0 || remaining == before {
                break;
            }
        }
    }

    pub fn stats(&self) -> EngineStats {
        let c = &self.counts;
        EngineStats {
            peers: c.peers.load(Ordering::Acquire),
            swarms: c.swarms.load(Ordering::Acquire),
            estimated_bytes: c.estimated_bytes.load(Ordering::Acquire),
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

#[cfg(test)]
mod tests {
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

    fn assert_timer_positions(shard: &Shard) {
        for (deadline, bucket) in &shard.wheel {
            for (position, id) in bucket.iter().enumerate() {
                let peer = shard.peers[*id].as_ref().expect("live wheel peer");
                assert_eq!(peer.deadline, *deadline);
                assert_eq!(peer.wheel_pos, position);
            }
        }
        for (hash, swarm) in &shard.swarms {
            if let Some(timers) = &swarm.timers {
                let mut indexed = 0;
                for (deadline, bucket) in timers {
                    for (position, id) in bucket.iter().enumerate() {
                        let peer = shard.peers[*id].as_ref().expect("live swarm timer peer");
                        assert_eq!(&peer.hash, hash);
                        assert_eq!(peer.deadline, *deadline);
                        assert_eq!(peer.swarm_timer_pos, position);
                        indexed += 1;
                    }
                }
                assert_eq!(indexed, swarm.ids.len(), "all live peers remain indexed");
            } else {
                // Freshly grown four-peer swarms have not promoted yet; a
                // previously indexed swarm retains its index down to three.
                assert!(swarm.ids.len() <= INLINE_SWARM_PEERS);
            }
        }
    }

    #[test]
    fn repeated_same_deadline_keeps_timer_positions_and_role_transitions() {
        let engine = SwarmEngine::new(EngineConfig {
            allow_private_ips: true,
            normal_ttl_secs: 100,
            cold_seed_ttl_secs: 200,
            ..EngineConfig::default()
        });
        let hash = [27; 20];
        let mut first = request_for(hash, 10001, false);
        let second = request_for(hash, 10002, false);
        let third = request_for(hash, 10003, false);
        for request in [&first, &second, &third] {
            engine.announce(request, 10).unwrap();
        }
        let shard_id = engine.shard(&hash);
        let wheel_before = {
            let shard = lock(&engine.shards[shard_id]);
            assert!(shard.swarms[&hash].timers.is_none());
            shard.wheel[&110].clone()
        };
        for _ in 0..100 {
            engine.announce(&first, 10).unwrap();
        }
        {
            let shard = lock(&engine.shards[shard_id]);
            assert_eq!(shard.wheel[&110], wheel_before);
            assert!(shard.swarms[&hash].timers.is_none());
            assert_timer_positions(&shard);
        }
        first.left = 0;
        first.event = AnnounceEvent::Completed;
        engine.announce(&first, 10).unwrap();
        engine.announce(&first, 10).unwrap();
        let scrape = engine.scrape(&[hash], 10).unwrap();
        assert_eq!(
            (
                scrape[0].complete,
                scrape[0].incomplete,
                scrape[0].downloaded
            ),
            (1, 2, 1)
        );
        {
            let shard = lock(&engine.shards[shard_id]);
            let peer = shard.peers[shard
                .existing_id(&hash, &SocketAddr::new(first.ip, first.port))
                .unwrap()]
            .as_ref()
            .unwrap();
            assert_eq!(peer.deadline, 210);
            assert_timer_positions(&shard);
        }
        engine.announce(&first, 11).unwrap();
        engine.maintenance(110, 256);
        assert_eq!(engine.stats().peers, 1);
        engine.maintenance(210, 256);
        assert_eq!(engine.stats().peers, 1);
        engine.maintenance(211, 256);
        assert_eq!(engine.stats().peers, 0);
    }

    #[test]
    fn same_deadline_many_swarms_compact_both_timer_layers() {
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
        {
            let shard = lock(&engine.shards[target]);
            assert_eq!(shard.wheel[&3600].len(), SWARMS * PER_SWARM);
        }
        for hash in &hashes {
            for n in 1..PER_SWARM {
                let mut request = request_for(*hash, 10_000 + n as u16, false);
                request.event = AnnounceEvent::Stopped;
                engine.announce(&request, 1).unwrap();
            }
        }
        {
            let shard = lock(&engine.shards[target]);
            let global_bucket = &shard.wheel[&3600];
            assert_eq!(global_bucket.len(), SWARMS);
            assert!(global_bucket.capacity() <= global_bucket.len() * 4);
            for hash in &hashes {
                assert!(shard.swarms[hash].timers.is_none());
                assert!(shard.swarms[hash].ids.is_inline());
            }
            assert_timer_positions(&shard);
        }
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
    fn dispersed_deadline_buckets_compact_without_changing_positions() {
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
        {
            let shard = lock(&engine.shards[engine.shard(&hash)]);
            let swarm = &shard.swarms[&hash];
            let timers = swarm.timers.as_ref().expect("large swarm timer index");
            assert_eq!(timers.len(), DEADLINES);
            for group in 0..DEADLINES {
                let deadline = 3600 + group as u64;
                let local = &timers[&deadline];
                let global = &shard.wheel[&deadline];
                assert_eq!(local.len(), 1);
                assert_eq!(global.len(), 1);
                assert!(local.capacity() <= 4);
                assert!(global.capacity() <= 4);
            }
            assert_timer_positions(&shard);
        }
        let entry = &engine.scrape(&[hash], 100).unwrap()[0];
        assert_eq!((entry.complete, entry.incomplete), (0, DEADLINES as u32));
        engine.maintenance(3600, 256);
        assert_eq!(engine.stats().peers, DEADLINES - 1);
        engine.maintenance(3600 + DEADLINES as u64 - 1, 256);
        assert_eq!(engine.stats().peers, 0);
    }

    #[test]
    fn small_swarm_endpoint_index_promotes_and_demotes_without_losing_peers() {
        let engine = SwarmEngine::new(EngineConfig {
            allow_private_ips: true,
            max_peers_per_swarm: 5,
            ..EngineConfig::default()
        });
        let hash = [51; 20];
        let peers: [AnnounceRequest; 5] = std::array::from_fn(|n| {
            let mut request = request_for(hash, 10_000 + n as u16, n == 0);
            if !n.is_multiple_of(2) {
                request.ip = "fd00::1".parse().unwrap();
            }
            request
        });
        let check = |count: usize, indexed: bool| {
            let shard = lock(&engine.shards[engine.shard(&hash)]);
            let swarm = &shard.swarms[&hash];
            assert_eq!(swarm.ids.len(), count);
            assert_eq!(swarm.endpoint_index.is_some(), indexed);
            for (n, peer) in peers.iter().enumerate() {
                let endpoint = SocketAddr::new(peer.ip, peer.port);
                let expected = swarm
                    .ids
                    .iter()
                    .copied()
                    .find(|&id| shard.peers[id].as_ref().unwrap().endpoint == endpoint);
                assert_eq!(expected.is_some(), n < count);
                assert_eq!(shard.existing_id(&hash, &endpoint), expected);
            }
            if let Some(index) = &swarm.endpoint_index {
                assert_eq!(index.endpoints.len(), count);
            }
            assert_timer_positions(&shard);
        };

        for peer in &peers[..4] {
            engine.announce(peer, 100).unwrap();
        }
        check(4, false);
        engine.announce(&peers[4], 100).unwrap();
        check(5, true);
        {
            let shard = lock(&engine.shards[engine.shard(&hash)]);
            assert!(shard.swarms[&hash].timers.is_some());
        }
        assert_eq!(
            engine.announce(&request_for(hash, 20_000, false), 101),
            Err(EngineError::SwarmPeerCapacity)
        );
        for (n, peer) in peers.iter().enumerate().skip(3).rev() {
            let mut stopped = peer.clone();
            stopped.event = AnnounceEvent::Stopped;
            engine.announce(&stopped, 101).unwrap();
            check(n, n == 4);
            let expected = if n == 4 {
                5 * PEER_BYTES
                    + SWARM_BYTES
                    + SWARM_TIMER_INDEX_BASE_BYTES
                    + 5 * SWARM_TIMER_INDEX_PEER_BYTES
                    + SWARM_TIMER_INDEX_BUCKET_BYTES
            } else {
                5 * PEER_BYTES + SWARM_BYTES
            };
            assert_eq!(engine.stats().estimated_bytes, expected);
        }
        {
            let shard = lock(&engine.shards[engine.shard(&hash)]);
            assert!(shard.swarms[&hash].timers.is_none());
        }

        let mut refresh = peers[0].clone();
        refresh.numwant = 50;
        assert_eq!(engine.announce(&refresh, 102).unwrap().peers.len(), 2);
        engine.announce(&peers[3], 102).unwrap();
        check(4, false);
        engine.announce(&peers[4], 102).unwrap();
        check(5, true);
        engine.maintenance(6_000, 256);
        let stats = engine.stats();
        assert_eq!(
            (stats.peers, stats.swarms, stats.estimated_bytes),
            (0, 0, 0)
        );
    }

    #[test]
    fn timer_index_charge_scales_with_peer_high_water_and_rolls_back_on_rejection() {
        let make_engine = |memory_budget_bytes| {
            SwarmEngine::new(EngineConfig {
                allow_private_ips: true,
                max_peers_per_swarm: 8,
                memory_budget_bytes,
                ..EngineConfig::default()
            })
        };
        let peers: [AnnounceRequest; 6] =
            std::array::from_fn(|n| request_for([54; 20], 13_000 + n as u16, false));

        let six_peer_index_bytes = 6 * PEER_BYTES
            + SWARM_BYTES
            + SWARM_TIMER_INDEX_BASE_BYTES
            + 6 * SWARM_TIMER_INDEX_PEER_BYTES
            + SWARM_TIMER_INDEX_BUCKET_BYTES;
        let engine = make_engine(six_peer_index_bytes + PEER_BYTES);
        for peer in &peers[..5] {
            engine.announce(peer, 100).unwrap();
        }
        assert_eq!(
            engine.stats().estimated_bytes,
            5 * PEER_BYTES
                + SWARM_BYTES
                + SWARM_TIMER_INDEX_BASE_BYTES
                + 5 * SWARM_TIMER_INDEX_PEER_BYTES
                + SWARM_TIMER_INDEX_BUCKET_BYTES
        );
        engine.announce(&peers[5], 100).unwrap();
        assert_eq!(
            engine.stats().estimated_bytes,
            6 * PEER_BYTES
                + SWARM_BYTES
                + SWARM_TIMER_INDEX_BASE_BYTES
                + 6 * SWARM_TIMER_INDEX_PEER_BYTES
                + SWARM_TIMER_INDEX_BUCKET_BYTES
        );
        assert_eq!(engine.stats().rejected_memory, 0);
        assert_eq!(
            engine.announce(&request_for([54; 20], 13_006, false), 101),
            Err(EngineError::MemoryBudget)
        );
        assert_eq!(engine.stats().peers, 6);
        assert_eq!(engine.stats().rejected_memory, 1);
        assert_eq!(engine.stats().estimated_bytes, six_peer_index_bytes);

        let engine = make_engine(
            4 * PEER_BYTES
                + SWARM_BYTES
                + SWARM_TIMER_INDEX_BASE_BYTES
                + 5 * SWARM_TIMER_INDEX_PEER_BYTES
                + SWARM_TIMER_INDEX_BUCKET_BYTES
                - 1,
        );
        for peer in &peers[..4] {
            engine.announce(peer, 100).unwrap();
        }
        assert_eq!(
            engine.announce(&peers[4], 100),
            Err(EngineError::MemoryBudget)
        );
        assert_eq!(engine.stats().peers, 4);
        assert_eq!(engine.stats().swarms, 1);
        assert_eq!(engine.stats().rejected_memory, 1);
        assert_eq!(engine.stats().estimated_bytes, 4 * PEER_BYTES + SWARM_BYTES);
    }

    #[test]
    fn timer_deadline_bucket_growth_is_charged_before_refresh() {
        let initial_charge = 5 * PEER_BYTES
            + SWARM_BYTES
            + SWARM_TIMER_INDEX_BASE_BYTES
            + 5 * SWARM_TIMER_INDEX_PEER_BYTES
            + SWARM_TIMER_INDEX_BUCKET_BYTES;
        let peers: [AnnounceRequest; 5] =
            std::array::from_fn(|n| request_for([55; 20], 14_000 + n as u16, false));
        let make_engine = |memory_budget_bytes| {
            SwarmEngine::new(EngineConfig {
                allow_private_ips: true,
                max_peers_per_swarm: 8,
                memory_budget_bytes,
                ..EngineConfig::default()
            })
        };

        let engine = make_engine(initial_charge + SWARM_TIMER_INDEX_BUCKET_BYTES - 1);
        for peer in &peers {
            engine.announce(peer, 100).unwrap();
        }
        assert_eq!(engine.stats().estimated_bytes, initial_charge);
        assert_eq!(
            engine.announce(&peers[0], 101),
            Err(EngineError::MemoryBudget)
        );
        assert_eq!(engine.stats().estimated_bytes, initial_charge);
        assert_eq!(engine.stats().rejected_memory, 1);

        let engine = make_engine(initial_charge + SWARM_TIMER_INDEX_BUCKET_BYTES);
        for peer in &peers {
            engine.announce(peer, 100).unwrap();
        }
        engine.announce(&peers[0], 101).unwrap();
        assert_eq!(
            engine.stats().estimated_bytes,
            initial_charge + SWARM_TIMER_INDEX_BUCKET_BYTES
        );
        let shard = lock(&engine.shards[engine.shard(&[55; 20])]);
        assert_eq!(shard.swarms[&[55; 20]].timers.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn demoted_small_swarm_scans_mixed_deadlines_after_timer_index_removal() {
        let engine = SwarmEngine::new(EngineConfig {
            allow_private_ips: true,
            normal_ttl_secs: 1_000,
            cold_seed_ttl_secs: 2_000,
            ..EngineConfig::default()
        });
        let hash = [52; 20];
        let peers: [AnnounceRequest; 5] =
            std::array::from_fn(|n| request_for(hash, 11_000 + n as u16, false));

        for peer in &peers {
            engine.announce(peer, 0).unwrap();
        }
        {
            let shard = lock(&engine.shards[engine.shard(&hash)]);
            assert!(shard.swarms[&hash].timers.is_some());
            assert_timer_positions(&shard);
        }

        // Leave four peers in the indexed representation, then cross the
        // demotion watermark. Refreshing one survivor gives the inline scan
        // three distinct deadlines to choose from.
        for peer in [&peers[4], &peers[3]] {
            let mut stopped = peer.clone();
            stopped.event = AnnounceEvent::Stopped;
            engine.announce(&stopped, 10).unwrap();
        }
        engine.announce(&peers[0], 50).unwrap();
        {
            let shard = lock(&engine.shards[engine.shard(&hash)]);
            let swarm = &shard.swarms[&hash];
            assert_eq!(swarm.ids.len(), 3);
            assert!(swarm.ids.is_inline());
            assert!(swarm.timers.is_none());
            assert_timer_positions(&shard);
        }

        let shard_id = engine.shard(&hash);
        {
            let mut shard = lock(&engine.shards[shard_id]);
            let (complete, removed) =
                shard.expire_swarm(&hash, 1_000, 2, &engine.cfg, &engine.counts);
            assert!(complete);
            assert_eq!(removed, 2);
            assert_eq!(shard.swarms[&hash].ids.len(), 1);
            assert_eq!(
                shard.swarms[&hash].first_deadline(&shard.peers),
                Some(1_050)
            );
            assert_timer_positions(&shard);
        }
        assert_eq!(engine.stats().peers, 1);

        {
            let mut shard = lock(&engine.shards[shard_id]);
            let (complete, removed) =
                shard.expire_swarm(&hash, 1_050, 2, &engine.cfg, &engine.counts);
            assert!(complete);
            assert_eq!(removed, 1);
            assert!(!shard.swarms.contains_key(&hash));
            assert_timer_positions(&shard);
        }
        let stats = engine.stats();
        assert_eq!(
            (stats.peers, stats.swarms, stats.estimated_bytes),
            (0, 0, 0)
        );
        assert_eq!(stats.expired, 3);
    }

    #[test]
    fn seed_ttl_changes_at_four_peer_boundary_without_resurrecting_due_seed() {
        let engine = SwarmEngine::new(EngineConfig {
            allow_private_ips: true,
            normal_ttl_secs: 1_000,
            cold_seed_ttl_secs: 2_000,
            ..EngineConfig::default()
        });
        let hash = [53; 20];
        let seed = request_for(hash, 12_001, true);
        let peers: [AnnounceRequest; 4] =
            std::array::from_fn(|n| request_for(hash, 12_002 + n as u16, false));
        engine.announce(&seed, 0).unwrap();
        engine.announce(&peers[0], 10).unwrap();
        engine.announce(&peers[1], 20).unwrap();
        {
            let shard = lock(&engine.shards[engine.shard(&hash)]);
            let id = shard
                .existing_id(&hash, &SocketAddr::new(seed.ip, seed.port))
                .unwrap();
            assert_eq!(shard.peers[id].as_ref().unwrap().deadline, 2_000);
        }
        // At three peers, the seed is rare and keeps its cold deadline. The
        // fourth registration makes it regular and shortens that deadline.
        engine.announce(&peers[2], 200).unwrap();
        {
            let shard = lock(&engine.shards[engine.shard(&hash)]);
            let id = shard
                .existing_id(&hash, &SocketAddr::new(seed.ip, seed.port))
                .unwrap();
            assert_eq!(shard.peers[id].as_ref().unwrap().deadline, 1_000);
            assert!(shard.swarms[&hash].timers.is_none());
            assert_timer_positions(&shard);
        }
        engine.announce(&peers[3], 300).unwrap();
        {
            let shard = lock(&engine.shards[engine.shard(&hash)]);
            assert!(shard.swarms[&hash].timers.is_some());
            assert_timer_positions(&shard);
        }

        // A maintenance budget can leave an already-due seed in a live swarm.
        // Removing two peers crosses the 4-to-3 boundary; the cold
        // TTL must not revive the seed.
        let shard_id = engine.shard(&hash);
        {
            let mut shard = lock(&engine.shards[shard_id]);
            let first = shard
                .existing_id(&hash, &SocketAddr::new(peers[0].ip, peers[0].port))
                .unwrap();
            shard.remove(first, 1_050, &engine.cfg, &engine.counts);
            let second = shard
                .existing_id(&hash, &SocketAddr::new(peers[1].ip, peers[1].port))
                .unwrap();
            shard.remove(second, 1_050, &engine.cfg, &engine.counts);
            let swarm = &shard.swarms[&hash];
            assert_eq!(swarm.ids.len(), 3);
            assert!(swarm.timers.is_none());
            let seed_id = shard
                .existing_id(&hash, &SocketAddr::new(seed.ip, seed.port))
                .unwrap();
            assert_eq!(shard.peers[seed_id].as_ref().unwrap().deadline, 1_000);
            assert_eq!(swarm.first_deadline(&shard.peers), Some(1_000));
            assert_timer_positions(&shard);

            let (complete, removed) =
                shard.expire_swarm(&hash, 1_050, 1, &engine.cfg, &engine.counts);
            assert!(complete);
            assert_eq!(removed, 1);
            assert!(
                shard
                    .existing_id(&hash, &SocketAddr::new(seed.ip, seed.port))
                    .is_none()
            );
            assert_eq!(shard.swarms[&hash].ids.len(), 2);
            assert_timer_positions(&shard);
        }
        assert_eq!(engine.stats().peers, 2);
        assert_eq!(engine.stats().expired, 1);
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
            let shard = lock(&engine.shards[target]);
            let swarm = shard.swarms.get(hash).expect("anchor retained");
            assert_eq!(swarm.ids.len(), 1);
            assert!(swarm.ids.is_inline());
            assert!(swarm.endpoint_index.is_none());
        }

        let stats = engine.stats();
        assert_eq!(stats.peers, SWARMS);
        assert_eq!(stats.swarms, SWARMS);
        assert_eq!(
            stats.estimated_bytes,
            (PEERS_PER_SWARM + SWARMS - 1) * PEER_BYTES + SWARMS * SWARM_BYTES
        );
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
            assert!(shard.existing_id(hash, &endpoint).is_some());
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
        {
            let shard = lock(&engine.shards[engine.shard(&hash)]);
            let swarm = &shard.swarms[&hash];
            let index = swarm.endpoint_index.as_ref().expect("indexed swarm");
            assert_eq!(swarm.ids.len(), WORKERS);
            assert_eq!(index.endpoints.len(), WORKERS);
            let timers = swarm.timers.as_ref().expect("large swarm timer index");
            assert_eq!(timers.len(), WORKERS);
            assert!(swarm.ids.capacity() <= WORKERS * 4);
            assert!(index.capacity_high_water <= WORKERS * 4);
            for (position, id) in swarm.ids.iter().enumerate() {
                let peer = shard.peers[*id].as_ref().unwrap();
                assert_eq!(peer.swarm_pos, position);
                assert_eq!(index.endpoints.get(&peer.endpoint), Some(id));
                assert_eq!(timers[&peer.deadline][peer.swarm_timer_pos], *id);
                assert_eq!(shard.wheel[&peer.deadline][peer.wheel_pos], *id);
            }
        }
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
}
