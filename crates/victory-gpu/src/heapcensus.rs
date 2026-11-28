//! Diagnostics: a census of the process heap (`VICTORY_HEAP_CENSUS=1`).
//!
//! The memory line says the process heap holds ~1.9 GB in 1.1 million blocks
//! (`copystat`'s `OWN`, four size classes) but not whose they are. With the switch
//! on, the counting allocator in `copystat` also keeps here:
//!
//! * live bytes and blocks per power-of-two size class (class `c` holds blocks of
//!   `2^(c-1) < size <= 2^c` bytes);
//! * per subsystem ([`Sub`]): the bytes allocated minus the bytes released *by threads that
//!   were inside that subsystem*. A thread's tag is set by [`scope`] at a few entry points and
//!   restored when the scope ends; a block released by another thread, or outside the
//!   scope it was made in, moves the net to that thread's tag, so the figure is net flow by
//!   tag and not an exact owner (it is exact for the blocks of 1 MiB and more below, and
//!   right in sum);
//! * every live block of 1 MiB or more by address, size and tag (1,024 slots; more are
//!   counted as `lost`), of which the log names the 30 biggest.
//!
//! Nothing here allocates (the allocator calls it), the switch is read once through
//! `GetEnvironmentVariableW` (no heap), and with the switch unset every call is one relaxed
//! load of a byte, then the allocator's own way as before. A summary line is logged with
//! the memory lines (about every 5 s).

use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};

/// Where a thread is when it allocates.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub(crate) enum Sub {
    Other = 0,
    /// The texture queue and its uploads.
    TextureQueue,
    /// Syncing the title's descriptor heaps into views.
    DescriptorSync,
    /// Host copies of title memory (shadow, windows).
    Shadow,
    /// The pipeline library and pipeline making.
    Pipelines,
    /// Recording host lists.
    Lists,
}

const SUBS: usize = 6;
const NAMES: [&str; SUBS] = ["other", "texture queue", "descriptor sync", "shadow/windows", "pipelines", "list recording"];

/// 0: not read yet; 1: off; 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);

#[cold]
fn read_switch() -> bool {
    // Off while it is read, so nothing that allocates here loops.
    STATE.store(1, Relaxed);
    let key: [u16; 20] = {
        let mut k = [0u16; 20];
        for (i, b) in b"VICTORY_HEAP_CENSUS".iter().enumerate() {
            k[i] = *b as u16;
        }
        k
    };
    let mut value = [0u16; 8];
    // SAFETY: a NUL-terminated name and a buffer of the length given.
    let n = unsafe { windows_sys::Win32::System::Environment::GetEnvironmentVariableW(key.as_ptr(), value.as_mut_ptr(), 8) };
    let on = n == 1 && value[0] == b'1' as u16;
    STATE.store(if on { 2 } else { 1 }, Relaxed);
    on
}

#[inline]
pub(crate) fn on() -> bool {
    match STATE.load(Relaxed) {
        2 => true,
        1 => false,
        _ => read_switch(),
    }
}

