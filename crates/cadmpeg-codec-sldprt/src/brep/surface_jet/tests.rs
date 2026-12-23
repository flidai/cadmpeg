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
