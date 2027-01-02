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
    #[inline]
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

#[derive(Default)]
struct FieldOrder {
    last: u32,
    count: u32,
}

impl FieldOrder {
    #[inline]
    fn next(&mut self, id: u32, length: Option<usize>) -> Option<[u8; 8]> {
        if id <= self.last || length.is_some_and(|n| n >= 1 << 29) {
            return None;
        }
        let tag = length.map_or(0, |n| n as u32 + 1);
        let mut header = [0; 8];
        header[..4].copy_from_slice(&id.to_be_bytes());
        header[4..].copy_from_slice(&tag.to_be_bytes());
        self.count += 1;
        self.last = id;
        Some(header)
    }

    fn finish(self, bytes: &mut [u8]) {
        bytes[..4].copy_from_slice(&FORMAT);
        bytes[4..8].copy_from_slice(&self.count.to_be_bytes());
    }
}

pub struct Encoder {
    output: Vec<u8>,
    fields: FieldOrder,
}

impl Encoder {
    pub fn with_capacity(bytes: usize) -> Self {
        let mut output = Vec::with_capacity(bytes.max(8));
        output.extend_from_slice(&[0; 8]);
        Self {
            output,
            fields: FieldOrder::default(),
        }
    }

    pub fn push(&mut self, id: u32, value: Option<&[u8]>) -> Option<()> {
        let header = self.fields.next(id, value.map(<[u8]>::len))?;
        self.output.extend_from_slice(&header);
        self.output.extend_from_slice(value.unwrap_or_default());
        Some(())
    }

    pub fn finish_image(mut self, generation: u32) -> Option<Vec<u8>> {
        self.push(crate::Layout::GENERATION, Some(&generation.to_le_bytes()))?;
        Some(self.finish())
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.fields.finish(&mut self.output);
        self.output
    }
}

/// Encode a row directly into an exactly sized destination. The caller can
/// fill large fields from storage without first materializing their contents.
pub struct ImageWriter<'a> {
    header: &'a mut [u8],
    remaining: &'a mut [u8],
    fields: FieldOrder,
}

impl<'a> ImageWriter<'a> {
    #[inline]
    pub fn new(bytes: &'a mut [u8]) -> Option<Self> {
        let (header, remaining) = bytes.split_at_mut_checked(8)?;
        Some(Self {
            header,
            remaining,
            fields: FieldOrder::default(),
        })
    }

    /// None encodes SQL NULL, while Some(0) encodes a present empty field.
    #[inline]
    pub fn field(&mut self, id: u32, length: Option<usize>) -> Option<&mut [u8]> {
        let size = 8usize.checked_add(length.unwrap_or_default())?;
        if size > self.remaining.len() {
            return None;
        }
        let header = self.fields.next(id, length)?;
        let (field, rest) = std::mem::take(&mut self.remaining).split_at_mut(size);
        self.remaining = rest;
        field[..8].copy_from_slice(&header);
        Some(&mut field[8..])
    }

    #[inline]
    pub fn push(&mut self, id: u32, value: Option<&[u8]>) -> Option<()> {
        self.field(id, value.map(<[u8]>::len))?
            .copy_from_slice(value.unwrap_or_default());
        Some(())
    }

    #[inline]
    pub fn finish_image(mut self, generation: u32) -> Option<()> {
        self.push(crate::Layout::GENERATION, Some(&generation.to_le_bytes()))?;
        if !self.remaining.is_empty() {
            return None;
        }
        self.fields.finish(self.header);
        Some(())
    }
}

type DecodedField<'a> = (u32, Option<&'a [u8]>);

impl<'a> Fields<'a> {
    /// Outer None signals malformed input, and Some(None) marks the end.
    /// A decoded field with no payload is NULL.
    #[inline]
    pub fn next_value(&mut self) -> Option<Option<DecodedField<'a>>> {
        Some(
            self.next_encoded_field()?
                .map(|(id, field)| (id, (field[4..8] != [0; 4]).then_some(&field[8..]))),
        )
    }
}
