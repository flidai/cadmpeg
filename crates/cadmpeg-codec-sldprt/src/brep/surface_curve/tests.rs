// SPDX-License-Identifier: Apache-2.0
use cadmpeg_ir::geometry::nurbs::NurbsCurve;
use cadmpeg_ir::geometry::{
    CurveGeometry, SolvedCurveGeometry, SolvedSurfaceGeometry, SurfaceGeometry,
};
use cadmpeg_test_support::service_decode_context;

use super::{FITTED_TOLERANCE_MM, FIT_TOLERANCE_MM, NULL_TOLERANCE};
use crate::brep::index::scan_carriers;
use crate::brep::CurveMarkers;
use crate::test_support::parasolid::{
    be16, be32, bef64, blend_surface_carrier, cone_carrier, cylinder_carrier, f64_array,
    nurbs_surface_carrier, plane_carrier, sphere_carrier, torus_carrier, u16_array,
};

const RADIUS_M: f64 = 0.02;

fn surface_curve(original: u16, tolerance: f64) -> Vec<u8> {
    let mut bytes = vec![0x00, 0x89];
    be16(&mut bytes, 40);
    be32(&mut bytes, 7);
    for _ in 0..5 {
        be16(&mut bytes, 1);
    }
    bytes.push(0x2d);
    be16(&mut bytes, 30);
    be16(&mut bytes, 41);
    be16(&mut bytes, original);
    bef64(&mut bytes, tolerance);
    bytes
}

/// A parameter curve of the given poles with one knot span between each pair
/// of double (degree two) or single (degree one) interior knots.
fn parameter_curve(degree: u16, poles: &[f64], multiplicities: &[u16], knots: &[f64]) -> Vec<u8> {
    let mut bytes = vec![0x00, 0x86];
    be16(&mut bytes, 41);
    be32(&mut bytes, 8);
    for _ in 0..5 {
        be16(&mut bytes, 1);
    }
    bytes.push(0x2b);
    be16(&mut bytes, 42);
    be16(&mut bytes, 1);
    bytes.extend_from_slice(&[0x00, 0x88]);
    be16(&mut bytes, 42);
    be16(&mut bytes, degree);
    be32(
        &mut bytes,
        u32::try_from(poles.len() / 2).expect("pole count"),
    );
    be16(&mut bytes, 2);
    be32(&mut bytes, u32::try_from(knots.len()).expect("knot count"));
    bytes.extend_from_slice(&[1, 0, 0, 0, 1]);
    for attr in [43u16, 44, 45] {
        be16(&mut bytes, attr);
    }
    bytes.extend(f64_array(0x2d, 43, poles));
    bytes.extend(u16_array(44, multiplicities));
    bytes.extend(f64_array(0x80, 45, knots));
    bytes
}

fn body(record: Vec<u8>, curve: Vec<u8>) -> Vec<u8> {
    let mut bytes = cylinder_carrier(30, [0.0, 0.0, 0.0], [0.0, 0.0, 1.0], RADIUS_M);
    bytes.extend(record);
    bytes.extend(curve);
    bytes
}

fn decoded(bytes: &[u8]) -> Option<NurbsCurve> {
    let ctx = service_decode_context();
    let carriers = scan_carriers(&ctx, bytes, CurveMarkers::SolidWorks).expect("carrier scan");
    match &carriers.curve(40)?.carrier().geometry {
        CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(curve)) => Some(curve.clone()),
        other => panic!("surface curve decoded as {other:?}"),
    }
}

/// The largest distance between the decoded curve and `exact`, which returns
/// the angle and the axial position in millimetres.
fn deviation(curve: &NurbsCurve, exact: impl Fn(f64) -> (f64, f64)) -> f64 {
    let ctx = service_decode_context();
    let mut largest = 0.0_f64;
    for step in 0..=1000 {
        let parameter = f64::from(step) / 1000.0;
        let point = crate::brep::evaluation::nurbs_curve_point(&ctx, curve, parameter)
            .expect("evaluation")
            .expect("parameter in the domain")
            .get();
        let (angle, axial) = exact(parameter);
        // The decoded frame of the fixture has its reference along +X.
        let expected = cadmpeg_ir::math::Point3::new(
            RADIUS_M * 1000.0 * angle.cos(),
            RADIUS_M * 1000.0 * angle.sin(),
            axial,
        );
        largest = largest.max(point.distance(expected));
    }
    largest
}

