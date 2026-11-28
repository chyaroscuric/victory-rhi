//! The log of device calls for shadow mode (`VICTORY_HOOK_<NAME>=check`).
//!
//! While the title's original function runs inside a shadow wrapper, the layer's device methods that create views
//! and samplers (and copy descriptors) append what they were called with to a thread-local log, then do their work
//! as always. Our version of the function appends what it WOULD call to a second log instead of calling the device.
//! [`compare`] says whether the two agree. Outside a scope (the default, and every other thread) a device method
//! costs one relaxed load of [`ANY`].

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
/// Not a device call: the title's descriptor flush `0x4ECC830` was called with `(handle, type in args[0])`.
pub const FLUSH: u16 = 0xF000;

/// True once any shadow hook is installed; the layer's device methods look at this before anything else.
pub static ANY: AtomicBool = AtomicBool::new(false);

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
    let name = match c.slot {
        FLUSH => "flush".to_string(),
        s => format!("device+{s:#x}"),
    };
    let mut s = format!(
        "{name}({:#x}, {:#x}, {:#x}, {:#x}; handle {:#x}",
        c.args[0], c.args[1], c.args[2], c.args[3], c.handle
    );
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
}
