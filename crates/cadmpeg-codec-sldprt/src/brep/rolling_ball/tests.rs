// SPDX-License-Identifier: Apache-2.0
use cadmpeg_core::decode::DecodeContext;
use cadmpeg_ir::geometry::nurbs::NurbsSurface;
use cadmpeg_ir::math::Point3;
use cadmpeg_test_support::service_decode_context;

use super::{cross_section, face_surface, AGREEMENT_MM, FIT_TOLERANCE_MM};
use crate::brep::evaluation::{nurbs_curve_point, nurbs_surface_partials};
use crate::brep::index::{scan_carriers, CarrierIndex};
use crate::brep::CurveMarkers;
use crate::test_support::parasolid::{
    blend_surface_carrier, circle_carrier, cylinder_carrier, ellipse_carrier, line_carrier,
    offset_surface_carrier, plane_carrier, polyline_carrier,
};

const X: [f64; 3] = [1.0, 0.0, 0.0];

/// The planes z = 0 (10) and y = 0 (11), and the ball centres at y = z = 1 mm (20).
fn corner() -> Vec<u8> {
    let mut bytes = plane_carrier(10, [0.0; 3], [0.0, 0.0, 1.0], X);
    bytes.extend(plane_carrier(11, [0.0; 3], [0.0, 1.0, 0.0], X));
    bytes.extend(line_carrier(20, [0.0, 0.001, 0.001], X));
    bytes
}

fn carriers(ctx: &DecodeContext<'_>, bytes: &[u8]) -> CarrierIndex {
    scan_carriers(ctx, bytes, CurveMarkers::SolidWorks).expect("carrier scan")
}

fn fitted(bytes: &[u8], attr: u16, boundary: &[Point3]) -> Option<(NurbsSurface, bool)> {
    let ctx = service_decode_context();
    let carriers = carriers(&ctx, bytes);
    let blend = carriers.blend(attr).expect("blend carrier");
    face_surface(&ctx, &carriers, blend, boundary).expect("blend surface")
}

/// Check that every point of the surface is `radius` from the nearest centre, that the normal has
/// the stated direction, and that the surface reaches `boundary`.
fn check(fit: &(NurbsSurface, bool), radius: f64, centre: impl Fn(Point3) -> Point3) {
    let ctx = service_decode_context();
    let (surface, outward) = fit;
    let end = *surface.u_knots().last().expect("knots");
    for u in 0..=40 {
        for v in 0..=8 {
            let partials = nurbs_surface_partials(
                &ctx,
                surface,
                end * f64::from(u) / 40.0,
                f64::from(v) / 8.0,
            )
            .expect("evaluation")
            .expect("point")
            .into_raw();
            let gap = partials.point.vector_from(centre(partials.point));
            assert!((gap.norm() - radius).abs() <= 2.0 * FIT_TOLERANCE_MM);
            // Where a blend runs out its cross-section is one point, without a normal.
            let normal = partials.du.cross(partials.dv);
            if normal.norm() > 1.0e-6 {
                assert_eq!(normal.dot(gap) > 0.0, *outward);
            }
        }
    }
}

#[test]
fn a_ball_between_two_planes_makes_a_cylinder() {
    let mut bytes = corner();
    bytes.extend(blend_surface_carrier(30, [10, 11], 20, 0.001));
    let boundary = [
        Point3::new(-3.0, 1.0, 0.0),
        Point3::new(12.0, 0.0, 1.0),
        Point3::new(4.0, 1.0, 0.0),
    ];
    let fit = fitted(&bytes, 30, &boundary).expect("blend surface");
    check(&fit, 1.0, |point| Point3::new(point.x, 1.0, 1.0));
    let ctx = service_decode_context();
    let end = *fit.0.u_knots().last().expect("knots");
    let mut ends = [0.0, end].map(|u| {
        crate::brep::evaluation::nurbs_surface_point(&ctx, &fit.0, u, 0.0)
            .expect("evaluation")
            .expect("point")
            .get()
            .x
    });
    ends.sort_by(f64::total_cmp);
    assert!((ends[0] + 3.0).abs() < 1.0e-6 && (ends[1] - 12.0).abs() < 1.0e-6);
}

/// A ball of 1 mm in the corner of the plane z = 0 and a cylinder of 5 mm about z.
fn collar() -> Vec<u8> {
    let mut bytes = corner();
    bytes.extend(cylinder_carrier(12, [0.0; 3], [0.0, 0.0, 1.0], 0.005));
    bytes.extend(circle_carrier(
        21,
        [0.0, 0.0, 0.001],
        [0.0, 0.0, 1.0],
        0.006,
    ));
    bytes
}

