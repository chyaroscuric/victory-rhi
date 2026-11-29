//! Trampolines: the title's function stays callable after a hook has taken its first bytes.
//!
//! A site lists, by hand, the instructions at the function's start to move (from the disassembly), each one's bytes.
//! The builder checks that they are what the image holds, that together they are long enough for the jump that
//! replaces them, and that every one is a form it knows (`parse`): position-independent ones are copied as they are;
//! rip-relative operands and relative branches are re-encoded for their new address (`relocate`; the stub lives near
//! the image, within 2 GiB). It is not a disassembler: an instruction it does not know is refused and the function is
//! left alone.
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

/// How an instruction depends on where it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// Nothing depends on the address: it can run as it is.
    Plain,
    /// A rip-relative operand; the 32-bit displacement starts at this byte of the instruction.
    Rip { disp_at: usize },
    /// A relative `call`, `jmp` or conditional jump; the displacement (1 or 4 bytes) starts at `disp_at`.
    Rel { branch: Branch, disp_at: usize, size: usize },
}

/// Which relative branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Branch {
    Call,
    Jmp,
    /// A conditional jump with this condition code (0..15).
    Jcc(u8),
}

/// Decodes one instruction of the forms the hooks move: pushes and pops, register moves and ALU forms through a
/// ModRM byte (with or without a rip-relative operand), the accumulator forms, `movzx`/`movsx`, `cmov`, `setcc`,
/// `bt`, shifts, `inc`/`dec`, and relative branches. It is not a disassembler: anything else, and any length that
/// does not match the encoding exactly, is refused.
pub fn parse(insn: &[u8]) -> Result<Form, String> {
    let bad = |why: &str| Err(format!("instruction {insn:02x?}: {why}"));
    let mut i = 0;
    let mut opsize16 = false;
    let mut rex_w = false;
    if insn.first() == Some(&0x66) {
        opsize16 = true;
        i += 1;
    }
    if insn.get(i).is_some_and(|b| (0x40..=0x4F).contains(b)) {
        rex_w = insn[i] & 8 != 0;
        i += 1;
    }
    let prefixed = i > 0;
    let Some(&op) = insn.get(i) else {
        return bad("empty");
    };
    i += 1;
    // The size of a 16/32-bit immediate.
    let imm_z = if opsize16 { 2 } else { 4 };
    let done = |i: usize, form: Form| if i == insn.len() { Ok(form) } else { bad("length does not match its encoding") };
    // Forms without a ModRM byte.
    match op {
        0x50..=0x5F | 0x90 => return done(i, Form::Plain),
        0xB0..=0xB7 => return done(i + 1, Form::Plain),
        0xB8..=0xBF => return done(i + if rex_w { 8 } else { imm_z }, Form::Plain),
        0xA8 => return done(i + 1, Form::Plain),
        0xA9 => return done(i + imm_z, Form::Plain),
        // accumulator and immediate: add, or, adc, sbb, and, sub, xor, cmp
        o if o < 0x40 && o & 7 == 4 => return done(i + 1, Form::Plain),
        o if o < 0x40 && o & 7 == 5 => return done(i + imm_z, Form::Plain),
        0x70..=0x7F | 0xEB | 0xE8 | 0xE9 if prefixed => return bad("a branch with a prefix"),
        0x70..=0x7F => return done(i + 1, Form::Rel { branch: Branch::Jcc(op & 15), disp_at: i, size: 1 }),
        0xEB => return done(i + 1, Form::Rel { branch: Branch::Jmp, disp_at: i, size: 1 }),
        0xE9 => return done(i + 4, Form::Rel { branch: Branch::Jmp, disp_at: i, size: 4 }),
        0xE8 => return done(i + 4, Form::Rel { branch: Branch::Call, disp_at: i, size: 4 }),
        _ => {}
    }
    // Two-byte opcodes: all of the listed ones have a ModRM byte, `bt` with an immediate has one more byte.
    let mut two_byte_imm = 0;
    if op == 0x0F {
        let Some(&op2) = insn.get(i) else {
            return bad("truncated");
        };
        i += 1;
        match op2 {
            0x80..=0x8F if !prefixed => {
                return done(i + 4, Form::Rel { branch: Branch::Jcc(op2 & 15), disp_at: i, size: 4 });
            }
            0xB6 | 0xB7 | 0xBE | 0xBF | 0xAF | 0xA3 | 0xAB | 0xB3 | 0xBB | 0x40..=0x4F | 0x90..=0x9F => {}
            0xBA => two_byte_imm = 1,
            _ => return bad("not in the list of movable instructions"),
        }
    }
    // One-byte opcodes with a ModRM byte: the immediate's size, or none when the reg field decides (groups).
    let fixed = match op {
        0x0F => Some(two_byte_imm),
        o if o < 0x40 && o & 7 < 4 => Some(0),
        0x63 | 0x84 | 0x85 | 0x88..=0x8B | 0x8D | 0xD0..=0xD3 => Some(0),
        0x6B | 0x80 | 0x83 | 0xC0 | 0xC1 => Some(1),
        0x69 | 0x81 => Some(imm_z),
        0xF6 | 0xF7 | 0xFE | 0xFF | 0xC6 | 0xC7 => None,
        _ => return bad("not in the list of movable instructions"),
    };
    let Some(&modrm) = insn.get(i) else {
        return bad("no ModRM byte");
    };
    i += 1;
    let (md, reg, rm) = (modrm >> 6, (modrm >> 3) & 7, modrm & 7);
    let imm = match (fixed, op) {
        (Some(n), _) => n,
        (None, 0xF6) => usize::from(reg < 2),
        (None, 0xF7) => {
            if reg < 2 {
                imm_z
            } else {
                0
            }
        }
        (None, 0xFE | 0xFF) if reg < 2 => 0,
        (None, 0xC6) if reg == 0 => 1,
        (None, 0xC7) if reg == 0 => imm_z,
        _ => return bad("not in the list of movable instructions"),
    };
    let mut form = Form::Plain;
    if md == 0 && rm == 5 {
        form = Form::Rip { disp_at: i };
        i += 4;
    } else {
        let mut sib_base = 0;
        if md != 3 && rm == 4 {
            sib_base = insn.get(i).map_or(0, |s| s & 7);
            i += 1;
        }
        i += match md {
            0 if sib_base == 5 && rm == 4 => 4,
            1 => 1,
            2 => 4,
            _ => 0,
        };
    }
    done(i + imm, form)
}

