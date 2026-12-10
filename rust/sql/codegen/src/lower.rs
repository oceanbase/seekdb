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
    AggregateExpr, AnnSearch, FulltextLookup, FulltextOutput, FulltextSearch, PhysicalNode, PhysicalPlan, Projection, SortKey,
    PrimaryScan, RowLimit, ScanAccess,
};
use row_data::{ColumnDesc, RowLayout};
use bound_statement::{AggregateFunction, BoundExpr, BoundExprType, BoundOrder, BoundPredicate, FulltextMode, OutputColumn, RelationId, WindowFunction};
use super::access::{self, AccessStrategy, FulltextAccess};
use super::query::PlanCatalog;
mod projection;
use projection::share_projection;
use sql_types::SqlType;
use std::collections::BTreeMap;
use std::num::NonZeroUsize;

// Keep the ranker's heap small. The ordinary sort handles larger LIMITs.
const MAX_FULLTEXT_HEAP_ROWS: u64 = 1024;

pub struct LoweredQuery<'sql, T, I> {
    pub plan: PhysicalPlan<T, I>,
    pub parameter_types: BTreeMap<usize, SqlType>,
    pub output_columns: Vec<bound_statement::OutputColumn<'sql>>,
}

#[derive(Default)]
pub(super) struct ProjectionSpec<'sql> {
    pub projection: Vec<OutputColumn<'sql>>,
    pub filter: Vec<BoundPredicate>,
    pub group_keys: Vec<BoundOrder>,
    pub order: Vec<BoundOrder>,
    pub distinct: bool,
    pub fulltext: Option<Box<BoundExpr>>,
    pub fulltext_tables: FulltextTables,
}

#[derive(Clone, Copy, Default)]
pub(super) enum FulltextTables {
    #[default]
    Other,
    Scan(RelationId),
    Join { outer: RelationId, inner: RelationId },
}

pub(super) fn scan_access<I>(
    access: AccessStrategy<I>,
    count: u64,
    lowering: &mut Lowering<'_>,
) -> Result<ScanAccess<I>, LoweringError> {
    Ok(match access {
        AccessStrategy::Base(access) => ScanAccess::Table(PrimaryScan::Serial(access)),
        AccessStrategy::Index { storage, value } => ScanAccess::Secondary { index: storage, key: value },
        AccessStrategy::ParallelScan => ScanAccess::Table(PrimaryScan::Partitioned(Box::new([i64::MIN..=-1, 0..=i64::MAX]))),
        AccessStrategy::Fulltext(plan) => ScanAccess::Fulltext(compile_fulltext_scan(plan, lowering)?),
        AccessStrategy::Ann { index, order, output } => ScanAccess::Ann(AnnSearch {
            index_id: index.id,
            index_version: index.version,
            output_column: output,
            index_name: index.name,
            vector: order.vector,
            ef_search: order.ef_search,
            count,
        }),
    })
}

fn compile_fulltext_scan(
    plan: FulltextAccess, lowering: &mut Lowering<'_>,
) -> Result<FulltextSearch, LoweringError> {
    Ok(FulltextSearch {
        index_id: plan.index.id,
        index_version: plan.index.version,
        index_name: plan.index.name,
        search: lowering.expression(&plan.search)?,
        mode: plan.mode,
        output: FulltextOutput::Matches,
    })
}

pub(super) fn generate_scalar_subquery<'sql, T, I>(
    projection: Vec<OutputColumn<'sql>>, limit: Option<RowLimit>, child: LoweredQuery<'sql, T, I>,
) -> Result<LoweredQuery<'sql, T, I>, LoweringError> {
    let Some(value) = child.plan.output.column(0).filter(|_| child.plan.output.len() == 1) else {
        return Err(LoweringError::Unsupported);
    };
    let mut source = &child.plan.root;
    while let PhysicalNode::Projection { input, .. } = source {
        source = input;
    }
    let nullable = value.nullable || !matches!(source, PhysicalNode::OneRow);
    let mut plan = PhysicalNode::ScalarSubquery { input: Box::new(child.plan.root) };
    if let Some(limit) = limit.filter(|limit| limit.count == 0 || limit.offset != 0) {
        plan = PhysicalNode::Limit { input: Box::new(plan), limit };
    }
    let layout = RowLayout::new(vec![ColumnDesc { nullable, ..*value }]);
    Ok(LoweredQuery { plan: PhysicalPlan { root: plan, output: layout }, parameter_types: child.parameter_types, output_columns: projection })
}

