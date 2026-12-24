// SPDX-License-Identifier: Apache-2.0
//! The B-spline surface of a constant-radius rolling-ball blend.
//!
//! A `00 38` record states a blend by two support surfaces, a radius, and a spine: the curve of
//! the ball centres. At each centre the ball touches both supports, and the cross-section of the
//! blend is the shorter arc between the two contact points, in the plane across the spine. This
//! module finds the exact cross-sections at stations along the spine and joins them by cubics.
//! Stations are added until the surface between two of them is within [`FIT_TOLERANCE_MM`] of the
//! ball envelope, and its two long sides are as near to the supports.

use std::cell::Cell;

use cadmpeg_core::decode::{u64_from_index, DecodeContext};
use cadmpeg_core::CodecError;
use cadmpeg_ir::geometry::nurbs::{NurbsCurve, NurbsSurface, NurbsSurfaceAxis, NurbsSurfaceLanes};
use cadmpeg_ir::geometry::{
    CurveGeometry, SolvedCurveGeometry, SolvedSurfaceGeometry, SurfaceGeometry,
};
use cadmpeg_ir::math::{Point2, Point3, Vector3};

use super::blend::{BlendCarrier, BlendSupportRef};
use super::evaluation;
use super::index::CarrierIndex;
use super::surface_jet;
use super::sweep::{self, SweepCarrier, SweepKind};

/// The largest distance between the fitted surface and the ball envelope.
const FIT_TOLERANCE_MM: f64 = 1.0e-4;
/// The largest difference between the radius and the distance from a stored spine point to a
/// support, and between a face vertex and the envelope. A tenth of the usual modelling precision.
const AGREEMENT_MM: f64 = 1.0e-3;
/// A corrected centre has converged when its step is below this length.
const CONVERGED_MM: f64 = 1.0e-9;
const MAX_NEWTON_STEPS: usize = 16;
const MAX_NEAREST_STEPS: usize = 64;
/// The longest step along the spine, in units of the longest correction of a station.
const STRIDE: f64 = 8.0;
const MAX_STATIONS: usize = 600;
/// The places in each span of a curved B-spline spine at which a station is solved.
const SPINE_STEPS: [f64; 5] = [0.0, 0.25, 0.5, 0.75, 1.0];
const MAX_ROUNDS: usize = 8;
/// The face vertices from which an analytic spine is tried.
const MAX_BLEND_STARTS: usize = 4;
/// Spine points on each side of the nearest one that a single cross-section needs.
const NEAR_POINTS: usize = 2;
/// A blend can rest on a blend. Deeper chains are left opaque.
const MAX_DEPTH: usize = 4;
/// The least weight of the middle pole of a cross-section, which is the cosine of half the angle.
const MIN_WEIGHT: f64 = 0.05;
/// The largest weight: the contact points of a flatter section do not state its plane.
const MAX_WEIGHT: f64 = 1.0 - FLAT_SECTION;
const FLAT_SECTION: f64 = 1.0e-9;
/// The least determinant of three equations that state a point.
const MIN_DETERMINANT: f64 = 1.0e-9;

/// The session work that one blend may take. A blend that needs more is left opaque.
const BLEND_WORK: u64 = 100_000_000;
/// The part of the session work that all blends of one decode may take, as a divisor.
const BLEND_SHARE: u64 = 4;

const WORK: &str = "fit SLDPRT rolling-ball blend";

/// What bounds the solution of one blend.
#[derive(Clone, Copy)]
struct Bounds {
    /// Blends that rest on this one.
    depth: usize,
    /// The session work that must be left.
    floor: u64,
    /// How much of a stored spine is solved.
    reach: Reach,
}

impl Bounds {
    fn deeper(self) -> Self {
        Self {
            depth: self.depth + 1,
            reach: Reach::Whole,
            ..self
        }
    }
}

/// Run `fit` within the work that the blends of this decode may still take.
fn within_work<T>(
    ctx: &DecodeContext<'_>,
    carriers: &CarrierIndex,
    reach: Reach,
    fit: impl FnOnce(Bounds) -> Result<Option<T>, CodecError>,
) -> Result<Option<T>, CodecError> {
    let share = ctx.policy().limits.max_work_units / BLEND_SHARE;
    let spent = carriers.blend_work.get();
    let before = ctx.work_remaining();
    let Some(left) = share.checked_sub(spent) else {
        return Ok(None);
    };
    // The last share of the session is kept for the rest of the decode.
    let floor = before
        .checked_sub(left.min(BLEND_WORK))
        .map_or(share, |floor| floor.max(share));
    if before <= floor {
        return Ok(None);
    }
    let result = fit(Bounds {
        depth: 0,
        floor,
        reach,
    });
    // A sum past the integer range is past the share: no more blends.
    let total = before
        .checked_sub(ctx.work_remaining())
        .and_then(|used| spent.checked_add(used));
    carriers.blend_work.set(total.unwrap_or(share));
    result
}

/// The solved surface of `blend` for a face with these `boundary` points, and whether its normal
/// points away from the ball centre.
pub(super) fn face_surface(
    ctx: &DecodeContext<'_>,
    carriers: &CarrierIndex,
    blend: &BlendCarrier,
    boundary: &[Point3],
) -> Result<Option<(NurbsSurface, bool)>, CodecError> {
    within_work(ctx, carriers, Reach::Whole, |bounds| {
        // An analytic spine is followed from a vertex, which must not be where the blend runs out.
        // A stored spine is solved whole, the same way from every vertex.
        let starts = if stored_spine(carriers, blend.spine) {
            1
        } else {
            MAX_BLEND_STARTS
        };
        for near in boundary.iter().step_by(2).take(starts) {
            if let Some(mut ball) = RollingBall::resolve(ctx, carriers, blend, *near, bounds)? {
                return ball.surface(ctx, boundary);
            }
        }
        Ok(None)
    })
}

