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
        for &(label, order) in members {
            writer.insert(&EnumMember {
                oid: writer.oid()?,
                enumtypid: oid,
                enumsortorder: order.into(),
                enumlabel: label.into(),
            })?;
        }
        Ok(oid)
    }
}
