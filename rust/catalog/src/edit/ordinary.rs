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

//! Ordinary inheritance copies column definitions but retains a normal
//! dependency on every direct parent. A child still owns its data and keys.
use super::*;
use catalog_types::column_history::ColumnDefinition;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub struct Parents {
    pub copies: Vec<TableCopy>,
    pub columns: Vec<ColumnDefinition>,
    required: Vec<NotNullName>,
    local_required: BTreeSet<Vec<u8>>,
    pub local: BTreeSet<Vec<u8>>,
    conflicting_defaults: BTreeSet<Vec<u8>>,
    direct: BTreeSet<Oid>,
    counts: BTreeMap<Vec<u8>, i64>,
    checks: BTreeMap<String, i64>,
    local_checks: BTreeSet<String>,
    merged_checks: Vec<(usize, String, query::Expr)>,
    requirements: BTreeMap<Vec<u8>, i64>,
}

impl Parents {
    pub fn override_default(&mut self, column: &[u8]) {
        self.conflicting_defaults.remove(column);
    }

    /// Report conflicts in inherited column order, independent of the set's ordering.
    pub fn conflicting_default(&self) -> Option<&[u8]> {
        self.columns.iter().find(|c| self.conflicting_defaults.contains(&c.name))
            .map(|column| column.name.as_slice())
    }

    /// Keep the local definition and verify the parent's expression after
    /// it has been projected onto the child's final attribute numbers.
    pub fn merge_local_check(&mut self, name: &str) -> bool {
        for (slot, copy) in self.copies.iter_mut().enumerate() {
            if let Some(pos) = copy.checks.iter().position(|check| check.name == *name) {
                let check = copy.checks.remove(pos);
                let (key, expr) = (check.name, check.expression);
                self.local_checks.insert(key.clone());
                self.merged_checks.push((slot, key, expr));
                return true;
            }
        }
        false
    }

    /// The local constraint supplies the name and comment. A parent still
    /// contributes to coninhcount when both require the same column.
    pub fn merge_requirements(&mut self, local: &mut Vec<NotNullName>) {
        self.local_required.extend(local.iter().map(|n| n.column.clone()));
        let mut names: BTreeSet<_> = local.iter().map(|n| n.constraint.clone()).collect();
        for mut inherited in self.required.drain(..) {
            if self.local_required.contains(&inherited.column) { continue; }
            // A name inherited for another column is already taken. Let
            // the child's normal allocator choose a unique constraint name.
            if !names.insert(inherited.constraint.clone()) {
                inherited.constraint.clear();
            }
            local.push(inherited);
        }
    }

    pub fn add(&mut self, mut copy: TableCopy) -> Result<(), Error> {
        if !self
            .direct
            .insert(copy.source.ok_or(Error::InvalidCatalog)?)
        {
            return Err(Error::DuplicateColumn);
        }
        for required in &copy.not_null {
            if required.no_inherit {
                let column = copy.columns.iter_mut().find(|c| c.name == required.column)
                    .ok_or(Error::InvalidCatalog)?;
                column.nullable = true;
            }
        }
        copy.not_null.retain(|n| !n.no_inherit);
        for mut def in std::mem::take(&mut copy.columns) {
            *self.counts.entry(def.name.clone()).or_default() += 1;
            if let Some(old) = self.columns.iter_mut().find(|c| c.name == def.name) {
                if old.sql_type != def.sql_type
                    || old.storage.virtual_only != def.storage.virtual_only
                {
                    return Err(Error::InvalidColumnDefinition);
                }
                old.nullable &= def.nullable;
                if def.storage.has_current_default {
                    if old.storage.has_current_default
                        && old.storage.current_default != def.storage.current_default
                    {
                        // An explicit child DEFAULT can still resolve the conflict.
                        self.conflicting_defaults.insert(def.name.clone());
                    }
                    old.storage.has_current_default = true;
                    old.storage.current_default_is_expression =
                        def.storage.current_default_is_expression;
                    old.storage.current_default = def.storage.current_default;
                }
            } else {
                def.id = catalog_types::change::FIRST_USER_COLUMN_ID + self.columns.len() as i64;
                def.storage.id = def.id.try_into()?;
                self.columns.push(def);
            }
        }
        for required in std::mem::take(&mut copy.not_null) {
            let count = self
                .requirements
                .entry(required.column.clone())
                .or_default();
            *count += 1;
            if *count == 1 {
                self.required.push(required);
            }
        }
        copy.checks.retain(|check| {
            let (name, expr) = (&check.name, &check.expression);
            if check.no_inherit {
                return false;
            }
            let count = self.checks.entry(name.clone()).or_default();
            *count += 1;
            if *count > 1 {
                if check.enforced {
                    if let Some(first) = self.copies.iter_mut().flat_map(|c| &mut c.checks).find(|c| c.name == *name) {
                        first.enforced = true;
                    }
                }
                self.merged_checks
                    .push((self.copies.len(), name.clone(), expr.clone()));
            }
            *count == 1
        });
        self.copies.push(copy);
        Ok(())
    }
}

