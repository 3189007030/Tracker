//! Every retained buffer owns a reservation. Replacements are staged with the
//! old buffer still live, so errors (including later admission failures) unwind
//! the entire peak reservation without modifying any published slots.
use std::ops::{Deref, DerefMut, Index, IndexMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{EngineError, Id, NONE};

#[derive(Default)]
pub(super) struct Memory {
    pub used: AtomicUsize,
    pub slot_floor: AtomicUsize,
    pub peak: AtomicUsize,
    pub paused: AtomicBool,
    pub peer_segments: AtomicUsize,
    pub swarm_segments: AtomicUsize,
    pub released_segments: AtomicUsize,
    pub limit: usize,
}

impl Memory {
    // A normal first page pair plus its wheel needs over 128 KiB. Below
    // that budget use single-slot pages and a short wheel, and retain the
    // legacy per-slot admission floor. Actual allocations (including peak
    // replacements) are always checked independently against the same cap.
    pub fn small(&self) -> bool {
        self.limit < 128 * 1024
    }

    pub fn claim_slots(&self, new_group: bool) -> Result<(), EngineError> {
        if self.small() {
            self.reserve(&self.slot_floor, 512 + if new_group { 400 } else { 0 })?;
        }
        Ok(())
    }

    pub fn release_slots(&self, lost_group: bool) {
        if self.small() {
            self.slot_floor
                .fetch_sub(512 + if lost_group { 400 } else { 0 }, Ordering::AcqRel);
        }
    }

    fn claim(&self, bytes: usize) -> Result<(), EngineError> {
        self.reserve(&self.used, bytes)
    }

    fn reserve(&self, counter: &AtomicUsize, bytes: usize) -> Result<(), EngineError> {
        let previous = counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|&next| next <= self.limit)
            })
            .map_err(|_| EngineError::MemoryBudget)?;
        self.peak.fetch_max(previous + bytes, Ordering::Relaxed);
        Ok(())
    }
}

struct Charge {
    memory: Arc<Memory>,
    bytes: usize,
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.memory.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

// No public push/reserve on the Vec: all growth must go through `allocate`.
// Fields drop in declaration order, returning the charge after deallocation.
pub(super) struct Buffer<T> {
    data: Vec<T>,
    _charge: Option<Charge>,
}

impl<T> Default for Buffer<T> {
    fn default() -> Self {
        Self {
            data: Vec::new(),
            _charge: None,
        }
    }
}

impl<T> Buffer<T> {
    fn cost(capacity: usize) -> Result<usize, EngineError> {
        let bytes = capacity
            .checked_mul(size_of::<T>())
            .ok_or(EngineError::MemoryBudget)?;
        // Allow for rounding, allocator metadata and fragmentation. This is
        // an admission budget for dynamic state, not a process RSS guarantee.
        bytes
            .checked_add(bytes.div_ceil(8))
            .and_then(|n| n.checked_add(64))
            .ok_or(EngineError::MemoryBudget)
    }

    fn allocate(memory: &Arc<Memory>, capacity: usize) -> Result<Self, EngineError> {
        let bytes = Self::cost(capacity)?;
        memory.claim(bytes)?;
        let mut charge = Charge {
            memory: Arc::clone(memory),
            bytes,
        };
        let mut data = Vec::new();
        data.try_reserve_exact(capacity)
            .map_err(|_| EngineError::MemoryBudget)?;
        let actual = Self::cost(data.capacity())?;
        if actual > bytes {
            memory.claim(actual - bytes)?;
            charge.bytes = actual;
        }
        Ok(Self {
            data,
            _charge: Some(charge),
        })
    }
}

impl Buffer<Id> {
    pub fn ids(memory: &Arc<Memory>, count: usize) -> Result<Self, EngineError> {
        let mut buffer = Self::allocate(memory, count)?;
        buffer.data.resize(count, NONE);
        Ok(buffer)
    }
}

impl<T> Deref for Buffer<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.data
    }
}

impl<T> DerefMut for Buffer<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.data
    }
}

pub(super) const SEGMENT: usize = 256;

enum Slot<T> {
    Live(T),
    Free(Id),
}

struct Page<T> {
    slots: Buffer<Slot<T>>,
    first: Id,
    live: u32,
    prev: Id,
    next: Id,
}

pub(super) struct Growth<T> {
    directory: Option<Buffer<Page<T>>>,
    slots: Buffer<Slot<T>>,
}

