//! Mesh emulation for hosts without mesh shaders (the GTX 900 series and
//! older, `set_host_mesh_shaders(false)`): a mesh program is translated as
//! a compute program of the same group size that writes each group's
//! vertices, primitives and per-primitive outputs to the root UAV
//! `u<SLOT_MESH_OUT>` ([`MeshLayout`]), and the host draws them with the
//! vertex shader made here and the title's pixel shader, as a triangle
//! list of `max_primitives * 3` vertices and one instance per group, with
//! no index buffer (an indirect draw's record is then the dispatch's group
//! count and a constant).
//!
//! Vertex `n` of instance `g` is corner `n % 3` of primitive `n / 3` of
//! group `g`. A culled
//! primitive (or one past the program's count, which every lane culls
//! first) has the vertex numbers 0, 0, 0: three equal positions, no area.
//! Per-primitive outputs are read for every corner, so each triangle has
//! its own (the host takes a flat value from the first corner).
//!
//! The vertex shader reads the buffer through a UAV too, so the host keeps
//! it in one state and puts a UAV barrier between the dispatch and the
//! draw.

use super::bitcode::{Attr, Bin, Term, V};
use super::container::SigElement;
use super::shader::{MeshLayout, SLOT_MESH_OUT, Shader, flags};
use crate::ShaderError;

