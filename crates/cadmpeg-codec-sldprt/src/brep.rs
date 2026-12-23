// SPDX-License-Identifier: Apache-2.0
//! Parasolid B-rep record decoding.
//!
//! This module resolves topology and geometry carriers by stream-local
//! attribute id. [`decode`] handles one stream; [`decode_bodies`] combines
//! related partition and deltas streams before building the graph.
//!
//! The decoded chain connects face bridges to support surfaces and loop heads,
//! coedges to edge uses and curves, and vertex uses to world points. Supported
//! carriers include lines, circles, ellipses, planes, cylinders, cones, spheres,
//! tori, NURBS curves and surfaces, and recursive offset surfaces. The decoder
//! converts model-space metres to millimetres and leaves dimensionless vectors
//! and ratios unchanged.
//!
//! [`Brep::stats`] counts carriers and grouping that could not be transferred
//! directly. Untyped carriers use opaque IR geometry while resolvable topology
//! remains available.

use self::index::scan_carriers_stored;
use self::spline::patch_nurbs_curve;

use cadmpeg_core::decode::{DecodeContext, View};
use cadmpeg_ir::features::FinitePoint3;
use cadmpeg_ir::geometry::analytic::{
    CircleCurve, ConeSurface, CylinderSurface, EllipseCurve, LineCurve, PlaneSurface,
    SphereSurface, TorusSurface,
};
use cadmpeg_ir::geometry::{
    CurveGeometry, SolvedCurveGeometry, SolvedSurfaceGeometry, SurfaceGeometry,
};
use cadmpeg_ir::math::{Point3, Vector3};
use cadmpeg_ir::scalar::{Angle, NonNegativeLength, NonZeroLength, PositiveLength, PositiveReal};
use cadmpeg_ir::units::{OrthonormalFrame3, UnitVector3};

use crate::layout::compact_analytic_header as analytic;

const EPS_BREP_UNIT_LENGTH_E9: f64 = 1.0e-9;
const EPS_BREP_ORTHONORMAL_E9: f64 = 1.0e-9;
const EPS_BREP_VALID_CARRIER_SCALARS_E9: f64 = 1.0e-9;

mod attrib;
mod blend;
pub(crate) mod diagnostics;
pub(crate) mod entity;
pub(crate) mod evaluation;
mod index;
mod intersection;
mod offset;
mod offset_side;
mod rolling_ball;
pub(crate) mod spline;
mod subset;
mod surface_curve;
mod surface_jet;
mod sweep;
pub(crate) mod topology;
mod typed;

/// Millimetres per Parasolid model-space length unit (metres), [spec §12](https://github.com/cadmpeg/cadmpeg/blob/main/docs/formats/sldprt.md#9-units).
const LEN_TO_MM: f64 = 1000.0;

pub(crate) mod feature_source;
pub(crate) mod graph;

/// The native persistent identity shared by B-rep face attributes and display
/// tessellation references.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PersistentFaceIdentity {
    /// Native history-feature object identifier.
    pub(crate) feature_source_id: feature_source::FeatureSourceId,
    /// Face identity local to the producing feature.
    pub(crate) local_id: u32,
    /// Optional signed path fields stored as their native u32 bit patterns.
    pub(crate) trailing_fields: Vec<u32>,
}

fn scale_point(v: &[f64]) -> Point3 {
    Point3::new(v[0] * LEN_TO_MM, v[1] * LEN_TO_MM, v[2] * LEN_TO_MM)
}

fn norm3(v: &[f64]) -> f64 {
    Vector3::from([v[0], v[1], v[2]]).norm()
}

/// The unit direction of a stored vector, absent when the vector is not
/// finite or its length is within `f64::EPSILON` of zero.
fn direction(v: &[f64]) -> Option<UnitVector3> {
    UnitVector3::normalized(Vector3::from([v[0], v[1], v[2]]))
}

/// The frame of two stored directions, absent when either direction is
/// degenerate or the two are not perpendicular.
fn frame(axis: &[f64], reference: &[f64]) -> Option<OrthonormalFrame3> {
    OrthonormalFrame3::from_units(direction(axis)?, direction(reference)?)
}

// ---- compact analytic carriers ([spec §8.1](https://github.com/cadmpeg/cadmpeg/blob/main/docs/formats/sldprt.md#71-compact-analytic-records)) -----------------------------------

/// Analytic surface/curve tags and the count of trailing f64 values each holds.
///
/// The partition record is `00 TT [ff]? attr:u16 ordinal:u32 refs:u16[5]
/// marker:u8(0x2b|0x2d) values:f64[n]`; deltas replace each reference with a
/// `[hi][lo][01]` triple ([spec §8.1](https://github.com/cadmpeg/cadmpeg/blob/main/docs/formats/sldprt.md#71-compact-analytic-records)). Offsets below are measured from the
/// tag byte; the optional `0xff` shifts everything after it by one.
mod tag {
    pub(super) const LINE: u8 = 0x1e;
    pub(super) const CIRCLE: u8 = 0x1f;
    pub(super) const ELLIPSE: u8 = 0x20;
    pub(super) const PLANE: u8 = 0x32;
    pub(super) const CYLINDER: u8 = 0x33;
    pub(super) const CONE: u8 = 0x34;
    pub(super) const SPHERE: u8 = 0x35;
    pub(super) const TORUS: u8 = 0x36;
}

/// How a body host reads the orientation marker of a curve record.
///
/// A `SolidWorks` stream states `0x2b` for a curve whose stored parameter
/// direction runs against its owning edge, from the start vertex to the end
/// vertex, and `0x2d` for a curve that runs with it; the carrier scan turns the
/// `0x2b` curves toward their edge. A hosted (Solid Edge) stream keeps its own
/// reading: the scan leaves every curve as stored, and the hosted graph build
/// reverses a circle or ellipse whose record sense is `-` (`0x2d`) and that
/// states no parameter range (see [`CurveCarrier::sense_reversed`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum CurveMarkers {
    #[default]
    SolidWorks,
    Hosted,
}