/// How much of a stored spine is solved.
#[derive(Clone, Copy, PartialEq)]
enum Reach {
    Whole,
    /// The points next to the given one.
    Near,
}

/// A surface that the ball touches.
enum Support<'a> {
    Surface {
        geometry: Geometry<'a>,
        /// The ball touches a torus across its axis, where the tube is wider than its circle.
        across: bool,
        /// The last contact in the parameters of a B-spline surface.
        seed: Cell<Option<Point2>>,
    },
    /// The points at `distance` from the base along its normal.
    Offset {
        base: Box<Support<'a>>,
        distance: f64,
    },
    Ball(Box<RollingBall<'a>>),
}

enum Geometry<'a> {
    Carrier(&'a SurfaceGeometry),
    Solved(Box<SurfaceGeometry>),
}

impl Geometry<'_> {
    fn get(&self) -> &SurfaceGeometry {
        match self {
            Self::Carrier(geometry) => geometry,
            Self::Solved(geometry) => geometry,
        }
    }
}

/// The nearest point of a support and the unit normal of the support there.
#[derive(Clone, Copy)]
struct Contact {
    point: Point3,
    normal: Vector3,
    /// The place in the parameters of a B-spline surface.
    at: Option<Point2>,
}

/// A ball centre, its two contacts, and the direction of the spine there.
#[derive(Clone, Copy)]
struct Station {
    centre: Point3,
    contact: [Contact; 2],
    /// Across both contact radii, from the first to the second. For an edge, a ball of radius
    /// zero, across both normals.
    direction: Vector3,
}

impl Station {
    fn runs_out(&self) -> bool {
        self.contact[0].point.distance(self.contact[1].point) <= AGREEMENT_MM
    }
}

/// The spine of a blend and the supports that define it.
pub(super) struct RollingBall<'a> {
    radius: f64,
    supports: [Support<'a>; 2],
    stations: Vec<Station>,
    closed: bool,
    /// The session work that must be left.
    floor: u64,
}

/// One row of homogeneous poles across the blend.
type Section = [[f64; 4]; 3];

impl<'a> Support<'a> {
    fn on(geometry: Geometry<'a>, across: bool) -> Self {
        Self::Surface {
            geometry,
            across,
            seed: Cell::new(None),
        }
    }

    /// The surface `attr`, when the ball of `radius` touches it at the middle one of `centres`.
    fn resolve(
        ctx: &DecodeContext<'_>,
        carriers: &'a CarrierIndex,
        attr: u16,
        centres: &[Point3],
        radius: f64,
        bounds: Bounds,
    ) -> Result<Option<Self>, CodecError> {
        let centre = centres[centres.len() / 2];
        let touches = |support: &Self| -> Result<bool, CodecError> {
            Ok(support.contact(ctx, centre)?.is_some_and(|contact| {
                (contact.point.distance(centre) - radius).abs() <= AGREEMENT_MM
            }))
        };
        if bounds.depth >= MAX_DEPTH {
            return Ok(None);
        }
        if let Some(carrier) = carriers.surface(attr) {
            for across in [false, true] {
                let support = Self::on(Geometry::Carrier(&carrier.geometry), across);
                if touches(&support)? {
                    return Ok(Some(support));
                }
            }
            return Ok(None);
        }
        if let Some(sweep) = carriers.sweep(attr) {
            let Some(surface) = swept_support(ctx, carriers, sweep, centres, radius)? else {
                return Ok(None);
            };
            let support = Self::on(surface, false);
            return Ok(touches(&support)?.then_some(support));
        }
        if let Some(offset) = carriers.offset(attr) {
            let Some(carrier) = carriers.surface(offset.support) else {
                return Ok(None);
            };
            // The stored distance is along the support's own normal, which the decoded surface can
            // have turned. The side follows from the radius, unless both sides agree with it.
            let mut found = None;
            for distance in [offset.distance.get(), -offset.distance.get()] {
                let support = Self::Offset {
                    base: Box::new(Self::on(Geometry::Carrier(&carrier.geometry), false)),
                    distance,
                };
                if touches(&support)? && found.replace(support).is_some() {
                    return Ok(None);
                }
            }
            return Ok(found);
        }
        if let Some(blend) = carriers.blend(attr) {
            let Some(ball) = RollingBall::resolve(ctx, carriers, blend, centre, bounds.deeper())?
            else {
                return Ok(None);
            };
            let support = Self::Ball(Box::new(ball));
            return Ok(touches(&support)?.then_some(support));
        }
        if let Some(pair) = carriers.blend_support_pair(attr) {
            // A blend of radius zero is the edge between its supports, and the ball rolls over it.
            let Some(edge) = RollingBall::on_spine(
                ctx,
                carriers,
                pair.supports,
                pair.intersection,
                0.0,
                centre,
                bounds.deeper(),
            )?
            else {
                return Ok(None);
            };
            let support = Self::Ball(Box::new(edge));
            return Ok(touches(&support)?.then_some(support));
        }
        Ok(None)
    }

    /// The point of the surface that is nearest to `centre`.
    fn contact(
        &self,
        ctx: &DecodeContext<'_>,
        centre: Point3,
    ) -> Result<Option<Contact>, CodecError> {
        ctx.charge_work(1, WORK)?;
        match self {
            Self::Surface {
                geometry,
                across,
                seed,
            } => match geometry.get() {
                SurfaceGeometry::Solved(SolvedSurfaceGeometry::Nurbs(_)) => {
                    bspline_contact(ctx, geometry.get(), centre, seed)
                }
                SurfaceGeometry::Solved(solved) => Ok(analytic_contact(solved, centre, *across)),
                SurfaceGeometry::Procedural { .. } => Ok(None),
            },
            Self::Offset { base, distance } => Ok(base.contact(ctx, centre)?.map(|foot| Contact {
                point: foot.point.translated(foot.normal, *distance),
                ..foot
            })),
            Self::Ball(ball) => Ok(ball.nearest(ctx, centre)?.and_then(|station| {
                let outward = centre.vector_from(station.centre).unit()?;
                Some(Contact {
                    point: station.centre.translated(outward, ball.radius),
                    normal: outward,
                    at: None,
                })
            })),
        }
    }
}

