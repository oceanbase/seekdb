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

fn replace(expr: &mut Expr, inputs: &[TargetEntry<'_>]) -> Result<(), LoweringError> {
    if let Some(index) = inputs.iter().position(|target| target.expression == *expr) {
        *expr = Expr::Column(ColumnRef::Column(Var {
            relation: RelationIndex(0),
            identity: ColumnIdentity::Output(OutputOrdinal(index)),
            column_type: target_column(&inputs[index])?,
            width: expr.width(),
            generated: false,
        }));
        Ok(())
    } else {
        expr.try_for_each_child_mut(|child| replace(child, inputs))
    }
}

pub(super) fn project<'sql, T, I>(
    mut spec: ProjectionSpec<'sql>,
    lowering: Lowering<'_>,
    input: PhysicalNode<T, I>,
    limit: optimizer::RowLimit,
    probes: Vec<(usize, executor::plan::ScalarProbe<T, I>)>,
) -> Result<LoweredQuery<'sql, T, I>, LoweringError> {
    let mut keys = std::mem::take(&mut spec.group_keys);
    let mut inputs = Vec::new();
    for key in &mut keys {
        if let Some(target) = spec.group_target(&key.expression)? {
            key.expression = target.expression.clone();
        }
        inputs.push(key.expression.clone());
    }
    let mut aggregates = Vec::new();
    let targets = spec
        .projection
        .iter()
        .map(|t| &t.expression)
        .chain(spec.order.iter().map(|k| &k.expression));
    visit_group_inputs(&inputs, targets, &[], |expr| {
        if !inputs.contains(expr) && !aggregates.contains(expr) {
            aggregates.push(expr.clone());
        }
    });
    inputs.extend(aggregates);
    let projection = inputs
        .into_iter()
        .map(|expression| TargetEntry {
            sql_type: expression.sql_type(),
            expression,
            source_name: Default::default(),
            original_name: None,
            display_name: Default::default(),
            explicit_alias: false,
            from_star: false,
            parameter_template: None,
        })
        .collect::<Vec<_>>();
    let original = spec
        .projection
        .iter()
        .map(|t| t.expression.clone())
        .collect::<Vec<_>>();
    for target in &mut spec.projection {
        replace(&mut target.expression, &projection)?;
    }
    for key in &mut spec.order {
        replace(&mut key.expression, &projection)?;
    }
    let grouped = ProjectionSpec {
        projection,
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
        lowering,
        input,
        optimizer::RowLimit::default(),
        probes,
    )?;
    let columns = vec![0; child.plan.output.len()];
    spec.input_order.clear();
    spec.final_outputs.clear();
    let mut result = project_query(spec, Lowering::new(&columns), child.plan.root, limit)?;
    result.parameter_types.extend(child.parameter_types);
    for (target, expr) in result.output_columns.iter_mut().zip(original) {
        target.expression = expr;
    }
    Ok(result)
}
