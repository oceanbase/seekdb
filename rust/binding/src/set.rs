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

use catalog_metadata::ColumnWidth;
use ::types::LogicalType;
use crate::{
    BindError, BindingCatalog, BoundQuery, BoundExpr, OutputColumn, BindingContext, QueryUse,
    SelectOptions, Sources, bind_query_block,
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
                let Some(input_type) = set_input_type(&column.expression) else {
                    return Ok(None);
                };
                projection.push(OutputColumn {
                    expression: set_output(
                        index,
                        input_type,
                        set_nullable(&column.expression, pull_up),
                    ),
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
                let left = column
                    .expression
                    .operand_type()
                    .map(|declaration| (declaration.clone(), column.expression.width()));
                let Some(merged) =
                    set_input_type(&input.expression).and_then(|right| merge_types(left, right))
                else {
                    return Ok(None);
                };
                let nullable =
                    column.expression.nullable() || set_nullable(&input.expression, pull_up);
                column.expression = set_output(index, merged, nullable);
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

// Only these specific empty results contribute a NULL input to set inference.
// A missing parameter constraint alone must never be treated as NULL.
pub(crate) fn is_null_output(expression: &BoundExpr) -> bool {
    expression.is_null_literal()
        || matches!(expression, BoundExpr::JsonDocument { .. } | BoundExpr::StringLength { .. } if expression.try_return_type().is_some_and(|declaration|declaration.id()==LogicalTypeId::Null))
        || matches!(
            expression,
            BoundExpr::IfNull {
                return_type: None,
                ..
            } | BoundExpr::Coalesce {
                return_type: None,
                ..
            } | BoundExpr::Truncate {
                return_type: None,
                ..
            } | BoundExpr::StringLength {
                kind: parser::expression::StringLengthKind::Characters,
                return_type: None,
                ..
            } | BoundExpr::OutputColumn {
                return_type: None,
                ..
            }
        )
}

fn set_nullable(expression: &BoundExpr, pull_up: bool) -> bool {
    expression.nullable()
        || is_null_output(expression)
        || (!pull_up && !matches!(expression, BoundExpr::Column(_)))
}

fn set_output(
    index: usize,
    output: Option<(LogicalType, ColumnWidth)>,
    nullable: bool,
) -> BoundExpr {
    let (return_type, display_width) = output.unzip();
    BoundExpr::OutputColumn {
        index: crate::OutputOrdinal(index),
        return_type,
        display_width: display_width.unwrap_or_default(),
        nullable,
    }
}

fn set_input_type(expression: &BoundExpr) -> Option<Option<(LogicalType, ColumnWidth)>> {
    if is_null_output(expression) {
        return Some(None);
    }
    // Preserve the original operand for ordering inside its branch.
    let declaration = expression.operand_type()?;
    let result = crate::types::label_string(declaration).unwrap_or_else(|| declaration.clone());
    Some(Some((result, expression.width())))
}

/// Widen a compatible string bound without changing the collation or the
/// display attributes of an unrelated type.
pub(crate) fn widen_string(left: &mut LogicalType, right: &LogicalType) {
    if left.id() == right.id()
        && left.collation() == right.collation()
        && (right.max_chars() > left.max_chars() || right.binary_width() > left.binary_width())
    {
        *left = right.clone();
    }
}

pub(crate) fn merge_types(
    left: Option<(LogicalType, ColumnWidth)>,
    right: Option<(LogicalType, ColumnWidth)>,
) -> Option<Option<(LogicalType, ColumnWidth)>> {
    if left
        .iter()
        .chain(&right)
        .any(|(declaration, _)| declaration.id().is_enum_or_set())
    {
        // The caller decides whether to project ENUM and SET as label strings.
        return None;
    }
    let ((left, left_width), (right, right_width)) = match (left, right) {
        (Some(left), Some(right)) => (left, right),
        (Some((mut declaration, width)), None) | (None, Some((mut declaration, width))) => {
            promote_small_integer(&mut declaration);
            return Some(Some((declaration, width)));
        }
        (None, None) => return Some(None),
    };
    if left == right {
        let width = left_width.widest(right_width, &left);
        return Some(Some((left, width)));
    }
    if let (Some(a), Some(b)) = (left.integer_id(), right.integer_id()) {
        let precision = numeric_accuracy(&left, left_width)
            .0
            .max(numeric_accuracy(&right, right_width).0);
        let merged = crate::types::number(merge_integers(a, b), precision, 0)?;
        return Some(Some((
            merged,
            ColumnWidth::declared(precision, precision.into()),
        )));
    }
    let exact = |value: &LogicalType| value.is_integer() || value.decimal_parts().is_some();
    if exact(&left) && exact(&right) {
        let (left_digits, left_scale) = numeric_accuracy(&left, left_width);
        let (right_digits, right_scale) = numeric_accuracy(&right, right_width);
        let scale = left_scale.max(right_scale).min(30);
        let precision = (left_digits.max(right_digits) + scale).min(65);
        return Some(Some((
            crate::types::number(LogicalTypeId::Decimal, precision, scale)?,
            ColumnWidth::Length(precision.into()),
        )));
    }
    let (mut string, other, width) = if left.id() == LogicalTypeId::Varchar {
        (left, right, right_width)
    } else {
        (right, left, left_width)
    };
    if string.id() == LogicalTypeId::Varchar && other.is_integer() {
        let length = u32::try_from(numeric_accuracy(&other, width).0).ok()?;
        if length > string.max_chars()? {
            string = LogicalType::varchar(length, string.collation()?);
        }
    } else if string.id() == other.id()
        && string.collation() == other.collation()
        && matches!(
            string.id(),
            LogicalTypeId::Varchar | LogicalTypeId::Varbinary
        )
    {
        widen_string(&mut string, &other);
    } else {
        return None;
    }
    Some(Some((string, ColumnWidth::Default)))
}

pub(crate) fn numeric_accuracy(declaration: &LogicalType, width: ColumnWidth) -> (i16, i16) {
    let precision = width.precision(declaration);
    match declaration.integer_id() {
        Some(integer) => (
            precision.max(crate::types::integer_display_precision(integer)),
            0,
        ),
        None => (precision - declaration.scale(), declaration.scale()),
    }
}

pub(crate) fn promote_small_integer(declaration: &mut LogicalType) {
    use LogicalTypeId::*;
    match declaration.id() {
        I8 | I16 | I24 => *declaration = LogicalType::I32,
        U8 | U16 | U24 => *declaration = LogicalType::U32,
        _ => {}
    }
}

fn merge_integers(
    left: ::types::LogicalTypeId,
    right: ::types::LogicalTypeId,
) -> LogicalTypeId {
    use LogicalTypeId::*;
    if left == right {
        return left;
    }
    let has = |id| left == id || right == id;
    if left.is_signed_integer() && right.is_signed_integer() {
        if has(I64) {
            I64
        } else {
            I32
        }
    } else if left.is_unsigned_integer() && right.is_unsigned_integer() {
        if has(U64) {
            U64
        } else {
            U32
        }
    } else if has(U64) {
        Decimal
    } else if has(I64) || has(U32) {
        I64
    } else {
        I32
    }
}