impl Support<'_> {
    /// Look for the next contact from `contact`. The last contact can be on another part of the
    /// surface, or beyond its end, where the steps lead to a foot that is no contact.
    fn start_from(&self, contact: &Contact) {
        match self {
            Self::Surface { seed, .. } => seed.set(contact.at.or(seed.get())),
            Self::Offset { base, .. } => base.start_from(contact),
            Self::Ball(_) => {}
        }
    }
}

/// The nearest point of a solved surface to `point`, and the unit normal of the surface there.
pub(super) fn foot(
    ctx: &DecodeContext<'_>,
    geometry: &SurfaceGeometry,
    point: Point3,
) -> Result<Option<(Point3, Vector3)>, CodecError> {
    let support = Support::on(Geometry::Carrier(geometry), false);
    Ok(support
        .contact(ctx, point)?
        .map(|contact| (contact.point, contact.normal)))
}

/// The solved surface of a swept or spun support, as far as a ball of `radius` near `centres` can
/// touch it.
fn swept_support(
    ctx: &DecodeContext<'_>,
    carriers: &CarrierIndex,
    sweep: &SweepCarrier,
    centres: &[Point3],
    radius: f64,
) -> Result<Option<Geometry<'static>>, CodecError> {
    let Some(profile) = carriers.curve(sweep.profile_attr) else {
        return Ok(None);
    };
    let mut low = centres[0];
    let mut high = low;
    for centre in centres {
        low = Point3::new(
            low.x.min(centre.x),
            low.y.min(centre.y),
            low.z.min(centre.z),
        );
        high = Point3::new(
            high.x.max(centre.x),
            high.y.max(centre.y),
            high.z.max(centre.z),
        );
    }
    let reach = 2.0 * (low.distance(high) + radius);
    let around = [low, high].map(|point| {
        [[reach; 3], [-reach; 3]]
            .map(|[x, y, z]| Point3::new(point.x + x, point.y + y, point.z + z))
    });
    let mut corners = around.as_flattened().to_vec();
    if let SweepKind::Swept { direction } = &sweep.kind {
        corners.push(low.translated(*direction.as_raw(), -reach));
        corners.push(high.translated(*direction.as_raw(), reach));
    }
    let record = "the support of a rolling-ball blend";
    let mut refusal = crate::lane_refusal::LaneRefusals::new();
    let geometry = &profile.carrier().geometry;
    let surface = sweep::solved(ctx, sweep, geometry, &corners, &record, &mut refusal)?;
    Ok(surface.map(|surface| {
        Geometry::Solved(Box::new(SurfaceGeometry::Solved(
            SolvedSurfaceGeometry::Nurbs(surface),
        )))
    }))
}

fn analytic_contact(
    surface: &SolvedSurfaceGeometry,
    centre: Point3,
    across: bool,
) -> Option<Contact> {
    let on_round = |middle: Point3, radius: f64| {
        let normal = centre.vector_from(middle).unit()?;
        Some(Contact {
            point: middle.translated(normal, radius),
            normal,
            at: None,
        })
    };
    match surface {
        SolvedSurfaceGeometry::Plane(plane) => {
            let normal = *plane.frame().axis().as_raw();
            let height = centre.vector_from(plane.origin().get()).dot(normal);
            Some(Contact {
                point: centre.translated(normal, -height),
                normal,
                at: None,
            })
        }
        SolvedSurfaceGeometry::Cylinder(cylinder) => {
            let origin = cylinder.origin().get();
            let axis = *cylinder.frame().axis().as_raw();
            on_round(
                origin.translated(axis, centre.vector_from(origin).dot(axis)),
                cylinder.radius().get(),
            )
        }
        SolvedSurfaceGeometry::Cone(cone) if cone.ratio().get() == 1.0 => {
            let origin = cone.origin().get();
            let axis = *cone.frame().axis().as_raw();
            let height = centre.vector_from(origin).dot(axis);
            let radial = centre.vector_from(origin.translated(axis, height));
            let outward = radial.unit()?;
            let (sin, cos) = cone.half_angle().get().sin_cos();
            // The nearest point of the ruling in the half plane of the centre.
            let along = (radial.norm() - cone.radius().get()) * sin + height * cos;
            let ring = cone.radius().get() + along * sin;
            (ring > 0.0).then(|| Contact {
                point: origin
                    .translated(axis, along * cos)
                    .translated(outward, ring),
                normal: outward.scale(cos) + axis.scale(-sin),
                at: None,
            })
        }
        SolvedSurfaceGeometry::Sphere(sphere) => {
            on_round(sphere.center().get(), sphere.radius().get().abs())
        }
        SolvedSurfaceGeometry::Torus(torus) => {
            let middle = torus.center().get();
            let axis = *torus.frame().axis().as_raw();
            let offset = centre.vector_from(middle);
            let radial = offset + axis.scale(-offset.dot(axis));
            let side = if across { -1.0 } else { 1.0 };
            on_round(
                middle.translated(radial.unit()?, side * torus.major_radius().get()),
                torus.minor_radius().get().abs(),
            )
        }
        _ => None,
    }
}

