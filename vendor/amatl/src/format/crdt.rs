//! CRDT building blocks of the scene format: item ids, last-writer-wins registers and the
//! sequences whose items name their left and right neighbors.

use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct CrdtId(pub u8, pub u64);

impl std::fmt::Display for CrdtId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.0, self.1)
    }
}

/// Item id meaning "no neighbor" on the left/right of a CRDT sequence item.
pub const END_MARKER: CrdtId = CrdtId(0, 0);
/// Root group of the scene tree; its children are the layers.
pub const ROOT_ID: CrdtId = CrdtId(0, 1);

/// Last-writer-wins register.
#[derive(Debug, Clone, PartialEq)]
pub struct Lww<T> {
    pub timestamp: CrdtId,
    pub value: T,
}

/// One entry of a CRDT sequence (group children or text characters).
#[derive(Debug, Clone, PartialEq)]
pub struct Item<V> {
    pub id: CrdtId,
    pub left: CrdtId,
    pub right: CrdtId,
    pub deleted_length: u32,
    pub value: Option<V>,
}

/// Order a CRDT sequence: each item sits between its `left` and `right` neighbors.
/// Items that are unordered relative to each other come out sorted by id.
///
/// Kahn's algorithm a layer at a time: each layer is every item whose neighbors before it
/// are all out, in id order. Linear in the items (plus the sorting of each layer), where
/// rescanning every remaining item per layer is quadratic: a page's erased strokes form one
/// long chain, thousands of layers deep.
pub fn toposort<V>(items: &[Item<V>]) -> Vec<CrdtId> {
    let index: HashMap<CrdtId, usize> = items.iter().enumerate().map(|(i, it)| (it.id, i)).collect();
    // Edges (before, after) between items of the sequence, each once
    let mut edges: HashSet<(usize, usize)> = HashSet::new();
    for it in items {
        // The same id appearing twice is one item, as in the map this replaced
        let i = index[&it.id];
        if let Some(&l) = index.get(&it.left) {
            edges.insert((l, i));
        }
        if let Some(&r) = index.get(&it.right) {
            edges.insert((i, r));
        }
    }
    let mut after: Vec<Vec<usize>> = vec![Vec::new(); items.len()];
    let mut waiting = vec![0usize; items.len()];
    for &(b, a) in &edges {
        if b != a {
            after[b].push(a);
            waiting[a] += 1;
        } else {
            // An item after itself never becomes ready, as before
            waiting[a] += 1;
        }
    }
    let live: Vec<usize> = index.values().copied().collect();
    let mut layer: Vec<usize> = live.iter().copied().filter(|&i| waiting[i] == 0).collect();
    let mut out = Vec::with_capacity(live.len());
    let mut done = vec![false; items.len()];
    while !layer.is_empty() {
        layer.sort_unstable_by_key(|&i| items[i].id);
        let mut next = Vec::new();
        for &i in &layer {
            done[i] = true;
            for &a in &after[i] {
                waiting[a] -= 1;
                if waiting[a] == 0 {
                    next.push(a);
                }
            }
        }
        out.extend(layer.iter().map(|&i| items[i].id));
        layer = next;
    }
    if out.len() < live.len() {
        // cycle: emit the rest by id rather than lose items
        let mut rest: Vec<CrdtId> = live.iter().filter(|&&i| !done[i]).map(|&i| items[i].id).collect();
        rest.sort_unstable();
        out.extend(rest);
    }
    out
}

#[cfg(test)]
mod toposort_tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The original, rescanning every remaining item per layer.
    fn toposort_rescan<V>(items: &[Item<V>]) -> Vec<CrdtId> {
        let ids: HashSet<CrdtId> = items.iter().map(|i| i.id).collect();
        // deps[x] = set of items that must come before x
        let mut deps: BTreeMap<CrdtId, HashSet<CrdtId>> =
            items.iter().map(|i| (i.id, HashSet::new())).collect();
        for it in items {
            if ids.contains(&it.left) {
                deps.get_mut(&it.id).unwrap().insert(it.left);
            }
            if ids.contains(&it.right) {
                deps.get_mut(&it.right).unwrap().insert(it.id);
            }
        }
        let mut out = Vec::with_capacity(items.len());
        while !deps.is_empty() {
            let ready: Vec<CrdtId> = deps
                .iter()
                .filter(|(_, d)| d.is_empty())
                .map(|(k, _)| *k)
                .collect();
            if ready.is_empty() {
                // cycle: emit the rest by id rather than lose items
                out.extend(deps.keys().copied());
                break;
            }
            for k in &ready {
                deps.remove(k);
            }
            for d in deps.values_mut() {
                for k in &ready {
                    d.remove(k);
                }
            }
            out.extend(ready);
        }
        out
    }
    

    fn item(id: u64, left: u64, right: u64) -> Item<()> {
        Item { id: CrdtId(1, id), left: CrdtId(1, left), right: CrdtId(1, right), deleted_length: 0, value: None }
    }

    #[test]
    fn orders_like_the_rescanning_original() {
        // A small deterministic generator: chains, branches, cycles, duplicates, outside ids
        let mut seed = 0x2545F4914F6CDD1Du64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..2000 {
            let n = 1 + next(40);
            let items: Vec<Item<()>> = (0..n)
                .map(|i| {
                    let id = if round % 7 == 0 && next(5) == 0 { next(n) + 1 } else { i + 1 };
                    item(id, next(n + 3), next(n + 3))
                })
                .collect();
            assert_eq!(toposort(&items), toposort_rescan(&items), "round {round}");
        }
    }

    #[test]
    fn a_long_chain_is_quick() {
        let items: Vec<Item<()>> = (1..=50_000).map(|i| item(i, i - 1, 0)).collect();
        let started = std::time::Instant::now();
        assert_eq!(toposort(&items).len(), 50_000);
        assert!(started.elapsed().as_secs_f64() < 1.0);
    }
}
