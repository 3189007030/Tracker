//! One wheel link per nonempty swarm. Each slot is ordered by *absolute*
//! deadline, so different revolutions and backwards clock jumps are safe.
//! A tournament over slot heads finds the next due group without walking
//! empty seconds. Large groups maintain their own indexed peer min-heap.
use std::sync::Arc;

use super::storage::{Buffer, Memory, Slab};
use super::{EngineError, Id, NONE, Swarm};

const SLOTS: usize = 8192;

pub(super) struct Link {
    pub deadline: u64,
    prev: Id,
    next: Id,
    linked: bool,
}

impl Default for Link {
    fn default() -> Self {
        Self {
            deadline: 0,
            prev: NONE,
            next: NONE,
            linked: false,
        }
    }
}

#[derive(Default)]
pub(super) struct Wheel {
    // [1, SLOTS) internal winners, [SLOTS, 2*SLOTS) heads, then tails.
    tree: Buffer<Id>,
}

impl Wheel {
    pub fn new(memory: &Arc<Memory>) -> Result<Self, EngineError> {
        let slots = if memory.small() { 4 } else { SLOTS };
        Ok(Self {
            tree: Buffer::ids(memory, slots * 3)?,
        })
    }

    pub fn due(&self, groups: &Slab<Swarm>, now: u64) -> Option<Id> {
        let id = *self.tree.get(1)?;
        (id != NONE && groups[id].timer.deadline <= now).then_some(id)
    }

    fn head(&mut self, groups: &Slab<Swarm>, mut slot: usize, id: Id) {
        self.tree[slot] = id;
        while slot > 1 {
            slot /= 2;
            let a = self.tree[slot * 2];
            let b = self.tree[slot * 2 + 1];
            let winner = if b == NONE
                || (a != NONE && groups[a].timer.deadline <= groups[b].timer.deadline)
            {
                a
            } else {
                b
            };
            if self.tree[slot] == winner {
                break;
            }
            self.tree[slot] = winner;
        }
    }

    pub fn unlink(&mut self, groups: &mut Slab<Swarm>, id: Id) {
        let link = &groups[id].timer;
        if !link.linked {
            return;
        }
        let slots = self.tree.len() / 3;
        let slot = slots + link.deadline as usize % slots;
        let (prev, next) = (link.prev, link.next);
        if prev == NONE {
            self.head(groups, slot, next);
        } else {
            groups[prev].timer.next = next;
        }
        if next == NONE {
            self.tree[slot + slots] = prev;
        } else {
            groups[next].timer.prev = prev;
        }
        groups[id].timer.linked = false;
    }

    pub fn schedule(&mut self, groups: &mut Slab<Swarm>, id: Id, deadline: u64) {
        if groups[id].timer.linked && groups[id].timer.deadline == deadline {
            return;
        }
        self.unlink(groups, id);
        let slots = self.tree.len() / 3;
        let slot = slots + deadline as usize % slots;
        let mut prev = self.tree[slot + slots];
        let mut next = NONE;
        if prev != NONE && groups[self.tree[slot]].timer.deadline >= deadline {
            prev = NONE;
            next = self.tree[slot];
        } else {
            while prev != NONE && groups[prev].timer.deadline > deadline {
                next = prev;
                prev = groups[prev].timer.prev;
            }
        }
        groups[id].timer = Link {
            deadline,
            prev,
            next,
            linked: true,
        };
        if prev == NONE {
            self.head(groups, slot, id);
        } else {
            groups[prev].timer.next = id;
        }
        if next == NONE {
            self.tree[slot + slots] = id;
        } else {
            groups[next].timer.prev = id;
        }
    }
}
