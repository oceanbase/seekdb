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

//! Ordered column-id rows exchanged with TransactionRowBatch.
const FORMAT: [u8; 4] = (-1_i32).to_be_bytes();
const HEADER: usize = 8;
const INROW_LOB: u32 = 1 << 30;

pub(crate) struct Fields<'a> {
    bytes: &'a [u8],
    remaining: u32,
    previous: u32,
}

impl<'a> Fields<'a> {
    pub(crate) fn new(row: &'a [u8]) -> Option<Self> {
        let (header, bytes) = row.split_at_checked(HEADER)?;
        let remaining = u32::from_be_bytes(header[4..].try_into().ok()?);
        (header[..4] == FORMAT && remaining as usize <= bytes.len() / HEADER)
            .then_some(Self { bytes, remaining, previous: 0 })
    }

    #[cfg(feature = "cxx-bridge")]
    pub(crate) fn remaining(&self) -> u32 {
        self.remaining
    }

    pub(crate) fn next(&mut self) -> Option<Option<(u32, &'a [u8])>> {
        if self.remaining == 0 {
            return self.bytes.is_empty().then_some(None);
        }
        let header = self.bytes.get(..HEADER)?;
        let id = u32::from_be_bytes(header[..4].try_into().ok()?);
        let tag = u32::from_be_bytes(header[4..].try_into().ok()?);
        let length = if tag == 0 { 0 } else { (tag & !INROW_LOB).checked_sub(1)? };
        if id <= self.previous || length >= 1 << 29 {
            return None;
        }
        let (field, rest) = self.bytes.split_at_checked(HEADER + length as usize)?;
        self.previous = id;
        self.bytes = rest;
        self.remaining -= 1;
        Some(Some((id, field)))
    }
}

pub(crate) fn visit_update(
    before: &[u8], delta: &[u8], mut emit: impl FnMut(&[u8]),
) -> Option<()> {
    let mut base = Fields::new(before)?;
    if base.remaining == 0 {
        return None;
    }
    let mut updates = Fields::new(delta)?;
    let mut change = updates.next()?;
    while let Some((id, field)) = base.next()? {
        match change {
            Some((col, _)) if col < id => return None,
            Some((col, replacement)) if col == id => {
                emit(replacement);
                change = updates.next()?;
            }
            _ => emit(field),
        }
    }
    change.is_none().then_some(())
}

pub(crate) fn valid_delta(delta: &[u8]) -> bool {
    let Some(mut fields) = Fields::new(delta) else { return false };
    if fields.remaining == 0 {
        return false;
    }
    while let Some(Some(_)) = fields.next() {}
    fields.remaining == 0 && fields.bytes.is_empty()
}

pub(crate) fn valid_update(before: &[u8], delta: &[u8]) -> bool {
    visit_update(before, delta, |_| {}).is_some()
}

pub(crate) fn merge(before: &[u8], delta: &[u8]) -> Option<Vec<u8>> {
    let mut row = Vec::with_capacity(before.len());
    row.extend_from_slice(before.get(..HEADER)?);
    visit_update(before, delta, |field| row.extend_from_slice(field))?;
    Some(row)
}

/// Combine projected column images. For an overlapping column, use the
/// value from `updates`, including an explicit NULL value.
pub(crate) fn overlay(base: &[u8], updates: &[u8]) -> Option<Vec<u8>> {
    let mut older = Fields::new(base)?;
    let mut newer = Fields::new(updates)?;
    let mut left = older.next()?;
    let mut right = newer.next()?;
    let mut row = Vec::with_capacity(base.len().max(updates.len()));
    row.extend_from_slice(base.get(..8)?);
    let mut count = 0_u32;
    while left.is_some() || right.is_some() {
        let field = match (left, right) {
            (Some((id, field)), Some((next, _))) if id < next => {
                left = older.next()?;
                field
            }
            (previous, Some((id, field))) => {
                if previous.is_some_and(|(prev, _)| prev == id) {
                    left = older.next()?;
                }
                right = newer.next()?;
                field
            }
            (Some((_, field)), None) => {
                left = older.next()?;
                field
            }
            (None, None) => unreachable!("at least one column remains"),
        };
        row.extend_from_slice(field);
        count = count.checked_add(1)?;
    }
    row[4..8].copy_from_slice(&count.to_be_bytes());
    Some(row)
}

