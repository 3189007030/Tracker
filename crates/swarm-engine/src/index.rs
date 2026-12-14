//! Power-of-two tables store only slab IDs. Backward-shift deletion keeps
//! lookup bounded by the current cluster even after long churn, without
//! tombstones, allocator traffic or hidden rehashes on an ordinary insert.
use super::{Id, NONE};

pub(super) fn find(table: &[Id], hash: u32, matches: impl Fn(Id) -> bool) -> Option<Id> {
    if table.is_empty() {
        return None;
    }
    let mask = table.len() - 1;
    let mut pos = hash as usize & mask;
    loop {
        let id = table[pos];
        if id == NONE {
            return None;
        }
        if matches(id) {
            return Some(id);
        }
        pos = (pos + 1) & mask;
    }
}

pub(super) fn add(table: &mut [Id], hash: u32, id: Id) {
    let mask = table.len() - 1;
    let mut pos = hash as usize & mask;
    while table[pos] != NONE {
        pos = (pos + 1) & mask;
    }
    table[pos] = id;
}

pub(super) fn remove(table: &mut [Id], id: Id, hash: impl Fn(Id) -> u32) {
    let mask = table.len() - 1;
    let mut hole = hash(id) as usize & mask;
    while table[hole] != id {
        debug_assert_ne!(table[hole], NONE);
        hole = (hole + 1) & mask;
    }
    let mut scan = (hole + 1) & mask;
    while table[scan] != NONE {
        let home = hash(table[scan]) as usize & mask;
        if (hole.wrapping_sub(home) & mask) < (scan.wrapping_sub(home) & mask) {
            table[hole] = table[scan];
            hole = scan;
        }
        scan = (scan + 1) & mask;
    }
    table[hole] = NONE;
}
