//! The log of device calls for shadow mode (`VICTORY_HOOK_<NAME>=check`).
//!
//! While the title's original function runs inside a shadow wrapper, the layer's device methods that create views
//! and samplers (and copy descriptors) append what they were called with to a thread-local log, then do their work
//! as always. Our version of the function appends what it WOULD call to a second log instead of calling the device.
//! [`compare`] says whether the two agree. Outside a scope (the default, and every other thread) a device method
//! costs one relaxed load of [`ANY`].
//!
//! The layer's command-list methods are logged the same way (`note_list!`, [`note_list_bytes`], [`note_barrier_groups`]):
//! the slot is `LIST_BASE + its offset in the newer table`, the handle is the list, the first four scalar arguments are
//! `args`, and further scalars (as little-endian qwords) followed by the contents the call points at (constants, view
//! arrays, barrier groups with their buffer barriers) are `desc`. [`list_call`] builds a call of that shape for both
//! sides, so a model and the layer cannot disagree about how a call is written down. Also logged: placed UAVs
//! (`0x238`), committed resources (`0x3F8`) and resources at an address (`0x428`) on the device.

use std::cell::RefCell;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Device slots (byte offsets in the device's table) used as the call's name.
pub const CREATE_CBV: u16 = 0x88;
pub const CREATE_SRV: u16 = 0x90;
pub const CREATE_UAV: u16 = 0x98;
pub const CREATE_RTV: u16 = 0xA0;
pub const CREATE_DSV: u16 = 0xA8;
pub const CREATE_SAMPLER: u16 = 0xB0;
pub const COPY_SIMPLE: u16 = 0xC0;
pub const CREATE_SAMPLER_X: u16 = 0x1E8;
pub const PLACED_SRV: u16 = 0x230;
pub const PLACED_UAV: u16 = 0x238;
/// Resource creation (device slots `0x3F8` committed, `0x428` at an address); the arguments and the description bytes
/// (heap properties, then resource description) are logged.
pub const CREATE_COMMITTED3: u16 = 0x3F8;
pub const CREATE_AT_ADDRESS: u16 = 0x428;
/// List calls are named `LIST_BASE + the slot`'s byte offset in the newer layout (the one the title calls through).
pub const LIST_BASE: u16 = 0x2000;
/// Not a device call: the title's descriptor flush `0x4ECC830` was called with `(handle, type in args[0])`.
pub const FLUSH: u16 = 0xF000;

/// True once any shadow hook is installed; the layer's device methods look at this before anything else.
pub static ANY: AtomicBool = AtomicBool::new(false);

/// The command-list slots the layer logs (byte offsets in the newer layout, the one the title calls through; the
/// call's name is `LIST_BASE + offset`).
pub mod ls {
    pub const DRAW: u16 = 0x60;
    pub const DRAW_INDEXED: u16 = 0x68;
    pub const DISPATCH: u16 = 0x70;
    pub const TOPOLOGY: u16 = 0xA0;
    pub const VIEWPORTS: u16 = 0xA8;
    pub const SCISSORS: u16 = 0xB0;
    pub const BLEND_FACTOR: u16 = 0xB8;
    pub const STENCIL_REF: u16 = 0xC0;
    pub const SET_PIPELINE: u16 = 0xC8;
    pub const HEAPS: u16 = 0x100;
    pub const COMPUTE_ROOT_SIGNATURE: u16 = 0x108;
    pub const GRAPHICS_ROOT_SIGNATURE: u16 = 0x110;
    pub const COMPUTE_TABLE: u16 = 0x118;
    pub const GRAPHICS_TABLE: u16 = 0x120;
    pub const COMPUTE_CONSTANT: u16 = 0x128;
    pub const GRAPHICS_CONSTANT: u16 = 0x130;
    pub const COMPUTE_CONSTANTS: u16 = 0x138;
    pub const GRAPHICS_CONSTANTS: u16 = 0x140;
    pub const COMPUTE_CBV: u16 = 0x148;
    pub const GRAPHICS_CBV: u16 = 0x150;
    pub const COMPUTE_SRV: u16 = 0x158;
    pub const GRAPHICS_SRV: u16 = 0x160;
    pub const COMPUTE_UAV: u16 = 0x168;
    pub const GRAPHICS_UAV: u16 = 0x170;
    pub const INDEX_BUFFER: u16 = 0x178;
    pub const VERTEX_BUFFERS: u16 = 0x180;
    pub const TARGETS: u16 = 0x190;
    pub const EXECUTE_INDIRECT: u16 = 0x1E8;
    pub const DEPTH_BOUNDS: u16 = 0x230;
    pub const WRITE32: u16 = 0x238;
    pub const WRITE64: u16 = 0x240;
    pub const WAIT32: u16 = 0x248;
    pub const WAIT64: u16 = 0x250;
    pub const PIXEL_ORDER: u16 = 0x258;
    pub const SHADING_RATE: u16 = 0x3F0;
    pub const DISPATCH_MESH: u16 = 0x408;
    pub const UNKNOWN_470: u16 = 0x470;
    pub const BARRIER_GROUPS: u16 = 0x490;
}

/// Builds a list call: the first four scalar arguments go in `args`, any further ones (as little-endian qwords) and
/// then `blob` (contents the call points at: barrier groups, constants, view arrays) make up `desc`. `this` (the
/// list) is the handle. Both the layer's methods and our models use it, so the two sides agree on the shape.
pub fn list_call(offset: u16, this: u64, scalars: &[u64], blob: &[u8]) -> Call {
    let mut args = [0u64; 4];
    for (a, s) in args.iter_mut().zip(scalars) {
        *a = *s;
    }
    let mut desc: Vec<u8> = scalars.iter().skip(4).flat_map(|s| s.to_le_bytes()).collect();
    desc.extend_from_slice(blob);
    Call::new(LIST_BASE + offset, args, this, (!desc.is_empty()).then_some(&desc[..]))
}

/// Called (through [`note_list!`]) by the layer's list methods: notes the call when a shadow scope is open.
#[cold]
pub fn note_list_slow(offset: u16, this: u64, scalars: &[u64], blob: &[u8]) {
    if active() {
        push(list_call(offset, this, scalars, blob));
    }
}

/// `note_list!(slot, this, scalar arguments...)`: with no shadow installed this is one relaxed load.
#[macro_export]
macro_rules! note_list {
    ($slot:expr, $this:expr $(, $a:expr)* $(,)?) => {
        if $crate::hooks::calllog::ANY.load(::std::sync::atomic::Ordering::Relaxed) {
            $crate::hooks::calllog::note_list_slow($slot, $this as usize as u64, &[$($a as u64),*], &[]);
        }
    };
}

/// Like [`note_list!`] for a call that also points at `len` bytes of contents (`ptr` may be null: nothing is read).
#[inline]
pub fn note_list_bytes(offset: u16, this: u64, scalars: &[u64], ptr: *const u8, len: usize) {
    if ANY.load(Relaxed) && active() {
        // SAFETY: the title passes contents of this size, as the layer's method itself reads them.
        let blob = if ptr.is_null() || len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(ptr, len) } };
        note_list_slow(offset, this, scalars, blob);
    }
}

