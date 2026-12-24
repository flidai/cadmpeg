// SPDX-License-Identifier: Apache-2.0
//! Curves that a parameter-space B-spline draws on a support surface.
//!
//! A `00 89` record names a support surface and a two-dimensional `00 86`
//! B-spline in the parameters of that surface. The model-space curve is the
//! surface evaluated along the B-spline, with the B-spline's parameter.

use std::collections::HashMap;

use cadmpeg_core::decode::{u64_from_index, DecodeContext, View};
use cadmpeg_core::CodecError;
use cadmpeg_ir::geometry::analytic::{CylinderSurface, PlaneSurface};
use cadmpeg_ir::geometry::nurbs::NurbsCurve;
use cadmpeg_ir::geometry::{
    CurveGeometry, SolvedCurveGeometry, SolvedSurfaceGeometry, SurfaceGeometry,
};
use cadmpeg_ir::math::{Point2, Point3, Vector3};

use super::index::CarrierIndex;
use super::spline::{self, ParameterCurve};
use super::{CurveCarrier, LEN_TO_MM};
use crate::layout::surface_curve_00_89 as record;

const TAG: u8 = 0x89;
/// The absent-value scalar of a null tolerance.
const NULL_TOLERANCE: f64 = -31_415_800_000_000.0;
/// The largest distance between the exact curve and its cubic representation,
/// a hundredth of the Parasolid session precision of 1e-8 m.
const FIT_TOLERANCE_MM: f64 = 1.0e-7;
/// The largest distance that is accepted between a curve on a B-spline surface, cone, sphere, or
/// torus and its cubic representation, a tenth of the session precision.
const FITTED_TOLERANCE_MM: f64 = 1.0e-6;
/// The largest distance by which a parameter curve leaves the knot range of its surface, as a part
/// of that range.
const KNOT_ROUNDING: f64 = 1.0e-6;
/// The cubic error bound needs the parameter curve's derivatives through the
/// third, and that its fourth derivative is zero.
const MAX_DEGREE: usize = 3;
/// The most cubic segments that represent one curve. A thread helix of many
/// turns needs thousands, and a modeler spends minutes on such a curve, so its
/// edge stays untyped.
const MAX_SEGMENTS: u32 = 512;

/// One `00 89` record: its offsets and references.
struct Record {
    offset: usize,
    end: usize,
    attr: u16,
    surface: u16,
    curve: u16,
    marker: u8,
}

fn record_at(bytes: &[u8], offset: usize) -> Option<Record> {
    if bytes.get(offset..offset + 2) != Some(&[0x00, TAG]) {
        return None;
    }
    let body = offset + 2 + usize::from(bytes.get(offset + 2) == Some(&0xff));
    let marker = *bytes.get(body + record::MARKER)?;
    if !matches!(marker, 0x2b | 0x2d) {
        return None;
    }
    let attr = View::u16_be_at(bytes, body + record::ATTR)?;
    let surface = View::u16_be_at(bytes, body + record::SURFACE)?;
    let curve = View::u16_be_at(bytes, body + record::PARAMETER_CURVE)?;
    let original = View::u16_be_at(bytes, body + record::ORIGINAL)?;
    let tolerance = View::f64_be_at(bytes, body + record::TOLERANCE)?;
    // Only a null original and an absent tolerance state the exact composition.
    (attr > 1 && surface > 1 && curve > 1 && original <= 1 && tolerance == NULL_TOLERANCE)
        .then_some(Record {
            offset,
            end: body + record::LEN,
            attr,
            surface,
            curve,
            marker,
        })
}

/// Charge one pass over the poles of `curve`. Any number of records can name one curve.
fn charge_poles(ctx: &DecodeContext<'_>, curve: &ParameterCurve) -> Result<(), CodecError> {
    ctx.charge_work(
        u64_from_index(curve.poles.len()),
        "read Parasolid parameter curve",
    )
}

