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

//! Expose simple write inputs after the namespace for RETURNING has been bound.
use crate::logical_plan::{Scope, SourceAction, scope::Operand};
use query::{ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, Source};

pub(super) fn rewrite(
    scope: &mut Scope<'_>,
    action: SourceAction,
    evaluator: &dyn crate::ExpressionEvaluator,
) -> bool {
    match action {
        SourceAction::Insert => inline_values(scope, evaluator).is_some(),
        SourceAction::Update => {
            pull_read_source(scope);
            false
        }
        SourceAction::Delete => false,
    }
}

/// After binding RETURNING against the user's namespace, a simple CTE
/// projection can expose the underlying table and its access paths.
fn pull_read_source(q: &mut Scope<'_>) -> Option<()> {
    let [Operand::Scan(target), entry] = q.input.operands.as_mut_slice() else {
        return None;
    };
    let Operand::CommonTable { reference, .. } = entry else {
        return None;
    };
    let [def] = q.definitions.as_mut_slice() else {
        return None;
    };
    if reference.levels != 0 || reference.index != 0 || def.materialized {
        return None;
    }
    let source = &mut def.plan;
    if !q.apply.is_empty()
        || !source.predicates.is_empty()
        || source.input.set.is_some()
        || !source.order.is_empty()
        || source.limit.is_some()
        || source.group.is_some()
        || source.output.distinct
        || source.input.lock.is_some()
        || !source.having.is_empty()
        || !source.apply.is_empty()
        || !source.definitions.is_empty()
    {
        return None;
    }
    let [Operand::Scan(table)] = source.input.operands.as_slice() else {
        return None;
    };
    if table.sampling.is_some() || table.snapshot.is_some() || table.id == sql_types::Oid::INVALID {
        return None;
    }

    let columns = source
        .output
        .columns
        .iter()
        .map(|p| {
            let Expr::Column(ColumnRef::Column(v)) = &p.expression else {
                return None;
            };
            let mut v = v.clone();
            v.relation = query::RelationIndex(1);
            Some(Expr::Column(ColumnRef::Column(v)))
        })
        .collect::<Option<Vec<_>>>()?;
    let mut valid = true;
    let mut map = |v: query::Var, levels: usize| {
        if levels != 0 || v.relation.0 != 1 {
            return None;
        }
        if let ColumnIdentity::Output(i) = v.identity {
            if let Some(field) = columns.get(i.0) {
                return Some(field.clone());
            }
        }
        valid = false;
        None
    };
    let mut expressions = q
        .output
        .columns
        .iter()
        .map(|p| p.expression.clone())
        .collect::<Vec<_>>();
    let mut filters = q.predicates.clone();
    for e in &mut expressions {
        e.substitute_columns(&mut map);
    }
    for filter in &mut filters {
        filter.substitute_columns(&mut map);
    }
    if !valid
        || q.input.joins.nodes.iter().any(
            |(_, node)| matches!(node,query::Source::Join{conditions,..} if !conditions.is_empty()),
        )
    {
        return None;
    }
    let Operand::Scan(mut table) = source.input.operands.pop()? else {
        unreachable!()
    };
    if table.name == target.alias.as_deref().unwrap_or(&target.name) && table.alias.is_none() {
        table.alias = Some(std::borrow::Cow::Owned(
            [table.name.as_slice(), b"_1"].concat(),
        ));
    }
    for (p, e) in q.output.columns.iter_mut().zip(expressions) {
        p.expression = e;
    }
    q.predicates = filters;
    q.input.operands[1] = Operand::Scan(table);
    q.definitions.clear();
    Some(())
}

// A one-row VALUES input has the same key for every anti-join probe.
// Inline immutable keys before constraint exclusion. A strict equality
// gives the action selector a reliable witness for a missing target.

fn inline_values(q: &mut Scope<'_>, evaluator: &dyn crate::ExpressionEvaluator) -> Option<()> {
    let [source, Operand::Scan(_)] = q.input.operands.as_slice() else {
        return None;
    };
    let cells = match source {
        Operand::Values {
            cells,
            single: true,
        } => cells.iter().collect::<Vec<_>>(),
        Operand::Derived {
            query,
            lateral: false,
            ..
        } if query.output.values_list
            && query.input.operands.is_empty()
            && query.input.set.is_none()
            && query.limit.is_none()
            && query.predicates.is_empty() =>
        {
            query
                .output
                .columns
                .iter()
                .map(|item| &item.expression)
                .collect()
        }
        _ => return None,
    };
    let id = q.input.joins.root_id()?;
    let (
        _,
        Source::Join {
            kind: kind @ JoinKind::Anti,
            conditions,
            ..
        },
    ) = q.input.joins.nodes.iter_mut().find(|(key, _)| *key == id)?
    else {
        return None;
    };
    let mut terms = conditions.clone();
    for predicate in &mut terms {
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(l)),
            right,
            operator,
            ..
        } = predicate
        else {
            return None;
        };
        let Expr::Column(ColumnRef::Column(r)) = right else {
            return None;
        };
        if crate::access::key_comparison(*operator) != Some(query::Comparison::Eq)
            || l.relation.0 != 1
            || r.relation.0 != 0
        {
            return None;
        }
        let ColumnIdentity::Output(query::OutputOrdinal(i)) = r.identity else {
            return None;
        };
        let cell = *cells.get(i)?;
        if !cell.is_immutable()
            || cell.try_return_type() != Some(&r.column_type.sql_type)
            || l.column_type.sql_type != r.column_type.sql_type
            || evaluator.constant_value(cell)?.is_null()
        {
            return None;
        }
        *right = cell.clone();
    }
    let Predicate::Compare { left, .. } = terms.first()? else {
        return None;
    };
    // Every match has a non-NULL key. Only the null-extended row can
    // trigger WHEN NOT MATCHED, even if several targets match the key.
    *kind = JoinKind::Left;
    q.predicates.insert(
        0,
        Predicate::NullTest {
            row_width: None,
            operand: left.clone(),
            negated: false,
        },
    );
    *conditions = terms;
    Some(())
}

/// A built-in comparison against a constant can also be evaluated on
/// the driver of an inner-join view. Keep the UPDATE recheck unchanged.
pub fn push_view_filter(
    plan: &mut crate::LogicalPlan<'_>,
    evaluator: &dyn crate::ExpressionEvaluator,
    driver_column: impl FnOnce(u64) -> Option<u64>,
) {
    let crate::LogicalOperator::Modify { command, .. } = &mut plan.root else {
        return;
    };
    let crate::logical_plan::Modification::Update {
        rows,
        driver_filter,
    } = command.as_mut()
    else {
        return;
    };
    let [
        test @ Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(column)),
            right,
            ..
        },
    ] = rows.filter.as_slice()
    else {
        return;
    };
    if column.relation.0 != 0
        || crate::access::key_comparison(*operator).is_none()
        || evaluator.constant_value(right).is_none()
    {
        return;
    }
    let Some(id) = column.catalog_id().and_then(|id| driver_column(id.0)) else {
        return;
    };
    let mut test = test.clone();
    if let Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(column)),
        ..
    } = &mut test
    {
        column.identity = ColumnIdentity::Catalog(query::CatalogColumnId(id));
    }
    *driver_filter = Some(Box::new(test));
}