/// What an enhanced-barrier call `(count, groups)` holds: the 16-byte group headers `{type, count, pointer}` and,
/// for buffer groups (type 2), their 40-byte barriers.
pub fn barrier_blob(count: u32, groups: *const u8) -> Vec<u8> {
    if groups.is_null() {
        return Vec::new();
    }
    // SAFETY: the title passes `count` groups, each with the barriers it names (as the title's own code wrote them).
    barrier_blob_with(&|a, n| unsafe { std::slice::from_raw_parts(a as *const u8, n) }.to_vec(), count, groups as usize)
}

/// [`barrier_blob`] over any reader of memory `(address, length) -> bytes` (the models read through a snapshot).
pub fn barrier_blob_with(read: &dyn Fn(usize, usize) -> Vec<u8>, count: u32, groups: usize) -> Vec<u8> {
    let mut blob = Vec::new();
    if groups == 0 {
        return blob;
    }
    let le = |b: &[u8]| b.iter().rev().fold(0usize, |v, x| v << 8 | usize::from(*x));
    blob.extend_from_slice(&read(groups, count as usize * 16));
    for g in 0..count as usize {
        let kind = le(&read(groups + g * 16, 4));
        let n = le(&read(groups + g * 16 + 4, 4));
        let at = le(&read(groups + g * 16 + 8, 8));
        if kind == 2 && at != 0 && n <= 0x400 {
            blob.extend_from_slice(&read(at, n * 40));
        }
    }
    blob
}

