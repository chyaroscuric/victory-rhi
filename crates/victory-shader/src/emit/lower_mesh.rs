//! Mesh emulation's part of the lowering (`meshemu.rs`): whether the host
//! runs mesh shaders, and the stores an emulated mesh program makes instead
//! of its mesh outputs. A child of `lower`, to reach `Lower`'s fields.

use super::super::bitcode::{Attr, Bin, V};
use super::super::container::SigElement;
use super::{Lower, Val};

/// Whether the host gives pixel shaders barycentrics (`SV_Barycentrics`;
/// GeForce cards before the RTX 20 series do not). Without them a pixel
/// shader reads them from [`BARY_NAME`] inputs in rows [`BARY_ROW`] and the
/// one after (one per interpolation mode), which the mesh emulation's vertex
/// shader writes; other vertex shaders do not, and their pipelines are
/// refused as before. Part of the translation.
static HOST_BARY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// The semantic of barycentrics a vertex shader passes ([`HOST_BARY`]).
pub const BARY_NAME: &str = "VICTORYBARY";
/// The first of the two rows they take: the last two a signature has, out
/// of the title's way.
pub const BARY_ROW: u32 = 30;

/// Tells the translator whether the host gives pixel shaders barycentrics.
pub fn set_host_barycentrics(on: bool) {
    HOST_BARY.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn host_barycentrics() -> bool {
    HOST_BARY.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether the host runs mesh shaders (else mesh programs are translated
/// as compute programs that write their outputs to a buffer, drawn by
/// `meshemu.rs`). Part of the translation: the shader cache keys
/// on it ([`super::super::translation_fingerprint`]).
static HOST_MESH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Tells the translator whether the host device runs mesh shaders.
pub fn set_host_mesh_shaders(on: bool) {
    HOST_MESH.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn host_mesh_shaders() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_HOST_MESH.get() {
        return on;
    }
    HOST_MESH.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
thread_local! {
    /// A test's host mesh support, for its thread only.
    pub(crate) static TEST_HOST_MESH: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}


impl Lower<'_> {
    /// Barycentrics on a host without them ([`HOST_BARY`]): components
    /// `index + 1` of the [`BARY_NAME`] input of interpolation `mode`.
    pub(super) fn passed_barycentric(&mut self, mode: u8, index: u8) -> Val {
        let bary = |e: &SigElement| e.kind == 28 || e.name == BARY_NAME;
        let id = match self.s.inputs.iter().position(|e| bary(e) && (e.interp == mode || e.usage == 0)) {
            Some(id) => id,
            None => {
                let n = self.s.inputs.iter().filter(|e| bary(e)).count() as u32;
                if n >= 2 {
                    return Val::Missing("barycentrics of a third interpolation mode");
                }
                self.s.inputs.push(SigElement {
                    name: String::new(),
                    index: n,
                    kind: 0,
                    comp: 9,
                    interp: mode,
                    row: None,
                    col: 0,
                    cols: 3,
                    usage: 0,
                    half: false,
                });
                self.s.inputs.len() - 1
            }
        };
        let e = &mut self.s.inputs[id];
        if e.col != 0 || e.cols < 3 {
            return Val::Missing("a console barycentrics element without i and j");
        }
        if e.row.is_some_and(|r| r < BARY_ROW) && e.name == BARY_NAME {
            return Val::Missing("passed barycentrics in another row");
        }
        // An ordinary input, in its row by its index.
        e.kind = 0;
        e.name = BARY_NAME.into();
        e.row = Some(BARY_ROW + e.index);
        e.interp = mode;
        self.load_any_input(id, index + 1)
    }

    /// Mesh: primitive `prim`'s three vertex numbers: `emitIndices`, or,
    /// emulated, one dword of them in the group's outputs.
    pub(super) fn indices_out(&mut self, prim: V, indices: [V; 3]) {
        let c = self.cur;
        let void = self.s.t.void;
        let Some(layout) = self.s.mesh_layout else {
            let mut args = vec![prim];
            args.extend(indices);
            self.s
                .op(c, "emitIndices", Attr::NoUnwind, void, 169, &args);
            return;
        };
        let mut packed = indices[0];
        for (k, &i) in indices.iter().enumerate().skip(1) {
            let shift = self.s.m.i32(10 * k as u32);
            let i = self.s.m.bin(c, Bin::Shl, i, shift);
            packed = self.s.m.bin(c, Bin::Or, packed, i);
        }
        let base = self.s.m.i32(layout.index_base());
        let at = self.s.m.bin(c, Bin::Add, base, prim);
        self.mesh_out(at, packed);
    }

    /// Mesh emulation: stores `value` at dword `at` of this group's outputs
    /// ([`super::super::shader::MeshLayout`]).
    pub(super) fn mesh_out(&mut self, at: V, value: V) {
        let layout = self.s.mesh_layout.expect("an emulated mesh program");
        let group = match self.mesh_group_at {
            Some(g) => g,
            None => {
                let e = self.s.entry;
                let (i32t, zero) = (self.s.t.i32, self.s.m.i32(0));
                let gid = self.s.op(e, "groupId.i32", Attr::ReadNone, i32t, 94, &[zero]);
                let size = self.s.m.i32(layout.group_dwords());
                let g = self.s.m.bin(e, Bin::Mul, gid, size);
                self.mesh_group_at = Some(g);
                g
            }
        };
        let c = self.cur;
        let dword = self.s.m.bin(c, Bin::Add, group, at);
        let two = self.s.m.i32(2);
        let byte = self.s.m.bin(c, Bin::Shl, dword, two);
        let h = self.s.root_uav_handle(super::super::shader::SLOT_MESH_OUT);
        let iu = self.s.m.undef(self.s.t.i32);
        let mask = self.s.m.i8(1);
        let align = self.s.m.i32(4);
        let void = self.s.t.void;
        self.s.op(
            c,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            void,
            140,
            &[h, byte, iu, value, iu, iu, iu, mask, align],
        );
    }

}
