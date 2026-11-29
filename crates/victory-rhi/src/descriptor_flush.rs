//! `VICTORY_HOOK_DESCRIPTOR_FLUSH`: the title's descriptor flush at `0x4ECC830` (rhi-map 6.1).
//!
//! The title's function, `(pointer in rcx, type in edx)`, as dumped (retail build):
//! type 0 (CBV/SRV/UAV): `clwb` over the cache lines of one descriptor increment (`[0x75E7000]`) at the pointer;
//! any other type: `device->CopyDescriptorsSimple(1, pointer + [0x75E7010], pointer, 1)` (vtable slot `0xC0`; the
//! device pointer is the global `[0x8759D00]`; the fifth argument, the heap type 1, goes in `[rsp+0x20]`).
//!
//! Ours (step 1a, a pass-through) does the same: type 0 writes nothing (the stores are coherent on a PC; the call is
//! only counted), other types call the same vtable slot of the same device object (the layer's device) with the
//! same arguments. Checked from the dump: the bytes below, the rip-relative addresses `0x75E7010` and `0x8759D00`.

use super::{Counters, Kind, Mode, Site, install as install_site};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// The retail build's function, whole (`0x4ECC830..0x4ECC886`).
pub const SITE: Site = Site {
    name: "DESCRIPTOR_FLUSH",
    rva: 0x4EC_C830,
    expected: &[
        0x48, 0x83, 0xEC, 0x28, 0x49, 0x89, 0xC9, 0x85, 0xD2, 0x75, 0x22, 0x8B, 0x05, 0xBF, 0xA7, 0x71, 0x02, 0x49,
        0x8D, 0x44, 0x01, 0xFF, 0x49, 0x83, 0xE1, 0xC0, 0x66, 0x41, 0x0F, 0xAE, 0x31, 0x49, 0x83, 0xC1, 0x40, 0x49,
        0x39, 0xC1, 0x76, 0xF2, 0x48, 0x83, 0xC4, 0x28, 0xC3, 0x48, 0x8B, 0x0D, 0x9C, 0xD4, 0x88, 0x03, 0x4C, 0x8B,
        0x05, 0xA5, 0xA7, 0x71, 0x02, 0xBA, 0x01, 0x00, 0x00, 0x00, 0x48, 0x8B, 0x01, 0x4D, 0x01, 0xC8, 0xC7, 0x44,
        0x24, 0x20, 0x01, 0x00, 0x00, 0x00, 0xFF, 0x90, 0xC0, 0x00, 0x00, 0x00, 0xEB, 0xD2,
    ],
};
/// The title's device pointer (also the target of the ten adjacent copies).
const DEVICE: usize = 0x875_9D00;
/// Distance from the staging samplers to the shader-visible ones.
const DELTA: usize = 0x75E_7010;
/// The device's `CopyDescriptorsSimple` (byte offset in its table).
const COPY_SLOT: usize = 0xC0;

pub static COUNTERS: Counters = Counters::new("DESCRIPTOR_FLUSH");
static BASE: AtomicUsize = AtomicUsize::new(0);

/// Sets the image base for a caller that installs the replacement itself (layer 1).
pub(super) fn set_base(base: usize) {
    BASE.store(base, Relaxed);
}

#[cfg(feature = "diagnostics")]
pub(super) fn all() -> [&'static Counters; 1] {
    [&COUNTERS]
}

/// Extra figures for the summary: the two kinds of call, and (check) types the original never passes.
#[cfg(feature = "diagnostics")]
pub(super) fn describe(c: &Counters) -> String {
    format!(
        " ({} type 0, {} copies, {} with a type above 1)",
        c.extra[0].load(Relaxed),
        c.extra[1].load(Relaxed),
        c.extra[2].load(Relaxed)
    )
}

pub(super) fn install(base: usize, size: usize) {
    // `check` is the shadow wrapper's (`batch.rs`): the title's function runs and ours is compared.
    if Mode::of("DESCRIPTOR_FLUSH") != Mode::On {
        return;
    }
    BASE.store(base, Relaxed);
    if install_site(base, size, &SITE, descriptor_flush as *const () as usize, Kind::Replace).is_ok() {
        COUNTERS.installed.store(true, Relaxed);
        super::shadow::FLUSH_VISIBLE.store(true, Relaxed);
        eprintln!("VIctory: VICTORY_HOOK_DESCRIPTOR_FLUSH=1");
    }
}

/// `CopyDescriptorsSimple(this, count, dest, source, heap type)` as the title's device exposes it.
type CopySimple = unsafe extern "win64" fn(device: usize, count: u32, dest: usize, source: usize, ty: u32);

/// The replacement. `ty == 0`: a CBV/SRV/UAV descriptor (nothing to write back on a PC); otherwise the sampler copy.
pub extern "win64" fn descriptor_flush(ptr: usize, ty: u32) {
    COUNTERS.calls.fetch_add(1, Relaxed);
    // A shadowed function of the title that is running calls this: the flush shows in its log.
    if victory_gpu::calllog::active() {
        victory_gpu::calllog::push(victory_gpu::calllog::Call::new(victory_gpu::calllog::FLUSH, [u64::from(ty), 0, 0, 0], ptr as u64, None));
    }
    if ty == 0 {
        COUNTERS.extra[0].fetch_add(1, Relaxed);
        return;
    }
    COUNTERS.extra[1].fetch_add(1, Relaxed);
    if ty > 1 {
        COUNTERS.extra[2].fetch_add(1, Relaxed);
    }
    let base = BASE.load(Relaxed);
    // SAFETY: the title's own globals, in the mapped image, read as the original did; the device object's table slot
    // is called with the original's arguments (1 descriptor, destination, source, heap type 1).
    unsafe {
        let device = std::ptr::read_volatile((base + DEVICE) as *const usize);
        let delta = std::ptr::read_volatile((base + DELTA) as *const usize);
        let table = std::ptr::read(device as *const usize);
        let copy: CopySimple = std::mem::transmute(std::ptr::read((table + COPY_SLOT) as *const usize));
        copy(device, 1, ptr.wrapping_add(delta), ptr, 1);
    }
}