/// The layer's enhanced-barrier method notes its call (only inside a scope, so the contents are read only then).
pub fn note_barrier_groups(this: u64, count: u32, groups: *const u8) {
    if ANY.load(Relaxed) && active() {
        push(list_call(ls::BARRIER_GROUPS, this, &[u64::from(count)], &barrier_blob(count, groups)));
    }
}

/// One call: the slot, up to four scalar arguments, the descriptor handle, and the description's bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub slot: u16,
    pub args: [u64; 4],
    pub handle: u64,
    /// The description the call was given (none: a null pointer).
    pub desc: Option<Vec<u8>>,
    /// Which bytes of `desc` mean something (`0` = either side may differ); none: all of them.
    pub mask: Option<Vec<u8>>,
}

impl Call {
    pub fn new(slot: u16, args: [u64; 4], handle: u64, desc: Option<&[u8]>) -> Call {
        Call { slot, args, handle, desc: desc.map(<[u8]>::to_vec), mask: None }
    }

    /// The same call, with only the bytes of `desc` inside `care` mattering.
    pub fn caring(mut self, care: &[Range<usize>]) -> Call {
        if let Some(d) = &self.desc {
            let mut m = vec![0u8; d.len()];
            for r in care {
                for b in m.iter_mut().take(r.end).skip(r.start) {
                    *b = 0xFF;
                }
            }
            self.mask = Some(m);
        }
        self
    }

    /// The same call with the bytes of `desc` in `ignore` not mattering, on top of what already does not.
    pub fn ignoring(mut self, ignore: &[Range<usize>]) -> Call {
        if let Some(d) = &self.desc {
            let mut m = self.mask.take().unwrap_or_else(|| vec![0xFF; d.len()]);
            for r in ignore {
                for b in m.iter_mut().take(r.end).skip(r.start) {
                    *b = 0;
                }
            }
            self.mask = Some(m);
        }
        self
    }
}

/// A call as one line of text for the mismatch lines (descriptions cut at 72 bytes; `..` marks bytes that do not
/// matter).
pub fn describe(c: &Call) -> String {
    let is_list = (LIST_BASE..FLUSH).contains(&c.slot);
    let name = match c.slot {
        FLUSH => "flush".to_string(),
        s if is_list => format!("list({:#x})+{:#x}", c.handle, s - LIST_BASE),
        s => format!("device+{s:#x}"),
    };
    let handle = if is_list { String::new() } else { format!("; handle {:#x}", c.handle) };
    let mut s = format!("{name}({:#x}, {:#x}, {:#x}, {:#x}{handle}", c.args[0], c.args[1], c.args[2], c.args[3]);
    match &c.desc {
        None => s.push_str("; desc null"),
        Some(d) => {
            s.push_str(&format!("; desc {} bytes ", d.len()));
            for (i, b) in d.iter().take(72).enumerate() {
                if c.mask.as_ref().is_none_or(|m| m[i] != 0) {
                    s.push_str(&format!("{b:02x}"));
                } else {
                    s.push_str("..");
                }
            }
            if d.len() > 72 {
                s.push_str("...");
            }
        }
    }
    s.push(')');
    s
}

/// Do `a` (the original's) and `b` (ours) agree? Bytes either side does not care about are not compared.
pub fn same(a: &Call, b: &Call) -> bool {
    if a.slot != b.slot || a.args != b.args || a.handle != b.handle {
        return false;
    }
    match (&a.desc, &b.desc) {
        (None, None) => true,
        (Some(x), Some(y)) if x.len() == y.len() => (0..x.len()).all(|i| {
            let care = a.mask.as_ref().is_none_or(|m| m[i] != 0) && b.mask.as_ref().is_none_or(|m| m[i] != 0);
            !care || x[i] == y[i]
        }),
        _ => false,
    }
}

