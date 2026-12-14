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

use parser::{
    SetOperator,
    query::{Query, SetQuery},
};

use sql_types::{
    IntegerType::{self, Signed, Unsigned},
    IntegerWidth::{Bits32, Bits64},
};

use crate::{
    BindError, BindingCatalog, BoundQuery, ExpressionType, BoundExpr, OutputColumn,
    BindingContext, QueryUse, SelectOptions, Sources, bind_query_block,
    cte::{CteScope, bind_common_tables},
    namespace::{Namespace, QueryScope, defer_host_group_checks},
    tail::{TailInput, TailScope},
    types::LogicalTypeId,
};

pub use crate::bound::{BoundSet, SetInput, SetBranch};

pub(crate) fn bind_set<'sql, C: BindingCatalog>(
    query: Query<'sql>,
    set: SetQuery<'sql>,
    frame: QueryScope<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &C,
) -> Result<Option<BoundQuery<'sql>>, BindError<C::Error>> {
    let union = matches!(set.operator, SetOperator::Union | SetOperator::UnionAll);
    let values = union
        && context.allow_union_values
        && !query.has_into()
        && set.operands.len() >= 2
        && set.operands.iter().all(|operand| {
            operand
                .as_query()
                .is_some_and(Query::is_literal_query)
        });
    let Some(tail) = TailInput::read(query.order(), query.limit(), context, TailScope::Select)
    else {
        return Ok(None);
    };
    let outer = context;
    let context = BindingContext { allow_found_rows: false, ..outer };
    let Some(common_tables) = bind_common_tables(query.with_clause(), frame, context, catalog)? else {
        return Ok(None);
    };
    let local_ctes = CteScope::definitions(&common_tables, frame.ctes);
    let ctes = if common_tables.is_empty() {
        frame.ctes
    } else {
        Some(&local_ctes)
    };

    let mut branches = Vec::with_capacity(set.operands.len());
    let mut value_rows = Vec::new();
    let mut projection = Vec::new();
    let mut value_options = SelectOptions::default();
    for (row, operand) in set.operands.iter().enumerate() {
        let allow_found_rows = outer.allow_found_rows
            && (row == 0 || (values && !value_options.calc_found_rows));
        let branch_context = BindingContext { allow_found_rows, ..context };
        let Some(mut branch) = bind_query_block(
            operand,
            frame.original_sql,
            branch_context,
            catalog,
            frame.depth + 1,
            frame.deferred_child_checks,
            frame.parent,
            ctes,
            frame.view,
            QueryUse::SetBranch,
        )?
        else {
            return Ok(None);
        };
        defer_host_group_checks(&branch, frame.deferred_child_checks);
        let pull_up = union
            && branch.order.is_empty()
            && branch.limit.is_none()
            && branch
                .set
                .as_ref()
                .is_some_and(|child| child.operator == set.operator
                    && matches!(child.input, SetInput::Compound(_)));
        if row == 0 {
            if values && frame.depth == 0 && !context.values_target.is_empty() {
                if context.values_target.len() != branch.projection.len() {
                    return Err(BindError::ValuesTargetColumnCount(1));
                }
                if let Some(column) = context.values_target.iter().find(|column| column.generated) {
                    return Err(BindError::GeneratedValuesTarget {
                        table: column.table.to_vec(),
                        column: column.name.to_vec(),
                    });
                }
            }
            for (index, column) in branch.projection.iter_mut().enumerate() {
                let Some(input_type) = set_input_type(&column.expression, pull_up) else {
                    return Ok(None);
                };
                projection.push(OutputColumn {
                    expression: BoundExpr::OutputColumn {
                        index: crate::OutputOrdinal(index),
                        result_column_type: input_type,
                    },
                    source_name: column.source_name.clone(),
                    original_name: None,
                    display_name: column.display_name.clone(),
                    from_star: false,
                    explicit_alias: column.explicit_alias,
                    parameter_template: if values { column.parameter_template.take() } else { None },
                });
            }
        } else if projection.len() != branch.projection.len() {
            return Err(BindError::SetColumnCount);
        } else {
            for (index, (column, input)) in
                projection.iter_mut().zip(&branch.projection).enumerate()
            {
                let Some(input_type) = set_input_type(&input.expression, pull_up)
                    .and_then(|right| merge_types(column.expression.expression_type(), right))
                else {
                    return Ok(None);
                };
                column.expression = BoundExpr::OutputColumn {
                    index: crate::OutputOrdinal(index),
                    result_column_type: input_type,
                };
            }
        }

        if values {
            value_options.calc_found_rows |= branch.options.calc_found_rows;
            value_options.straight_join |= branch.options.straight_join;
            value_rows.extend(branch.projection.into_iter().map(|column| column.expression));
        } else {
            branches.push(SetBranch {
                query: branch,
                pull_up,
            });
        }
    }

    let input = if values {
        let mut generated = None;
        if let Some(sequence) = context.generated_source_sequence {
            let Some((id, name)) = crate::sources::GeneratedSourceKind::Values
                .allocate(sequence.get(), |_| false) else { return Ok(None) };
            sequence.set(id);
            generated = Some((id, name));
        }
        SetInput::Values { rows: value_rows, generated }
    } else {
        SetInput::Compound(branches)
    };
    finish_set(
        BoundSet {
            operator: set.operator,
            input,
        },
        projection,
        common_tables,
        tail,
        frame,
        context,
        catalog,
    ).map(|result| result.map(|mut query| {
        query.options = value_options;
        query
    }))
}