#[test]
fn a_straight_parameter_line_on_a_cylinder_is_a_helix() {
    let curve = decoded(&body(
        surface_curve(1, NULL_TOLERANCE),
        parameter_curve(1, &[0.0, 0.0, 6.0, 0.01], &[2, 2], &[0.0, 1.0]),
    ))
    .expect("surface curve");
    assert!(deviation(&curve, |t| (6.0 * t, 10.0 * t)) <= FIT_TOLERANCE_MM);
}

#[test]
fn a_quadratic_parameter_curve_keeps_its_parameter_across_knot_spans() {
    // Two spans that meet at 0.25, each a separate parabola.
    let curve = decoded(&body(
        surface_curve(1, NULL_TOLERANCE),
        parameter_curve(
            2,
            &[1.0, 0.0, 1.5, 0.001, 1.0, 0.002, 2.0, 0.003, 4.0, 0.0],
            &[3, 2, 3],
            &[0.0, 0.25, 1.0],
        ),
    ))
    .expect("surface curve");
    let parabola = |a: f64, b: f64, c: f64, s: f64| {
        (1.0 - s) * (1.0 - s) * a + 2.0 * s * (1.0 - s) * b + s * s * c
    };
    let exact = |t: f64| {
        if t <= 0.25 {
            let s = t / 0.25;
            (parabola(1.0, 1.5, 1.0, s), parabola(0.0, 1.0, 2.0, s))
        } else {
            let s = (t - 0.25) / 0.75;
            (parabola(1.0, 2.0, 4.0, s), parabola(2.0, 3.0, 0.0, s))
        }
    };
    assert!(deviation(&curve, exact) <= FIT_TOLERANCE_MM * 1.01);
}

#[test]
fn smooth_interior_knots_split_into_exact_spans() {
    // A uniform quadratic with one simple interior knot.
    let curve = decoded(&body(
        surface_curve(1, NULL_TOLERANCE),
        parameter_curve(
            2,
            &[0.0, 0.0, 1.0, 0.001, 2.0, 0.003, 3.0, 0.004],
            &[3, 1, 3],
            &[0.0, 0.5, 1.0],
        ),
    ))
    .expect("surface curve");
    // The middle Bezier point of this knot vector is the mean of poles one and two.
    let exact = |t: f64| {
        let bezier = |a: f64, b: f64, c: f64, s: f64| {
            (1.0 - s) * (1.0 - s) * a + 2.0 * s * (1.0 - s) * b + s * s * c
        };
        if t <= 0.5 {
            (
                bezier(0.0, 1.0, 1.5, 2.0 * t),
                bezier(0.0, 1.0, 2.0, 2.0 * t),
            )
        } else {
            let s = 2.0 * t - 1.0;
            (bezier(1.5, 2.0, 3.0, s), bezier(2.0, 3.0, 4.0, s))
        }
    };
    assert!(deviation(&curve, exact) <= FIT_TOLERANCE_MM * 1.01);
}

#[test]
fn a_surface_curve_with_an_original_or_a_tolerance_stays_untyped() {
    let curve = || parameter_curve(1, &[0.0, 0.0, 1.0, 0.01], &[2, 2], &[0.0, 1.0]);
    assert!(decoded(&body(surface_curve(50, NULL_TOLERANCE), curve())).is_none());
    assert!(decoded(&body(surface_curve(1, 1.0e-5), curve())).is_none());
}

#[test]
fn a_parameter_curve_that_needs_too_many_segments_stays_untyped() {
    let turns = |count: f64| {
        let angle = count * std::f64::consts::TAU;
        let curve = parameter_curve(1, &[0.0, 0.0, angle, 0.01], &[2, 2], &[0.0, 1.0]);
        decoded(&body(surface_curve(1, NULL_TOLERANCE), curve))
    };
    assert!(turns(2.0).is_some());
    assert!(turns(50.0).is_none());
    // The bound covers the whole curve, not each knot span.
    let spans = |count: u16| {
        let last = usize::from(count);
        let poles: Vec<f64> = (0..=count)
            .flat_map(|pole| [f64::from(pole), 0.0])
            .collect();
        let mut multiplicities = vec![1; last + 1];
        multiplicities[0] = 2;
        multiplicities[last] = 2;
        let knots: Vec<f64> = (0..=count).map(f64::from).collect();
        let curve = parameter_curve(1, &poles, &multiplicities, &knots);
        decoded(&body(surface_curve(1, NULL_TOLERANCE), curve))
    };
    assert!(spans(10).is_some());
    assert!(spans(60).is_none());
}

