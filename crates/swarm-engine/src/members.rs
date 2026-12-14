//! The common case occupies no per-group allocation. Medium groups use a
//! single ID array. Large groups use one allocation partitioned into four
//! dense sampling pools, an indexed deadline heap and an endpoint table.
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::storage::{Buffer, Memory, Slab};
use super::{EngineError, Id, NONE, Peer, Swarm, index};

pub(super) const INLINE: usize = 4;
pub(super) const MEDIUM: usize = 32;

pub(super) enum Members {
    One(Id),
    Inline([Id; INLINE]),
    Medium(Buffer<Id>),
    Large(Buffer<Id>),
}

impl Default for Members {
    fn default() -> Self {
        Self::Inline([NONE; INLINE])
    }
}

impl Members {
    fn capacity(&self) -> usize {
        match self {
            Self::One(_) | Self::Inline(_) => INLINE,
            Self::Medium(ids) => ids.len(),
            Self::Large(ids) => ids.len() / 7,
        }
    }

    fn allocate(memory: &Arc<Memory>, size: usize) -> Result<Self, EngineError> {
        let cap = size
            .checked_next_power_of_two()
            .ok_or(EngineError::MemoryBudget)?;
        if cap <= INLINE {
            Ok(Self::default())
        } else if cap <= MEDIUM {
            Ok(Self::Medium(Buffer::ids(memory, cap)?))
        } else {
            let words = cap.checked_mul(7).ok_or(EngineError::MemoryBudget)?;
            Ok(Self::Large(Buffer::ids(memory, words)?))
        }
    }

    pub fn all(&self, len: usize) -> &[Id] {
        match self {
            Self::One(id) => std::slice::from_ref(id),
            Self::Inline(ids) => &ids[..len],
            Self::Medium(ids) => &ids[..len],
            Self::Large(ids) => {
                let start = self.capacity() * 4;
                &ids[start..start + len]
            }
        }
    }

    fn add(&mut self, peers: &mut Slab<Peer>, counts: &mut [u32; 4], len: usize, id: Id) {
        let pool = peers[id].pool();
        let cap = self.capacity();
        match self {
            Self::One(first) => *self = Self::Inline([*first, id, NONE, NONE]),
            Self::Inline(_) if len == 0 => *self = Self::One(id),
            Self::Inline(ids) => ids[len] = id,
            Self::Medium(ids) => ids[len] = id,
            Self::Large(ids) => {
                let pos = counts[pool];
                ids[pool * cap + pos as usize] = id;
                peers[id].pos = pos;
                index::add(&mut ids[5 * cap..], peers[id].key, id);
                let heap = &mut ids[4 * cap..5 * cap];
                heap[len] = id;
                repair(&mut heap[..=len], peers, len);
            }
        }
        counts[pool] += 1;
    }
}

// One changed key (or the last element moved into a hole). Record both
// sides of each move so arbitrary removal and refresh need no heap search.
fn repair(heap: &mut [Id], peers: &mut Slab<Peer>, mut pos: usize) {
    let id = heap[pos];
    let deadline = peers[id].deadline;
    let bubbles_up = pos > 0 && peers[heap[(pos - 1) / 2]].deadline > deadline;
    if bubbles_up {
        while pos > 0 {
            let parent = (pos - 1) / 2;
            let other = heap[parent];
            if peers[other].deadline <= deadline {
                break;
            }
            heap[pos] = other;
            peers[other].heap = pos as Id;
            pos = parent;
        }
    } else {
        while pos < heap.len() / 2 {
            let mut child = pos * 2 + 1;
            if child + 1 < heap.len()
                && peers[heap[child + 1]].deadline < peers[heap[child]].deadline
            {
                child += 1;
            }
            let other = heap[child];
            if peers[other].deadline >= deadline {
                break;
            }
            heap[pos] = other;
            peers[other].heap = pos as Id;
            pos = child;
        }
    }
    heap[pos] = id;
    peers[id].heap = pos as Id;
}

fn remove_pool(ids: &mut [Id], peers: &mut Slab<Peer>, counts: &mut [u32; 4], id: Id) {
    let pool = peers[id].pool();
    counts[pool] -= 1;
    let start = pool * (ids.len() / 7);
    let pos = peers[id].pos;
    let last = ids[start + counts[pool] as usize];
    ids[start + pos as usize] = last;
    peers[last].pos = pos;
}

