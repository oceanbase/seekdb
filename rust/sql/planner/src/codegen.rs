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
pub use expression::{Lowering, LoweringError};
mod set;
pub(super) use set::generate_set_values;

use physical_plan::{
    AggregateExpr, AnnSearch, FulltextSearch, IndexNestedLoopJoin, IndexProbe, PhysicalNode, ProjectedExpr, Projection, SortKey,
    PrimaryKeySelection, PrimaryScan, ScanAccess,
};
use row_data::{ColumnDesc, RowLayout};
use bound_statement::{AggregateFunction, BoundExpr, BoundExprType, BoundQuery, BoundPredicate, WindowFunction};
use super::optimizer::{AccessStrategy, OptimizedQuery, ReadStrategy, shared_projection_slot};
use sql_types::SqlType;
use std::collections::BTreeMap;

pub struct LoweredQuery<'sql, T, I> {
    pub plan: PhysicalNode<T, I>,
    pub layout: RowLayout,
    pub parameter_types: BTreeMap<usize, SqlType>,
    pub output_columns: Vec<bound_statement::OutputColumn<'sql>>,
}

pub(super) fn generate<'sql, T, I, const N: usize>(
    plan: OptimizedQuery<'sql, I>,
    inputs: [(T, &[u64]); N],
) -> Result<LoweredQuery<'sql, T, I>, LoweringError> {
    let mut inputs = inputs.map(Some);
    let mut take_input = |bound_statement::RelationId(relation)| {
        inputs
            .get_mut(relation)
            .and_then(Option::take)
            .ok_or(LoweringError::Unsupported)
    };
    let count = limit_count(&plan.query)?;
    let lookup_columns;
    let (input, lowering, conditions) = match plan.strategy {
        ReadStrategy::Table { relation, access } => {
            let (table, ids) = take_input(relation)?;
            let ids = if let AccessStrategy::Ann { output, .. } | AccessStrategy::Fulltext { output, .. } = &access {
                lookup_columns = [*output];
                &lookup_columns[..]
            } else {
                ids
            };
            let access = match access {
                AccessStrategy::Base(access) => ScanAccess::Table(PrimaryScan::Serial(access)),
                AccessStrategy::Index { storage, value } => ScanAccess::Secondary { index: storage, key: value },
                AccessStrategy::ParallelScan => ScanAccess::Table(PrimaryScan::Partitioned(Box::new([i64::MIN..=-1, 0..=i64::MAX]))),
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
            };
            (
                PhysicalNode::Scan { table, access },
                Lowering::new(ids),
                None,
            )
        }
        ReadStrategy::IndexNestedLoop {
            outer_key,
            inner,
            index,
            conditions,
        } => {
            let (outer, outer_slots) = take_input(outer_key.relation)?;
            let (inner, inner_slots) = take_input(inner)?;
            let outer_column = outer_key.catalog_id().ok_or(LoweringError::Unsupported)?;
            let outer_slot = outer_slots
                .iter()
                .position(|id| *id == outer_column.0)
                .ok_or(LoweringError::Unsupported)?;
            let input = IndexNestedLoopJoin {
                outer: Box::new(PhysicalNode::Scan {
                    table: outer,
                    access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                }),
                inner: IndexProbe { table: inner, index },
                outer_slot: scalar::InputSlot(outer_slot),
            };
            (
                PhysicalNode::IndexNestedLoopJoin(input),
                Lowering::join(outer_slots, inner_slots),
                Some(conditions),
            )
        }
    };
    project_query(plan.query, lowering, conditions, input, count)
}

pub(super) fn generate_singleton<T, I>(
    query: BoundQuery<'_>,
) -> Result<LoweredQuery<'_, T, I>, LoweringError> {
    let count = limit_count(&query)?;
    project_query(query, Lowering::new(&[]), None, PhysicalNode::OneRow, count)
}

pub(super) fn generate_inline<'sql, T, I>(
    query: BoundQuery<'sql>, child: LoweredQuery<'sql, T, I>,
) -> Result<LoweredQuery<'sql, T, I>, LoweringError> {
    let count = limit_count(&query)?;
    let mut plan = project_query(query, Lowering::inline(child.layout.len()), None, child.plan, count)?;
    plan.parameter_types.extend(child.parameter_types);
    Ok(plan)
}

