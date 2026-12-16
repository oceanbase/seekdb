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

//! Assign input slots and lower optimized SQL reads to physical operators.

mod expression;
pub(crate) use expression::Lowering;
pub use expression::LoweringError;
mod set;
pub(super) use set::{generate_set_values,finish_set};

use executor::plan::{
    AggregateExpr, AnnSearch, FulltextSearch, PhysicalNode, PhysicalPlan, Projection, SortKey as PhysicalSortKey,
    PrimaryScan, ScanAccess,
};
use row_data::{ColumnDesc, RowLayout};
use query::{AggregateFunction, Expr, ExprType, SortKey, Predicate, TargetEntry, WindowFunction};
use super::access::AccessStrategy;
mod projection;
use projection::share_projection;
use sql_types::SqlType;
use std::collections::BTreeMap;

pub struct LoweredQuery<'sql, T, I> {
    pub plan: PhysicalPlan<T, I>,
    pub parameter_types: BTreeMap<usize, sql_types::postgres::TypeRef>,
    pub output_columns: Vec<query::TargetEntry<'sql>>,
}

#[derive(Default)]
pub(super) struct ProjectionSpec<'sql> {
    pub projection: Vec<TargetEntry<'sql>>,
    pub filter: Vec<Predicate>,
    pub group_keys: Vec<SortKey>,
    pub order: Vec<SortKey>,
    pub distinct: bool,
}

pub(super) fn scan_access<I>(access: AccessStrategy<I>, count: u64) -> ScanAccess<I> {
    match access {
        AccessStrategy::Base(access) => ScanAccess::Table(PrimaryScan::Serial(access)),
        AccessStrategy::Index { storage, value } => ScanAccess::Secondary { index: storage, key: value },
        AccessStrategy::ParallelScan => ScanAccess::Table(PrimaryScan::ParallelRanges(Box::new([i64::MIN..=-1, 0..=i64::MAX]))),
        AccessStrategy::Fulltext { index, matched, output } => ScanAccess::Fulltext(FulltextSearch {
            index_id: index.id,
            index_version: index.version,
            output_column: output,
            index_name: index.name,
            search: matched.search,
        }),
        AccessStrategy::Ann { index, order, output } => ScanAccess::Ann(AnnSearch {
            index_id: index.id,
            index_version: index.version,
            output_column: output,
            index_name: index.name,
            vector: order.vector,
            ef_search: order.ef_search,
            count,
        }),
    }
}

pub(super) fn generate_scalar_subquery<'sql, T, I>(
    spec: ProjectionSpec<'sql>, count: u64, child: LoweredQuery<'sql, T, I>,
) -> Result<LoweredQuery<'sql, T, I>, LoweringError> {
    let Some(value) = child.plan.output.column(0).filter(|_| child.plan.output.len() == 1) else {
        return Err(LoweringError::Unsupported);
    };
    if !matches!(spec.projection.as_slice(), [TargetEntry { expression: Expr::Subquery { .. }, .. }]) {
        let input = PhysicalNode::ScalarSubquery { input: Box::new(child.plan.root) };
        let mut plan = project_query(spec, Lowering::new(&[]).with_scalars(1), input, count)?;
        plan.parameter_types.extend(child.parameter_types);
        return Ok(plan);
    }
    let projection = spec.projection;
    let mut source = &child.plan.root;
    while let PhysicalNode::Projection { input, .. } = source {
        source = input;
    }
    let nullable = value.nullable || !matches!(source, PhysicalNode::OneRow);
    let mut plan = PhysicalNode::ScalarSubquery { input: Box::new(child.plan.root) };
    if count == 0 {
        plan = PhysicalNode::Limit { input: Box::new(plan), count };
    }
    let layout = RowLayout::new(vec![ColumnDesc { nullable, ..*value }]);
    Ok(LoweredQuery { plan: PhysicalPlan { root: plan, output: layout }, parameter_types: child.parameter_types, output_columns: projection })
}

