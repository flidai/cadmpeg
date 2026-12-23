// SPDX-License-Identifier: Apache-2.0
//! The orientation marker of every curve record kind.

use cadmpeg_ir::geometry::nurbs::NurbsCurve;
use cadmpeg_ir::geometry::{CurveGeometry, SolvedCurveGeometry};
use cadmpeg_ir::math::Point3;
use cadmpeg_test_support::service_decode_context;

use super::index::scan_carriers;
use super::CurveMarkers;
use crate::test_support::parasolid::{
    be16, be32, bounded_curve_wrapper, circle_carrier, linear_nurbs_curve_carrier,
    nurbs_curve_carrier,
};

const AGAINST: u8 = 0x2b;
const ALONG: u8 = 0x2d;
/// The marker of a partition record: tag, attribute, ordinal and five references precede it.
const MARKER_AT: usize = 18;

/// A `00 86` partition record with its five references and `marker`, then its descriptor.
fn b_spline(marker: u8) -> Vec<u8> {
    let descriptor = nurbs_curve_carrier(8, 20).split_off(14);
    let mut bytes = vec![0x00, 0x86];
    be16(&mut bytes, 8);
    be32(&mut bytes, 7);
    for _ in 0..5 {
        be16(&mut bytes, 1);
    }
    bytes.push(marker);
    be16(&mut bytes, 20);
    be16(&mut bytes, 1);
    bytes.extend(descriptor);
    bytes
}

fn decoded(bytes: &[u8], attr: u16, markers: CurveMarkers) -> super::CurveCarrier {
    let carriers = scan_carriers(&service_decode_context(), bytes, markers).expect("carrier scan");
    carriers.curve(attr).expect("curve").carrier().clone()
}

fn nurbs(carrier: &super::CurveCarrier) -> &NurbsCurve {
    let Some(SolvedCurveGeometry::Nurbs(curve)) = carrier.geometry.solved() else {
        panic!("B-spline curve");
    };
    curve
}

fn first_pole(curve: &NurbsCurve) -> Point3 {
    curve.control_points()[0].get()
}

#[test]
fn against_edge_marker_turns_a_b_spline() {
    let stored = decoded(&b_spline(AGAINST), 8, CurveMarkers::Hosted);
    let along = decoded(&b_spline(ALONG), 8, CurveMarkers::SolidWorks);
    let against = decoded(&b_spline(AGAINST), 8, CurveMarkers::SolidWorks);
    assert_eq!(nurbs(&along), nurbs(&stored));
    assert_eq!(first_pole(nurbs(&along)), Point3::new(0.0, 0.0, 0.0));
    assert_eq!(first_pole(nurbs(&against)), Point3::new(1000.0, 0.0, 0.0));
}

#[test]
fn a_b_spline_record_without_a_marker_keeps_its_direction() {
    let bytes = nurbs_curve_carrier(8, 20);
    let carrier = decoded(&bytes, 8, CurveMarkers::SolidWorks);
    assert_eq!(carrier.marker, None);
    assert_eq!(first_pole(nurbs(&carrier)), Point3::new(0.0, 0.0, 0.0));
}

/// The ends of a bounded quarter circle after the decode, in the order of its parameter, and the
/// stored first and second bound.
fn bounded_quarter(marker: u8, parameters: [f64; 2]) -> ([Point3; 2], [Point3; 2]) {
    let ctx = service_decode_context();
    let point = |carrier: &super::CurveCarrier, parameter| {
        super::evaluation::curve_point(&ctx, &carrier.geometry, parameter)
            .expect("evaluation")
            .expect("point")
            .get()
    };
    let mut bytes = circle_carrier(9, [0.0; 3], [0.0, 0.0, 1.0], 0.002);
    let source = decoded(&bytes, 9, CurveMarkers::Hosted);
    let stored = parameters.map(|parameter| point(&source, parameter));
    let [start, end] = stored.map(|point| [point.x, point.y, point.z].map(|value| value / 1000.0));
    let mut wrapper = bounded_curve_wrapper(10, 9, start, end, parameters[0], parameters[1]);
    wrapper[MARKER_AT] = marker;
    bytes.extend(wrapper);
    let carrier = decoded(&bytes, 10, CurveMarkers::SolidWorks);
    let [a, b] = carrier.parameter_range.expect("range").get();
    ([a.min(b), a.max(b)].map(|t| point(&carrier, t)), stored)
}

#[test]
fn a_bounded_curve_runs_from_its_first_bound_to_its_second() {
    let quarter = std::f64::consts::FRAC_PI_2;
    for parameters in [[0.0, quarter], [quarter, 0.0]] {
        for marker in [AGAINST, ALONG] {
            let (ends, mut stored) = bounded_quarter(marker, parameters);
            if marker == AGAINST {
                stored.reverse();
            }
            for (end, bound) in ends.iter().zip(stored) {
                assert!(end.distance(bound) < 1.0e-9, "{marker:#x} {parameters:?}");
            }
        }
    }
}

#[test]
fn patching_a_turned_b_spline_writes_the_stored_direction() {
    let ctx = service_decode_context();
    let bytes = b_spline(AGAINST);
    let carrier = decoded(&bytes, 8, CurveMarkers::SolidWorks);
    let mut patched = bytes.clone();
    assert!(
        super::patch_nurbs_by_attr(&ctx, &mut patched, 8, nurbs(&carrier)).expect("patch"),
        "the storage shape is unchanged"
    );
    let again = decoded(&patched, 8, CurveMarkers::SolidWorks);
    assert_eq!(nurbs(&again), nurbs(&carrier));
}

#[test]
fn a_solved_geometry_without_a_direction_keeps_its_range() {
    let mut carrier = decoded(&b_spline(AGAINST), 8, CurveMarkers::Hosted);
    carrier.geometry = CurveGeometry::Solved(SolvedCurveGeometry::Unknown { record: None });
    assert!(!carrier
        .orient_to_edge(&service_decode_context(), CurveMarkers::SolidWorks)
        .expect("orientation"));
}

#[test]
fn a_b_spline_takes_the_descriptor_after_its_marker() {
    // The record's fourth reference holds the attribute of the descriptor of another curve.
    let mut bytes = b_spline(ALONG);
    bytes[14..16].copy_from_slice(&40u16.to_be_bytes());
    let mut other = linear_nurbs_curve_carrier(9, 40);
    other.extend(bytes);
    let carrier = decoded(&other, 8, CurveMarkers::SolidWorks);
    assert_eq!(carrier.marker, Some(ALONG));
    assert_eq!(nurbs(&carrier).degree(), 2);
}