/// Is this one instruction safe to run from another address as it is? (No rip-relative operand, no relative branch.)
pub fn check_movable(insn: &[u8]) -> Result<(), String> {
    match parse(insn)? {
        Form::Plain => Ok(()),
        Form::Rip { .. } => Err(format!("instruction {insn:02x?}: rip-relative operand")),
        Form::Rel { .. } => Err(format!("instruction {insn:02x?}: relative branch")),
    }
}

/// The instruction as it must read when it runs at `to` instead of `from`: a rip-relative displacement is recomputed,
/// a relative branch becomes the 32-bit form (a conditional jump is then 6 bytes, a short `jmp` 5). A branch whose
/// target lies in `moved` (the bytes being displaced) is refused, as is a displacement that does not reach.
pub fn relocate(insn: &[u8], from: usize, to: usize, moved: &std::ops::Range<usize>) -> Result<Vec<u8>, String> {
    let reach = |d: i128| {
        i32::try_from(d).map_err(|_| format!("instruction {insn:02x?}: the target is more than 2 GiB from {to:#x}"))
    };
    match parse(insn)? {
        Form::Plain => Ok(insn.to_vec()),
        Form::Rip { disp_at } => {
            let old = i32::from_le_bytes(insn[disp_at..disp_at + 4].try_into().unwrap());
            let target = from as i128 + insn.len() as i128 + i128::from(old);
            let new = reach(target - (to as i128 + insn.len() as i128))?;
            let mut v = insn.to_vec();
            v[disp_at..disp_at + 4].copy_from_slice(&new.to_le_bytes());
            Ok(v)
        }
        Form::Rel { branch, disp_at, size } => {
            let old = if size == 1 {
                i128::from(insn[disp_at] as i8)
            } else {
                i128::from(i32::from_le_bytes(insn[disp_at..disp_at + 4].try_into().unwrap()))
            };
            let target = from as i128 + insn.len() as i128 + old;
            if target >= moved.start as i128 && target < moved.end as i128 {
                return Err(format!("instruction {insn:02x?}: its target {target:#x} is inside the moved bytes"));
            }
            let mut v = match branch {
                Branch::Call => vec![0xE8],
                Branch::Jmp => vec![0xE9],
                Branch::Jcc(cc) => vec![0x0F, 0x80 | cc],
            };
            let end = to as i128 + v.len() as i128 + 4;
            v.extend_from_slice(&reach(target - end)?.to_le_bytes());
            Ok(v)
        }
    }
}

