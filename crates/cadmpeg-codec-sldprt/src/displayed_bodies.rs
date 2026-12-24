// SPDX-License-Identifier: Apache-2.0
//! Bodies that the display lists show and the B-rep does not hold.
//!
//! The display lists of a part tessellate every body of the active configuration, one body record
//! after the other. A body that is stored outside the active partition is not in the B-rep, and the
//! shells that are there do not show that one is absent. The body records do.

use cadmpeg_core::decode::{u64_from_index, DecodeContext, View};
use cadmpeg_core::CodecError;

use crate::layout::display_lists_compact_face_header as compact_face;
use crate::layout::display_lists_extended_face_header as extended_face;
use crate::tessellation::{descriptor_table_offset, DisplayFace};

/// A reference to a class that is already declared has this bit.
const CLASS_REFERENCE: u16 = 0x8000;
/// The face class follows the body class and the first body in the numbering of the archive.
const BODY_BEFORE_FACE: u16 = 2;

/// The number of body records that hold `faces`, which are in the order of `payload`.
pub(crate) fn count(
    ctx: &DecodeContext<'_>,
    payload: &[u8],
    faces: &[DisplayFace],
) -> Result<usize, CodecError> {
    ctx.charge_work(u64_from_index(faces.len()), "count SLDPRT displayed bodies")?;
    let Some((_, others)) = faces.split_first() else {
        return Ok(0);
    };
    // The first face declares its class. Each other one refers to it.
    Ok(1 + others
        .iter()
        .filter(|face| opens_body(payload, face.table.start()) == Some(true))
        .count())
}

/// Whether the face with this descriptor table is the first of a body: a reference to the body
/// class and the number of faces are in front of its own class reference.
fn opens_body(payload: &[u8], table: usize) -> Option<bool> {
    let header = table
        .checked_sub(extended_face::LEN)
        .filter(|header| descriptor_table_offset(payload, *header) == extended_face::LEN)
        .or_else(|| table.checked_sub(compact_face::LEN))?;
    let word = |back: usize| View::u16_le_at(payload, header.checked_sub(back)?);
    let face = word(2)?;
    let body = face.checked_sub(BODY_BEFORE_FACE)?;
    if body & CLASS_REFERENCE == 0 {
        return Some(false);
    }
    let short = word(4)? != 0 && word(6)? == body;
    // A count that does not fit in a word has the word `ffff` in front.
    let long = || Some(word(8)? == u16::MAX && word(10)? == body);
    Some(short || long().unwrap_or(false))
}

#[cfg(test)]
mod tests;
