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

use crate::namespace::LookupError;
use parser::{
    query::{Query as ParsedQuery, SetQuery},
    SetOperator,
};

use crate::{
    bind_query_block,
    cte::{bind_common_tables, CteScope},
    namespace::{defer_host_group_checks, Namespace, QueryScope},
    tail::{TailInput, TailScope},
    BindingCatalog, BindingContext, Expr, Query, QueryUse, SelectOptions, Sources, TargetEntry,
};
use ::types::LogicalType;
use catalog_types::ColumnWidth;

pub use query::{SetBranch, SetInput, SetOperation};

pub(crate) fn bind_set<'sql, C: BindingCatalog>(
    query: ParsedQuery<'sql>,
    set: SetQuery<'sql>,
    frame: QueryScope<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &C,
) -> error::Result<Option<Query<'sql>>> {
    let union = matches!(set.operator, SetOperator::Union | SetOperator::UnionAll);
    let values = union
        && context.allow_union_values
        && !query.has_into()
        && set.operands.len() >= 2
        && set.operands.iter().all(|operand| {
            operand
                .as_query()
                .is_some_and(ParsedQuery::is_literal_query)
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
                    return Err(crate::diagnostic::values_width());
                }
                if let Some(column) = context.values_target.iter().find(|column| column.generated) {
                    return Err(crate::diagnostic::generated_column(column.table, column.name));
                }
            }
            for (index, column) in branch.projection.iter_mut().enumerate() {
                // Catalog overload resolution below considers every branch at once.
                let input_type = if context.catalog_types {
                    None
                } else if let Some(ty) = set_input_type(&column.expression) {
                    ty
                } else {
                    return Ok(None);
                };
                projection.push(TargetEntry {
                    logical_type: input_type.as_ref().map(|(ty, _)| ty.clone()),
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
            return Err(crate::diagnostic::query_width());
        } else if !context.catalog_types {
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
                column.logical_type = merged.as_ref().map(|(ty, _)| ty.clone());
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

    if let Some(builtins) = catalog.builtins() {
        let width = projection.len();
        let construct = match set.operator {
            SetOperator::Intersect => "INTERSECT",
            SetOperator::Except => "EXCEPT",
            _ => "UNION",
        };
        for (index, column) in projection.iter_mut().enumerate() {
            let ty = if values {
                crate::overload::common(
                    builtins, value_rows.iter_mut().skip(index).step_by(width), construct,
                )?
            } else {
                let expressions = branches.iter_mut()
                    .map(|branch| &mut branch.query.projection[index].expression);
                let ty = crate::overload::common(builtins, expressions, construct)?;
                for branch in &mut branches {
                    branch.query.projection[index].logical_type = Some(ty.logical_type.clone());
                }
                ty
            };
            column.logical_type = Some(ty.logical_type.clone());
            column.expression = set_output(index, Some((ty.logical_type, ColumnWidth::Default)), ty.nullable);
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
        SetOperation {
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
    set: SetOperation<'sql>,
    projection: Vec<TargetEntry<'sql>>,
    common_tables: Vec<crate::CommonTableExpr<'sql>>,
    tail: TailInput<'sql>,
    frame: QueryScope<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &C,
) -> error::Result<Option<Query<'sql>>> {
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
        Err(error) if matches!(set.input, SetInput::Values { .. }) => {
            // The optimizer can assign a table name and column_N aliases to VALUES.
            match error.downcast_ref() {
                Some(LookupError::SetOrderTable(_)) => return Ok(None),
                Some(LookupError::UnknownColumn(name, crate::ColumnScope::Order))
                    if name.to_ascii_lowercase().starts_with(b"column_") => return Ok(None),
                _ => return Err(error),
            }
        }
        result => result?,
    };
    let Some(tail) = tail else {
        return Ok(None);
    };
    Ok(Some(Query {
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
pub(crate) fn is_null_output(expression: &Expr) -> bool {
    expression.is_null_literal()
        || matches!(expression, Expr::JsonDocument { .. } | Expr::StringLength { .. } if expression.try_return_type().is_some_and(|declaration|declaration.is_null()))
        || matches!(
            expression,
            Expr::IfNull {
                return_type: None,
                ..
            } | Expr::Coalesce {
                return_type: None,
                ..
            } | Expr::Truncate {
                return_type: None,
                ..
            } | Expr::StringLength {
                kind: parser::expression::StringLengthKind::Characters,
                return_type: None,
                ..
            } | Expr::OutputRef {
                return_type: None,
                ..
            }
        )
}

fn set_nullable(expression: &Expr, pull_up: bool) -> bool {
    expression.nullable()
        || is_null_output(expression)
        || (!pull_up && !matches!(expression, Expr::Column(_)))
}

fn set_output(
    index: usize,
    output: Option<(LogicalType, ColumnWidth)>,
    nullable: bool,
) -> Expr {
    let (return_type, display_width) = output.unzip();
    Expr::OutputRef {
        index: crate::OutputOrdinal(index),
        return_type,
        display_width: display_width.unwrap_or_default(),
        nullable,
    }
}

fn set_input_type(expression: &Expr) -> Option<Option<(LogicalType, ColumnWidth)>> {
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
    if ((left.is_char() && right.is_char())
        || (left.is_varchar() && right.is_varchar())
        || (left.is_fixed_binary() && right.is_fixed_binary())
        || (left.is_varbinary() && right.is_varbinary()))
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
        .any(|(declaration, _)| declaration.is_enum_or_set())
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
    if let (Some(a), Some(b)) = (left.integer_width(), right.integer_width()) {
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
            crate::types::number(LogicalType::NUMERIC, precision, scale)?,
            ColumnWidth::Length(precision.into()),
        )));
    }
    let (mut string, other, width) = if left.is_varchar() {
        (left, right, right_width)
    } else {
        (right, left, left_width)
    };
    if string.is_varchar() && other.is_integer() {
        let length = u32::try_from(numeric_accuracy(&other, width).0).ok()?;
        if length > string.max_chars()? {
            string = LogicalType::varchar(length, string.collation()?);
        }
    } else if ((string.is_varchar() && other.is_varchar())
        || (string.is_varbinary() && other.is_varbinary()))
        && string.collation() == other.collation()
    {
        widen_string(&mut string, &other);
    } else {
        return None;
    }
    Some(Some((string, ColumnWidth::Default)))
}

pub(crate) fn numeric_accuracy(declaration: &LogicalType, width: ColumnWidth) -> (i16, i16) {
    let precision = width.precision(declaration);
    match declaration.integer_width() {
        Some(integer) => (
            precision.max(crate::types::integer_display_precision(integer)),
            0,
        ),
        None => (precision - declaration.scale(), declaration.scale()),
    }
}

pub(crate) fn promote_small_integer(declaration: &mut LogicalType) {
    use ::types::IntegerWidth::*;
    match declaration.integer_width() {
        Some(I8 | I16 | I24) => *declaration = LogicalType::I32,
        Some(U8 | U16 | U24) => *declaration = LogicalType::U32,
        _ => {}
    }
}

fn merge_integers(left: ::types::IntegerWidth, right: ::types::IntegerWidth) -> LogicalType {
    use ::types::IntegerWidth::*;
    if left == right {
        return LogicalType::integer(left);
    }
    let has = |id| left == id || right == id;
    if left.is_signed_integer() && right.is_signed_integer() {
        if has(I64) {
            LogicalType::I64
        } else {
            LogicalType::I32
        }
    } else if left.is_unsigned_integer() && right.is_unsigned_integer() {
        if has(U64) {
            LogicalType::U64
        } else {
            LogicalType::U32
        }
    } else if has(U64) {
        LogicalType::NUMERIC
    } else if has(I64) || has(U32) {
        LogicalType::I64
    } else {
        LogicalType::I32
    }
}
