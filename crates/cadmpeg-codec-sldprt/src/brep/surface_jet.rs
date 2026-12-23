// SPDX-License-Identifier: Apache-2.0
//! The point and the partials of a B-spline surface in ordinary floating-point arithmetic.
//!
//! The evaluator of the model layer adds its products exactly. A solver that evaluates a surface
//! some hundred thousand times needs only the precision of its own steps, and evaluates here.

use cadmpeg_core::decode::{u64_from_index, DecodeContext};
use cadmpeg_core::CodecError;
use cadmpeg_ir::eval::SurfaceSecondPartials;
use cadmpeg_ir::geometry::nurbs::NurbsSurface;
use cadmpeg_ir::math::{Point3, Vector3};

/// The most poles that a parameter has in one direction.
const MAX_SUPPORT: usize = 16;
/// The work of one pole: its sums in six homogeneous lanes.
const POLE_WORK: usize = 6;

/// The values, first and second derivatives of the basis functions that are not zero at a
/// parameter.
struct Basis {
    first: usize,
    count: usize,
    lanes: [[f64; 3]; MAX_SUPPORT],
}

/// The first and second partials at `(u, v)`, or `None` where the surface has no finite value. The
/// evaluator of the model layer serves a degree above fifteen.
pub(super) fn second_partials(
    ctx: &DecodeContext<'_>,
    surface: &NurbsSurface,
    u: f64,
    v: f64,
) -> Result<Option<SurfaceSecondPartials<Point3, Vector3>>, CodecError> {
    let degree = surface.u_degree().max(surface.v_degree());
    if usize::try_from(degree).map_or(true, |degree| degree >= MAX_SUPPORT) {
        let exact = cadmpeg_ir::eval::finite_or_refusal(
            cadmpeg_ir::eval::nurbs_surface_second_partials(ctx, surface, u, v),
        )?;
        return Ok(exact.map(SurfaceSecondPartials::into_raw));
    }
    let along_u = basis(
        surface.u_knots(),
        surface.u_degree(),
        surface.u_count(),
        surface.u_periodic(),
        u,
    );
    let along_v = basis(
        surface.v_knots(),
        surface.v_degree(),
        surface.v_count(),
        surface.v_periodic(),
        v,
    );
    let (Some(along_u), Some(along_v)) = (along_u, along_v) else {
        return Ok(None);
    };
    let (rows, columns) = (along_u.count, along_v.count);
    let work = POLE_WORK * rows * columns + rows * rows + columns * columns;
    ctx.charge_work(u64_from_index(work), "evaluate SLDPRT B-spline surface")?;
    Ok(partials(surface, &along_u, &along_v))
}

fn basis(knots: &[f64], degree: u32, count: usize, periodic: bool, at: f64) -> Option<Basis> {
    let degree = usize::try_from(degree).ok()?;
    if degree >= MAX_SUPPORT || count <= degree || knots.len() <= count + degree || !at.is_finite()
    {
        return None;
    }
    let (start, end) = (knots[degree], knots[count]);
    let at = if periodic && end > start && !(start..=end).contains(&at) {
        start + (at - start).rem_euclid(end - start)
    } else {
        at
    };
    let span = if at >= end {
        count - 1
    } else {
        // The last knot that is not above the parameter opens its span.
        let above = knots[degree..=count].partition_point(|knot| *knot <= at);
        degree + above.checked_sub(1).unwrap_or(0)
    };
    let mut lanes = [[0.0; 3]; MAX_SUPPORT];
    lanes[0][0] = 1.0;
    for order in 1..=degree {
        let lower = lanes;
        let slope = f64::from(u32::try_from(order).ok()?);
        for (index, lane) in lanes.iter_mut().enumerate().take(order + 1) {
            let knot = span - order + index;
            let part = |function: Option<&[f64; 3]>, from: usize| {
                let width = knots[from + order] - knots[from];
                function
                    .filter(|_| width > 0.0)
                    .map_or([0.0; 3], |lanes| lanes.map(|value| value / width))
            };
            let left = part(index.checked_sub(1).map(|index| &lower[index]), knot);
            // The last function of this order has no right neighbour, and maybe no knots for one.
            let right = if index < order {
                part(lower.get(index), knot + 1)
            } else {
                [0.0; 3]
            };
            *lane = [
                (at - knots[knot]) * left[0] + (knots[knot + order + 1] - at) * right[0],
                slope * (left[0] - right[0]),
                slope * (left[1] - right[1]),
            ];
        }
    }
    Some(Basis {
        first: span - degree,
        count: degree + 1,
        lanes,
    })
}

/// A sum of weighted pole positions, and the sum of the weights.
#[derive(Clone, Copy, Default)]
struct Sum {
    position: [f64; 3],
    weight: f64,
}

impl Sum {
    fn add(&mut self, factor: f64, term: &Self) {
        for (axis, value) in self.position.iter_mut().zip(term.position) {
            *axis += factor * value;
        }
        self.weight += factor * term.weight;
    }

    fn vector(&self) -> Vector3 {
        let [x, y, z] = self.position;
        Vector3::new(x, y, z)
    }
}

fn partials(
    surface: &NurbsSurface,
    along_u: &Basis,
    along_v: &Basis,
) -> Option<SurfaceSecondPartials<Point3, Vector3>> {
    // Positions from a pole next to the point lose no digits to the distance from the origin.
    let origin = surface.pole(along_u.first, along_v.first)?.get();
    let [mut base, mut u, mut v, mut uu, mut uv, mut vv] = [Sum::default(); 6];
    for (row, of_u) in along_u.lanes.iter().enumerate().take(along_u.count) {
        let mut lanes = [Sum::default(); 3];
        for (column, of_v) in along_v.lanes.iter().enumerate().take(along_v.count) {
            let at = (along_u.first + row, along_v.first + column);
            let weight = surface
                .weight(at.0, at.1)
                .map_or(1.0, |weight| weight.get());
            let offset = surface.pole(at.0, at.1)?.get().vector_from(origin);
            let pole = Sum {
                position: [offset.x * weight, offset.y * weight, offset.z * weight],
                weight,
            };
            for (lane, factor) in lanes.iter_mut().zip(of_v) {
                lane.add(*factor, &pole);
            }
        }
        base.add(of_u[0], &lanes[0]);
        u.add(of_u[1], &lanes[0]);
        v.add(of_u[0], &lanes[1]);
        uu.add(of_u[2], &lanes[0]);
        uv.add(of_u[1], &lanes[1]);
        vv.add(of_u[0], &lanes[2]);
    }
    let over = base.weight.recip();
    let point = base.vector().scale(over);
    let du = (u.vector() + point.scale(-u.weight)).scale(over);
    let dv = (v.vector() + point.scale(-v.weight)).scale(over);
    let duu = uu.vector() + point.scale(-uu.weight) + du.scale(-2.0 * u.weight);
    let duv = uv.vector() + point.scale(-uv.weight) + du.scale(-v.weight) + dv.scale(-u.weight);
    let dvv = vv.vector() + point.scale(-vv.weight) + dv.scale(-2.0 * v.weight);
    let result = SurfaceSecondPartials {
        point: origin.translated(point, 1.0),
        du,
        dv,
        duu: duu.scale(over),
        duv: duv.scale(over),
        dvv: dvv.scale(over),
    };
    let finite = result.point.is_finite()
        && [result.du, result.dv, result.duu, result.duv, result.dvv]
            .iter()
            .all(|vector| vector.norm().is_finite());
    finite.then_some(result)
}

#[cfg(test)]
mod tests;
