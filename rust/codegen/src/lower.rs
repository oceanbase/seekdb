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

use executor::plan::{
    AggregateExpr, FulltextSearch, PhysicalNode, PhysicalPlan, Projection, SortKey as PhysicalSortKey, PrimaryScan,
    ScanAccess,
};
use types::{ColumnDesc, RowLayout};
use query::{
    AggregateFunction, Expr, SortKey, Predicate, TargetEntry, WindowFunction,
};
use super::access::AccessStrategy;
mod projection;
use projection::share_projection;
use types::LogicalType;
use std::collections::BTreeMap;

pub struct LoweredQuery<'sql, T, I> {
    pub plan: PhysicalPlan<T, I>,
    pub parameter_types: BTreeMap<usize, ::types::postgres::TypeRef>,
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

pub(super) fn scan_access<I>(access: AccessStrategy<I>) -> ScanAccess<I> {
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
    }
}

pub(super) fn generate_scalar_subquery<'sql, T, I>(
    projection: Vec<TargetEntry<'sql>>, count: u64, child: LoweredQuery<'sql, T, I>,
) -> Result<LoweredQuery<'sql, T, I>, LoweringError> {
    let Some(value) = child.plan.output.column(0).filter(|_| child.plan.output.len() == 1) else {
        return Err(LoweringError::Unsupported);
    };
    let mut source = &child.plan.root;
    while let PhysicalNode::Projection { input, .. } = source {
        source = input;
    }
    let nullable = value.nullable || !matches!(source, PhysicalNode::OneRow);
    let mut plan = PhysicalNode::ScalarSubquery { input: Box::new(child.plan.root), result_type:value.logical_type.clone() };
    if count == 0 {
        plan = PhysicalNode::Limit { input: Box::new(plan), count };
    }
    let layout = RowLayout::new(vec![ColumnDesc { nullable, ..value.clone() }]);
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
            columns.push(projection_type(expression)?);
    }
    for item in &query.projection {
        let descriptor = output_column(&item.expression)?;
        output.push(descriptor.clone());
        let expression = match &item.expression {
            Expr::Window(expression) => {
                if window.is_some() || expression.function != WindowFunction::RowNumber
                    || !expression.arguments.is_empty() || expression.frame_written
                    || expression.distinct || expression.ignore_nulls
                {
                    return Err(LoweringError::Unsupported);
                }
                window = Some((scalar::InputSlot(slots.len()), &expression.specification));
                // The window operator fills this output slot after sorting.
                columns.push(Some(LogicalType::NULL));
                slots.push(scalar::PhysicalExpr::constant(values::ScalarValue::NULL));
                slot_expressions.push(&item.expression);
                continue;
            }
            Expr::Aggregate(aggregate) => {
                if aggregate.distinct || !aggregate.order.is_empty() {
                    return Err(LoweringError::Unsupported);
                }
                let slot = scalar::InputSlot(slots.len());
                match (
                    aggregate.function,
                    aggregate.arguments.as_slice(),
                    descriptor.logical_type.decimal_parts(),
                ) {
                    (AggregateFunction::Count, [], _) => {
                        aggregates.push(AggregateExpr::CountAll);
                        continue;
                    }
                    (AggregateFunction::Count, [argument], _) => {
                        aggregates.push(AggregateExpr::Count(slot));
                        argument
                    }
                    (AggregateFunction::Sum, [argument], Some(_))
                        if output_column(argument)?.logical_type.is_integer() =>
                    {
                        aggregates.push(AggregateExpr::Sum {
                            slot,
                            result_decimal_type: descriptor.logical_type.clone(),
                        });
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
        columns.push(projection_type(expression)?);
        slots.push(lowering.expression(expression)?);
        slot_expressions.push(expression);
    }
    if !aggregates.is_empty() && (aggregates.len() != output.len() || window.is_some()) {
        return Err(LoweringError::Unsupported);
    }
    let mut has_hidden_columns = false;
    if !query.order.is_empty() || query.distinct {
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
                columns.push(projection_type(&order.expression)?);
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
        if !group_keys.is_empty() {
            return Err(LoweringError::Unsupported);
        }
        let columns_before = slots.len();
        let mut compile_key = |expression: &Expr, descending, nulls_first| {
            let slot = if let Some(slot) = slot_expressions.iter().position(|candidate| *candidate == expression) {
                slot
            } else {
                let slot = slots.len();
                slots.push(lowering.expression(expression)?);
                columns.push(projection_type(expression)?);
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
    let projection = share_projection(slots, columns)?;
    root = PhysicalNode::Projection {
        input: Box::new(root),
        expressions: projection,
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
    if count != u64::MAX {
        root = PhysicalNode::Limit { input: Box::new(root), count };
    }
    let output = RowLayout::new(output);
    if has_hidden_columns {
        root = PhysicalNode::Projection {
            input: Box::new(root),
            expressions: Projection::Prefix(output.len()),
        };
    }
    Ok(LoweredQuery {
        plan: PhysicalPlan { root, output },
        parameter_types: lowering.parameter_types(),
        output_columns: query.projection,
    })
}

// A PostgreSQL NUMERIC without a typmod can have a different scale on
// every row. Its evaluator limits are not a fixed Arrow decimal declaration.
fn projection_type(expression: &Expr) -> Result<Option<LogicalType>, LoweringError> {
    let declaration = output_column(expression)?.logical_type;
    if declaration.decimal_parts().is_some()
        && expression.logical_type() == Some(types::postgres::Builtin::Numeric.type_ref())
    {
        return Ok(None);
    }
    Ok(Some(declaration))
}

// Hex literals are supported as binary operands, but not as standalone result columns.
fn check_projection(expression: &Expr) -> Result<(), LoweringError> {
    if matches!(expression, Expr::Literal(literal)
        if literal.form == query::LiteralForm::Hex && literal.return_type.is_binary_string())
    {
        return Err(LoweringError::Unsupported);
    }
    Ok(())
}

fn output_column(expression: &Expr) -> Result<ColumnDesc, LoweringError> {
    check_projection(expression)?;
    expression
        .projection_column()
        .ok_or(LoweringError::Unsupported)
}

mod write;
pub use write::{generate_write, ColumnDefault, LoweredWrite, WriteColumn};

#[cfg(test)]
mod tests {
    use query::{Var, Comparison, Expr, Predicate, RelationIndex, ColumnRef};

    use values::ScalarValue;
    use super::Lowering;
    use charset::TextCollation;

    #[test]
    fn shared_scalar_program_filters_text_and_projects_by_physical_id() {
        let rule = TextCollation::C;
        let text = |id| {
            Expr::Column(ColumnRef::Column(Var {
                logical_type: ::types::postgres::Builtin::Varchar.declared(20),
                relation: RelationIndex(0),
                identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(
                    id,
                )),
                generated: false,
                column_type: types::ColumnDesc::new(
                    types::LogicalType::varchar(20, rule),
                    true,
                ),
                width: catalog_types::ColumnWidth::Default,
            }))
        };
        let text_type = rule;
        let mut compiler = Lowering::new(&[19, 21, 16]);
        let equivalent = compiler.predicate(&Predicate::Compare {
            comparison_type: query::ComparisonType::Text(rule),
            operator: Comparison::Eq, left: text(16), right: text(21),
        }).unwrap();
        let projection = compiler.expression(&text(16)).unwrap();
        let mut row = [ScalarValue::bigint(5), ScalarValue::text(b"e"[..].into(), text_type).unwrap(),
            ScalarValue::text("É ".as_bytes().into(), text_type).unwrap()];
        assert_eq!(equivalent.evaluate(&row).unwrap().truth(), Ok(values::Truth::False));
        row[1] = row[2].clone();
        assert_eq!(equivalent.evaluate(&row).unwrap().truth(), Ok(values::Truth::True));
        assert_eq!(projection.evaluate(&row).unwrap(), row[2]);
    }
}
