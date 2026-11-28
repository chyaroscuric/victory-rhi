//! Trampolines: the title's function stays callable after a hook has taken its first bytes.
//!
//! A site lists, by hand, the instructions at the function's start to move (from the disassembly), each one's bytes.
//! The builder checks that they are what the image holds, that together they are long enough for the jump that
//! replaces them, and that every one is position-independent by a small whitelist (pushes, `sub/add rsp`, register
//! moves, loads and stores through registers, `lea` through registers; never rip-relative operands, never relative
//! jumps or calls). It is not a relocator: an instruction it does not know is refused and the function is left alone.
//!
//! The stub is `[moved instructions][jmp qword ptr [rip+0]; imm64 = the rest of the function]`, so calling the stub
//! is calling the original. The jump over the function's start is `mov rax, imm64; jmp rax` (12 bytes) to the
//! wrapper, or, for a function whose movable start is shorter than that, `jmp rel32` (5 bytes) to an island next to
//! the image that holds the 12-byte jump (stubs and islands share one executable block, made near the image).

use super::{Site, jump_bytes};
use std::sync::Mutex;

/// How the function's start is overwritten.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Jump {
    /// `mov rax, imm64; jmp rax` straight to the wrapper: needs 12 bytes of movable instructions.
    Abs12,
    /// `jmp rel32` to an island that holds the absolute jump: needs 5 bytes, and an island within 2 GiB.
    Near5,
}

impl Jump {
    pub const fn len(self) -> usize {
        match self {
            Jump::Abs12 => 12,
            Jump::Near5 => 5,
        }
    }
}

/// A site for a wrapper: the function's bytes as the site names them, and which of its first instructions move
/// (each one's bytes, in order; their concatenation must be the start of `site.expected`).
pub struct ShadowSite {
    pub site: Site,
    pub insns: &'static [&'static [u8]],
    pub jump: Jump,
}

/// Is this one instruction safe to run from another address? Accepts only the forms below, with its exact length.
pub fn check_movable(insn: &[u8]) -> Result<(), String> {
    let bad = |why: &str| Err(format!("instruction {insn:02x?}: {why}"));
    let mut i = 0;
    if insn.get(i).is_some_and(|b| (0x40..=0x4F).contains(b)) {
        i += 1;
    }
    let Some(&op) = insn.get(i) else {
        return bad("empty");
    };
    i += 1;
    // push r64 (50..57, with REX 41 for r8..r15)
    if (0x50..=0x57).contains(&op) {
        return if i == insn.len() { Ok(()) } else { bad("push with extra bytes") };
    }
    // mov r32, imm32
    if (0xB8..=0xBF).contains(&op) {
        return if i + 4 == insn.len() { Ok(()) } else { bad("mov imm32 has the wrong length") };
    }
    // ModRM forms: ALU / mov / lea / test, group 1 (83, 81), shifts (C1)
    let imm = match op {
        0x01 | 0x03 | 0x09 | 0x0B | 0x21 | 0x23 | 0x29 | 0x2B | 0x31 | 0x33 | 0x39 | 0x3B | 0x85 | 0x89 | 0x8B
        | 0x8D => 0,
        0x83 | 0xC1 => 1,
        0x81 => 4,
        _ => return bad("not in the list of movable instructions"),
    };
    let Some(&modrm) = insn.get(i) else {
        return bad("no ModRM byte");
    };
    i += 1;
    let (md, rm) = (modrm >> 6, modrm & 7);
    if md == 0 && rm == 5 {
        return bad("rip-relative operand");
    }
    if md != 3 && rm == 4 {
        i += 1; // SIB
    }
    i += match md {
        1 => 1,
        2 => 4,
        _ => 0,
    };
    i += imm;
    if i == insn.len() { Ok(()) } else { bad("length does not match its encoding") }
}

