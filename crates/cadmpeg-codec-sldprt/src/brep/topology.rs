// SPDX-License-Identifier: Apache-2.0
//! Typed topology record parsing ([spec §5](https://github.com/cadmpeg/cadmpeg/blob/main/docs/formats/sldprt.md#4-typed-topology-records)).
//!
//! Six fixed-width record families live at Parasolid stream scope and form the
//! B-rep chain
//!
//! ```text
//! bridge 00 0e .refs[4] -> compact surface carrier
//!              .refs[2] -> loop head 00 0f
//!                            .refs[1] -> coedge 00 11 ring (via .refs[3] = next)
//!                                          .refs[6] -> edge-use 00 10 .refs[3] -> compact curve
//!                                          .refs[4] -> vertex-use 00 12 .refs[4] -> world point 00 1d
//! ```
//!
//! Every record opens with `00 TT`, an optional `0xff`, then a big-endian `attr`
//! (u16) and, for most families, an `ordinal`/`seq` (u32). The magic
//! `c2 bc 92 8f 99 6e 00 00` anchors the bridge, edge-use, and vertex-use
//! parses. Records are keyed by `attr` within each stream. Same-site merges
//! preserve partition topology, add missing subordinate deltas records and
//! typed-FACE-selected bridges, and apply deltas point updates. The decoder
//! merges all admitted sites. It keeps the active site's primary identities
//! and qualifies the other sites' identities; without an active site, it
//! qualifies every site's identities.

use std::collections::{HashMap, HashSet};

use cadmpeg_core::decode::{DecodeContext, View};
use cadmpeg_core::CodecError;
use cadmpeg_ir::topology::Sense;

use crate::layout::world_point as world_pt;

mod rejection;
pub(crate) use rejection::Admitted;
pub(super) use rejection::{admit_referenced, rejection_json};

/// The magic anchoring magic-bearing topology records ([spec §5](https://github.com/cadmpeg/cadmpeg/blob/main/docs/formats/sldprt.md#4-typed-topology-records)).
const MAGIC: [u8; 8] = [0xc2, 0xbc, 0x92, 0x8f, 0x99, 0x6e, 0x00, 0x00];

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Bridge {
    pub(super) attr: u16,
    pub(super) refs: [u16; 5],
    pub(super) sequence: u32,
    pub(super) sense: Sense,
    pub(super) owner: Option<u16>,
    pub(super) offset: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub(in crate::brep) struct Loop {
    pub(super) attr: u16,
    pub(super) refs: [u16; 4],
    pub(super) offset: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct EdgeUse {
    pub(super) attr: u16,
    pub(super) references: EdgeReferences,
    pub(super) sequence: u32,
    pub(super) offset: usize,
}

/// Bare edge-use cells or the curve-only compact layout.
#[derive(Debug, Clone, Eq)]
pub(in crate::brep) enum EdgeReferences {
    Bare([u16; 6]),
    Compact { curve: u16 },
}

impl PartialEq for EdgeReferences {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bare(left), Self::Bare(right)) => left == right,
            (Self::Compact { curve: left }, Self::Compact { curve: right }) => left == right,
            (Self::Bare(refs), Self::Compact { curve })
            | (Self::Compact { curve }, Self::Bare(refs)) => {
                // Candidate equivalence treats absent compact cells as null bare cells.
                refs[3] == *curve && [refs[0], refs[1], refs[2], refs[4], refs[5]] == [0; 5]
            }
        }
    }
}

impl EdgeReferences {
    pub(super) fn canonical(&self) -> Option<u16> {
        match self {
            Self::Bare(refs) => Some(refs[0]),
            Self::Compact { .. } => None,
        }
    }