/// Compares the original's log with ours; the error names the first difference.
pub fn compare(orig: &[Call], ours: &[Call]) -> Result<(), String> {
    for (i, (a, b)) in orig.iter().zip(ours).enumerate() {
        if !same(a, b) {
            return Err(format!("call {i} differs: original {}, ours {}", describe(a), describe(b)));
        }
    }
    if orig.len() != ours.len() {
        let (who, extra) =
            if orig.len() > ours.len() { ("original", &orig[ours.len()]) } else { ("ours", &ours[orig.len()]) };
        return Err(format!(
            "the original made {} calls, ours {}; first extra ({who}): {}",
            orig.len(),
            ours.len(),
            describe(extra)
        ));
    }
    Ok(())
}

/// The log as one line, for a mismatch report.
pub fn describe_all(log: &[Call]) -> String {
    if log.is_empty() {
        return "(no calls)".to_string();
    }
    log.iter().map(describe).collect::<Vec<_>>().join(" | ")
}

thread_local! {
    static SCOPE: RefCell<Option<Vec<Call>>> = const { RefCell::new(None) };
}

/// Is this thread inside a recording scope (inside a shadow wrapper's original)?
pub fn active() -> bool {
    ANY.load(Relaxed) && SCOPE.try_with(|s| s.borrow().is_some()).unwrap_or(false)
}

/// Runs `f` with this thread's calls recorded; returns its result and the log. Scopes nest: what an inner scope
/// recorded is also appended to the outer one's log, in order.
pub fn scope<R>(f: impl FnOnce() -> R) -> (R, Vec<Call>) {
    let outer = SCOPE.with(|s| s.borrow_mut().replace(Vec::new()));
    let r = f();
    let log = SCOPE.with(|s| {
        let mut slot = s.borrow_mut();
        let mine = slot.take().unwrap_or_default();
        *slot = outer.map(|mut o| {
            o.extend(mine.iter().cloned());
            o
        });
        mine
    });
    (r, log)
}

/// Appends a call to this thread's log, if it has one.
pub fn push(call: Call) {
    let _ = SCOPE.try_with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.push(call);
        }
    });
}

/// Called by the layer's device methods: notes the call when a shadow scope is open on this thread. `desc` may be
/// null; `len` bytes of it are copied.
#[inline]
pub fn note(slot: u16, args: [u64; 4], handle: u64, desc: *const u8, len: usize) {
    if ANY.load(Relaxed) {
        note_slow(slot, args, handle, desc, len);
    }
}

#[cold]
fn note_slow(slot: u16, args: [u64; 4], handle: u64, desc: *const u8, len: usize) {
    if !active() {
        return;
    }
    // SAFETY: the title passes a description of this size or null, as the device method itself reads it.
    let bytes = (!desc.is_null()).then(|| unsafe { std::slice::from_raw_parts(desc, len) });
    push(Call::new(slot, args, handle, bytes));
}