/// The bytes the site moves: checked against the site's expected bytes, each one movable, long enough for the jump.
pub fn moved_bytes(s: &ShadowSite) -> Result<Vec<u8>, String> {
    let mut moved = Vec::new();
    for insn in s.insns {
        check_movable(insn).map_err(|e| format!("{}: {e}", s.site.name))?;
        moved.extend_from_slice(insn);
    }
    if moved.len() < s.jump.len() {
        return Err(format!(
            "{}: the moved instructions are {} bytes, the {:?} jump needs {}",
            s.site.name,
            moved.len(),
            s.jump,
            s.jump.len()
        ));
    }
    if s.site.expected.len() < moved.len() || s.site.expected[..moved.len()] != moved[..] {
        return Err(format!("{}: the moved instructions are not the start of the expected bytes", s.site.name));
    }
    Ok(moved)
}

/// The stub: the moved bytes, then `jmp [rip+0]` with the address of the rest of the function.
pub fn stub_bytes(moved: &[u8], resume: usize) -> Vec<u8> {
    let mut v = moved.to_vec();
    v.extend_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]);
    v.extend_from_slice(&(resume as u64).to_le_bytes());
    v
}

/// `jmp rel32` from `from` to `to`, or why it does not reach.
pub fn near_jump(from: usize, to: usize) -> Result<[u8; 5], String> {
    let rel = (to as i128) - (from as i128 + 5);
    let rel = i32::try_from(rel).map_err(|_| format!("{to:#x} is not within 2 GiB of {from:#x}"))?;
    let mut b = [0xE9, 0, 0, 0, 0];
    b[1..].copy_from_slice(&rel.to_le_bytes());
    Ok(b)
}

/// Everything to write for one site: the stub (and island) bytes and the bytes over the function's start.
pub struct Plan {
    pub stub: Vec<u8>,
    pub island: Option<Vec<u8>>,
    pub patch: Vec<u8>,
}

/// Plans the site: `at` is the function's address, `actual` the bytes there, `stub_at` / `island_at` where the
/// stub and island will live. Pure.
pub fn plan(
    s: &ShadowSite,
    actual: &[u8],
    at: usize,
    stub_at: usize,
    island_at: usize,
    wrapper: usize,
) -> Result<Plan, String> {
    let _ = stub_at;
    super::check_bytes(actual, &s.site)?;
    let moved = moved_bytes(s)?;
    let stub = stub_bytes(&moved, at + moved.len());
    match s.jump {
        Jump::Abs12 => Ok(Plan { stub, island: None, patch: jump_bytes(wrapper).to_vec() }),
        Jump::Near5 => {
            let patch = near_jump(at, island_at)?.to_vec();
            Ok(Plan { stub, island: Some(jump_bytes(wrapper).to_vec()), patch })
        }
    }
}

/// A bump allocator over one executable block.
pub struct Arena {
    pub base: usize,
    pub len: usize,
    pub used: usize,
}

impl Arena {
    /// `n` bytes, 16-aligned, or none when the block is full.
    pub fn take(&mut self, n: usize) -> Option<usize> {
        let at = (self.base + self.used).checked_add(15)? & !15;
        let end = at.checked_add(n)?;
        if end > self.base + self.len {
            return None;
        }
        self.used = end - self.base;
        Some(at)
    }
}

unsafe extern "system" {
    fn VirtualAlloc(addr: *mut u8, size: usize, alloc_type: u32, protect: u32) -> *mut u8;
}

const BLOCK: usize = 0x10000;
static ARENA: Mutex<Option<Arena>> = Mutex::new(None);

/// A block of `BLOCK` bytes (read, write, execute) near `center`, within about a gigabyte, or anywhere.
fn alloc_block(center: usize) -> Option<(usize, bool)> {
    const GRAN: usize = 0x10_0000;
    let start = (center + GRAN - 1) & !(GRAN - 1);
    for i in 0..1000usize {
        for candidate in [start.checked_add(i * GRAN), start.checked_sub(GRAN + i * GRAN)] {
            let Some(c) = candidate else { continue };
            // SAFETY: a plain reservation at a hint address; fails if the range is taken.
            let p = unsafe { VirtualAlloc(c as *mut u8, BLOCK, 0x3000, 0x40) };
            if !p.is_null() {
                return Some((p as usize, true));
            }
        }
    }
    // SAFETY: as above, anywhere.
    let p = unsafe { VirtualAlloc(std::ptr::null_mut(), BLOCK, 0x3000, 0x40) };
    (!p.is_null()).then_some((p as usize, false))
}

