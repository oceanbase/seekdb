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

use crate::Slot;
use sql_types::{Oid, SqlType};
use std::collections::BTreeMap;

#[derive(Clone, Default)]
pub struct RecordLayouts(BTreeMap<Oid, Vec<Slot>>);

impl RecordLayouts {
    pub fn capture<'a>(
        columns: impl IntoIterator<Item = &'a SqlType>,
        slots: impl FnMut(Oid) -> error::Result<Vec<Slot>>,
    ) -> error::Result<Self> {
        Self::capture_with_domains(columns, slots, |_| Ok(None))
    }

    /// An array type only names its element domain, so finding the rows
    /// stored in an array of a domain needs a separate catalog lookup.
    pub fn capture_with_domains<'a>(
        columns: impl IntoIterator<Item = &'a SqlType>,
        mut slots: impl FnMut(Oid) -> error::Result<Vec<Slot>>,
        mut domain: impl FnMut(Oid) -> error::Result<Option<SqlType>>,
    ) -> error::Result<Self> {
        let mut layouts = Self::default();
        let mut pending: Vec<SqlType> = columns.into_iter().cloned().collect();
        while let Some(ty) = pending.pop() {
            let ty = ty.base_type();
            if let Some(storage) = ty.domain_array_storage() {
                // Rows, and arrays of them, are the domain bases that
                // have no built-in array type of their own.
                if let Some(oid) = ty.record_element().filter(|_| storage == Oid::TEXT_ARRAY) {
                    pending.extend(domain(oid)?);
                }
                continue;
            }
            if let Some(fields) = ty.record_fields() {
                pending.extend(fields.iter().map(|(_, ty)| ty.clone()));
                continue;
            }
            let Some(oid) = ty
                .record_element()
                .or_else(|| ty.is_composite().then(|| ty.oid()))
            else {
                continue;
            };
            if oid.is_builtin() || layouts.0.contains_key(&oid) {
                continue;
            }
            let layout = slots(oid)?;
            pending.extend(layout.iter().flatten().map(|(_, field)| field.clone()));
            layouts.0.insert(oid, layout);
        }
        Ok(layouts)
    }

    pub fn descriptors(
        &self,
        version_mismatch: bool,
        mut include: impl FnMut(Oid) -> bool,
    ) -> Vec<values::record::FieldDescriptor> {
        self.0.iter()
            .filter(|(oid, _)| include(**oid))
            .map(|(&oid, slots)| values::record::FieldDescriptor {
                path: Vec::new(),
                version_mismatch,
                descriptor: values::record::Descriptor {
                    oid,
                    slots: slots.as_slice().into(),
                },
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Missing and changed descriptors both require looking at the actual
    /// row. A NULL field may no longer have a corresponding catalog entry.
    pub fn is_current(
        &self,
        mut slots: impl FnMut(Oid) -> error::Result<Vec<Slot>>,
    ) -> bool {
        self.0.iter().all(|(&oid, prior)| {
            slots(oid).is_ok_and(|current| current == *prior)
        })
    }

    pub fn remember(&mut self, oid: Oid, layout: &[Slot]) {
        self.0.entry(oid).or_insert_with(|| layout.to_vec());
    }

    pub fn extend(&mut self, other: &Self) {
        for (&oid, fields) in &other.0 {
            self.remember(oid, fields);
        }
    }

    pub fn conflicts(&self, other: &Self) -> bool {
        self.0.iter().any(|(&oid, layout)| other.slots(oid).is_some_and(|slots| slots != layout.as_slice()))
    }

    pub fn slots(&self, oid: Oid) -> Option<&[Slot]> {
        self.0.get(&oid).map(Vec::as_slice)
    }

    pub fn validate(
        &self,
        slots: impl FnMut(Oid) -> error::Result<Vec<Slot>>,
    ) -> error::Result<()> {
        self.validate_except(|_| false, slots)
    }

    pub fn validate_except(
        &self,
        retained: impl Fn(Oid) -> bool,
        mut slots: impl FnMut(Oid) -> error::Result<Vec<Slot>>,
    ) -> error::Result<()> {
        for (oid, prior) in &self.0 {
            if retained(*oid) {
                continue;
            }
            let current = slots(*oid)?;
            Self::check(prior, &current)?;
        }
        Ok(())
    }

    pub fn storage_change(
        &self,
        mut slots: impl FnMut(Oid) -> error::Result<Vec<Slot>>,
    ) -> error::Result<Option<values::record::LayoutChange>> {
        for (&record, prior) in &self.0 {
            let current = slots(record)?;
            if let Some((attribute, prior, current)) = changed_field(prior, &current) {
                return Ok(Some(values::record::LayoutChange {
                    record,
                    attribute,
                    prior,
                    current,
                }));
            }
        }
        Ok(None)
    }

    pub fn check(prior: &[Slot], current: &[Slot]) -> error::Result<()> {
        if prior
            .get(current.len()..)
            .is_some_and(|extra| extra.iter().any(Option::is_some))
        {
            return Err(sql_error::outdated_tuple_descriptor());
        }
        if changed_field(prior, current).is_some() {
            return Err(sql_error::datum_version_mismatch());
        }
        Ok(())
    }
}

fn changed_field(prior: &[Slot], current: &[Slot]) -> Option<(u32, Oid, Oid)> {
    prior
        .iter()
        .zip(current)
        .enumerate()
        .find_map(|(i, (old, new))| {
            let old = old.as_ref().map_or(Oid::INVALID, |field| field.1.oid());
            let new = new.as_ref()?.1.oid();
            (old != new).then_some((i as u32 + 1, old, new))
        })
}