/// The nearest point of a B-spline surface: Newton steps from the last contact, or from the result
/// of a search when they do not end in a minimum.
fn bspline_contact(
    ctx: &DecodeContext<'_>,
    geometry: &SurfaceGeometry,
    centre: Point3,
    seed: &Cell<Option<Point2>>,
) -> Result<Option<Contact>, CodecError> {
    let SurfaceGeometry::Solved(SolvedSurfaceGeometry::Nurbs(surface)) = geometry else {
        return Ok(None);
    };
    let mut found = None;
    if let Some(last) = seed.get() {
        found = normal_foot(ctx, surface, centre, last)?.filter(|foot| foot.minimum);
    }
    if found.is_none() {
        let start =
            evaluation::nurbs_surface_parameter_near_point(ctx, surface, centre, seed.get())?;
        if let Some(start) = start {
            found = normal_foot(ctx, surface, centre, start.get())?;
        }
    }
    let Some(foot) = found else {
        return Ok(None);
    };
    seed.set(Some(foot.at));
    Ok(foot.normal.unit().map(|normal| Contact {
        point: foot.point,
        normal,
        at: Some(foot.at),
    }))
}

struct Foot {
    at: Point2,
    point: Point3,
    normal: Vector3,
    /// The steps converged, and the distance has a minimum here.
    minimum: bool,
}

/// Newton steps on the condition that the line to `centre` is normal to the surface.
fn normal_foot(
    ctx: &DecodeContext<'_>,
    surface: &NurbsSurface,
    centre: Point3,
    start: Point2,
) -> Result<Option<Foot>, CodecError> {
    let mut at = start;
    let mut best: Option<Foot> = None;
    for _ in 0..MAX_NEWTON_STEPS {
        let Some(partials) = surface_jet::second_partials(ctx, surface, at.u, at.v)? else {
            break;
        };
        let nearer = best.as_ref().is_none_or(|best| {
            partials.point.distance(centre) <= best.point.distance(centre) + CONVERGED_MM
        });
        if nearer {
            best = Some(Foot {
                at,
                point: partials.point,
                normal: partials.du.cross(partials.dv),
                minimum: false,
            });
        }
        let gap = partials.point.vector_from(centre);
        let residual = [gap.dot(partials.du), gap.dot(partials.dv)];
        let uu = partials.du.dot(partials.du) + gap.dot(partials.duu);
        let uv = partials.du.dot(partials.dv) + gap.dot(partials.duv);
        let vv = partials.dv.dot(partials.dv) + gap.dot(partials.dvv);
        let determinant = uu * vv - uv * uv;
        if determinant.abs() <= f64::EPSILON * uu.abs() * vv.abs() {
            break;
        }
        let du = (uv * residual[1] - vv * residual[0]) / determinant;
        let dv = (uv * residual[0] - uu * residual[1]) / determinant;
        let next = Point2::new(at.u + du, at.v + dv);
        if !next.u.is_finite() || !next.v.is_finite() {
            break;
        }
        let moved = (partials.du.scale(du) + partials.dv.scale(dv)).norm();
        if next == at || moved <= 0.1 * CONVERGED_MM {
            if let Some(best) = best.as_mut().filter(|_| nearer) {
                best.minimum = uu > 0.0 && determinant > 0.0;
            }
            break;
        }
        at = next;
    }
    Ok(best)
}

/// Whether the points of a spine are those of its record, whatever part of it is asked for.
fn stored_spine(carriers: &CarrierIndex, attr: u16) -> bool {
    carriers.curve(attr).is_some_and(|curve| {
        matches!(
            curve.carrier().geometry,
            CurveGeometry::Solved(SolvedCurveGeometry::Nurbs(_))
        )
    })
}

/// Points of a spine: the chart of an intersection curve, or two points of an analytic curve next
/// to `near`.
fn spine_points(
    ctx: &DecodeContext<'_>,
    carriers: &CarrierIndex,
    attr: u16,
    near: Point3,
) -> Result<Option<Vec<Point3>>, CodecError> {
    let Some(CurveGeometry::Solved(spine)) =
        carriers.curve(attr).map(|curve| &curve.carrier().geometry)
    else {
        return Ok(None);
    };
    let mut points = Vec::new();
    let (centre, frame, radii) = match spine {
        SolvedCurveGeometry::Nurbs(spine) => {
            let steps = if spine.degree() == 1 {
                1
            } else {
                SPINE_STEPS.len()
            };
            let Some(most) = spine
                .pole_count()
                .checked_mul(steps)
                .filter(|most| *most <= MAX_STATIONS)
            else {
                return Ok(None);
            };
            points = ctx.collection_vec(most, WORK)?;
            let mut push = |point: Point3| {
                let last: Option<&Point3> = points.last();
                if last.is_none_or(|last| last.distance(point) > AGREEMENT_MM) {
                    points.push(point);
                }
            };
            if spine.degree() == 1 {
                for pole in spine.control_points() {
                    push(pole.get());
                }
            } else {
                let knots = spine.knots().as_slice();
                let inner = usize::try_from(spine.degree())
                    .ok()
                    .and_then(|degree| knots.get(degree..=spine.pole_count()));
                for span in inner.unwrap_or_default().windows(2) {
                    for ahead in SPINE_STEPS {
                        let at = span[0] * (1.0 - ahead) + span[1] * ahead;
                        let Some(point) = evaluation::nurbs_curve_point(ctx, spine, at)? else {
                            return Ok(None);
                        };
                        push(point.get());
                    }
                }
            }
            return Ok((points.len() > 1).then_some(points));
        }
        SolvedCurveGeometry::Line(line) => {
            let origin = line.origin().get();
            let direction = *line.direction().as_raw();
            let foot = origin.translated(direction, near.vector_from(origin).dot(direction));
            ctx.reserve_vec(&mut points, 2, WORK)?;
            points.extend([foot, foot.translated(direction, 0.1)]);
            return Ok(Some(points));
        }
        SolvedCurveGeometry::Circle(circle) => {
            let radius = circle.radius().get();
            (circle.center().get(), circle.frame(), [radius, radius])
        }
        SolvedCurveGeometry::Ellipse(ellipse) => (
            ellipse.center().get(),
            ellipse.frame(),
            [ellipse.major_radius().get(), ellipse.minor_radius().get()],
        ),
        _ => return Ok(None),
    };
    let first = *frame.reference().as_raw();
    let second = frame.axis().as_raw().cross(first);
    let offset = near.vector_from(centre);
    let angle = (offset.dot(second) / radii[1]).atan2(offset.dot(first) / radii[0]);
    let point = |angle: f64| {
        centre
            .translated(first, radii[0] * angle.cos())
            .translated(second, radii[1] * angle.sin())
    };
    ctx.reserve_vec(&mut points, 2, WORK)?;
    points.extend([point(angle), point(angle + 0.01)]);
    Ok(Some(points))
}

