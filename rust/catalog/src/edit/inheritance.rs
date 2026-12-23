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

//! A local NOT NULL can also be required by a parent. Keep one row per
//! column and track the reasons for retaining it across ALTER and DETACH.
use super::*;

impl Reader<'_> {
    pub(crate) fn required_column(self, constraint: &Constraint) -> Result<Attribute, Error> {
        let rel = constraint.conrelid;
        let dep = self
            .outgoing(ObjectAddress::constraint(constraint.oid))?
            .into_iter()
            .find(|row| {
                row.refclassid == Class::DEF.oid && row.refobjid == rel && row.refobjsubid > 0
            })
            .ok_or(Error::InvalidCatalog)?;
        self.require::<Attribute>((i64::from(rel) << 16) | dep.refobjsubid)
    }

    fn requirements(self, rel: Oid) -> Result<Vec<(Attribute, Constraint)>, Error> {
        self.children::<Constraint>(Oid(2665), rel)?
            .into_iter()
            .filter(|row| row.contype == "n")
            .map(|row| Ok((self.required_column(&row)?, row)))
            .collect()
    }
}

impl CatalogEdit<'_> {
    /// Descendants may use different local names. Resolve by parent column
    /// and retain each pre-validation row codec. SET also makes the named
    /// target local, whereas VALIDATE preserves ownership throughout.
    pub fn stage_required_validation(&self, id: Oid, set_local: bool) -> Result<Vec<(crate::Relation, usize)>, Error> {
        let writer = self.writer();
        let read = writer.read;
        let root = read.require::<Constraint>(id)?;
        let column = read.required_column(&root)?.attname;
        let table = read.require::<Class>(root.conrelid)?;
        let family = if root.convalidated == 0 && root.connoinherit == 0 {
            self.lock_hierarchy(table, catalog_storage::ObjectLockMode::ShareUpdateExclusive)?
        } else {
            vec![table]
        };
        let mut scans = Vec::new();
        for owner in family {
            let (attr, row) = read.requirements(owner.oid)?.into_iter()
                .find(|(attr, _)| attr.attname == column)
                .ok_or(Error::InvalidCatalog)?;
            let localize = set_local && owner.oid == root.conrelid && row.conislocal == 0;
            if row.convalidated != 0 && !localize { continue; }
            if row.convalidated == 0 && owner.relkind == "r" {
                let relation = read.cached_relation(&owner, || read.open(&owner))?;
                let slot = relation.codec().columns().iter().position(|c| c.id == attr._id as u64)
                    .ok_or(Error::InvalidCatalog)?;
                let schema = read.require::<Namespace>(owner.relnamespace)?;
                scans.push((relation.in_schema(&schema.nspname), slot));
            }
            let mut next = row.clone();
            next.convalidated = 1;
            if localize {
                next.conislocal = 1;
            }
            writer.change(Some(&row), Some(&next))?;
            writer.invalidate_relation(owner.oid)?;
        }
        Ok(scans)
    }

    pub fn check_drop_requirement(&self, target: ColumnTarget<'_>, column: &[u8]) -> Result<(), Error> {
        if let Some(row) = self.column_requirement(target, column)?.filter(|c| c.coninhcount != 0) {
            return Err(Error::InheritedConstraint(row.conname, target.name().into()));
        }
        Ok(())
    }

    pub fn inherited_requirement(&self, target: ColumnTarget<'_>, column: &[u8]) -> Result<bool, Error> {
        Ok(self.column_requirement(target, column)?.is_some_and(|c| c.coninhcount != 0))
    }

    pub fn local_requirement(
        &self, target: ColumnTarget<'_>, column: &[u8],
    ) -> Result<Option<bool>, Error> {
        Ok(self.column_requirement(target, column)?.map(|c| c.conislocal != 0))
    }

    pub fn not_null_inheritance(&self, target: ColumnTarget<'_>, name: &[u8], local: bool)
        -> Result<NotNullName, Error> {
        let read = self.writer().read;
        let row = read.children::<Constraint>(Oid(2665), target.oid())?.into_iter()
            .find(|c| c.conname.as_bytes() == name).ok_or_else(||
                Error::MissingConstraint(String::from_utf8_lossy(name).into_owned(), target.name().into()))?;
        if row.contype != "n" {
            return Err(Error::NotNullRequired(row.conname, target.name().into()));
        }
        if local && target.class.relkind == "p" {
            return Err(Error::PartitionNotNullChange(row.conname, target.name().into()));
        }
        if row.coninhcount != 0 {
            return Err(Error::AlterInheritedConstraint(row.conname, target.name().into()));
        }
        Ok(NotNullName {
            validated: row.convalidated != 0,
            no_inherit: local,
            column: read.required_column(&row)?.attname.into_bytes(),
            constraint: row.conname,
        })
    }

    pub fn check_local_requirement(&self, target: ColumnTarget<'_>) -> Result<(), Error> {
        if target.class.relkind == "p" && !self.writer().read.children::<Inheritance>(Oid(2187), target.oid())?.is_empty() {
            return Err(Error::OnlyPartitionConstraint);
        }
        Ok(())
    }

    pub fn check_not_null_inheritance(&self, target: ColumnTarget<'_>, declaration: &NotNullName) -> Result<(), Error> {
        if let Some(row) = self.column_requirement(target, &declaration.column)? {
            if (row.connoinherit != 0) != declaration.no_inherit {
                return Err(Error::NotNullInheritance(row.conname, target.name().into()));
            }
            if declaration.validated && row.convalidated == 0 {
                return Err(Error::UnvalidatedNotNull(row.conname, target.name().into()));
            }
            if !target.inherited() && !declaration.constraint.is_empty() && declaration.constraint != row.conname {
                return Err(Error::NotNullNameConflict {
                    name: declaration.constraint.clone(),
                    column: String::from_utf8_lossy(&declaration.column).into_owned(),
                    table: target.name().into(),
                    existing: row.conname,
                });
            }
        }
        Ok(())
    }

    fn column_requirement(
        &self, target: ColumnTarget<'_>, column: &[u8],
    ) -> Result<Option<Constraint>, Error> {
        Ok(self.writer().read.requirements(target.oid())?.into_iter()
            .find(|(attr, _)| attr.attname.as_bytes() == column)
            .map(|(_, row)| row))
    }

    /// SET on an existing requirement validates its entire subtree. A new
    /// parent requirement cannot silently validate another parent's child.
    pub fn existing_not_null(
        &self, root: ColumnTarget<'_>, target: ColumnTarget<'_>, column: &[u8], only: bool,
    ) -> Result<Option<Oid>, Error> {
        let Some(row) = self.column_requirement(target, column)? else { return Ok(None) };
        if row.connoinherit != 0 && !only {
            return Err(Error::SetNotNullInheritance(row.conname, target.name().into()));
        }
        if row.convalidated == 0 {
            if target.oid() != root.oid() && self.column_requirement(root, column)?.is_none() {
                return Err(Error::UnvalidatedNotNull(row.conname, target.name().into()));
            }
            if only && row.connoinherit == 0
                && !self.writer().read.children::<Inheritance>(Oid(2187), target.oid())?.is_empty()
            {
                return Err(Error::OnlyConstraintValidation);
            }
        }
        Ok(Some(row.oid))
    }

    pub fn check_identity_requirement(
        &self, target: ColumnTarget<'_>, column: &[u8],
    ) -> Result<(), Error> {
        if let Some(row) = self.column_requirement(target, column)?.filter(|c| c.convalidated == 0) {
            return Err(Error::UnvalidatedNotNull(row.conname, target.name().into()));
        }
        Ok(())
    }

    pub fn check_primary_requirements(
        &self, target: ColumnTarget<'_>, keys: &[Vec<u8>],
    ) -> Result<(), Error> {
        if keys.is_empty() {
            return Ok(());
        }
        for (attr, row) in self.writer().read.requirements(target.oid())? {
            if (row.connoinherit != 0 || row.convalidated == 0)
                && keys.iter().any(|key| key.as_slice() == attr.attname.as_bytes())
            {
                if target.ordinary() && target.inherited() && row.connoinherit != 0 {
                    return Err(Error::NotNullInheritance(row.conname, target.name().into()));
                }
                return Err(Error::PrimaryNotNull {
                    column: attr.attname,
                    table: target.name().into(),
                    constraint: row.conname,
                    no_inherit: row.connoinherit != 0,
                });
            }
        }
        Ok(())
    }

    /// Read once after staging the parent so generated and explicitly named
    /// constraints propagate identically, including after a column rename.
    pub fn inherited_requirements(
        &self,
        parent: &PartitionEdit,
    ) -> Result<Vec<NotNullName>, Error> {
        self.requirement_names(parent.parent.oid)
    }

    pub fn requirement_names(&self, parent: Oid) -> Result<Vec<NotNullName>, Error> {
        Ok(self
            .writer()
            .read
            .requirements(parent)?
            .into_iter()
            .map(|(attr, row)| NotNullName {
                validated: row.convalidated != 0,
                no_inherit: row.connoinherit != 0,
                column: attr.attname.into_bytes(),
                constraint: row.conname,
            })
            .collect())
    }

    /// Removing a parent's requirement does not drop a child's local one.
    pub fn retain_local_requirements(
        &self,
        child: ColumnTarget<'_>,
        schema: &mut VersionedColumns,
        owner: &VersionedColumns,
    ) -> Result<(), Error> {
        let old = child.schema;
        if !old
            .columns
            .iter()
            .zip(&schema.columns)
            .any(|(before, after)| {
                before.lifetime.contains(old.generation)
                    && !before.definition.nullable
                    && after.lifetime.contains(schema.generation)
                    && after.definition.nullable
            })
        {
            return Ok(());
        }
        for (attr, row) in self.writer().read.requirements(child.oid())? {
            let column = schema
                .columns
                .iter_mut()
                .find(|column| column.definition.storage.id == attr._id as u64)
                .ok_or(Error::InvalidCatalog)?;
            if row.conislocal != 0
                || owner.columns.iter().any(|c| {
                    c.lifetime.contains(owner.generation)
                        && !c.definition.nullable
                        && c.definition.name == column.definition.name
                })
            {
                column.definition.nullable = false;
            }
        }
        Ok(())
    }
}

