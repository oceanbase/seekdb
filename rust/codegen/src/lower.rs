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
    AggregateCall, AggregateExpr, FulltextSearch, PhysicalNode, PhysicalPlan, Projection, SortKey as PhysicalSortKey, PrimaryScan,
    ScanAccess,
};
use sql_types::postgres::routines::AggregateDefinition;
use sql_types::{ColumnDesc, Oid, RowLayout};
use query::{Expr, TargetEntry};
use optimizer::{path::AccessStrategy, plan::ProjectionSpec};
mod projection;
use projection::share_projection;
use sql_types::SqlType;
use std::collections::BTreeMap;
use std::sync::Arc;

pub struct RowProjection {
    pub parameter_types: BTreeMap<usize, SqlType>,
    pub columns: Vec<ColumnDesc>,
    pub expressions: Vec<Arc<scalar::PhysicalExpr>>,
}

/// Lower the target list against one physical row, with ordinary statement parameters and calls.
pub fn project_row(items: &[TargetEntry<'_>], columns: &[WriteColumn]) -> Result<RowProjection, LoweringError> {
    let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
    let mut lowering = Lowering::new(&ids);
    let columns = items.iter().map(target_column).collect::<Result<_, _>>()?;
    let expressions = items.iter().map(|item| lowering.expression(&item.expression)).collect::<Result<_, _>>()?;
    Ok(RowProjection { parameter_types: lowering.parameter_types(), columns, expressions })
}

pub struct LoweredQuery<'sql, T, I> {
    pub plan: PhysicalPlan<T, I>,
    pub parameter_types: BTreeMap<usize, SqlType>,
    pub output_columns: Vec<query::TargetEntry<'sql>>,
}

pub(super) fn primary_selection(selection: optimizer::access::PrimaryKeySelection) -> executor::plan::PrimaryKeySelection {
    use executor::plan::{PrimaryKeyOperand as Key, PrimaryKeySelection as Selection};
    use optimizer::access::{PrimaryKeyOperand, PrimaryKeySelection};
    let operand = |key| match key {
        PrimaryKeyOperand::Signed(n) => Key::Signed(n),
        PrimaryKeyOperand::Parameter(index) => Key::Parameter(index),
    };
    match selection {
        PrimaryKeySelection::Full => Selection::Full,
        PrimaryKeySelection::Point(key) => Selection::Point(operand(key)),
        PrimaryKeySelection::Range { lower, upper } => Selection::Range {
            lower: operand(lower),
            upper: operand(upper),
        },
    }
}

fn index_search(search: optimizer::access::IndexSearch) -> executor::plan::IndexSearch {
    use executor::plan::{IndexSearch as Search, TupleSearch};
    use optimizer::access::{IndexKey, IndexSearch};
    let scalar = |key| match key {
        IndexKey::Signed(n) => scalar::ScalarValue::bigint(n),
        IndexKey::Name(bytes) => scalar::ScalarValue::binary(bytes),
    };
    match search {
        IndexSearch::Point(key) => Search::Point(scalar(key)),
        IndexSearch::CoveringPoint { column, value } => Search::CoveringPoint { column, value: scalar(value) },
        IndexSearch::SignedRange { lower, upper } => Search::SignedRange { lower, upper },
        IndexSearch::Tuple(key) => Search::Tuple(TupleSearch {
            comparison: key.comparison,
            bound: key.bound.into_iter().map(scalar).collect(),
            bitmap: key.bitmap,
        }),
    }
}