    pub(super) fn curve(&self) -> u16 {
        match self {
            Self::Bare(refs) => refs[3],
            Self::Compact { curve } => *curve,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Coedge {
    pub(super) attr: u16,
    pub(super) refs: [u16; 9],
    pub(super) sense: Sense,
    pub(super) offset: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub(in crate::brep) struct VertexUse {
    pub(super) attr: u16,
    pub(super) refs: [u16; 5],
    pub(super) sequence: u32,
    pub(super) offset: usize,
    /// The own tolerance of a tolerant vertex, in metres.
    pub(super) tolerance_m: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Point {
    attr: u16,
    refs: Vec<u16>,
    pub(super) xyz_m: [f64; 3],
    pub(crate) xyz_offset: usize,
    pub(crate) offset: usize,
}

/// Marker of a vertex coedge: the single coedge of an isolated-vertex loop.
const VERTEX_COEDGE_MARKER: u8 = 0x3f;

fn parse_sense(marker: u8) -> Option<Sense> {
    match marker {
        0x2b => Some(Sense::Forward),
        0x2d => Some(Sense::Reversed),
        _ => None,
    }
}

/// Read the fixed reference cell count of a topology family.
fn refs_be<const N: usize>(buf: &[u8], at: usize) -> Option<[u16; N]> {
    let mut out = [0; N];
    for (index, reference) in out.iter_mut().enumerate() {
        *reference = View::u16_be_at(buf, at + 2 * index)?;
    }
    Some(out)
}

fn refs_tripled<const N: usize>(buf: &[u8], at: usize) -> Option<[u16; N]> {
    let mut out = [0; N];
    for (index, reference) in out.iter_mut().enumerate() {
        let p = at + index * 3;
        if buf.get(p + 2) != Some(&1) {
            return None;
        }
        *reference = View::u16_be_at(buf, p)?;
    }
    Some(out)
}

/// Advance past the tag and an optional `0xff` byte, returning the body start.
fn body_start(buf: &[u8], off: usize, tag_lo: u8) -> Option<usize> {
    if buf.get(off) != Some(&0x00) || buf.get(off + 1) != Some(&tag_lo) {
        return None;
    }
    let mut p = off + 2;
    if buf.get(p) == Some(&0xff) {
        p += 1;
    }
    Some(p)
}

fn attr_at(buf: &[u8], p: usize) -> Option<u16> {
    let a = View::u16_be_at(buf, p)?;
    if a == 0 {
        None
    } else {
        Some(a)
    }
}

/// Bridge `00 0e`: 37-byte body, magic at body+8, `refs[5]` at body+16,
/// marker at body+26. `refs[4]` = surface carrier, `refs[2]` = loop head.
/// The deltas form stores the owner as a `[hi][lo][01]` triple, so the magic
/// sits at body+9 and the five refs follow as triples with the marker after.
fn parse_bridge(buf: &[u8], off: usize) -> Option<Bridge> {
    parse_bridge_with(buf, off, false)
}

/// The same record with the tolerance of a tolerant face in the place of the
/// magic. The scan keeps it only when a loop names it as owner.
fn parse_bridge_with(buf: &[u8], off: usize, tolerant: bool) -> Option<Bridge> {
    let p = body_start(buf, off, 0x0e)?;
    if buf.get(p + 8) == Some(&1) && tolerance_field_at(buf, p + 9, tolerant) {
        let attr = attr_at(buf, p)?;
        let sequence = View::u32_be_at(buf, p + 2)?;
        let owner = View::u16_be_at(buf, p + 6)?;
        let refs = refs_tripled::<5>(buf, p + 17)?;
        let marker = *buf.get(p + 32)?;
        return Some(Bridge {
            attr,
            sequence,
            refs,
            sense: parse_sense(marker)?,
            owner: (owner > 1).then_some(owner),
            offset: off,
        });
    }
    if p + 37 > buf.len() || !tolerance_field_at(buf, p + 8, tolerant) {
        return None;
    }
    let attr = attr_at(buf, p)?;
    let sequence = View::u32_be_at(buf, p + 2)?;
    let owner = View::u16_be_at(buf, p + 6)?;
    let tripled = (0..5).all(|index| buf.get(p + 18 + index * 3) == Some(&1));
    let (refs, marker) = if tripled {
        (refs_tripled::<5>(buf, p + 16)?, *buf.get(p + 31)?)
    } else {
        (refs_be::<5>(buf, p + 16)?, *buf.get(p + 26)?)
    };
    Some(Bridge {
        attr,
        sequence,
        refs,
        sense: parse_sense(marker)?,
        owner: (owner > 1).then_some(owner),
        offset: off,
    })
}

/// Loop head `00 0f`: minimal 14-byte body, no magic, `refs[4]` at body+6.
/// `refs[1]` = first coedge, `refs[2]` = owning bridge, `refs[3]` = next sibling.
fn parse_loop(buf: &[u8], off: usize) -> Option<Loop> {
    let p = body_start(buf, off, 0x0f)?;
    if p + 14 > buf.len() {
        return None;
    }
    let attr = attr_at(buf, p)?;
    let refs = refs_tripled::<4>(buf, p + 6).or_else(|| refs_be::<4>(buf, p + 6))?;
    Some(Loop {
        attr,
        refs,
        offset: off,
    })
}

/// Return all syntactically valid edge-use readings at one offset.
///
/// A prefixed edge-use does not carry the complete six-cell array in the
/// compact form. The third post-magic cell is the support-curve carrier, so
/// preserve that field in the compact variant. The missing
/// canonical-coedge slot is resolved from the coedge table by the graph walk.
fn parse_edge_use_candidates(buf: &[u8], off: usize) -> Vec<EdgeUse> {
    parse_edge_use_candidates_with(buf, off, false)
}

/// The same readings with the tolerance of a tolerant edge in the place of the
/// magic. The scan keeps a reading only when a coedge names the edge.
fn parse_edge_use_candidates_with(buf: &[u8], off: usize, tolerant: bool) -> Vec<EdgeUse> {
    let Some(p) = body_start(buf, off, 0x10) else {
        return Vec::new();
    };
    if p + 28 > buf.len() {
        return Vec::new();
    }
    let Some(attr) = attr_at(buf, p) else {
        return Vec::new();
    };
    let Some(sequence) = View::u32_be_at(buf, p + 2) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if tolerance_field_at(buf, p + 8, tolerant) {
        if let Some(refs) = refs_be::<6>(buf, p + 16) {
            out.push(EdgeUse {
                attr,
                sequence,
                references: EdgeReferences::Bare(refs),
                offset: off,
            });
        }
    }

    let magic_end = (p + 16).min(buf.len().checked_sub(MAGIC.len()).map_or(0, |end| end));
    for magic in p + 9..=magic_end {
        if !tolerance_field_at(buf, magic, tolerant) {
            continue;
        }
        let q = magic + MAGIC.len();
        for prefix_first in [true, false] {
            let mut decoded = Vec::new();
            let mut at = q;
            while decoded.len() < 8 {
                let (matches, reference_at) = if prefix_first {
                    // `[01][hi][lo]` triples.
                    (buf.get(at) == Some(&1), at + 1)
                } else {
                    // `[hi][lo][01]` triples.
                    (buf.get(at + 2) == Some(&1), at)
                };
                if !matches {
                    break;
                }
                let Some(reference) = View::u16_be_at(buf, reference_at) else {
                    break;
                };
                decoded.push(reference);
                at += 3;
            }
            if decoded.len() >= 3 {
                out.push(EdgeUse {
                    attr,
                    sequence,
                    references: EdgeReferences::Compact { curve: decoded[2] },
                    offset: off,
                });
            }
        }
    }
    out.dedup();
    out
}

/// Edge-use `00 10`: 28-byte body, magic at body+8, `refs[6]` at body+16.
/// `refs[0]` = canonical forward coedge when the bare record stores one;
/// `refs[3]` = support curve carrier. The compact layout has no canonical-coedge slot.
///
/// Coedge `00 11`: 21-byte body, no magic, `refs[9]` at body+2, marker at
/// body+20. `refs[1]` = owning loop, `refs[3]` = next coedge, `refs[4]` = start
/// vertex-use, `refs[5]` = twin coedge, `refs[6]` = edge-use.
fn parse_coedge_candidates(buf: &[u8], off: usize) -> Vec<Coedge> {
    let Some(p) = body_start(buf, off, 0x11) else {
        return Vec::new();
    };
    if p + 21 > buf.len() {
        return Vec::new();
    }
    let Some(attr) = attr_at(buf, p) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let (Some(refs), Some(marker)) = (refs_be::<9>(buf, p + 2), buf.get(p + 20).copied()) {
        if let Some(sense) = parse_sense(marker) {
            out.push(Coedge {
                attr,
                refs,
                sense,
                offset: off,
            });
        }
    }
    if let (Some(refs), Some(marker)) = (refs_tripled::<9>(buf, p + 2), buf.get(p + 29).copied()) {
        if let Some(sense) = parse_sense(marker) {
            out.push(Coedge {
                attr,
                refs,
                sense,
                offset: off,
            });
        }
    }
    out.dedup();
    out
}

/// Whether the eight bytes at `at` hold the tolerance field of a node that the
/// reading expects: the null real for the null-tolerance reading, and a set
/// tolerance for the tolerant reading.
fn tolerance_field_at(buf: &[u8], at: usize, tolerant: bool) -> bool {
    if tolerant {
        set_tolerance_at(buf, at)
    } else {
        buf.get(at..at + MAGIC.len()) == Some(MAGIC.as_slice())
    }
}

/// Reference cells that a vertex-use may hold after its point cell.
const EXTRA_VERTEX_CELLS: usize = 3;

/// Smallest tolerance, in metres, that the scan accepts for a tolerant vertex.
const MIN_VERTEX_TOLERANCE_M: f64 = 1e-12;

/// Largest tolerance, in metres, that the scan accepts for a tolerant vertex.
/// Larger values are far above the modelling resolution and are more likely
/// bytes of another field.
const MAX_VERTEX_TOLERANCE_M: f64 = 1e-2;

/// Whether the eight bytes at `at` are the tolerance of a tolerant node, in
/// metres. A node that has no own tolerance holds the null real `MAGIC` there.
fn set_tolerance_at(buf: &[u8], at: usize) -> bool {
    View::f64_be_at(buf, at).is_some_and(|tolerance| {
        tolerance.is_finite()
            && (MIN_VERTEX_TOLERANCE_M..=MAX_VERTEX_TOLERANCE_M).contains(&tolerance)
    })
}

/// Vertex coedge `00 11`: the coedge of an isolated-vertex loop. It has the
/// coedge layout, the marker [`VERTEX_COEDGE_MARKER`], and a null twin and edge
/// reference. Returns the attribute and the owning loop attribute.
fn parse_vertex_coedge(buf: &[u8], off: usize) -> Option<(u16, u16)> {
    let p = body_start(buf, off, 0x11)?;
    if p + 21 > buf.len() || buf.get(p + 20) != Some(&VERTEX_COEDGE_MARKER) {
        return None;
    }
    let attr = attr_at(buf, p)?;
    let refs = refs_be::<9>(buf, p + 2)?;
    (refs[1] > 1 && refs[5] <= 1 && refs[6] <= 1).then_some((attr, refs[1]))
}

/// Vertex-use `00 12`: 24-byte body, magic at body+16, `refs[5]` at body+6.
/// `refs[4]` = world-point attr.
fn parse_vertex_use(buf: &[u8], off: usize) -> Option<VertexUse> {
    vertex_use_with(buf, off, false)
}

/// The vertex-use of a tolerant vertex. Such a vertex states its own
/// tolerance where the other vertices hold the null real, so [`MAGIC`] is
/// absent. A byte pattern can pass this reading by chance, so the scan keeps
/// the record only when its world point exists.
fn parse_tolerant_vertex_use(buf: &[u8], off: usize) -> Option<VertexUse> {
    vertex_use_with(buf, off, true)
}

fn vertex_use_with(buf: &[u8], off: usize, tolerant: bool) -> Option<VertexUse> {
    let p = body_start(buf, off, 0x12)?;
    if p + 24 > buf.len() {
        return None;
    }
    let attr = attr_at(buf, p)?;
    let sequence = View::u32_be_at(buf, p + 2)?;
    let tolerance_at = |at: usize| tolerance_field_at(buf, at, tolerant);
    // A later schema can add reference cells after the point cell, which moves
    // the tolerance field by two bytes per cell. The tolerance field is a
    // fixed eight-byte pattern, so the null reading finds it unambiguously.
    let plain_tolerance = (0..=EXTRA_VERTEX_CELLS)
        .map(|extra| p + 16 + 2 * extra)
        .find(|at| tolerance_at(*at));
    let tolerance_m;
    let refs = if let Some(at) = plain_tolerance {
        tolerance_m = View::f64_be_at(buf, at).filter(|_| tolerant);
        refs_be::<5>(buf, p + 6)?
    } else {
        let magic = (p + 21
            ..=(p + 32).min(buf.len().checked_sub(MAGIC.len()).map_or(0, |end| end)))
            .find(|at| tolerance_at(*at))?;
        let count = (magic.checked_sub(p + 6)?) / 3;
        if count < 5 || p + 6 + count * 3 != magic {
            return None;
        }
        if !(0..count).all(|index| buf.get(p + 8 + index * 3) == Some(&1)) {
            return None;
        }
        tolerance_m = View::f64_be_at(buf, magic).filter(|_| tolerant);
        refs_tripled::<5>(buf, p + 6)?
    };
    Some(VertexUse {
        attr,
        sequence,
        refs,
        offset: off,
        tolerance_m,
    })
}

/// Below this magnitude a non-zero coordinate in metres is a misread, not noise.
const IMPLAUSIBLE_COORDINATE_M: f64 = 1e-30;
/// Below this magnitude not even the product of three noise terms is a coordinate.
const IMPOSSIBLE_COORDINATE_M: f64 = 1e-60;

/// World point `00 1d`: 38-byte body, no magic, `refs[4]` at body+6, xyz as
/// three big-endian f64 (metres) at body+14.
fn parse_point(
    ctx: &DecodeContext<'_>,
    buf: &[u8],
    off: usize,
    prefixed: bool,
    strict: bool,
) -> Result<Option<Point>, CodecError> {
    let Some(p) = body_start(buf, off, 0x1d) else {
        return Ok(None);
    };
    if p + world_pt::LEN > buf.len() {
        return Ok(None);
    }
    let Some(attr) = attr_at(buf, p) else {
        return Ok(None);
    };
    let (references, reference_count, xyz_at) = if prefixed {
        let mut refs = [0_u16; 16];
        let mut len = 0;
        let mut cursor = p + world_pt::REFS;
        while buf.get(cursor + 2) == Some(&1) && len < refs.len() {
            let Some(reference) = View::u16_be_at(buf, cursor) else {
                return Ok(None);
            };
            refs[len] = reference;
            len += 1;
            cursor += 3;
        }
        if len == 0 {
            return Ok(None);
        }
        (refs, len, cursor)
    } else {
        let Some(references) = refs_be::<4>(buf, p + world_pt::REFS) else {
            return Ok(None);
        };
        let mut refs = [0_u16; 16];
        refs[..4].copy_from_slice(&references);
        (refs, 4, p + world_pt::XYZ)
    };
    if references[0] > 1 {
        return Ok(None);
    }
    let (Some(x), Some(y), Some(z)) = (
        View::f64_be_at(buf, xyz_at),
        View::f64_be_at(buf, xyz_at + 8),
        View::f64_be_at(buf, xyz_at + 16),
    ) else {
        return Ok(None);
    };
    for v in [x, y, z] {
        // Reject exponent-poisoned reads from a misaligned candidate: real part
        // coordinates in metres sit well under this cap.
        if !v.is_finite() || v.abs() > 1e4 {
            return Ok(None);
        }
        // A hosted stream also yields candidates whose doubles are poisoned the other way: a
        // non-zero value below 1e-30 m is not a coordinate (arithmetic noise on a real
        // coordinate stays above 1e-20 m), and such a candidate would replace the real point
        // that the partition stream holds for the same attribute.
        if strict && v != 0.0 && v.abs() < IMPLAUSIBLE_COORDINATE_M {
            return Ok(None);
        }
    }
    let mut refs = ctx.collection_vec(reference_count, "copy Parasolid point references")?;
    refs.extend_from_slice(&references[..reference_count]);

    Ok(Some(Point {
        attr,
        refs,
        xyz_m: [x, y, z],
        xyz_offset: xyz_at,
        offset: off,
    }))
}

/// The topology record tables of one stream, each keyed by `attr`.
#[derive(Default)]
pub(crate) struct Tables {
    bridges: HashMap<u16, Bridge>,
    loops: HashMap<u16, Loop>,
    edge_uses: HashMap<u16, EdgeUse>,
    coedges: HashMap<u16, Coedge>,
    vertex_uses: HashMap<u16, VertexUse>,
    points: HashMap<u16, Point>,
    /// The records that a hosted decode admitted by reference, and why it left
    /// other indices out.
    admission: rejection::AdmissionLog,
    /// Loop heads whose only coedge is a vertex coedge. They keep the sibling
    /// chain of the face intact and have no ring.
    vertex_loops: HashMap<u16, Loop>,
}

impl Tables {
    pub(super) fn vertex_loops(&self) -> &HashMap<u16, Loop> {
        &self.vertex_loops
    }

    fn insert_vertex_loop(
        &mut self,
        ctx: &DecodeContext<'_>,
        record: Loop,
    ) -> Result<(), CodecError> {
        ctx.insert_hash_map(
            &mut self.vertex_loops,
            record.attr,
            record,
            "index Parasolid topology vertex loops",
        )
        .map(|_previous| ())
    }

    pub(super) fn bridges(&self) -> &HashMap<u16, Bridge> {
        &self.bridges
    }

    /// Whether the bridge was admitted by reference rather than by the scan.
    pub(super) fn is_admitted_bridge(&self, attr: u16) -> bool {
        self.admission.is_admitted(0x0e, attr)
    }

    /// Whether the record was admitted by reference.
    pub(super) fn is_admitted(&self, code: u8, index: u16) -> bool {
        self.admission.is_admitted(code, index)
    }

    /// What the second pass did with an index: `admitted`, the reason it left the
    /// index out, or `untried`.
    pub(super) fn admission_word(&self, code: u8, index: u16) -> &'static str {
        self.admission.word(code, index)
    }

    pub(super) fn insert_bridge(
        &mut self,
        ctx: &DecodeContext<'_>,
        record: Bridge,
    ) -> Result<(), CodecError> {
        ctx.insert_hash_map(
            &mut self.bridges,
            record.attr,
            record,
            "index Parasolid topology bridges",
        )
        .map(|_previous| ())
    }

    pub(super) fn loops(&self) -> &HashMap<u16, Loop> {
        &self.loops
    }

    pub(super) fn insert_loop(
        &mut self,
        ctx: &DecodeContext<'_>,
        record: Loop,
    ) -> Result<(), CodecError> {
        ctx.insert_hash_map(
            &mut self.loops,
            record.attr,
            record,
            "index Parasolid topology loops",
        )
        .map(|_previous| ())
    }

    pub(super) fn edge_uses(&self) -> &HashMap<u16, EdgeUse> {
        &self.edge_uses
    }

    fn insert_edge_use(
        &mut self,
        ctx: &DecodeContext<'_>,
        record: EdgeUse,
    ) -> Result<(), CodecError> {
        ctx.insert_hash_map(
            &mut self.edge_uses,
            record.attr,
            record,
            "index Parasolid topology edge uses",
        )
        .map(|_previous| ())
    }

    pub(super) fn coedges(&self) -> &HashMap<u16, Coedge> {
        &self.coedges
    }

    pub(super) fn insert_coedge(
        &mut self,
        ctx: &DecodeContext<'_>,
        record: Coedge,
    ) -> Result<(), CodecError> {
        ctx.insert_hash_map(
            &mut self.coedges,
            record.attr,
            record,
            "index Parasolid topology coedges",
        )
        .map(|_previous| ())
    }

    pub(super) fn vertex_uses(&self) -> &HashMap<u16, VertexUse> {
        &self.vertex_uses
    }

    fn insert_vertex_use(
        &mut self,
        ctx: &DecodeContext<'_>,
        record: VertexUse,
    ) -> Result<(), CodecError> {
        ctx.insert_hash_map(
            &mut self.vertex_uses,
            record.attr,
            record,
            "index Parasolid topology vertex uses",
        )
        .map(|_previous| ())
    }

    pub(crate) fn points(&self) -> &HashMap<u16, Point> {
        &self.points
    }

    /// Index a point. A later record replaces an earlier one, except that a
    /// record whose doubles are misread toward zero replaces nothing.
    fn insert_point(
        &mut self,
        ctx: &DecodeContext<'_>,
        record: Point,
        operation: &'static str,
    ) -> Result<(), CodecError> {
        let misread = record
            .xyz_m
            .iter()
            .any(|value| *value != 0.0 && value.abs() < IMPOSSIBLE_COORDINATE_M);
        if misread && self.points.contains_key(&record.attr) {
            return Ok(());
        }
        ctx.insert_hash_map(&mut self.points, record.attr, record, operation)
            .map(|_previous| ())
    }

    /// Merge deltas without replacing partition topology membership.
    ///
    /// Preserve partition topology for shared identities and add only deltas
    /// bridges selected by the typed FACE ownership set.
    pub(super) fn merge_deltas(
        &mut self,
        ctx: &DecodeContext<'_>,
        mut deltas: Self,
        selected_bridge_attrs: Option<&HashSet<u16>>,
    ) -> Result<(), CodecError> {
        if self.bridges.is_empty() {
            if let Some(selected_bridge_attrs) = selected_bridge_attrs {
                retain_selected_bridges(&mut deltas.bridges, selected_bridge_attrs);
            }
            self.bridges = deltas.bridges;
        } else if let Some(selected_bridge_attrs) = selected_bridge_attrs {
            retain_selected_bridges(&mut deltas.bridges, selected_bridge_attrs);
            merge_missing(
                ctx,
                &mut self.bridges,
                deltas.bridges,
                "merge Parasolid topology bridges",
            )?;
        }
        merge_missing(
            ctx,
            &mut self.loops,
            deltas.loops,
            "merge Parasolid topology loops",
        )?;
        merge_missing(
            ctx,
            &mut self.vertex_loops,
            deltas.vertex_loops,
            "merge Parasolid topology vertex loops",
        )?;
        merge_missing(
            ctx,
            &mut self.edge_uses,
            deltas.edge_uses,
            "merge Parasolid topology edge uses",
        )?;
        merge_missing(
            ctx,
            &mut self.coedges,
            deltas.coedges,
            "merge Parasolid topology coedges",
        )?;
        merge_missing(
            ctx,
            &mut self.vertex_uses,
            deltas.vertex_uses,
            "merge Parasolid topology vertex uses",
        )?;
        for (_, record) in deltas.points.drain() {
            self.insert_point(ctx, record, "merge Parasolid topology points")?;
        }
        Ok(())
    }
}

fn retain_selected_bridges(
    bridges: &mut HashMap<u16, Bridge>,
    selected_bridge_attrs: &HashSet<u16>,
) {
    bridges.retain(|attr, record| {
        selected_bridge_attrs.contains(attr)
            || record
                .owner
                .is_some_and(|owner| selected_bridge_attrs.contains(&owner))
    });
}

fn merge_missing<T>(
    ctx: &DecodeContext<'_>,
    target: &mut HashMap<u16, T>,
    source: HashMap<u16, T>,
    operation: &'static str,
) -> Result<(), CodecError> {
    for (attr, record) in source {
        if !target.contains_key(&attr) {
            ctx.insert_hash_map(target, attr, record, operation)?;
        }
    }
    Ok(())
}

type CandidateMap<T> = HashMap<u16, Vec<T>>;

trait Candidate: PartialEq {
    fn attr(&self) -> u16;
    fn offset(&self) -> usize;
}

impl Candidate for EdgeUse {
    fn attr(&self) -> u16 {
        self.attr
    }
    fn offset(&self) -> usize {
        self.offset
    }
}

impl Candidate for Coedge {
    fn attr(&self) -> u16 {
        self.attr
    }
    fn offset(&self) -> usize {
        self.offset
    }
}
#[derive(Clone, Copy)]
struct CoedgeEvidence<'a> {
    owner: Option<&'a Loop>,
    start: Option<&'a VertexUse>,
    edge: Option<&'a [EdgeUse]>,
    next_owner: Option<bool>,
    previous: bool,
    loop_head: bool,
}

impl CoedgeEvidence<'_> {
    fn flags(self) -> [bool; 7] {
        [
            self.owner.is_some(),
            self.start.is_some(),
            self.edge.is_some(),
            self.next_owner == Some(true),
            self.next_owner.is_some(),
            self.previous,
            self.loop_head,
        ]
    }
}

/// Keep the latest record occurrence for each attribute while retaining all
/// frame readings at that occurrence. A stream can contain overlapping payload
/// bytes, and a later complete record has the same override semantics as the
/// ordinary topology tables.
fn insert_candidates<T: Candidate>(
    ctx: &DecodeContext<'_>,
    target: &mut CandidateMap<T>,
    records: Vec<T>,
) -> Result<(), CodecError> {
    let Some(first) = records.first() else {
        return Ok(());
    };
    let attr = first.attr();
    ctx.admit_hash_map_entry(target, &attr, "index Parasolid topology candidates")?;
    let count = u64::try_from(records.len()).map_err(|_| {
        ctx.refuse_codec_limit(
            "collect Parasolid topology frame candidates",
            u64::MAX - 1,
            u64::MAX,
        )
    })?;
    match target.entry(attr) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            ctx.charge_collection_items(count, "collect Parasolid topology frame candidates")?;
            entry.insert(records);
        }
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            let current = entry.get();
            if current
                .first()
                .is_some_and(|record| record.offset() < first.offset())
            {
                ctx.charge_collection_items(count, "collect Parasolid topology frame candidates")?;
                entry.insert(records);
            } else if current
                .first()
                .is_some_and(|record| record.offset() == first.offset())
            {
                let candidates = entry.get_mut();
                ctx.reserve_vec(
                    candidates,
                    records.len(),
                    "collect Parasolid topology frame candidates",
                )?;
                candidates.extend(records);
                candidates.dedup();
            }
        }
    }
    Ok(())
}