/// The blend of each `00 89` curve that crosses a rolling-ball blend at one place of its spine.
///
/// The first parameter of a blend is the parameter of its spine, and the second runs from 0 at the
/// first support to 1 at the second. A curve whose first parameter does not change is a
/// cross-section of the blend.
pub(super) fn blend_sections(
    ctx: &DecodeContext<'_>,
    bytes: &[u8],
    carriers: &CarrierIndex,
) -> Result<HashMap<u16, u16>, CodecError> {
    /// The largest change of the spine parameter, in metres or radians. The ends of the curve are
    /// checked in space as well.
    const SAME_PLACE: f64 = 1.0e-4;
    ctx.charge_work(u64_from_index(bytes.len()), "scan Parasolid surface curves")?;
    let mut out = HashMap::new();
    let mut curves = None;
    for offset in 0..bytes.len() {
        let Some(found) = record_at(bytes, offset) else {
            continue;
        };
        if carriers.blend(found.surface).is_none() {
            continue;
        }
        let curves = match &mut curves {
            Some(curves) => curves,
            None => curves.insert(spline::scan_parameter_curves(ctx, bytes)?),
        };
        let Some(curve) = curves.get(&found.curve) else {
            continue;
        };
        charge_poles(ctx, curve)?;
        if curve
            .poles
            .iter()
            .all(|pole| (pole.u - curve.poles[0].u).abs() <= SAME_PLACE)
        {
            ctx.admit_hash_map_entry(&mut out, &found.attr, "index blend cross-sections")?;
            out.entry(found.attr).or_insert(found.surface);
        }
    }
    Ok(out)
}

/// Decode the `00 89` curves on a plane, cylinder, cone, sphere, torus, or B-spline surface.
pub(super) fn scan(
    ctx: &DecodeContext<'_>,
    bytes: &[u8],
    carriers: &CarrierIndex,
) -> Result<Vec<CurveCarrier>, CodecError> {
    ctx.charge_work(u64_from_index(bytes.len()), "scan Parasolid surface curves")?;
    let mut records = Vec::new();
    for offset in 0..bytes.len() {
        if let Some(found) = record_at(bytes, offset) {
            ctx.push_vec(
                &mut records,
                found,
                "collect Parasolid surface curve records",
            )?;
        }
    }
    let mut out = Vec::new();
    if records.is_empty() {
        return Ok(out);
    }
    let curves = spline::scan_parameter_curves(ctx, bytes)?;
    for found in records {
        let (Some(surface), Some(curve)) =
            (carriers.surface(found.surface), curves.get(&found.curve))
        else {
            continue;
        };
        charge_poles(ctx, curve)?;
        let nurbs = match &surface.geometry {
            SurfaceGeometry::Solved(SolvedSurfaceGeometry::Cylinder(cylinder)) => {
                cylinder_curve(ctx, cylinder, curve)?
            }
            SurfaceGeometry::Solved(SolvedSurfaceGeometry::Plane(plane)) => {
                plane_curve(ctx, plane, curve)?
            }
            other => fitted_curve(ctx, other, curve)?,
        };
        let Some(nurbs) = nurbs else {
            continue;
        };
        ctx.push_vec(
            &mut out,
            CurveCarrier {
                marker: Some(found.marker),
                attr: found.attr,
                offset: found.offset,
                end: found.end,
                geometry: CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(nurbs)),
                parameter_range: None,
            },
            "collect Parasolid surface curves",
        )?;
    }
    Ok(out)
}

/// The Bézier points of the span `knots[span]..knots[span + 1]`.
fn span_controls(curve: &ParameterCurve, span: usize) -> Option<[Point2; MAX_DEGREE + 1]> {
    let degree = curve.degree;
    let (low, high) = (*curve.knots.get(span)?, *curve.knots.get(span + 1)?);
    let mut out = [Point2::new(0.0, 0.0); MAX_DEGREE + 1];
    // The point `index` is the polar form at `degree - index` times the low end and `index`
    // times the high end.
    for (index, slot) in out.iter_mut().enumerate().take(degree + 1) {
        let mut work = [Point2::new(0.0, 0.0); MAX_DEGREE + 1];
        for (offset, value) in work.iter_mut().enumerate().take(degree + 1) {
            *value = *curve.poles.get((span + offset).checked_sub(degree)?)?;
        }
        for level in 1..=degree {
            let at = if level <= degree - index { low } else { high };
            for offset in (level..=degree).rev() {
                let left = *curve.knots.get((span + offset).checked_sub(degree)?)?;
                let right = *curve.knots.get(span + offset + 1 - level)?;
                let ratio = (at - left) / (right - left);
                let (from, to) = (work[offset - 1], work[offset]);
                work[offset] = Point2::new(
                    from.u + ratio * (to.u - from.u),
                    from.v + ratio * (to.v - from.v),
                );
            }
        }
        *slot = work[degree];
    }
    Some(out)
}

