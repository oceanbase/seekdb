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

pub(crate) fn valid_update(before: &[u8], delta: &[u8]) -> bool {
    visit_update(before, delta, |_| {}).is_some()
}

pub(crate) fn merge(before: &[u8], delta: &[u8]) -> Option<Vec<u8>> {
    let mut row = Vec::with_capacity(before.len());
    row.extend_from_slice(before.get(..HEADER)?);
    visit_update(before, delta, |field| row.extend_from_slice(field))?;
    Some(row)
}