fn loop_is_owned(record: &Loop, bridges: &HashMap<u16, Bridge>) -> bool {
    record.refs[2] != 0 && bridges.contains_key(&record.refs[2])
}

/// Collect independent graph invariants for one coedge frame. The first four
/// fields identify the owner, vertex-use, edge-use, and ring; reciprocal links
/// and loop-head membership provide additional confirmation. No field is a
/// byte-position discriminator.
/// Loop candidates by `attr`, in stream order. A stream of several megabytes
/// holds many coedge candidates that share one 16-bit `attr`, so the evidence
/// of each candidate looks its loops up and does not scan all loops.
type LoopIndex<'a> = HashMap<u16, Vec<&'a Loop>>;

fn coedge_evidence<'a>(
    candidate: &Coedge,
    loops: &'a LoopIndex<'a>,
    bridges: &HashMap<u16, Bridge>,
    vertex_uses: &'a HashMap<u16, VertexUse>,
    edge_candidates: &'a CandidateMap<EdgeUse>,
    coedge_candidates: &CandidateMap<Coedge>,
) -> CoedgeEvidence<'a> {
    let owner = candidate.refs[1];
    let owner_evidence = loops
        .get(&owner)
        .and_then(|same| same.last().copied())
        .filter(|loop_| owner != 0 && loop_is_owned(loop_, bridges));
    let start = candidate.refs[4];
    let start_evidence = vertex_uses.get(&start).filter(|_| start != 0);
    let edge = candidate.refs[6];
    let edge_evidence = edge_candidates
        .get(&edge)
        .filter(|_| edge != 0)
        .map(Vec::as_slice);
    let next = candidate.refs[3];
    let next_owner_valid = coedge_candidates
        .get(&next)
        .filter(|_| next != 0)
        .map(|candidates| {
            candidates
                .iter()
                .any(|next_candidate| next_candidate.refs[1] == owner)
        });
    let previous = candidate.refs[2];
    let previous_valid = previous == 0
        || coedge_candidates.get(&previous).is_some_and(|candidates| {
            candidates.iter().any(|previous_candidate| {
                previous_candidate.refs[3] == candidate.attr && previous_candidate.refs[1] == owner
            })
        });
    let loop_head_valid = loops.get(&owner).is_some_and(|same| {
        same.iter()
            .any(|loop_| loop_is_owned(loop_, bridges) && loop_.refs[1] == candidate.attr)
    });
    CoedgeEvidence {
        owner: owner_evidence,
        start: start_evidence,
        edge: edge_evidence,
        next_owner: next_owner_valid,
        previous: previous_valid,
        loop_head: loop_head_valid,
    }
}

