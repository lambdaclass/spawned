//! A start's name commit (unified start 3 and 7): the registry is the
//! commit's innermost lock (rank 5). The name is checked and inserted under
//! one write lock, so two starts of one name never both win, and the last
//! check of the commit runs under it too.
//!
//! Shared with the Loom model (`tests/start_commit_loom.rs`), which supplies
//! the synchronization types through `super`. The callbacks record the
//! trace's commit point and build the entry; no user code runs under the
//! lock (a lookup clones the stored `Arc` and runs the value's own `Clone`
//! after releasing it).

use super::sync::RwLock;
use std::collections::hash_map::{Entry, HashMap};

/// Under the registry's write lock: a taken name answers `taken` with its
/// holder; a free one runs `admit` (the commit's last check, still under
/// the lock), then inserts the value `insert` builds. Returns `insert`'s
/// receipt, `taken`'s answer, or `admit`'s refusal. A refusal inserts
/// nothing.
pub(crate) fn commit_name<V, X, T, E>(
    store: &RwLock<HashMap<String, V>>,
    name: &str,
    taken: impl FnOnce(&V) -> T,
    admit: impl FnOnce() -> Result<(), E>,
    insert: impl FnOnce() -> (V, X),
) -> Result<Result<X, T>, E> {
    let mut store = store.write().unwrap_or_else(|p| p.into_inner());
    match store.entry(name.to_string()) {
        Entry::Occupied(holder) => Ok(Err(taken(holder.get()))),
        Entry::Vacant(slot) => {
            admit()?;
            let (value, receipt) = insert();
            slot.insert(value);
            Ok(Ok(receipt))
        }
    }
}