/// Fill sorted, unique column IDs from newest to oldest in one snapshot.
/// A present field may contain SQL NULL. An absent field remains unfilled.
pub(crate) struct ProjectedRow<'a> {
    columns: &'a [u32],
    values: Vec<Option<&'a [u8]>>,
    remaining: usize,
}

impl<'a> ProjectedRow<'a> {
    pub(crate) fn new(columns: &'a [u32]) -> Self {
        Self { columns, values: vec![None; columns.len()], remaining: columns.len() }
    }

    pub(crate) fn fill(&mut self, id: u32, field: &'a [u8]) {
        if let Ok(index) = self.columns.binary_search(&id) {
            if self.values[index].is_none() {
                self.values[index] = Some(field);
                self.remaining -= 1;
            }
        }
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.remaining == 0
    }

    pub(crate) fn fill_row(&mut self, row: &'a [u8]) -> Option<()> {
        let mut fields = Fields::new(row)?;
        while !self.is_complete() {
            let Some((id, field)) = fields.next()? else { break };
            self.fill(id, field);
        }
        Some(())
    }

    pub(crate) fn encode(self) -> Vec<u8> {
        let count = (self.columns.len() - self.remaining) as u32;
        let values = self.values.into_iter().flatten();
        let mut row = Vec::with_capacity(8 + values.clone().map(<[u8]>::len).sum::<usize>());
        row.extend_from_slice(&FORMAT);
        row.extend_from_slice(&count.to_be_bytes());
        for field in values {
            row.extend_from_slice(field);
        }
        row
    }
}

/// Project a complete row with its sorted overrides. An empty projection
/// requests all fields. A NULL field remains present in the result.
pub(crate) fn project<'a>(
    base_row: &'a [u8],
    overrides: impl Iterator<Item = (u32, &'a [u8])>,
    columns: &'a [u32],
    materialized_bytes: usize,
) -> Option<Vec<u8>> {
    if !columns.is_empty() {
        let mut row = ProjectedRow::new(columns);
        for (id, field) in overrides {
            row.fill(id, field);
        }
        row.fill_row(base_row)?;
        return Some(row.encode());
    }
    let mut base = Fields::new(base_row)?;
    let mut row = Vec::with_capacity(materialized_bytes);
    row.extend_from_slice(&FORMAT);
    row.extend_from_slice(&0_u32.to_be_bytes());
    let mut overrides = overrides.peekable();
    let mut count = 0_u32;
    while let Some((id, base_field)) = base.next()? {
        let field = overrides.next_if(|(column, _)| *column == id)
            .map_or(base_field, |(_, field)| field);
        row.extend_from_slice(field);
        count += 1;
    }
    row[4..8].copy_from_slice(&count.to_be_bytes());
    Some(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_versions_fill_only_absent_fields() {
        let newest = [0, 0, 0, 1, 0, 0, 0, 0];
        let older = [0, 0, 0, 1, 0, 0, 0, 2, b'x'];
        let inherited = [0, 0, 0, 2, 0, 0, 0, 2, b'y'];
        let mut row = ProjectedRow::new(&[1, 2]);
        row.fill(1, &newest);
        assert!(!row.is_complete());
        row.fill(1, &older);
        row.fill(2, &inherited);
        assert!(row.is_complete());
        let encoded = row.encode();
        let mut fields = Fields::new(&encoded).unwrap();
        assert_eq!(fields.next(), Some(Some((1, newest.as_slice()))));
        assert_eq!(fields.next(), Some(Some((2, inherited.as_slice()))));
        assert_eq!(fields.next(), Some(None));
    }
}