fn evidence_dominates(left: CoedgeEvidence<'_>, right: CoedgeEvidence<'_>) -> bool {
    let left = left.flags();
    let right = right.flags();
    let at_least_as_supported = left.iter().zip(right).all(|(left, right)| *left || !right);
    let strictly_more_supported = left.iter().zip(right).any(|(left, right)| *left && !right);
    at_least_as_supported && strictly_more_supported
}

fn select_coedge(
    ctx: &DecodeContext<'_>,
    candidates: &[Coedge],
    loops: &LoopIndex<'_>,
    bridges: &HashMap<u16, Bridge>,
    vertex_uses: &HashMap<u16, VertexUse>,
    edge_candidates: &CandidateMap<EdgeUse>,
    coedge_candidates: &CandidateMap<Coedge>,
) -> Result<Option<Coedge>, CodecError> {
    if candidates.len() == 1 {
        return Ok(candidates.first().cloned());
    }
    let mut evidence = Vec::new();
    ctx.reserve_vec(
        &mut evidence,
        candidates.len(),
        "collect Parasolid coedge evidence",
    )?;
    for candidate in candidates {
        evidence.push(coedge_evidence(
            candidate,
            loops,
            bridges,
            vertex_uses,
            edge_candidates,
            coedge_candidates,
        ));
    }
    let mut maximal = Vec::new();
    let comparisons = u64::try_from(candidates.len()).map_err(|_| {
        ctx.refuse_codec_limit("compare Parasolid coedge evidence", u64::MAX - 1, u64::MAX)
    })?;
    for index in 0..candidates.len() {
        ctx.charge_work(comparisons, "compare Parasolid coedge evidence")?;
        if !evidence.iter().enumerate().any(|(other, other_evidence)| {
            other != index && evidence_dominates(*other_evidence, evidence[index])
        }) {
            ctx.reserve_vec(&mut maximal, 1, "collect maximal Parasolid coedges")?;
            maximal.push(index);
        }
    }
    if maximal.len() == 1 {
        Ok(candidates.get(maximal[0]).cloned())
    } else {
        Ok(None)
    }
}

fn edge_candidate_is_valid(
    candidate: &EdgeUse,
    coedges: &HashMap<u16, Coedge>,
    curve_attrs: Option<&HashSet<u16>>,
) -> bool {
    let canonical = candidate.references.canonical();
    let curve = candidate.references.curve();
    let canonical_valid =
        canonical.is_none_or(|canonical| canonical == 0 || coedges.contains_key(&canonical));
    let curve_valid = curve == 0 || curve_attrs.is_none_or(|attrs| attrs.contains(&curve));
    canonical_valid && curve_valid
}

fn select_edge_use(
    candidates: &[EdgeUse],
    coedges: &HashMap<u16, Coedge>,
    curve_attrs: Option<&HashSet<u16>>,
) -> Option<EdgeUse> {
    if candidates.len() == 1 {
        return candidates.first().cloned();
    }
    let mut valid = candidates
        .iter()
        .filter(|candidate| edge_candidate_is_valid(candidate, coedges, curve_attrs));
    let first = valid.next()?.clone();
    if valid.next().is_none() {
        Some(first)
    } else {
        None
    }
}

fn xyz_bytes(xyz_m: [f64; 3]) -> [u8; 24] {
    let mut bytes = [0; 24];
    for (slot, value) in bytes.chunks_exact_mut(8).zip(xyz_m) {
        slot.copy_from_slice(&value.to_be_bytes());
    }
    bytes
}

/// Replace coordinates only when the old bytes still match the parsed record.
pub(crate) fn patch_point_values(
    buf: &mut [u8],
    xyz_at: usize,
    old_xyz_m: [f64; 3],
    new_xyz_m: [f64; 3],
) -> bool {
    let old_bytes = xyz_bytes(old_xyz_m);
    if buf.get(xyz_at..xyz_at + old_bytes.len()) != Some(old_bytes.as_slice()) {
        return false;
    }
    let new_bytes = xyz_bytes(new_xyz_m);
    let Some(bytes) = buf.get_mut(xyz_at..xyz_at + new_bytes.len()) else {
        return false;
    };
    bytes.copy_from_slice(&new_bytes);
    true
}