impl CurveMarkers {
    /// The marker byte of a curve that the carrier scan turns toward its
    /// owning edge, if the host has one.
    const fn against_edge(self) -> Option<u8> {
        match self {
            Self::SolidWorks => Some(0x2b),
            Self::Hosted => None,
        }
    }
}

const COMPACT_REF_COUNT: usize = 5;
const DELTAS_REF_STRIDE: usize = 3;
const DELTAS_MARKER_OFFSET: usize = analytic::REFS + COMPACT_REF_COUNT * DELTAS_REF_STRIDE;

/// f64 count for each analytic tag; `None` if the tag is not an analytic carrier.
fn analytic_value_count(tt: u8) -> Option<usize> {
    Some(match tt {
        tag::LINE => 6,
        tag::CIRCLE => 10,
        tag::ELLIPSE => 11,
        tag::PLANE => 9,
        tag::CYLINDER => 10,
        tag::CONE => 12,
        tag::SPHERE => 10,
        tag::TORUS => 11,
        _ => return None,
    })
}

fn unit_length(values: &[f64]) -> bool {
    (norm3(values) - 1.0).abs() <= EPS_BREP_UNIT_LENGTH_E9
}

fn orthonormal(left: &[f64], right: &[f64]) -> bool {
    unit_length(left)
        && unit_length(right)
        && (left[0] * right[0] + left[1] * right[1] + left[2] * right[2]).abs()
            <= EPS_BREP_ORTHONORMAL_E9
}

fn valid_carrier_frame(tt: u8, values: &[f64]) -> bool {
    match tt {
        tag::LINE => unit_length(&values[3..6]),
        tag::CIRCLE | tag::ELLIPSE | tag::PLANE => orthonormal(&values[3..6], &values[6..9]),
        tag::CYLINDER => orthonormal(&values[3..6], &values[7..10]),
        tag::CONE => orthonormal(&values[3..6], &values[9..12]),
        tag::SPHERE => orthonormal(&values[4..7], &values[7..10]),
        tag::TORUS => orthonormal(&values[3..6], &values[8..11]),
        _ => false,
    }
}

fn valid_carrier_scalars(tt: u8, values: &[f64]) -> bool {
    match tt {
        tag::LINE | tag::PLANE => true,
        tag::CIRCLE => values[9] > 0.0,
        tag::ELLIPSE => values[9] >= values[10] && values[10] > 0.0,
        tag::CYLINDER => values[6] > 0.0,
        tag::CONE => {
            values[6] >= 0.0
                && values[7] > f64::EPSILON
                && values[7] < 1.0
                && values[8] > 0.0
                && (values[7] * values[7] + values[8] * values[8] - 1.0).abs()
                    <= EPS_BREP_VALID_CARRIER_SCALARS_E9
        }
        tag::SPHERE => values[3] > 0.0,
        tag::TORUS => values[6].abs() > f64::EPSILON && values[7] > 0.0,
        _ => false,
    }
}

/// A parsed analytic carrier selected by its geometry family.
#[derive(Debug, Clone)]
pub(crate) enum Carrier {
    Curve(CurveCarrier),
    Surface(SurfaceCarrier),
}

#[derive(Debug, Clone)]
pub(crate) struct CurveCarrier {
    attr: u16,
    offset: usize,
    pub(crate) end: usize,
    pub(crate) geometry: CurveGeometry,
    parameter_range: Option<cadmpeg_ir::units::FiniteVector<2>>,
    /// The stored orientation marker of the curve record. A bounded curve has its own marker, and
    /// the marker of its source curve does not count.
    pub(crate) marker: Option<u8>,
}

impl CurveCarrier {
    /// The record's sense character is `-` (`0x2d`). A hosted decode reads it as
    /// a curve that runs against its natural parameterisation.
    pub(crate) fn sense_reversed(&self) -> bool {
        self.marker == Some(b'-')
    }

    /// Rewrite the geometry and its parameter range so that the parameter
    /// direction is the owning edge direction. Returns whether the curve was
    /// turned.
    fn orient_to_edge(
        &mut self,
        ctx: &DecodeContext<'_>,
        markers: CurveMarkers,
    ) -> Result<bool, cadmpeg_core::CodecError> {
        let (Some(marker), Some(against_edge)) = (self.marker, markers.against_edge()) else {
            return Ok(false);
        };
        // A bounded curve runs from its first bound to its second. When the first has the larger
        // parameter, that is against the source curve.
        let descending = self
            .parameter_range
            .is_some_and(|range| range.get()[0] > range.get()[1]);
        if (marker == against_edge) == descending {
            return Ok(false);
        }
        self.turn(ctx)
    }

