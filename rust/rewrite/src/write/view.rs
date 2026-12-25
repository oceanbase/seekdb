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

//! Translate event references through automatic view layers, from the
//! declaring view to the base table. The caller supplies column definitions.

use crate::Failure;
use query::{codec::Oid, dml_rule::Action, AssignmentValue, BoundWrite, ColumnRef, DmlRule, Expr};
use std::{collections::BTreeSet, sync::Arc};

/// A view INSERT may supply a column in one VALUES row and request
/// DEFAULT in another. Keep those omissions local to the declaring layer.
#[derive(Clone, Default)]
pub struct OmittedColumns(Option<Arc<BTreeSet<(usize, u64)>>>);

impl OmittedColumns {
    pub fn contains(&self, row: usize, column: u64) -> bool {
        self.0.as_ref().is_some_and(|missing| missing.contains(&(row, column)))
    }
}

pub(super) struct ScopedAction<T> {
    pub action: Action<T>,
    pub omitted: OmittedColumns,
}

pub trait View {
    fn relation(&self) -> Oid;
    fn column(&self, id: u64) -> Option<&Expr>;
    fn default_columns(&self) -> impl Iterator<Item = u64> {
        std::iter::empty()
    }
}

pub fn base_field<V: View>(layers: &[V], id: u64) -> Option<Expr> {
    let (outer, rest) = layers.split_last()?;
    let mut expr = outer.column(id)?.clone();
    if !rest.is_empty() {
        let mut invalid = false;
        expr.substitute_columns(&mut |var, level| {
            let replacement = var
                .catalog_id()
                .filter(|_| level == 0 && var.relation == query::dml_rule::TARGET)
                .and_then(|id| base_field(rest, id.0));
            invalid |= replacement.is_none();
            replacement
        });
        if invalid {
            return None;
        }
    }
    Some(expr)
}

/// Follow the INSERT target list inward only as far as the declaring
/// view. Defaults on inner relations are not part of this view's NEW.
fn insert_columns<'a, V: View>(row: impl Iterator<Item = &'a query::Assignment>, views: &[V]) -> BTreeSet<u64> {
    let mut columns: BTreeSet<_> =
        row.filter(|item| !matches!(item.value, AssignmentValue::Default)).map(|item| item.column.0).collect();
    for (index, view) in views.iter().enumerate().rev() {
        columns.extend(view.default_columns());
        if index == 0 {
            break;
        }
        columns = columns
            .into_iter()
            .filter_map(|id| {
                let Expr::Column(ColumnRef::Column(var)) = view.column(id)? else { return None };
                Some(var.catalog_id()?.0)
            })
            .collect();
    }
    columns
}

#[derive(Default)]
struct InsertImage {
    supplied: Option<BTreeSet<u64>>,
    omitted: OmittedColumns,
}

impl InsertImage {
    fn bind<V: View>(statement: &BoundWrite, views: &[V], depth: usize) -> Result<Self, Failure> {
        let BoundWrite::Insert(insert) = statement else { return Ok(Self::default()) };
        let Some(index) = depth.checked_sub(1) else { return Ok(Self::default()) };
        let layers = &views[index..];
        // A column absent from all rows can become NULL in the rule itself.
        // Mixed DEFAULTs must instead be skipped by the image projection.
        let supplied = insert_columns(insert.rows.iter().flatten(), layers);
        let mut missing = BTreeSet::new();
        for (row_index, row) in insert.rows.iter().enumerate() {
            if insert.rows.len() == 1 || !row.iter().any(|a| matches!(a.value, AssignmentValue::Default)) {
                continue;
            }
            for &id in supplied.difference(&insert_columns(row.iter(), layers)) {
                let Some(Expr::Column(ColumnRef::Column(var))) = base_field(&views[..depth], id) else {
                    return Err(Failure::InvalidViewColumn);
                };
                missing.insert((row_index, var.catalog_id().ok_or(Failure::InvalidViewColumn)?.0));
            }
        }
        let omitted = OmittedColumns((!missing.is_empty()).then(|| Arc::new(missing)));
        Ok(Self { supplied: Some(supplied), omitted })
    }
}

pub(super) fn merge<T, V: View>(
    rules: &mut Vec<DmlRule<ScopedAction<T>>>,
    layer: Vec<DmlRule<Action<T>>>,
    views: &[V],
    depth: usize,
    statement: &BoundWrite,
) -> Result<(), Failure> {
    if layer.is_empty() {
        return Ok(());
    }
    // A redirect reaches the base through its action, never twice.
    if layer.iter().any(DmlRule::replaces_original) {
        rules.clear();
    }
    let InsertImage { supplied, omitted } = InsertImage::bind(statement, views, depth)?;
    for mut rule in layer {
        if depth > 0 {
            project_rule(&mut rule, &views[..depth], supplied.as_ref())?;
        }
        rules.push(rule.try_map_actions(|action| Ok(ScopedAction { action, omitted: omitted.clone() }))?);
    }
    Ok(())
}

/// Event columns use the namespace of the view where the rule was
/// declared. Project only those columns through the inner views. The
/// destination of an UPDATE or DELETE keeps its own namespace.
fn project_rule<T, V: View>(
    rule: &mut DmlRule<Action<T>>,
    views: &[V],
    supplied: Option<&BTreeSet<u64>>,
) -> Result<(), Failure> {
    let mut invalid = false;
    let mut project = |expr: &mut Expr| {
        expr.substitute_columns(&mut |var, _| {
            if var.relation == query::dml_rule::TARGET {
                return None;
            }
            let Some(id) = var.catalog_id() else {
                invalid = true;
                return None;
            };
            let id = id.0;
            let Some(mut field) = base_field(views, id) else {
                invalid = true;
                return None;
            };
            if var.relation == query::dml_rule::NEW && supplied.is_some_and(|columns| !columns.contains(&id)) {
                return Some(Expr::Null);
            }
            field.substitute_columns(&mut |mut column, _| {
                column.relation = var.relation;
                Some(Expr::Column(ColumnRef::Column(column)))
            });
            Some(field)
        });
    };
    if let Some(expr) = &mut rule.condition {
        project(expr);
    }
    for action in &mut rule.actions {
        if let Some(filter) = &mut action.filter {
            project(filter);
        }
        action.statement.for_each_expr_mut(&mut project);
    }
    if invalid {
        return Err(Failure::InvalidViewColumn);
    }
    Ok(())
}