pub(crate) fn finish_set<'sql, C: BindingCatalog>(
    set: BoundSet<'sql>,
    projection: Vec<OutputColumn<'sql>>,
    common_tables: Vec<crate::BoundCommonTable<'sql>>,
    tail: TailInput<'sql>,
    frame: QueryScope<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &C,
) -> Result<Option<BoundQuery<'sql>>, BindError<C::Error>> {
    let local_ctes = CteScope::definitions(&common_tables, frame.ctes);
    let ctes = if common_tables.is_empty() {
        frame.ctes
    } else {
        Some(&local_ctes)
    };
    let scope = Namespace {
        output: Some(&projection),
        set_output: true,
        // Only the set output is local, but ORDER BY can still reference an enclosing query.
        query: Some(QueryScope { ctes, ..frame }),
        ..Namespace::from_tables(&[])
    };
    let tail = match tail.bind(&scope, context, catalog) {
        Err(BindError::SetOrderTable(_)) if matches!(set.input, SetInput::Values { .. }) => {
            // Qualified references can use the VALUES table name assigned by the optimizer.
            return Ok(None);
        }
        Err(BindError::UnknownColumn(name, crate::ColumnScope::Order))
            if matches!(set.input, SetInput::Values { .. })
                && name.to_ascii_lowercase().starts_with(b"column_") => return Ok(None),
        result => result?,
    };
    let Some(tail) = tail else {
        return Ok(None);
    };
    Ok(Some(BoundQuery {
        options: SelectOptions::default(),
        hints: crate::options::QueryHints::default(),
        lock: None,
        output_target: None,
        named_window_columns: Vec::new(),
        projection,
        relations: Vec::new(),
        sources: Sources {
            nodes: Vec::new(),
            roots: Vec::new(),
        },
        filter: Vec::new(),
        grouping: None,
        having: Vec::new(),
        warnings: Vec::new(),
        order: tail.order,
        limit: tail.limit,
        subqueries: frame.subqueries.take(),
        common_tables,
        set: Some(Box::new(set)),
    }))
}

// An absent type represents SQL NULL. An absent result requests the compatibility path.
pub(crate) fn is_null_output(expression: &BoundExpr) -> bool {
    expression.is_null_literal() || matches!(
        expression,
        BoundExpr::IfNull {
                result_column_type: None,
                ..
            }
            | BoundExpr::JsonDocument {
                result_column_type: None,
                ..
            }
            | BoundExpr::Coalesce {
                result_column_type: None,
                ..
            }
            | BoundExpr::Truncate {
                result_column_type: None,
                ..
            }
            | BoundExpr::StringLength {
                kind: parser::expression::StringLengthKind::Characters,
                result_column_type: None,
                ..
            }
            | BoundExpr::OutputColumn { result_column_type: None, .. }
    )
}

fn set_input_type(expression: &BoundExpr, pull_up: bool) -> Option<Option<ExpressionType>> {
    if is_null_output(expression) {
        return Some(None);
    }
    // Keep the operand's original type for ordering inside its branch.
    expression.expression_type().map(|input_type| {
        let mut output_type = input_type.enum_set_labels();
        output_type.nullable |= !pull_up && !matches!(expression, BoundExpr::Column(_));
        Some(output_type)
    })
}

