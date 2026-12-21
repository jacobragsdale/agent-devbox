//! Tree listings by `(repository, commit)`, shared by the hosts that pay per read.
//!
//! A commit never changes, so its listing never goes stale. Reading a whole commit then
//! costs one listing plus one blob read per file instead of a listing per file. The cache
//! is bounded by the number of tree entries it holds and drops the least recently used
//! commit first.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::host::TreeEntry;

/// Room for about thirty saves at the 600-file limit.
pub(crate) const MAX_CACHED_TREE_ENTRIES: usize = 20_000;

/// A commit's blobs, sorted by path.
pub(crate) type Tree = Arc<[TreeEntry]>;

struct Slot {
    tree: Tree,
    used: u64,
}

#[derive(Default)]
struct State {
    slots: HashMap<(u64, String), Slot>,
    entries: usize,
    clock: u64,
}

pub(crate) struct TreeCache {
    max_entries: usize,
    state: Mutex<State>,
}

impl TreeCache {
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn get(&self, repo_id: u64, commit: &str) -> Option<Tree> {
        let mut state = self.lock();
        state.clock += 1;
        let now = state.clock;
        let slot = state.slots.get_mut(&(repo_id, commit.to_string()))?;
        slot.used = now;
        Some(slot.tree.clone())
    }

    /// Stores a listing, which must be sorted by path. A listing larger than the whole
    /// cache is not kept.
    pub(crate) fn insert(&self, repo_id: u64, commit: &str, tree: Tree) {
        if tree.len() > self.max_entries {
            return;
        }
        let mut state = self.lock();
        let key = (repo_id, commit.to_string());
        if let Some(old) = state.slots.remove(&key) {
            state.entries -= old.tree.len();
        }
        while state.entries + tree.len() > self.max_entries {
            let Some(oldest) = state
                .slots
                .iter()
                .min_by_key(|(_, slot)| slot.used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(slot) = state.slots.remove(&oldest) {
                state.entries -= slot.tree.len();
            }
        }
        state.clock += 1;
        let used = state.clock;
        state.entries += tree.len();
        state.slots.insert(key, Slot { tree, used });
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> (usize, usize) {
        let state = self.lock();
        (state.slots.len(), state.entries)
    }
}

/// Sorts entries by path, the order [`find`] searches in.
pub(crate) fn sorted(mut entries: Vec<TreeEntry>) -> Tree {
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries.into()
}

/// The entry at `path` in a listing sorted by path.
pub(crate) fn find<'a>(tree: &'a [TreeEntry], path: &str) -> Option<&'a TreeEntry> {
    tree.binary_search_by(|e| e.path.as_str().cmp(path))
        .ok()
        .map(|i| &tree[i])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(paths: &[&str]) -> Tree {
        sorted(
            paths
                .iter()
                .map(|p| TreeEntry {
                    path: (*p).into(),
                    executable: false,
                    blob_id: "0".repeat(40),
                    size: 0,
                })
                .collect(),
        )
    }

    #[test]
    fn the_cache_stays_within_its_entry_bound_and_drops_the_least_recently_used() {
        let cache = TreeCache::new(5);
        cache.insert(1, "a", tree(&["x", "y"]));
        cache.insert(1, "b", tree(&["x", "y"]));
        assert!(cache.get(1, "a").is_some());
        // Five entries are full; two more evict `b`, the least recently used.
        cache.insert(2, "a", tree(&["z", "w"]));
        assert_eq!(cache.len(), (2, 4));
        assert!(cache.get(1, "b").is_none());
        assert!(cache.get(1, "a").is_some());
        assert!(cache.get(2, "a").is_some());
        // The repository is part of the key.
        assert!(cache.get(3, "a").is_none());
        // Re-inserting the same commit does not count it twice.
        cache.insert(2, "a", tree(&["z", "w"]));
        assert_eq!(cache.len(), (2, 4));
        // A listing larger than the cache is never kept and evicts nothing.
        cache.insert(4, "big", tree(&["1", "2", "3", "4", "5", "6"]));
        assert_eq!(cache.len(), (2, 4));
    }

    #[test]
    fn find_searches_a_sorted_listing() {
        let t = tree(&["src/b.ts", "README.md", "src/a.ts", "src/a/x.ts"]);
        assert_eq!(
            find(&t, "src/a.ts").map(|e| e.path.as_str()),
            Some("src/a.ts")
        );
        assert_eq!(
            find(&t, "README.md").map(|e| e.path.as_str()),
            Some("README.md")
        );
        assert!(find(&t, "src").is_none());
        assert!(find(&t, "src/c.ts").is_none());
    }
}