/// Like [`note`] for a call with two descriptions (the placed views): both are copied, one after the other, and
/// `args[3]` is set to the first one's length. Nothing is noted unless both are given (as the device method does).
#[inline]
pub fn note2(slot: u16, args: [u64; 3], handle: u64, a: *const u8, a_len: usize, b: *const u8, b_len: usize) {
    if ANY.load(Relaxed) && active() && !a.is_null() && !b.is_null() {
        // SAFETY: as in `note`.
        let (first, second) = unsafe { (std::slice::from_raw_parts(a, a_len), std::slice::from_raw_parts(b, b_len)) };
        let mut bytes = first.to_vec();
        bytes.extend_from_slice(second);
        push(Call::new(slot, [args[0], args[1], args[2], a_len as u64], handle, Some(&bytes)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(slot: u16, handle: u64, desc: &[u8]) -> Call {
        Call::new(slot, [1, 2, 3, 4], handle, Some(desc))
    }

    #[test]
    fn equal_logs_match() {
        let a = vec![call(CREATE_SRV, 0x10, &[1, 2, 3]), Call::new(FLUSH, [0; 4], 0x10, None)];
        assert!(compare(&a, &a.clone()).is_ok());
        assert!(compare(&[], &[]).is_ok());
    }

    #[test]
    fn differences_are_named() {
        let a = vec![call(CREATE_SRV, 0x10, &[1, 2, 3])];
        let mut b = a.clone();
        b[0].handle = 0x20;
        let e = compare(&a, &b).unwrap_err();
        assert!(e.contains("call 0 differs"), "{e}");
        b[0].handle = 0x10;
        b[0].desc = Some(vec![1, 2, 4]);
        assert!(compare(&a, &b).is_err());
        b[0].desc = None;
        assert!(compare(&a, &b).is_err());
        b[0].desc = Some(vec![1, 2]);
        assert!(compare(&a, &b).is_err(), "lengths differ");
        b[0].desc = Some(vec![1, 2, 3]);
        b[0].slot = CREATE_UAV;
        assert!(compare(&a, &b).is_err());
        b[0].slot = CREATE_SRV;
        b[0].args[1] = 9;
        assert!(compare(&a, &b).is_err());
    }

    #[test]
    fn counts_differ() {
        let a = vec![call(CREATE_SRV, 1, &[1])];
        let b = vec![];
        let e = compare(&a, &b).unwrap_err();
        assert!(e.contains("original made 1 calls, ours 0"), "{e}");
        let e = compare(&b, &a).unwrap_err();
        assert!(e.contains("first extra (ours)"), "{e}");
    }

    #[test]
    fn masked_bytes_do_not_count() {
        let a = call(CREATE_SRV, 1, &[1, 2, 3, 4]);
        let b = call(CREATE_SRV, 1, &[1, 9, 3, 8]);
        assert!(!same(&a, &b));
        let a2 = a.clone().ignoring(&[1..2, 3..4]);
        assert!(same(&a2, &b), "a mask on either side is enough");
        assert!(same(&b, &a2));
        let c = call(CREATE_SRV, 1, &[1, 9, 7, 8]).caring(&[0..1]);
        assert!(same(&a, &c), "caring about the first byte only");
        let d = call(CREATE_SRV, 1, &[2, 9, 7, 8]).caring(&[0..1]);
        assert!(!same(&a, &d));
        assert!(describe(&a2).contains("0102") || describe(&a2).contains("01..03.."));
    }

    #[test]
    fn scope_collects_what_the_device_notes() {
        ANY.store(true, Relaxed);
        // Outside a scope: nothing is kept.
        note(CREATE_SRV, [1, 0, 0, 0], 5, [7u8, 8].as_ptr(), 2);
        let (r, log) = scope(|| {
            assert!(active());
            note(CREATE_SRV, [1, 0, 0, 0], 5, [7u8, 8].as_ptr(), 2);
            note(CREATE_UAV, [2, 3, 0, 0], 6, std::ptr::null(), 0);
            note2(PLACED_SRV, [0; 3], 9, [1u8, 2].as_ptr(), 2, [3u8].as_ptr(), 1);
            42
        });
        assert_eq!(r, 42);
        assert!(!active());
        // nested scopes: the outer one sees the inner one's calls too
        let ((_, inner), outer) = scope(|| {
            note(CREATE_SRV, [1, 0, 0, 0], 1, std::ptr::null(), 0);
            scope(|| note(CREATE_UAV, [2, 0, 0, 0], 2, std::ptr::null(), 0))
        });
        assert_eq!((inner.len(), outer.len()), (1, 2));
        assert_eq!(outer[1].slot, CREATE_UAV);
        assert_eq!(log.len(), 3);
        assert_eq!(log[0], Call::new(CREATE_SRV, [1, 0, 0, 0], 5, Some(&[7, 8])));
        assert_eq!(log[1].desc, None);
        assert_eq!(log[2].desc, Some(vec![1, 2, 3]));
        assert_eq!(log[2].args[3], 2);
    }

    #[test]
    fn list_calls_are_named_and_shaped_alike_on_both_sides() {
        // up to four scalars sit in `args`; more, then the contents, make up `desc`
        let c = list_call(ls::EXECUTE_INDIRECT, 0xAAAA, &[1, 2, 3, 4, 5, 6], &[]);
        assert_eq!((c.slot, c.args, c.handle), (LIST_BASE + 0x1E8, [1, 2, 3, 4], 0xAAAA));
        assert_eq!(c.desc.as_deref(), Some(&[5u8, 0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0][..]));
        let c = list_call(ls::COMPUTE_CONSTANTS, 1, &[7, 2, 0], &[9, 9, 9, 9, 8, 8, 8, 8]);
        assert_eq!(c.args, [7, 2, 0, 0]);
        assert_eq!(c.desc.as_deref(), Some(&[9u8, 9, 9, 9, 8, 8, 8, 8][..]));
        let c = list_call(ls::DISPATCH, 1, &[1, 2, 3], &[]);
        assert_eq!((c.desc, c.args), (None, [1, 2, 3, 0]));
        assert!(describe(&list_call(ls::SET_PIPELINE, 0x10, &[0x20], &[])).starts_with("list(0x10)+0xc8(0x20"));
    }

    #[test]
    fn the_layers_list_methods_note_inside_a_scope_only() {
        ANY.store(true, Relaxed);
        crate::note_list!(ls::DISPATCH, 5usize, 1u32, 2u32, 3u32);
        let (_, log) = scope(|| {
            crate::note_list!(ls::GRAPHICS_TABLE, 0x77usize, 3u32, 0xABCDu64);
            note_list_bytes(ls::GRAPHICS_CONSTANTS, 0x77, &[1, 2, 0], [7u8, 0, 0, 0, 8, 0, 0, 0].as_ptr(), 8);
            note_list_bytes(ls::BLEND_FACTOR, 0x77, &[], std::ptr::null(), 16);
            // a signed argument is sign-extended on both sides alike
            crate::note_list!(ls::DRAW_INDEXED, 0x77usize, 1u32, 1u32, 0u32, -4i32, 0u32);
        });
        assert_eq!(log.len(), 4);
        assert_eq!(log[0], list_call(ls::GRAPHICS_TABLE, 0x77, &[3, 0xABCD], &[]));
        assert_eq!(log[1], list_call(ls::GRAPHICS_CONSTANTS, 0x77, &[1, 2, 0], &[7, 0, 0, 0, 8, 0, 0, 0]));
        assert_eq!(log[2], list_call(ls::BLEND_FACTOR, 0x77, &[], &[]));
        assert_eq!(log[3].args[3], (-4i32) as i64 as u64);
        assert!(compare(&log, &log.clone()).is_ok());
    }

    #[test]
    fn barrier_groups_log_their_buffer_barriers() {
        // two groups: a texture group (type 1, no barriers read) and a buffer group of two 40-byte barriers
        let barriers = [0x5Au8; 80];
        let mut groups = [0u8; 32];
        groups[0..4].copy_from_slice(&1u32.to_le_bytes());
        groups[4..8].copy_from_slice(&3u32.to_le_bytes());
        groups[16..20].copy_from_slice(&2u32.to_le_bytes());
        groups[20..24].copy_from_slice(&2u32.to_le_bytes());
        groups[24..32].copy_from_slice(&(barriers.as_ptr() as usize).to_le_bytes());
        let blob = barrier_blob(2, groups.as_ptr());
        assert_eq!(blob.len(), 32 + 80);
        assert_eq!(&blob[32..], &barriers[..]);
        assert!(barrier_blob(2, std::ptr::null()).is_empty());
        ANY.store(true, Relaxed);
        let (_, log) = scope(|| note_barrier_groups(0x99, 2, groups.as_ptr()));
        assert_eq!(log, vec![list_call(ls::BARRIER_GROUPS, 0x99, &[2], &blob)]);
        // outside a scope nothing is read (a null pointer is never dereferenced)
        note_barrier_groups(0x99, 2, std::ptr::null());
    }
}