pub(crate) fn merge_types(
    left: Option<ExpressionType>,
    right: Option<ExpressionType>,
) -> Option<Option<ExpressionType>> {
    if [left.as_ref(), right.as_ref()].into_iter().flatten().any(|column_type| column_type.id().is_enum_or_set()) {
        // The caller must choose whether ENUM and SET operands become label strings.
        return None;
    }
    let (mut left, right) = match (left, right) {
        (Some(left), Some(right)) => (left, right),
        (Some(mut column_type), None) | (None, Some(mut column_type)) => {
            promote_small_integer(&mut column_type);
            column_type.nullable = true;
            return Some(Some(column_type));
        }
        (None, None) => return Some(None),
    };
    let nullable = left.nullable || right.nullable;
    left.nullable = nullable;
    if left.logical_type == right.logical_type {
        left.widen_display(&right);
        return Some(Some(left));
    }
    let a = left.logical_type.as_integer();
    let b = right.logical_type.as_integer();
    if let (Some(a), Some(b)) = (a, b) {
        let precision = numeric_accuracy(&left).0.max(numeric_accuracy(&right).0);
        let merged = ExpressionType::number(merge_integers(a, b), precision, 0, nullable)?;
        return Some(Some(merged));
    }
    let exact = |value: &ExpressionType| value.logical_type.is_integer() || value.logical_type.decimal_parts().is_some();
    if exact(&left) && exact(&right) {
        let (left_digits, left_scale) = numeric_accuracy(&left);
        let (right_digits, right_scale) = numeric_accuracy(&right);
        let scale = left_scale.max(right_scale).min(30);
        let precision = (left_digits.max(right_digits) + scale).min(65);
        return Some(Some(ExpressionType::number(LogicalTypeId::Decimal, precision, scale, nullable)?));
    }
    let (string, other) = if left.id() == LogicalTypeId::Varchar { (left, right) } else { (right, left) };
    let length = if string.id() == LogicalTypeId::Varchar && other.logical_type.is_integer() {
        i32::from(numeric_accuracy(&other).0)
    } else if string.id() == other.id() && string.collation() == other.collation()
        && matches!(string.id(), LogicalTypeId::Varchar | LogicalTypeId::Varbinary)
    {
        other.length()
    } else {
        return None;
    };
    Some(Some(ExpressionType::string(string.id(), length.max(string.length()), string.collation(), nullable)?))
}

pub(crate) fn numeric_accuracy(column_type: &ExpressionType) -> (i16, i16) {
    match column_type.logical_type.as_integer() {
        Some(integer) => (column_type.precision().max(crate::types::integer_display_precision(integer)), 0),
        None => (column_type.precision() - column_type.scale(), column_type.scale()),
    }
}

pub(crate) fn promote_small_integer(column_type: &mut ExpressionType) {
    use LogicalTypeId::*;
    match column_type.id() {
        TinyInt | SmallInt | MediumInt => column_type.logical_type = sql_types::LogicalType::INTEGER,
        UnsignedTinyInt | UnsignedSmallInt | UnsignedMediumInt => column_type.logical_type = sql_types::LogicalType::UNSIGNED_INTEGER,
        _ => {}
    }
}

fn merge_integers(left: IntegerType, right: IntegerType) -> LogicalTypeId {
    use LogicalTypeId::*;
    if left == right {
        return sql_types::LogicalType::integer(left).id();
    }
    match (left, right) {
        (Signed(Bits64), Signed(_)) | (Signed(_), Signed(Bits64)) => LogicalTypeId::BigInt,
        (Signed(_), Signed(_)) => LogicalTypeId::Integer,
        (Unsigned(Bits64), Unsigned(_)) | (Unsigned(_), Unsigned(Bits64)) => LogicalTypeId::UnsignedBigInt,
        (Unsigned(_), Unsigned(_)) => LogicalTypeId::UnsignedInteger,
        (Unsigned(Bits64), _) | (_, Unsigned(Bits64)) => Decimal,
        (Signed(Bits64) | Unsigned(Bits32), _) | (_, Signed(Bits64) | Unsigned(Bits32)) => {
            LogicalTypeId::BigInt
        }
        _ => LogicalTypeId::Integer,
    }
}