pub(super) fn project_query<'sql, T, I>(
    query: ProjectionSpec<'sql>,
    mut lowering: Lowering<'_>,
    input: PhysicalNode<T, I>,
    count: u64,
) -> Result<LoweredQuery<'sql, T, I>, LoweringError> {
    let filter: Vec<_> = query.filter.iter()
        .map(|p| lowering.predicate(p))
        .collect::<Result<_, _>>()?;
    let mut slots = Vec::with_capacity(query.projection.len());
    let mut slot_expressions = Vec::with_capacity(query.projection.len());
    let mut columns = Vec::with_capacity(query.projection.len());
    let mut output = Vec::with_capacity(query.projection.len());
    let mut ordering = None;
    let mut aggregates = Vec::new();
    let mut window = None;
    let mut group_keys = Vec::new();
    for key in &query.group_keys {
            let expression = match &key.expression {
                Expr::OutputRef { index, .. } => &query.projection.get(index.0).ok_or(LoweringError::Unsupported)?.expression,
                expression => expression,
            };
            let slot = scalar::InputSlot(slots.len());
            group_keys.push(PhysicalSortKey { slot, descending: key.descending, nulls_first: key.nulls_first });
            slots.push(lowering.expression(expression)?);
            slot_expressions.push(expression);
            columns.push(output_column(expression)?);
    }
    let has_aggregate = query.projection.iter().any(|t| t.expression.contains_aggregate());
    let needs_projection = has_aggregate && query.projection.iter().any(|t| {
        !matches!(t.expression, Expr::Aggregate(_)) && !slot_expressions.contains(&&t.expression)
    });
    let grouped = if needs_projection {
        let keys = slot_expressions.iter().map(|key| (*key).clone()).collect();
        Some(lowering.group_projection(keys, &query.projection)?)
    } else {
        None
    };
    for item in &query.projection {
        output.push(output_column(&item.expression)?);
    }
    let targets = match &grouped {
        Some((inputs, _)) => inputs.iter().collect::<Vec<_>>(),
        None => query.projection.iter().map(|t| &t.expression).collect(),
    };
    let target_count = targets.len();
    for target in targets {
        let descriptor = output_column(target)?;
        let expression = match target {
            Expr::Window(expression) => {
                if window.is_some() || expression.function != WindowFunction::RowNumber
                    || !expression.arguments.is_empty() || expression.frame_written
                    || expression.distinct || expression.ignore_nulls
                {
                    return Err(LoweringError::Unsupported);
                }
                window = Some((scalar::InputSlot(slots.len()), &expression.specification));
                // The window operator fills this output slot after sorting.
                columns.push(ColumnDesc { ty: SqlType::Null, nullable: true });
                slots.push(scalar::PhysicalExpr::constant(row_data::Value::Null));
                slot_expressions.push(target);
                continue;
            }
            Expr::Aggregate(aggregate) => {
                if aggregate.distinct || !aggregate.order.is_empty() {
                    return Err(LoweringError::Unsupported);
                }
                let slot = scalar::InputSlot(slots.len());
                match (aggregate.function, aggregate.arguments.as_slice(), descriptor.ty) {
                    (AggregateFunction::Count, [], _) => {
                        aggregates.push(AggregateExpr::CountAll);
                        continue;
                    }
                    (AggregateFunction::Count, [argument], _) => {
                        aggregates.push(AggregateExpr::Count(slot));
                        argument
                    }
                    (AggregateFunction::Min | AggregateFunction::Max, [argument], _) => {
                        aggregates.push(AggregateExpr::Extremum {
                            slot, maximum: aggregate.function == AggregateFunction::Max,
                        });
                        argument
                    }
                    (AggregateFunction::ArrayAgg, [argument], _) => {
                        let element = argument.logical_type().and_then(|t| t.builtin())
                            .ok_or(LoweringError::Unsupported)?;
                        aggregates.push(AggregateExpr::ArrayAgg { slot, element });
                        argument
                    }
                    (AggregateFunction::StringAgg, [value, delimiter], _) => {
                        aggregates.push(AggregateExpr::StringAgg { slot, delimiter: scalar::InputSlot(slot.0 + 1) });
                        columns.push(output_column(value)?);
                        slots.push(lowering.expression(value)?);
                        slot_expressions.push(value);
                        delimiter
                    }
                    (AggregateFunction::Sum, [argument], SqlType::Decimal(ty))
                        if matches!(output_column(argument)?.ty, SqlType::Integer(_)) =>
                    {
                        aggregates.push(AggregateExpr::Sum { slot, ty });
                        argument
                    }
                    _ => return Err(LoweringError::Unsupported),
                }
            }
            expression if !group_keys.is_empty() => {
                let slot = slot_expressions[..group_keys.len()].iter().position(|key| *key == expression)
                    .ok_or(LoweringError::Unsupported)?;
                aggregates.push(AggregateExpr::GroupKey(scalar::InputSlot(slot)));
                continue;
            }
            expression => expression,
        };
        columns.push(output_column(expression)?);
        slots.push(lowering.expression(expression)?);
        slot_expressions.push(expression);
    }
    if !aggregates.is_empty() && (aggregates.len() != target_count || window.is_some()) {
        return Err(LoweringError::Unsupported);
    }
    let mut has_hidden_columns = false;
    let ordered_ann = matches!(&input, PhysicalNode::Scan { access: ScanAccess::Ann(_), .. });
    if !ordered_ann && (!query.order.is_empty() || query.distinct) {
        let mut keys = Vec::new();
        for order in &query.order {
            let projected = match &order.expression {
                Expr::OutputRef { index, .. } if index.0 < output.len() => Some(index.0),
                expression => query.projection.iter().position(|item| item.expression == *expression),
            };
            let slot = if let Some(slot) = projected {
                slot
            } else {
                if query.distinct || !aggregates.is_empty() {
                    return Err(LoweringError::Unsupported);
                }
                let slot = slots.len();
                let expression = &order.expression;
                let program = lowering.expression(expression)?;
                slots.push(program);
                slot_expressions.push(expression);
                columns.push(output_column(&order.expression)?);
                has_hidden_columns = true;
                slot
            };
            keys.push(PhysicalSortKey { slot: scalar::InputSlot(slot), descending: order.descending, nulls_first: order.nulls_first });
        }
        if query.distinct {
            for slot in 0..output.len() {
                if !keys.iter().any(|key| key.slot.0 == slot) {
                    keys.push(PhysicalSortKey { slot: scalar::InputSlot(slot), descending: false, nulls_first: true });
                }
            }
        }
        ordering = Some(keys);
    }
    let window_plan = if let Some((output, spec)) = window {
        if ordered_ann || !group_keys.is_empty() {
            return Err(LoweringError::Unsupported);
        }
        let columns_before = slots.len();
        let mut compile_key = |expression: &Expr, descending, nulls_first| {
            let slot = if let Some(slot) = slot_expressions.iter().position(|candidate| *candidate == expression) {
                slot
            } else {
                let slot = slots.len();
                slots.push(lowering.expression(expression)?);
                columns.push(output_column(expression)?);
                slot
            };
            Ok::<_, LoweringError>(PhysicalSortKey { slot: scalar::InputSlot(slot), descending, nulls_first })
        };
        let partition = spec.partition.iter().map(|expression| compile_key(expression, false, true))
            .collect::<Result<Vec<_>, _>>()?;
        let mut keys = partition.clone();
        for order in &spec.order {
            keys.push(compile_key(&order.expression, order.descending, order.nulls_first)?);
        }
        has_hidden_columns |= slots.len() != columns_before;
        Some((output, partition, keys))
    } else {
        None
    };
    let mut root = input;
    if !filter.is_empty() {
        root = PhysicalNode::Filter { input: Box::new(root), predicates: filter };
    }
    let projection = share_projection(slots)?;
    root = PhysicalNode::Projection {
        input: Box::new(root),
        expressions: projection,
        output: RowLayout::new(columns),
    };
    if !aggregates.is_empty() {
        if !group_keys.is_empty() {
            root = PhysicalNode::Sort { input: Box::new(root), keys: group_keys.clone() };
        }
        root = PhysicalNode::Aggregate { input: Box::new(root), keys: group_keys, expressions: aggregates };
        if let Some((_, expressions)) = grouped {
            root = PhysicalNode::Projection {
                input: Box::new(root),
                expressions: share_projection(expressions)?,
                output: RowLayout::new(output.clone()),
            };
        }
    }
    if let Some((output, partition, keys)) = window_plan {
        if !keys.is_empty() {
            root = PhysicalNode::Sort { input: Box::new(root), keys };
        }
        root = PhysicalNode::RowNumber { input: Box::new(root), partition, output };
    }
    if let Some(keys) = ordering {
        let distinct_keys = query.distinct.then(|| keys.clone());
        root = PhysicalNode::Sort { input: Box::new(root), keys };
        if let Some(keys) = distinct_keys {
            root = PhysicalNode::Distinct { input: Box::new(root), keys };
        }
    }
    if count != u64::MAX {
        root = PhysicalNode::Limit { input: Box::new(root), count };
    }
    let output = RowLayout::new(output);
    if has_hidden_columns {
        root = PhysicalNode::Projection {
            input: Box::new(root),
            expressions: Projection::Prefix,
            output: output.clone(),
        };
    }
    Ok(LoweredQuery {
        plan: PhysicalPlan { root, output },
        parameter_types: lowering.parameter_types(),
        output_columns: query.projection,
    })
}