/// The value and the first derivative of a Bézier span at `at` in `0..=1`.
fn span_point(controls: &[Point2], at: f64) -> (Point2, Point2) {
    let mut work = [Point2::new(0.0, 0.0); MAX_DEGREE + 1];
    work[..controls.len()].copy_from_slice(controls);
    let degree = controls.len() - 1;
    let mut tangent = Point2::new(0.0, 0.0);
    for level in 1..=degree {
        if level == degree {
            let scale = f64::from(u32::try_from(degree).unwrap_or(0));
            tangent = Point2::new(
                scale * (work[1].u - work[0].u),
                scale * (work[1].v - work[0].v),
            );
        }
        for index in 0..=degree - level {
            work[index] = Point2::new(
                work[index].u + at * (work[index + 1].u - work[index].u),
                work[index].v + at * (work[index + 1].v - work[index].v),
            );
        }
    }
    (work[0], tangent)
}

/// The largest magnitude of the angle's first, second, and third derivatives
/// over a Bézier span, from the differences of its control values.
fn angle_derivative_bounds(controls: &[Point2]) -> [f64; MAX_DEGREE] {
    let mut differences = [0.0; MAX_DEGREE + 1];
    for (slot, point) in differences.iter_mut().zip(controls) {
        *slot = point.u;
    }
    let mut bounds = [0.0; MAX_DEGREE];
    let mut factor = 1.0;
    let mut count = controls.len();
    for bound in &mut bounds {
        if count <= 1 {
            break;
        }
        count -= 1;
        factor *= f64::from(u32::try_from(count).unwrap_or(0));
        let mut largest = 0.0_f64;
        for index in 0..count {
            differences[index] = differences[index + 1] - differences[index];
            largest = largest.max(differences[index].abs());
        }
        *bound = factor * largest;
    }
    bounds
}

/// How many equal cubic Hermite segments keep the span within the fit
/// tolerance. The error of one cubic Hermite segment of length `h` is at most
/// `h^4 / 384` times the largest fourth derivative. The axial coordinate has
/// none, because its degree is at most three.
fn segment_count(controls: &[Point2], radius: f64) -> Option<u32> {
    let [first, second, third] = angle_derivative_bounds(controls);
    let fourth = radius
        * (first.powi(4)
            + 6.0 * first * first * second
            + 3.0 * second * second
            + 4.0 * first * third);
    let count = (fourth / (384.0 * FIT_TOLERANCE_MM)).powf(0.25).ceil();
    if !count.is_finite() || count > f64::from(MAX_SEGMENTS) {
        return None;
    }
    (1..=MAX_SEGMENTS).find(|candidate| f64::from(*candidate) >= count)
}

/// The cubic B-spline of a parameter curve on a circular cylinder: exact in
/// position and tangent at every segment end, within [`FIT_TOLERANCE_MM`]
/// between them.
fn cylinder_curve(
    ctx: &DecodeContext<'_>,
    cylinder: &CylinderSurface,
    curve: &ParameterCurve,
) -> Result<Option<NurbsCurve>, CodecError> {
    let degree = curve.degree;
    if !(1..=MAX_DEGREE).contains(&degree) || curve.poles.len() <= degree {
        return Ok(None);
    }
    let origin = cylinder.origin().get();
    let axis = *cylinder.frame().axis().as_raw();
    let reference = *cylinder.frame().reference().as_raw();
    let side = axis.cross(reference);
    let radius = cylinder.radius().get();
    let combine = |a: f64, b: f64, c: f64| {
        Vector3::new(
            a * reference.x + b * side.x + c * axis.x,
            a * reference.y + b * side.y + c * axis.y,
            a * reference.z + b * side.z + c * axis.z,
        )
    };
    let mut knots = Vec::new();
    let mut poles = Vec::new();
    let mut remaining = MAX_SEGMENTS;
    for span in degree..curve.poles.len() {
        let (low, high) = (curve.knots[span], curve.knots[span + 1]);
        if low >= high {
            continue;
        }
        let Some(controls) = span_controls(curve, span) else {
            return Ok(None);
        };
        let controls = &controls[..=degree];
        let Some((segments, left)) = segment_count(controls, radius)
            .and_then(|segments| Some((segments, remaining.checked_sub(segments)?)))
        else {
            return Ok(None);
        };
        remaining = left;
        ctx.charge_work(u64::from(segments), "fit Parasolid surface curve")?;
        let step = f64::from(segments).recip();
        let sample = |index: u32| {
            let (at, along) = span_point(controls, f64::from(index) * step);
            let (sin, cos) = at.u.sin_cos();
            let offset = combine(radius * cos, radius * sin, at.v * LEN_TO_MM);
            // A third of the segment along the tangent.
            let tangent = combine(
                -radius * sin * along.u * step / 3.0,
                radius * cos * along.u * step / 3.0,
                along.v * LEN_TO_MM * step / 3.0,
            );
            (
                Point3::new(
                    origin.x + offset.x,
                    origin.y + offset.y,
                    origin.z + offset.z,
                ),
                tangent,
            )
        };
        let (mut from, mut from_tangent) = sample(0);
        if poles.is_empty() {
            ctx.reserve_vec(&mut knots, 4, "collect Parasolid surface curve knots")?;
            knots.extend([low; 4]);
            ctx.push_vec(&mut poles, from, "collect Parasolid surface curve poles")?;
        }
        for index in 1..=segments {
            let (to, to_tangent) = sample(index);
            ctx.reserve_vec(&mut poles, 3, "collect Parasolid surface curve poles")?;
            poles.extend([
                Point3::new(
                    from.x + from_tangent.x,
                    from.y + from_tangent.y,
                    from.z + from_tangent.z,
                ),
                Point3::new(
                    to.x - to_tangent.x,
                    to.y - to_tangent.y,
                    to.z - to_tangent.z,
                ),
                to,
            ]);
            let knot = if index == segments {
                high
            } else {
                low + (high - low) * f64::from(index) * step
            };
            ctx.reserve_vec(&mut knots, 3, "collect Parasolid surface curve knots")?;
            knots.extend([knot; 3]);
            (from, from_tangent) = (to, to_tangent);
        }
    }
    let Some(last) = knots.last().copied() else {
        return Ok(None);
    };
    ctx.push_vec(&mut knots, last, "collect Parasolid surface curve knots")?;
    Ok(NurbsCurve::from_lanes(ctx, 3, knots, poles, None, false)?.ok())
}