/// Takes `n` bytes of the shared executable block (made on first use near `center`).
pub fn take(center: usize, n: usize) -> Option<usize> {
    let mut guard = ARENA.lock().ok()?;
    if guard.is_none() {
        let (base, _near) = alloc_block(center)?;
        *guard = Some(Arena { base, len: BLOCK, used: 0 });
    }
    guard.as_mut()?.take(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A prologue as the title's functions have it: push rsi; sub rsp, 0x20; mov rsi, r8; mov r8, rdx; mov rdx, rcx.
    const P: &[&[u8]] = &[&[0x56], &[0x48, 0x83, 0xEC, 0x20], &[0x4C, 0x89, 0xC6], &[0x49, 0x89, 0xD0], &[0x48, 0x89, 0xCA]];
    const EXPECTED: &[u8] =
        &[0x56, 0x48, 0x83, 0xEC, 0x20, 0x4C, 0x89, 0xC6, 0x49, 0x89, 0xD0, 0x48, 0x89, 0xCA, 0x48, 0x8B, 0x0D, 1, 2, 3, 4];

    fn site(jump: Jump) -> ShadowSite {
        ShadowSite { site: Site { name: "T", rva: 0, expected: EXPECTED }, insns: P, jump }
    }

    #[test]
    fn the_stub_is_the_moved_bytes_and_a_jump_back() {
        let moved = moved_bytes(&site(Jump::Abs12)).unwrap();
        assert_eq!(moved, &EXPECTED[..14]);
        let stub = stub_bytes(&moved, 0x1122_3344_5566_7788);
        assert_eq!(&stub[..14], &EXPECTED[..14]);
        assert_eq!(&stub[14..20], &[0xFF, 0x25, 0, 0, 0, 0]);
        assert_eq!(&stub[20..], &0x1122_3344_5566_7788u64.to_le_bytes());
    }

    #[test]
    fn the_plan_for_an_absolute_jump() {
        let p = plan(&site(Jump::Abs12), EXPECTED, 0x1000, 0x9000, 0x9100, 0xAABB).unwrap();
        assert_eq!(p.patch, jump_bytes(0xAABB));
        assert!(p.island.is_none());
        // The stub resumes right after the moved bytes.
        assert_eq!(&p.stub[20..], &(0x1000u64 + 14).to_le_bytes());
    }

    #[test]
    fn the_plan_for_a_near_jump() {
        let s = ShadowSite { jump: Jump::Near5, insns: &P[..4], ..site(Jump::Near5) };
        // 1 + 4 + 3 + 3 = 11 bytes moved.
        let p = plan(&s, EXPECTED, 0x1000, 0x9000, 0x9100, 0xAABB).unwrap();
        assert_eq!(p.patch, vec![0xE9, 0xFB, 0x80, 0x00, 0x00]); // 0x9100 - 0x1005
        assert_eq!(p.island.unwrap(), jump_bytes(0xAABB));
        assert_eq!(&p.stub[17..], &(0x1000u64 + 11).to_le_bytes());
        // Too far: refused.
        assert!(plan(&s, EXPECTED, 0x1000, 0x9000, 0x1_0000_0000, 0xAABB).is_err());
        assert_eq!(near_jump(0x2000, 0x1000).unwrap(), [0xE9, 0xFB, 0xEF, 0xFF, 0xFF]);
    }

    #[test]
    fn short_or_wrong_moves_are_refused() {
        // Too short for the 12-byte jump.
        let short = ShadowSite { insns: &P[..4], ..site(Jump::Abs12) };
        assert!(moved_bytes(&short).unwrap_err().contains("needs 12"));
        // Not the expected bytes.
        let other = ShadowSite { insns: &[&[0x56], &[0x57]], ..site(Jump::Near5) };
        assert!(moved_bytes(&other).is_err());
        // Another build: the bytes at the site differ.
        let mut wrong = EXPECTED.to_vec();
        wrong[3] = 0;
        assert!(plan(&site(Jump::Abs12), &wrong, 0, 0, 0, 0).is_err());
    }

    #[test]
    fn position_dependent_instructions_are_refused() {
        // rip-relative load, relative call / jump / short jump / conditional jump, ret, unknown opcodes.
        for bad in [
            &[0x48u8, 0x8B, 0x0D, 1, 2, 3, 4][..],
            &[0xE8, 1, 2, 3, 4],
            &[0xE9, 1, 2, 3, 4],
            &[0xEB, 0x10],
            &[0x7E, 0x10],
            &[0x0F, 0x84, 1, 2, 3, 4],
            &[0xC3],
            &[0xFF, 0x15, 1, 2, 3, 4],
            &[0x48, 0x8D, 0x05, 1, 2, 3, 4], // lea rax, [rip+x]
        ] {
            assert!(check_movable(bad).is_err(), "{bad:02x?}");
        }
        // Wrong length for the encoding.
        assert!(check_movable(&[0x48, 0x83, 0xEC]).is_err());
        assert!(check_movable(&[0x56, 0x90]).is_err());
    }

    #[test]
    fn the_prologues_of_the_batch_are_movable() {
        for ok in [
            &[0x41u8, 0x56][..],
            &[0x57],
            &[0x48, 0x83, 0xEC, 0x28],
            &[0x48, 0x81, 0xEC, 0xD0, 0, 0, 0],
            &[0x48, 0x8D, 0x5C, 0x24, 0x20],
            &[0x48, 0x8B, 0x49, 0x20],
            &[0x48, 0x8B, 0x02],
            &[0x48, 0x89, 0x01],
            &[0x48, 0xC1, 0xE8, 0x20],
            &[0x44, 0x8B, 0x42, 0x08],
            &[0x85, 0xD2],
            &[0x48, 0x85, 0xC9],
            &[0x49, 0x89, 0xC9],
        ] {
            assert!(check_movable(ok).is_ok(), "{ok:02x?}");
        }
    }

    #[test]
    fn the_arena_hands_out_aligned_space() {
        let mut a = Arena { base: 0x1000, len: 0x100, used: 0 };
        assert_eq!(a.take(20), Some(0x1000));
        assert_eq!(a.take(20), Some(0x1020));
        assert_eq!(a.take(0xE0), None);
        assert_eq!(a.take(0x90), Some(0x1040));
    }

    #[test]
    fn a_real_stub_runs_the_moved_code_and_comes_back() {
        // On a real executable page: the stub for `mov rax, rcx; add rax, 5 ...` returns rcx + 5 + 100 when the
        // rest of the function (resumed at) adds 100.
        // moved: mov rax, rcx (48 89 C8) x4 padded with push/pop pairs is not needed: use 12 bytes of mov rax,rcx
        // (3 each); resume code: add rax, 100; ret.
        let Some(page) = take(0, 0x100) else { return };
        let rest = page + 0x80;
        let code = [0x48u8, 0x83, 0xC0, 100, 0xC3]; // add rax, 100; ret
        // SAFETY: the page is ours, executable and large enough.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), rest as *mut u8, code.len()) };
        let moved = [0x48u8, 0x89, 0xC8, 0x48, 0x89, 0xC8, 0x48, 0x89, 0xC8, 0x48, 0x89, 0xC8];
        for chunk in moved.chunks(3) {
            assert!(check_movable(chunk).is_ok());
        }
        let stub = stub_bytes(&moved, rest);
        // SAFETY: as above.
        unsafe { std::ptr::copy_nonoverlapping(stub.as_ptr(), page as *mut u8, stub.len()) };
        // SAFETY: the stub is a complete function in executable memory.
        let f: extern "win64" fn(u64) -> u64 = unsafe { std::mem::transmute(page) };
        assert_eq!(f(7), 107);
    }
}
