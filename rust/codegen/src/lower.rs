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
    pub parameter_types: BTreeMap<usize, LogicalType>,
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
    let records = query.projection.iter().any(|item| matches!(item.expression, Expr::Row(_)));
    if records && (query.distinct || !query.group_keys.is_empty()
        || query.projection.iter().any(|item| matches!(item.expression, Expr::Window(_) | Expr::Aggregate(_))))
    {
        return Err(LoweringError::Unsupported);
    }
    let mut scalar_slots = Vec::new();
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
    for item in &query.projection {
        let descriptor = target_column(item)?;
        output.push(descriptor.clone());
        if records {
            if matches!(item.expression, Expr::Row(_)) {
                scalar_slots.push(None);
                lowering.project_fields(&item.expression, &descriptor.logical_type, &mut slots, &mut columns)?;
                continue;
            }
            scalar_slots.push(Some(slots.len()));
        }
        let (expression, column) = match &item.expression {
            Expr::Window(expression) => {
                if window.is_some() || expression.function != WindowFunction::RowNumber
                    || !expression.arguments.is_empty() || expression.frame_written
                    || expression.distinct || expression.ignore_nulls
                {
                    return Err(LoweringError::Unsupported);
                }
                window = Some((scalar::InputSlot(slots.len()), &expression.specification));
                // The window operator fills this output slot after sorting.
                columns.push(descriptor);
                slots.push(scalar::PhysicalExpr::constant(values::ScalarValue::NULL));
                slot_expressions.push(&item.expression);
                continue;
            }
            Expr::Aggregate(aggregate) => {
                if aggregate.distinct || !aggregate.order.is_empty() {
                    return Err(LoweringError::Unsupported);
                }
                let slot = scalar::InputSlot(slots.len());
                let argument = match (aggregate.function, aggregate.arguments.as_slice()) {
                    (AggregateFunction::Count, []) => {
                        aggregates.push(AggregateExpr::CountAll);
                        continue;
                    }
                    (AggregateFunction::Count, [argument]) => {
                        aggregates.push(AggregateExpr::Count(slot));
                        argument
                    }
                    (AggregateFunction::Sum, [argument])
                        if output_column(argument)?.logical_type.is_integer()
                            && (descriptor.logical_type == LogicalType::I64
                                || descriptor.logical_type.is_decimal()) =>
                    {
                        aggregates.push(AggregateExpr::Sum {
                            slot,
                            result_type: descriptor.logical_type,
                        });
                        argument
                    }
                    _ => return Err(LoweringError::Unsupported),
                };
                (argument, output_column(argument)?)
            }
            expression if !group_keys.is_empty() => {
                let slot = slot_expressions[..group_keys.len()].iter().zip(&columns)
                    .position(|(key, column)| *key == expression && column.logical_type == descriptor.logical_type)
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
    if !aggregates.is_empty() && (aggregates.len() != output.len() || window.is_some()) {
        return Err(LoweringError::Unsupported);
    }
    let mut has_hidden_columns = false;
    let visible_width = if records { slots.len() } else { output.len() };
    if !query.order.is_empty() || query.distinct {
        let mut keys = Vec::new();
        for order in &query.order {
            let projected = match &order.expression {
                Expr::OutputRef { index, .. } if index.0 < output.len() => Some(index.0),
                expression => query.projection.iter().position(|item| item.expression == *expression),
            };
            let slot = if let Some(slot) = projected {
                if records { scalar_slots[slot].ok_or(LoweringError::Unsupported)? } else { slot }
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
            expressions: Projection::Prefix(visible_width),
        };
    }
    if records {
        root = PhysicalNode::Projection {
            input: Box::new(root),
            expressions: Projection::AssembleRecords(
                output.columns().iter().map(|column| column.logical_type.clone()).collect(),
            ),
        };
    }
    Ok(LoweredQuery {
        plan: PhysicalPlan { root, output },
        parameter_types: lowering.parameter_types(),
        output_columns: query.projection,
    })
}

// Rewrites can change the expression tree. The bound target still defines
// its output, including a typed NULL or a result with no rows.
fn target_column(item: &TargetEntry<'_>) -> Result<ColumnDesc, LoweringError> {
    check_projection(&item.expression)?;
    if let Some(declaration) = &item.logical_type {
        if matches!(item.expression, Expr::Row(_)) {
            if declaration.fields().is_none() || !declaration.has_value_layout() {
                return Err(LoweringError::Unsupported);
            }
            return Ok(ColumnDesc::new(declaration.clone(), false));
        }
        check_declaration(declaration)?;
        return Ok(ColumnDesc::new(declaration.clone(), item.expression.nullable()));
    }
    item.expression.projection_column().ok_or(LoweringError::Unsupported)
}

// A catalog declaration can be valid before its scalar kernel is installed.
// Reject it when constructing an executable plan, even for LIMIT 0.
fn check_declaration(declaration: &LogicalType) -> Result<(), LoweringError> {
    if declaration.physical_type().is_none()
        || declaration.numeric_spec().is_some() && declaration.decimal_parts().is_none()
    {
        return Err(LoweringError::Unsupported);
    }
    Ok(())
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
    fn numeric_casts_apply_each_use_site_without_constraining_the_parameter() {
        use query::{BoundParameter, Function};
        use types::LogicalType;
        use values::decimal::{Decimal, DecimalError};

        let parameter = LogicalType::NUMERIC;
        let cast = |return_type| Expr::Call {
            function: Function::Cast,
            operands: Box::new([Expr::Parameter(BoundParameter::Prepare {
                index: 0,
                logical_type: Some(parameter.clone()),
            })]),
            return_type,
            nullable: true,
        };
        let mut compiler = Lowering::new(&[]);
        let source = ScalarValue::decimal(Decimal::from_sql_text(b"1.235").unwrap()).unwrap();
        for (scale, expected) in [(2, "1.24"), (3, "1.235")] {
            let target = LogicalType::numeric(9, scale).unwrap();
            let expr = compiler.expression(&cast(target.clone())).unwrap();
            let eval = |value| expr.evaluate_without_row(&[value], Default::default());
            let result = eval(source.clone()).unwrap();
            assert_eq!(result.to_logical_type(), target);
            assert_eq!(
                result.as_decimal().unwrap().unwrap().to_sql_text(),
                expected
            );
            assert_eq!(eval(ScalarValue::NULL), Ok(ScalarValue::null(target)));
            let overflow = Decimal::from_sql_text(b"9999999.995").unwrap();
            assert_eq!(
                eval(ScalarValue::decimal(overflow).unwrap()),
                Err(scalar::Error::Decimal(DecimalError::OutOfRange))
            );
        }
        assert_eq!(compiler.parameter_types().get(&0), Some(&parameter));
    }

    fn target(expression: Expr, ty: types::LogicalType) -> query::TargetEntry<'static> {
        query::TargetEntry {
            logical_type: Some(ty),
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
        use types::{Oid, LogicalType};

        let targets = [
            LogicalType::BOOL,
            Oid::OID.logical_type(),
            Oid::VARCHAR.declared(20).unwrap(),
            LogicalType::numeric(9, 2).unwrap(),
            LogicalType::NUMERIC,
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
            project_query::<(), ()>(spec, Lowering::new(&[]), PhysicalNode::OneRow, 0).unwrap();
        for (index, expected) in targets.iter().enumerate() {
            let column = lowered.plan.output.column(index).unwrap();
            assert_eq!(&column.logical_type, expected);
            assert!(column.nullable);
        }
    }

    #[test]
    fn integer_token_boundaries_select_registered_types_before_projection() {
        use types::LogicalType;
        let eval = |expr| {
            let value = Lowering::new(&[])
                .expression(&expr)
                .unwrap()
                .evaluate(&[])
                .unwrap();
            assert_eq!(&value.to_logical_type(), expr.return_type());
            value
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
        let negate = |operand| Expr::Negate(Box::new(operand));
        assert_eq!(
            eval(signed(i32::MAX.into())),
            ScalarValue::integer(i32::MAX)
        );
        assert_eq!(eval(signed(i64::MAX)), ScalarValue::bigint(i64::MAX));
        let boundary = i64::MIN.unsigned_abs();
        assert_eq!(
            eval(negate(unsigned(boundary))),
            ScalarValue::bigint(i64::MIN)
        );
        for (expr, expected) in [
            (unsigned(boundary), "9223372036854775808"),
            (negate(unsigned(boundary + 1)), "-9223372036854775809"),
        ] {
            let result = eval(expr);
            assert_eq!(result.to_logical_type(), LogicalType::NUMERIC);
            assert_eq!(
                result.as_decimal().unwrap().unwrap().to_sql_text(),
                expected
            );
        }
    }

    #[test]
    fn grouped_literals_use_the_bound_result_type() {
        use super::{project_query, ProjectionSpec};
        use executor::plan::{PhysicalNode, Projection, ProjectionItem};
        use types::LogicalType;

        let number = Expr::UnsignedInteger {
            value: u64::MAX,
            length: 20,
            precision: 20,
        };
        let spec = ProjectionSpec {
            projection: vec![target(number.clone(), LogicalType::NUMERIC)],
            group_keys: vec![query::SortKey {
                expression: number,
                descending: false,
                nulls_first: false,
            }],
            ..Default::default()
        };
        let plan =
            project_query::<(), ()>(spec, Lowering::new(&[]), PhysicalNode::OneRow, u64::MAX)
                .unwrap()
                .plan;
        let PhysicalNode::Aggregate { input, .. } = plan.root else {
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
        assert_eq!(
            result.to_logical_type(),
            plan.output.column(0).unwrap().logical_type
        );
        assert_eq!(result.to_logical_type(), LogicalType::NUMERIC);
        assert_eq!(
            result.as_decimal().unwrap().unwrap().to_sql_text(),
            u64::MAX.to_string()
        );
    }

    #[test]
    fn row_constructors_preserve_field_declarations_and_reject_untyped_layouts() {
        use super::{project_query, ProjectionSpec};
        use executor::plan::{PhysicalNode, Projection, ProjectionItem};
        use types::{Oid, LogicalType};

        let fields = vec![Expr::Row(vec![Expr::Null]), Expr::Row(vec![]), Expr::Null];
        let amount = LogicalType::numeric(9, 2).unwrap();
        let unknown = Oid::UNKNOWN.logical_type();
        let row = LogicalType::row([
            LogicalType::row([amount.clone()]),
            LogicalType::row([]),
            unknown.clone(),
        ]);
        let prepare = |ty| {
            let spec = ProjectionSpec {
                projection: vec![target(Expr::Row(fields.clone()), ty)],
                ..Default::default()
            };
            project_query::<(), ()>(spec, Lowering::new(&[]), PhysicalNode::OneRow, u64::MAX)
        };
        assert!(prepare(LogicalType::row([])).is_err());
        assert!(prepare(LogicalType::I64).is_err());
        let plan = prepare(row.clone()).unwrap().plan;
        let column = plan.output.column(0).unwrap();
        assert_eq!(column.logical_type, row);
        assert!(!column.nullable);
        let PhysicalNode::Projection {
            input,
            expressions: Projection::AssembleRecords(types),
        } = plan.root
        else {
            panic!()
        };
        assert_eq!(types, [row]);
        let PhysicalNode::Projection {
            expressions: Projection::Expressions { items, .. },
            ..
        } = *input
        else {
            panic!()
        };
        let [ProjectionItem::Constant(first), ProjectionItem::Constant(second)] = items.as_slice()
        else {
            panic!()
        };
        assert_eq!(first, &ScalarValue::null(amount));
        assert_eq!(second, &ScalarValue::null(unknown));
    }

    #[test]
    fn unsupported_declarations_are_rejected_before_execution() {
        use query::BoundParameter;
        use types::{LogicalType, Oid};

        for ty in [
            LogicalType::numeric(300, 2).unwrap(),
            LogicalType::numeric(9, -1).unwrap(),
            LogicalType::numeric(3, 5).unwrap(),
            LogicalType::opaque(Oid(13071), 13, Oid::INVALID).unwrap(),
            LogicalType::row([LogicalType::I64]),
        ] {
            let param = Expr::Parameter(BoundParameter::Prepare {
                index: 0,
                logical_type: Some(ty),
            });
            assert!(matches!(
                Lowering::new(&[]).expression(&param),
                Err(super::LoweringError::Unsupported)
            ));
        }
    }

    #[test]
    fn shared_scalar_program_filters_text_and_projects_by_physical_id() {
        let rule = TextCollation::C;
        let text = |id| {
            Expr::Column(ColumnRef::Column(Var {
                relation: RelationIndex(0),
                identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(
                    id,
                )),
                generated: false,
                column_type: types::ColumnDesc::new(
                    ::types::postgres::Oid::VARCHAR.declared(20).unwrap(),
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