impl CatalogEdit<'_> {
    pub fn ordinary_parent(&self, name: TableName<'_>) -> Result<TableCopy, Error> {
        let parent = self.lock_class(name, "r", catalog_storage::ObjectLockMode::ShareUpdateExclusive)?;
        if parent.relispartition != 0 {
            return Err(Error::PartitionMembership(format!(r#"cannot inherit from partition "{}""#, parent.relname)));
        }
        if parent.oid < Oid(crate::FIRST) {
            return Err(Error::WrongObjectType);
        }
        self.copy_columns(
            &parent,
            LikeOptions {
                defaults: true,
                constraints: true,
                indexes: false,
                generated: true,
                identity: false,
                comments: false,
                statistics: false,
                storage: true,
                compression: true,
            },
        )
    }

    pub fn link_parents(&self, name: TableName<'_>, parents: &Parents) -> Result<(), Error> {
        let child = self.lock_class(name, "r", catalog_storage::ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        // Attribute numbers may differ between parents. Compare stored
        // expressions only after mapping each one to the new child.
        if !parents.merged_checks.is_empty() {
            let resolver = w.read.resolver();
            let target = resolver
                .relation(name)?
                .ok_or(Error::TableNotFound)?
                .open()?;
            let checks = w.read.children::<Constraint>(Oid(2665), child.oid)?;
            for (slot, key, expr) in &parents.merged_checks {
                let row = checks
                    .iter()
                    .find(|c| c.conname == *key)
                    .ok_or(Error::InvalidCatalog)?;
                let projected = self.project_copy(&parents.copies[*slot], &target, expr)?;
                let (bytes, _) =
                    query::codec::encode_expressions(child.oid, vec![projected], &resolver)
                        .map_err(|_| Error::InvalidCatalog)?;
                if row.connoinherit != 0 || row.conbin.as_deref().map(str::as_bytes) != Some(&bytes) {
                    return Err(Error::DuplicateConstraint(key.clone(), child.relname.clone()));
                }
            }
        }
        for (i, source) in parents.copies.iter().enumerate() {
            let oid = source.source.ok_or(Error::InvalidCatalog)?;
            let parent = w.read.require::<Class>(oid)?;
            if parent.relpersistence == "t" && child.relpersistence != "t" {
                return Err(Error::TemporaryParent(parent.relname));
            }
            w.link_ordinary_parent(&child, &parent, (i + 1).try_into()?)?;
        }
        for old in w.read.attributes(child.oid)? {
            let Some(count) = parents.counts.get(old.attname.as_bytes()) else {
                continue;
            };
            let mut attr = old.clone();
            attr.attinhcount = *count;
            attr.attislocal = parents.local.contains(attr.attname.as_bytes()).into();
            w.change(Some(&old), Some(&attr))?;
        }
        for old in w.read.children::<Constraint>(Oid(2665), child.oid)? {
            let count = match old.contype.as_str() {
                "c" => parents.checks.get(&old.conname),
                "n" => parents
                    .requirements
                    .get(w.read.required_column(&old)?.attname.as_bytes()),
                _ => None,
            };
            if let Some(count) = count {
                let mut next = old.clone();
                next.coninhcount = *count;
                next.conislocal = match old.contype.as_str() {
                    "c" => parents.local_checks.contains(&old.conname),
                    "n" => parents.local_required.contains(w.read.required_column(&old)?.attname.as_bytes()),
                    _ => false,
                }.into();
                w.change(Some(&old), Some(&next))?;
            }
        }
        Ok(())
    }
}

impl ColumnTarget<'_> {
    pub fn ordinary(&self) -> bool {
        self.class.relkind == "r" && self.class.relispartition == 0
    }
}

impl CatalogEdit<'_> {
    // Renames and type changes must reach every parent contributing
    // the attribute, including both sides of a diamond.
    pub fn check_column_parents(
        &self,
        owner: Oid,
        name: &str,
        affected: &BTreeSet<Oid>,
    ) -> Result<(), Error> {
        let read = self.writer().read;
        for edge in read.inheritance_links(owner)? {
            if !affected.contains(&edge.inhparent)
                && read
                    .lookup::<Attribute>(Oid(2658), &relation_name_key(edge.inhparent, name))?
                    .is_some_and(|a| a.attisdropped == 0 && a.attnum > 0)
            {
                return Err(Error::InheritedColumn(name.into()));
            }
        }
        Ok(())
    }

    /// A recursive drop removes one contribution to the child's CHECK for
    /// each direct parent whose own definition is actually being dropped.
    pub fn check_follows_drop(
        &self,
        target: ColumnTarget<'_>,
        address: ObjectAddress,
        dropped: &BTreeSet<Oid>,
    ) -> Result<bool, Error> {
        if !target.ordinary() || !target.inherited() {
            return Ok(true);
        }
        let read = self.writer().read;
        let row = read.require::<Constraint>(address.object_id)?;
        let removed = read.inheritance_links(target.oid())?.into_iter()
            .filter(|edge| dropped.contains(&edge.inhparent)).count();
        Ok(row.conislocal == 0 && usize::try_from(row.coninhcount)? == removed)
    }

    /// Recursion stops below a child that already defines the added column.
    pub fn adding_parents(&self, target: ColumnTarget<'_>, added: &BTreeSet<Oid>) -> Result<usize, Error> {
        Ok(self.writer().read.inheritance_links(target.oid())?
            .iter().filter(|link| added.contains(&link.inhparent)).count())
    }

    pub fn column_follows_drop(
        &self,
        target: ColumnTarget<'_>,
        name: &[u8],
        dropped: &BTreeSet<Oid>,
    ) -> Result<bool, Error> {
        if !target.ordinary() {
            return Ok(true);
        }
        let read = self.writer().read;
        let name = std::str::from_utf8(name).map_err(|_| Error::MissingColumn)?;
        let Some(attr) =
            read.lookup::<Attribute>(Oid(2658), &relation_name_key(target.oid(), name))?
        else {
            return Ok(true);
        };
        if attr.attinhcount == 0 {
            return Ok(true);
        }
        if !target.inherited() {
            return Err(Error::InheritedColumn(name.into()));
        }
        if attr.attislocal != 0 {
            return Ok(false);
        }
        for edge in read.inheritance_links(target.oid())? {
            if !dropped.contains(&edge.inhparent)
                && read
                    .lookup::<Attribute>(Oid(2658), &relation_name_key(edge.inhparent, name))?
                    .is_some()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // Run after all layouts have been staged. In a diamond, both paths may
    // lose a column, or just one path if a parent retains a local definition.
    pub fn reconcile_ordinary(
        &self,
        child: Oid,
        existing: &BTreeMap<u64, bool>,
        retained_columns: &[Vec<u8>],
        merged: &mut Vec<String>,
    ) -> Result<(), Error> {
        let w = self.writer();
        let mut counts = BTreeMap::<String, i64>::new();
        let mut required = BTreeMap::<String, i64>::new();
        let mut checks = BTreeMap::<String, i64>::new();
        for link in w.read.inheritance_links(child)? {
            for a in w
                .read
                .attributes(link.inhparent)?
                .into_iter()
                .filter(|a| a.attisdropped == 0)
            {
                *counts.entry(a.attname).or_default() += 1;
            }
            for c in w.read.children::<Constraint>(Oid(2665), link.inhparent)? {
                if c.contype == "n" && c.connoinherit == 0 {
                    *required.entry(w.read.required_column(&c)?.attname).or_default() += 1;
                }
                if c.contype == "c" && c.connoinherit == 0 {
                    *checks.entry(c.conname).or_default() += 1;
                }
            }
        }
        for old in w
            .read
            .attributes(child)?
            .into_iter()
            .filter(|a| a.attisdropped == 0)
        {
            let mut next = old.clone();
            next.attinhcount = counts.remove(&old.attname).unwrap_or_default();
            if next.attinhcount > 0 && !existing.contains_key(&(old._id as u64)) {
                next.attislocal = 0;
            }
            // ONLY transfers ownership to the immediate child, even when
            // another parent still contributes a definition.
            if old.attinhcount > next.attinhcount && retained_columns.iter().any(|c| c == old.attname.as_bytes()) {
                next.attislocal = 1;
            }
            if next.attinhcount == 0 && next.attislocal == 0 {
                return Err(Error::InvalidColumnDefinition);
            }
            if next != old {
                w.change(Some(&old), Some(&next))?;
            }
        }
        if !counts.is_empty() {
            return Err(Error::InvalidColumnDefinition);
        }
        for old in w.read.children::<Constraint>(Oid(2665), child)? {
            let mut next = old.clone();
            let mut was_required = false;
            next.coninhcount = match old.contype.as_str() {
                "c" => checks.remove(&old.conname),
                "n" => {
                    let attr = w.read.required_column(&old)?;
                    was_required = existing.get(&(attr._id as u64)) == Some(&true);
                    required.remove(&attr.attname)
                }
                _ => continue,
            }
            .unwrap_or_default();
            // A newly propagated CHECK can arrive through multiple parents.
            // The first path creates it and subsequent paths merge into it.
            if old.contype == "c" && old.coninhcount == 0 {
                for _ in 1..next.coninhcount {
                    merged.push(old.conname.clone());
                }
            }
            // A retained NOT NULL becomes local when a parent stops
            // propagating it, even if another parent still requires it.
            if next.coninhcount < old.coninhcount && (next.coninhcount == 0 || old.contype == "n") {
                next.conislocal = 1;
            } else if next.coninhcount > 0 && old.coninhcount == 0 && !was_required {
                next.conislocal = 0;
            }
            if next != old {
                w.change(Some(&old), Some(&next))?;
            }
        }
        if !required.is_empty() || !checks.is_empty() {
            return Err(Error::InvalidColumnDefinition);
        }
        Ok(())
    }
}
