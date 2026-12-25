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

//! Lower an automatic view write one layer at a time. Every expression
//! leaving a layer refers to that view's immediate source.

use query::{
    codec::Oid, Assignment, AssignmentValue, BoundWrite, CatalogColumnId, Expr, Predicate, ViewCheckOption,
    ViewColumn,
};
use std::collections::BTreeSet;

#[derive(Clone)]
pub struct ViewProjection {
    pub name: String,
    pub columns: Vec<ViewColumn>,
    pub filter: Vec<Predicate>,
    pub check: Option<ViewCheckOption>,
    pub defaults: Vec<Assignment>,
}

pub enum ViewFilter {
    /// The optimizer decides which predicates may precede the view filter.
    Apply { barrier: bool, inexpensive: fn(&Predicate, bool) -> bool },
    /// A join or MERGE already selected these rows through the view.
    Preselected,
    /// An arbiter must find even hidden rows. Check visibility separately.
    Conflict,
}

#[derive(Default)]
pub struct ViewChecks {
    cascade: bool,
    pub options: Vec<(String, Vec<Expr>)>,
    pub visibility: Vec<(String, Vec<Expr>)>,
}

#[derive(Debug)]
pub enum WriteViewError {
    InvalidColumn,
    UnsupportedReference,
    ReadOnly { slot: usize, reason: &'static str },
    Duplicate(u64),
    Generated(u64),
}

impl ViewProjection {
    fn field(&self, id: u64) -> Option<&ViewColumn> {
        self.columns.get(id.checked_sub(1)? as usize)
    }

    /// Column IDs are local to a physical table. Rebind the bottom
    /// projection by inherited attribute identity, including its predicates.
    pub fn retarget<E>(
        &mut self,
        map: impl Fn(u64) -> Result<u64, E>,
        unsupported: impl FnOnce() -> E,
    ) -> Result<(), E> {
        let mut invalid = false;
        let mut replace = |mut var: query::Var, level| {
            let id = var.catalog_id().and_then(|id| map(id.0).ok());
            invalid |= level != 0 || var.relation.0 != 0 || id.is_none();
            var.identity = query::ColumnIdentity::Catalog(CatalogColumnId(id?));
            Some(Expr::Column(query::ColumnRef::Column(var)))
        };
        for column in &mut self.columns {
            if let Ok(id) = column.target {
                column.target = Ok(map(id)?);
            }
            column.expression.substitute_columns(&mut replace);
        }
        for predicate in &mut self.filter {
            predicate.substitute_columns(&mut replace);
        }
        if invalid {
            return Err(unsupported());
        }
        Ok(())
    }

    /// Resolve the same chain for EXPLAIN and ON CONFLICT as for the write.
    pub fn base_field(layers: &[impl AsRef<Self>], id: u64) -> Option<Expr> {
        let (outer, rest) = layers.split_last()?;
        let mut expr = outer.as_ref().field(id)?.expression.clone();
        if !rest.is_empty() {
            let mut invalid = false;
            expr.substitute_columns(&mut |var, level| {
                let replacement = var
                    .catalog_id()
                    .filter(|_| level == 0 && var.relation.0 == 0)
                    .and_then(|id| Self::base_field(rest, id.0));
                invalid |= replacement.is_none();
                replacement
            });
            if invalid {
                return None;
            }
        }
        Some(expr)
    }

    pub fn base_id(layers: &[impl AsRef<Self>], mut id: u64) -> Option<u64> {
        for layer in layers.iter().rev() {
            id = layer.as_ref().field(id)?.target.ok()?;
        }
        Some(id)
    }

