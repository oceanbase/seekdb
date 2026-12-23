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

//! Resolve expression dependencies once per ALTER, before publishing new
//! attribute types. Re-encode against the new attributes on the same transaction.
use super::*;
use crate::IndexPart;
use query::{codec, Expr};

/// Retain the constraint identity and referenced attributes when re-resolving
/// the operators of a stored expression against a new tuple layout.
pub struct StoredCheck {
    pub(super) row: Constraint,
    pub(super) refs: codec::References,
    pub sql: String,
}

impl StoredCheck {
    /// Rebinding a local declaration that also came from a parent
    /// reconciles the same two definitions as ADD CHECK.
    pub fn merged_name(&self) -> Option<&str> {
        (self.row.conislocal != 0 && self.row.coninhcount > 0).then_some(&self.row.conname)
    }
}

/// An index is a single dependency owner, including when more than
/// one key expression references a changed column.
pub struct StoredIndex {
    oid: Oid,
    refs: codec::References,
    pub sql: Vec<String>,
    expressions: Vec<Expr>,
}

pub struct StoredStatistics {
    oid: Oid,
    refs: codec::References,
    pub sql: Vec<String>,
}

#[derive(Default)]
pub struct AffectedExpressions {
    pub statistics: Vec<StoredStatistics>,
    pub checks: Vec<StoredCheck>,
    pub indexes: Vec<StoredIndex>,
}

impl TableEdit {
    /// The old index programs must not be compiled against the new row.
    pub fn binding_relation(&self) -> Result<crate::Relation, Error> {
        let mut table = self.table.clone();
        table.indexes.clear();
        Ok(table.into_descriptor()?.in_schema(&self.namespace))
    }
}

impl StoredIndex {
    pub fn bind(&mut self, catalog: &CatalogEdit<'_>, edit: &mut TableEdit, expressions: Vec<Expr>) -> Result<(), Error> {
        let index = edit
            .table
            .indexes
            .iter_mut()
            .find(|i| i.oid == self.oid)
            .ok_or(Error::InvalidCatalog)?;
        let mut values = expressions.iter();
        for part in &mut index.parts {
            if let IndexPart::Expression(_, order) = part {
                let value = values.next().ok_or(Error::InvalidCatalog)?.clone();
                *part = IndexPart::expression(catalog.writer().read, edit.before.oid, value, *order)?;
            }
        }
        if let Some(predicate) = &mut index.predicate {
            let value = values.next().ok_or(Error::InvalidCatalog)?;
            if value.sql_type() != Some(sql_types::postgres::Oid::BOOL.sql_type()) {
                return Err(Error::UnsupportedConstraint);
            }
            **predicate = value.clone();
        }
        if values.next().is_some() {
            return Err(Error::InvalidCatalog);
        }
        self.expressions = expressions;
        Ok(())
    }
}

impl CatalogEdit<'_> {
    pub fn stage_affected_expressions(
        &self,
        edit: ColumnTarget<'_>,
        impact: &RevisionDependencies,
    ) -> Result<AffectedExpressions, Error> {
        if impact.checks.is_empty() && impact.indexes.is_empty() && !impact.has_statistics_changes() {
            return Ok(AffectedExpressions::default());
        }
        let read = self.writer().read;
        let mut render = read.resolver().row_renderer(edit)?;
        let mut checks = Vec::new();
        // A DROP in this ALTER can remove a dependency after planning.
        for &oid in &impact.checks {
            let Some(row) = read.get::<Constraint>(oid)? else { continue };
            let (expr, refs) = read.check_expression(&row)?;
            let sql = render(&expr)?;
            checks.push(StoredCheck { row, refs, sql });
        }
        let mut result = AffectedExpressions {
            checks,
            indexes: Vec::new(),
            statistics: Vec::new(),
        };
        for &oid in &impact.statistics {
            let Some(row) = read.get::<Statistics>(oid)? else { continue };
            // Column-only statistics also become stale on a type change.
            self.lock_statistics(oid)?;
            self.writer().remove_statistics_data(oid)?;
            let (expressions, refs) = row.expressions(read)?;
            if expressions.is_empty() { continue; }
            let sql = expressions.iter().map(&mut render).collect::<Result<Vec<_>, _>>()?;
            result.statistics.push(StoredStatistics { oid, refs, sql });
        }
        for index in edit.indexes.iter().filter(|i| impact.indexes.contains(&i.oid)) {
            let expressions: Vec<_> = index
                .parts
                .iter()
                .filter_map(|part| match part {
                    IndexPart::Expression(e, _) => Some(e.value.clone()),
                    IndexPart::Column(_, _) | IndexPart::Included(_) => None,
                })
                .chain(index.predicate.as_deref().cloned())
                .collect();
            if expressions.is_empty() {
                continue;
            }
            let sql = expressions
                .iter()
                .map(&mut render)
                .collect::<Result<Vec<_>, _>>()?;
            let entry = read.require::<IndexEntry>(index.oid)?;
            let refs = codec::expression_references(entry.indrelid, expressions, &read.resolver())
                .map_err(|_| Error::InvalidCatalog)?;
            result.indexes.push(StoredIndex {
                oid: index.oid,
                refs,
                sql,
                expressions: Vec::new(),
            });
        }
        Ok(result)
    }

    pub fn replace_statistics_expressions(&self, stored: StoredStatistics, values: Vec<Expr>) -> Result<(), Error> {
        let writer = self.writer();
        let current = self.lock_statistics(stored.oid)?;
        let mut next = current.clone();
        let mut refs = codec::References::default();
        next.stxexprs = crate::expression::store_expressions(
            &writer.read.resolver(), current.stxrelid, values, &mut refs,
        )?;
        if refs != stored.refs {
            return Err(Error::UnsupportedConstraint);
        }
        if next != current {
            writer.change(Some(&current), Some(&next))?;
        }
        Ok(())
    }

    pub fn replace_index_expressions(&self, stored: StoredIndex) -> Result<(), Error> {
        let w = self.writer();
        // Staging the new layout may already have changed the key operator classes.
        let current = w.read.require::<IndexEntry>(stored.oid)?;
        let mut next = current.clone();
        let mut expressions = stored.expressions;
        let mut refs = codec::References::default();
        let resolver = w.read.resolver();
        if next.indpred.is_some() {
            let predicate = expressions.pop().ok_or(Error::InvalidCatalog)?;
            next.indpred = crate::expression::store_expressions(
                &resolver, next.indrelid, vec![predicate], &mut refs,
            )?;
        }
        next.indexprs = crate::expression::store_expressions(
            &resolver, next.indrelid, expressions, &mut refs,
        )?;
        if refs != stored.refs {
            return Err(Error::InvalidCatalog);
        }
        w.change(Some(&current), Some(&next))
    }
}
