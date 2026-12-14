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

//! Physical types describe stored bytes. SQL names and expressions stay above storage.

use crate::{Fields, Selection};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Kind {
    Bytes = 1,
    Signed64 = 2,
    Utf8 = 3,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Column {
    pub id: u32,
    pub kind: Kind,
    pub nullable: bool,
    pub added: u32,
    pub dropped: Option<u32>,
    /// Physical value for rows that predate this column. None means NULL.
    pub missing: Option<Vec<u8>>,
}

impl Column {
    pub fn present(&self, generation: u32) -> bool {
        self.added <= generation && self.dropped.is_none_or(|end| generation < end)
    }

    fn accepts(&self, value: Option<&[u8]>) -> bool {
        match value {
            None => self.nullable,
            Some(bytes) => match self.kind {
                Kind::Bytes => true,
                Kind::Signed64 => bytes.len() == 8,
                Kind::Utf8 => std::str::from_utf8(bytes).is_ok(),
            },
        }
    }
}

/// The first column is the ordered key. Remaining columns are stored by ID.
/// An incarnation's history is append-only, including closed lifetimes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Layout {
    generation: u32,
    columns: Box<[Column]>,
}

impl Layout {
    pub const GENERATION: u32 = u32::MAX;

    pub fn new(generation: u32, columns: Vec<Column>) -> Option<Self> {
        let key = columns.first()?;
        if key.nullable || key.added != 0 || key.dropped.is_some() {
            return None;
        }
        let mut previous = 0;
        for c in &columns {
            if c.id <= previous
                || c.id == Self::GENERATION
                || c.added > generation
                || c.dropped
                    .is_some_and(|end| end <= c.added || end > generation)
                || (c.added == 0 && c.missing.is_some())
                || (c.added != 0 && !c.accepts(c.missing.as_deref()))
            {
                return None;
            }
            previous = c.id;
        }
        Some(Self {
            generation,
            columns: columns.into(),
        })
    }

    pub fn generation(&self) -> u32 {
        self.generation
    }
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = self.generation.to_le_bytes().to_vec();
        bytes.extend_from_slice(&(self.columns.len() as u32).to_le_bytes());
        for c in &self.columns {
            bytes.extend_from_slice(&c.id.to_le_bytes());
            bytes.extend_from_slice(&[c.kind as u8, c.nullable as u8]);
            bytes.extend_from_slice(&c.added.to_le_bytes());
            bytes.extend_from_slice(&c.dropped.unwrap_or_default().to_le_bytes());
            let len = c.missing.as_ref().map_or(0, |v| v.len() as u32 + 1);
            bytes.extend_from_slice(&len.to_le_bytes());
            bytes.extend_from_slice(c.missing.as_deref().unwrap_or_default());
        }
        bytes
    }

    pub fn decode(mut bytes: &[u8]) -> Option<Self> {
        fn number(bytes: &mut &[u8]) -> Option<u32> {
            let (n, rest) = bytes.split_first_chunk()?;
            *bytes = rest;
            Some(u32::from_le_bytes(*n))
        }
        let generation = number(&mut bytes)?;
        let count = number(&mut bytes)? as usize;
        if count > bytes.len() / 18 {
            return None;
        }
        let mut columns = Vec::with_capacity(count);
        for _ in 0..count {
            let id = number(&mut bytes)?;
            let kind = match bytes.split_off_first()? {
                1 => Kind::Bytes,
                2 => Kind::Signed64,
                3 => Kind::Utf8,
                _ => return None,
            };
            let nullable = match bytes.split_off_first()? {
                0 => false,
                1 => true,
                _ => return None,
            };
            let added = number(&mut bytes)?;
            let dropped = std::num::NonZeroU32::new(number(&mut bytes)?).map(|n| n.get());
            let missing = match number(&mut bytes)? {
                0 => None,
                n => Some(bytes.split_off(..n as usize - 1)?.to_vec()),
            };
            columns.push(Column {
                id,
                kind,
                nullable,
                added,
                dropped,
                missing,
            });
        }
        if !bytes.is_empty() {
            return None;
        }
        Self::new(generation, columns)
    }

    /// Resolve complete images only. Deltas must inherit from their base first.
    /// The final field records the writer's generation for evolved layouts.
    pub fn visit<'a>(
        &'a self,
        row: &'a [u8],
        selection: Selection<'_>,
        emit: impl FnMut(u32, Option<&'a [u8]>) -> Option<()>,
    ) -> Option<()> {
        self.visit_image(row, selection, false, emit)
    }

    /// Visit an image where unselected fields were omitted by the reader.
    pub fn visit_projected<'a>(
        &'a self, row: &'a [u8], ids: &[u32],
        emit: impl FnMut(u32, Option<&'a [u8]>) -> Option<()>,
    ) -> Option<()> {
        self.visit_image(row, Selection::Only(ids), true, emit)
    }

    fn visit_image<'a>(
        &'a self, row: &'a [u8], selection: Selection<'_>, projected: bool,
        mut emit: impl FnMut(u32, Option<&'a [u8]>) -> Option<()>,
    ) -> Option<()> {
        let mut fields = Fields::new(row)?;
        let generation = if self.generation == 0 {
            0
        } else {
            // Every complete image carries a fixed-width generation trailer.
            u32::from_le_bytes(*row.last_chunk()?)
        };
        if generation > self.generation {
            return None;
        }
        for c in &self.columns[1..] {
            if projected && !selection.includes(c.id) { continue; }
            let value = if c.present(generation) {
                let (id, value) = fields.next_value()??;
                if id != c.id || !c.accepts(value) {
                    return None;
                }
                value
            } else {
                c.missing.as_deref()
            };
            if c.present(self.generation) && selection.includes(c.id) {
                emit(c.id, value)?;
            }
        }
        if fields.next_value()?? != (Self::GENERATION, Some(&generation.to_le_bytes()[..]))
            || fields.next_value()?.is_some()
        {
            return None;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Encoder;

    fn column(id: u32) -> Column {
        Column {
            id,
            kind: Kind::Bytes,
            nullable: false,
            added: 0,
            dropped: None,
            missing: None,
        }
    }

    #[test]
    fn selecting_a_replacement_column_cannot_inherit_a_dropped_value() {
        let mut retired = column(2);
        retired.dropped = Some(1);
        let mut replacement = column(3);
        replacement.added = 2;
        replacement.missing = Some(Vec::new());
        let layout = Layout::new(2, vec![column(1), retired, replacement]).unwrap();
        let bytes = layout.encode();
        let layout = Layout::decode(&bytes).unwrap();
        for len in 0..bytes.len() {
            assert!(Layout::decode(&bytes[..len]).is_none());
        }
        let mut original = Encoder::with_capacity(32);
        original.push(2, Some(b"old")).unwrap();
        let row = original.finish_image(0).unwrap();
        let mut seen = Vec::new();
        layout
            .visit(&row, Selection::Only(&[3]), |id, value| {
                seen.push((id, value));
                Some(())
            })
            .unwrap();
        assert_eq!(seen, [(3, Some(&b""[..]))]);
        layout
            .visit(&row, Selection::Only(&[]), |_, _| {
                panic!("unexpected field")
            })
            .unwrap();
        let bad = Encoder::with_capacity(20).finish_image(0).unwrap();
        assert!(layout
            .visit(&bad, Selection::All, |_, _| Some(()))
            .is_none());
        let future = Encoder::with_capacity(20).finish_image(3).unwrap();
        assert!(layout
            .visit(&future, Selection::All, |_, _| Some(()))
            .is_none());
    }
}
