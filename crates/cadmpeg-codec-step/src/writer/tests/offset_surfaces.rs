// SPDX-License-Identifier: Apache-2.0
//! STEP writer tests for `OFFSET_SURFACE`.

use cadmpeg_ir::examples::unit_cube;
use cadmpeg_ir::geometry::SurfaceGeometry;

use crate::export::write_step;
use crate::{StepSchema, StepWriteOptions};

/// The STEP text of the unit cube with its first surface stated as an offset of a hidden plane,
/// with `v_sense` as its native sense.
fn offset_surface_text(v_sense: Option<i64>) -> String {
    let mut ir = unit_cube().expect("unit cube fixture is admitted");
    let construction = cadmpeg_ir::ids::ProceduralSurfaceId::compose(
        &cadmpeg_ir::identity_namespace!("test", "brep", "offset"),
        1,
    );
    let mut support = ir.model.surfaces[0].clone();
    support.id = cadmpeg_ir::ids::SurfaceId::compose(
        &cadmpeg_ir::identity_namespace!("test", "brep", "support"),
        1,
    );
    ir.model
        .procedural_surfaces
        .push(cadmpeg_ir::geometry::ProceduralSurface::new(
            construction.clone(),
            cadmpeg_ir::geometry::ProceduralSurfaceDefinition::Offset(
                cadmpeg_ir::geometry::surface_payloads::OffsetSurfaceConstruction::legacy(
                    support.id.clone(),
                    cadmpeg_ir::scalar::FiniteReal::new(-1.5).expect("finite distance"),
                    None,
                    v_sense,
                    false,
                    cadmpeg_ir::geometry::LegacyExtensionFlags::Absent {},
                    None,
                ),
            ),
            None,
        ));
    ir.model.surfaces[0].geometry = SurfaceGeometry::Procedural {
        construction,
        cache: None,
    };
    ir.model.surfaces.push(support);
    let mut buf = Vec::new();
    write_step(
        &ir,
        &mut buf,
        StepSchema::Ap214,
        &StepWriteOptions::default(),
    )
    .expect("STEP export");
    String::from_utf8(buf).expect("STEP output is UTF-8")
}

#[test]
fn an_offset_surface_without_native_senses_is_written() {
    let text = offset_surface_text(None);
    assert!(text.contains("OFFSET_SURFACE"));
    assert_eq!(text.matches("ADVANCED_FACE(").count(), 6);
    // STEP cannot state a native parameter sense.
    let text = offset_surface_text(Some(1));
    assert!(!text.contains("OFFSET_SURFACE"));
    assert_eq!(text.matches("ADVANCED_FACE(").count(), 5);
}
