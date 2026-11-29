//! Diagnostics: which draws and dispatches bind one watched unordered-access view through a descriptor table, and
//! whether their shaders store to unordered-access views at all.
//!
//! The title-specific side (`victory-rhi`) says where the watched view's descriptor lies: [`watch`] takes a function
//! returning its handle (a CPU address in a descriptor heap, 0 while it does not exist yet). At each bind the table
//! entries a shader uses as UAVs are compared with that record's first 16 bytes; a hit is counted by whether the
//! stage's translation stores to UAVs (`stores`), and the pipeline is named. A UAV that is bound to stages that never
//! store is only read through; one bound to storing stages may be written (the translation does not say which UAV a
//! store goes to, so those pipelines are the ones to look at).

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

static SOURCE: OnceLock<fn() -> usize> = OnceLock::new();
static KNOWN: AtomicBool = AtomicBool::new(false);
static RECORD: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
static LOOKS: AtomicU64 = AtomicU64::new(0);
/// Hits: [graphics, compute] x [stage does not store, stage stores].
static HITS: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];
/// Pipelines with a hit, by name: (hits from stages that store, hits from stages that do not).
static PIPELINES: Mutex<BTreeMap<String, (u64, u64)>> = Mutex::new(BTreeMap::new());

/// Watches the UAV whose descriptor `source` locates (its handle, or 0 while it does not exist yet). Once.
pub fn watch(source: fn() -> usize) {
    let _ = SOURCE.set(source);
}

/// Whether a view is watched.
pub(crate) fn on() -> bool {
    SOURCE.get().is_some()
}

/// The watched record's first 16 bytes, once its descriptor exists.
pub(crate) fn record() -> Option<[u32; 4]> {
    if KNOWN.load(Relaxed) {
        return Some(std::array::from_fn(|i| RECORD[i].load(Relaxed)));
    }
    let handle = (SOURCE.get()?)();
    if handle == 0 {
        return None;
    }
    // SAFETY: the handle is a live descriptor slot in title memory (32 bytes), as the source says.
    let words = unsafe { (handle as *const [u32; 4]).read_unaligned() };
    if words == [0; 4] {
        return None;
    }
    for (i, w) in words.iter().enumerate() {
        RECORD[i].store(*w, Relaxed);
    }
    KNOWN.store(true, Relaxed);
    Some(words)
}

/// A table entry used as a UAV by a stage was looked at.
pub(crate) fn looked() {
    LOOKS.fetch_add(1, Relaxed);
}

/// A stage of pipeline `name` binds the watched view through a table.
pub(crate) fn hit(compute: bool, stores: bool, name: &str) {
    HITS[usize::from(compute)][usize::from(stores)].fetch_add(1, Relaxed);
    let mut p = PIPELINES.lock().unwrap_or_else(|e| e.into_inner());
    if p.len() < 4096 || p.contains_key(name) {
        let e = p.entry(name.to_string()).or_insert((0, 0));
        if stores {
            e.0 += 1;
        } else {
            e.1 += 1;
        }
    }
}

/// The summary line (none while nothing is watched).
pub fn line() -> Option<String> {
    if !on() {
        return None;
    }
    if !KNOWN.load(Relaxed) {
        return Some("watched UAV: its descriptor does not exist yet".into());
    }
    let h = |c: usize, s: usize| HITS[c][s].load(Relaxed);
    let p = PIPELINES.lock().unwrap_or_else(|e| e.into_inner());
    let storing: Vec<(&String, &(u64, u64))> = p.iter().filter(|(_, n)| n.0 > 0).collect();
    let mut top = storing.clone();
    top.sort_by(|a, b| b.1.0.cmp(&a.1.0));
    let names: Vec<String> = top.iter().take(12).map(|(n, c)| format!("{n} ({})", c.0)).collect();
    Some(format!(
        "watched UAV, since the start: {} UAV table entries looked at; bound by graphics stages {} (storing {}), compute stages {} (storing {}); {} pipelines bind it, {} of them from stages that store{}{}",
        LOOKS.load(Relaxed),
        h(0, 0) + h(0, 1),
        h(0, 1),
        h(1, 0) + h(1, 1),
        h(1, 1),
        p.len(),
        storing.len(),
        if names.is_empty() { "" } else { ": " },
        names.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn hits_are_counted_by_store_and_named() {
        super::hit(true, true, "test compute a");
        super::hit(true, true, "test compute a");
        super::hit(false, false, "test graphics b");
        let p = super::PIPELINES.lock().unwrap();
        assert_eq!(p.get("test compute a"), Some(&(2, 0)));
        assert_eq!(p.get("test graphics b"), Some(&(0, 1)));
    }
}
