//! `VICTORY_RENDER_SCALE=<factor>`: the Series S scene drawn at another
//! fraction of its 1920x1080 output (stock 2/3, 1280x720; 0.5 gives
//! 960x540), for cards too slow for the stock size (GTX 970). The output,
//! the UI and the upscale (the title's own, or our stretch) stay as they
//! are; the upscale reads the render size from its dispatch.
//!
//! The title asks its upscaler object for the scene size (vtable slot 8,
//! `(this, &w, &h, out_w, out_h)`) and has two of them, both multiplying the
//! output size by a scale: the FidelityFX one loads 2/3 from a constant that
//! about 50 other readers share, so its load is pointed at a literal of ours
//! written over the operand of the branch Series S never takes (Series X's
//! native 1.0); the temporal one stores 2/3 as an immediate (the same field
//! `native_1440p.rs` patches for Series X), clamped to [0.2, 1] where it is
//! read. No dynamic resolution is involved. Every field is checked against
//! the retail bytes first: another build, or an image already patched there,
//! is left alone.
//!
//! shortcut: Series S only (on Series X the patched literal would be read as
//! an address); jitter and other tuning keyed to 2/3 are not touched.

unsafe extern "system" {
    fn VirtualProtect(addr: *mut u8, size: usize, protect: u32, old: *mut u32) -> i32;
}

/// `vmovss xmm0,[rip+native]; jmp +8; vmovss xmm0,[rip+scaled]` of the
/// FidelityFX upscaler's scene-size routine (0x28EF680).
const FFX_SITE: usize = 0x028E_F6A8;
const FFX_STOCK: [u8; 18] = [
    0xc5, 0xfa, 0x10, 0x05, 0x28, 0x78, 0x6d, 0x03, 0xeb, 0x08, 0xc5, 0xfa, 0x10, 0x05, 0xa2, 0xe2, 0x86, 0x03,
];
/// The temporal upscaler's `mov dword [rcx+0x90], 2/3` immediate (in 0x28F1E70).
const TEMPORAL_SCALE: usize = 0x028F_1E7E;
const TEMPORAL_STOCK: [u8; 4] = [0xab, 0xaa, 0x2a, 0x3f];

/// Reads `VICTORY_RENDER_SCALE` and patches the mapped image; `console_s`
/// is whether the run is the Series S profile.
pub fn install(base: usize, size: usize, console_s: bool) {
    let Ok(text) = std::env::var("VICTORY_RENDER_SCALE") else { return };
    let Some(scale) = text.trim().parse::<f32>().ok().filter(|s| (0.2..=1.0).contains(s)) else {
        eprintln!("VIctory: VICTORY_RENDER_SCALE={text}: a factor from 0.2 to 1 is wanted; left alone");
        return;
    };
    if !console_s {
        eprintln!("VIctory: VICTORY_RENDER_SCALE is for the Series S profile only; left alone");
        return;
    }
    if size < TEMPORAL_SCALE + 4 {
        return;
    }
    // SAFETY: both ranges lie inside the mapped image (checked above).
    let (ffx, temporal) = unsafe {
        (
            std::slice::from_raw_parts((base + FFX_SITE) as *const u8, FFX_STOCK.len()),
            std::slice::from_raw_parts((base + TEMPORAL_SCALE) as *const u8, 4),
        )
    };
    if ffx != FFX_STOCK || temporal != TEMPORAL_STOCK {
        eprintln!("VIctory: VICTORY_RENDER_SCALE: not the build these offsets are for; left alone");
        return;
    }
    let bits = scale.to_le_bytes();
    // The literal takes the 4 operand bytes of the native load (at +4); the
    // scaled load (8 bytes at +10, ending at +18) reads it: -14.
    let mut site = FFX_STOCK;
    site[4..8].copy_from_slice(&bits);
    site[14..18].copy_from_slice(&(-14_i32).to_le_bytes());
    write(base + FFX_SITE, &site);
    write(base + TEMPORAL_SCALE, &bits);
    eprintln!(
        "VIctory: Series S scene at {scale} of the output ({}x{}) (VICTORY_RENDER_SCALE)",
        (1920.0 * scale) as u32,
        (1080.0 * scale) as u32
    );
}

fn write(at: usize, bytes: &[u8]) {
    let target = at as *mut u8;
    let mut old = 0u32;
    // SAFETY: a range of the mapped image checked by the caller; made
    // writable for the copy and put back; no title code runs yet.
    unsafe {
        VirtualProtect(target, bytes.len(), 0x40, &mut old);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len());
        VirtualProtect(target, bytes.len(), old, &mut old);
    }
}
