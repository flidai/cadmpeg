// SPDX-License-Identifier: Apache-2.0
use cadmpeg_ir::features::FinitePoint3;
use cadmpeg_ir::math::Point3;
use cadmpeg_ir::tessellation::TessellationId;
use cadmpeg_ir::tessellation::{Tessellation, TessellationMesh};
use cadmpeg_test_support::service_decode_context;

/// One table per face of a cube with this low corner and edge length, facing outward, or inward
/// for a cavity.
pub(crate) fn cube(low: f64, edge: f64, inward: bool) -> Vec<Tessellation> {
    let corner = |index: usize| {
        let lane = |bit: usize| low + if index >> bit & 1 == 1 { edge } else { 0.0 };
        FinitePoint3::new(Point3::new(lane(0), lane(1), lane(2))).expect("finite corner")
    };
    let faces = [
        [0, 2, 3, 1],
        [4, 5, 7, 6],
        [0, 1, 5, 4],
        [2, 6, 7, 3],
        [0, 4, 6, 2],
        [1, 3, 7, 5],
    ];
    faces
        .iter()
        .enumerate()
        .map(|(index, face)| {
            let triangles = if inward {
                vec![[0, 2, 1], [0, 3, 2]]
            } else {
                vec![[0, 1, 2], [0, 2, 3]]
            };
            let mesh = TessellationMesh::List {
                vertices: face.map(corner).to_vec(),
                triangles,
            };
            let id = TessellationId::mint(format!("test:mesh:tessellation#{low}-{index}"))
                .expect("tessellation identity");
            Tessellation::from_parts(id, mesh, Vec::new()).expect("cube face mesh")
        })
        .collect()
}

fn count(meshes: &[Tessellation]) -> usize {
    super::closed_components(&service_decode_context(), meshes).expect("bounded count")
}

#[test]
fn separate_closed_meshes_are_separate_bodies() {
    let mut meshes = cube(0.0, 10.0, false);
    assert_eq!(count(&meshes), 1);
    meshes.extend(cube(20.0, 5.0, false));
    assert_eq!(count(&meshes), 2);
}

#[test]
fn an_open_mesh_and_a_cavity_are_no_bodies() {
    let mut meshes = cube(0.0, 10.0, false);
    meshes.extend(cube(4.0, 1.0, true));
    assert_eq!(count(&meshes), 1);
    let mut open = cube(20.0, 5.0, false);
    open.pop();
    meshes.extend(open);
    assert_eq!(count(&meshes), 1);
}