pub(super) fn generate_scalar_subquery<'sql, T, I>(
    query: BoundQuery<'sql>, child: LoweredQuery<'sql, T, I>,
) -> Result<LoweredQuery<'sql, T, I>, LoweringError> {
    let [column] = query.projection.as_slice() else { return Err(LoweringError::Unsupported) };
    if !matches!(column.expression, BoundExpr::Subquery { index: 0, width: 1, set: false, .. })
        || query.sources.single_root().is_some() || !query.filter.is_empty() || !query.order.is_empty()
        || query.grouping.is_some() || query.options.distinct || query.approximate.is_some()
    {
        return Err(LoweringError::Unsupported);
    }
    let Some(value) = child.layout.column(0).filter(|_| child.layout.len() == 1) else {
        return Err(LoweringError::Unsupported);
    };
    let mut source = &child.plan;
    while let PhysicalNode::Projection { input, .. } = source {
        source = input;
    }
    let nullable = value.nullable || !matches!(source, PhysicalNode::OneRow);
    let mut plan = PhysicalNode::ScalarSubquery { input: Box::new(child.plan) };
    let count = limit_count(&query)?;
    if count == 0 {
        plan = PhysicalNode::Limit { input: Box::new(plan), count };
    }
    let layout = RowLayout::new(vec![ColumnDesc { nullable, ..*value }]);
    Ok(LoweredQuery { plan, layout, parameter_types: child.parameter_types, output_columns: query.projection })
}

fn limit_count(query: &BoundQuery<'_>) -> Result<u64, LoweringError> {
    Ok(match &query.limit {
        None => u64::MAX,
        Some(limit) if limit.offset.is_none() => match &limit.count.expression {
            BoundExpr::SignedInteger { value, .. } => {
                u64::try_from(*value).map_err(|_| LoweringError::Unsupported)?
            }
            BoundExpr::UnsignedInteger { value, .. } => *value,
            _ => return Err(LoweringError::Unsupported),
        },
        _ => return Err(LoweringError::Unsupported),
    })
}