/// The vertex shader that draws an emulated mesh program's outputs: its
/// output signature is `outputs` (per vertex) and `prims` (per primitive)
/// with their registers, which the title's pixel shader links with.
pub(super) fn build(
    layout: MeshLayout,
    outputs: Vec<SigElement>,
    prims: Vec<SigElement>,
) -> Result<Vec<u8>, ShaderError> {
    let unsupported = |what| ShaderError::Unsupported { offset: 0, what };
    if layout.max_primitives == 0 || layout.max_vertices == 0 {
        return Err(unsupported("an emulated mesh program without vertices or primitives"));
    }
    // The pixel shader reads both sets from one register space.
    let rows = |els: &[SigElement]| els.iter().filter_map(|e| e.row).collect::<Vec<_>>();
    let (vrows, prows) = (rows(&outputs), rows(&prims));
    if vrows.iter().any(|r| prows.contains(r)) {
        return Err(unsupported(
            "an emulated mesh program whose per-primitive outputs share registers with its vertex outputs",
        ));
    }
    let mut s = Shader::new(false);
    let id = |name: &str, kind, row| SigElement {
        name: name.into(),
        index: 0,
        kind,
        comp: 5,
        interp: 0,
        row: Some(row),
        col: 0,
        cols: 1,
        // (As the translated vertex shaders declare them.)
        usage: 0,
        half: false,
    };
    s.inputs = vec![id("SV_VertexID", 1, 0), id("SV_InstanceID", 2, 1)];
    // Every column of every element is written (from the buffer).
    let mut all: Vec<(SigElement, bool)> = outputs.into_iter().map(|e| (e, false)).collect();
    all.extend(prims.into_iter().map(|e| (e, true)));
    // In register order: the container's table lists them so (`container::
    // signature`), and the validator of Windows SDK 10.0.26100 wants the
    // module's list in the same order.
    all.sort_by_key(|(e, _)| (e.row.unwrap_or(u32::MAX), e.col));
    // A row whose elements differ in interpolation (an integer packed beside
    // a float: the title's packing, which mesh outputs may have) is declared
    // constant throughout, as a vertex shader's rows must agree. The pixel
    // shader's own inputs say how it interpolates; this is only the label.
    let rows: Vec<u32> = all.iter().filter_map(|(e, _)| e.row).collect();
    for row in rows {
        let modes = all.iter().filter(|(e, _)| e.row == Some(row)).map(|(e, _)| e.interp);
        if modes.clone().any(|m| m != modes.clone().next().unwrap_or(0)) {
            for (e, _) in all.iter_mut().filter(|(e, _)| e.row == Some(row)) {
                e.interp = 1;
            }
        }
    }
    for (e, primitive) in &mut all {
        e.usage = (1u8 << e.cols) - 1;
        if *primitive {
            e.interp = 1;
        }
    }
    // Barycentrics for pixel shaders on a host without them
    // (`lower_mesh.rs`): one element per interpolation mode, each corner's
    // own weight 1.
    let bary = !super::lower::host_barycentrics();
    if bary {
        if all.iter().any(|(e, _)| e.row.is_some_and(|r| r >= super::lower::BARY_ROW)) {
            return Err(unsupported("an emulated mesh program with outputs in the barycentrics' rows"));
        }
        for (n, interp) in [(0u32, 2u8), (1, 4)] {
            all.push((
                SigElement {
                    name: super::lower::BARY_NAME.into(),
                    index: n,
                    kind: 0,
                    comp: 9,
                    interp,
                    row: Some(super::lower::BARY_ROW + n),
                    col: 0,
                    cols: 3,
                    usage: 7,
                    half: false,
                },
                false,
            ));
        }
    }
    s.outputs = all.iter().map(|(e, _)| e.clone()).collect();
    s.flags |= flags::UAVS_EVERY_STAGE;
    let b = s.entry;
    let i32t = s.t.i32;
    let iu = s.m.undef(i32t);
    let k = |s: &mut Shader, n: u32| s.m.i32(n);

    let args = [k(&mut s, 0), k(&mut s, 0), s.m.i8(0), iu];
    let vid = s.op(b, "loadInput.i32", Attr::ReadNone, i32t, 4, &args);
    let args = [k(&mut s, 1), k(&mut s, 0), s.m.i8(0), iu];
    let group = s.op(b, "loadInput.i32", Attr::ReadNone, i32t, 4, &args);
    let three = k(&mut s, 3);
    let prim = s.m.bin(b, Bin::UDiv, vid, three);
    let back = s.m.bin(b, Bin::Mul, prim, three);
    let corner = s.m.bin(b, Bin::Sub, vid, back);
    let size = k(&mut s, layout.group_dwords());
    let group_at = s.m.bin(b, Bin::Mul, group, size);

    let h = s.root_uav_handle(SLOT_MESH_OUT);
    // Four dwords from dword `at` (a row).
    let load = |s: &mut Shader, at: V| -> V {
        let two = s.m.i32(2);
        let byte = s.m.bin(b, Bin::Shl, at, two);
        let (iu, mask, align) = (s.m.undef(s.t.i32), s.m.i8(15), s.m.i32(4));
        let res = s.t.res_ret;
        s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, res, 139, &[h, byte, iu, mask, align])
    };
    let one = |s: &mut Shader, at: V| -> V {
        let two = s.m.i32(2);
        let byte = s.m.bin(b, Bin::Shl, at, two);
        let (iu, mask, align) = (s.m.undef(s.t.i32), s.m.i8(1), s.m.i32(4));
        let res = s.t.res_ret;
        let r = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, res, 139, &[h, byte, iu, mask, align]);
        s.m.extract(b, r, 0)
    };

    // This corner's vertex number in the group.
    let index_base = k(&mut s, layout.index_base());
    let at = s.m.bin(b, Bin::Add, group_at, index_base);
    let at = s.m.bin(b, Bin::Add, at, prim);
    let packed = one(&mut s, at);
    let packed = s.m.cast(b, super::bitcode::Cast::Bitcast, packed, i32t);
    let ten = k(&mut s, 10);
    let shift = s.m.bin(b, Bin::Mul, corner, ten);
    let shifted = s.m.bin(b, Bin::LShr, packed, shift);
    let mask = k(&mut s, 0x3FF);
    let vertex = s.m.bin(b, Bin::And, shifted, mask);
    // The vertex's and the primitive's first dwords.
    let vsize = k(&mut s, layout.vertex_dwords);
    let v_at = s.m.bin(b, Bin::Mul, vertex, vsize);
    let v_at = s.m.bin(b, Bin::Add, group_at, v_at);
    let psize = k(&mut s, layout.prim_dwords);
    let p_at = s.m.bin(b, Bin::Mul, prim, psize);
    let prim_base = k(&mut s, layout.prim_base());
    let p_at = s.m.bin(b, Bin::Add, p_at, prim_base);
    let p_at = s.m.bin(b, Bin::Add, group_at, p_at);

    for (id, (e, primitive)) in all.iter().enumerate() {
        let Some(row) = e.row else {
            continue;
        };
        if bary && e.name == super::lower::BARY_NAME {
            for col in 0..3u32 {
                let k = s.m.i32(col);
                let is = s.m.cmp(b, super::bitcode::pred::EQ, corner, k);
                let (one, zero) = (s.m.f32(1.0f32.to_bits()), s.m.f32(0));
                let x = s.m.select(b, is, one, zero);
                let args = [s.m.i32(id as u32), s.m.i32(0), s.m.i8(col as u8), x];
                let void = s.t.void;
                s.op(b, "storeOutput.f32", Attr::NoUnwind, void, 5, &args);
            }
            continue;
        }
        let (start, row0) = if *primitive {
            (p_at, layout.prim_row0)
        } else {
            (v_at, layout.vertex_row0)
        };
        let off = k(&mut s, (row - row0) * 4);
        let at = s.m.bin(b, Bin::Add, start, off);
        let r = load(&mut s, at);
        for col in 0..e.cols {
            let x = s.m.extract(b, r, u32::from(e.col + col));
            let (name, x) = if e.comp == 9 {
                ("storeOutput.f32", x)
            } else {
                let x = s.m.cast(b, super::bitcode::Cast::Bitcast, x, i32t);
                ("storeOutput.i32", x)
            };
            let args = [k(&mut s, id as u32), k(&mut s, 0), s.m.i8(col), x];
            let void = s.t.void;
            s.op(b, name, Attr::NoUnwind, void, 5, &args);
        }
    }
    s.m.terminate(b, Term::Ret);
    Ok(s.finish())
}