#[test]
fn a_parameter_curve_on_another_surface_follows_the_surface() {
    let up = [0.0, 0.0, 1.0];
    let x = [1.0, 0.0, 0.0];
    let mut cone = cone_carrier(30, [0.0; 3], up, RADIUS_M, 0.3, x);
    cone[18] = 0x2d;
    for (surface, tolerance) in [
        (plane_carrier(30, [0.001, 0.0, 0.0], up, x), 1.0e-9),
        (cone, FITTED_TOLERANCE_MM),
        (sphere_carrier(30, [0.0; 3], RADIUS_M), FITTED_TOLERANCE_MM),
        (
            torus_carrier(30, [0.0; 3], up, RADIUS_M, 0.004, x),
            FITTED_TOLERANCE_MM,
        ),
        (nurbs_surface_carrier(30, 50, 1), FITTED_TOLERANCE_MM),
    ] {
        let poles = [0.1, 0.2, 0.9, 0.3, 0.4, 0.8];
        let mut bytes = surface;
        bytes.extend(surface_curve(1, NULL_TOLERANCE));
        bytes.extend(parameter_curve(2, &poles, &[3, 3], &[0.0, 1.0]));
        let curve = decoded(&bytes).expect("surface curve");
        let ctx = service_decode_context();
        let carriers = scan_carriers(&ctx, &bytes, CurveMarkers::SolidWorks).expect("carrier scan");
        let geometry = &carriers.surface(30).expect("surface").geometry;
        // Lengths are stored in metres, angles and B-spline parameters as they are.
        let scale = match geometry {
            SurfaceGeometry::Solved(SolvedSurfaceGeometry::Plane(_)) => [1000.0, 1000.0],
            SurfaceGeometry::Solved(SolvedSurfaceGeometry::Cone(_)) => [1.0, 1000.0],
            _ => [1.0, 1.0],
        };
        for step in 0..=200 {
            let t = f64::from(step) / 200.0;
            let at = |lane: usize| {
                let s = 1.0 - t;
                scale[lane]
                    * (s * s * poles[lane]
                        + 2.0 * s * t * poles[2 + lane]
                        + t * t * poles[4 + lane])
            };
            let expected = crate::brep::evaluation::surface_point(&ctx, geometry, at(0), at(1))
                .expect("evaluation")
                .expect("point")
                .get();
            let point = crate::brep::evaluation::nurbs_curve_point(&ctx, &curve, t)
                .expect("evaluation")
                .expect("point")
                .get();
            assert!(point.distance(expected) <= 1.5 * tolerance, "{geometry:?}");
        }
    }
}

#[test]
fn a_parameter_curve_can_leave_the_knot_range_only_by_rounding() {
    let spans = |end: f64| {
        let mut bytes = nurbs_surface_carrier(30, 50, 1);
        bytes.extend(surface_curve(1, NULL_TOLERANCE));
        bytes.extend(parameter_curve(
            1,
            &[0.5, 0.0, 0.5, end],
            &[2, 2],
            &[0.0, 1.0],
        ));
        decoded(&bytes)
    };
    let inside = spans(1.0).expect("surface curve");
    let beyond = spans(1.0 + 1.0e-9).expect("surface curve");
    let last = |curve: &NurbsCurve| curve.control_points().last().expect("pole").get();
    assert!(last(&inside).distance(last(&beyond)) < 1.0e-9);
    assert!(spans(1.001).is_none());
}

#[test]
fn every_record_that_names_a_parameter_curve_is_charged_for_its_poles() {
    // Poles at one place of the spine: the test for a cross-section reads all of them.
    let count: u16 = 2_000;
    let poles: Vec<f64> = (0..count).flat_map(|at| [0.5, f64::from(at)]).collect();
    let mut multiplicities = vec![1; usize::from(count)];
    multiplicities[0] = 2;
    multiplicities[usize::from(count) - 1] = 2;
    let knots: Vec<f64> = (0..count).map(f64::from).collect();
    let curve = parameter_curve(1, &poles, &multiplicities, &knots);
    let work = |blend: bool, records: u16| {
        let mut bytes = if blend {
            blend_surface_carrier(30, [10, 11], 20, 0.001)
        } else {
            cylinder_carrier(30, [0.0; 3], [0.0, 0.0, 1.0], RADIUS_M)
        };
        bytes.extend(&curve);
        for _ in 0..records {
            bytes.extend(surface_curve(1, NULL_TOLERANCE));
        }
        let ctx = service_decode_context();
        let before = ctx.work_remaining();
        scan_carriers(&ctx, &bytes, CurveMarkers::SolidWorks).expect("carrier scan");
        before - ctx.work_remaining()
    };
    for blend in [true, false] {
        let more = work(blend, 40) - work(blend, 20);
        assert!(more >= 20 * u64::from(count), "{blend}: {more}");
    }
}