/// Joining an existing table must preserve guarantees already made by
/// the parent. A child may use a different name for the same requirement.
pub(super) fn check_membership(
    table: &str, child: &Constraint, parent_validated: bool,
) -> Result<(), Error> {
    let kind = if child.connoinherit != 0 {
        "non-inherited"
    } else if parent_validated && child.conenforced != 0 && child.convalidated == 0 {
        "NOT VALID"
    } else {
        return Ok(());
    };
    Err(Error::InheritanceConflict {
        constraint: child.conname.clone(), kind, table: table.into(),
    })
}

pub(super) enum Membership {
    Attach,
    Detach,
    Alter,
}

impl Writer<'_> {
    pub(super) fn reconcile_requirements(
        self,
        child: Oid,
        schema: &VersionedColumns,
        names: &[NotNullName],
        action: Membership,
    ) -> Result<(), Error> {
        // pg_attribute still carries pre-ALTER names. Match the parent's
        // new names to the target layout, then use stable IDs on old rows.
        let names: std::collections::BTreeMap<_, _> =
            names.iter().map(|n| (n.column.as_slice(), n.validated)).collect();
        let required: std::collections::BTreeMap<_, _> = schema
            .columns
            .iter()
            .filter(|c| c.lifetime.contains(schema.generation))
            .filter_map(|c| Some((c.definition.id, *names.get(c.definition.name.as_slice())?)))
            .collect();
        let table = if matches!(action, Membership::Attach) {
            Some(self.read.require::<Class>(child)?)
        } else {
            None
        };
        for (attr, row) in self.read.requirements(child)? {
            let parent = required.get(&attr._id);
            let inherited = parent.is_some();
            if let (Some(table), Some(&validated)) = (&table, parent) {
                check_membership(&table.relname, &row, validated)?;
            }
            let (local, count) = match action {
                Membership::Detach => (1, 0),
                Membership::Attach => ((!inherited).into(), inherited.into()),
                Membership::Alter => (row.conislocal, inherited.into()),
            };
            if local == 0 && count == 0 {
                return Err(Error::InvalidCatalog);
            }
            if row.conislocal != local || row.coninhcount != count {
                let next = Constraint {
                    conislocal: local,
                    coninhcount: count,
                    ..row.clone()
                };
                self.change(Some(&row), Some(&next))?;
            }
        }
        Ok(())
    }
}
