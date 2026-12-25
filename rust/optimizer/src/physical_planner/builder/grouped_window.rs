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

//! A window over grouped input reads the result of HAVING, with one row per
//! group. Bind aggregate and group-key references to that derived row before
//! planning window sorts, the final target list, DISTINCT and LIMIT.
use super::*;
use query::{ColumnIdentity, ColumnRef, OutputOrdinal, RelationIndex, Var};

pub(super) fn needed(spec: &ProjectionSpec<'_>) -> bool {
    let mut targets = spec
        .projection
        .iter()
        .map(|t| &t.expression)
        .chain(spec.order.iter().map(|key| &key.expression));
    targets.clone().any(Expr::contains_window)
        && (!spec.group_keys.is_empty()
            || !spec.group_sets.is_empty()
            || !spec.having.is_empty()
            || targets.any(Expr::contains_aggregate))
}

fn target<'sql>(expression: Expr) -> TargetEntry<'sql> {
    TargetEntry {
        sql_type: expression.sql_type(),
        expression,
        source_name: Default::default(),
        original_name: None,
        display_name: Default::default(),
        explicit_alias: false,
        from_star: false,
        parameter_template: None,
    }
}

// Allocate each volatile aggregate and bind its result in the same visit.
// Equal calls can have different effects and must not read the first slot.
fn bind_input(expr: &mut Expr, inputs: &mut Vec<TargetEntry<'_>>) -> Result<(), PlanBuildError> {
    let existing = if matches!(expr, Expr::Aggregate(_)) && expr.is_volatile() {
        None
    } else {
        inputs.iter().position(|t| t.expression == *expr)
    };
    let index = match existing {
        Some(index) => index,
        None if matches!(expr, Expr::Aggregate(_) | Expr::Subquery { .. }) => {
            inputs.push(target(expr.clone()));
            inputs.len() - 1
        }
        None => return expr.try_for_each_child_mut(|child| bind_input(child, inputs)),
    };
    *expr = Expr::Column(ColumnRef::Column(Var {
        relation: RelationIndex(0),
        identity: ColumnIdentity::Output(OutputOrdinal(index)),
        column_type: target_column(&inputs[index])?,
        width: expr.width(),
        generated: false,
    }));
    Ok(())
}

/// A sorted Agg preserves its group key order. Forward it through the
/// window input projection only when each key is an unchanged group output.
pub(super) fn ordered_input<T, I>(node: &Operator<T, I>, order: &[PhysicalSortKey]) -> bool {
    use physical_plan::ProjectionItem;
    let Operator::Projection { input, expressions: Projection::Expressions { items, .. } } = node else {
        return false;
    };
    let Operator::Aggregate { hashed: false, keys, sets, expressions, .. } = input.as_ref() else {
        return false;
    };
    sets.is_empty() && order.len() <= keys.len() && order.iter().zip(keys).all(|(outer, key)| {
        let Some(ProjectionItem::Forward(output)) = items.get(outer.slot.0) else {
            return false;
        };
        matches!(expressions.get(output.0), Some(AggregateExpr::GroupKey(slot)) if *slot == key.slot)
            && key.comparison == outer.comparison && key.descending == outer.descending
            && key.nulls_first == outer.nulls_first
    })
}

pub(super) fn project<'sql, T, I>(
    mut spec: ProjectionSpec<'sql>,
    bindings: PhysicalExprBuilder<'_>,
    input: Operator<T, I>,
    limit: crate::RowLimit,
    probes: Vec<(usize, physical_plan::ScalarProbe<T, I>)>,
) -> Result<PlannedBlock<'sql, T, I>, PlanBuildError> {
    let mut keys = std::mem::take(&mut spec.group_keys);
    let mut projection = Vec::with_capacity(keys.len());
    for key in &mut keys {
        if let Some(target) = spec.group_target(&key.expression)? {
            key.expression = target.expression.clone();
        }
        projection.push(target(key.expression.clone()));
    }
    let original = spec
        .projection
        .iter()
        .map(|t| t.expression.clone())
        .collect::<Vec<_>>();
    for target in &mut spec.projection {
        bind_input(&mut target.expression, &mut projection)?;
    }
    for key in &mut spec.order {
        bind_input(&mut key.expression, &mut projection)?;
    }
    let grouped = ProjectionSpec {
        projection,
        // Both stages bind their inputs independently. Keep aggregate identities
        // on the child layout even when only a window reads their outputs.
        target_observer: spec.target_observer.clone(),
        definitions: spec.definitions.clone(),
        user_aggregates: spec.user_aggregates.clone(),
        filter: std::mem::take(&mut spec.filter),
        having: std::mem::take(&mut spec.having),
        group_keys: keys,
        group_sets: std::mem::take(&mut spec.group_sets),
        hash_group: spec.hash_group,
        presort_aggregates: spec.presort_aggregates,
        ..Default::default()
    };
    let child = project_with_probes(
        grouped,
        bindings,
        input,
        crate::RowLimit::default(),
        probes,
    )?;
    let columns = vec![0; child.plan.output.len()];
    spec.input_order.clear();
    spec.final_outputs.clear();
    let mut result = project_query(spec, PhysicalExprBuilder::new(&columns), child.plan.root, limit)?;
    result.parameter_types.extend(child.parameter_types);
    for (target, expr) in result.output_columns.iter_mut().zip(original) {
        target.expression = expr;
    }
    Ok(result)
}