/// The model-space curve of a parameter curve on a plane, with the same knots.
fn plane_curve(
    ctx: &DecodeContext<'_>,
    plane: &PlaneSurface,
    curve: &ParameterCurve,
) -> Result<Option<NurbsCurve>, CodecError> {
    let origin = plane.origin().get();
    let u_axis = *plane.frame().reference().as_raw();
    let v_axis = plane.frame().axis().as_raw().cross(u_axis);
    let Ok(degree) = u32::try_from(curve.degree) else {
        return Ok(None);
    };
    let mut poles =
        ctx.collection_vec(curve.poles.len(), "collect Parasolid surface curve poles")?;
    poles.extend(curve.poles.iter().map(|pole| {
        origin
            .translated(u_axis, pole.u * LEN_TO_MM)
            .translated(v_axis, pole.v * LEN_TO_MM)
    }));
    let mut knots =
        ctx.collection_vec(curve.knots.len(), "collect Parasolid surface curve knots")?;
    knots.extend_from_slice(&curve.knots);
    Ok(NurbsCurve::from_lanes(ctx, degree, knots, poles, None, false)?.ok())
}

/// One end of a cubic Hermite segment: the place in its Bézier span, the curve point, and the
/// derivative by that place.
type Station = (f64, Point3, Vector3);

