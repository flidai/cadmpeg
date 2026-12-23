// SPDX-License-Identifier: Apache-2.0
//! Bodies that the display lists show and the B-rep does not hold.
//!
//! The display lists of a part tessellate every body of the active configuration. A body that is
//! stored outside the active partition is not in the B-rep, and the shells that are there do not
//! show that one is absent. The display mesh does: a set of connected triangles that encloses a
//! volume is a body, or one lump of it.

use std::collections::HashMap;

use cadmpeg_core::decode::{u64_from_index, DecodeContext};
use cadmpeg_core::CodecError;
use cadmpeg_ir::math::Point3;
use cadmpeg_ir::tessellation::Tessellation;

/// Mesh vertices in one cell of this size are one vertex. The display coordinates are `f32`
/// metres, and the tables of adjacent faces repeat the coordinates of their common edge.
const CELL_MM: f64 = 1.0e-3;
/// Triangles that enclose less than this volume are no body, in cubic millimetres.
const MIN_VOLUME: f64 = 1.0e-6;
const WORK: &str = "count SLDPRT displayed bodies";

/// The number of connected closed surfaces of the display mesh that enclose a volume. A cavity,
/// whose triangles face inward, is not counted, and neither is a surface with an open edge.
pub(crate) fn closed_components(
    ctx: &DecodeContext<'_>,
    meshes: &[Tessellation],
) -> Result<usize, CodecError> {
    let mut cells = HashMap::<[i64; 3], usize>::new();
    let mut parents: Vec<usize> = Vec::new();
    let mut edges = HashMap::<[usize; 2], bool>::new();
    let mut volumes: Vec<f64> = Vec::new();
    for mesh in meshes {
        let size = mesh.mesh().vertex_count() + 3 * mesh.mesh().triangle_count();
        ctx.charge_work(u64_from_index(size), WORK)?;
        let points = mesh.mesh().vertices();
        let mut vertices = ctx.collection_vec(points.len(), WORK)?;
        for point in &points {
            let Some(cell) = cell(point.get()) else {
                return Ok(0);
            };
            ctx.admit_hash_map_entry(&mut cells, &cell, WORK)?;
            let next = parents.len();
            let vertex = *cells.entry(cell).or_insert(next);
            if vertex == next {
                ctx.push_vec(&mut parents, next, WORK)?;
                ctx.push_vec(&mut volumes, 0.0, WORK)?;
            }
            vertices.push(vertex);
        }
        for triangle in mesh.mesh().triangles() {
            let corners = triangle.map(cadmpeg_core::decode::index_from_u32);
            let [a, b, c] = corners.map(|corner| vertices[corner]);
            // Strips repeat a vertex to turn. Such a triangle has no area.
            if a == b || b == c || c == a {
                continue;
            }
            for (from, to) in [(a, b), (b, c), (c, a)] {
                let edge = [from.min(to), from.max(to)];
                ctx.admit_hash_map_entry(&mut edges, &edge, WORK)?;
                *edges.entry(edge).or_insert(false) ^= true;
                let (from, to) = (root(&mut parents, from), root(&mut parents, to));
                parents[from.max(to)] = from.min(to);
            }
            let [first, second, third] = corners.map(|corner| {
                let point = points[corner].get();
                cadmpeg_ir::math::Vector3::new(point.x, point.y, point.z)
            });
            volumes[a] += first.dot(second.cross(third)) / 6.0;
        }
    }
    let mut total = ctx.collection_vec(volumes.len(), WORK)?;
    total.resize(volumes.len(), 0.0);
    for (vertex, volume) in volumes.into_iter().enumerate() {
        total[root(&mut parents, vertex)] += volume;
    }
    // An edge with an odd number of triangles is open.
    for (edge, odd) in edges {
        if odd {
            total[root(&mut parents, edge[0])] = f64::NEG_INFINITY;
        }
    }
    Ok(total
        .into_iter()
        .filter(|volume| *volume > MIN_VOLUME)
        .count())
}

fn cell(point: Point3) -> Option<[i64; 3]> {
    let [x, y, z] = [point.x, point.y, point.z]
        .map(|value| cadmpeg_core::convert::truncate_f64_to_i64((value / CELL_MM).round()));
    Some([x?, y?, z?])
}

fn root(parents: &mut [usize], mut vertex: usize) -> usize {
    while parents[vertex] != vertex {
        parents[vertex] = parents[parents[vertex]];
        vertex = parents[vertex];
    }
    vertex
}

#[cfg(test)]
pub(crate) mod tests;
