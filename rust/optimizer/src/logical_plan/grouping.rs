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

//! Grouping transformations on already checked queries.

use query::{ColumnRef, Expr, Query, SortKey};

// A dependent value is constant within a group. Carry it through the
// existing group-key slots after binding and view dependency collection,
// without changing the original key numbers used by GROUPING().
pub(super) fn add_dependent_keys(query: &mut Query<'_>) {
    let Some(group) = &mut query.grouping else {
        return;
    };
    if group.dependencies.is_empty() {
        return;
    }
    let keys = group
        .keys
        .iter()
        .map(|key| match &key.expression {
            Expr::OutputRef { index, .. } => &query.projection[index.0].expression,
            key => key,
        })
        .collect::<Vec<_>>();
    let mut extra = Vec::new();
    let mut collect = |expr: &Expr| {
        let Ok(()) = expr.try_for_each_ungrouped(&keys, &mut |var| {
            if group.dependencies.iter().any(|(id, _)| *id == var.relation) {
                let column = Expr::Column(ColumnRef::Column(var.clone()));
                if !extra.contains(&column) {
                    extra.push(column);
                }
            }
            Ok::<_, std::convert::Infallible>(())
        });
    };
    for item in &query.projection {
        collect(&item.expression);
    }
    for key in &query.order {
        collect(&key.expression);
    }
    for predicate in &query.having {
        predicate.for_each_child(&mut collect);
    }
    for expression in extra {
        for set in &mut group.sets {
            set.push(group.keys.len());
        }
        group.keys.push(SortKey {
            comparison: sql_types::query::SortComparison::Default,
            expression,
            descending: false,
            nulls_first: false,
        });
    }
}

pub(crate) fn needs_row(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Column(_) | Expr::Aggregate(_) | Expr::Window(_) | Expr::Subquery { .. }
    ) || expr.any_child(needs_row)
}
