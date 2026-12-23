// SPDX-License-Identifier: Apache-2.0
//! Bounded-curve wrappers.

use cadmpeg_ir::geometry::nurbs::NurbsCurve;
use cadmpeg_ir::geometry::{CurveGeometry, SolvedCurveGeometry};
use cadmpeg_ir::math::Point3;

use cadmpeg_core::decode::{u64_from_index, DecodeContext, View};
use cadmpeg_core::CodecError;

use super::index::{CarrierIndex, IndexedCurve};
use super::intersection::{IntersectionCarrier, IntersectionSupportData};
use super::{rolling_ball, surface_curve, CurveCarrier, LEN_TO_MM};

const TAG: u8 = 0x85;
const PAYLOAD_LEN: usize = 2 + 8 * 8;
/// The Parasolid session precision, 1e-8 m. A stored end point and the source
/// curve at the stored parameter are the same point within it.
pub(super) const POINT_TOLERANCE_MM: f64 = 1.0e-5;

fn point_at(
    ctx: &DecodeContext<'_>,
    curve: &CurveGeometry,
    parameter: f64,
) -> Result<Option<Point3>, CodecError> {
    Ok(match curve {
        CurveGeometry::Solved(SolvedCurveGeometry::Line(line_curve)) => {
            let origin = line_curve.origin().get();
            let direction = *line_curve.direction().as_raw();
            Some(Point3::new(
                origin.x + parameter * direction.x * LEN_TO_MM,
                origin.y + parameter * direction.y * LEN_TO_MM,
                origin.z + parameter * direction.z * LEN_TO_MM,
            ))
        }
        CurveGeometry::Solved(SolvedCurveGeometry::Circle(circle_curve)) => {
            let center = circle_curve.center().get();
            let axis = circle_curve.frame().axis().as_raw();
            let ref_direction = circle_curve.frame().reference().as_raw();
            let radius = circle_curve.radius().get();
            let tangent = axis.cross(*ref_direction);
            Some(Point3::new(
                center.x
                    + radius * (parameter.cos() * ref_direction.x + parameter.sin() * tangent.x),
                center.y
                    + radius * (parameter.cos() * ref_direction.y + parameter.sin() * tangent.y),
                center.z
                    + radius * (parameter.cos() * ref_direction.z + parameter.sin() * tangent.z),
            ))
        }
        CurveGeometry::Solved(SolvedCurveGeometry::Ellipse(ellipse_curve)) => {
            let center = ellipse_curve.center().get();
            let axis = ellipse_curve.frame().axis().as_raw();
            let major_direction = ellipse_curve.frame().reference().as_raw();
            let major_radius = ellipse_curve.major_radius().get();
            let minor_radius = ellipse_curve.minor_radius().get();
            let minor_direction = axis.cross(*major_direction);
            Some(Point3::new(
                center.x
                    + major_radius * parameter.cos() * major_direction.x
                    + minor_radius * parameter.sin() * minor_direction.x,
                center.y
                    + major_radius * parameter.cos() * major_direction.y
                    + minor_radius * parameter.sin() * minor_direction.y,
                center.z
                    + major_radius * parameter.cos() * major_direction.z
                    + minor_radius * parameter.sin() * minor_direction.z,
            ))
        }
        CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(curve)) => {
            let Ok(degree) = usize::try_from(curve.degree()) else {
                return Ok(None);
            };
            let domain = [curve.knots()[degree], curve.knots()[curve.pole_count()]];
            if !(domain[0]..=domain[1]).contains(&parameter) {
                return Ok(None);
            }
            super::evaluation::nurbs_curve_point(ctx, curve, parameter)?
                .map(cadmpeg_ir::features::FinitePoint3::get)
        }
        _ => None,
    })
}

fn close(left: Point3, right: Point3) -> bool {
    left.distance(right) <= POINT_TOLERANCE_MM
}

/// The largest difference between a stored intersection parameter and the
/// chord-length parameter of the same chart point, as a fraction of the chart's
/// parameter length. The stored parameter follows the exact curve, which is
/// longer than its chords.
const CHART_PARAMETER_WINDOW: f64 = 0.1;

