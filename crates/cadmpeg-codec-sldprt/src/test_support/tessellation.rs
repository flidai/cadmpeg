// SPDX-License-Identifier: Apache-2.0
//! Synthetic display-list tessellation payloads for crate tests.
#![allow(clippy::unwrap_used)]

use super::container::make_block;
use super::container::sldprt_with_body;

/// Build a display-list descriptor header followed by its payload bytes.
pub(crate) fn descriptor(item_size: u32, kind: u32, count: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(item_size.to_le_bytes());
    out.extend(kind.to_le_bytes());
    out.extend(2_u32.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend(data);
    out
}

pub(crate) fn display_list_payload() -> Vec<u8> {
    let mut b = b"uoTempBodyTessData_c".to_vec();
    b.extend_from_slice(&[0u8; 8]);
    b.extend_from_slice(b"uoTempFaceTessData_c");
    b.extend_from_slice(&1u32.to_le_bytes());
    b.extend_from_slice(&1u32.to_le_bytes());
    b.extend(descriptor(4, 8, 1, &3u32.to_le_bytes()));
    let mut positions = Vec::new();
    for value in [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
        positions.extend_from_slice(&value.to_le_bytes());
    }
    b.extend(descriptor(12, 100, 3, &positions));
    b.extend(descriptor(12, 100, 3, &[0u8; 36]));
    b.extend(descriptor(4, 8, 4, &[0; 16]));
    b.extend(descriptor(4, 8, 1, &4u32.to_le_bytes()));
    b.extend(descriptor(1, 8, 4, &[0; 4]));
    b
}

/// Display lists of bodies with these numbers of faces, each one triangle.
pub(crate) fn displayed_bodies_payload(bodies: &[u16], extended: bool) -> Vec<u8> {
    const FACE: u16 = 0x8037;
    let one = display_list_payload();
    let class = b"uoTempFaceTessData_c";
    let start = one
        .windows(class.len())
        .position(|bytes| bytes == class)
        .unwrap()
        + class.len();
    let mut face = one[start..start + 8].to_vec();
    if extended {
        for word in [1_u32, 0, 0, 0x0020_1296, 0, 0, 0, 0] {
            face.extend(word.to_le_bytes());
        }
    }
    face.extend(&one[start + 8..]);
    let mut out = b"uoTempBodyTessData_c".to_vec();
    for (body, faces) in bodies.iter().enumerate() {
        if body > 0 {
            out.extend((FACE - 2).to_le_bytes());
        }
        out.extend(faces.to_le_bytes());
        for index in 0..*faces {
            if body == 0 && index == 0 {
                out.extend(class);
            } else {
                out.extend(FACE.to_le_bytes());
            }
            out.extend(&face);
            // The framed metadata of a face.
            out.extend([0, 0, 1, 0, 0, 0, 0x6a, 0, 0, 0]);
        }
    }
    out
}

pub(crate) fn extended_display_list_payload() -> Vec<u8> {
    let mut payload = display_list_payload();
    let marker = b"uoTempFaceTessData_c";
    let extension = [1_u32, 0, 0, 0x0020_1296, 0, 0, 0, 0]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    let at = payload
        .windows(marker.len())
        .position(|bytes| bytes == marker)
        .expect("face tessellation class")
        + marker.len()
        + 8;
    payload.splice(at..at, extension);
    payload
}

pub(crate) fn sldprt_with_body_and_display_list(body: &[u8]) -> Vec<u8> {
    let mut f = sldprt_with_body(body);
    f.extend(make_block(
        0x41,
        "Contents/DisplayLists",
        &display_list_payload(),
    ));
    f
}
