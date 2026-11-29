//! Snapshot shadow: `VICTORY_HOOK_<NAME>=check` for functions that WRITE memory (a caller's buffer, or fields of a
//! context object) and whose write set is known and bounded.
//!
//! The title's function runs for real. Around it the wrapper
//!
//! 1. copies the regions the function may write (`(address, length)` pairs, from the disassembly) before the call,
//! 2. calls the original with the device-call log open (as in `shadow.rs`),
//! 3. hands ours a scratch copy of those regions (the "before" bytes) and an empty log: our model reads its inputs
//!    from the scratch copy and the title's memory, writes what the function would write into the scratch copy, and
//!    says what the function should return,
//! 4. compares the scratch copy with what the original really left in the regions, the result, and the two logs.
//!
//! Ours never writes the title's memory, takes no lock, pops no free list, bumps no ring and advances no counter:
//! where the original does (a ring bump, a node's count), ours only computes what the new value must be and compares.
//! A function whose write set is not bounded by what the wrapper can name before the call is not a candidate.

use victory_gpu::calllog::{self, Call};
use super::shadow::Stats;
use std::fmt::Debug;
use std::sync::atomic::Ordering::Relaxed;

/// What our model says about one call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect<R> {
    /// Ours cannot judge this call (a case the model leaves out): counted as skipped, not as a match.
    Skip,
    /// The function returns nothing that matters (or a `void`): only the regions and the log are compared.
    Written,
    /// The function must return this too.
    Ret(R),
    /// Only the regions are compared: the device and list calls come from a callee the model leaves out.
    WrittenOnly,
}

/// `len` bytes at `addr`. The caller names only memory the original function itself writes or reads.
pub fn read(addr: usize, len: usize) -> Vec<u8> {
    if len == 0 {
        return Vec::new();
    }
    // SAFETY: a region of the title's object or buffer that the title's function accesses at this address.
    unsafe { std::slice::from_raw_parts(addr as *const u8, len) }.to_vec()
}

/// Compares what ours expects in each region with what the original left there; the error names the first
/// difference.
pub fn diff(
    regions: &[(usize, usize)],
    expected: &[Vec<u8>],
    actual: &[Vec<u8>],
) -> Result<(), String> {
    for (i, ((addr, _), (e, a))) in regions.iter().zip(expected.iter().zip(actual)).enumerate() {
        if e == a {
            continue;
        }
        let at = e
            .iter()
            .zip(a)
            .position(|(x, y)| x != y)
            .unwrap_or(e.len().min(a.len()));
        let show = |b: &[u8]| {
            b.iter()
                .take(40)
                .map(|x| format!("{x:02x}"))
                .collect::<String>()
        };
        return Err(format!(
            "region {i} at {addr:#x}: byte +{at:#x} differs: the original left {}, ours expects {}",
            show(a),
            show(e)
        ));
    }
    Ok(())
}