/// The chord-length parameter of the chart point nearest to `point`, among the
/// chart points whose parameter is within the window around `parameter`. Absent
/// when the chart does not pass `point` within `tolerance_mm` there.
fn chart_parameter(
    poles: &[Point3],
    parameters: &[f64],
    point: Point3,
    parameter: f64,
    tolerance_mm: f64,
) -> Option<f64> {
    let window = CHART_PARAMETER_WINDOW * (parameters.last()? - parameters.first()?);
    let mut nearest: Option<(f64, f64)> = None;
    for (chord, range) in poles.windows(2).zip(parameters.windows(2)) {
        if range[1] < parameter - window || range[0] > parameter + window {
            continue;
        }
        let along = chord[1].vector_from(chord[0]);
        let ratio = (point.vector_from(chord[0]).dot(along) / along.dot(along)).clamp(0.0, 1.0);
        if !ratio.is_finite() {
            continue;
        }
        let distance = point.distance(Point3::new(
            chord[0].x + ratio * along.x,
            chord[0].y + ratio * along.y,
            chord[0].z + ratio * along.z,
        ));
        let at = range[0] + ratio * (range[1] - range[0]);
        if (at - parameter).abs() <= window
            && nearest.is_none_or(|(previous, _)| distance < previous)
        {
            nearest = Some((distance, at));
        }
    }
    nearest
        .filter(|(distance, _)| *distance <= tolerance_mm)
        .map(|(_, at)| at)
}

/// The part of an intersection chart between two bounds, each an exact curve
/// point and its stored parameter. The bounds replace the chart ends, as the
/// terminators do for the whole curve. The returned range runs from the first
/// bound to the second.
fn bounded_intersection(
    ctx: &DecodeContext<'_>,
    source: &IntersectionCarrier,
    bounds: [(Point3, f64); 2],
) -> Result<Option<(CurveGeometry, [f64; 2])>, CodecError> {
    let CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(chart)) = &source.carrier.geometry else {
        return Ok(None);
    };
    let count = chart.pole_count();
    if chart.degree() != 1 {
        return Ok(None);
    }
    ctx.charge_work(u64_from_index(count), "bound Parasolid intersection chart")?;
    let mut poles = ctx.collection_vec(count, "bound Parasolid intersection chart")?;
    poles.extend(chart.control_points().iter().map(|point| point.get()));
    let Some(parameters) = chart.knots().as_slice().get(1..=count) else {
        return Ok(None);
    };
    let [mut low, mut high] = bounds;
    if low.1 > high.1 {
        std::mem::swap(&mut low, &mut high);
    }
    // The exact curve is within the chordal error of the chart.
    let tolerance = source.support_data.fit_tolerance_mm + POINT_TOLERANCE_MM;
    let (Some(first), Some(last)) = (
        chart_parameter(&poles, parameters, low.0, low.1, tolerance),
        chart_parameter(&poles, parameters, high.0, high.1, tolerance),
    ) else {
        return Ok(None);
    };
    if first >= last {
        return Ok(None);
    }
    let mut knots = ctx.collection_vec(count + 4, "bound Parasolid intersection knots")?;
    let mut controls = ctx.collection_vec(count + 2, "bound Parasolid intersection controls")?;
    knots.extend([first, first]);
    controls.push(low.0);
    for (pole, parameter) in poles.iter().zip(parameters) {
        if (first..=last).contains(parameter)
            && pole.distance(low.0) > POINT_TOLERANCE_MM
            && pole.distance(high.0) > POINT_TOLERANCE_MM
        {
            knots.push(*parameter);
            controls.push(*pole);
        }
    }
    knots.extend([last, last]);
    controls.push(high.0);
    Ok(
        NurbsCurve::from_lanes(ctx, 1, knots, controls, None, false)?
            .ok()
            .map(|curve| {
                (
                    CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(curve)),
                    if bounds[0].1 <= bounds[1].1 {
                        [first, last]
                    } else {
                        [last, first]
                    },
                )
            }),
    )
}