/// Solve three equations `row . x = value`.
fn solve(rows: [Vector3; 3], values: [f64; 3]) -> Option<Vector3> {
    let [a, b, c] = rows;
    let determinant = a.dot(b.cross(c));
    (determinant.abs() > MIN_DETERMINANT).then(|| {
        (b.cross(c).scale(values[0]) + c.cross(a).scale(values[1]) + a.cross(b).scale(values[2]))
            .scale(determinant.recip())
    })
}

impl<'a> RollingBall<'a> {
    /// The exact ball centres of `blend` at the points of its stored spine, when the ball touches
    /// both supports at each of them. Of an analytic spine only the part next to `near` is taken;
    /// [`Self::cover`] and [`Self::nearest`] follow the spine from there.
    fn resolve(
        ctx: &DecodeContext<'_>,
        carriers: &'a CarrierIndex,
        blend: &BlendCarrier,
        near: Point3,
        bounds: Bounds,
    ) -> Result<Option<Self>, CodecError> {
        let supports = blend.supports.map(|support| match support {
            BlendSupportRef::Surface(attr) | BlendSupportRef::Pair(attr) => attr,
        });
        let radius = blend.signed_radius.abs();
        Self::on_spine(ctx, carriers, supports, blend.spine, radius, near, bounds)
    }

    fn on_spine(
        ctx: &DecodeContext<'_>,
        carriers: &'a CarrierIndex,
        supports: [u16; 2],
        spine: u16,
        radius: f64,
        near: Point3,
        bounds: Bounds,
    ) -> Result<Option<Self>, CodecError> {
        let Some(mut points) = spine_points(ctx, carriers, spine, near)? else {
            return Ok(None);
        };
        if bounds.reach == Reach::Near {
            let nearest = (0..points.len())
                .min_by(|left, right| {
                    points[*left]
                        .distance(near)
                        .total_cmp(&points[*right].distance(near))
                })
                .unwrap_or(0);
            points.truncate(nearest + NEAR_POINTS + 1);
            if let Some(first) = nearest.checked_sub(NEAR_POINTS) {
                points.drain(..first);
            }
        }
        let side = |attr| Support::resolve(ctx, carriers, attr, &points, radius, bounds);
        let (Some(first), Some(second)) = (side(supports[0])?, side(supports[1])?) else {
            return Ok(None);
        };
        let closed =
            points.len() > 3 && points[0].distance(points[points.len() - 1]) <= AGREEMENT_MM;
        let mut ball = Self {
            radius,
            supports: [first, second],
            stations: Vec::new(),
            closed,
            floor: bounds.floor,
        };
        for index in 0..points.len() {
            let from = index
                .checked_sub(1)
                .map_or(points[0], |before| points[before]);
            let to = points[(index + 1).min(points.len() - 1)];
            let Some(along) = to.vector_from(from).unit() else {
                return Ok(None);
            };
            let at_end = !closed && (index == 0 || index + 1 == points.len());
            let station = match ball.station(ctx, points[index], along)? {
                None if at_end => ball.runout(ctx, points[index], along)?,
                station => station,
            };
            let Some(station) = station else {
                return Ok(None);
            };
            if station.centre.distance(points[index]) > AGREEMENT_MM {
                return Ok(None);
            }
            ctx.push_vec(&mut ball.stations, station, WORK)?;
        }
        if closed {
            // The same section, to the last bit, at both ends.
            let last = ball.stations.len() - 1;
            ball.stations[last] = ball.stations[0];
        }
        ball.align_ends();
        Ok(Some(ball))
    }

    /// The end of a blend whose supports are tangent there: its cross-section is one point.
    fn runout(
        &self,
        ctx: &DecodeContext<'_>,
        centre: Point3,
        along: Vector3,
    ) -> Result<Option<Station>, CodecError> {
        let (Some(first), Some(second)) = (
            self.supports[0].contact(ctx, centre)?,
            self.supports[1].contact(ctx, centre)?,
        ) else {
            return Ok(None);
        };
        let touches = [first, second].iter().all(|contact| {
            (contact.point.distance(centre) - self.radius).abs() <= FIT_TOLERANCE_MM
        });
        // One point, which each support has at a place of its own.
        let beside = Contact {
            at: second.at,
            ..first
        };
        Ok(
            (touches && first.point.distance(second.point) <= AGREEMENT_MM).then_some(Station {
                centre,
                contact: [first, beside],
                direction: along,
            }),
        )
    }

    /// Give a run-out the direction of the station beside it.
    fn align_ends(&mut self) {
        let last = self.stations.len() - 1;
        if last < 2 {
            return;
        }
        for (end, inner) in [(0, 1), (last, last - 1)] {
            let beside = self.stations[inner].direction;
            let station = &mut self.stations[end];
            if station.runs_out() && station.direction.dot(beside) < 0.0 {
                station.direction = station.direction.scale(-1.0);
            }
        }
    }