#[test]
fn stations_are_added_until_the_surface_follows_a_curved_spine() {
    let mut bytes = collar();
    bytes.extend(blend_surface_carrier(30, [12, 10], 21, 0.001));
    let boundary = [Point3::new(6.0, 0.0, 0.0), Point3::new(0.0, 5.0, 1.0)];
    let fit = fitted(&bytes, 30, &boundary).expect("blend surface");
    check(&fit, 1.0, |point| {
        let ring = point.x.hypot(point.y);
        Point3::new(6.0 * point.x / ring, 6.0 * point.y / ring, 1.0)
    });
}

#[test]
fn a_support_can_be_an_offset_surface_or_a_blend() {
    // The offset of z = -2 mm by 2 mm is the plane z = 0.
    let mut offset = corner();
    offset.extend(plane_carrier(13, [0.0, 0.0, -0.002], [0.0, 0.0, 1.0], X));
    offset.extend(offset_surface_carrier(14, 13, 0.002));
    offset.extend(blend_surface_carrier(30, [14, 11], 20, 0.001));
    let boundary = [Point3::new(0.0, 1.0, 0.0), Point3::new(5.0, 0.0, 1.0)];
    let fit = fitted(&offset, 30, &boundary).expect("blend surface");
    check(&fit, 1.0, |point| Point3::new(point.x, 1.0, 1.0));

    // A ball on z = 0 that also touches the first blend from outside, at y = 2 mm.
    let mut nested = corner();
    nested.extend(blend_surface_carrier(30, [10, 11], 20, 0.001));
    nested.extend(line_carrier(22, [0.0, 0.003, 0.001], X));
    nested.extend(blend_surface_carrier(31, [10, 30], 22, 0.001));
    let boundary = [Point3::new(0.0, 3.0, 0.0), Point3::new(5.0, 2.0, 1.0)];
    let fit = fitted(&nested, 31, &boundary).expect("blend surface");
    check(&fit, 1.0, |point| Point3::new(point.x, 3.0, 1.0));
}

#[test]
fn a_blend_that_does_not_agree_with_its_record_has_no_surface() {
    let boundary = [Point3::new(0.0, 1.0, 0.0), Point3::new(5.0, 0.0, 1.0)];
    // The ball does not reach the supports.
    let mut radius = corner();
    radius.extend(blend_surface_carrier(30, [10, 11], 20, 0.000_9));
    assert!(fitted(&radius, 30, &boundary).is_none());
    // A face vertex is off the envelope.
    let mut bytes = corner();
    bytes.extend(blend_surface_carrier(30, [10, 11], 20, 0.001));
    assert!(fitted(&bytes, 30, &boundary).is_some());
    let off = [boundary[0], Point3::new(5.0, 0.0, 1.5)];
    assert!(fitted(&bytes, 30, &off).is_none());
}

#[test]
fn a_cross_section_is_the_arc_between_its_ends() {
    let mut bytes = collar();
    bytes.extend(blend_surface_carrier(30, [12, 10], 21, 0.001));
    let ctx = service_decode_context();
    let carriers = carriers(&ctx, &bytes);
    let ends = [Point3::new(5.0, 0.0, 1.0), Point3::new(6.0, 0.0, 0.0)];
    let arc = |ends: [Point3; 2], parameters: [f64; 2]| {
        cross_section(
            &ctx,
            &carriers,
            30,
            [(ends[0], parameters[0]), (ends[1], parameters[1])],
        )
        .expect("cross-section")
    };
    for parameters in [[0.0, 1.0], [1.0, 0.0]] {
        let curve = arc(ends, parameters).expect("arc");
        let point = |parameter| {
            nurbs_curve_point(&ctx, &curve, parameter)
                .expect("evaluation")
                .expect("point")
                .get()
        };
        for (parameter, end) in parameters.into_iter().zip(ends) {
            assert!(point(parameter).distance(end) < 1.0e-9);
        }
        for step in 0..=10 {
            let distance = point(f64::from(step) / 10.0).distance(Point3::new(6.0, 0.0, 1.0));
            assert!((distance - 1.0).abs() < AGREEMENT_MM);
        }
    }
    // The second end belongs to another place of the spine.
    assert!(arc([ends[0], Point3::new(0.0, 6.0, 0.0)], [0.0, 1.0]).is_none());
}