    /// Reverse the parameter direction of the geometry and its parameter range. Returns whether
    /// the geometry has a direction.
    fn turn(&mut self, ctx: &DecodeContext<'_>) -> Result<bool, cadmpeg_core::CodecError> {
        let CurveGeometry::Solved(solved) = &mut self.geometry else {
            return Ok(false);
        };
        match solved {
            SolvedCurveGeometry::Line(line) => line.reverse_parameterization(),
            SolvedCurveGeometry::Circle(circle) => circle.reverse_parameterization(),
            SolvedCurveGeometry::Ellipse(ellipse) => ellipse.reverse_parameterization(),
            SolvedCurveGeometry::Nurbs(curve) => curve.reverse_parameterization(ctx)?,
            _ => return Ok(false),
        }
        // Each reversal maps the parameter `t` to `-t`.
        self.parameter_range = self
            .parameter_range
            .map(cadmpeg_ir::units::FiniteVector::<2>::reversed_negated);
        Ok(true)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SurfaceCarrier {
    attr: u16,
    offset: usize,
    pub(crate) end: usize,
    pub(crate) geometry: SurfaceGeometry,
    orientation_reversed: bool,
    /// The marker of the record is `0x2d`: the surface normal is the opposite of the natural one.
    record_reversed: bool,
}

fn analytic_marker_candidates(body: &[u8], hdr: usize) -> Option<Vec<usize>> {
    let mut candidates = Vec::with_capacity(2);

    let partition_marker = hdr.checked_add(analytic::MARKER)?;
    if matches!(body.get(partition_marker), Some(0x2b | 0x2d)) {
        candidates.push(partition_marker);
    }

    // Deltas records encode each of the five references as [hi][lo][01].
    // The marker follows that fixed-width roster, so its position is not a
    // search result. The terminators distinguish this framing from arbitrary
    // marker-like bytes in the reference and ordinal fields.
    let refs_at = hdr.checked_add(analytic::REFS)?;
    let tripled_marker = hdr.checked_add(DELTAS_MARKER_OFFSET)?;
    let tripled_refs = (0..COMPACT_REF_COUNT).all(|index| {
        refs_at
            .checked_add(index * DELTAS_REF_STRIDE + DELTAS_REF_STRIDE - 1)
            .and_then(|at| body.get(at))
            == Some(&1)
    });
    if tripled_refs && matches!(body.get(tripled_marker), Some(0x2b | 0x2d)) {
        candidates.push(tripled_marker);
    }

    Some(candidates)
}

fn parse_carrier_at_marker(
    body: &[u8],
    off: usize,
    tt: u8,
    attr: u16,
    n: usize,
    marker_at: usize,
) -> Option<Carrier> {
    let values_at = marker_at.checked_add(1)?;
    let end = values_at.checked_add(n.checked_mul(8)?)?;
    let mut view = View::over_retained(body);
    view.seek(values_at)?;
    let mut storage = [0_f64; 12];
    let vals = storage.get_mut(..n)?;
    for value in vals.iter_mut() {
        *value = view.f64_be()?;
    }
    if vals.iter().any(|value| !value.is_finite()) {
        return None;
    }
    if !valid_carrier_frame(tt, vals) || !valid_carrier_scalars(tt, vals) {
        return None;
    }

    decode_carrier_values(tt, vals, attr, off, end, body[marker_at])
}

/// Where the marker of a partition record with wide pointers lies, and the attribute.
struct WideMarker {
    marker_at: usize,
    attr: u16,
    /// A reference needs more than sixteen bits. Only the attribute has to fit sixteen bits.
    over_16_bits: bool,
}

/// The partition form with wide pointers: `attr`, the four-byte ordinal, and five references,
/// each of which takes two cells above `0x7ffe`, so that the marker lies two bytes further for
/// each wide pointer. Returns the marker position and the attribute, only when a pointer is
/// wide: the strict reading covers the others.
fn wide_partition_marker(body: &[u8], hdr: usize) -> Option<WideMarker> {
    let mut at = hdr;
    let mut attr = 0_u16;
    let mut over_16_bits = false;
    for slot in 0..=COMPACT_REF_COUNT {
        let value = typed::read_ref(body, &mut at)?;
        over_16_bits |= value > u32::from(u16::MAX);
        if slot == 0 {
            attr = u16::try_from(value).ok()?;
            at = at.checked_add(4)?;
        }
    }
    (at != hdr.checked_add(analytic::MARKER)?).then_some(WideMarker {
        marker_at: at,
        attr,
        over_16_bits,
    })
}

/// How a carrier was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Framing {
    /// The fixed offsets, or the deltas framing.
    Strict,
    /// The partition framing that follows wide pointers.
    Wide,
    /// The same, with a reference that needs more than sixteen bits.
    WideOver16,
}

/// Try to parse a compact analytic carrier whose tag byte pair `00 TT` begins at
/// `off`. The partition and deltas framings are both considered, and a carrier
/// is returned only when exactly one framing passes all structural and geometry
/// invariants.
pub(crate) fn parse_carrier(body: &[u8], off: usize) -> Option<Carrier> {
    parse_carrier_with(body, off, false)
}

/// [`parse_carrier`], with the partition framing that follows wide pointers when `wide` is set.
pub(crate) fn parse_carrier_with(body: &[u8], off: usize, wide: bool) -> Option<Carrier> {
    parse_carrier_framed(body, off, wide).map(|(carrier, _)| carrier)
}

/// [`parse_carrier_with`], and the framing that read the carrier.
pub(crate) fn parse_carrier_framed(
    body: &[u8],
    off: usize,
    wide: bool,
) -> Option<(Carrier, Framing)> {
    if body.get(off) != Some(&0x00) {
        return None;
    }
    let tt = *body.get(off.checked_add(1)?)?;
    let n = analytic_value_count(tt)?;

    // The optional 0xff after the tag shifts the fixed header by one byte.
    let tag_end = off.checked_add(2)?;
    let has_ff = body.get(tag_end) == Some(&0xff);
    let hdr = tag_end.checked_add(usize::from(has_ff))?;
    let attr = View::u16_be_at(body, hdr)?;
    let mut candidates: Vec<(Carrier, Framing)> = analytic_marker_candidates(body, hdr)?
        .into_iter()
        .filter_map(|marker_at| parse_carrier_at_marker(body, off, tt, attr, n, marker_at))
        .map(|carrier| (carrier, Framing::Strict))
        .collect();
    if wide {
        if let Some(found) = wide_partition_marker(body, hdr) {
            if matches!(body.get(found.marker_at), Some(0x2b | 0x2d)) {
                let framing = if found.over_16_bits {
                    Framing::WideOver16
                } else {
                    Framing::Wide
                };
                candidates.extend(
                    parse_carrier_at_marker(body, off, tt, found.attr, n, found.marker_at)
                        .map(|carrier| (carrier, framing)),
                );
            }
        }
    }
    let mut candidates = candidates.into_iter();
    let carrier = candidates.next()?;
    candidates.next().is_none().then_some(carrier)
}

/// Map a tag's decoded f64 run to IR geometry, applying the ×1000 length rule to
/// coordinates and radii only.
fn decode_carrier_values(
    tt: u8,
    v: &[f64],
    attr: u16,
    offset: usize,
    end: usize,
    marker: u8,
) -> Option<Carrier> {
    let curve = |geometry| {
        Carrier::Curve(CurveCarrier {
            attr,
            offset,
            end,
            geometry,
            parameter_range: None,
            marker: Some(marker),
        })
    };
    let surface = |geometry| {
        Carrier::Surface(SurfaceCarrier {
            attr,
            offset,
            end,
            geometry,
            orientation_reversed: tt == tag::TORUS && v[6].is_sign_negative(),
            record_reversed: marker == 0x2d,
        })
    };
    let g = match tt {
        tag::LINE => curve(CurveGeometry::Solved(SolvedCurveGeometry::Line(
            LineCurve::new(
                FinitePoint3::new(scale_point(&v[0..3]))?,
                direction(&v[3..6])?,
            ),
        ))),
        tag::CIRCLE => curve(CurveGeometry::Solved(SolvedCurveGeometry::Circle(
            CircleCurve::new(
                FinitePoint3::new(scale_point(&v[0..3]))?,
                frame(&v[3..6], &v[6..9])?,
                PositiveLength::new(v[9] * LEN_TO_MM)?,
            ),
        ))),
        tag::ELLIPSE => curve(CurveGeometry::Solved(SolvedCurveGeometry::Ellipse(
            EllipseCurve::try_from_parts(
                FinitePoint3::new(scale_point(&v[0..3]))?,
                frame(&v[3..6], &v[6..9])?,
                PositiveLength::new(v[9] * LEN_TO_MM)?,
                PositiveLength::new(v[10] * LEN_TO_MM)?,
            )
            .ok()?,
        ))),
        tag::PLANE => surface(SurfaceGeometry::Solved(SolvedSurfaceGeometry::Plane(
            PlaneSurface::new(
                FinitePoint3::new(scale_point(&v[0..3]))?,
                frame(&v[3..6], &v[6..9])?,
            ),
        ))),
        tag::CYLINDER => surface(SurfaceGeometry::Solved(SolvedSurfaceGeometry::Cylinder(
            CylinderSurface::new(
                FinitePoint3::new(scale_point(&v[0..3]))?,
                frame(&v[3..6], &v[7..10])?,
                PositiveLength::new(v[6] * LEN_TO_MM)?,
            ),
        ))),
        tag::CONE => {
            // origin(3) axis(3) radius sin cos refdir(3). Admission requires
            // a positive sine below one and a positive cosine.
            let half_angle = v[7].asin();
            return Some(surface(SurfaceGeometry::Solved(
                SolvedSurfaceGeometry::Cone(ConeSurface::new(
                    FinitePoint3::new(scale_point(&v[0..3]))?,
                    frame(&v[3..6], &v[9..12])?,
                    NonNegativeLength::new(v[6] * LEN_TO_MM)?,
                    PositiveReal::ONE,
                    Angle::new(half_angle)?,
                )),
            )));
        }
        tag::SPHERE => surface(SurfaceGeometry::Solved(SolvedSurfaceGeometry::Sphere(
            SphereSurface::new(
                FinitePoint3::new(scale_point(&v[0..3]))?,
                frame(&v[4..7], &v[7..10])?,
                NonZeroLength::new(v[3] * LEN_TO_MM)?,
            ),
        ))),
        tag::TORUS => {
            return Some(surface(SurfaceGeometry::Solved(
                SolvedSurfaceGeometry::Torus(TorusSurface::new(
                    FinitePoint3::new(scale_point(&v[0..3]))?,
                    frame(&v[3..6], &v[8..11])?,
                    PositiveLength::new(v[6].abs() * LEN_TO_MM)?,
                    NonZeroLength::new(v[7] * LEN_TO_MM)?,
                )),
            )));
        }
        _ => return None,
    };
    Some(g)
}

/// Return the typed curve carried by one stream-local attribute.
pub(crate) fn curve_by_attr(
    ctx: &DecodeContext<'_>,
    body: &[u8],
    attr: u16,
) -> Result<Option<CurveGeometry>, cadmpeg_core::CodecError> {
    let carriers = scan_carriers_stored(ctx, body)?;
    carriers
        .curve(attr)
        .map(|indexed| {
            indexed
                .carrier()
                .geometry
                .try_clone_for_decode(ctx, "SLDPRT patch curve geometry copy")
        })
        .transpose()
}

/// Replace the scalar run of one compact analytic carrier.
pub(crate) fn patch_compact_values(
    ctx: &DecodeContext<'_>,
    body: &mut [u8],
    attr: u16,
    values: &[f64],
) -> Result<bool, cadmpeg_core::CodecError> {
    let carriers = scan_carriers_stored(ctx, body)?;
    let Some(indexed) = carriers.curve(attr) else {
        return Ok(false);
    };
    let carrier = indexed.carrier();
    let Some(size) = values.len().checked_mul(8) else {
        return Ok(false);
    };
    let Some(start) = carrier.end.checked_sub(size) else {
        return Ok(false);
    };
    let Some(bytes) = body.get_mut(start..carrier.end) else {
        return Ok(false);
    };
    ctx.charge_work(
        cadmpeg_core::decode::u64_from_index(size),
        "patch SLDPRT compact values",
    )?;
    for (slot, value) in bytes.chunks_exact_mut(8).zip(values) {
        slot.copy_from_slice(&value.to_be_bytes());
    }
    Ok(true)
}

/// Patch one stream-local NURBS curve without changing its storage shape.
pub(crate) fn patch_nurbs_by_attr(
    ctx: &DecodeContext<'_>,
    body: &mut [u8],
    attr: u16,
    new: &cadmpeg_ir::geometry::nurbs::NurbsCurve,
) -> Result<bool, cadmpeg_core::CodecError> {
    let carriers = scan_carriers_stored(ctx, body)?;
    let Some(indexed) = carriers.curve(attr) else {
        return Ok(false);
    };
    let mut carrier = indexed.carrier().clone();
    carrier.orient_to_edge(ctx, CurveMarkers::SolidWorks)?;
    let Some(SolvedCurveGeometry::Nurbs(old)) = carrier.geometry.solved() else {
        return Ok(false);
    };
    Ok(patch_nurbs_curve(ctx, body, carrier.offset, old, new, 0.001)?.is_some())
}

#[cfg(test)]
mod tests {
    use super::index::scan_carriers;
    use super::{parse_carrier, parse_carrier_framed, parse_carrier_with, tag, Carrier, Framing};
    use cadmpeg_ir::geometry::SolvedCurveGeometry;
    use cadmpeg_ir::geometry::SolvedSurfaceGeometry;
    use cadmpeg_ir::math::Point3;
    use cadmpeg_ir::math::Vector3;