    /// The ball centre in the plane through `start` across `along`.
    fn station(
        &self,
        ctx: &DecodeContext<'_>,
        start: Point3,
        along: Vector3,
    ) -> Result<Option<Station>, CodecError> {
        if ctx.work_remaining() <= self.floor {
            return Ok(None);
        }
        let mut centre = start;
        let mut last_step = f64::INFINITY;
        for _ in 0..MAX_NEWTON_STEPS {
            let (Some(first), Some(second)) = (
                self.supports[0].contact(ctx, centre)?,
                self.supports[1].contact(ctx, centre)?,
            ) else {
                return Ok(None);
            };
            let contact = [first, second];
            // The signed heights over the supports. The ball stays on the side it is on.
            let heights =
                contact.map(|contact| centre.vector_from(contact.point).dot(contact.normal));
            let errors = heights.map(|height| self.radius.copysign(height) - height);
            if last_step <= CONVERGED_MM {
                let near = contact.iter().all(|contact| {
                    (contact.point.distance(centre) - self.radius).abs() <= FIT_TOLERANCE_MM
                });
                let turned = self.radius > 0.0 && (heights[0] < 0.0) != (heights[1] < 0.0);
                let across = first.normal.cross(second.normal);
                return Ok(across.unit().filter(|_| near).map(|direction| Station {
                    centre,
                    contact,
                    direction: direction.scale(if turned { -1.0 } else { 1.0 }),
                }));
            }
            let Some(step) = solve(
                [first.normal, second.normal, along],
                [errors[0], errors[1], start.vector_from(centre).dot(along)],
            ) else {
                return Ok(None);
            };
            last_step = step.norm();
            if last_step > self.reach() {
                return Ok(None);
            }
            centre = centre.translated(step, 1.0);
        }
        Ok(None)
    }

    /// The longest step of an iteration.
    fn reach(&self) -> f64 {
        self.radius.max(1.0)
    }

    /// The station whose centre is nearest to `point`, also beyond the ends of the stored spine.
    fn nearest(
        &self,
        ctx: &DecodeContext<'_>,
        point: Point3,
    ) -> Result<Option<Station>, CodecError> {
        ctx.charge_work(u64_from_index(self.stations.len()), WORK)?;
        let near = self.stations.iter().copied().min_by(|left, right| {
            left.centre
                .distance(point)
                .total_cmp(&right.centre.distance(point))
        });
        match near {
            Some(near) => self.follow(ctx, near, point),
            None => Ok(None),
        }
    }

    /// The station whose centre is nearest to `point`, by steps along the spine from `station`.
    fn follow(
        &self,
        ctx: &DecodeContext<'_>,
        mut station: Station,
        point: Point3,
    ) -> Result<Option<Station>, CodecError> {
        for _ in 0..MAX_NEAREST_STEPS {
            if ctx.work_remaining() <= self.floor {
                return Ok(None);
            }
            let along = station.direction;
            let step = point.vector_from(station.centre).dot(along);
            // No other station can be solved next to a run-out.
            let near = if station.runs_out() {
                FIT_TOLERANCE_MM
            } else {
                10.0 * CONVERGED_MM
            };
            if step.abs() <= near {
                return Ok(Some(station));
            }
            let mut step = step.clamp(-STRIDE * self.reach(), STRIDE * self.reach());
            let mut next = None;
            while next.is_none() && step.abs() > near {
                // A long step can leave the spine. The correction of a station is bounded.
                let start = station.centre.translated(along, step);
                for (support, contact) in self.supports.iter().zip(&station.contact) {
                    support.start_from(contact);
                }
                next = match self.station(ctx, start, along)? {
                    None => self.runout(ctx, start, along)?,
                    next => next,
                };
                step *= 0.25;
            }
            let Some(next) = next else {
                return Ok(None);
            };
            station = next;
        }
        Ok(None)
    }

    /// Whether `point` is on the ball envelope, with the station it belongs to.
    fn holds(
        &self,
        ctx: &DecodeContext<'_>,
        point: Point3,
        tolerance: f64,
    ) -> Result<Option<Station>, CodecError> {
        Ok(self
            .nearest(ctx, point)?
            .filter(|station| self.is_at(station, point, tolerance)))
    }

    /// Whether `point` is on the ball of `station`.
    fn is_at(&self, station: &Station, point: Point3, tolerance: f64) -> bool {
        (station.centre.distance(point) - self.radius).abs() <= tolerance
    }

    /// Lengthen the spine so that it covers `points`, which are on the blend.
    fn cover(&mut self, ctx: &DecodeContext<'_>, points: &[Point3]) -> Result<bool, CodecError> {
        for point in points {
            let Some(found) = self.holds(ctx, *point, AGREEMENT_MM)? else {
                return Ok(false);
            };
            if self.closed {
                continue;
            }
            let last = self.stations.len() - 1;
            if last == 0 {
                let ahead = found.centre.vector_from(self.stations[0].centre);
                if ahead.norm() > AGREEMENT_MM {
                    let at = usize::from(ahead.dot(self.stations[0].direction) > 0.0);
                    ctx.reserve_vec(&mut self.stations, 1, WORK)?;
                    self.stations.insert(at, found);
                }
                continue;
            }
            for (end, inner) in [(0, 1), (last, last - 1)] {
                let outward = self.stations[end]
                    .centre
                    .vector_from(self.stations[inner].centre);
                let beyond = found.centre.vector_from(self.stations[end].centre);
                let nearer_end = self.stations[if end == 0 { last } else { 0 }]
                    .centre
                    .distance(found.centre)
                    >= beyond.norm();
                if nearer_end && beyond.dot(outward) > CONVERGED_MM * outward.norm() * 1.0e3 {
                    ctx.reserve_vec(&mut self.stations, 1, WORK)?;
                    self.stations
                        .insert(if end == 0 { 0 } else { last + 1 }, found);
                    break;
                }
            }
        }
        Ok(true)
    }