/// Replace one world-point record while preserving its framing.
pub(crate) fn patch_point(buf: &mut [u8], attr: u16, xyz_m: [f64; 3]) -> bool {
    let arena = cadmpeg_core::decode::DecodeArena::new();
    let Ok((ctx, _)) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
        buf,
        &arena,
        &cadmpeg_core::decode::DecodePolicy::service(),
    ) else {
        return false;
    };
    let Ok(mut tables) = scan(&ctx, buf) else {
        return false;
    };
    let Some(record) = tables.points.remove(&attr) else {
        return false;
    };
    patch_point_values(buf, record.xyz_offset, record.xyz_m, xyz_m)
}

/// Scan the stream body for every typed topology record. Successful records do
/// not advance the scan past their extent because valid records can overlap an
/// enclosing payload. Family-specific framing gates reject payload coincidences.
/// Later full records replace earlier records with the same `attr`, matching
/// partition-base plus deltas-override merge order.
pub(crate) fn scan(ctx: &DecodeContext<'_>, body: &[u8]) -> Result<Tables, CodecError> {
    scan_with_point_framing(ctx, body, false, None, None, false)
}

/// Scan a partition stream while admitting typed FACE offsets that carry a
/// loop head.  A typed FACE and a compact bridge share the `00 0e` framing.
/// An ownership-only typed FACE has a null loop field and must not replace a
/// separate compact bridge for the same attribute; a shared FACE/bridge record
/// has a non-null loop field and is the topology record as well.
pub(super) fn scan_with_curve_attrs_excluding(
    ctx: &DecodeContext<'_>,
    body: &[u8],
    curve_attrs: &HashSet<u16>,
    excluded_bridge_offsets: &HashSet<usize>,
) -> Result<Tables, CodecError> {
    scan_with_point_framing(
        ctx,
        body,
        false,
        Some(curve_attrs),
        Some(excluded_bridge_offsets),
        false,
    )
}

/// Scan a deltas stream with the typed FACE/compact-bridge overlap rule.
pub(super) fn scan_deltas_with_curve_attrs_excluding(
    ctx: &DecodeContext<'_>,
    body: &[u8],
    curve_attrs: &HashSet<u16>,
    excluded_bridge_offsets: &HashSet<usize>,
) -> Result<Tables, CodecError> {
    scan_with_point_framing(
        ctx,
        body,
        true,
        Some(curve_attrs),
        Some(excluded_bridge_offsets),
        false,
    )
}

/// The scan of a stream that a hosting codec supplies, with the checks that the shared
/// `SolidWorks` decode leaves out (`strict_points`).
pub(super) fn scan_hosted_with_curve_attrs_excluding(
    ctx: &DecodeContext<'_>,
    body: &[u8],
    is_deltas: bool,
    curve_attrs: &HashSet<u16>,
    excluded_bridge_offsets: &HashSet<usize>,
) -> Result<Tables, CodecError> {
    scan_with_point_framing(
        ctx,
        body,
        is_deltas,
        Some(curve_attrs),
        Some(excluded_bridge_offsets),
        true,
    )
}

