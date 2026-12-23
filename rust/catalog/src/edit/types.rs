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

//! Transactional registration for named enum definitions.

use super::*;
use std::collections::HashSet;

impl CatalogEdit<'_> {
    /// Register an enum in the caller's catalog transaction. Each label's
    /// pg_enum sort position is independent of its freshly allocated OID.
    pub fn register_enum(&self, schema: &str, name: &str, members: &[(&str, f32)]) -> Result<Oid, Error> {
        check_name(name)?;
        let mut labels = HashSet::with_capacity(members.len());
        let mut positions = HashSet::with_capacity(members.len());
        for &(label, position) in members {
            if label.len() >= 64
                || label.contains('\0')
                || !labels.insert(label)
                || !position.is_finite()
                || !positions.insert(enum_order_key(position))
            {
                return Err(Error::InvalidEnumDefinition);
            }
        }
        let writer = self.writer();
        let ns = self.creation_namespace(writer.read, schema)?;
        let oid = writer.oid()?;
        let mut ty = TypeDefinition::enumeration(oid, name, ns.oid);
        ty.typowner = self.actor;
        writer.insert_type_pair(ty, super::type_name::TypeOrigin::Declared)?;
        writer.record_dependency(
            ObjectAddress::row_type(oid),
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )?;
        // The immutable insertion order lets the key codec reconstruct the
        // same index order after a FLOAT4 rank renumber or an OID range swap.
        for (slot, &(label, order)) in members.iter().enumerate() {
            writer.insert(&EnumMember {
                _created: (slot + 1).try_into()?,
                oid: writer.oid()?,
                enumtypid: oid,
                enumsortorder: order.into(),
                enumlabel: label.into(),
            })?;
        }
        Ok(oid)
    }
}

impl CatalogEdit<'_> {
    fn enum_for_edit(&self, oid: Oid, label: &str) -> Result<Vec<EnumMember>, Error> {
        if self.owned_scalar_type(oid, false)?.typtype != "e" {
            return Err(Error::WrongObjectType);
        }
        if label.len() > 63 || label.contains('\0') {
            return Err(Error::InvalidEnumLabel(label.into()));
        }
        // A relation descriptor embeds the enum labels and their ranks.
        // Retire it at the same commit as the pg_enum cache entry.
        let writer = self.writer();
        for dep in writer.read.record_dependents(oid)? {
            if dep.classid == Class::DEF.oid {
                writer.invalidate_relation(dep.objid)?;
            }
        }
        writer.read.enum_members(oid)
    }

    pub fn rename_enum_value(&self, oid: Oid, old: &str, new: &str) -> Result<(), Error> {
        let members = self.enum_for_edit(oid, new)?;
        let before = members.iter().find(|m| m.enumlabel == old)
            .ok_or_else(|| Error::MissingEnumLabel(old.into()))?;
        if members.iter().any(|m| m.enumlabel == new) {
            return Err(Error::EnumLabelExists(new.into()));
        }
        let mut next = before.clone();
        next.enumlabel = new.into();
        self.writer().change(Some(before), Some(&next))
    }

    pub fn add_enum_value(
        &self,
        oid: Oid,
        label: &str,
        neighbor: Option<(&str, bool)>,
        if_absent: bool,
    ) -> Result<Option<Oid>, Error> {
        let mut members = self.enum_for_edit(oid, label)?;
        if members.iter().any(|m| m.enumlabel == label) {
            return if if_absent { Ok(None) } else { Err(Error::EnumLabelExists(label.into())) };
        }
        let slot = match neighbor {
            None => members.len(),
            Some((name, after)) => members.iter().position(|m| m.enumlabel == name)
                .ok_or_else(|| Error::MissingEnumLabel(name.into()))? + usize::from(after),
        };
        let writer = self.writer();
        let order = if let Some(position) = insertion_order(&members, slot) {
            position
        } else {
            // All positions start at 1..=n and insertions can only move a
            // member's rank up. Move the largest first to free unique keys.
            for (i, member) in members.iter_mut().enumerate().rev() {
                let position = (i + 1) as f32;
                if member.enumsortorder.value() != position {
                    let old = member.clone();
                    member.enumsortorder = position.into();
                    writer.change(Some(&old), Some(member))?;
                }
            }
            insertion_order(&members, slot).ok_or(Error::InvalidEnumDefinition)?
        };
        let id = writer.oid()?;
        writer.insert(&EnumMember {
            _created: (members.len() + 1).try_into()?,
            oid: id,
            enumtypid: oid,
            enumsortorder: order.into(),
            enumlabel: label.into(),
        })?;
        Ok(Some(id))
    }
}

fn insertion_order(members: &[EnumMember], slot: usize) -> Option<f32> {
    let (left, right) = members.split_at(slot);
    match (left.last(), right.first()) {
        (None, None) => Some(1.0),
        (None, Some(b)) => {
            let hi = b.enumsortorder.value();
            (hi - 1.0 < hi).then_some(hi - 1.0)
        }
        (Some(a), None) => {
            let lo = a.enumsortorder.value();
            (lo + 1.0 > lo).then_some(lo + 1.0)
        }
        (Some(a), Some(b)) => {
            let lo = a.enumsortorder.value();
            let hi = b.enumsortorder.value();
            let mid = (lo + hi) / 2.0;
            (lo < mid && mid < hi).then_some(mid)
        }
    }
}