    fn section(&self, station: &Station) -> Option<Section> {
        let [a, b] = station
            .contact
            .map(|contact| contact.point.vector_from(station.centre));
        let cosine = (a.dot(b) / (self.radius * self.radius)).clamp(-1.0, 1.0);
        let weight = (0.5 * (1.0 + cosine)).sqrt();
        if weight < MIN_WEIGHT {
            return None;
        }
        // The tangents at the two contacts meet here.
        let middle = station.centre.translated(a + b, (1.0 + cosine).recip());
        let row = |point: Point3, weight: f64| {
            [point.x * weight, point.y * weight, point.z * weight, weight]
        };
        Some([
            row(station.contact[0].point, 1.0),
            row(middle, weight),
            row(station.contact[1].point, 1.0),
        ])
    }

    /// The derivative of each pole row by the length along the spine, from the parabola through
    /// three neighbours.
    fn slopes(&self, lengths: &[f64], sections: &[Section]) -> Vec<Section> {
        let count = sections.len();
        let slope = |low: usize, high: usize, pole: usize, lane: usize| {
            (sections[high][pole][lane] - sections[low][pole][lane])
                / (lengths[high] - lengths[low])
        };
        let mut out: Vec<Section> = sections.iter().map(|_| [[0.0; 4]; 3]).collect();
        for (index, row) in out.iter_mut().enumerate() {
            for (pole, lanes) in row.iter_mut().enumerate() {
                for (lane, value) in lanes.iter_mut().enumerate() {
                    *value = if count == 2 {
                        slope(0, 1, pole, lane)
                    } else if index > 0 && index + 1 < count {
                        let before = lengths[index] - lengths[index - 1];
                        let after = lengths[index + 1] - lengths[index];
                        (slope(index - 1, index, pole, lane) * after
                            + slope(index, index + 1, pole, lane) * before)
                            / (before + after)
                    } else if self.closed {
                        let before = lengths[count - 1] - lengths[count - 2];
                        let after = lengths[1] - lengths[0];
                        (slope(count - 2, count - 1, pole, lane) * after
                            + slope(0, 1, pole, lane) * before)
                            / (before + after)
                    } else {
                        let [a, b, c] = if index == 0 {
                            [0, 1, 2]
                        } else {
                            [count - 1, count - 2, count - 3]
                        };
                        let near = lengths[b] - lengths[a];
                        let far = lengths[c] - lengths[a];
                        let one = (sections[b][pole][lane] - sections[a][pole][lane]) / near;
                        let two = (sections[c][pole][lane] - sections[a][pole][lane]) / far;
                        (one * far - two * near) / (far - near)
                    };
                }
            }
        }
        out
    }

    /// Whether the cubic between two sections is on the envelope half way, and the station there.
    fn check_middle(
        &self,
        ctx: &DecodeContext<'_>,
        ends: [(&Section, &Section); 2],
        width: f64,
    ) -> Result<Option<(bool, Station)>, CodecError> {
        let mut middle = [[0.0; 4]; 3];
        for (pole, lanes) in middle.iter_mut().enumerate() {
            for (lane, value) in lanes.iter_mut().enumerate() {
                let [(low, low_slope), (high, high_slope)] = ends;
                *value = 0.5 * (low[pole][lane] + high[pole][lane])
                    + 0.125 * width * (low_slope[pole][lane] - high_slope[pole][lane]);
            }
        }
        let point = |weights: [f64; 3]| {
            let sum = |lane: usize| {
                (0..3)
                    .map(|pole| weights[pole] * middle[pole][lane])
                    .sum::<f64>()
            };
            let weight = sum(3);
            Point3::new(sum(0) / weight, sum(1) / weight, sum(2) / weight)
        };
        let across = [
            point([1.0, 0.0, 0.0]),
            point([0.25, 0.5, 0.25]),
            point([0.0, 0.0, 1.0]),
        ];
        let Some(station) = self.nearest(ctx, across[1])? else {
            return Ok(None);
        };
        // The first point that is off decides.
        if !self.is_at(&station, across[1], FIT_TOLERANCE_MM) {
            return Ok(Some((false, station)));
        }
        let contacts = station.contact.iter().zip([across[0], across[2]]);
        for (support, (contact, point)) in self.supports.iter().zip(contacts) {
            support.start_from(contact);
            let foot = support.contact(ctx, point)?;
            if foot.is_none_or(|foot| foot.point.distance(point) > FIT_TOLERANCE_MM) {
                return Ok(Some((false, station)));
            }
            let beside = self.follow(ctx, station, point)?;
            if beside.is_none_or(|beside| !self.is_at(&beside, point, FIT_TOLERANCE_MM)) {
                return Ok(Some((false, station)));
            }
        }
        Ok(Some((true, station)))
    }