pub(super) fn scan_access<I>(access: AccessStrategy<I>) -> ScanAccess<I> {
    match access {
        AccessStrategy::Base(access) => ScanAccess::Table(PrimaryScan::Serial(primary_selection(access))),
        AccessStrategy::Index { storage, value } => ScanAccess::Secondary { index: storage, key: index_search(value) },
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

fn apply_limit<T, I>(node: PhysicalNode<T, I>, limit: optimizer::RowLimit) -> PhysicalNode<T, I> {
    if limit.count.is_none() && limit.offset == 0 {
        return node;
    }
    PhysicalNode::Limit {
        input: Box::new(node),
        count: limit.count.unwrap_or(u64::MAX),
        offset: limit.offset,
    }
}

pub(super) fn generate_scalar_subquery<'sql, T, I, E: From<LoweringError>>(
    resolve_aggregate: impl Fn(&query::Aggregate) -> Result<AggregateDefinition, E>,
    spec: ProjectionSpec<'sql>, limit: optimizer::RowLimit, child: LoweredQuery<'sql, T, I>,
) -> Result<LoweredQuery<'sql, T, I>, E> {
    let Some(value) = child.plan.output.column(0).filter(|_| child.plan.output.len() == 1) else {
        return Err(LoweringError::Unsupported.into());
    };
    if !matches!(spec.projection.as_slice(), [TargetEntry { expression: Expr::Subquery { .. }, .. }]) {
        let input = PhysicalNode::ScalarSubquery { input: Box::new(child.plan.root),result_type:value.sql_type.clone() };
        let mut plan = project_query(resolve_aggregate, spec, Lowering::new(&[]).with_scalars(1), input, limit)?;
        plan.parameter_types.extend(child.parameter_types);
        return Ok(plan);
    }
    let projection = spec.projection;
    let mut source = &child.plan.root;
    while let PhysicalNode::Projection { input, .. } = source {
        source = input;
    }
    let nullable = value.nullable || !matches!(source, PhysicalNode::OneRow);
    let mut plan = PhysicalNode::ScalarSubquery { input: Box::new(child.plan.root), result_type:value.sql_type.clone() };
    if limit.count == Some(0) || limit.offset != 0 {
        plan = apply_limit(plan, limit);
    }
    let layout = RowLayout::new(vec![ColumnDesc { nullable, ..value.clone() }]);
    Ok(LoweredQuery { plan: PhysicalPlan { root: plan, output: layout }, parameter_types: child.parameter_types, output_columns: projection })
}