fn scan_with_point_framing(
    ctx: &DecodeContext<'_>,
    body: &[u8],
    prefixed_points: bool,
    curve_attrs: Option<&HashSet<u16>>,
    excluded_bridge_offsets: Option<&HashSet<usize>>,
    strict_points: bool,
) -> Result<Tables, CodecError> {
    let mut t = Tables::default();
    let mut loop_candidates = Vec::new();
    let mut edge_candidates = CandidateMap::new();
    let mut coedge_candidates = CandidateMap::new();
    let mut tolerant_vertices = Vec::new();
    let mut tolerant_bridges = Vec::new();
    let mut tolerant_edges = CandidateMap::new();
    let mut vertex_coedges = HashMap::<u16, u16>::new();
    let scan_len = u64::try_from(body.len()).map_err(|_| {
        ctx.refuse_codec_limit("scan Parasolid typed topology", u64::MAX - 1, u64::MAX)
    })?;
    ctx.charge_work(scan_len, "scan Parasolid typed topology")?;
    let mut i = 0usize;
    while i + 14 <= body.len() {
        if body[i] != 0x00 {
            i += 1;
            continue;
        }
        match body[i + 1] {
            0x0e => {
                if let Some(record) = parse_bridge(body, i) {
                    let excluded =
                        excluded_bridge_offsets.is_some_and(|offsets| offsets.contains(&i));
                    let carries_loop = record.refs[2] > 1;
                    if !excluded || carries_loop {
                        t.insert_bridge(ctx, record)?;
                    }
                } else if let Some(record) = parse_bridge_with(body, i, true) {
                    ctx.push_vec(
                        &mut tolerant_bridges,
                        record,
                        "collect Parasolid tolerant bridge candidates",
                    )?;
                }
            }
            0x0f => {
                if let Some(record) = parse_loop(body, i) {
                    ctx.reserve_vec(
                        &mut loop_candidates,
                        1,
                        "collect Parasolid topology loop candidates",
                    )?;
                    loop_candidates.push(record);
                }
            }
            0x10 => {
                let candidates = parse_edge_use_candidates(body, i);
                if candidates.is_empty() {
                    insert_candidates(
                        ctx,
                        &mut tolerant_edges,
                        parse_edge_use_candidates_with(body, i, true),
                    )?;
                } else {
                    insert_candidates(ctx, &mut edge_candidates, candidates)?;
                }
            }
            0x11 => {
                let candidates = parse_coedge_candidates(body, i);
                if candidates.is_empty() {
                    if let Some((attr, owner)) = parse_vertex_coedge(body, i) {
                        ctx.insert_hash_map(
                            &mut vertex_coedges,
                            attr,
                            owner,
                            "index Parasolid vertex coedges",
                        )?;
                    }
                } else {
                    insert_candidates(ctx, &mut coedge_candidates, candidates)?;
                }
            }
            0x12 => {
                if let Some(record) = parse_vertex_use(body, i) {
                    t.insert_vertex_use(ctx, record)?;
                } else if let Some(record) = parse_tolerant_vertex_use(body, i) {
                    ctx.push_vec(
                        &mut tolerant_vertices,
                        record,
                        "collect Parasolid tolerant vertex candidates",
                    )?;
                }
            }
            0x1d => {
                let record = if prefixed_points {
                    match parse_point(ctx, body, i, true, strict_points)? {
                        Some(record) => Some(record),
                        None => parse_point(ctx, body, i, false, strict_points)?,
                    }
                } else {
                    parse_point(ctx, body, i, false, strict_points)?
                };
                if let Some(record) = record {
                    t.insert_point(ctx, record, "index Parasolid topology points")?;
                }
            }
            _ => {}
        }
        i += 1;
    }

    let mut loop_index = LoopIndex::new();
    for record in &loop_candidates {
        ctx.push_hash_group(
            &mut loop_index,
            record.attr,
            record,
            "index Parasolid loop candidates",
            "collect Parasolid loop candidates by attr",
        )?;
    }
    // A tolerant vertex counts only with its world point, and it never replaces
    // a vertex that the null-tolerance reading found.
    for record in tolerant_vertices {
        if t.points.contains_key(&record.refs[4]) && !t.vertex_uses.contains_key(&record.attr) {
            t.insert_vertex_use(ctx, record)?;
        }
    }
    // A tolerant face counts only when a loop of the stream names it as owner.
    for record in tolerant_bridges {
        let owned = record.refs[2] > 1
            && loop_index
                .get(&record.refs[2])
                .is_some_and(|same| same.iter().any(|loop_| loop_.refs[2] == record.attr));
        if owned && !t.bridges.contains_key(&record.attr) {
            t.insert_bridge(ctx, record)?;
        }
    }

    for candidates in coedge_candidates.values() {
        if let Some(record) = select_coedge(
            ctx,
            candidates,
            &loop_index,
            &t.bridges,
            &t.vertex_uses,
            &edge_candidates,
            &coedge_candidates,
        )? {
            t.insert_coedge(ctx, record)?;
        }
    }
    drop(loop_index);
    // A tolerant edge counts only when a coedge names it and the null-tolerance
    // reading found no candidate for it.
    let mut named_edges = HashSet::new();
    for coedge in t.coedges.values() {
        ctx.insert_hash_set(
            &mut named_edges,
            coedge.refs[6],
            "index Parasolid edges named by coedges",
        )?;
    }
    for (attr, candidates) in tolerant_edges {
        if edge_candidates.contains_key(&attr)
            || t.edge_uses.contains_key(&attr)
            || !named_edges.contains(&attr)
        {
            continue;
        }
        if let Some(record) = select_edge_use(&candidates, &t.coedges, curve_attrs) {
            t.insert_edge_use(ctx, record)?;
        }
    }
    for candidates in edge_candidates.into_values() {
        if let Some(record) = select_edge_use(&candidates, &t.coedges, curve_attrs) {
            t.insert_edge_use(ctx, record)?;
        }
    }
    for record in loop_candidates {
        let owner = record.refs[2];
        let first = record.refs[1];
        if !t.bridges.contains_key(&owner) {
            continue;
        }
        if t.coedges
            .get(&first)
            .is_some_and(|coedge| coedge.refs[1] == record.attr)
        {
            t.insert_loop(ctx, record)?;
        } else if vertex_coedges.get(&first) == Some(&record.attr) {
            t.insert_vertex_loop(ctx, record)?;
        }
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::{
        parse_bridge, parse_point, parse_vertex_use, patch_point, patch_point_values, scan,
        scan_deltas_with_curve_attrs_excluding, scan_with_curve_attrs_excluding, EdgeReferences,
        Point, Tables, MAGIC,
    };
    use cadmpeg_core::decode::{DecodeArena, DecodeContext, DecodePolicy, ResourceDimension};
    use cadmpeg_ir::topology::Sense;
    use std::collections::HashSet;

    #[test]
    fn topology_scan_refuses_collection_limit() {
        let bytes = topology_bridge(10, 20);
        let arena = DecodeArena::new();
        let mut policy = DecodePolicy::service();
        policy.limits.max_collection_items = 0;
        let (ctx, _) = DecodeContext::from_root_bytes(&bytes, &arena, &policy).expect("root");
        let error = scan(&ctx, &bytes)
            .err()
            .expect("bridge map exceeds collection limit");
        assert!(matches!(
            error,
            cadmpeg_core::CodecError::ResourceLimit(limit)
                if limit.dimension == ResourceDimension::CollectionItems
                    && limit.operation == "index Parasolid topology bridges"
        ));
    }

    #[test]
    fn topology_scan_refuses_work_limit() {
        let bytes = topology_bridge(10, 20);
        let arena = DecodeArena::new();
        let mut policy = DecodePolicy::service();
        policy.limits.max_work_units = u64::try_from(bytes.len()).expect("fixture length") - 1;
        let (ctx, _) = DecodeContext::from_root_bytes(&bytes, &arena, &policy).expect("root");
        let error = scan(&ctx, &bytes)
            .err()
            .expect("topology scan exceeds work limit");
        assert!(matches!(
            error,
            cadmpeg_core::CodecError::ResourceLimit(limit)
                if limit.dimension == ResourceDimension::WorkUnits
                    && limit.operation == "scan Parasolid typed topology"
        ));
    }

    #[test]
    fn bare_parasolid_point_references_refuse_before_copy() {
        let mut bytes = vec![0, 0x1d];
        bytes.extend(60_u16.to_be_bytes());
        bytes.extend(0_u32.to_be_bytes());
        for reference in [0_u16, 0x0102, 0, 0] {
            bytes.extend(reference.to_be_bytes());
        }
        for value in [1.0_f64, 2.0, 3.0] {
            bytes.extend(value.to_be_bytes());
        }
        let arena = DecodeArena::new();
        let mut policy = DecodePolicy::service();
        policy.limits.max_collection_items = 3;
        let (ctx, _) = DecodeContext::from_root_bytes(&bytes, &arena, &policy).expect("root");
        let error = parse_point(&ctx, &bytes, 0, false, false)
            .expect_err("four references exceed three items");
        assert!(matches!(error,
            cadmpeg_core::CodecError::ResourceLimit(limit)
                if limit.dimension == ResourceDimension::CollectionItems
                    && limit.operation == "copy Parasolid point references"));
        let arena = DecodeArena::new();
        let (ctx, _) =
            DecodeContext::from_root_bytes(&bytes, &arena, &DecodePolicy::service()).expect("root");
        assert_eq!(
            parse_point(&ctx, &bytes, 0, false, false)
                .expect("service parse")
                .map(|point| point.refs.len()),
            Some(4)
        );
    }

    #[test]
    fn a_point_misread_toward_zero_does_not_replace_a_point() {
        let point = |x: f64| Point {
            attr: 60,
            refs: Vec::new(),
            xyz_m: [x, 0.5, 0.0],
            xyz_offset: 0,
            offset: 0,
        };
        let ctx = cadmpeg_test_support::service_decode_context();
        let mut tables = Tables::default();
        for (x, kept) in [
            (1.8e-298, 1.8e-298),
            (0.25, 0.25),
            (1.8e-298, 0.25),
            (4.0e-33, 4.0e-33),
        ] {
            tables
                .insert_point(&ctx, point(x), "test points")
                .expect("point admission");
            assert_eq!(tables.points()[&60].xyz_m[0], kept);
        }
    }

    #[test]
    fn a_hosted_scan_rejects_a_point_whose_coordinates_are_misread_toward_zero() {
        // A candidate in a deltas stream whose doubles carry a poisoned exponent (a value near
        // 1e-298) must not replace the real point of the partition stream; noise at 1e-17 and an
        // exact zero stay valid.
        let build = |xyz: [f64; 3]| {
            let mut bytes = vec![0, 0x1d];
            bytes.extend(60_u16.to_be_bytes());
            bytes.extend(0_u32.to_be_bytes());
            for reference in [0_u16, 0x0102, 0, 0] {
                bytes.extend(reference.to_be_bytes());
            }
            for value in xyz {
                bytes.extend(value.to_be_bytes());
            }
            bytes
        };
        let arena = DecodeArena::new();
        let (ctx, _) =
            DecodeContext::from_root_bytes(&[], &arena, &DecodePolicy::service()).expect("root");
        let poisoned = build([1.8e-298, 0.5, 0.25]);
        assert!(parse_point(&ctx, &poisoned, 0, false, true)
            .expect("strict parse")
            .is_none());
        assert!(parse_point(&ctx, &poisoned, 0, false, false)
            .expect("lenient parse")
            .is_some());
        let noise = build([6.0e-17, 0.0, 0.25]);
        assert!(parse_point(&ctx, &noise, 0, false, true)
            .expect("strict parse")
            .is_some());
    }

    #[test]
    fn prefixed_parasolid_point_references_refuse_before_insertion() {
        let mut bytes = vec![0, 0x1d];
        bytes.extend(60_u16.to_be_bytes());
        bytes.extend(0_u32.to_be_bytes());
        for reference in [0_u16, 0x0102, 0, 0] {
            bytes.extend(reference.to_be_bytes());
            bytes.push(1);
        }
        for value in [1.0_f64, 2.0, 3.0] {
            bytes.extend(value.to_be_bytes());
        }
        let arena = DecodeArena::new();
        let mut policy = DecodePolicy::service();
        policy.limits.max_collection_items = 3;
        let (ctx, _) = DecodeContext::from_root_bytes(&bytes, &arena, &policy).expect("root");
        let error = parse_point(&ctx, &bytes, 0, true, false)
            .expect_err("four references exceed three items");
        assert!(matches!(error,
            cadmpeg_core::CodecError::ResourceLimit(limit)
                if limit.dimension == ResourceDimension::CollectionItems
                    && limit.operation == "copy Parasolid point references"));
    }

    #[test]
    fn edge_candidate_equivalence_preserves_null_cells_across_layouts() {
        let compact = EdgeReferences::Compact { curve: 300 };
        let bare = EdgeReferences::Bare([0, 0, 0, 300, 0, 0]);
        assert_eq!(compact, bare);
        assert_eq!(bare, compact);
        assert_eq!(compact.canonical(), None);
        assert_eq!(bare.canonical(), Some(0));
        for slot in [0, 1, 2, 4, 5] {
            let mut refs = [0, 0, 0, 300, 0, 0];
            refs[slot] = 1;
            assert_ne!(EdgeReferences::Bare(refs), compact);
        }
        assert_ne!(EdgeReferences::Compact { curve: 301 }, bare);
    }

    #[test]
    fn vertex_use_validates_extra_tripled_cells_before_the_magic() {
        let mut bytes = vec![0, 0x12];
        bytes.extend(50_u16.to_be_bytes());
        bytes.extend(7_u32.to_be_bytes());
        for reference in [0_u16, 0, 0, 0, 60, 90] {
            bytes.extend(reference.to_be_bytes());
            bytes.push(1);
        }
        bytes.extend(MAGIC);
        let vertex = parse_vertex_use(&bytes, 0).unwrap();
        assert_eq!(vertex.refs, [0, 0, 0, 0, 60]);
        assert_eq!(vertex.sequence, 7);
        bytes[25] = 0;
        assert!(parse_vertex_use(&bytes, 0).is_none());
    }

    fn tolerant_vertex_bytes(attr: u16, point: u16, tolerance: f64) -> Vec<u8> {
        let mut bytes = vec![0, 0x12];
        bytes.extend(attr.to_be_bytes());
        bytes.extend(7_u32.to_be_bytes());
        for reference in [0_u16, 0, 0, 0, point] {
            bytes.extend(reference.to_be_bytes());
        }
        bytes.extend(tolerance.to_be_bytes());
        bytes
    }

    fn point_bytes(attr: u16) -> Vec<u8> {
        let mut bytes = vec![0, 0x1d];
        bytes.extend(attr.to_be_bytes());
        bytes.extend(0_u32.to_be_bytes());
        for reference in [0_u16, 0, 0, 0] {
            bytes.extend(reference.to_be_bytes());
        }
        for value in [0.01_f64, 0.02, 0.03] {
            bytes.extend(value.to_be_bytes());
        }
        bytes
    }

    #[test]
    fn a_tolerant_vertex_reads_only_through_the_tolerant_reading() {
        let bytes = tolerant_vertex_bytes(50, 60, 1.0e-6);
        assert!(parse_vertex_use(&bytes, 0).is_none());
        let vertex = super::parse_tolerant_vertex_use(&bytes, 0).unwrap();
        assert_eq!((vertex.attr, vertex.refs[4]), (50, 60));
        let mut null = bytes.clone();
        null[18..26].copy_from_slice(&MAGIC);
        assert!(parse_vertex_use(&null, 0).is_some());
        let mut implausible = bytes;
        implausible[18..26].copy_from_slice(&1.0e9_f64.to_be_bytes());
        assert!(super::parse_tolerant_vertex_use(&implausible, 0).is_none());
    }

    #[test]
    fn a_vertex_with_extra_reference_cells_keeps_its_point_reference() {
        let mut bytes = vec![0, 0x12];
        bytes.extend(50_u16.to_be_bytes());
        bytes.extend(7_u32.to_be_bytes());
        for reference in [0_u16, 0, 0, 0, 60, 0] {
            bytes.extend(reference.to_be_bytes());
        }
        bytes.extend(MAGIC);
        let vertex = parse_vertex_use(&bytes, 0).expect("extra cell");
        assert_eq!((vertex.attr, vertex.refs[4]), (50, 60));
        let mut tolerant = bytes;
        tolerant[20..28].copy_from_slice(&1.0e-6_f64.to_be_bytes());
        let vertex = super::parse_tolerant_vertex_use(&tolerant, 0).expect("tolerant");
        assert_eq!(vertex.refs[4], 60);
        assert_eq!(vertex.tolerance_m, Some(1.0e-6));
    }

    #[test]
    fn the_scan_keeps_a_tolerant_vertex_only_with_its_world_point() {
        let arena = DecodeArena::new();
        for with_point in [true, false] {
            let mut bytes = Vec::new();
            if with_point {
                bytes.extend(point_bytes(60));
            }
            bytes.extend(tolerant_vertex_bytes(50, 60, 1.0e-6));
            bytes.resize(bytes.len() + 16, 0);
            let (ctx, _) = DecodeContext::from_root_bytes(&bytes, &arena, &DecodePolicy::service())
                .expect("root");
            let tables = scan(&ctx, &bytes).expect("scan");
            assert_eq!(tables.vertex_uses().contains_key(&50), with_point);
        }
    }

    fn bridge_with_refs(refs: &[u16], tripled: bool) -> Vec<u8> {
        let mut bytes = vec![0, 0x0e];
        bytes.extend(0x1234_u16.to_be_bytes());
        bytes.extend(7_u32.to_be_bytes());
        bytes.extend(0x4321_u16.to_be_bytes());
        bytes.extend(MAGIC);
        for reference in refs {
            bytes.extend(reference.to_be_bytes());
            if tripled {
                bytes.push(1);
            }
        }
        bytes.push(0x2d);
        bytes.resize(40, 0);
        bytes
    }

    #[test]
    fn bridge_deltas_form_reads_tripled_owner_and_refs() {
        let expected: Vec<u16> = vec![0x101, 0x202, 0x303, 0x404, 0x505];
        let mut bytes = vec![0, 0x0e, 0xff];
        bytes.extend(0x1234_u16.to_be_bytes());
        bytes.extend(7_u32.to_be_bytes());
        bytes.extend(0x4321_u16.to_be_bytes());
        bytes.push(1);
        bytes.extend(MAGIC);
        for reference in &expected {
            bytes.extend(reference.to_be_bytes());
            bytes.push(1);
        }
        bytes.push(0x2b);
        bytes.resize(48, 0);

        let bridge = parse_bridge(&bytes, 0).expect("deltas-form bridge");
        assert_eq!(bridge.attr, 0x1234);
        assert_eq!(bridge.sequence, 7);
        assert_eq!(bridge.owner, Some(0x4321));
        assert_eq!(bridge.refs.as_slice(), expected);
        assert_eq!(bridge.sense, Sense::Forward);
    }

    #[test]
    fn bridge_refs_accept_adjacent_and_tripled_cells() {
        let expected = vec![0x101, 0x202, 0x303, 0x404, 0x505];
        for tripled in [false, true] {
            let bytes = bridge_with_refs(&expected, tripled);
            let bridge = parse_bridge(&bytes, 0)
                .unwrap_or_else(|| panic!("bridge tripled={tripled} bytes={bytes:02x?}"));
            assert_eq!(bridge.attr, 0x1234);
            assert_eq!(bridge.sequence, 7);
            assert_eq!(bridge.owner, Some(0x4321));
            assert_eq!(bridge.refs.as_slice(), expected);
            assert_eq!(bridge.sense, Sense::Reversed);
        }
    }

    #[test]
    fn shared_typed_face_with_loop_remains_a_topology_bridge() {
        let arena = cadmpeg_core::decode::DecodeArena::new();
        let (ctx, _) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
            &[],
            &arena,
            &cadmpeg_core::decode::DecodePolicy::service(),
        )
        .unwrap();
        let body = bridge_with_refs(&[1, 2, 3, 7, 8], false);
        let excluded = HashSet::from([0]);

        let tables = scan_with_curve_attrs_excluding(&ctx, &body, &HashSet::new(), &excluded)
            .expect("topology scan");

        assert_eq!(
            tables.bridges.get(&0x1234).map(|record| record.refs[2]),
            Some(3)
        );
    }

    #[test]
    fn ownership_only_typed_face_does_not_replace_a_compact_bridge() {
        let arena = cadmpeg_core::decode::DecodeArena::new();
        let (ctx, _) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
            &[],
            &arena,
            &cadmpeg_core::decode::DecodePolicy::service(),
        )
        .unwrap();
        let body = bridge_with_refs(&[1, 2, 0, 7, 8], false);
        let excluded = HashSet::from([0]);

        let tables = scan_with_curve_attrs_excluding(&ctx, &body, &HashSet::new(), &excluded)
            .expect("topology scan");

        assert!(tables.bridges.is_empty());
    }

    fn topology_bridge(attr: u16, loop_attr: u16) -> Vec<u8> {
        let mut bytes = vec![0, 0x0e];
        bytes.extend(attr.to_be_bytes());
        bytes.extend(0_u32.to_be_bytes());
        bytes.extend(0_u16.to_be_bytes());
        bytes.extend(MAGIC);
        for reference in [0, 0, loop_attr, 0, 100] {
            bytes.extend(reference.to_be_bytes());
        }
        bytes.push(0x2b);
        bytes.extend([0; 10]);
        bytes
    }

    fn topology_loop(attr: u16, first_coedge: u16, bridge_attr: u16) -> Vec<u8> {
        let mut bytes = vec![0, 0x0f];
        bytes.extend(attr.to_be_bytes());
        bytes.extend(0_u32.to_be_bytes());
        for reference in [0, first_coedge, bridge_attr, 0] {
            bytes.extend(reference.to_be_bytes());
        }
        bytes
    }

    fn topology_tripled_coedge(attr: u16, refs: [u16; 9]) -> Vec<u8> {
        let mut bytes = vec![0, 0x11];
        bytes.extend(attr.to_be_bytes());
        for reference in refs {
            bytes.extend(reference.to_be_bytes());
            bytes.push(1);
        }
        bytes.push(0x2b);
        bytes
    }

    fn topology_edge_use(attr: u16, sequence: u32) -> Vec<u8> {
        let mut bytes = vec![0, 0x10];
        bytes.extend(attr.to_be_bytes());
        bytes.extend(sequence.to_be_bytes());
        bytes.extend(0_u16.to_be_bytes());
        bytes.extend(MAGIC);
        bytes.extend(
            [0_u16, 0, 0, 0, 0, 0]
                .into_iter()
                .flat_map(u16::to_be_bytes),
        );
        bytes
    }

    fn topology_vertex_use(attr: u16, sequence: u32) -> Vec<u8> {
        let mut bytes = vec![0, 0x12];
        bytes.extend(attr.to_be_bytes());
        bytes.extend(sequence.to_be_bytes());
        bytes.extend([0_u16, 0, 0, 0, 60].into_iter().flat_map(u16::to_be_bytes));
        bytes.extend(MAGIC);
        bytes
    }

    #[test]
    fn coedge_tripled_frame_wins_over_marker_like_reference_byte() {
        let mut body = Vec::new();
        body.extend(topology_bridge(10, 20));
        body.extend(topology_loop(20, 30, 10));
        body.extend(topology_tripled_coedge(
            30,
            [0, 20, 0, 30, 50, 0, 0x2b40, 0, 0],
        ));
        body.extend(topology_edge_use(0x2b40, 0));
        body.extend(topology_vertex_use(50, 0));

        let arena = cadmpeg_core::decode::DecodeArena::new();
        let (ctx, _) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
            &[],
            &arena,
            &cadmpeg_core::decode::DecodePolicy::service(),
        )
        .unwrap();
        let tables = scan(&ctx, &body).expect("topology scan");
        let coedge = tables.coedges.get(&30).expect("tripled coedge");
        assert_eq!(coedge.refs[1], 20);
        assert_eq!(coedge.refs[4], 50);
        assert_eq!(coedge.refs[6], 0x2b40);
        assert!(tables.loops.contains_key(&20));
    }

    #[test]
    fn edge_and_vertex_use_sequences_are_retained() {
        let mut body = Vec::new();
        body.extend(topology_edge_use(40, 0x0102_0304));
        body.extend(topology_vertex_use(50, 0x0506_0708));

        let arena = cadmpeg_core::decode::DecodeArena::new();
        let (ctx, _) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
            &[],
            &arena,
            &cadmpeg_core::decode::DecodePolicy::service(),
        )
        .unwrap();
        let tables = scan(&ctx, &body).expect("topology scan");
        assert_eq!(tables.edge_uses[&40].sequence, 0x0102_0304);
        assert_eq!(tables.vertex_uses[&50].sequence, 0x0506_0708);
    }

    #[test]
    fn suffix_edge_use_frame_wins_when_first_reference_starts_with_one() {
        let arena = cadmpeg_core::decode::DecodeArena::new();
        let (ctx, _) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
            &[],
            &arena,
            &cadmpeg_core::decode::DecodePolicy::service(),
        )
        .unwrap();
        let mut bytes = vec![0, 0x10];
        bytes.extend(40_u16.to_be_bytes());
        bytes.extend(0_u32.to_be_bytes());
        bytes.extend(0_u16.to_be_bytes());
        bytes.extend([1, 0, 0]);
        bytes.extend(MAGIC);
        for reference in [0x0101_u16, 0x0102, 0x0103] {
            bytes.extend(reference.to_be_bytes());
            bytes.push(1);
        }

        assert!(
            scan(&ctx, &bytes)
                .expect("topology scan")
                .edge_uses
                .is_empty(),
            "ambiguous without a carrier set"
        );
        let curve_attrs = HashSet::from([0x0103]);
        let tables =
            scan_deltas_with_curve_attrs_excluding(&ctx, &bytes, &curve_attrs, &HashSet::new())
                .expect("topology scan");
        assert_eq!(tables.edge_uses[&40].references.curve(), 0x0103);
    }

    #[test]
    fn patch_point_uses_parsed_adjacent_coordinate_offset() {
        let arena = cadmpeg_core::decode::DecodeArena::new();
        let (ctx, _) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
            &[],
            &arena,
            &cadmpeg_core::decode::DecodePolicy::service(),
        )
        .unwrap();
        let mut bytes = vec![0, 0x1d];
        bytes.extend(60_u16.to_be_bytes());
        bytes.extend(0_u32.to_be_bytes());
        for reference in [0_u16, 0x0102, 0, 0] {
            bytes.extend(reference.to_be_bytes());
        }
        for value in [1.0_f64, 2.0, 3.0] {
            bytes.extend(value.to_be_bytes());
        }

        assert!(!patch_point_values(
            &mut bytes,
            11,
            [1.0, 2.0, 3.0],
            [4.0, 5.0, 6.0]
        ));
        assert!(patch_point(&mut bytes, 60, [4.0, 5.0, 6.0]));

        let point = parse_point(&ctx, &bytes, 0, false, false)
            .expect("point parse")
            .expect("adjacent world point");
        assert_eq!(point.refs, vec![0, 0x0102, 0, 0]);
        assert_eq!(point.xyz_m, [4.0, 5.0, 6.0]);
        assert_eq!(point.xyz_offset, 16);
    }
    const TOLERANCE_M: f64 = 1.0e-6;

    fn scan_bytes(bytes: &[u8]) -> super::Tables {
        let arena = DecodeArena::new();
        let (ctx, _) =
            DecodeContext::from_root_bytes(bytes, &arena, &DecodePolicy::service()).expect("root");
        scan(&ctx, bytes).expect("topology scan")
    }

    fn point_record(attr: u16) -> Vec<u8> {
        let mut bytes = vec![0, 0x1d];
        bytes.extend(attr.to_be_bytes());
        bytes.extend(0_u32.to_be_bytes());
        for reference in [0_u16, 0, 0, 0] {
            bytes.extend(reference.to_be_bytes());
        }
        for value in [1.0_f64, 2.0, 3.0] {
            bytes.extend(value.to_be_bytes());
        }
        bytes
    }

    fn vertex_use_record(attr: u16, point: u16, cell: [u8; 8]) -> Vec<u8> {
        let mut bytes = vec![0, 0x12];
        bytes.extend(attr.to_be_bytes());
        bytes.extend(1_u32.to_be_bytes());
        for reference in [0_u16, 0, 0, 0, point] {
            bytes.extend(reference.to_be_bytes());
        }
        bytes.extend(cell);
        bytes
    }

    fn edge_use_record(attr: u16, cell: [u8; 8], refs: [u16; 6]) -> Vec<u8> {
        let mut bytes = vec![0, 0x10];
        bytes.extend(attr.to_be_bytes());
        bytes.extend(1_u32.to_be_bytes());
        bytes.extend(0_u16.to_be_bytes());
        bytes.extend(cell);
        for reference in refs {
            bytes.extend(reference.to_be_bytes());
        }
        bytes
    }

    fn coedge_record(attr: u16, owner: u16, start: u16, edge: u16, marker: u8) -> Vec<u8> {
        let mut bytes = vec![0, 0x11];
        bytes.extend(attr.to_be_bytes());
        for reference in [0, owner, attr, attr, start, 0, edge, 0, 0] {
            bytes.extend(u16::to_be_bytes(reference));
        }
        bytes.push(marker);
        bytes
    }

    fn loop_record(attr: u16, first: u16, bridge: u16) -> Vec<u8> {
        let mut bytes = vec![0, 0x0f];
        bytes.extend(attr.to_be_bytes());
        bytes.extend(0_u32.to_be_bytes());
        for reference in [0, first, bridge, 0] {
            bytes.extend(u16::to_be_bytes(reference));
        }
        bytes
    }

    #[test]
    fn toleranced_vertex_use_is_admitted_with_its_world_point() {
        let tolerance = TOLERANCE_M.to_be_bytes();
        let mut bytes = point_record(60);
        bytes.extend(vertex_use_record(50, 60, tolerance));
        bytes.extend(coedge_record(70, 80, 50, 90, 0x2b));
        bytes.extend([0; 16]);
        let tables = scan_bytes(&bytes);
        let vertex = tables.vertex_uses.get(&50).expect("tolerant vertex-use");
        assert_eq!(vertex.refs[4], 60);
        assert_eq!(vertex.tolerance_m, Some(TOLERANCE_M));

        // Without its world point the cell is not anchored and the candidate
        // is not a record.
        let mut bytes = vertex_use_record(50, 60, tolerance);
        bytes.extend(coedge_record(70, 80, 50, 90, 0x2b));
        bytes.extend([0; 16]);
        assert!(scan_bytes(&bytes).vertex_uses.is_empty());

        // A tolerance that is not a plausible length is not a tolerance.
        let mut bytes = point_record(60);
        bytes.extend(vertex_use_record(50, 60, 1.0e3_f64.to_be_bytes()));
        bytes.extend(coedge_record(70, 80, 50, 90, 0x2b));
        bytes.extend([0; 16]);
        assert!(scan_bytes(&bytes).vertex_uses.is_empty());
    }

    #[test]
    fn toleranced_edge_use_is_admitted_when_a_coedge_names_it() {
        let refs = [70, 91, 92, 1, 1, 1];
        let mut bytes = edge_use_record(90, TOLERANCE_M.to_be_bytes(), refs);
        bytes.extend(coedge_record(70, 80, 50, 90, 0x2b));
        bytes.extend([0; 16]);
        let tables = scan_bytes(&bytes);
        let edge = tables.edge_uses.get(&90).expect("toleranced edge-use");
        assert_eq!(edge.references, EdgeReferences::Bare(refs));
        assert_eq!(edge.references.curve(), 1);

        let mut bytes = edge_use_record(90, TOLERANCE_M.to_be_bytes(), refs);
        bytes.extend(coedge_record(70, 80, 50, 91, 0x2b));
        bytes.extend([0; 16]);
        assert!(scan_bytes(&bytes).edge_uses.is_empty());

        let mut bytes = edge_use_record(90, MAGIC, refs);
        bytes.extend([0; 16]);
        assert!(scan_bytes(&bytes).edge_uses.contains_key(&90));
    }

    #[test]
    fn vertex_loop_is_kept_apart_from_the_ring_loops() {
        let mut bytes = topology_bridge(10, 20);
        bytes.extend(loop_record(20, 30, 10));
        bytes.extend(coedge_record(30, 20, 50, 0, 0x3f));
        bytes.extend([0; 16]);
        let tables = scan_bytes(&bytes);
        assert!(tables.vertex_loops.contains_key(&20));
        assert!(!tables.loops.contains_key(&20));
        assert!(tables.coedges.is_empty());

        // A coedge that names an edge is not a vertex coedge.
        let mut bytes = topology_bridge(10, 20);
        bytes.extend(loop_record(20, 30, 10));
        bytes.extend(coedge_record(30, 20, 50, 90, 0x3f));
        bytes.extend([0; 16]);
        assert!(scan_bytes(&bytes).vertex_loops.is_empty());
    }
}
