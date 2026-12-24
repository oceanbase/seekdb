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
use query::{codec::Oid, dml_rule::Action, ColumnRef, DmlRule, Expr};

pub trait View {
    fn relation(&self) -> Oid;
    fn column(&self, id: u64) -> Option<&Expr>;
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

pub(super) fn merge<T, V: View>(
    rules: &mut Vec<DmlRule<Action<T>>>,
    mut layer: Vec<DmlRule<Action<T>>>,
    views: &[V],
) -> Result<(), Failure> {
    for rule in &mut layer {
        project_rule(rule, views)?;
    }
    // A redirect reaches the base through its action, never twice.
    if layer.iter().any(DmlRule::replaces_original) {
        rules.clear();
    }
    rules.append(&mut layer);
    Ok(())
}

/// Event columns use the namespace of the view where the rule was
/// declared. Project only those columns through the inner views. The
/// destination of an UPDATE or DELETE keeps its own namespace.
fn project_rule<T, V: View>(rule: &mut DmlRule<Action<T>>, views: &[V]) -> Result<(), Failure> {
    let mut invalid = false;
    let mut project = |expr: &mut Expr| {
        expr.substitute_columns(&mut |var, _| {
            if var.relation == query::dml_rule::TARGET {
                return None;
            }
            let Some(mut field) = var.catalog_id().and_then(|id| base_field(views, id.0)) else {
                invalid = true;
                return None;
            };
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