thread_local! {
    static TAG: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// The thread's tag while it lives; the one before comes back at its drop.
pub(crate) struct Scope(Option<u8>);

#[inline]
pub(crate) fn scope(sub: Sub) -> Scope {
    if !on() {
        return Scope(None);
    }
    Scope(TAG.try_with(|t| t.replace(sub as u8)).ok())
}

impl Drop for Scope {
    #[inline]
    fn drop(&mut self) {
        if let Some(before) = self.0 {
            let _ = TAG.try_with(|t| t.set(before));
        }
    }
}

#[inline]
fn tag() -> usize {
    (TAG.try_with(|t| t.get()).unwrap_or(0) as usize).min(SUBS - 1)
}

const CLASSES: usize = 48;
static CLASS_BYTES: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static CLASS_BLOCKS: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static SUB_BYTES: [AtomicU64; SUBS] = [const { AtomicU64::new(0) }; SUBS];

const SLOTS: usize = 1024;
const BIG: usize = 1 << 20;
const TOMB: usize = 1;
static BIG_AT: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
/// Size in the low 56 bits, tag above.
static BIG_INFO: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static LOST: AtomicU64 = AtomicU64::new(0);

#[inline]
fn class(size: usize) -> usize {
    (usize::BITS - size.saturating_sub(1).leading_zeros()) as usize
}

/// A block of `size` bytes at `at` was made (`made`) or released. Called by the allocator.
#[inline]
pub(crate) fn note(at: *mut u8, size: usize, made: bool) {
    if STATE.load(Relaxed) != 2 {
        if STATE.load(Relaxed) == 1 || !on() {
            return;
        }
    }
    let c = class(size).min(CLASSES - 1);
    let sub = tag();
    if made {
        CLASS_BYTES[c].fetch_add(size as u64, Relaxed);
        CLASS_BLOCKS[c].fetch_add(1, Relaxed);
        SUB_BYTES[sub].fetch_add(size as u64, Relaxed);
    } else {
        CLASS_BYTES[c].fetch_sub(size as u64, Relaxed);
        CLASS_BLOCKS[c].fetch_sub(1, Relaxed);
        SUB_BYTES[sub].fetch_sub(size as u64, Relaxed);
    }
    if size >= BIG {
        let start = (at as usize >> 12).wrapping_mul(0x9E37_79B9) % SLOTS;
        if made {
            for i in 0..SLOTS {
                let s = (start + i) % SLOTS;
                let seen = BIG_AT[s].load(Relaxed);
                if (seen == 0 || seen == TOMB) && BIG_AT[s].compare_exchange(seen, at as usize, Relaxed, Relaxed).is_ok() {
                    BIG_INFO[s].store(size as u64 | (sub as u64) << 56, Relaxed);
                    return;
                }
            }
            LOST.fetch_add(1, Relaxed);
        } else {
            for i in 0..SLOTS {
                let s = (start + i) % SLOTS;
                let seen = BIG_AT[s].load(Relaxed);
                if seen == at as usize {
                    BIG_AT[s].store(TOMB, Relaxed);
                    return;
                }
                if seen == 0 {
                    return;
                }
            }
        }
    }
}

/// The summary line, if the switch is on.
pub(crate) fn log() {
    if !on() {
        return;
    }
    let mb = |v: u64| v as f64 / (1 << 20) as f64;
    let mut classes = String::new();
    let (mut bytes, mut blocks) = (0u64, 0u64);
    for c in 0..CLASSES {
        let (b, n) = (CLASS_BYTES[c].load(Relaxed), CLASS_BLOCKS[c].load(Relaxed));
        bytes = bytes.wrapping_add(b);
        blocks = blocks.wrapping_add(n);
        if n != 0 && n < u64::MAX / 2 {
            let label = if c < 10 { format!("<={}B", 1u64 << c) } else if c < 20 { format!("<={}K", 1u64 << (c - 10)) } else { format!("<={}M", 1u64 << (c - 20)) };
            classes += &format!(" {label}: {n} blocks {:.1} MB;", mb(b));
        }
    }
    let subs: Vec<String> = (0..SUBS).map(|i| format!("{} {:.0} MB", NAMES[i], mb(SUB_BYTES[i].load(Relaxed)) )).collect();
    let mut big: Vec<(u64, usize)> = (0..SLOTS)
        .filter_map(|s| {
            let at = BIG_AT[s].load(Relaxed);
            (at > TOMB).then(|| (BIG_INFO[s].load(Relaxed), at))
        })
        .collect();
    big.sort_unstable_by(|a, b| (b.0 & ((1 << 56) - 1)).cmp(&(a.0 & ((1 << 56) - 1))));
    let total: u64 = big.iter().map(|b| b.0 & ((1 << 56) - 1)).sum();
    let top: Vec<String> = big
        .iter()
        .take(30)
        .map(|(info, at)| format!("{:.1} MB {} @{:#x}", mb(info & ((1 << 56) - 1)), NAMES[((info >> 56) as usize).min(SUBS - 1)], at))
        .collect();
    tracing::info!(
        "heap census (VICTORY_HEAP_CENSUS=1): {:.0} MB in {} blocks live; by size class:{}; net bytes by the thread's subsystem when made or released: {}; {} blocks of 1 MiB and more alive, {:.0} MB ({} not listed); the biggest 30: {}",
        mb(bytes),
        blocks,
        classes,
        subs.join(", "),
        big.len(),
        mb(total),
        LOST.load(Relaxed),
        top.join("; ")
    );
}