    fn compact_carrier(tag: u8, attr: u16, values: &[f64]) -> Vec<u8> {
        let mut bytes = vec![0, tag];
        bytes.extend_from_slice(&attr.to_be_bytes());
        bytes.extend_from_slice(&[0; 14]);
        bytes.push(0x2b);
        for value in values {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes
    }

    fn tripled_compact_carrier(
        tag: u8,
        attr: u16,
        refs: [u16; 5],
        values: &[f64],
        has_ff: bool,
    ) -> Vec<u8> {
        let mut bytes = vec![0, tag];
        if has_ff {
            bytes.push(0xff);
        }
        bytes.extend_from_slice(&attr.to_be_bytes());
        bytes.extend_from_slice(&[0; 4]);
        for reference in refs {
            bytes.extend_from_slice(&reference.to_be_bytes());
            bytes.push(1);
        }
        bytes.push(0x2b);
        for value in values {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes
    }

    /// A partition record whose attribute and references are pushed as pointers: a value above
    /// `0x7ffe` takes two cells.
    fn wide_compact_carrier(tag: u8, attr: u32, refs: [u32; 5], values: &[f64]) -> Vec<u8> {
        let push = |bytes: &mut Vec<u8>, value: u32| {
            if value <= 0x7ffe {
                bytes.extend_from_slice(&u16::try_from(value).unwrap().to_be_bytes());
            } else {
                bytes.extend_from_slice(
                    &(0x8000 | u16::try_from(value & 0x7fff).unwrap()).to_be_bytes(),
                );
                bytes.extend_from_slice(&u16::try_from(value >> 15).unwrap().to_be_bytes());
            }
        };
        let mut bytes = vec![0, tag];
        push(&mut bytes, attr);
        bytes.extend_from_slice(&[0; 4]);
        for reference in refs {
            push(&mut bytes, reference);
        }
        bytes.push(0x2b);
        for value in values {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes
    }

    #[test]
    fn a_hosted_scan_reads_a_compact_carrier_whose_pointers_are_wide() {
        let values = [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.001, 0.0, 1.0, 0.0];
        let bytes = wide_compact_carrier(tag::CYLINDER, 40_000, [1, 33_000, 2, 3, 40_001], &values);
        assert!(parse_carrier(&bytes, 0).is_none());
        let Some(Carrier::Surface(carrier)) = parse_carrier_with(&bytes, 0, true) else {
            panic!("expected a surface carrier");
        };
        assert_eq!(carrier.attr, 40_000);
        assert_eq!(carrier.end, bytes.len());
        // Without wide pointers the strict reading is the only one.
        let narrow = compact_carrier(tag::CYLINDER, 7, &values);
        assert_eq!(
            parse_carrier_with(&narrow, 0, true).map(|c| matches!(c, Carrier::Surface(_))),
            Some(true)
        );
    }

    #[test]
    fn a_reference_above_sixteen_bits_does_not_stop_a_wide_carrier() {
        let values = [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.001, 0.0, 1.0, 0.0];
        let bytes =
            wide_compact_carrier(tag::CYLINDER, 40_000, [1, 3_000_000, 2, 3, 40_001], &values);
        let Some((Carrier::Surface(carrier), framing)) = parse_carrier_framed(&bytes, 0, true)
        else {
            panic!("expected a surface carrier");
        };
        assert_eq!(framing, Framing::WideOver16);
        assert_eq!(carrier.attr, 40_000);
        // The attribute is the key, so it has to fit sixteen bits.
        let wide_attr = wide_compact_carrier(tag::CYLINDER, 3_000_000, [1, 2, 3, 4, 5], &values);
        assert!(parse_carrier_framed(&wide_attr, 0, true).is_none());
    }

    #[test]
    fn analytic_surface_frames_follow_the_source_axis_order() {
        let reference = Vector3::new(0.0, 1.0, 0.0);
        let axis = Vector3::new(0.0, 0.0, 1.0);
        for (kind, values, expected_v) in [
            (
                tag::PLANE,
                vec![0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0],
                Vector3::new(-1.0, 0.0, 0.0),
            ),
            (
                tag::CYLINDER,
                vec![0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.001, 0.0, 1.0, 0.0],
                axis,
            ),
            (
                tag::SPHERE,
                vec![0.0, 0.0, 0.0, 0.001, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0],
                axis,
            ),
            (
                tag::TORUS,
                vec![0.0, 0.0, 0.0, 0.0, 0.0, 1.0, -0.002, 0.001, 0.0, 1.0, 0.0],
                axis,
            ),
        ] {
            let bytes = compact_carrier(kind, 7, &values);
            let Carrier::Surface(carrier) = parse_carrier(&bytes, 0).unwrap() else {
                panic!("expected surface carrier");
            };
            let frame = match carrier.geometry.solved() {
                Some(SolvedSurfaceGeometry::Plane(plane)) => {
                    let (normal, u_axis) = (plane.frame().axis(), plane.frame().reference());
                    Some((*u_axis.as_raw(), normal.as_raw().cross(*u_axis.as_raw())))
                }
                Some(SolvedSurfaceGeometry::Cylinder(cylinder)) => Some((
                    *cylinder.frame().reference().as_raw(),
                    *cylinder.frame().axis().as_raw(),
                )),
                Some(SolvedSurfaceGeometry::Sphere(sphere)) => Some((
                    *sphere.frame().reference().as_raw(),
                    *sphere.frame().axis().as_raw(),
                )),
                Some(SolvedSurfaceGeometry::Torus(torus)) => Some((
                    *torus.frame().reference().as_raw(),
                    *torus.frame().axis().as_raw(),
                )),
                _ => None,
            };
            assert_eq!(frame, Some((reference, expected_v)));
        }
    }

    #[test]
    fn scan_does_not_skip_overlapping_carrier_starts() {
        let arena = cadmpeg_core::decode::DecodeArena::new();
        let (ctx, _) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
            &[],
            &arena,
            &cadmpeg_core::decode::DecodePolicy::service(),
        )
        .unwrap();
        let mut bytes = compact_carrier(tag::LINE, 7, &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        bytes.truncate(60);
        bytes.extend(compact_carrier(
            tag::LINE,
            8,
            &[1.0, 2.0, 3.0, 0.0, 0.0, 1.0],
        ));

        let carriers =
            scan_carriers(&ctx, &bytes, super::CurveMarkers::SolidWorks).expect("carrier scan");

        assert!(carriers.curve(7).is_some());
        assert!(carriers.curve(8).is_some());
    }

    #[test]
    fn parses_tripled_compact_carrier_at_structural_marker() {
        for has_ff in [false, true] {
            let bytes = tripled_compact_carrier(
                tag::LINE,
                7,
                [1, 0x2b00, 2, 3, 4],
                &[1_000_000_000.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                has_ff,
            );

            let Carrier::Curve(carrier) =
                parse_carrier(&bytes, 0).expect("tripled compact carrier")
            else {
                panic!("expected curve carrier");
            };
            assert_eq!(carrier.attr, 7);
            assert_eq!(carrier.end, bytes.len());
            let Some(SolvedCurveGeometry::Line(line_curve)) = carrier.geometry.solved() else {
                panic!("expected line");
            };
            let origin = line_curve.origin().get();
            let direction = *line_curve.direction().as_raw();
            assert_eq!(origin, Point3::new(1_000_000_000_000.0, 0.0, 0.0));
            assert_eq!(direction, Vector3::new(1.0, 0.0, 0.0));
        }
    }

    #[test]
    fn parses_verified_cone_layout() {
        let root_half = std::f64::consts::FRAC_1_SQRT_2;
        let bytes = compact_carrier(
            tag::CONE,
            7,
            &[
                0.0, 0.0, 0.0067, 0.0, 0.0, -1.0, 0.0015, root_half, root_half, -1.0, 0.0, 0.0,
            ],
        );
        let Carrier::Surface(carrier) = parse_carrier(&bytes, 0).expect("required invariant")
        else {
            panic!("expected surface carrier");
        };
        let Some(SolvedSurfaceGeometry::Cone(cone_surface)) = carrier.geometry.solved() else {
            panic!("expected cone");
        };
        let origin = cone_surface.origin().get();
        let axis = *cone_surface.frame().axis().as_raw();
        let ref_direction = *cone_surface.frame().reference().as_raw();
        let radius = cone_surface.radius().get();
        let ratio = cone_surface.ratio().get();
        let half_angle = cone_surface.half_angle().get();
        assert_eq!(origin, Point3::new(0.0, 0.0, 6.7));
        assert_eq!(axis, Vector3::new(0.0, 0.0, -1.0));
        assert_eq!(ref_direction, Vector3::new(-1.0, 0.0, 0.0));
        assert!((radius - 1.5).abs() < 1.0e-12);
        assert_eq!(ratio, 1.0);
        assert!((half_angle - std::f64::consts::FRAC_PI_4).abs() < 1.0e-12);
    }

    #[test]
    fn the_sense_character_of_a_compact_curve_record_is_kept() {
        let circle = [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.002];
        for (sense, reversed) in [(b'+', false), (b'-', true)] {
            let mut bytes = compact_carrier(tag::CIRCLE, 8, &circle);
            bytes[18] = sense;
            let Some(Carrier::Curve(carrier)) = parse_carrier(&bytes, 0) else {
                panic!("expected curve carrier");
            };
            assert_eq!(carrier.sense_reversed(), reversed);
        }
    }

    #[test]
    fn parses_verified_torus_layout() {
        let bytes = compact_carrier(
            tag::TORUS,
            8,
            &[
                0.0, 0.0, 0.0002, 0.0, 0.0, -1.0, 0.0022, 0.0002, -1.0, 0.0, 0.0,
            ],
        );
        let Carrier::Surface(carrier) = parse_carrier(&bytes, 0).expect("required invariant")
        else {
            panic!("expected surface carrier");
        };
        let Some(SolvedSurfaceGeometry::Torus(torus_surface)) = carrier.geometry.solved() else {
            panic!("expected torus");
        };
        let center = torus_surface.center().get();
        let axis = *torus_surface.frame().axis().as_raw();
        let ref_direction = *torus_surface.frame().reference().as_raw();
        let major_radius = torus_surface.major_radius().get();
        let minor_radius = torus_surface.minor_radius().get();
        assert_eq!(center, Point3::new(0.0, 0.0, 0.2));
        assert_eq!(axis, Vector3::new(0.0, 0.0, -1.0));
        assert_eq!(ref_direction, Vector3::new(-1.0, 0.0, 0.0));
        assert!((major_radius - 2.2).abs() < 1.0e-12);
        assert!((minor_radius - 0.2).abs() < 1.0e-12);
        assert!(!carrier.orientation_reversed);
    }

    /// The marker of a curve record that runs with its owning edge.
    fn with_edge_direction_marker(mut bytes: Vec<u8>) -> Vec<u8> {
        const MARKER_AT: usize = 18;
        assert_eq!(bytes[MARKER_AT], 0x2b);
        bytes[MARKER_AT] = 0x2d;
        bytes
    }

    fn scan_context() -> (
        cadmpeg_core::decode::DecodeArena,
        cadmpeg_core::decode::DecodePolicy,
    ) {
        (
            cadmpeg_core::decode::DecodeArena::new(),
            cadmpeg_core::decode::DecodePolicy::service(),
        )
    }

    #[test]
    fn against_edge_marker_turns_a_circle_toward_the_edge_direction() {
        let (arena, policy) = scan_context();
        let (ctx, _) =
            cadmpeg_core::decode::DecodeContext::from_root_bytes(&[], &arena, &policy).unwrap();
        let values = [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.002];
        let against = compact_carrier(tag::CIRCLE, 8, &values);
        let with_edge = with_edge_direction_marker(compact_carrier(tag::CIRCLE, 9, &values));
        let mut bytes = against;
        bytes.extend(with_edge);

        let axis_of = |index: &super::index::CarrierIndex, attr: u16| {
            let Some(SolvedCurveGeometry::Circle(circle)) = index
                .curve(attr)
                .expect("circle")
                .carrier()
                .geometry
                .solved()
            else {
                panic!("expected circle");
            };
            *circle.frame().axis().as_raw()
        };
        let oriented =
            scan_carriers(&ctx, &bytes, super::CurveMarkers::SolidWorks).expect("oriented scan");
        let stored = super::index::scan_carriers_stored(&ctx, &bytes).expect("stored scan");

        assert_eq!(axis_of(&oriented, 8), Vector3::new(0.0, 0.0, -1.0));
        assert_eq!(axis_of(&oriented, 9), Vector3::new(0.0, 0.0, 1.0));
        assert_eq!(axis_of(&stored, 8), Vector3::new(0.0, 0.0, 1.0));
    }

    #[test]
    fn a_hosted_scan_leaves_every_curve_as_stored() {
        let (arena, policy) = scan_context();
        let (ctx, _) =
            cadmpeg_core::decode::DecodeContext::from_root_bytes(&[], &arena, &policy).unwrap();
        let values = [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.002];
        let mut bytes = compact_carrier(tag::CIRCLE, 8, &values);
        bytes.extend(with_edge_direction_marker(compact_carrier(
            tag::CIRCLE,
            9,
            &values,
        )));
        let hosted = scan_carriers(&ctx, &bytes, super::CurveMarkers::Hosted).expect("hosted scan");
        for attr in [8, 9] {
            let Some(SolvedCurveGeometry::Circle(circle)) = hosted
                .curve(attr)
                .expect("circle")
                .carrier()
                .geometry
                .solved()
            else {
                panic!("expected circle");
            };
            assert_eq!(*circle.frame().axis().as_raw(), Vector3::new(0.0, 0.0, 1.0));
        }
        // The record sense stays readable for the hosted graph build.
        assert!(!hosted.curve(8).unwrap().carrier().sense_reversed());
        assert!(hosted.curve(9).unwrap().carrier().sense_reversed());
    }

    #[test]
    fn against_edge_marker_turns_a_line_and_an_ellipse() {
        let (arena, policy) = scan_context();
        let (ctx, _) =
            cadmpeg_core::decode::DecodeContext::from_root_bytes(&[], &arena, &policy).unwrap();
        let mut bytes = compact_carrier(tag::LINE, 7, &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        bytes.extend(compact_carrier(
            tag::ELLIPSE,
            8,
            &[0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.004, 0.002],
        ));

        let carriers =
            scan_carriers(&ctx, &bytes, super::CurveMarkers::SolidWorks).expect("oriented scan");

        let Some(SolvedCurveGeometry::Line(line)) =
            carriers.curve(7).expect("line").carrier().geometry.solved()
        else {
            panic!("expected line");
        };
        assert_eq!(*line.direction().as_raw(), Vector3::new(-1.0, 0.0, 0.0));
        let Some(SolvedCurveGeometry::Ellipse(ellipse)) = carriers
            .curve(8)
            .expect("ellipse")
            .carrier()
            .geometry
            .solved()
        else {
            panic!("expected ellipse");
        };
        assert_eq!(
            *ellipse.frame().axis().as_raw(),
            Vector3::new(0.0, 0.0, -1.0)
        );
    }

    #[test]
    fn rejects_nonorthogonal_analytic_frame() {
        let bytes = compact_carrier(
            tag::CIRCLE,
            8,
            &[0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 1.0, 0.002],
        );

        assert!(parse_carrier(&bytes, 0).is_none());
    }

    #[test]
    fn rejects_invalid_analytic_radii() {
        let ellipse = compact_carrier(
            tag::ELLIPSE,
            8,
            &[0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.001, 0.002],
        );
        let torus = compact_carrier(
            tag::TORUS,
            9,
            &[0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.001, 0.0, 1.0, 0.0, 0.0],
        );

        assert!(parse_carrier(&ellipse, 0).is_none());
        assert!(parse_carrier(&torus, 0).is_none());
    }

    #[test]
    fn parses_spindle_torus_with_minor_radius_over_major() {
        let bytes = compact_carrier(
            tag::TORUS,
            8,
            &[
                0.0, 0.0, 0.0002, 0.0, 0.0, -1.0, 0.0022, 0.0044, -1.0, 0.0, 0.0,
            ],
        );
        let Carrier::Surface(carrier) = parse_carrier(&bytes, 0).expect("spindle torus") else {
            panic!("expected surface carrier");
        };
        let Some(SolvedSurfaceGeometry::Torus(torus_surface)) = carrier.geometry.solved() else {
            panic!("expected torus");
        };
        let major_radius = torus_surface.major_radius().get();
        let minor_radius = torus_surface.minor_radius().get();
        assert!((major_radius - 2.2).abs() < 1.0e-12);
        assert!((minor_radius - 4.4).abs() < 1.0e-12);
    }

    #[test]
    fn normalizes_negative_torus_major_radius_and_marks_orientation_reversal() {
        let bytes = compact_carrier(
            tag::TORUS,
            8,
            &[
                0.0, 0.0, 0.0002, 0.0, 0.0, -1.0, -0.0022, 0.0044, -1.0, 0.0, 0.0,
            ],
        );
        let Carrier::Surface(carrier) = parse_carrier(&bytes, 0).expect("signed-major torus")
        else {
            panic!("expected surface carrier");
        };
        let Some(SolvedSurfaceGeometry::Torus(torus_surface)) = carrier.geometry.solved() else {
            panic!("expected torus");
        };
        let major_radius = torus_surface.major_radius().get();
        let minor_radius = torus_surface.minor_radius().get();
        assert!((major_radius - 2.2).abs() < 1.0e-12);
        assert!((minor_radius - 4.4).abs() < 1.0e-12);
        assert!(carrier.orientation_reversed);
    }

    #[test]
    fn rejects_nonunit_analytic_frames() {
        let cases = [
            (tag::LINE, vec![0.0, 0.0, 0.0, 0.0, 0.0, 2.0]),
            (
                tag::CIRCLE,
                vec![0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 1.0, 0.0, 0.0, 0.002],
            ),
            (
                tag::ELLIPSE,
                vec![0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 0.0, 0.0, 0.002, 0.001],
            ),
            (
                tag::PLANE,
                vec![0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 1.0, 0.0, 0.0],
            ),
            (
                tag::CYLINDER,
                vec![0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.002, 2.0, 0.0, 0.0],
            ),
            (
                tag::CONE,
                vec![
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    1.0,
                    0.001,
                    std::f64::consts::FRAC_1_SQRT_2,
                    std::f64::consts::FRAC_1_SQRT_2,
                    2.0,
                    0.0,
                    0.0,
                ],
            ),
            (
                tag::SPHERE,
                vec![0.0, 0.0, 0.0, 0.002, 0.0, 0.0, 1.0, 2.0, 0.0, 0.0],
            ),
            (
                tag::TORUS,
                vec![0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 0.002, 0.001, 1.0, 0.0, 0.0],
            ),
        ];

        for (tag, values) in cases {
            let bytes = compact_carrier(tag, 9, &values);
            assert!(
                parse_carrier(&bytes, 0).is_none(),
                "accepted tag {tag:#04x}"
            );
        }
    }

    /// A stored cone sine outside the unit interval is not a CONE record: the
    /// unit identity in `valid_carrier_scalars` refuses it, so it never reaches
    /// `asin`.
    #[test]
    fn a_cone_sine_outside_the_unit_interval_is_not_a_cone_record() {
        let bytes = compact_carrier(
            tag::CONE,
            8,
            &[0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.001, 2.0, 1.0, 1.0, 0.0, 0.0],
        );

        assert!(parse_carrier(&bytes, 0).is_none());
    }

    /// A stored cone sine inside the unit interval is its own arcsine.
    #[test]
    fn a_cone_sine_inside_the_unit_interval_is_its_own_arcsine() {
        let bytes = compact_carrier(
            tag::CONE,
            8,
            &[0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.001, 0.6, 0.8, 1.0, 0.0, 0.0],
        );
        let Carrier::Surface(carrier) = parse_carrier(&bytes, 0).expect("required invariant")
        else {
            panic!("expected surface carrier");
        };
        let Some(SolvedSurfaceGeometry::Cone(cone_surface)) = carrier.geometry.solved() else {
            panic!("expected cone");
        };

        assert_eq!(cone_surface.half_angle().get(), 0.6_f64.asin());
    }

    #[test]
    fn a_cone_sine_just_above_one_is_refused() {
        let sine = 1.0 + 4.0e-10;
        let bytes = compact_carrier(
            tag::CONE,
            8,
            &[
                0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.001, sine, 1.0e-8, 1.0, 0.0, 0.0,
            ],
        );
        assert!(parse_carrier(&bytes, 0).is_none());
    }

    #[test]
    fn a_negative_cone_sine_is_refused_without_changing_its_chart() {
        let root_half = std::f64::consts::FRAC_1_SQRT_2;
        let bytes = compact_carrier(
            tag::CONE,
            8,
            &[
                0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.001, -root_half, root_half, 1.0, 0.0, 0.0,
            ],
        );
        assert!(parse_carrier(&bytes, 0).is_none());
    }

    #[test]
    fn rejects_invalid_cone_angle_pair() {
        let bytes = compact_carrier(
            tag::CONE,
            8,
            &[0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.001, 0.5, 0.5, 1.0, 0.0, 0.0],
        );

        assert!(parse_carrier(&bytes, 0).is_none());
    }
}

#[cfg(test)]
mod curve_direction_tests;
#[cfg(test)]
mod patch_tests;