    /// The B-spline surface of the blend. Its first parameter is the length along the spine and
    /// its second runs from the first support to the second. `boundary` holds points of the face
    /// that lies on it; no surface results when one of them is not on the envelope.
    ///
    /// The flag states whether the surface normal points away from the ball centre.
    pub(super) fn surface(
        &mut self,
        ctx: &DecodeContext<'_>,
        boundary: &[Point3],
    ) -> Result<Option<(NurbsSurface, bool)>, CodecError> {
        if !self.cover(ctx, boundary)? {
            return Ok(None);
        }
        if self.stations.len() < 2 {
            return Ok(None);
        }
        // Whether the span that ends at a station is known to be on the envelope.
        let mut settled = ctx.collection_vec(self.stations.len(), WORK)?;
        settled.resize(self.stations.len(), false);
        for _ in 0..MAX_ROUNDS {
            let count = self.stations.len();
            let mut sections = ctx.collection_vec(count, WORK)?;
            let mut lengths = ctx.collection_vec(count, WORK)?;
            let mut length = 0.0;
            for (index, station) in self.stations.iter().enumerate() {
                let Some(section) = self.section(station) else {
                    return Ok(None);
                };
                sections.push(section);
                if index > 0 {
                    length += station.centre.distance(self.stations[index - 1].centre);
                }
                lengths.push(length);
            }
            if lengths
                .windows(2)
                .any(|pair| pair[1] - pair[0] <= AGREEMENT_MM * 0.01)
            {
                return Ok(None);
            }
            let slopes = self.slopes(&lengths, &sections);
            let mut added = Vec::new();
            for index in 1..count {
                if settled[index] {
                    continue;
                }
                let Some((close, station)) = self.check_middle(
                    ctx,
                    [
                        (&sections[index - 1], &slopes[index - 1]),
                        (&sections[index], &slopes[index]),
                    ],
                    lengths[index] - lengths[index - 1],
                )?
                else {
                    return Ok(None);
                };
                settled[index] = close;
                if !close {
                    ctx.push_vec(&mut added, (index, station), WORK)?;
                }
            }
            if added.is_empty() {
                let outward = self.stations[1]
                    .centre
                    .vector_from(self.stations[0].centre)
                    .dot(self.stations[0].direction)
                    < 0.0;
                return Ok(surface_of(ctx, &lengths, &sections, &slopes)?
                    .map(|surface| (surface, outward)));
            }
            if count + added.len() > MAX_STATIONS {
                return Ok(None);
            }
            ctx.reserve_vec(&mut self.stations, added.len(), WORK)?;
            ctx.reserve_vec(&mut settled, added.len(), WORK)?;
            for (index, station) in added.into_iter().rev() {
                // The slopes at the ends of the two spans beside this one change with it.
                for beside in [index - 1, index + 1] {
                    if let Some(span) = settled.get_mut(beside) {
                        *span = false;
                    }
                }
                self.stations.insert(index, station);
                settled.insert(index, false);
            }
            if self.closed {
                let last = settled.len() - 1;
                let both = settled[1] && settled[last];
                (settled[1], settled[last]) = (both, both);
            }
        }
        Ok(None)
    }
}

/// The arc of the blend `attr` between two of its points at one place of the spine, each with its
/// curve parameter.
pub(super) fn cross_section(
    ctx: &DecodeContext<'_>,
    carriers: &CarrierIndex,
    attr: u16,
    bounds: [(Point3, f64); 2],
) -> Result<Option<NurbsCurve>, CodecError> {
    let Some(blend) = carriers.blend(attr) else {
        return Ok(None);
    };
    let [mut low, mut high] = bounds;
    if low.1 > high.1 {
        std::mem::swap(&mut low, &mut high);
    }
    let found = within_work(ctx, carriers, Reach::Near, |bounds| {
        let ball = RollingBall::resolve(ctx, carriers, blend, low.0, bounds)?;
        match ball {
            Some(ball) => ball.holds(ctx, low.0, AGREEMENT_MM),
            None => Ok(None),
        }
    })?;
    let Some(station) = found else {
        return Ok(None);
    };
    let radius = blend.signed_radius.abs();
    let [a, b] = [low.0, high.0].map(|point| point.vector_from(station.centre));
    let across = b.dot(station.direction).abs() <= AGREEMENT_MM;
    let cosine = a.dot(b) / (a.norm() * b.norm());
    let weight = (0.5 * (1.0 + cosine)).sqrt();
    if !across
        || (b.norm() - radius).abs() > AGREEMENT_MM
        || !(MIN_WEIGHT..=MAX_WEIGHT).contains(&weight)
    {
        return Ok(None);
    }
    let middle = station.centre.translated(a + b, (1.0 + cosine).recip());
    Ok(NurbsCurve::from_lanes(
        ctx,
        2,
        vec![low.1, low.1, low.1, high.1, high.1, high.1],
        vec![low.0, middle, high.0],
        Some(vec![1.0, weight, 1.0]),
        false,
    )?
    .ok())
}

/// The surface that is cubic along the spine, with a double knot at each station, and a rational
/// quadratic across it.
fn surface_of(
    ctx: &DecodeContext<'_>,
    lengths: &[f64],
    sections: &[Section],
    slopes: &[Section],
) -> Result<Option<NurbsSurface>, CodecError> {
    let last = sections.len() - 1;
    let mut rows = ctx.collection_vec(2 * sections.len(), WORK)?;
    let step = |index: usize, width: f64| {
        let mut row = sections[index];
        for (lanes, slope) in row.iter_mut().zip(&slopes[index]) {
            for (value, slope) in lanes.iter_mut().zip(slope) {
                *value += slope * width / 3.0;
            }
        }
        row
    };
    rows.push(sections[0]);
    for index in 0..last {
        let width = lengths[index + 1] - lengths[index];
        rows.push(step(index, width));
        rows.push(step(index + 1, -width));
    }
    rows.push(sections[last]);
    let mut knots = ctx.collection_vec(rows.len() + 4, WORK)?;
    knots.extend([lengths[0]; 4]);
    for length in &lengths[1..last] {
        knots.extend([*length; 2]);
    }
    knots.extend([lengths[last]; 4]);
    let mut poles = ctx.collection_vec(rows.len(), WORK)?;
    let mut weights = ctx.collection_vec(rows.len(), WORK)?;
    for row in &rows {
        if row.iter().any(|pole| pole[3] <= 0.0) {
            return Ok(None);
        }
        poles.push(
            row.iter()
                .map(|[x, y, z, w]| Point3::new(x / w, y / w, z / w))
                .collect(),
        );
        weights.push(row.iter().map(|pole| pole[3]).collect());
    }
    Ok(NurbsSurface::from_lanes(
        ctx,
        NurbsSurfaceAxis::new(3, knots, false),
        NurbsSurfaceAxis::new(2, vec![0.0, 0.0, 0.0, 1.0, 1.0, 1.0], false),
        NurbsSurfaceLanes::new(poles, Some(weights)),
        false,
    )?
    .ok())
}

#[cfg(test)]
mod tests;