/// The cubic B-spline of a parameter curve on any other surface that has a point and partial
/// derivatives: exact in position and tangent at every segment end. A segment is halved until the
/// points at each eighth of it are within [`FITTED_TOLERANCE_MM`] of the surface curve.
fn fitted_curve(
    ctx: &DecodeContext<'_>,
    surface: &SurfaceGeometry,
    curve: &ParameterCurve,
) -> Result<Option<NurbsCurve>, CodecError> {
    let degree = curve.degree;
    if !(1..=MAX_DEGREE).contains(&degree) || curve.poles.len() <= degree {
        return Ok(None);
    }
    // Lengths are stored in metres. An angle or a B-spline parameter has no unit.
    let v_scale = match surface {
        SurfaceGeometry::Solved(SolvedSurfaceGeometry::Cone(_)) => LEN_TO_MM,
        SurfaceGeometry::Solved(
            SolvedSurfaceGeometry::Sphere(_)
            | SolvedSurfaceGeometry::Torus(_)
            | SolvedSurfaceGeometry::Nurbs(_),
        ) => 1.0,
        _ => return Ok(None),
    };
    // The curve can leave the knot range of the surface by a rounding error. The kernel then
    // evaluates the surface at the end of its range.
    let clamped = |value: f64, range: Option<[f64; 2]>| match range {
        Some([low, high]) if value < low || value > high => {
            let end = value.clamp(low, high);
            ((value - end).abs() <= KNOT_ROUNDING * (high - low)).then_some(end)
        }
        _ => Some(value),
    };
    let ranges = match surface {
        SurfaceGeometry::Solved(SolvedSurfaceGeometry::Nurbs(surface)) => {
            [surface.u_knots(), surface.v_knots()]
                .map(|knots| Some([*knots.first()?, *knots.last()?]))
        }
        _ => [None; 2],
    };
    let mut knots = Vec::new();
    let mut poles = Vec::new();
    let mut segments = 0_u32;
    for span in degree..curve.poles.len() {
        let (low, high) = (curve.knots[span], curve.knots[span + 1]);
        if low >= high {
            continue;
        }
        let Some(controls) = span_controls(curve, span) else {
            return Ok(None);
        };
        let controls = &controls[..=degree];
        let station = |at: f64| -> Result<Option<Station>, CodecError> {
            let (place, along) = span_point(controls, at);
            let (Some(u), Some(v)) = (
                clamped(place.u, ranges[0]),
                clamped(place.v * v_scale, ranges[1]),
            ) else {
                return Ok(None);
            };
            let station = |point: Point3, du: Vector3, dv: Vector3| {
                (at, point, du.scale(along.u) + dv.scale(along.v * v_scale))
            };
            if let SurfaceGeometry::Solved(SolvedSurfaceGeometry::Nurbs(surface)) = surface {
                let partials = super::surface_jet::second_partials(ctx, surface, u, v)?;
                return Ok(partials.map(|at| station(at.point, at.du, at.dv)));
            }
            let partials = super::evaluation::surface_partials(ctx, surface, u, v)?;
            Ok(partials
                .map(cadmpeg_ir::eval::SurfacePartials::into_raw)
                .map(|at| station(at.point, at.du, at.dv)))
        };
        let (Some(mut from), Some(last)) = (station(0.0)?, station(1.0)?) else {
            return Ok(None);
        };
        if poles.is_empty() {
            ctx.reserve_vec(&mut knots, 4, "collect Parasolid surface curve knots")?;
            knots.extend([low; 4]);
            ctx.push_vec(&mut poles, from.1, "collect Parasolid surface curve poles")?;
        }
        // The ends of the segments still to do, the nearest last.
        let mut ends = Vec::new();
        ctx.push_vec(&mut ends, last, "fit Parasolid surface curve")?;
        while let Some(to) = ends.last().copied() {
            let width = to.0 - from.0;
            let inner = [
                from.1.translated(from.2, width / 3.0),
                to.1.translated(to.2, -width / 3.0),
            ];
            let mut close = true;
            for eighth in 1..8_u32 {
                let t = f64::from(eighth) / 8.0;
                let Some(exact) = station(from.0 + width * t)? else {
                    return Ok(None);
                };
                if exact
                    .1
                    .distance(bezier_point([from.1, inner[0], inner[1], to.1], t))
                    > FITTED_TOLERANCE_MM
                {
                    close = false;
                    break;
                }
            }
            if !close {
                let waiting = u32::try_from(ends.len())
                    .ok()
                    .and_then(|ends| segments.checked_add(ends));
                if waiting.is_none_or(|waiting| waiting >= MAX_SEGMENTS) {
                    return Ok(None);
                }
                let Some(middle) = station(from.0 + 0.5 * width)? else {
                    return Ok(None);
                };
                ctx.push_vec(&mut ends, middle, "fit Parasolid surface curve")?;
                continue;
            }
            segments += 1;
            ends.pop();
            ctx.reserve_vec(&mut poles, 3, "collect Parasolid surface curve poles")?;
            poles.extend([inner[0], inner[1], to.1]);
            let knot = if ends.is_empty() {
                high
            } else {
                low + (high - low) * to.0
            };
            ctx.reserve_vec(&mut knots, 3, "collect Parasolid surface curve knots")?;
            knots.extend([knot; 3]);
            from = to;
        }
    }
    let Some(last) = knots.last().copied() else {
        return Ok(None);
    };
    ctx.push_vec(&mut knots, last, "collect Parasolid surface curve knots")?;
    Ok(NurbsCurve::from_lanes(ctx, 3, knots, poles, None, false)?.ok())
}

fn bezier_point(poles: [Point3; 4], t: f64) -> Point3 {
    let s = 1.0 - t;
    let weights = [s * s * s, 3.0 * s * s * t, 3.0 * s * t * t, t * t * t];
    let sum = |lane: fn(Point3) -> f64| {
        poles
            .iter()
            .zip(weights)
            .map(|(pole, weight)| weight * lane(*pole))
            .sum::<f64>()
    };
    Point3::new(sum(|p| p.x), sum(|p| p.y), sum(|p| p.z))
}

#[cfg(test)]
mod tests;
