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

//! Hash grouping of SQL keys. Keep the original tuple for output and a
//! length-delimited equality key for comparing colliding entries.
use super::{Error, MemoryBudget, MemoryLimit, Oid, RowLayout, ScalarValue, SortKey};
use crate::operator::memory::Reservation;
use sql_types::postgres::{hash_bytes_extended, hash_integer_extended, Array};

fn integer_hash(value: i64) -> u32 {
    hash_integer_extended(value, 0) as u32
}

fn field_hash(value: &ScalarValue, ty: Oid) -> Result<u32, Error> {
    if value.is_null() {
        return Ok(0);
    }
    if let Ok(Some(n)) = value.as_i64() {
        return Ok(integer_hash(n));
    }
    if let Ok(Some(number)) = value.as_decimal() {
        return Ok(hash_bytes_extended(super::decimal_key(number).as_bytes(), 0) as u32);
    }
    let bytes = value.as_bytes()?.ok_or(Error::InvalidRow)?;
    if matches!(ty, Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY) {
        let array = Array::parse(
            std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?,
            ty,
        )
        .ok_or(Error::InvalidText)?;
        let mut hash = 1u32;
        for element in array.elements {
            let part = match element {
                None => 0,
                Some(s) => integer_hash(s.parse().map_err(|_| Error::InvalidText)?),
            };
            hash = hash.wrapping_mul(31).wrapping_add(part);
        }
        return Ok(hash);
    }
    Ok(hash_bytes_extended(bytes, 0) as u32)
}

/// The hash a row's group key selects, for callers that partition rows
/// without looking them up first.
pub(super) fn key_hash(
    row: &[ScalarValue],
    layout: &RowLayout,
    keys: &[SortKey],
) -> Result<u32, Error> {
    tuple_hash(row, layout, keys, &mut Vec::new())
}

fn tuple_hash(
    row: &[ScalarValue],
    layout: &RowLayout,
    keys: &[SortKey],
    equality: &mut Vec<u8>,
) -> Result<u32, Error> {
    equality.clear();
    let mut hash = 0u32;
    for key in keys {
        let slot = key.slot.0;
        let ty = &layout.column(slot).ok_or(Error::MissingInput)?.sql_type;
        let value = row.get(slot).ok_or(Error::MissingInput)?;
        let component = if let Some(fields) = ty.record_fields().filter(|_| !value.is_null()) {
            // A record's text retains scale and quoting. SQL equality is on
            // the typed fields, so both the hash and collision key must be too.
            equality.push(4);
            let types = fields.iter().map(|(_, ty)| ty.clone()).collect();
            let values = physical_expr::record::expand(value, types)?;
            let mut record = 0u32;
            for (v, (_, field)) in values.iter().zip(fields) {
                super::append_field_key(equality, v)?;
                record = record
                    .wrapping_mul(31)
                    .wrapping_add(field_hash(v, field.oid())?);
            }
            record
        } else {
            super::append_field_key(equality, value)?;
            field_hash(value, ty.oid())?
        };
        hash = hash.rotate_left(1) ^ component;
    }
    // PostgreSQL applies the MurmurHash3 finalizer before selecting a bucket.
    hash = (hash ^ (hash >> 16)).wrapping_mul(0x85ebca6b);
    hash = (hash ^ (hash >> 13)).wrapping_mul(0xc2b2ae35);
    Ok(hash ^ (hash >> 16))
}

struct Entry<V> {
    hash: u32,
    key: Vec<u8>,
    values: V,
}

pub(super) struct Table<V> {
    slots: Vec<Option<Entry<V>>>,
    members: usize,
    retained: Reservation,
    key: Vec<u8>,
    // Where the last `lookup` that missed would insert, and the hash of
    // its key: `insert_absent` runs right after it without hashing again.
    vacant: Option<usize>,
    last_hash: u32,
}

// Robin Hood probing keeps the longest collision chains short. The first
// bucket with a shorter displacement proves a key is not in the table.
fn probe<V>(slots: &[Option<Entry<V>>], hash: u32, key: &[u8]) -> Result<usize, usize> {
    let mask = slots.len() - 1;
    let start = hash as usize & mask;
    for distance in 0..slots.len() {
        let index = (start + distance) & mask;
        let Some(other) = &slots[index] else {
            return Err(index);
        };
        if other.hash == hash && other.key == key {
            return Ok(index);
        }
        if (index.wrapping_sub(other.hash as usize) & mask) < distance {
            return Err(index);
        }
    }
    unreachable!("the table grows before its last empty slot is filled")
}