impl Swarm {
    pub fn find(&self, peers: &Slab<Peer>, endpoint: SocketAddr, key: u32) -> Option<Id> {
        let matches = |id: Id| peers[id].endpoint == endpoint;
        match &self.members {
            Members::Large(ids) => index::find(&ids[5 * self.members.capacity()..], key, matches),
            other => other
                .all(self.len())
                .iter()
                .copied()
                .find(|&id| matches(id)),
        }
    }

    pub fn earliest(&self, peers: &Slab<Peer>) -> Id {
        let ids = self.members.all(self.len());
        if matches!(self.members, Members::Large(_)) {
            ids[0]
        } else {
            *ids.iter()
                .min_by_key(|&&id| peers[id].deadline)
                .expect("nonempty swarm")
        }
    }

    pub fn prepare(&self, memory: &Arc<Memory>) -> Result<Option<Members>, EngineError> {
        if self.len() < self.members.capacity() {
            return Ok(None);
        }
        Members::allocate(memory, self.len() + 1).map(Some)
    }

    fn rebuild(&mut self, peers: &mut Slab<Peer>, mut new: Members) {
        let mut counts = [0; 4];
        for (pos, &id) in self.members.all(self.len()).iter().enumerate() {
            new.add(peers, &mut counts, pos, id);
        }
        debug_assert_eq!(counts, self.counts);
        self.members = new;
    }

    pub fn push(&mut self, peers: &mut Slab<Peer>, id: Id, growth: Option<Members>) {
        if let Some(new) = growth {
            self.rebuild(peers, new);
        }
        let len = self.len();
        self.members.add(peers, &mut self.counts, len, id);
    }

    pub fn refresh(&mut self, peers: &mut Slab<Peer>, id: Id, seed: bool, deadline: u64) {
        let len = self.len();
        let cap = self.members.capacity();
        if seed != peers[id].seed {
            if let Members::Large(ids) = &mut self.members {
                remove_pool(ids, peers, &mut self.counts, id);
                peers[id].seed = seed;
                let pool = peers[id].pool();
                let pos = self.counts[pool];
                ids[pool * cap + pos as usize] = id;
                peers[id].pos = pos;
            } else {
                self.counts[peers[id].pool()] -= 1;
                peers[id].seed = seed;
            }
            self.counts[peers[id].pool()] += 1;
        }
        if peers[id].deadline != deadline {
            peers[id].deadline = deadline;
            if let Members::Large(ids) = &mut self.members {
                let pos = peers[id].heap as usize;
                repair(&mut ids[4 * cap..4 * cap + len], peers, pos);
            }
        }
    }

    pub fn erase(&mut self, peers: &mut Slab<Peer>, id: Id, memory: &Arc<Memory>) {
        let last = self.len() - 1;
        let cap = self.members.capacity();
        if let Members::Large(ids) = &mut self.members {
            index::remove(&mut ids[5 * cap..], id, |other| peers[other].key);
            remove_pool(ids, peers, &mut self.counts, id);
            let pos = peers[id].heap as usize;
            if pos != last {
                let heap = &mut ids[4 * cap..5 * cap];
                heap[pos] = heap[last];
                repair(&mut heap[..last], peers, pos);
            }
        } else if last == 0 {
            self.members = Members::default();
            self.counts[peers[id].pool()] -= 1;
        } else {
            let ids: &mut [Id] = match &mut self.members {
                Members::One(_) => unreachable!(),
                Members::Inline(ids) => ids,
                Members::Medium(ids) => ids,
                Members::Large(_) => unreachable!(),
            };
            let singleton = {
                let pos = ids[..=last].iter().position(|&v| v == id).expect("member");
                ids[pos] = ids[last];
                (last == 1).then_some(ids[0])
            };
            if let Some(first) = singleton {
                self.members = Members::One(first);
            }
            self.counts[peers[id].pool()] -= 1;
        }
        // Returning inline never requires headroom. Other shrinks may be
        // skipped when the peak reservation fails, even on stop/expiry.
        if last <= INLINE && cap > INLINE {
            self.rebuild(peers, Members::default());
        } else if ((cap > 32 && last <= 32) || last <= cap / 4)
            && last > INLINE
            && !memory.paused.load(Ordering::Acquire)
            && let Ok(new) = Members::allocate(memory, last)
        {
            self.rebuild(peers, new);
        }
    }
}