/// [`MeshEmu::vs`](super::MeshEmu::vs) made again for this pixel shader (a
/// DXIL container): D3D12 refuses a pipeline whose vertex outputs
/// interpolate differently from the pixel shader's inputs of the same
/// semantic (`nointerpolation`, or the constant mode `attributeAtVertex`
/// needs), so each output the pixel shader reads takes its mode. The
/// per-primitive outputs stay constant.
pub fn vertex_shader_for(emu: &super::MeshEmu, ps: &[u8]) -> Result<Vec<u8>, ShaderError> {
    use crate::dxbc::{Container, FourCC};
    let unsupported = |what| ShaderError::Unsupported { offset: 0, what };
    let missing = || ShaderError::Malformed("a shader container without signatures");
    let vs = Container::parse(&emu.vs)?;
    let mut outs = super::signature(vs.part(FourCC::OSG1).ok_or_else(missing)?.data)?;
    let psv = vs.part(FourCC::PSV0).ok_or_else(missing)?;
    super::signature_interpolation(psv.data, false, &mut outs)?;
    let ps = Container::parse(ps)?;
    let mut ins = super::signature(ps.part(FourCC::ISG1).ok_or_else(missing)?.data)?;
    let psv = ps.part(FourCC::PSV0).ok_or_else(missing)?;
    super::signature_interpolation(psv.data, true, &mut ins)?;
    // Per-vertex or per-primitive follows from the layout's register ranges.
    let l = emu.layout;
    let span = |row0: u32, dwords: u32, row: u32| row >= row0 && row < row0 + dwords / 4;
    outs.retain(|e| e.name != super::lower::BARY_NAME);
    let (mut vertex, mut prims) = (Vec::new(), Vec::new());
    for e in outs {
        let row = e.row.ok_or(unsupported("an unallocated mesh output"))?;
        match (span(l.vertex_row0, l.vertex_dwords, row), span(l.prim_row0, l.prim_dwords, row)) {
            (true, false) => vertex.push(e),
            (false, true) => prims.push(e),
            _ => return Err(unsupported("a mesh output whose register is in both ranges")),
        }
    }
    // The mode of the pixel input of the same semantic, if it has one.
    let read = |e: &SigElement| {
        ins.iter()
            .find(|i| {
                i.row.is_some() && i.kind == e.kind && i.index == e.index && i.name.eq_ignore_ascii_case(&e.name)
            })
            .map(|i| i.interp)
            .filter(|&m| m != 0)
    };
    let modes: Vec<Option<u8>> = vertex.iter().map(read).collect();
    let rows: Vec<(Option<u32>, Option<u8>)> = vertex.iter().zip(&modes).map(|(e, m)| (e.row, *m)).collect();
    for (e, m) in vertex.iter_mut().zip(&modes) {
        // An output the pixel shader does not read follows the others of
        // its row, which stays one mode.
        let follow = m.or_else(|| rows.iter().find(|(r, m)| *r == e.row && m.is_some()).and_then(|(_, m)| *m));
        if let Some(m) = follow {
            e.interp = m;
        }
    }
    build(l, vertex, prims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dxbc::{Container, FourCC};

    fn element(name: &str, index: u32, kind: u8, comp: u8, row: u32, cols: u8) -> SigElement {
        SigElement {
            name: name.into(),
            index,
            kind,
            comp,
            interp: if kind == 3 { 4 } else if comp == 9 { 2 } else { 1 },
            row: Some(row),
            col: 0,
            cols,
            usage: 0,
            half: false,
        }
    }

    fn layout(outputs: &[SigElement], prims: &[SigElement]) -> MeshLayout {
        MeshLayout::new(outputs, prims, 64, 126)
    }

    /// A vertex shader with the mesh program's outputs on its output side,
    /// in their registers, that the validator (where there is one) accepts.
    #[test]
    fn the_emulation_vertex_shader_has_the_mesh_outputs() {
        // As DXC packs `float4 SV_Position, float4 TEXCOORD0, uint2
        // TEXCOORD1, uint TEXCOORD2` (the last per primitive here, in
        // another row).
        let outputs = vec![
            element("SV_Position", 0, 3, 9, 0, 4),
            element("TEXCOORD", 0, 0, 9, 1, 4),
            element("TEXCOORD", 1, 0, 5, 2, 2),
        ];
        let prims = vec![SigElement { col: 2, ..element("TEXCOORD", 2, 0, 5, 3, 1) }];
        let l = layout(&outputs, &prims);
        assert_eq!((l.vertex_row0, l.vertex_dwords, l.prim_row0, l.prim_dwords), (0, 12, 3, 4));
        assert_eq!(l.group_dwords(), 64 * 12 + 126 + 126 * 4);
        let vs = build(l, outputs.clone(), prims).unwrap();
        if let Ok(path) = std::env::var("VICTORY_MESHEMU_DUMP") {
            std::fs::write(path, &vs).unwrap();
        }
        let c = Container::parse(&vs).unwrap();
        // Program version: vertex (1), shader model 6.6.
        assert_eq!(c.part(FourCC::DXIL).unwrap().data[..4], [0x66, 0, 1, 0]);
        let outs = super::super::signature(c.part(FourCC::OSG1).unwrap().data).unwrap();
        assert_eq!(outs.len(), 4);
        assert_eq!((outs[3].row, outs[1].row), (Some(3), Some(1)));
        #[cfg(windows)]
        if let Ok(mut v) = super::super::validator::Validator::load(
            super::super::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut vs.clone()).unwrap();
        }
    }

    /// A pixel shader that declares `TEXCOORD1` constant makes the vertex
    /// shader's output so, and the others stay as they were.
    #[test]
    fn the_vertex_shader_follows_the_pixel_shaders_interpolation() {
        let outputs = vec![
            element("SV_Position", 0, 3, 9, 0, 4),
            element("TEXCOORD", 0, 0, 9, 1, 4),
            element("TEXCOORD", 1, 0, 9, 2, 2),
        ];
        let prims = vec![element("TEXCOORD", 2, 0, 5, 3, 1)];
        let l = layout(&outputs, &prims);
        let vs = build(l, outputs.clone(), prims.clone()).unwrap();
        let emu = crate::emit::MeshEmu { layout: l, vs: vs.clone() };
        let interps = |vs: &[u8]| {
            let c = Container::parse(vs).unwrap();
            let mut outs = super::super::signature(c.part(FourCC::OSG1).unwrap().data).unwrap();
            let psv = c.part(FourCC::PSV0).unwrap();
            super::super::vertex_output_interpolation(psv.data, &mut outs).unwrap();
            outs.iter().map(|e| (e.name.clone(), e.index, e.interp)).collect::<Vec<_>>()
        };
        let before = interps(&vs);
        assert!(before.contains(&("TEXCOORD".into(), 1, 2)), "{before:?}");
        let mut p = Shader::new(true);
        p.inputs = vec![
            SigElement { usage: 15, ..element("SV_Position", 0, 3, 9, 0, 4) },
            SigElement { usage: 15, ..element("TEXCOORD", 0, 0, 9, 1, 4) },
            SigElement { usage: 3, interp: 1, ..element("TEXCOORD", 1, 0, 9, 2, 2) },
        ];
        let b = p.entry;
        p.m.terminate(b, Term::Ret);
        let ps = p.finish();
        let mut same = vertex_shader_for(&emu, &ps).unwrap();
        let after = interps(&same);
        assert!(after.contains(&("TEXCOORD".into(), 1, 1)), "{after:?}");
        assert!(after.contains(&("TEXCOORD".into(), 0, 2)), "{after:?}");
        assert!(after.contains(&("TEXCOORD".into(), 2, 1)), "{after:?}");
        #[cfg(windows)]
        if let Ok(mut v) = super::super::validator::Validator::load(
            super::super::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut same).unwrap();
        }
    }

    #[test]
    fn shared_registers_are_refused() {
        let outputs = vec![element("SV_Position", 0, 3, 9, 0, 4)];
        let prims = vec![element("TEXCOORD", 0, 0, 5, 0, 1)];
        assert!(build(layout(&outputs, &prims), outputs, prims).is_err());
    }
}

