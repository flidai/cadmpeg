// SPDX-License-Identifier: Apache-2.0
use cadmpeg_ir::geometry::nurbs::{NurbsSurface, NurbsSurfaceAxis, NurbsSurfaceLanes};
use cadmpeg_ir::math::{Point3, Vector3};
use cadmpeg_test_support::service_decode_context;

use super::{second_partials, MAX_SUPPORT};

/// A cubic by quadratic surface, some metres from the origin, with a double knot along `u`.
fn surface(rational: bool, periodic: bool) -> NurbsSurface {
    let ctx = service_decode_context();
    let u_knots = if periodic {
        (0..11).map(f64::from).collect::<Vec<_>>()
    } else {
        vec![0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 2.5, 4.0, 4.0, 4.0, 4.0]
    };
    let v_knots = vec![-1.0, -1.0, -1.0, 0.5, 2.0, 2.0, 2.0];
    let wave = |index: f64| (1.7 * index).sin();
    let rows = |value: &dyn Fn(f64, f64) -> f64| -> Vec<Vec<f64>> {
        (0..7)
            .map(|u| {
                // The last three poles of a periodic direction are its first three.
                let u = f64::from(if periodic { u % 4 } else { u });
                (0..4).map(|v| value(u, f64::from(v))).collect()
            })
            .collect()
    };
    let [x, y, z] = [
        rows(&|u, v| 4000.0 + 10.0 * u + wave(v)),
        rows(&|u, v| -2500.0 + 7.0 * v + 3.0 * wave(u)),
        rows(&|u, v| 5.0 * wave(u + 3.0 * v)),
    ];
    let poles = (0..7)
        .map(|u| {
            (0..4)
                .map(|v| Point3::new(x[u][v], y[u][v], z[u][v]))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let weights = rational.then(|| rows(&|u, v| 1.0 + 0.4 * wave(2.0 * u + v)));
    NurbsSurface::from_lanes(
        &ctx,
        NurbsSurfaceAxis::new(3, u_knots, periodic),
        NurbsSurfaceAxis::new(2, v_knots, false),
        NurbsSurfaceLanes::new(poles, weights),
        false,
    )
    .expect("resources")
    .expect("surface")
}

#[test]
fn the_partials_are_those_of_the_exact_evaluator() {
    let ctx = service_decode_context();
    for (rational, periodic) in [(false, false), (true, false), (false, true), (true, true)] {
        let surface = surface(rational, periodic);
        // Knots, places between them, and places beyond both ends.
        for u in [-0.3, 0.0, 0.4, 1.0, 1.9, 2.5, 3.0, 3.99, 4.0, 4.2, 7.0, 8.1] {
            for v in [-1.2, -1.0, 0.1, 0.5, 1.3, 2.0, 2.1] {
                let exact = cadmpeg_ir::eval::nurbs_surface_second_partials(&ctx, &surface, u, v)
                    .expect("exact partials")
                    .into_raw();
                let fast = second_partials(&ctx, &surface, u, v)
                    .expect("resources")
                    .expect("partials");
                let size = 1.0 + exact.point.distance(Point3::new(4000.0, -2500.0, 0.0));
                assert!(
                    fast.point.distance(exact.point) <= 1.0e-11 * size,
                    "{u} {v}"
                );
                for (fast, exact) in [
                    (fast.du, exact.du),
                    (fast.dv, exact.dv),
                    (fast.duu, exact.duu),
                    (fast.duv, exact.duv),
                    (fast.dvv, exact.dvv),
                ] {
                    let gap: Vector3 = fast + exact.scale(-1.0);
                    assert!(
                        gap.norm() <= 1.0e-10 * (size + exact.norm()),
                        "{rational} {periodic} {u} {v}: {fast:?} {exact:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_place_without_a_finite_value_has_no_partials() {
    let ctx = service_decode_context();
    let surface = surface(false, false);
    for (u, v) in [(f64::NAN, 0.0), (0.0, f64::INFINITY), (1.0e200, 0.0)] {
        assert!(second_partials(&ctx, &surface, u, v)
            .expect("resources")
            .is_none());
    }
    let knots = vec![1.0; 2 * (MAX_SUPPORT + 1)];
    assert!(super::basis(&knots, 16, MAX_SUPPORT + 1, false, 0.5).is_none());
}

/// Pseudo-random numbers that are the same in every run.
struct Numbers(u64);

impl Numbers {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        f64::from(u32::try_from(self.0 >> 32).expect("half of the bits")) / f64::from(u32::MAX)
    }

    fn below(&mut self, count: u32) -> u32 {
        let scaled = self.next() * f64::from(count);
        (0..count)
            .rfind(|value| f64::from(*value) <= scaled)
            .expect("zero is not above the number")
    }

    /// Knots with ends of any multiplicity, inner knots that repeat, and very short spans.
    fn knots(&mut self, degree: u32, count: u32) -> Vec<f64> {
        let clamped = self.below(3) > 0;
        let mut at = 100.0 * (self.next() - 0.5);
        let mut knots = vec![at];
        for index in 1..=count + degree {
            let at_end = index <= degree || index > count;
            at += match self.below(6) {
                _ if clamped && at_end => 0.0,
                0 | 1 => 0.0,
                2 => 1.0e-9 * self.next(),
                _ => self.next(),
            };
            knots.push(at);
        }
        knots
    }
}

/// The exact evaluator has no value at the start of a domain whose first knot is there more than
/// `degree + 1` times: it takes the span of no width. Here the next span has the value.
#[test]
fn random_and_degenerate_knots_give_the_values_of_the_exact_evaluator() {
    let ctx = service_decode_context();
    let mut numbers = Numbers(0x9e37_79b9_7f4a_7c15);
    let mut compared = 0;
    for _ in 0..150 {
        let degrees = [1 + numbers.below(15), 1 + numbers.below(5)];
        let counts = degrees.map(|degree| degree + 1 + numbers.below(6));
        let knots = [0, 1].map(|axis| numbers.knots(degrees[axis], counts[axis]));
        let far = 10.0_f64.powf(5.0 * numbers.next());
        let rational = numbers.below(2) == 0;
        let periodic = numbers.below(4) == 0;
        let mut grid = |value: &dyn Fn(f64) -> f64| -> Vec<Vec<f64>> {
            (0..counts[0])
                .map(|_| (0..counts[1]).map(|_| value(numbers.next())).collect())
                .collect()
        };
        let lanes = [(); 3].map(|()| grid(&|at| far + 100.0 * at));
        let weights = rational.then(|| grid(&|at| 0.2 + at));
        let poles = lanes[0].iter().zip(&lanes[1]).zip(&lanes[2]);
        let poles = poles.map(|((xs, ys), zs)| {
            let row = xs.iter().zip(ys).zip(zs);
            row.map(|((x, y), z)| Point3::new(*x, *y, *z)).collect()
        });
        let surface = NurbsSurface::from_lanes(
            &ctx,
            NurbsSurfaceAxis::new(degrees[0], knots[0].clone(), periodic),
            NurbsSurfaceAxis::new(degrees[1], knots[1].clone(), false),
            NurbsSurfaceLanes::new(poles.collect(), weights),
            false,
        )
        .expect("resources")
        .expect("surface");
        let domains = [0, 1].map(|axis| {
            let degree = usize::try_from(degrees[axis]).expect("degree");
            let knots = &knots[axis];
            &knots[degree..knots.len() - degree]
        });
        for _ in 0..6 {
            let [u, v] = domains.map(|knots| {
                let (low, high) = (knots[0], knots[knots.len() - 1]);
                match numbers.below(3) {
                    0 => knots[usize::try_from(numbers.below(3)).expect("index") % knots.len()],
                    _ => (low + (high - low) * numbers.next()).clamp(low, high),
                }
            });
            let exact = cadmpeg_ir::eval::finite_or_refusal(
                cadmpeg_ir::eval::nurbs_surface_second_partials(&ctx, &surface, u, v),
            )
            .expect("resources");
            let fast = second_partials(&ctx, &surface, u, v).expect("resources");
            let Some(exact) = exact else {
                let at_start = u <= domains[0][0] || v <= domains[1][0];
                assert!(fast.is_none() || at_start, "{knots:?} {u} {v}");
                continue;
            };
            let exact = exact.into_raw();
            let fast = fast.expect("the exact evaluator has a value");
            assert!(
                fast.point.distance(exact.point) <= 1.0e-9,
                "{knots:?} {u} {v}"
            );
            for (fast, exact) in [(fast.du, exact.du), (fast.dv, exact.dv)] {
                let gap: Vector3 = fast + exact.scale(-1.0);
                assert!(
                    gap.norm() <= 1.0e-6 * (1.0 + exact.norm()),
                    "{knots:?} {u} {v}"
                );
            }
            compared += 1;
        }
    }
    assert!(compared > 400, "{compared}");
}