/// Little-endian stores into a scratch region.
pub fn put_u16(buf: &mut [u8], at: usize, v: u16) {
    buf[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
pub fn put_u32(buf: &mut [u8], at: usize, v: u32) {
    buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
pub fn put_u64(buf: &mut [u8], at: usize, v: u64) {
    buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
}
/// Little-endian loads from a scratch region.
pub fn get_u32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(buf[at..at + 4].try_into().unwrap())
}
pub fn get_u64(buf: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(buf[at..at + 8].try_into().unwrap())
}

/// Runs `run` (the title's original, through its trampoline) between the two snapshots of `regions`, runs `model`
/// on a scratch copy, compares, and counts. Returns the original's result. With no regions this is the plain pure
/// check (result and device-call log only).
pub fn shadow_snap<R: Copy + PartialEq + Debug>(
    stats: &Stats,
    regions: &[(usize, usize)],
    run: impl FnOnce() -> R,
    model: impl FnOnce(&mut [Vec<u8>], &mut Vec<Call>) -> Expect<R>,
    inputs: impl FnOnce() -> String,
) -> R {
    stats.calls.fetch_add(1, Relaxed);
    let before: Vec<Vec<u8>> = regions.iter().map(|&(a, n)| read(a, n)).collect();
    let (result, orig_log) = calllog::scope(run);
    let mut scratch = before;
    let mut ours_log = Vec::new();
    let expect = model(&mut scratch, &mut ours_log);
    if expect == Expect::Skip {
        stats.skip();
        return result;
    }
    let after: Vec<Vec<u8>> = regions.iter().map(|&(a, n)| read(a, n)).collect();
    let verdict = (|| {
        if let Expect::Ret(want) = expect {
            if want != result {
                return Err(format!(
                    "the result differs: the original returned {result:x?}, ours {want:x?}"
                ));
            }
        }
        diff(regions, &scratch, &after)?;
        if expect == Expect::WrittenOnly {
            return Ok(());
        }
        calllog::compare(&orig_log, &ours_log)
    })();
    stats.verdict(verdict, inputs, || {
        format!(
            "original log [{}], ours [{}]",
            calllog::describe_all(&orig_log),
            calllog::describe_all(&ours_log)
        )
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A buffer the "original" writes.
    fn buf() -> Vec<u8> {
        (0..32u8).collect()
    }

    #[test]
    fn a_model_that_agrees_is_a_match() {
        let stats = Stats::new("T");
        let mut mem = buf();
        let at = mem.as_mut_ptr() as usize;
        let r = shadow_snap(
            &stats,
            &[(at + 4, 8), (at + 16, 4)],
            || {
                // the original: writes a qword at +4 and a dword at +16, returns 7
                mem[4..12].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
                mem[16..20].copy_from_slice(&9u32.to_le_bytes());
                7u32
            },
            |scratch, _| {
                // ours sees the old bytes, and writes what it expects
                assert_eq!(scratch[0], vec![4, 5, 6, 7, 8, 9, 10, 11]);
                put_u64(&mut scratch[0], 0, 0x1122_3344_5566_7788);
                put_u32(&mut scratch[1], 0, 9);
                Expect::Ret(7)
            },
            String::new,
        );
        assert_eq!(r, 7);
        assert_eq!(
            (
                stats.matches.load(Relaxed),
                stats.mismatches.load(Relaxed),
                stats.calls.load(Relaxed)
            ),
            (1, 0, 1)
        );
    }

    #[test]
    fn ours_never_writes_the_title_memory() {
        let stats = Stats::new("T");
        let mut mem = buf();
        let at = mem.as_mut_ptr() as usize;
        let before = mem.clone();
        // The original writes nothing; ours (wrongly) writes its scratch copy: a mismatch, and the real bytes stay.
        shadow_snap(
            &stats,
            &[(at, 8)],
            || (),
            |s, _| {
                s[0][0] = 0xEE;
                Expect::Written
            },
            String::new,
        );
        assert_eq!(mem, before);
        assert_eq!(stats.mismatches.load(Relaxed), 1);
    }

    #[test]
    fn the_first_difference_is_named() {
        let a = vec![vec![1u8, 2, 3, 4]];
        let mut b = a.clone();
        b[0][2] = 9;
        let e = diff(&[(0x1000, 4)], &a, &b).unwrap_err();
        assert!(
            e.contains("region 0 at 0x1000") && e.contains("+0x2"),
            "{e}"
        );
        assert!(diff(&[(0x1000, 4)], &a, &a).is_ok());
    }

    #[test]
    fn a_wrong_result_or_log_is_a_mismatch_and_skip_is_not_judged() {
        let stats = Stats::new("T");
        shadow_snap(&stats, &[], || 5u8, |_, _| Expect::Ret(6), String::new);
        assert_eq!(stats.mismatches.load(Relaxed), 1);
        // the original made a device call; ours made none
        shadow_snap(
            &stats,
            &[],
            || calllog::push(Call::new(calllog::COPY_SIMPLE, [1, 2, 3, 0], 0, None)),
            |_, _| Expect::Written,
            String::new,
        );
        assert_eq!(stats.mismatches.load(Relaxed), 2);
        // both made it: a match
        shadow_snap(
            &stats,
            &[],
            || calllog::push(Call::new(calllog::COPY_SIMPLE, [1, 2, 3, 0], 0, None)),
            |_, log| {
                log.push(Call::new(calllog::COPY_SIMPLE, [1, 2, 3, 0], 0, None));
                Expect::Written
            },
            String::new,
        );
        assert_eq!(stats.matches.load(Relaxed), 1);
        // skip: counted apart from matches and mismatches, the original's result still comes back
        let r = shadow_snap(&stats, &[], || 3u8, |_, _| Expect::Skip, String::new);
        assert_eq!(
            (r, stats.skipped.load(Relaxed), stats.matches.load(Relaxed)),
            (3, 1, 1)
        );
    }

    #[test]
    fn le_helpers() {
        let mut b = [0u8; 12];
        put_u16(&mut b, 0, 0x0102);
        put_u32(&mut b, 2, 0x0A0B_0C0D);
        put_u64(&mut b, 4, 0x1122_3344_5566_7788);
        assert_eq!(get_u64(&b, 4), 0x1122_3344_5566_7788);
        assert_eq!(get_u32(&b, 4), 0x5566_7788);
        assert_eq!(&b[..2], &[2, 1]);
    }
}
