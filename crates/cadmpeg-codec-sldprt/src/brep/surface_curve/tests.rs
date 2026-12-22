// SPDX-License-Identifier: Apache-2.0
use cadmpeg_ir::geometry::nurbs::NurbsCurve;
use cadmpeg_ir::geometry::{CurveGeometry, SolvedCurveGeometry};
use cadmpeg_test_support::service_decode_context;

use super::{FIT_TOLERANCE_MM, NULL_TOLERANCE};
use crate::brep::index::scan_carriers;
use crate::brep::CurveMarkers;
use crate::test_support::parasolid::{be16, be32, bef64, cylinder_carrier, f64_array, u16_array};

const RADIUS_M: f64 = 0.02;

fn surface_curve(original: u16, tolerance: f64) -> Vec<u8> {
    let mut bytes = vec![0x00, 0x89];
    be16(&mut bytes, 40);
    be32(&mut bytes, 7);
    for _ in 0..5 {
        be16(&mut bytes, 1);
    }
    bytes.push(0x2b);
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