fn project_query<'sql, T, I>(
    query: BoundQuery<'sql>,
    mut lowering: Lowering<'_>,
    join: Option<bound_statement::SourceId>,
    input: PhysicalNode<T, I>,
    count: u64,
) -> Result<LoweredQuery<'sql, T, I>, LoweringError> {
    let join_conditions: &[BoundPredicate] = match join {
        Some(source) => match query.sources.get(source) {
            Some(bound_statement::Source::Join { conditions, .. }) => conditions,
            _ => return Err(LoweringError::Unsupported),
        },
        None => &[],
    };
    let filter: Vec<_> = join_conditions
        .iter()
        .chain(&query.filter)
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
    if let Some(grouping) = &query.grouping {
        for key in &grouping.keys {
            let expression = match &key.expression {
                BoundExpr::OutputColumn { index, .. } => &query.projection.get(index.0).ok_or(LoweringError::Unsupported)?.expression,
                expression => expression,
            };
            let slot = scalar::InputSlot(slots.len());
            group_keys.push(SortKey { slot, descending: key.descending, nulls_first: key.nulls_first });
            slots.push(ProjectedExpr::Evaluate(lowering.expression(expression)?));
            slot_expressions.push(expression);
            columns.push(output_column(expression)?);
        }
    }
    for item in &query.projection {
        let descriptor = output_column(&item.expression)?;
        output.push(descriptor);
        let expression = match &item.expression {
            BoundExpr::Window(expression) => {
                if window.is_some() || expression.function != WindowFunction::RowNumber
                    || !expression.arguments.is_empty() || expression.frame_written
                    || expression.distinct || expression.ignore_nulls
                {
                    return Err(LoweringError::Unsupported);
                }
                window = Some((scalar::InputSlot(slots.len()), &expression.specification));
                // The window operator fills this output slot after sorting.
                columns.push(ColumnDesc { ty: SqlType::Null, nullable: true });
                slots.push(ProjectedExpr::Evaluate(scalar::PhysicalExpr::constant(row_data::Value::Null)));
                slot_expressions.push(&item.expression);
                continue;
            }
            BoundExpr::Aggregate(aggregate) => {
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
        let slot = if matches!(expression, BoundExpr::Parameter(_)) {
            lowering.assignment(expression, descriptor.ty)?
        } else {
            lowering.expression(expression)?
        };
        slots.push(match shared_projection_slot(expression, &slot, &slot_expressions) {
            Some(previous) => ProjectedExpr::Reuse(previous),
            None => ProjectedExpr::Evaluate(slot),
        });
        slot_expressions.push(expression);
    }
    if !aggregates.is_empty() && (aggregates.len() != output.len() || window.is_some()) {
        return Err(LoweringError::Unsupported);
    }
    let mut has_hidden_columns = false;
    let ordered_ann = matches!(&input, PhysicalNode::Scan { access: ScanAccess::Ann(_), .. });
    if !ordered_ann && (!query.order.is_empty() || query.options.distinct) {
        let mut keys = Vec::new();
        for order in &query.order {
            let projected = match &order.expression {
                BoundExpr::OutputColumn { index, .. } if index.0 < output.len() => Some(index.0),
                expression => query.projection.iter().position(|item| item.expression == *expression),
            };
            let slot = if let Some(slot) = projected {
                slot
            } else {
                if query.options.distinct || !aggregates.is_empty() {
                    return Err(LoweringError::Unsupported);
                }
                let slot = slots.len();
                let expression = &order.expression;
                let program = lowering.expression(expression)?;
                slots.push(match shared_projection_slot(expression, &program, &slot_expressions) {
                    Some(previous) => ProjectedExpr::Reuse(previous),
                    None => ProjectedExpr::Evaluate(program),
                });
                slot_expressions.push(expression);
                columns.push(output_column(&order.expression)?);
                has_hidden_columns = true;
                slot
            };
            keys.push(SortKey { slot: scalar::InputSlot(slot), descending: order.descending, nulls_first: order.nulls_first });
        }
        if query.options.distinct {
            for slot in 0..output.len() {
                if !keys.iter().any(|key| key.slot.0 == slot) {
                    keys.push(SortKey { slot: scalar::InputSlot(slot), descending: false, nulls_first: true });
                }
            }
        }
        ordering = Some(keys);
    }
    let window_plan = if let Some((output, spec)) = window {
        if query.approximate.is_some() || !group_keys.is_empty() {
            return Err(LoweringError::Unsupported);
        }
        let columns_before = slots.len();
        let mut compile_key = |expression: &BoundExpr, descending, nulls_first| {
            let slot = if let Some(slot) = slot_expressions.iter().position(|candidate| *candidate == expression) {
                slot
            } else {
                let slot = slots.len();
                slots.push(ProjectedExpr::Evaluate(lowering.expression(expression)?));
                columns.push(output_column(expression)?);
                slot
            };
            Ok::<_, LoweringError>(SortKey { slot: scalar::InputSlot(slot), descending, nulls_first })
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
    let projection = if slots.iter().enumerate().all(|(index, expr)| {
        matches!(expr, ProjectedExpr::Evaluate(expr) if expr.input_slot() == Some(scalar::InputSlot(index)))
    }) {
        Projection::Prefix
    } else {
        Projection::Expressions(slots)
    };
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
    }
    if let Some((output, partition, keys)) = window_plan {
        if !keys.is_empty() {
            root = PhysicalNode::Sort { input: Box::new(root), keys };
        }
        root = PhysicalNode::RowNumber { input: Box::new(root), partition, output };
    }
    if let Some(keys) = ordering {
        let distinct_keys = query.options.distinct.then(|| keys.clone());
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
        plan: root,
        layout: output,
        parameter_types: lowering.parameter_types(),
        output_columns: query.projection,
    })
}

fn output_column(expression: &BoundExpr) -> Result<ColumnDesc, LoweringError> {
    match expression.result_type() {
        BoundExprType::Resolved { ty, nullable } => Ok(ColumnDesc { ty, nullable }),
        BoundExprType::Parameter { expected: Some(ty) } => Ok(ColumnDesc { ty, nullable: true }),
        _ => Err(LoweringError::Unsupported),
    }
}

mod write;
pub use write::{generate_write, ColumnDefault, LoweredWrite, WriteColumn};

#[cfg(test)]
mod tests {
    use bound_statement::{ColumnRef, Comparison, BoundExpr, BoundPredicate, RelationId, BoundColumnRef};
    use sql_types::column::{ColumnType, ScalarType, UTF8MB4_GENERAL_CI};
    use row_data::Value;
    use super::Lowering;
    use sql_types::{TextCollation, TextType, CollationCoercibility};

    #[test]
    fn shared_scalar_program_filters_text_and_projects_by_physical_id() {
        let text = |id| {
            BoundExpr::Column(BoundColumnRef::Column(ColumnRef {
                relation: RelationId(0),
                identity: bound_statement::ColumnIdentity::Catalog(bound_statement::CatalogColumnId(id)),
                generated: false,
                ty: ColumnType {
                    scalar: ScalarType::Varchar, nullable: true, precision: -1, scale: -1,
                    length: 20, length_in_characters: true, collation: UTF8MB4_GENERAL_CI,
                },
            }))
        };
        let text_type = TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, CollationCoercibility::Implicit);
        let mut compiler = Lowering::new(&[19, 21, 16]);
        let equivalent = compiler.predicate(&BoundPredicate::Compare {
            comparison_type: bound_statement::ComparisonType::Text(TextCollation::Utf8mb4GeneralCi),
            operator: Comparison::Equal, left: text(16), right: text(21),
        }).unwrap();
        let projection = compiler.expression(&text(16)).unwrap();
        let row = [Value::Signed(5), Value::Text(b"e"[..].into(), text_type),
            Value::Text("É ".as_bytes().into(), text_type)];
        assert_eq!(equivalent.evaluate(&row).unwrap().truth(), Ok(row_data::Truth::True));
        assert_eq!(projection.evaluate(&row).unwrap(), row[2]);
    }
}
