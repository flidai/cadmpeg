// SPDX-License-Identifier: Apache-2.0
#![allow(clippy::unwrap_used)]

use std::io::Cursor;

use cadmpeg_ir::codec::{Codec, DecodeOptions};
use cadmpeg_ir::report::Severity;

use crate::loss::SldprtLossCode;
use crate::test_support::container::{make_block, sldprt_with_body};
use crate::test_support::parasolid::triangle_body;
use crate::test_support::tessellation::displayed_bodies_payload;
use crate::SldprtCodec;

/// The offsets of the descriptor tables in `payload`.
fn tables(payload: &[u8]) -> Vec<usize> {
    let first = crate::test_support::tessellation::descriptor(4, 8, 1, &3_u32.to_le_bytes());
    payload
        .windows(first.len())
        .enumerate()
        .filter_map(|(at, bytes)| (bytes == first).then_some(at))
        .collect()
}

fn opened(payload: &[u8]) -> Vec<bool> {
    tables(payload)
        .into_iter()
        .skip(1)
        .map(|table| super::opens_body(payload, table) == Some(true))
        .collect()
}

#[test]
fn a_body_record_is_in_front_of_its_first_face() {
    for extended in [false, true] {
        let payload = displayed_bodies_payload(&[2, 1, 3], extended);
        assert_eq!(opened(&payload), [false, true, true, false, false]);
        assert_eq!(
            opened(&displayed_bodies_payload(&[3], extended)),
            [false; 2]
        );
    }
}

#[test]
fn a_displayed_body_that_the_brep_does_not_hold_is_reported() {
    let missing = |bodies: &[u16]| {
        let mut file = sldprt_with_body(&triangle_body());
        let payload = displayed_bodies_payload(bodies, false);
        file.extend(make_block(0x41, "Contents/DisplayLists", &payload));
        let result = SldprtCodec
            .decode(&mut Cursor::new(file), &DecodeOptions::default())
            .unwrap();
        let losses = &result.report().losses;
        losses
            .iter()
            .filter(|loss| loss.code == SldprtLossCode::TopologyDisplayedBodyMissing.kind())
            .map(|loss| loss.severity)
            .collect::<Vec<_>>()
    };
    assert!(missing(&[4]).is_empty());
    assert_eq!(missing(&[1, 2]), [Severity::Error]);
}
