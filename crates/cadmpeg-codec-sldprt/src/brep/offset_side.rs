// SPDX-License-Identifier: Apache-2.0
//! The side of an offset surface.
//!
//! A `00 3c` record states a signed distance along the natural normal of its support. The solved
//! B-spline of a spun or swept support can have the opposite normal, and then the distance has the
//! opposite sign. The vertices of the face on the offset show which.

use cadmpeg_core::decode::{u64_from_index, DecodeContext};
use cadmpeg_core::CodecError;
use cadmpeg_ir::geometry::surface_payloads::OffsetSurfaceConstruction;
use cadmpeg_ir::geometry::{ProceduralSurface, ProceduralSurfaceDefinition, SurfaceGeometry};
use cadmpeg_ir::math::Point3;
use cadmpeg_ir::scalar::FiniteReal;

use super::graph::Brep;
use super::rolling_ball;

/// The largest difference between the stored distance and the distance of a vertex.
const AGREEMENT_MM: f64 = 1.0e-3;
/// A vertex beside the end of its support says nothing about the side: its height over the normal
/// is then less than this part of its distance.
const UPRIGHT: f64 = 0.999;
const MAX_VERTICES: usize = 8;

/// Negate the distance of each offset whose face vertices all lie on the other side.
pub(super) fn follow_support_normals(
    ctx: &DecodeContext<'_>,
    out: &mut Brep,
) -> Result<(), CodecError> {
    let size = out.surfaces.len() + out.faces.len() + out.loops.len() + out.coedges.len();
    for index in 0..out.procedural_surfaces.len() {
        let construction = &out.procedural_surfaces[index];
        let ProceduralSurfaceDefinition::Offset(payload) = construction.definition() else {
            continue;
        };
        ctx.charge_work(u64_from_index(size), "find the side of a Parasolid offset")?;
        let distance = payload.distance().get();
        let support = out
            .surfaces
            .iter()
            .find(|surface| surface.id == *payload.support());
        let Some(support) = support else { continue };
        let mut sides = [false; 2];
        for point in vertices(ctx, out, construction)? {
            let Some((foot, normal)) = rolling_ball::foot(ctx, &support.geometry, point)? else {
                continue;
            };
            let away = point.vector_from(foot);
            let height = away.dot(normal);
            if (away.norm() - distance.abs()).abs() <= AGREEMENT_MM
                && height.abs() >= UPRIGHT * away.norm()
            {
                sides[usize::from((height > 0.0) == (distance > 0.0))] = true;
            }
        }
        if sides != [true, false] {
            continue;
        }
        let Some(negated) = FiniteReal::new(-distance) else {
            continue;
        };
        let turned = OffsetSurfaceConstruction::legacy(
            payload
                .support()
                .try_clone_for_decode(ctx, "copy Parasolid offset support identity")?,
            negated,
            None,
            None,
            false,
            cadmpeg_ir::geometry::LegacyExtensionFlags::Absent {},
            None,
        );
        let id = construction
            .id
            .try_clone_for_decode(ctx, "copy Parasolid offset construction identity")?;
        out.procedural_surfaces[index] =
            ProceduralSurface::new(id, ProceduralSurfaceDefinition::Offset(turned), None);
    }
    Ok(())
}

/// Some vertices of the faces that lie on `construction`.
fn vertices(
    ctx: &DecodeContext<'_>,
    out: &Brep,
    construction: &ProceduralSurface,
) -> Result<Vec<Point3>, CodecError> {
    let surface = out.surfaces.iter().find(|surface| {
        matches!(surface.geometry, SurfaceGeometry::Procedural { construction: ref id, .. }
            if *id == construction.id)
    });
    let mut points = ctx.collection_vec(MAX_VERTICES, "find the side of a Parasolid offset")?;
    let Some(surface) = surface else {
        return Ok(points);
    };
    let rings = out
        .faces
        .iter()
        .filter(|face| face.surface == surface.id)
        .flat_map(|face| face.loops.iter())
        .filter_map(|id| out.loops.iter().find(|ring| ring.id == *id));
    for coedge in rings
        .flat_map(cadmpeg_ir::topology::Loop::coedges)
        .take(MAX_VERTICES)
    {
        let point = out
            .coedges
            .iter()
            .find(|candidate| candidate.id == *coedge)
            .and_then(|coedge| out.edges.iter().find(|edge| edge.id == coedge.edge))
            .and_then(|edge| out.vertices.iter().find(|vertex| vertex.id == edge.start))
            .and_then(|vertex| out.points.iter().find(|point| point.id == vertex.point));
        points.extend(point.map(|point| point.position().get()));
    }
    Ok(points)
}
