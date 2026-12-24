// SPDX-License-Identifier: Apache-2.0
//! Loop direction and face sense.

use cadmpeg_ir::codec::{Codec, DecodeOptions};
use cadmpeg_ir::geometry::{CurveGeometry, SolvedCurveGeometry};
use cadmpeg_ir::topology::Sense;

use crate::test_support::container::sldprt_with_body;
use crate::test_support::parasolid::{
    bridge, circle_carrier, coedge, edge_use, loop_head, plane_carrier, vertex_use, world_point,
};
use crate::SldprtCodec;

/// Two planar triangles that share the edge from the origin along x, each with the ring links
/// and the vertex uses that a stream stores. The second plane points against its face, which the
/// markers of its face record and its surface record state.
fn check_two_triangles(face_marker: u8, surface_marker: u8) {
    let mut body = Vec::new();
    let x = [1.0, 0.0, 0.0];
    body.extend(plane_carrier(100, [0.0; 3], [0.0, 0.0, 1.0], x));
    let mut plane = plane_carrier(104, [0.0; 3], [0.0, -1.0, 0.0], x);
    plane[18] = surface_marker;
    body.extend(plane);
    body.extend(bridge(10, 20, 100));
    let mut second = bridge(11, 21, 104);
    let marker = second.len() - 11;
    second[marker] = face_marker;
    body.extend(second);
    body.extend(loop_head(20, 30, 10));
    body.extend(loop_head(21, 33, 11));
    // The vertex use of each coedge is its end; the third argument names its previous coedge.
    body.extend(coedge(30, 20, 31, 51, 33, 40, false));
    body.extend(coedge(31, 20, 32, 50, 0, 41, false));
    body.extend(coedge(32, 20, 30, 52, 0, 42, false));
    body.extend(coedge(33, 21, 34, 53, 30, 40, true));
    body.extend(coedge(34, 21, 35, 54, 0, 43, false));
    body.extend(coedge(35, 21, 33, 55, 0, 44, false));
    for attr in 40..=44 {
        body.extend(edge_use(attr, 0));
    }
    for (attr, point) in [(50, 60), (51, 61), (52, 62), (53, 60), (54, 61), (55, 63)] {
        body.extend(vertex_use(attr, point));
    }
    body.extend(world_point(60, [0.0, 0.0, 0.0]));
    body.extend(world_point(61, x));
    body.extend(world_point(62, [0.0, 1.0, 0.0]));
    body.extend(world_point(63, [0.0, 0.0, 1.0]));

    let decoded = SldprtCodec
        .decode(
            &mut std::io::Cursor::new(sldprt_with_body(&body)),
            &DecodeOptions::default(),
        )
        .expect("two-face stream");
    let decoded = &decoded.ir().model;
    let senses: Vec<_> = decoded.faces.iter().map(|face| face.sense).collect();
    assert_eq!(senses, [Sense::Forward, Sense::Reversed]);
    for (face, normal) in decoded.faces.iter().zip([[0.0, 0.0, 1.0], [0.0, 1.0, 0.0]]) {
        let lp = decoded
            .loops
            .iter()
            .find(|lp| lp.face == face.id)
            .expect("face loop");
        let corners: Vec<_> = lp
            .coedges()
            .iter()
            .map(|id| {
                let coedge = decoded
                    .coedges
                    .iter()
                    .find(|c| &c.id == id)
                    .expect("coedge");
                let edge = decoded.edges.iter().find(|e| e.id == coedge.edge);
                let edge = edge.expect("edge");
                let start = match coedge.sense {
                    Sense::Forward => &edge.start,
                    Sense::Reversed => &edge.end,
                };
                let vertex = decoded.vertices.iter().find(|v| &v.id == start);
                let point = &vertex.expect("vertex").point;
                let point = decoded.points.iter().find(|p| &p.id == point);
                point.expect("point").position().get()
            })
            .collect();
        let area = corners[1]
            .vector_from(corners[0])
            .cross(corners[2].vector_from(corners[0]));
        let along = area.x * normal[0] + area.y * normal[1] + area.z * normal[2];
        assert!(along > 0.0, "{corners:?} about {normal:?}");
    }
}

#[test]
fn loops_run_anticlockwise_about_the_normal_that_the_face_record_states() {
    check_two_triangles(0x2d, 0x2b);
}

#[test]
fn a_reversed_surface_record_reverses_its_face() {
    check_two_triangles(0x2b, 0x2d);
}

/// The z component of the axis of a closed edge that two discs share. The edge record states no
/// curve; the coedge of one disc states the circle, whose record has `marker`.
fn tolerant_ring_axis(owner_reversed: bool, marker: u8) -> f64 {
    let mut body = Vec::new();
    let x = [1.0, 0.0, 0.0];
    body.extend(plane_carrier(100, [0.0; 3], [0.0, 0.0, 1.0], x));
    body.extend(plane_carrier(104, [0.0; 3], [0.0, 0.0, -1.0], x));
    let mut circle = circle_carrier(70, [0.0; 3], [0.0, 0.0, 1.0], 1.0);
    circle[18] = marker;
    body.extend(circle);
    body.extend(bridge(10, 20, 100));
    body.extend(bridge(11, 21, 104));
    body.extend(loop_head(20, 30, 10));
    body.extend(loop_head(21, 33, 11));
    for (attr, owner, twin, reversed) in [(30, 20, 33, false), (33, 21, 30, true)] {
        let mut record = coedge(attr, owner, attr, 50, twin, 40, reversed);
        if reversed == owner_reversed {
            // The eighth reference of a coedge is its own curve.
            record[18..20].copy_from_slice(&70u16.to_be_bytes());
        }
        body.extend(record);
    }
    body.extend(edge_use(40, 1));
    body.extend(vertex_use(50, 60));
    body.extend(world_point(60, x));
    let decoded = SldprtCodec
        .decode(
            &mut std::io::Cursor::new(sldprt_with_body(&body)),
            &DecodeOptions::default(),
        )
        .expect("two-disc stream");
    let [curve] = decoded.ir().model.curves.as_slice() else {
        panic!("one curve");
    };
    let CurveGeometry::Solved(SolvedCurveGeometry::Circle(circle)) = &curve.geometry else {
        panic!("circle");
    };
    circle.frame().axis().as_raw().z
}

#[test]
fn the_curve_of_a_tolerant_edge_runs_as_its_coedge_states() {
    for (owner_reversed, marker, axis) in [
        (false, 0x2d, 1.0),
        (false, 0x2b, -1.0),
        (true, 0x2d, -1.0),
        (true, 0x2b, 1.0),
    ] {
        assert_eq!(tolerant_ring_axis(owner_reversed, marker), axis);
    }
}