pub(super) fn output_column(expression: &Expr) -> Result<ColumnDesc, LoweringError> {
    match expression.result_type() {
        ExprType::Resolved { ty, nullable } => Ok(ColumnDesc { ty, nullable }),
        ExprType::Parameter { expected: Some(ty) } => Ok(ColumnDesc { ty, nullable: true }),
        _ => Err(LoweringError::Unsupported),
    }
}

mod write;
pub use write::{generate_write, ColumnDefault, LoweredWrite, WriteColumn};

#[cfg(test)]
mod tests {
    use query::{Var, Comparison, Expr, Predicate, RelationIndex, ColumnRef};
    use sql_types::column::{ColumnType, ScalarType, UTF8MB4_GENERAL_CI};
    use row_data::Value;
    use super::Lowering;
    use sql_types::{TextCollation, TextType, CollationCoercibility};

    #[test]
    fn shared_scalar_program_filters_text_and_projects_by_physical_id() {
        let text = |id| {
            Expr::Column(ColumnRef::Column(Var {
                logical_type: sql_types::postgres::Builtin::Varchar.declared(20),
                relation: RelationIndex(0),
                identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(id)),
                generated: false,
                ty: ColumnType {
                    scalar: ScalarType::Varchar, nullable: true, precision: -1, scale: -1,
                    length: 20, length_in_characters: true, collation: UTF8MB4_GENERAL_CI,
                },
            }))
        };
        let text_type = TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, CollationCoercibility::Implicit);
        let mut compiler = Lowering::new(&[19, 21, 16]);
        let equivalent = compiler.predicate(&Predicate::Compare {
            comparison_type: query::ComparisonType::Text(TextCollation::Utf8mb4GeneralCi),
            operator: Comparison::Eq, left: text(16), right: text(21),
        }).unwrap();
        let projection = compiler.expression(&text(16)).unwrap();
        let row = [Value::Signed(5), Value::Text(b"e"[..].into(), text_type),
            Value::Text("É ".as_bytes().into(), text_type)];
        assert_eq!(equivalent.evaluate(&row).unwrap().truth(), Ok(row_data::Truth::True));
        assert_eq!(projection.evaluate(&row).unwrap(), row[2]);
    }
}