#[test]
fn a_blend_can_run_out_where_its_supports_are_tangent() {
    // Two cylinders of radius 5 mm along z and y touch the plane x = 5 mm from below in one
    // point. The centres of a ball of 1 mm on both are an ellipse in the plane y = z.
    let mut bytes = cylinder_carrier(10, [0.0; 3], [0.0, 0.0, 1.0], 0.005);
    bytes.extend(cylinder_carrier(11, [0.0; 3], [0.0, 1.0, 0.0], 0.005));
    let spine = |angle: f64| {
        let along = 6.0 * angle.sin();
        Point3::new(6.0 * angle.cos(), along, along)
    };
    let half = std::f64::consts::FRAC_1_SQRT_2;
    bytes.extend(ellipse_carrier(
        20,
        [0.0; 3],
        [0.0, half, -half],
        [0.0, half, half],
        0.006 * std::f64::consts::SQRT_2,
        0.006,
    ));
    bytes.extend(blend_surface_carrier(30, [10, 11], 20, 0.001));
    let end = spine(0.8);
    let boundary = [
        Point3::new(end.x * 5.0 / 6.0, end.y * 5.0 / 6.0, end.z),
        Point3::new(5.0, 0.0, 0.0),
        Point3::new(end.x * 5.0 / 6.0, end.y, end.z * 5.0 / 6.0),
    ];
    let fit = fitted(&bytes, 30, &boundary).expect("blend surface");
    check(&fit, 1.0, |point| {
        // The nearest point of the ellipse, by bisection of the derivative of the distance.
        let (mut low, mut high) = (-0.2, 1.2);
        for _ in 0..60 {
            let middle = 0.5 * (low + high);
            let tangent = spine(middle + 1.0e-6).vector_from(spine(middle - 1.0e-6));
            if point.vector_from(spine(middle)).dot(tangent) > 0.0 {
                low = middle;
            } else {
                high = middle;
            }
        }
        spine(low)
    });
}

#[test]
fn a_blend_past_the_work_of_the_decode_is_left_opaque() {
    let mut bytes = corner();
    bytes.extend(blend_surface_carrier(30, [10, 11], 20, 0.001));
    let boundary = [Point3::new(0.0, 1.0, 0.0), Point3::new(5.0, 0.0, 1.0)];
    let ctx = service_decode_context();
    let carriers = carriers(&ctx, &bytes);
    let blend = carriers.blend(30).expect("blend carrier");
    let fit = || face_surface(&ctx, &carriers, blend, &boundary).expect("blend surface");
    assert!(fit().is_some());
    assert!(carriers.blend_work.get() > 0);
    carriers.blend_work.set(u64::MAX);
    assert!(fit().is_none());
    assert!(ctx.resource_refusal().is_none());
}

#[test]
fn a_spine_can_have_hundreds_of_points() {
    let mut bytes = corner();
    let places: Vec<f64> = (0..400).map(|step| f64::from(step) * 1.0e-4).collect();
    let poles: Vec<f64> = places.iter().flat_map(|x| [*x, 0.001, 0.001]).collect();
    bytes.extend(polyline_carrier(21, 60, &poles, &places));
    bytes.extend(blend_surface_carrier(30, [10, 11], 21, 0.001));
    let boundary = [Point3::new(0.0, 1.0, 0.0), Point3::new(39.9, 0.0, 1.0)];
    let fit = fitted(&bytes, 30, &boundary).expect("blend surface");
    check(&fit, 1.0, |point| Point3::new(point.x, 1.0, 1.0));
}

#[test]
fn a_blend_without_vertices_needs_a_closed_stored_spine() {
    let mut bytes = plane_carrier(10, [0.0; 3], [0.0, 0.0, 1.0], X);
    bytes.extend(cylinder_carrier(12, [0.0; 3], [0.0, 0.0, 1.0], 0.005));
    bytes.extend(circle_carrier(
        20,
        [0.0, 0.0, 0.001],
        [0.0, 0.0, 1.0],
        0.006,
    ));
    let places: Vec<f64> = (0..=60).map(f64::from).collect();
    let poles: Vec<f64> = places
        .iter()
        .flat_map(|place| {
            let angle = place % 60.0 * std::f64::consts::TAU / 60.0;
            [0.006 * angle.cos(), 0.006 * angle.sin(), 0.001]
        })
        .collect();
    bytes.extend(polyline_carrier(21, 60, &poles, &places));
    bytes.extend(blend_surface_carrier(30, [12, 10], 20, 0.001));
    bytes.extend(blend_surface_carrier(31, [12, 10], 21, 0.001));
    assert!(fitted(&bytes, 30, &[]).is_none());
    let fit = fitted(&bytes, 31, &[]).expect("blend surface");
    check(&fit, 1.0, |point| {
        let ring = point.x.hypot(point.y);
        Point3::new(6.0 * point.x / ring, 6.0 * point.y / ring, 1.0)
    });
}