// Non-full pages and released directory entries have separate free lists.
// IDs remain valid across directory moves. No ID escapes the shard lock.
pub(super) struct Slab<T> {
    pages: Buffer<Page<T>>,
    partial: Id,
    vacant: Id,
    pub len: usize,
}

impl<T> Default for Slab<T> {
    fn default() -> Self {
        Self {
            pages: Buffer::default(),
            partial: NONE,
            vacant: NONE,
            len: 0,
        }
    }
}

impl<T> Slab<T> {
    pub fn prepare(&self, memory: &Arc<Memory>) -> Result<Option<Growth<T>>, EngineError> {
        if self.partial != NONE {
            return Ok(None);
        }
        let append = self.vacant == NONE;
        if append && self.pages.len() >= NONE as usize / SEGMENT {
            return Err(EngineError::MemoryBudget);
        }
        let directory = if append && self.pages.len() == self.pages.data.capacity() {
            Some(Buffer::allocate(memory, (self.pages.len() * 2).max(1))?)
        } else {
            None
        };
        // ID stride stays fixed even when only offset zero is backed.
        let count = if memory.small() { 1 } else { SEGMENT };
        let mut slots = Buffer::allocate(memory, count)?;
        for i in 1..=count {
            slots
                .data
                .push(Slot::Free(if i == count { NONE } else { i as Id }));
        }
        Ok(Some(Growth { directory, slots }))
    }

    fn unlink(&mut self, page: Id) {
        let entry = &self.pages[page as usize];
        let (prev, next) = (entry.prev, entry.next);
        if prev == NONE {
            self.partial = next;
        } else {
            self.pages[prev as usize].next = next;
        }
        if next != NONE {
            self.pages[next as usize].prev = prev;
        }
    }

    pub fn insert(&mut self, value: T, growth: Option<Growth<T>>, active: &AtomicUsize) -> Id {
        if let Some(growth) = growth {
            if let Some(mut directory) = growth.directory {
                directory.data.append(&mut self.pages.data);
                self.pages = directory;
            }
            let entry = Page {
                slots: growth.slots,
                first: 0,
                live: 0,
                prev: NONE,
                next: NONE,
            };
            if self.vacant == NONE {
                self.partial = self.pages.len() as Id;
                self.pages.data.push(entry);
            } else {
                self.partial = self.vacant;
                self.vacant = self.pages[self.partial as usize].next;
                self.pages[self.partial as usize] = entry;
            }
            active.fetch_add(1, Ordering::Relaxed);
        }
        let page = self.partial;
        let entry = &mut self.pages[page as usize];
        let offset = entry.first;
        let slot = &mut entry.slots[offset as usize];
        let Slot::Free(next) = slot else {
            unreachable!()
        };
        entry.first = *next;
        *slot = Slot::Live(value);
        entry.live += 1;
        if entry.first == NONE {
            self.unlink(page);
        }
        self.len += 1;
        page * SEGMENT as Id + offset
    }

    pub fn remove(&mut self, id: Id, active: &AtomicUsize, memory: &Memory) {
        let page = id / SEGMENT as Id;
        let offset = id % SEGMENT as Id;
        let entry = &mut self.pages[page as usize];
        let was_full = entry.first == NONE;
        entry.slots[offset as usize] = Slot::Free(entry.first);
        entry.first = offset;
        entry.live -= 1;
        self.len -= 1;
        if entry.live == 0 {
            if !was_full {
                self.unlink(page);
            }
            self.pages[page as usize].slots = Buffer::default();
            self.pages[page as usize].next = self.vacant;
            self.vacant = page;
            active.fetch_sub(1, Ordering::Relaxed);
            memory.released_segments.fetch_add(1, Ordering::Relaxed);
            if self.len == 0 {
                *self = Self::default();
            }
        } else if was_full {
            entry.prev = NONE;
            entry.next = self.partial;
            if self.partial != NONE {
                self.pages[self.partial as usize].prev = page;
            }
            self.partial = page;
        }
    }
}

impl<T> Index<Id> for Slab<T> {
    type Output = T;
    fn index(&self, id: Id) -> &T {
        let page = &self.pages[id as usize / SEGMENT];
        let Slot::Live(value) = &page.slots[id as usize % SEGMENT] else {
            unreachable!()
        };
        value
    }
}

impl<T> IndexMut<Id> for Slab<T> {
    fn index_mut(&mut self, id: Id) -> &mut T {
        let page = &mut self.pages[id as usize / SEGMENT];
        let Slot::Live(value) = &mut page.slots[id as usize % SEGMENT] else {
            unreachable!()
        };
        value
    }
}
