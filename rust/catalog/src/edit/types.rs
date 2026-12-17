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
    pub fn register_enum(
        &self,
        schema: &str,
        name: &str,
        members: &[(&str, f32)],
    ) -> Result<Oid, Error> {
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
        let ns = self.lock_namespace(writer.read, schema, false)?;
        if writer
            .read
            .lookup::<TypeDefinition>(Oid(2704), &qualified(name, ns.oid))?
            .is_some()
        {
            return Err(Error::TypeExists);
        }
        let mut ids = writer.ids(members.len() + 1)?;
        let oid = Oid(ids.next().ok_or(Error::IdExhausted)?.try_into()?);
        writer.insert(&TypeDefinition {
            oid,
            typname: name.into(),
            typnamespace: ns.oid,
            typtype: "e".into(),
            typrelid: Oid::INVALID,
            typlen: 4,
            typcollation: Oid::INVALID,
            typcategory: "E".into(),
            typispreferred: 0,
            typacl: None,
        })?;
        writer.record_dependency(
            ObjectAddress::type_definition(oid),
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )?;
        for (id, &(label, order)) in ids.zip(members) {
            writer.insert(&EnumMember {
                oid: Oid(id.try_into()?),
                enumtypid: oid,
                enumsortorder: order,
                enumlabel: label.into(),
            })?;
        }
        Ok(oid)
    }
}