pub(super) fn project_query<'sql, C: PlanCatalog>(
    mut query: ProjectionSpec<'sql>,
    mut lowering: Lowering<'_>,
    mut input: PhysicalNode<C::Table, C::Index>,
    limit: Option<RowLimit>,
    catalog: &mut C,
) -> Result<LoweredQuery<'sql, C::Table, C::Index>, C::Error> {
    lowering.fulltext = query.fulltext.take();
    lowering.allow_fulltext_lookup = !matches!(query.fulltext_tables, FulltextTables::Other);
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
                BoundExpr::OutputColumn { index, .. } => &query.projection.get(index.0).ok_or(LoweringError::Unsupported)?.expression,
                expression => expression,
            };
            let slot = scalar::InputSlot(slots.len());
            group_keys.push(SortKey { slot, descending: key.descending, nulls_first: key.nulls_first });
            slots.push(lowering.expression(expression)?);
            slot_expressions.push(expression);
            columns.push(output_column(expression)?);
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
                    return Err(LoweringError::Unsupported.into());
                }
                window = Some((scalar::InputSlot(slots.len()), &expression.specification));
                // The window operator fills this output slot after sorting.
                columns.push(ColumnDesc { ty: SqlType::Null, nullable: true });
                slots.push(scalar::PhysicalExpr::constant(row_data::Value::Null));
                slot_expressions.push(&item.expression);
                continue;
            }
            BoundExpr::Aggregate(aggregate) => {
                if aggregate.distinct || !aggregate.order.is_empty() {
                    return Err(LoweringError::Unsupported.into());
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
                    (function @ (AggregateFunction::Min | AggregateFunction::Max), [argument], SqlType::Floating(ty))
                        if ty.width == sql_types::FloatingWidth::Double =>
                    {
                        aggregates.push(AggregateExpr::DoubleExtremum { slot, maximum: function == AggregateFunction::Max });
                        argument
                    }
                    _ => return Err(LoweringError::Unsupported.into()),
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
        slots.push(slot);
        slot_expressions.push(expression);
    }
    if !aggregates.is_empty() && (aggregates.len() != output.len() || window.is_some()) {
        return Err(LoweringError::Unsupported.into());
    }
    let mut has_hidden_columns = false;
    let ordered_ann = matches!(&input, PhysicalNode::Scan { access: ScanAccess::Ann(_), .. });
    let plain_search = lowering.fulltext.is_some()
        && !query.distinct
        && group_keys.is_empty()
        && aggregates.is_empty()
        && window.is_none();
    let order_by_relevance = plain_search && query.order.is_empty();
    let order_by_score_only = match query.order.as_slice() {
        [key] if key.descending => {
            let expression = match &key.expression {
                BoundExpr::OutputColumn { index, .. } => query.projection.get(index.0)
                    .map(|column| &column.expression),
                expression => Some(expression),
            };
            expression == lowering.fulltext.as_deref()
        }
        _ => false,
    };
    let natural_language = matches!(&input, PhysicalNode::Scan {
        access: ScanAccess::Fulltext(FulltextSearch { mode: FulltextMode::Natural, .. }), ..
    });
    let top_k = if natural_language && plain_search && filter.is_empty() && (order_by_relevance || order_by_score_only) {
        limit.filter(|limit| limit.count != 0)
            .map(|limit| limit.count.saturating_add(limit.offset))
            .filter(|rows| *rows <= MAX_FULLTEXT_HEAP_ROWS)
            .and_then(|rows| NonZeroUsize::new(rows as usize))
    } else {
        None
    };
    if top_k.is_none() && order_by_relevance {
        let score = query.projection.iter().position(|column| {
            lowering.fulltext.as_deref() == Some(&column.expression)
        });
        let slot = if let Some(score) = score {
            score
        } else {
            let slot = slots.len();
            slots.push(scalar::PhysicalExpr::try_new(lowering.fulltext_input()).map_err(LoweringError::from)?);
            columns.push(ColumnDesc {
                ty: SqlType::Floating(sql_types::FloatingType::DOUBLE),
                nullable: false,
            });
            has_hidden_columns = true;
            slot
        };
        ordering = Some(vec![SortKey { slot: scalar::InputSlot(slot), descending: true, nulls_first: false }]);
    } else if top_k.is_none() && !ordered_ann && (!query.order.is_empty() || query.distinct) {
        let mut keys = Vec::new();
        for order in &query.order {
            let projected = match &order.expression {
                BoundExpr::OutputColumn { index, .. } if index.0 < output.len() => Some(index.0),
                expression => query.projection.iter().position(|item| item.expression == *expression),
            };
            let slot = if let Some(slot) = projected {
                slot
            } else {
                if query.distinct || !aggregates.is_empty() {
                    return Err(LoweringError::Unsupported.into());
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
            keys.push(SortKey { slot: scalar::InputSlot(slot), descending: order.descending, nulls_first: order.nulls_first });
        }
        if query.distinct {
            for slot in 0..output.len() {
                if !keys.iter().any(|key| key.slot.0 == slot) {
                    keys.push(SortKey { slot: scalar::InputSlot(slot), descending: false, nulls_first: true });
                }
            }
        }
        ordering = Some(keys);
    }
    let window_plan = if let Some((output, spec)) = window {
        if ordered_ann || !group_keys.is_empty() {
            return Err(LoweringError::Unsupported.into());
        }
        let columns_before = slots.len();
        let mut compile_key = |expression: &BoundExpr, descending, nulls_first| {
            let slot = if let Some(slot) = slot_expressions.iter().position(|candidate| *candidate == expression) {
                slot
            } else {
                let slot = slots.len();
                slots.push(lowering.expression(expression)?);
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
    if let PhysicalNode::Scan { access: ScanAccess::Fulltext(search), .. } = &mut input {
        search.output = match top_k {
            Some(count) => FulltextOutput::TopK(count),
            None if lowering.reads_fulltext_score => FulltextOutput::Scores,
            None => FulltextOutput::Matches,
        };
    }
    let lookups = fulltext_lookups(&input, query.fulltext_tables, &mut lowering, catalog)?;
    let mut root = if lookups.is_empty() {
        input
    } else {
        PhysicalNode::FulltextLookup { input: Box::new(input), searches: lookups }
    };
    if !filter.is_empty() {
        root = PhysicalNode::Filter { input: Box::new(root), predicates: filter };
    }
    let projection = share_projection(slots).map_err(LoweringError::from)?;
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
        let distinct_keys = query.distinct.then(|| keys.clone());
        root = PhysicalNode::Sort { input: Box::new(root), keys };
        if let Some(keys) = distinct_keys {
            root = PhysicalNode::Distinct { input: Box::new(root), keys };
        }
    }
    if let Some(limit) = limit {
        root = PhysicalNode::Limit { input: Box::new(root), limit };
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

fn fulltext_lookups<C: PlanCatalog>(
    input: &PhysicalNode<C::Table, C::Index>,
    tables: FulltextTables,
    lowering: &mut Lowering<'_>,
    catalog: &mut C,
) -> Result<Vec<FulltextLookup<C::Table>>, C::Error> {
    let mut lookups = Vec::new();
    for expression in std::mem::take(&mut lowering.fulltext_lookups) {
        let matched = access::match_expression(&expression).ok_or(LoweringError::Unsupported)?;
        let relation = matched.column.relation;
        let (table, first_table_slot) = match (input, tables) {
            (PhysicalNode::Scan { table, access }, FulltextTables::Scan(target))
                if target == relation
                    && !matches!(access, ScanAccess::Ann(_) | ScanAccess::Table(PrimaryScan::Partitioned(_))) =>
            {
                (table, 0)
            }
            (PhysicalNode::IndexNestedLoopJoin(join), FulltextTables::Join { inner, .. })
                if inner == relation => (&join.inner.table, lowering.outer_width()),
            (PhysicalNode::IndexNestedLoopJoin(join), FulltextTables::Join { outer, .. })
                if outer == relation =>
            {
                let PhysicalNode::Scan { table, .. } = &*join.outer else {
                    return Err(LoweringError::Unsupported.into());
                };
                (table, 0)
            }
            _ => return Err(LoweringError::Unsupported.into()),
        };
        let strategy = access::fulltext_search(matched, relation, catalog.fulltext(table)?.iter())?;
        let search = compile_fulltext_scan(strategy, lowering)?;
        lookups.push(FulltextLookup { table: table.clone(), search, first_table_slot });
    }
    Ok(lookups)
}

fn output_column(expression: &BoundExpr) -> Result<ColumnDesc, LoweringError> {
    match expression.result_type() {
        BoundExprType::Resolved { ty, nullable } => Ok(ColumnDesc { ty, nullable }),
        BoundExprType::Parameter { expected: Some(ty) } => Ok(ColumnDesc { ty, nullable: true }),
        _ => Err(LoweringError::Unsupported),
    }
}

mod write;
pub use write::{generate_insert_select, generate_joined_write, generate_write, BoundJoinedTarget, ColumnDefault, LoweredInsertSelect, LoweredWrite, WriteColumn};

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