    /// Rewrite existing expressions before introducing defaults and filters
    /// that already refer to the source. SQL authorizes the resulting column
    /// references and function calls before proceeding to the next layer.
    pub fn project(
        &self,
        write: &mut BoundWrite,
        checks: &mut ViewChecks,
        mode: ViewFilter,
        generated: impl Fn(u64) -> Option<bool>,
    ) -> Result<BTreeSet<Oid>, WriteViewError> {
        let mut calls = BTreeSet::new();
        self.substitute(write, checks, &mut calls)?;

        let conditions = || {
            let tests = self.filter.iter().cloned().map(|p| Expr::Predicate(Box::new(p))).collect();
            (self.name.clone(), tests)
        };
        if !matches!(write, BoundWrite::Delete(_)) {
            // CASCADED reaches inner views even through an unfiltered layer.
            checks.cascade |= self.check == Some(ViewCheckOption::Cascaded);
            if (checks.cascade || self.check.is_some()) && !self.filter.is_empty() {
                checks.options.push(conditions());
            }
        }
        let filter = match write {
            BoundWrite::Insert(insert) => {
                for row in &mut insert.rows {
                    self.assignments(row, true, &generated, &mut calls)?;
                }
                return Ok(calls);
            }
            BoundWrite::Update(update) => &mut update.filter,
            BoundWrite::Delete(delete) => &mut delete.filter,
        };
        for predicate in &self.filter {
            predicate.for_each_child(|expr| calls.extend(expr.called_functions()));
        }
        match mode {
            ViewFilter::Conflict => checks.visibility.push(conditions()),
            ViewFilter::Preselected => {}
            ViewFilter::Apply { barrier, inexpensive } => {
                let later: Vec<_> = filter.extract_if(.., |p| !inexpensive(p, barrier)).collect();
                filter.extend(self.filter.iter().cloned());
                filter.extend(later);
            }
        }
        if let BoundWrite::Update(update) = write {
            self.assignments(&mut update.assignments, false, &generated, &mut calls)?;
        }
        Ok(calls)
    }

    fn substitute(
        &self,
        write: &mut BoundWrite,
        checks: &mut ViewChecks,
        calls: &mut BTreeSet<Oid>,
    ) -> Result<(), WriteViewError> {
        let mut invalid = false;
        let mut replace = |var: query::Var, levels: usize| {
            let field = var
                .catalog_id()
                .filter(|_| levels == 0 && var.relation.0 == 0)
                .and_then(|id| self.field(id.0));
            let Some(field) = field else {
                invalid = true;
                return None;
            };
            calls.extend(field.expression.called_functions());
            Some(field.expression.clone())
        };
        for (_, conditions) in checks.options.iter_mut().chain(&mut checks.visibility) {
            for expr in conditions {
                expr.substitute_columns(&mut replace);
            }
        }
        if !matches!(write, BoundWrite::Insert(_)) {
            write.for_each_expr_mut(|expr| expr.substitute_columns(&mut replace));
        }
        if invalid {
            return Err(WriteViewError::UnsupportedReference);
        }
        Ok(())
    }

    fn assignments(
        &self,
        row: &mut Vec<Assignment>,
        insert: bool,
        generated: &impl Fn(u64) -> Option<bool>,
        calls: &mut BTreeSet<Oid>,
    ) -> Result<(), WriteViewError> {
        use WriteViewError::*;
        for default in &self.defaults {
            match row.iter_mut().find(|a| a.column == default.column) {
                Some(item) if matches!(item.value, AssignmentValue::Default) => {
                    item.value = default.value.clone();
                }
                None if insert => row.push(default.clone()),
                _ => continue,
            }
            for expr in default.value.expressions() {
                calls.extend(expr.called_functions());
            }
        }

        let mut assigned = BTreeSet::new();
        for assignment in row {
            let column = assignment.column.0;
            let id = self
                .field(column)
                .ok_or(InvalidColumn)?
                .target
                .map_err(|reason| ReadOnly { slot: (column - 1) as usize, reason })?;
            if !assigned.insert(id) {
                return Err(Duplicate(id));
            }
            // UPDATE resolves DEFAULT on the named view. INSERT can inherit
            // a default from the next layer, including an identity column.
            if !insert && matches!(assignment.value, AssignmentValue::Default) {
                assignment.value = AssignmentValue::Scalar(Expr::Null);
            }
            if generated(id).ok_or(InvalidColumn)? && !matches!(assignment.value, AssignmentValue::Default) {
                return Err(Generated(id));
            }
            assignment.column = CatalogColumnId(id);
        }
        Ok(())
    }
}