/// Decode `00 85` wrappers whose stored bounds agree with their source curve.
/// A wrapper of an intersection curve is the bounded part of its chart.
pub(super) fn scan(
    ctx: &DecodeContext<'_>,
    bytes: &[u8],
    carriers: &CarrierIndex,
) -> Result<Vec<IndexedCurve>, CodecError> {
    let mut out = Vec::new();
    let scan_len = u64::try_from(bytes.len()).map_err(|_| {
        ctx.refuse_codec_limit("scan Parasolid subset curves", u64::MAX - 1, u64::MAX)
    })?;
    ctx.charge_work(scan_len, "scan Parasolid subset curves")?;
    let sections = surface_curve::blend_sections(ctx, bytes, carriers)?;
    for off in 0..bytes.len().checked_sub(2).map_or(0, |end| end) {
        if bytes.get(off..off + 2) != Some(&[0x00, TAG]) {
            continue;
        }
        let header = off + 2 + usize::from(bytes.get(off + 2) == Some(&0xff));
        let marker_at = header + 16;
        if !matches!(bytes.get(marker_at), Some(0x2b | 0x2d)) {
            continue;
        }
        let Some(attr) = View::u16_be_at(bytes, header) else {
            continue;
        };
        let Some(source_attr) = View::u16_be_at(bytes, marker_at + 1) else {
            continue;
        };
        let mut values = [cadmpeg_ir::scalar::FiniteReal::ZERO; 8];
        let mut valid = true;
        for (index, value) in values.iter_mut().enumerate() {
            match View::f64_be_at(bytes, marker_at + 3 + index * 8)
                .and_then(cadmpeg_ir::scalar::FiniteReal::new)
            {
                Some(parsed) => *value = parsed,
                _ => {
                    valid = false;
                    break;
                }
            }
        }
        if !valid {
            continue;
        }
        let start = Point3::new(
            values[0].get() * LEN_TO_MM,
            values[1].get() * LEN_TO_MM,
            values[2].get() * LEN_TO_MM,
        );
        let end = Point3::new(
            values[3].get() * LEN_TO_MM,
            values[4].get() * LEN_TO_MM,
            values[5].get() * LEN_TO_MM,
        );
        let end_offset = marker_at + 1 + PAYLOAD_LEN;
        let Some(source) = carriers.curve(source_attr) else {
            let Some(blend) = sections.get(&source_attr) else {
                continue;
            };
            let bounds = [(start, values[6].get()), (end, values[7].get())];
            if let Some(curve) = rolling_ball::cross_section(ctx, carriers, *blend, bounds)? {
                ctx.reserve_vec(&mut out, 1, "collect Parasolid subset curves")?;
                out.push(IndexedCurve::Exact(CurveCarrier {
                    marker: bytes.get(marker_at).copied(),
                    attr,
                    offset: off,
                    end: end_offset,
                    geometry: CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(curve)),
                    parameter_range: Some(cadmpeg_ir::units::FiniteVector::from([
                        values[6], values[7],
                    ])),
                }));
            }
            continue;
        };
        let geometry = &source.carrier().geometry;
        if let IndexedCurve::Derived(intersection) = source {
            let bounds = [(start, values[6].get()), (end, values[7].get())];
            let Some((geometry, range)) = bounded_intersection(ctx, intersection, bounds)? else {
                continue;
            };
            ctx.reserve_vec(&mut out, 1, "collect Parasolid subset curves")?;
            out.push(IndexedCurve::Derived(IntersectionCarrier {
                carrier: CurveCarrier {
                    marker: bytes.get(marker_at).copied(),
                    attr,
                    offset: off,
                    end: end_offset,
                    geometry,
                    parameter_range: cadmpeg_ir::units::FiniteVector::new(range),
                },
                // The support-UV rows belong to the points of the whole chart.
                support_data: IntersectionSupportData {
                    supports: intersection.support_data.supports,
                    fit_tolerance_mm: intersection.support_data.fit_tolerance_mm,
                    support_uv: None,
                },
            }));
            continue;
        }
        let Some(evaluated_start) = point_at(ctx, geometry, values[6].get())? else {
            continue;
        };
        let Some(evaluated_end) = point_at(ctx, geometry, values[7].get())? else {
            continue;
        };
        if !close(start, evaluated_start) || !close(end, evaluated_end) {
            continue;
        }
        let copied_geometry =
            geometry.try_clone_for_decode(ctx, "copy Parasolid subset curve lanes")?;
        ctx.reserve_vec(&mut out, 1, "collect Parasolid subset curves")?;
        out.push(IndexedCurve::Exact(CurveCarrier {
            marker: bytes.get(marker_at).copied(),
            attr,
            offset: off,
            end: end_offset,
            geometry: copied_geometry,
            parameter_range: Some(cadmpeg_ir::units::FiniteVector::from([
                values[6], values[7],
            ])),
        }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use cadmpeg_core::decode::{DecodeArena, DecodeContext, DecodePolicy, ResourceDimension};
    use cadmpeg_ir::geometry::nurbs::NurbsCurve;
    use cadmpeg_ir::math::Vector3;

    use super::super::index::{CarrierIndex, IndexedCurve};
    use super::super::intersection::{IntersectionCarrier, IntersectionSupportData};
    use super::super::CurveCarrier;
    use super::{point_at, scan, TAG};
    use cadmpeg_ir::geometry::CurveGeometry;
    use cadmpeg_ir::geometry::SolvedCurveGeometry;
    use cadmpeg_ir::math::Point3;

    fn wrapper(end_y: f64, has_ff: bool) -> Vec<u8> {
        let mut bytes = vec![0x00, TAG];
        if has_ff {
            bytes.push(0xff);
        }
        bytes.extend_from_slice(&20u16.to_be_bytes());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        for reference in [1u16, 2, 3, 4, 1] {
            bytes.extend_from_slice(&reference.to_be_bytes());
        }
        bytes.push(0x2b);
        bytes.extend_from_slice(&10u16.to_be_bytes());
        for value in [0.0, 0.0, 0.0, 0.0, end_y, 0.0, 0.0, end_y] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes
    }

    fn carriers() -> CarrierIndex {
        let mut carriers = CarrierIndex::default();
        let arena = DecodeArena::new();
        let (ctx, _) = DecodeContext::from_root_bytes(&[], &arena, &DecodePolicy::service())
            .expect("test carrier fits service policy");
        carriers
            .insert(
                &ctx,
                super::super::Carrier::Curve(CurveCarrier {
                    marker: None,
                    attr: 10,
                    offset: 100,
                    end: 120,
                    geometry: CurveGeometry::Solved(SolvedCurveGeometry::Line(
                        cadmpeg_ir::geometry::analytic::LineCurve::try_new(
                            Point3::new(0.0, 0.0, 0.0),
                            Vector3::new(0.0, 1.0, 0.0),
                        )
                        .expect("valid line fixture"),
                    )),
                    parameter_range: None,
                }),
            )
            .expect("test carrier fits service policy");
        carriers
    }

    fn nurbs_carriers() -> CarrierIndex {
        let curve = NurbsCurve::from_lanes(
            &cadmpeg_test_support::service_decode_context(),
            1,
            vec![0.0, 0.0, 0.005, 0.005],
            vec![Point3::new(0.0, 0.0, 0.0), Point3::new(0.0, 5.0, 0.0)],
            None,
            false,
        )
        .expect("fixture constructor admission")
        .expect("valid NURBS fixture");
        let mut carriers = CarrierIndex::default();
        let arena = DecodeArena::new();
        let (ctx, _) = DecodeContext::from_root_bytes(&[], &arena, &DecodePolicy::service())
            .expect("test carrier fits service policy");
        carriers
            .insert(
                &ctx,
                super::super::Carrier::Curve(CurveCarrier {
                    marker: None,
                    attr: 10,
                    offset: 100,
                    end: 120,
                    geometry: CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(curve)),
                    parameter_range: None,
                }),
            )
            .expect("test carrier fits service policy");
        carriers
    }

    fn subset_limit(cap: u64, operation: &'static str) {
        let bytes = wrapper(0.005, false);
        let carriers = nurbs_carriers();
        let arena = DecodeArena::new();
        let mut policy = DecodePolicy::service();
        policy.limits.max_collection_items = cap;
        let (ctx, _) = DecodeContext::from_root_bytes(&bytes, &arena, &policy).expect("root");
        let error = scan(&ctx, &bytes, &carriers).expect_err("subset collection exceeds its limit");
        assert!(
            matches!(error,
            cadmpeg_core::CodecError::ResourceLimit(limit)
                if limit.dimension == ResourceDimension::CollectionItems
                    && limit.operation == operation),
            "{error:?}"
        );
        let arena = DecodeArena::new();
        let (ctx, _) =
            DecodeContext::from_root_bytes(&bytes, &arena, &DecodePolicy::service()).expect("root");
        assert_eq!(
            scan(&ctx, &bytes, &carriers).expect("service scan").len(),
            1
        );
    }

    #[test]
    fn parasolid_subset_nurbs_lanes_refuse_before_clone() {
        subset_limit(5, "copy Parasolid subset curve lanes");
    }

    #[test]
    fn parasolid_subset_curves_refuse_before_collection() {
        subset_limit(6, "collect Parasolid subset curves");
    }

    #[test]
    fn parasolid_subset_scan_refuses_work_limit() {
        let bytes = wrapper(0.005, false);
        let carriers = carriers();
        let arena = DecodeArena::new();
        let mut policy = DecodePolicy::service();
        policy.limits.max_work_units = u64::try_from(bytes.len()).expect("fixture length") - 1;
        let (ctx, _) = DecodeContext::from_root_bytes(&bytes, &arena, &policy).expect("root");
        let error = scan(&ctx, &bytes, &carriers).expect_err("scan work exceeds its limit");
        assert!(matches!(
            error,
            cadmpeg_core::CodecError::ResourceLimit(limit)
                if limit.dimension == ResourceDimension::WorkUnits
                    && limit.operation == "scan Parasolid subset curves"
        ));
    }

    #[test]
    fn parasolid_subset_nurbs_evaluation_refuses_scoped_limit() {
        let bytes = wrapper(0.005, false);
        let carriers = nurbs_carriers();
        let arena = DecodeArena::new();
        let mut policy = DecodePolicy::service();
        policy.limits.max_materialized_bytes = 0;
        let (ctx, _) = DecodeContext::from_root_bytes(&bytes, &arena, &policy).unwrap();
        assert_eq!(scan(&ctx, &bytes, &carriers).unwrap().len(), 1);

        // Degree 16 needs a heap basis of 17 `f64` slots; lower degrees
        // evaluate in inline storage and admit no basis bytes.
        let degree = 16_u32;
        let slots = 17_usize;
        let mut knots = vec![0.0; slots];
        knots.extend(vec![0.005; slots]);
        let spline = NurbsCurve::from_lanes(
            &cadmpeg_test_support::service_decode_context(),
            degree,
            knots,
            (0..slots)
                .map(|pole| {
                    Point3::new(
                        0.0,
                        5.0 * f64::from(u32::try_from(pole).expect("pole")) / 16.0,
                        0.0,
                    )
                })
                .collect(),
            None,
            false,
        )
        .expect("service storage")
        .expect("degree-16 version of the same line");
        let mut spline_carriers = CarrierIndex::default();
        spline_carriers
            .insert(
                &cadmpeg_test_support::service_decode_context(),
                super::super::Carrier::Curve(CurveCarrier {
                    marker: None,
                    attr: 10,
                    offset: 100,
                    end: 120,
                    geometry: CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(spline)),
                    parameter_range: None,
                }),
            )
            .unwrap();
        let basis_bytes = u64::try_from(slots * std::mem::size_of::<f64>()).expect("basis bytes");
        policy.limits.max_materialized_bytes = basis_bytes - 1;
        let (ctx, _) = DecodeContext::from_root_bytes(&bytes, &arena, &policy).unwrap();
        let error = scan(&ctx, &bytes, &spline_carriers).unwrap_err();
        assert!(
            matches!(error, cadmpeg_core::CodecError::ResourceLimit(limit)
            if limit.dimension == ResourceDimension::MaterializedBytes
                && limit.operation == "IR B-spline basis")
        );
        policy.limits.max_materialized_bytes = basis_bytes;
        let (ctx, _) = DecodeContext::from_root_bytes(&bytes, &arena, &policy).unwrap();
        assert_eq!(scan(&ctx, &bytes, &spline_carriers).unwrap().len(), 1);
    }

    #[test]
    fn decodes_bounds_that_evaluate_on_the_source_curve() {
        let arena = cadmpeg_core::decode::DecodeArena::new();
        let (ctx, _) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
            &[],
            &arena,
            &cadmpeg_core::decode::DecodePolicy::service(),
        )
        .unwrap();
        let decoded = scan(&ctx, &wrapper(0.005, false), &carriers()).expect("subset scan");
        assert_eq!(decoded.len(), 1);
        let decoded = decoded[0].carrier();
        assert_eq!(decoded.attr, 20);
        assert!(matches!(
            decoded.geometry,
            CurveGeometry::Solved(SolvedCurveGeometry::Line(_))
        ));
        assert_eq!(
            decoded
                .parameter_range
                .map(cadmpeg_ir::units::FiniteVector::get),
            Some([0.0, 0.005])
        );
    }

    #[test]
    fn decodes_optional_ff_header() {
        let arena = cadmpeg_core::decode::DecodeArena::new();
        let (ctx, _) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
            &[],
            &arena,
            &cadmpeg_core::decode::DecodePolicy::service(),
        )
        .unwrap();
        assert_eq!(
            scan(&ctx, &wrapper(0.005, true), &carriers())
                .expect("subset scan")
                .len(),
            1
        );
    }

    #[test]
    fn rejects_bounds_that_do_not_evaluate_on_the_source_curve() {
        let arena = cadmpeg_core::decode::DecodeArena::new();
        let (ctx, _) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
            &[],
            &arena,
            &cadmpeg_core::decode::DecodePolicy::service(),
        )
        .unwrap();
        let mut bytes = wrapper(0.005, false);
        bytes[21 + 3 * 8..21 + 4 * 8].copy_from_slice(&0.001f64.to_be_bytes());
        assert!(scan(&ctx, &bytes, &carriers())
            .expect("subset scan")
            .is_empty());
    }

    /// An L-shaped chart with the corner at (10, 0, 0) and parameters 0, 0.01, and 0.02.
    fn intersection_carriers() -> CarrierIndex {
        let ctx = cadmpeg_test_support::service_decode_context();
        let chart = NurbsCurve::from_lanes(
            &ctx,
            1,
            vec![0.0, 0.0, 0.01, 0.02, 0.02],
            vec![
                Point3::new(0.0, 0.0, 0.0),
                Point3::new(10.0, 0.0, 0.0),
                Point3::new(10.0, 10.0, 0.0),
            ],
            None,
            false,
        )
        .expect("fixture constructor admission")
        .expect("valid chart fixture");
        let mut carriers = CarrierIndex::default();
        carriers
            .insert_intersection(
                &ctx,
                IntersectionCarrier {
                    carrier: CurveCarrier {
                        marker: None,
                        attr: 10,
                        offset: 100,
                        end: 120,
                        geometry: CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(chart)),
                        parameter_range: None,
                    },
                    support_data: IntersectionSupportData {
                        supports: [2, 3],
                        fit_tolerance_mm: 0.01,
                        support_uv: Some([Vec::new(), Vec::new()]),
                    },
                },
            )
            .expect("test carrier fits service policy");
        carriers
    }

    fn intersection_bounds(values: [f64; 8]) -> Option<(Vec<Point3>, Vec<f64>)> {
        let mut bytes = wrapper(0.0, false);
        for (index, value) in values.into_iter().enumerate() {
            bytes[21 + index * 8..21 + (index + 1) * 8].copy_from_slice(&value.to_be_bytes());
        }
        let ctx = cadmpeg_test_support::service_decode_context();
        let decoded = scan(&ctx, &bytes, &intersection_carriers()).expect("subset scan");
        let IndexedCurve::Derived(intersection) = decoded.into_iter().next()? else {
            panic!("a bounded intersection keeps its derived source");
        };
        assert_eq!(intersection.support_data.supports, [2, 3]);
        assert!(intersection.support_data.support_uv.is_none());
        let CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(curve)) =
            intersection.carrier.geometry
        else {
            panic!("a bounded intersection is a polyline");
        };
        Some((
            curve
                .control_points()
                .into_iter()
                .map(cadmpeg_ir::features::FinitePoint3::get)
                .collect(),
            curve.knots().as_slice().to_vec(),
        ))
    }

    #[test]
    fn bounds_the_chart_of_an_intersection_curve() {
        // The bounds are off the chart by less than its chordal error, and their
        // parameters are longer than the chord length.
        let (poles, knots) =
            intersection_bounds([0.005, 2.0e-6, 0.0, 0.01, 0.004, 0.0, 0.0051, 0.0143])
                .expect("bounded intersection");
        assert_eq!(
            poles,
            vec![
                Point3::new(5.0, 0.002, 0.0),
                Point3::new(10.0, 0.0, 0.0),
                Point3::new(10.0, 4.0, 0.0),
            ]
        );
        for (knot, expected) in knots.iter().zip([0.005, 0.005, 0.01, 0.014, 0.014]) {
            assert!((knot - expected).abs() < 1.0e-12, "{knots:?}");
        }
    }

    #[test]
    fn descending_intersection_bounds_keep_the_chart_direction() {
        let (poles, _) = intersection_bounds([0.01, 0.004, 0.0, 0.005, 0.0, 0.0, 0.0143, 0.0051])
            .expect("bounded intersection");
        assert_eq!(poles.first(), Some(&Point3::new(5.0, 0.0, 0.0)));
        assert_eq!(poles.last(), Some(&Point3::new(10.0, 4.0, 0.0)));
    }

    #[test]
    fn rejects_intersection_bounds_that_the_chart_does_not_pass() {
        // Off the chart by more than the chordal error.
        assert!(
            intersection_bounds([0.005, 1.0e-4, 0.0, 0.01, 0.004, 0.0, 0.005, 0.014]).is_none()
        );
        // On the chart, but far from the stored parameter.
        assert!(intersection_bounds([0.005, 0.0, 0.0, 0.01, 0.004, 0.0, 0.0, 0.014]).is_none());
    }

    #[test]
    fn accepts_bounds_within_the_session_precision_only() {
        let ctx = cadmpeg_test_support::service_decode_context();
        for (offset, count) in [(2.0e-9, 1), (2.0e-8, 0)] {
            let mut bytes = wrapper(0.005, false);
            bytes[21..29].copy_from_slice(&f64::to_be_bytes(offset));
            assert_eq!(
                scan(&ctx, &bytes, &carriers()).expect("subset scan").len(),
                count
            );
        }
    }

    #[test]
    fn evaluates_rational_nurbs_in_homogeneous_coordinates() {
        let curve = NurbsCurve::from_lanes(
            &cadmpeg_test_support::service_decode_context(),
            1,
            vec![0.0, 0.0, 1.0, 1.0],
            vec![Point3::new(0.0, 0.0, 0.0), Point3::new(10.0, 0.0, 0.0)],
            Some(vec![1.0, 2.0]),
            false,
        )
        .expect("fixture constructor admission")
        .expect("valid rational test NURBS");
        let point = point_at(
            &cadmpeg_test_support::service_decode_context(),
            &CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(curve)),
            0.5,
        )
        .expect("evaluation fits resource limits")
        .expect("valid NURBS parameter");
        assert!((point.x - 20.0 / 3.0).abs() < 1.0e-12);
    }

    #[test]
    fn numerical_audit_subset_uses_shared_nurbs_evaluation() {
        for (d, w) in [(1., 1.), (1e-16, 1.), (1., 1e-20)] {
            let curve = CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(
                NurbsCurve::from_lanes(
                    &cadmpeg_test_support::service_decode_context(),
                    1,
                    vec![0., 0., d, d],
                    vec![Point3::new(0., 0., 0.), Point3::new(1., 0., 0.)],
                    Some(vec![w, w]),
                    false,
                )
                .expect("fixture constructor admission")
                .unwrap(),
            ));
            assert_eq!(
                point_at(
                    &cadmpeg_test_support::service_decode_context(),
                    &curve,
                    0.75 * d
                )
                .expect("evaluation fits resource limits"),
                Some(Point3::new(0.75, 0., 0.))
            );
            assert!(point_at(
                &cadmpeg_test_support::service_decode_context(),
                &curve,
                2. * d
            )
            .expect("evaluation fits resource limits")
            .is_none());
        }
    }
}
