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

use super::*;

pub enum ConstraintTarget {
    NotNull(u64),
    Primary(ObjectAddress),
    Unique(ObjectAddress),
}

impl CatalogEdit<'_> {
    pub fn constraint_target(
        &self,
        edit: &TableEdit,
        name: &[u8],
    ) -> Result<ConstraintTarget, Error> {
        let reader = self.writer().read;
        let rel = edit.before.oid;
        let owner = reader
            .children::<Constraint>(Oid(2665), rel)?
            .into_iter()
            .find(|c| c.conname.as_bytes() == name)
            .ok_or(Error::ConstraintNotFound)?;
        let address = ObjectAddress::constraint(owner.oid);
        match owner.contype.as_str() {
            "p" => return Ok(ConstraintTarget::Primary(address)),
            "u" => return Ok(ConstraintTarget::Unique(address)),
            "n" => {}
            _ => return Err(Error::UnsupportedConstraint),
        }
        // Resolve the column through its dependency, including after a rename.
        let dep = reader
            .outgoing(address)?
            .into_iter()
            .find(|row| {
                row.refclassid == Class::DEF.oid && row.refobjid == rel && row.refobjsubid > 0
            })
            .ok_or(Error::InvalidCatalog)?;
        let attribute = reader.require::<Attribute>((i64::from(rel) << 16) | dep.refobjsubid)?;
        if attribute._key_position != 0 {
            return Err(Error::RequiredByPrimaryKey);
        }
        Ok(ConstraintTarget::NotNull(attribute._id.try_into()?))
    }

    pub fn allocate_index(
        &self,
        edit: &TableEdit,
        name: &[u8],
        constraint: bool,
        generated: bool,
    ) -> Result<(Oid, Vec<u8>), Error> {
        let base = std::str::from_utf8(name).map_err(|_| Error::InvalidCatalog)?;
        let scope = if constraint {
            NameScope::Both
        } else {
            NameScope::Relation
        };
        let writer = self.writer();
        let name = writer.object_name(&edit.before, base, generated, scope)?;
        Ok((writer.oid()?, name.into_bytes()))
    }
}
impl Writer<'_> {
    pub(super) fn add_primary(
        self,
        class: &Class,
        schema: &VersionedColumns,
        requested: Option<&str>,
    ) -> Result<(), Error> {
        let base = requested
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}_pkey", class.relname));
        let name = self.object_name(class, &base, requested.is_none(), NameScope::Both)?;
        let (attnum, column) = schema.primary_key().ok_or(Error::InvalidCatalog)?;
        let index = Class::relation(
            self.oid()?,
            &name,
            class.relnamespace,
            LocalTabletId(0),
            "i",
            Oid::INVALID,
            1,
        );
        self.add_index(class, index, IndexRole::Primary, attnum, column)
    }

    pub(super) fn add_index(
        self,
        base: &Class,
        index: Class,
        role: IndexRole,
        num: usize,
        column: &catalog_types::native_table::VersionedColumn,
    ) -> Result<(), Error> {
        self.insert(&index)?;
        let mut attr = Attribute::new(index.oid, 1, column)?;
        attr.atthasdef = 0;
        self.insert(&attr)?;
        self.insert(&IndexEntry {
            indexrelid: index.oid,
            indrelid: base.oid,
            indisunique: (role != IndexRole::Ordinary).into(),
            indisprimary: (role == IndexRole::Primary).into(),
            indisvalid: 1,
            indkey: num.to_string(),
            _column: column.definition.storage.id.try_into()?,
        })?;
        if matches!(role, IndexRole::Primary | IndexRole::Constraint) {
            let oid = self.oid()?;
            self.insert(&Constraint {
                oid,
                conname: index.relname,
                connamespace: base.relnamespace,
                contype: if role == IndexRole::Primary { "p" } else { "u" }.into(),
                conrelid: base.oid,
                conindid: index.oid,
            })?;
            let owner = ObjectAddress::constraint(oid);
            self.record_dependency(
                owner,
                ObjectAddress::column(base.oid, num.try_into()?)?,
                DependencyKind::Auto,
            )?;
            self.record_dependency(
                ObjectAddress::relation(index.oid),
                owner,
                DependencyKind::Internal,
            )?;
        } else {
            self.record_dependency(
                ObjectAddress::relation(index.oid),
                ObjectAddress::column(base.oid, num.try_into()?)?,
                DependencyKind::Auto,
            )?;
        }
        Ok(())
    }
}