fn insert<V>(slots: &mut [Option<Entry<V>>], mut index: usize, mut entry: Entry<V>) {
    while let Some(next) = slots[index].replace(entry) {
        entry = next;
        index = (index + 1) & (slots.len() - 1);
    }
}

impl<V> Table<V> {
    pub(super) fn new(budget: &MemoryBudget) -> Self {
        Self {
            slots: Vec::new(),
            members: 0,
            retained: budget.reserve(),
            key: Vec::new(),
            vacant: None,
            last_hash: 0,
        }
    }

    fn grow(&mut self) -> Result<(), MemoryLimit> {
        let size = (self.slots.len() * 2).max(2);
        self.retained.grow(size * size_of::<Option<Entry<V>>>())?;
        let mut slots = Vec::with_capacity(size);
        slots.resize_with(size, || None);
        let old = std::mem::replace(&mut self.slots, slots);
        let old_bytes = std::mem::size_of_val(old.as_slice());
        for entry in old.into_iter().flatten() {
            let index =
                probe(&self.slots, entry.hash, &entry.key).expect_err("previously distinct key");
            insert(&mut self.slots, index, entry);
        }
        self.retained.release(old_bytes);
        Ok(())
    }

    /// Bytes currently charged for slots, keys and values.
    pub(super) fn bytes(&self) -> usize {
        self.retained.bytes()
    }

    /// Whether adding `bytes` would cross the hash operator's soft target.
    pub(super) fn exceeds_target(&self, bytes: usize) -> bool {
        self.retained.exceeds_hash_target(bytes)
    }

    /// Find the slot of the entry for `row`, or remember where a new one
    /// goes. The hash selects the spill partition when the key is absent;
    /// `insert_absent` then adds the entry without hashing the row again.
    /// The slot index is only valid until the next lookup or insert.
    pub(super) fn lookup<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        row: &[ScalarValue],
        layout: &RowLayout,
        keys: &[SortKey],
    ) -> Result<(u32, Option<usize>), E> {
        if self.members >= self.slots.len() * 9 / 10 {
            self.grow()?;
        }
        let hash = tuple_hash(row, layout, keys, &mut self.key)?;
        self.last_hash = hash;
        match probe(&self.slots, hash, &self.key) {
            Ok(found) => {
                self.vacant = None;
                Ok((hash, Some(found)))
            }
            Err(vacant) => {
                self.vacant = Some(vacant);
                Ok((hash, None))
            }
        }
    }

    pub(super) fn at(&mut self, index: usize) -> Result<&mut V, Error> {
        Ok(&mut self.slots[index]
            .as_mut()
            .ok_or(Error::InvalidProgram)?
            .values)
    }

    /// Insert a value for the key of the last `lookup` that found nothing.
    /// Only the statement memory limit can refuse the entry; callers tell
    /// that case apart from a programming error.
    pub(super) fn insert_absent(
        &mut self,
        values: V,
        bytes: usize,
    ) -> Result<&mut V, MemoryLimit> {
        let vacant = self.vacant.take().ok_or(MemoryLimit)?;
        self.retained.grow(bytes + self.key.len())?;
        insert(
            &mut self.slots,
            vacant,
            Entry {
                hash: self.last_hash,
                key: self.key.clone(),
                values,
            },
        );
        self.members += 1;
        Ok(&mut self.slots[vacant]
            .as_mut()
            .ok_or(MemoryLimit)?
            .values)
    }

    pub(super) fn into_groups(self) -> impl Iterator<Item = V> {
        // Iterate backwards starting at the first empty bucket, so a probe
        // chain that wraps around bucket zero stays contiguous.
        let start = self.slots.iter().position(Option::is_none).unwrap_or(0);
        let mut slots = self.slots;
        let retained = self.retained;
        slots.rotate_left(start);
        slots.into_iter().rev().flatten().map(move |entry| {
            let _ = &retained;
            entry.values
        })
    }
}
