// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A single output allocation. The caller supplies fields in stable ID order.

use crate::{Fields, FORMAT};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Selection<'a> {
    #[default]
    All,
    Only(&'a [u32]),
}

impl Selection<'_> {
    pub fn includes(self, id: u32) -> bool {
        match self {
            Self::All => true,
            Self::Only(ids) => ids.contains(&id),
        }
    }
}

/// Row header plus a fixed-width generation field.
pub const IMAGE_HEADER_BYTES: usize = 8 + 8 + 4;

pub const fn field_size(value: Option<&[u8]>) -> usize {
    8 + match value {
        Some(bytes) => bytes.len(),
        None => 0,
    }
}

pub struct Encoder {
    output: Vec<u8>,
    last: u32,
    count: u32,
}

impl Encoder {
    pub fn with_capacity(bytes: usize) -> Self {
        let mut output = Vec::with_capacity(bytes.max(8));
        output.extend_from_slice(&FORMAT);
        output.extend_from_slice(&[0; 4]);
        Self {
            output,
            last: 0,
            count: 0,
        }
    }

    pub fn push(&mut self, id: u32, value: Option<&[u8]>) -> Option<()> {
        if id <= self.last || value.is_some_and(|v| v.len() >= 1 << 29) {
            return None;
        }
        let tag = value.map_or(0, |v| v.len() as u32 + 1);
        self.output.extend_from_slice(&id.to_be_bytes());
        self.output.extend_from_slice(&tag.to_be_bytes());
        self.output.extend_from_slice(value.unwrap_or_default());
        self.count += 1;
        self.last = id;
        Some(())
    }

    pub fn finish_image(mut self, generation: u32) -> Option<Vec<u8>> {
        self.push(crate::Layout::GENERATION, Some(&generation.to_le_bytes()))?;
        Some(self.finish())
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.output[4..8].copy_from_slice(&self.count.to_be_bytes());
        self.output
    }
}

impl<'a> Fields<'a> {
    /// Outer None signals malformed input. A field with no payload is NULL.
    pub fn next_value(&mut self) -> Option<Option<(u32, Option<&'a [u8]>)>> {
        Some(
            self.next()?
                .map(|(id, field)| (id, (field[4..8] != [0; 4]).then_some(&field[8..]))),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_fields_preserve_null_empty_and_absent() {
        let mut row = Encoder::with_capacity(32);
        row.push(1, None).unwrap();
        assert_eq!(row.push(1, Some(b"duplicate")), None);
        row.push(3, Some(b"")).unwrap();
        row.push(u32::MAX, Some(b"v")).unwrap();
        let bytes = row.finish();
        let mut fields = Fields::new(&bytes).unwrap();
        assert_eq!(fields.next_value(), Some(Some((1, None))));
        assert_eq!(fields.next_value(), Some(Some((3, Some(&b""[..])))));
        assert_eq!(fields.next_value(), Some(Some((u32::MAX, Some(&b"v"[..])))));
        assert_eq!(fields.next_value(), Some(None));
        assert!(!Selection::Only(&[]).includes(1));
        assert!(Selection::All.includes(1));
        assert!(!crate::valid_delta(&bytes[..bytes.len() - 1]));
    }
}