/// The bytes the site moves: checked against the site's expected bytes, each one a form the stub can relocate, long
/// enough for the jump.
pub fn moved_bytes(s: &ShadowSite) -> Result<Vec<u8>, String> {
    let mut moved = Vec::new();
    for insn in s.insns {
        parse(insn).map_err(|e| format!("{}: {e}", s.site.name))?;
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
    super::check_bytes(actual, &s.site)?;
    let moved = moved_bytes(s)?;
    // The stub holds each moved instruction as it must read at its new place (see `relocate`), then the jump back.
    let region = at..at + moved.len();
    let mut relocated = Vec::new();
    let mut from = at;
    for insn in s.insns {
        let at_stub = stub_at + relocated.len();
        relocated.extend(relocate(insn, from, at_stub, &region).map_err(|e| format!("{}: {e}", s.site.name))?);
        from += insn.len();
    }
    let stub = stub_bytes(&relocated, at + moved.len());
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

    #[test]
    fn instruction_forms() {
        use Branch::*;
        // rip-relative operands, whatever the opcode
        assert_eq!(parse(&[0x48, 0x8B, 0x05, 1, 2, 3, 4]), Ok(Form::Rip { disp_at: 3 }));
        assert_eq!(parse(&[0x4C, 0x8D, 0x05, 1, 2, 3, 4]), Ok(Form::Rip { disp_at: 3 }));
        assert_eq!(parse(&[0x83, 0x3D, 1, 2, 3, 4, 7]), Ok(Form::Rip { disp_at: 2 }), "an immediate after the displacement");
        assert_eq!(parse(&[0x0F, 0xB6, 0x05, 1, 2, 3, 4]), Ok(Form::Rip { disp_at: 3 }));
        // branches
        assert_eq!(parse(&[0x7E, 0x10]), Ok(Form::Rel { branch: Jcc(0xE), disp_at: 1, size: 1 }));
        assert_eq!(parse(&[0x0F, 0x86, 1, 2, 3, 4]), Ok(Form::Rel { branch: Jcc(6), disp_at: 2, size: 4 }));
        assert_eq!(parse(&[0xE8, 1, 2, 3, 4]), Ok(Form::Rel { branch: Call, disp_at: 1, size: 4 }));
        assert_eq!(parse(&[0xEB, 0x10]), Ok(Form::Rel { branch: Jmp, disp_at: 1, size: 1 }));
        // plain forms the batch moves: movzx, dec, 16-bit compare, mov imm32 to memory, test, cmov, setcc, bt, shifts
        for ok in [
            &[0x0Fu8, 0xB7, 0xC9][..],
            &[0xFF, 0xC9],
            &[0xFE, 0xC9],
            &[0x66, 0x81, 0x79, 0x04, 0xFF, 0xEF],
            &[0xC7, 0x01, 0, 0, 0x21, 0],
            &[0x41, 0x0F, 0xB7, 0x40, 0x10],
            &[0x4D, 0x85, 0xC0],
            &[0x0F, 0x44, 0xC1],
            &[0x41, 0x0F, 0x95, 0xC3],
            &[0x0F, 0xBA, 0xE0, 0x13],
            &[0x48, 0xB8, 1, 2, 3, 4, 5, 6, 7, 8],
            &[0x3C, 0x03],
            &[0xF6, 0x41, 0x01, 0x08],
            &[0x5E],
            &[0x48, 0x89, 0x44, 0xC8, 0xF8],
            &[0x8B, 0x04, 0x25, 1, 2, 3, 4], // SIB with no base: an absolute displacement, not rip
        ] {
            assert_eq!(parse(ok), Ok(Form::Plain), "{ok:02x?}");
        }
        // refused: indirect call, push [mem], not in the list, wrong lengths, a prefixed branch
        for bad in [
            &[0xFF, 0x15, 1, 2, 3, 4][..],
            &[0xFF, 0x30],
            &[0x66, 0x7E, 0x10],
            &[0x0F, 0x05],
            &[0xC3],
            &[0x66, 0x81, 0x79, 0x04, 0xFF, 0xEF, 0, 0],
            &[0x0F, 0xBA, 0xE0],
            &[0xF7, 0xC1, 1, 2],
        ] {
            assert!(parse(bad).is_err(), "{bad:02x?}");
        }
    }

    #[test]
    fn relocation_recomputes_displacements_and_branches() {
        let none = 0..0;
        // mov rax, [rip + 0x100] at 0x1000 (target 0x1107) moved to 0x9000: the displacement becomes 0x1107 - 0x9007.
        let mov = [0x48u8, 0x8B, 0x05, 0x00, 0x01, 0x00, 0x00];
        let r = relocate(&mov, 0x1000, 0x9000, &none).unwrap();
        assert_eq!(&r[..3], &mov[..3]);
        assert_eq!(i32::from_le_bytes(r[3..7].try_into().unwrap()), 0x1107 - 0x9007);
        // a short conditional jump becomes the 6-byte form with the same target
        let je = [0x74u8, 0x10]; // at 0x1003: target 0x1015
        let r = relocate(&je, 0x1003, 0x9007, &none).unwrap();
        assert_eq!(&r[..2], &[0x0F, 0x84]);
        assert_eq!(0x9007 + 6 + i64::from(i32::from_le_bytes(r[2..6].try_into().unwrap())), 0x1015);
        // short jmp -> E9; call keeps its length; a backward target works
        let r = relocate(&[0xEB, 0xF0], 0x1000, 0x9000, &none).unwrap();
        assert_eq!(r[0], 0xE9);
        assert_eq!(0x9000 + 5 + i64::from(i32::from_le_bytes(r[1..5].try_into().unwrap())), 0x1002 - 0x10);
        let r = relocate(&[0xE8, 0x37, 0, 0, 0], 0x4fd2944, 0x9000, &none).unwrap();
        assert_eq!((r[0], r.len()), (0xE8, 5));
        assert_eq!(0x9000 + 5 + i64::from(i32::from_le_bytes(r[1..5].try_into().unwrap())), 0x4fd2944 + 5 + 0x37);
        // plain instructions are untouched
        assert_eq!(relocate(&[0x56], 1, 2, &none).unwrap(), vec![0x56]);
        // a branch into the displaced bytes, and a target out of reach, are refused
        assert!(relocate(&[0x74, 0x01], 0x1000, 0x9000, &(0x1000..0x1008)).unwrap_err().contains("inside the moved"));
        assert!(relocate(&[0x74, 0x01], 0x1000, 0x9000, &(0x1000..0x1002)).is_ok());
        assert!(relocate(&mov, 0x1000, 0x1_0000_0000, &none).unwrap_err().contains("2 GiB"));
    }

    #[test]
    fn a_relocated_stub_runs_on_a_real_page() {
        let Some(page) = take(0, 0x400) else { return };
        // The "function": at page + 0x200:  mov rax, [rip + data]; <rest: add rax, 1; ret>. Its first instruction is
        // rip-relative, so the stub (at page) must re-encode it.
        let (orig, data) = (page + 0x200, page + 0x300);
        // SAFETY: our own executable page, large enough for all the writes below.
        unsafe { (data as *mut u64).write(0x1000) };
        let disp = (data as i64 - (orig as i64 + 7)) as i32;
        let mut code = vec![0x48u8, 0x8B, 0x05];
        code.extend_from_slice(&disp.to_le_bytes());
        code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x01, 0xC3]);
        // SAFETY: as above.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), orig as *mut u8, code.len()) };
        let reloc = relocate(&code[..7], orig, page, &(orig..orig + 7)).unwrap();
        let stub = stub_bytes(&reloc, orig + 7);
        // SAFETY: as above.
        unsafe { std::ptr::copy_nonoverlapping(stub.as_ptr(), page as *mut u8, stub.len()) };
        let f: extern "win64" fn() -> u64 = unsafe { std::mem::transmute(page) };
        assert_eq!(f(), 0x1001);

        // A conditional jump out of the moved bytes: test rcx, rcx; je +8 (to the "return 2" arm).
        let (orig, _) = (page + 0x100, 0);
        let body: [u8; 21] = [
            0x48, 0x85, 0xC9, // test rcx, rcx
            0x74, 0x08, // je +8 -> offset 13
            0x48, 0xC7, 0xC0, 1, 0, 0, 0, // mov rax, 1
            0xC3, // ret
            0x48, 0xC7, 0xC0, 2, 0, 0, 0, // mov rax, 2
            0xC3,
        ];
        // SAFETY: as above.
        unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), orig as *mut u8, body.len()) };
        let mut reloc = relocate(&body[..3], orig, page + 0x40, &(orig..orig + 5)).unwrap();
        let at = page + 0x40 + reloc.len();
        reloc.extend(relocate(&body[3..5], orig + 3, at, &(orig..orig + 5)).unwrap());
        let stub = stub_bytes(&reloc, orig + 5);
        // SAFETY: as above.
        unsafe { std::ptr::copy_nonoverlapping(stub.as_ptr(), (page + 0x40) as *mut u8, stub.len()) };
        let g: extern "win64" fn(u64) -> u64 = unsafe { std::mem::transmute(page + 0x40) };
        assert_eq!((g(0), g(9)), (2, 1));
    }

    #[test]
    fn the_plan_relocates_the_moved_instructions() {
        // test cl, cl; jle +0x10; dec cl: the start of a small table lookup. Placed at 0x1000, stub at 0x9000.
        const E: &[u8] = &[0x84, 0xC9, 0x7E, 0x10, 0xFE, 0xC9, 0x48, 0x8D, 0x15, 1, 2, 3, 4, 0x0F, 0xB6, 0xC1];
        let s = ShadowSite {
            site: Site { name: "F", rva: 0, expected: E },
            insns: &[&[0x84, 0xC9], &[0x7E, 0x10], &[0xFE, 0xC9]],
            jump: Jump::Near5,
        };
        let p = plan(&s, E, 0x1000, 0x9000, 0x9100, 0xAABB).unwrap();
        // test (2) + jle rel32 (6) + dec (2) + jump back (14)
        assert_eq!(p.stub.len(), 2 + 6 + 2 + 14);
        assert_eq!(&p.stub[..2], &E[..2]);
        assert_eq!(&p.stub[2..4], &[0x0F, 0x8E]);
        let rel = i32::from_le_bytes(p.stub[4..8].try_into().unwrap());
        assert_eq!(0x9002 + 6 + i64::from(rel), 0x1004 + 0x10, "the jump still goes to the original target");
        assert_eq!(&p.stub[8..10], &E[4..6]);
        assert_eq!(&p.stub[p.stub.len() - 8..], &(0x1006u64).to_le_bytes());
        // a rip-relative first instruction needs the stub within reach
        const R: &[u8] = &[0x48, 0x8B, 0x05, 0, 0, 0, 0, 0xC3, 0xCC, 0xCC, 0xCC, 0xCC];
        const RI: &[u8] = &[0x48, 0x8B, 0x05, 0, 0, 0, 0];
        let r = ShadowSite { site: Site { name: "R", rva: 0, expected: R }, insns: &[RI], jump: Jump::Near5 };
        assert!(plan(&r, R, 0x1000, 0x9000, 0x9100, 0xAABB).is_ok());
        let far = plan(&r, R, 0x1000, 0x2_0000_0000, 0x9100, 0xAABB);
        assert!(far.err().is_some_and(|e| e.contains("2 GiB")));
    }
}
