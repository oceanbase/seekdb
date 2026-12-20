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
use catalog_storage::ObjectLockMode;
use std::collections::BTreeSet;

impl CatalogEdit<'_> {
    pub fn rename_index(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        to: &str,
        mode: ObjectLockMode,
    ) -> Result<(), Error> {
        let index = self.lock_definition(name, &["i", "I"], mode)?;
        if index.oid != expected.oid || index._revision != i64::try_from(expected.revision.get())? {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        let writer = self.writer();
        let entry = writer.read.require::<IndexEntry>(index.oid)?;
        self.rename_index_class(&index, name.schema, to)?;
        // A referencing foreign key also has conindid set, but does not
        // own the index and must keep its independently chosen name.
        let constraints = writer
            .read
            .children::<Constraint>(Oid(2665), entry.indrelid)?;
        if let Some(owner) = constraints.iter().find(|row| {
            row.conindid == index.oid && matches!(row.contype.as_str(), "p" | "u" | "x")
        }) {
            writer.rename_constraint_row(owner, &constraints, to)?;
        }
        writer.invalidate_relation(entry.indrelid)
    }

    fn rename_index_class(&self, index: &Class, schema: &str, to: &str) -> Result<(), Error> {
        self.require_vacant_name(TableName { schema, table: to })?;
        let next = Class {
            relname: to.into(),
            ..index.clone()
        };
        self.writer().change(Some(index), Some(&next))
    }

    pub fn rename_domain_constraint(&self, oid: Oid, from: &str, to: &str) -> Result<(), Error> {
        check_name(to)?;
        let domain = self.owned_scalar_type(oid, true)?;
        let w = self.writer();
        let row = self.domain_constraint(&domain, from)?;
        let siblings = w.read.children::<Constraint>(Oid(2666), oid)?;
        w.rename_constraint_row(&row, &siblings, to).map_err(|e| match e {
            Error::ConstraintExists => Error::DuplicateDomainConstraint(to.into(), domain.typname),
            other => other,
        })?;
        w.invalidate_domain_users(oid)
    }

    pub fn rename_constraint(
        &self,
        table: TableName<'_>,
        expected: RelationVersion,
        from: &str,
        to: &str,
        only: bool,
    ) -> Result<(), Error> {
        check_name(to)?;
        let mode = ObjectLockMode::AccessExclusive;
        let root = self.lock_alteration_root(table, expected, mode)?;
        let writer = self.writer();
        let read = writer.read;
        let constraints = read.children::<Constraint>(Oid(2665), root.oid)?;
        let owner = constraints
            .iter()
            .find(|row| row.conname == from)
            .ok_or(Error::ConstraintNotFound)?;
        if owner.coninhcount != 0 {
            return Err(Error::RenameInheritedConstraint(from.into()));
        }
        if matches!(owner.contype.as_str(), "p" | "u" | "x") {
            let class = read.require::<Class>(owner.conindid)?;
            let index = self.lock_definition(
                TableName {
                    schema: table.schema,
                    table: &class.relname,
                },
                &["i", "I"],
                mode,
            )?;
            if index.oid != class.oid {
                return Err(Error::InvalidCatalog);
            }
            self.rename_index_class(&index, table.schema, to)?;
        }
        if matches!(owner.contype.as_str(), "c" | "n") && owner.connoinherit == 0 {
            let tree = self.lock_hierarchy(root, mode)?;
            if only && tree.len() > 1 {
                return Err(Error::RenameConstraintOnly(from.into()));
            }
            let family: BTreeSet<_> = tree.iter().map(|class| class.oid).collect();
            for child in tree.iter().skip(1) {
                let siblings = read.children::<Constraint>(Oid(2665), child.oid)?;
                let inherited = siblings
                    .iter()
                    .find(|row| row.conname == from && row.contype == owner.contype)
                    .ok_or(Error::ConstraintNotFound)?;
                // A diamond contributes both parent edges, but a parent
                // outside this ALTER would retain the old constraint name.
                let parents = read
                    .inheritance_links(child.oid)?
                    .iter()
                    .filter(|link| family.contains(&link.inhparent))
                    .count();
                if inherited.coninhcount > parents as i64 {
                    return Err(Error::RenameInheritedConstraint(from.into()));
                }
                writer.rename_constraint_row(inherited, &siblings, to)?;
                writer.invalidate_relation(child.oid)?;
            }
        }
        writer.rename_constraint_row(owner, &constraints, to)?;
        writer.invalidate_relation(owner.conrelid)
    }
}

impl Writer<'_> {
    fn rename_constraint_row(
        self,
        row: &Constraint,
        siblings: &[Constraint],
        to: &str,
    ) -> Result<(), Error> {
        if siblings.iter().any(|other| other.conname == to) {
            return Err(Error::ConstraintExists);
        }
        let next = Constraint {
            conname: to.into(),
            ..row.clone()
        };
        self.change(Some(row), Some(&next))
    }
}