pub(super) fn project_query<'sql, T, I, E: From<LoweringError>>(
    resolve_aggregate: impl Fn(&query::Aggregate) -> Result<AggregateDefinition, E>,
    query: ProjectionSpec<'sql>,
    mut lowering: Lowering<'_>,
    input: PhysicalNode<T, I>,
    limit: optimizer::RowLimit,
) -> Result<LoweredQuery<'sql, T, I>, E> {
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
        // AggregateExpr::GroupKey forwards this value to the result. A key
        // written as an expression needs the same declaration as an alias.
        let target = match &key.expression {
            Expr::OutputRef { index, .. } => {
                Some(query.projection.get(index.0).ok_or(LoweringError::Unsupported)?)
            }
            expression => query.projection.iter().find(|entry| entry.expression == *expression),
        };
        let (expression, column) = match target {
            Some(entry) => (&entry.expression, target_column(entry)?),
            None => (&key.expression, output_column(&key.expression)?),
        };
        let slot = scalar::InputSlot(slots.len());
        group_keys.push(PhysicalSortKey { slot, descending: key.descending, nulls_first: key.nulls_first });
        slots.push(lowering.expression(expression)?);
        slot_expressions.push(expression);
        columns.push(column);
    }
    let has_aggregate = !query.having.is_empty() || query.projection.iter().any(|t| t.expression.contains_aggregate());
    let visible_width = query.projection.len();
    for item in &query.projection {
        output.push(target_column(item)?);
    }
    let mut result_exprs = query.projection.iter().map(|item| &item.expression).collect::<Vec<_>>();
    // An ORDER BY above grouping can depend on a key or aggregate that
    // is absent from the select list. Compute it at the same level as
    // visible expressions and discard its slot only after the final sort.
    if has_aggregate || !group_keys.is_empty() {
        for order in &query.order {
            if matches!(order.expression, Expr::OutputRef { .. }) || result_exprs.contains(&&order.expression) {
                continue;
            }
            if query.distinct {
                return Err(LoweringError::Unsupported.into());
            }
            output.push(output_column(&order.expression)?);
            result_exprs.push(&order.expression);
        }
    }
    let needs_projection = !query.having.is_empty() || output.len() > visible_width || has_aggregate && result_exprs.iter().any(|expr| {
        !matches!(expr, Expr::Aggregate(_)) && !slot_expressions.contains(expr)
    });
    let grouped = if needs_projection {
        let keys = slot_expressions.iter().map(|key| (*key).clone()).collect();
        Some(lowering.group_projection(keys, &result_exprs, &query.having)?)
    } else {
        None
    };
    let targets = match &grouped {
        Some(group) => group.inputs.iter().collect::<Vec<_>>(),
        None => query.projection.iter().map(|t| &t.expression).collect(),
    };
    let target_count = targets.len();
    for (idx,target) in targets.into_iter().enumerate() {
        let descriptor=if grouped.is_some(){output_column(target)?}else{output[idx].clone()};
        let (expression,column) = match target {
            Expr::Window(expression) => {
                if window.is_some()
                    || !expression.arguments.is_empty() || expression.frame_written
                {
                    return Err(LoweringError::Unsupported.into());
                }
                let function = sql_function::FunctionManager::prepare_window(expression.function.oid)
                    .ok_or(LoweringError::Unsupported)?;
                window = Some((scalar::InputSlot(slots.len()), &expression.specification, function));
                // The window operator fills this output slot after sorting.
                slots.push(scalar::PhysicalExpr::constant(
                    values::ScalarValue::NULL,
                    descriptor.sql_type.clone(),
                ));
                columns.push(descriptor);
                slot_expressions.push(target);
                continue;
            }
            Expr::Aggregate(aggregate) => {
                use sql_types::postgres::builtins::procedure::{
                    ARRAY_AGG_FINALFN, ARRAY_AGG_TRANSFN, STRING_AGG_FINALFN, STRING_AGG_TRANSFN,
                };
                let definition = resolve_aggregate(aggregate)?;
                if aggregate.distinct || (!aggregate.order.is_empty() && definition.transition != ARRAY_AGG_TRANSFN) {
                    return Err(LoweringError::Unsupported.into());
                }
                let slot = scalar::InputSlot(slots.len());
                let extremum = sql_types::postgres::builtins::procedure::extremum(definition.transition);
                let argument = match (definition.transition, aggregate.arguments.as_slice()) {
                    (_, [argument]) if extremum.is_some() && definition.transition_strict
                        && definition.final_function == Oid::INVALID && definition.initial_value.is_none()
                        && definition.result_type == definition.state_type
                        && (definition.result_type == descriptor.sql_type.oid()
                            || (definition.result_type == Oid::ANYENUM
                                && descriptor.sql_type.is_named_enum()
                                && argument.try_return_type() == Some(&descriptor.sql_type))) => {
                        aggregates.push(AggregateExpr::Extremum {
                            slot, maximum: extremum.ok_or(LoweringError::Unsupported)?,
                        });
                        argument
                    }
                    (ARRAY_AGG_TRANSFN, [argument]) if definition.final_function == ARRAY_AGG_FINALFN
                        && definition.state_type == Oid::INTERNAL && !definition.transition_strict
                        && definition.result_type == Oid::ANYARRAY && definition.initial_value.is_none() => {
                        let element = argument.sql_type().and_then(|t| t.builtin())
                            .ok_or(LoweringError::Unsupported)?;
                        if descriptor.sql_type.oid().array_element() != Some(element) {
                            return Err(LoweringError::Unsupported.into());
                        }
                        let mut order = Vec::with_capacity(aggregate.order.len());
                        for key in &aggregate.order {
                            let slot = scalar::InputSlot(slots.len());
                            slots.push(lowering.expression(&key.expression)?);
                            columns.push(output_column(&key.expression)?);
                            slot_expressions.push(&key.expression);
                            order.push(PhysicalSortKey { slot, descending: key.descending, nulls_first: key.nulls_first });
                        }
                        aggregates.push(AggregateExpr::ArrayAgg { slot: scalar::InputSlot(slots.len()), element, order });
                        argument
                    }
                    (STRING_AGG_TRANSFN, [value, delimiter]) if definition.final_function == STRING_AGG_FINALFN
                        && definition.state_type == Oid::INTERNAL && !definition.transition_strict
                        && definition.result_type == Oid::TEXT && descriptor.sql_type.oid() == Oid::TEXT
                        && definition.initial_value.is_none() => {
                        aggregates.push(AggregateExpr::StringAgg { slot, delimiter: scalar::InputSlot(slot.0 + 1) });
                        columns.push(output_column(value)?);
                        slots.push(lowering.expression(value)?);
                        slot_expressions.push(value);
                        delimiter
                    }
                    (_, [] | [_]) => {
                        if definition.result_type != descriptor.sql_type.oid() {
                            return Err(LoweringError::Unsupported.into());
                        }
                        let argument = aggregate.arguments.first();
                        let call = AggregateCall::new(definition, argument.map(|_| slot))
                            .ok_or(LoweringError::Unsupported)?;
                        aggregates.push(AggregateExpr::Call(call));
                        let Some(argument) = argument else { continue };
                        argument
                    }
                    _ => return Err(LoweringError::Unsupported.into()),
                };
                (argument, output_column(argument)?)
            }
            expression if !group_keys.is_empty() => {
                let slot = slot_expressions[..group_keys.len()].iter().zip(&columns)
                    .position(|(key, column)| *key == expression && column.sql_type == descriptor.sql_type)
                    .ok_or(LoweringError::Unsupported)?;
                aggregates.push(AggregateExpr::GroupKey(scalar::InputSlot(slot)));
                continue;
            }
            expression => (expression, descriptor),
        };
        slots.push(lowering.expression(expression)?);
        columns.push(column);
        slot_expressions.push(expression);
    }
    if !aggregates.is_empty() && (aggregates.len() != target_count || window.is_some()) {
        return Err(LoweringError::Unsupported.into());
    }
    let mut has_hidden_columns = output.len() > visible_width;
    if !query.order.is_empty() || query.distinct {
        let mut keys = Vec::new();
        for order in &query.order {
            let projected = if has_aggregate || !group_keys.is_empty() {
                match &order.expression {
                    Expr::OutputRef { index, .. } if index.0 < visible_width => Some(index.0),
                    expression => result_exprs.iter().position(|item| *item == expression),
                }
            } else {
                optimizer::key_output(&query.projection, &order.expression)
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
    let window_plan = if let Some((output, spec, function)) = window {
        if !group_keys.is_empty() {
            return Err(LoweringError::Unsupported.into());
        }
        let columns_before = slots.len();
        let mut compile_key = |expression: &Expr, descending, nulls_first| {
            let slot = if let Some(slot) = optimizer::key_output(&query.projection, expression) {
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
        Some((output, partition, keys, function))
    } else {
        None
    };
    if query.skip_sort {
        ordering = None;
    }
    let mut root = input;
    if !filter.is_empty() {
        root = PhysicalNode::Filter { input: Box::new(root), predicates: filter };
    }
    let final_projection = if !query.final_outputs.is_empty() {
        Some(projection::defer_outputs(&mut slots, &mut columns, &output, query.final_outputs)
            .map_err(LoweringError::from)?)
    } else {
        has_hidden_columns.then_some(Projection::Prefix(visible_width))
    };
    let projection = share_projection(slots, &columns).map_err(LoweringError::from)?;
    root = PhysicalNode::Projection {
        input: Box::new(root),
        expressions: projection,
    };
    let mut output = RowLayout::new(output);
    let post_group=grouped;let grouped = !aggregates.is_empty();
    if grouped || window_plan.is_some() || ordering.is_some() {
        let input_layout = Arc::new(RowLayout::new(columns));
        if grouped {
            if !group_keys.is_empty() {
                root = PhysicalNode::Sort {
                    input: Box::new(root),
                    input_layout: input_layout.clone(),
                    keys: group_keys.clone(),
                };
            }
            root = PhysicalNode::Aggregate {
                input: Box::new(root),
                input_layout: input_layout.clone(),
                keys: group_keys,
                expressions: aggregates,
            };
            if let Some(expression::GroupOutput { expressions, predicates, .. }) = post_group {
                if !predicates.is_empty() {
                    root = PhysicalNode::Filter { input: Box::new(root), predicates };
                }
                root = PhysicalNode::Projection {
                    input: Box::new(root),
                    expressions: share_projection(expressions, output.columns()).map_err(LoweringError::from)?,
                };
            }
        }
        if let Some((output, partition, keys, function)) = window_plan {
            if !keys.is_empty() {
                root = PhysicalNode::Sort { input: Box::new(root), input_layout: input_layout.clone(), keys };
            }
            root = PhysicalNode::RowNumber {
                function,
                input: Box::new(root),
                input_layout: input_layout.clone(),
                partition,
                output,
            };
        }
        if let Some(keys) = ordering {
            let input_layout = if grouped { Arc::new(output.clone()) } else { input_layout };
            let distinct_keys = query.distinct.then(|| keys.clone());
            root = PhysicalNode::Sort { input: Box::new(root), input_layout: input_layout.clone(), keys };
            if let Some(keys) = distinct_keys {
                root = PhysicalNode::Distinct { input: Box::new(root), input_layout, keys };
            }
        }
    }
    root = apply_limit(root, limit);
    if output.columns().len() > visible_width {
        output = RowLayout::new(output.columns()[..visible_width].to_vec());
    }
    if let Some(expressions) = final_projection {
        root = PhysicalNode::Projection { input: Box::new(root), expressions };
    }
    Ok(LoweredQuery {
        plan: PhysicalPlan { root, output },
        parameter_types: lowering.parameter_types(),
        output_columns: query.projection,
    })
}

// Rewrites can change the expression tree. The bound target still defines
// its output, including a typed NULL or a result with no rows.
fn check_result_type(ty: &SqlType, expression: &Expr) -> Result<(), LoweringError> {
    if ty.oid() == Oid::RECORD
        && matches!(expression, Expr::Call { sql: Some(def), .. }
            if def.plpgsql && !def.returns_set && def.result.oid() == ty.oid())
    {
        return Ok(());
    }
    check_declaration(ty)
}

fn target_column(item: &TargetEntry<'_>) -> Result<ColumnDesc, LoweringError> {
    check_projection(&item.expression)?;
    if let Some(declaration) = &item.sql_type {
        check_result_type(declaration, &item.expression)?;
        return Ok(ColumnDesc::new(declaration.clone(), item.expression.nullable()));
    }
    item.expression.projection_column().ok_or(LoweringError::Unsupported)
}

// A catalog declaration can be valid before its scalar kernel is installed.
// Reject it when constructing an executable plan, even for LIMIT 0.
fn check_declaration(declaration: &SqlType) -> Result<(), LoweringError> {
    if !declaration.supports_value()
        || declaration.numeric_spec().is_some() && declaration.decimal_parts().is_none()
    {
        return Err(LoweringError::Unsupported);
    }
    Ok(())
}

// Tuple and binary operands can occur inside predicates.
fn check_projection(expression: &Expr) -> Result<(), LoweringError> {
    if matches!(expression, Expr::Row(_))
        || matches!(expression, Expr::Literal(literal)
            if literal.form == query::LiteralForm::Hex && literal.return_type.is_binary_string())
    {
        return Err(LoweringError::Unsupported);
    }
    Ok(())
}

pub(super) fn output_column(expression: &Expr) -> Result<ColumnDesc, LoweringError> {
    check_projection(expression)?;
    expression
        .projection_column()
        .ok_or(LoweringError::Unsupported)
}

mod write;
pub use write::{generate_write, ColumnDefault, LoweredWrite, WriteColumn};

#[cfg(test)]
mod tests {
    use sql_types::Oid;
    use query::{Var, Comparison, Expr, Predicate, RelationIndex, ColumnRef};

    use values::ScalarValue;
    use super::Lowering;
    use charset::TextCollation;

    #[test]
    fn tuple_scan_keeps_the_selected_index_and_typed_prefix() {
        use executor::plan::{IndexSearch, ScanAccess};
        use optimizer::{access::{self, IndexKey}, path::AccessStrategy};

        let name = IndexKey::name(&Oid::NAME.sql_type(), "订单".as_bytes()).unwrap();
        let access = AccessStrategy::Index {
            storage: 17,
            value: access::IndexSearch::Tuple(access::TupleSearch {
                comparison: Comparison::Eq,
                bound: vec![IndexKey::Signed(-7), name],
                bitmap: false,
            }),
        };
        let ScanAccess::Secondary { index, key: IndexSearch::Tuple(key) } = super::scan_access(access) else {
            panic!("expected the selected tuple lookup");
        };
        assert_eq!(index, 17);
        assert_eq!(key.comparison, Comparison::Eq);
        assert!(!key.bitmap);
        assert_eq!(key.bound.len(), 2);
        assert_eq!(key.bound[0].as_i64().unwrap(), Some(-7));
        assert_eq!(key.bound[1].as_bytes().unwrap(), Some("订单".as_bytes()));
    }

    #[test]
    fn postgres_substring_uses_character_positions_and_strict_arguments() {
        scalar::with_test_context(|context| {
            use query::BoundParameter;
            use sql_types::postgres::{builtins::procedure, routines::routine};

            let compile = |oid| {
                let procedure = routine(oid).unwrap();
                let operands = procedure.args.iter().enumerate().map(|(index, ty)| {
                    Expr::Parameter(BoundParameter::Prepare {
                        index,
                        sql_type: Some(ty.sql_type()),
                    })
                }).collect();
                Lowering::new(&[]).expression(&Expr::Call {
                    sql: None,
                    function: procedure.into(),
                    operands,
                    return_type: procedure.result.sql_type(),
                    nullable: true,
                }).unwrap()
            };
            let text = |value: &str| ScalarValue::text(value.as_bytes().into(), TextCollation::C).unwrap();
            let int = ScalarValue::integer;
            let null = ScalarValue::NULL;
            let input = "Aé😀Z";
            for oid in [procedure::SUBSTR_TEXT_INT4, procedure::SUBSTRING_TEXT_INT4] {
                let program = compile(oid);
                let eval = |start| program.evaluate_without_row(&[text(input), int(start)], context);
                assert_eq!(program.result_type(), &Oid::TEXT.sql_type());
                assert_eq!(eval(i32::MIN), Ok(text(input)));
                assert_eq!(eval(0), Ok(text(input)));
                assert_eq!(eval(2), Ok(text("é😀Z")));
            }
            for oid in [procedure::SUBSTR_TEXT_INT4_INT4, procedure::SUBSTRING_TEXT_INT4_INT4] {
                let program = compile(oid);
                let eval = |value, start, length| program.evaluate_without_row(&[value, start, length], context);
                for (start, length, expected) in [
                    (i32::MIN, 3, ""), (-1, 3, "A"), (0, 3, "Aé"), (2, 2, "é😀"),
                    (2, 0, ""), (2, i32::MAX, "é😀Z"), (i32::MAX, 2, ""),
                ] {
                    assert_eq!(eval(text(input), int(start), int(length)), Ok(text(expected)));
                }
                assert_eq!(eval(null.clone(), int(1), int(-1)), Ok(null.clone()));
                assert_eq!(eval(text(input), null.clone(), int(-1)), Ok(null.clone()));
                assert_eq!(eval(text(input), int(1), null.clone()), Ok(null.clone()));
                let error: error::Error = eval(text(input), int(99), int(-1)).unwrap_err().into();
                let diagnostic = error.downcast_ref::<sql_error::Diagnostic>().unwrap();
                assert_eq!(diagnostic.state.code(), "22011");
                assert_eq!(diagnostic.message, "negative substring length not allowed");
            }
        })
    }

    #[test]
    fn numeric_casts_apply_each_use_site_without_constraining_the_parameter() {
        scalar::with_test_context(|context| {
            use query::{BoundParameter, Function};
            use sql_types::SqlType;
            use values::decimal::{Decimal, DecimalError};

            let parameter = Oid::NUMERIC.sql_type();
            let cast = |return_type| Expr::Call {
                sql: None,
                function: Function::Cast,
                operands: Box::new([Expr::Parameter(BoundParameter::Prepare {
                    index: 0,
                    sql_type: Some(parameter.clone()),
                })]),
                return_type,
                nullable: true,
            };
            let mut compiler = Lowering::new(&[]);
            let source = ScalarValue::decimal(Decimal::from_sql_text(b"1.235").unwrap()).unwrap();
            for (scale, expected) in [(2, "1.24"), (3, "1.235")] {
                let target = SqlType::numeric(9, scale).unwrap();
                let expr = compiler.expression(&cast(target.clone())).unwrap();
                let eval = |value| expr.evaluate_without_row(&[value], context);
                let result = eval(source.clone()).unwrap();
                assert_eq!(expr.result_type(), &target);
                assert_eq!(
                    result.as_decimal().unwrap().unwrap().to_sql_text(),
                    expected
                );
                assert_eq!(eval(ScalarValue::NULL), Ok(ScalarValue::NULL));
                let overflow = Decimal::from_sql_text(b"9999999.995").unwrap();
                assert_eq!(
                    eval(ScalarValue::decimal(overflow).unwrap()),
                    Err(scalar::Error::Decimal(DecimalError::OutOfRange))
                );
            }
            assert_eq!(compiler.parameter_types().get(&0), Some(&parameter));
        })
    }

    fn target(expression: Expr, ty: sql_types::SqlType) -> query::TargetEntry<'static> {
        query::TargetEntry {
            sql_type: Some(ty),
            expression,
            source_name: Default::default(),
            original_name: None,
            display_name: Default::default(),
            from_star: false,
            explicit_alias: false,
            parameter_template: None,
        }
    }

    #[test]
    fn output_keeps_bound_declarations_when_rewritten_to_null_or_empty() {
        use super::{project_query, ProjectionSpec};
        use executor::plan::PhysicalNode;
        use sql_types::{Oid, SqlType};

        let targets = [
            Oid::BOOL.sql_type(),
            Oid::OID.sql_type(),
            Oid::VARCHAR.declared(20).unwrap(),
            SqlType::numeric(9, 2).unwrap(),
            Oid::NUMERIC.sql_type(),
        ];
        let projection = targets
            .iter()
            .map(|ty| target(Expr::Null, ty.clone()))
            .collect();
        let spec = ProjectionSpec {
            projection,
            ..Default::default()
        };
        let lowered =
            project_query::<(), (), super::LoweringError>(|_| unreachable!(), spec, Lowering::new(&[]), PhysicalNode::OneRow, optimizer::RowLimit { count: Some(0), offset: 0 }).unwrap();
        for (index, expected) in targets.iter().enumerate() {
            let column = lowered.plan.output.column(index).unwrap();
            assert_eq!(&column.sql_type, expected);
            assert!(column.nullable);
        }
    }

    #[test]
    fn integer_token_boundaries_select_registered_types_before_projection() {
        scalar::with_test_context(|context| {
            let eval = |expr| {
                let compiled = Lowering::new(&[]).expression(&expr).unwrap();
                assert_eq!(compiled.result_type(), expr.return_type());
                compiled.evaluate_with_context(&[], context).unwrap()
            };
            let signed = |value| Expr::SignedInteger {
                value,
                length: 10,
                precision: 10,
            };
            let unsigned = |value| Expr::UnsignedInteger {
                value,
                length: 19,
                precision: 19,
            };
            // The binder folds a leading minus into the integer or decimal literal.
            let below_bigint = Expr::Literal(Box::new(query::Literal {
                bytes: Box::from(b"-9223372036854775809".as_slice()),
                form: query::LiteralForm::Decimal,
                return_type: sql_types::SqlType::decimal(19, 0).unwrap(),
            }));
            assert_eq!(
                eval(signed(i32::MAX.into())),
                ScalarValue::integer(i32::MAX)
            );
            assert_eq!(eval(signed(i64::MAX)), ScalarValue::bigint(i64::MAX));
            let boundary = i64::MIN.unsigned_abs();
            assert_eq!(
                eval(signed(i64::MIN)),
                ScalarValue::bigint(i64::MIN)
            );
            for (expr, expected) in [
                (unsigned(boundary), "9223372036854775808"),
                (below_bigint, "-9223372036854775809"),
            ] {
                let result = eval(expr);
                assert_eq!(
                    result.as_decimal().unwrap().unwrap().to_sql_text(),
                    expected
                );
            }
        })
    }

    #[test]
    fn narrow_arithmetic_overflow_is_checked_before_the_outer_call() {
        scalar::with_test_context(|context| {
            use query::BoundParameter;
            use sql_types::postgres::{builtins::procedure, routines::routine};

            let parameter = |index| Expr::Parameter(BoundParameter::Prepare {
                index,
                sql_type: Some(Oid::INT4.sql_type()),
            });
            let call = |oid, left, right| Expr::Call {
                sql: None,
                function: routine(oid).unwrap().into(),
                operands: Box::new([left, right]),
                return_type: Oid::INT4.sql_type(),
                nullable: true,
            };
            let sum = call(procedure::INT4PL, parameter(0), parameter(1));
            let difference = call(procedure::INT4MI, sum, parameter(1));
            let expression = Lowering::new(&[]).expression(&difference).unwrap();
            let evaluate = |value| {
                let values = [ScalarValue::integer(value), ScalarValue::integer(1)];
                expression.evaluate_without_row(&values, context)
            };
            assert_eq!(evaluate(42), Ok(ScalarValue::integer(42)));
            assert_eq!(evaluate(i32::MAX), Err(scalar::Error::SignedOutOfRange {
                width: sql_types::IntegerWidth::I32,
                value: i128::from(i32::MAX) + 1,
            }));
        })
    }

    #[test]
    fn convert_using_preserves_target_type_and_input_bytes() {
        scalar::with_test_context(|context| {
            use query::BoundParameter;
            use sql_types::SqlType;

            let bytes = "水".as_bytes();
            let target = SqlType::varchar(3, TextCollation::C);
            let expression = Expr::ConvertCharset {
                value: Box::new(Expr::Parameter(BoundParameter::Prepare {
                    index: 0,
                    sql_type: Some(Oid::BYTEA.sql_type()),
                })),
                return_type: target.clone(),
            };
            let compiled = Lowering::new(&[]).expression(&expression).unwrap();
            let evaluate = |value| compiled.evaluate_without_row(&[value], context);
            let expected = ScalarValue::text(bytes.into(), TextCollation::C).unwrap();
            assert_eq!(compiled.result_type(), &target);
            assert_eq!(evaluate(ScalarValue::binary(bytes.into())), Ok(expected));
            assert_eq!(evaluate(ScalarValue::NULL), Ok(ScalarValue::NULL));
        })
    }

    #[test]
    fn grouped_literals_use_the_bound_result_type() {
        use super::{project_query, ProjectionSpec};
        use executor::plan::{PhysicalNode, Projection, ProjectionItem};

        let number = Expr::UnsignedInteger {
            value: u64::MAX,
            length: 20,
            precision: 20,
        };
        let spec = ProjectionSpec {
            projection: vec![target(number.clone(), Oid::NUMERIC.sql_type())],
            group_keys: vec![query::SortKey {
                expression: number,
                descending: false,
                nulls_first: false,
            }],
            ..Default::default()
        };
        let plan =
            project_query::<(), (), super::LoweringError>(|_| unreachable!(), spec, Lowering::new(&[]), PhysicalNode::OneRow, optimizer::RowLimit::default())
                .unwrap()
                .plan;
        let PhysicalNode::Aggregate { input, input_layout, .. } = plan.root else {
            panic!()
        };
        let PhysicalNode::Sort { input, .. } = *input else {
            panic!()
        };
        let PhysicalNode::Projection {
            expressions: Projection::Expressions { items, .. },
            ..
        } = *input
        else {
            panic!()
        };
        let [ProjectionItem::Constant(result)] = items.as_slice() else {
            panic!()
        };
        assert_eq!(input_layout.column(0), plan.output.column(0));
        assert_eq!(plan.output.column(0).unwrap().sql_type, Oid::NUMERIC.sql_type());
        assert_eq!(
            result.as_decimal().unwrap().unwrap().to_sql_text(),
            u64::MAX.to_string()
        );
    }

    #[test]
    fn unsupported_declarations_are_rejected_before_execution() {
        use query::BoundParameter;
        use sql_types::{SqlType, Oid};

        for ty in [
            SqlType::numeric(300, 2).unwrap(),
            SqlType::numeric(9, -1).unwrap(),
            SqlType::numeric(3, 5).unwrap(),
            SqlType::opaque(Oid(13071), 13, Oid::INVALID).unwrap(),
        ] {
            let param = Expr::Parameter(BoundParameter::Prepare {
                index: 0,
                sql_type: Some(ty),
            });
            assert!(matches!(
                Lowering::new(&[]).expression(&param),
                Err(super::LoweringError::Unsupported)
            ));
        }
    }

    #[test]
    fn shared_scalar_program_filters_text_and_projects_by_physical_id() {
        scalar::with_test_context(|context| {
            let rule = TextCollation::C;
            let text = |id| {
                Expr::Column(ColumnRef::Column(Var {
                    relation: RelationIndex(0),
                    identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(
                        id,
                    )),
                    generated: false,
                    column_type: sql_types::ColumnDesc::new(
                        ::sql_types::postgres::Oid::VARCHAR.declared(20).unwrap(),
                        true,
                    ),
                    width: catalog_types::ColumnWidth::Default,
                }))
            };
            let text_type = rule;
            let mut compiler = Lowering::new(&[19, 21, 16]);
            let equivalent = compiler.predicate(&Predicate::Compare {
                comparison_type: query::ComparisonType::Text(rule),
                operator: query::ComparisonOperator::Native(Comparison::Eq), left: text(16), right: text(21),
            }).unwrap();
            let projection = compiler.expression(&text(16)).unwrap();
            let mut row = [ScalarValue::bigint(5), ScalarValue::text(b"e"[..].into(), text_type).unwrap(),
                ScalarValue::text("É ".as_bytes().into(), text_type).unwrap()];
            assert_eq!(equivalent.evaluate_with_context(&row, context).unwrap().truth(), Ok(values::Truth::False));
            row[1] = row[2].clone();
            assert_eq!(equivalent.evaluate_with_context(&row, context).unwrap().truth(), Ok(values::Truth::True));
            assert_eq!(projection.evaluate_with_context(&row, context).unwrap(), row[2]);
        })
    }
}
