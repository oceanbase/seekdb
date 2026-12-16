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
    SetOperator,
    query::{Query as ParsedQuery, SetQuery},
};

use sql_types::{
    IntegerType::{self, Signed, Unsigned},
    IntegerWidth::{Bits8, Bits16, Bits24, Bits32, Bits64},
};

use crate::{
    BindingCatalog, BoundParameter, Query, ColumnType, Expr, TargetEntry,
    ParameterType, BindingContext, QueryUse, SelectOptions, Sources, bind_query_block,
    cte::{CteScope, bind_common_tables},
    namespace::{Namespace, QueryScope, defer_host_group_checks},
    tail::{TailInput, TailScope},
    types::ScalarType,
};

pub use query::{SetOperation, SetInput, SetBranch};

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
                let Some(ty) = set_input_type(&column.expression, pull_up) else {
                    return Ok(None);
                };
                projection.push(TargetEntry {
                    logical_type: column.logical_type,
                    expression: Expr::OutputRef { index: crate::OutputOrdinal(index), ty },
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
        } else if !values || catalog.builtins().is_none() {
            for (index, (column, input)) in
                projection.iter_mut().zip(&branch.projection).enumerate()
            {
                let Some(ty) = set_input_type(&input.expression, pull_up)
                    .and_then(|right| merge_types(column.expression.scalar_type(), right))
                else {
                    return Ok(None);
                };
                column.logical_type = query::common_result_type(column.logical_type, input.logical_type);
                column.expression = Expr::OutputRef { index: crate::OutputOrdinal(index), ty };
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
        if let Some(builtins) = catalog.builtins() {
            let width = projection.len();
            for (index,column) in projection.iter_mut().enumerate() {
                let ty = crate::overload::common(builtins,
                    value_rows.iter_mut().skip(index).step_by(width), "UNION")?;
                column.logical_type = value_rows[index].logical_type();
                column.expression = Expr::OutputRef { index: crate::OutputOrdinal(index), ty: Some(ty) };
            }
        }
        let mut generated = None;
        if let Some(sequence) = context.generated_source_sequence {
            let Some((id, name)) = crate::sources::GeneratedSourceKind::Values
                .allocate(sequence.get(), |_| false) else { return Ok(None) };
            sequence.set(id);
            generated = Some((id, name));
        }
        SetInput::Values { rows: value_rows, generated }
    } else {
        if let Some(builtins) = catalog.builtins().filter(|_| union) {
            // The output type must describe actual branch values. Coerce
            // mixed PostgreSQL inputs before passing rows to Append.
            for (index, column) in projection.iter_mut().enumerate() {
                if branches.iter().all(|b| b.query.projection[index].logical_type == column.logical_type) {
                    continue;
                }
                let ty = crate::overload::common(builtins,
                    branches.iter_mut().map(|b| &mut b.query.projection[index].expression), "UNION")?;
                for branch in &mut branches {
                    let width = branch.query.projection.len();
                    let input = &mut branch.query.projection[index];
                    let target = input.expression.logical_type();
                    if input.logical_type != target {
                        if let (Some(set), Some(target)) = (&mut branch.query.set, target) {
                            // Values emits its cells directly. A cast on the output
                            // reference alone cannot change the values seen by Append.
                            if let SetInput::Values { rows, .. } = &mut set.input {
                                for cell in rows.iter_mut().skip(index).step_by(width) {
                                    let source = std::mem::replace(cell, Expr::Null);
                                    *cell = crate::overload::coerce(builtins, source, target,
                                        sql_types::postgres::routines::Coercion::Implicit)?;
                                }
                                input.expression = Expr::OutputRef {
                                    index: crate::OutputOrdinal(index), ty: Some(ty),
                                };
                            }
                        }
                    }
                    input.logical_type = target;
                }
                column.logical_type = branches[0].query.projection[index].logical_type;
                column.expression = Expr::OutputRef { index: crate::OutputOrdinal(index), ty: Some(ty) };
            }
        }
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
                Some(LookupError::UnknownColumn(name, crate::ColumnScope::Order, _))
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
        approximate: None,
        ann: None,
        subqueries: frame.subqueries.take(),
        common_tables,
        set: Some(Box::new(set)),
    }))
}

// An absent type represents SQL NULL. An absent result requests the compatibility path.
pub(crate) fn is_null_output(expression: &Expr) -> bool {
    matches!(
        expression,
        Expr::Null
            | Expr::IfNull { ty: None, .. }
            | Expr::JsonDocument { ty: None, .. }
            | Expr::Coalesce { ty: None, .. }
            | Expr::Truncate { ty: None, .. }
            | Expr::StringLength { kind: parser::expression::StringLengthKind::Characters, ty: None, .. }
            | Expr::Parameter(BoundParameter::Value {
                ty: ParameterType::Null,
                ..
            })
            | Expr::OutputRef { ty: None, .. }
    )
}

fn set_input_type(expression: &Expr, pull_up: bool) -> Option<Option<ColumnType>> {
    if is_null_output(expression) {
        return Some(None);
    }
    // Keep the operand's original type for ordering inside its branch.
    expression.scalar_type().map(|ty| {
        let mut ty = ty.enum_set_labels();
        ty.nullable |= !pull_up && !matches!(expression, Expr::Column(_));
        Some(ty)
    })
}

pub(crate) fn merge_types(
    left: Option<ColumnType>,
    right: Option<ColumnType>,
) -> Option<Option<ColumnType>> {
    if [left, right].into_iter().flatten().any(|ty| ty.scalar.is_enum_or_set()) {
        // The caller must choose whether ENUM and SET operands become label strings.
        return None;
    }
    let (mut left, right) = match (left, right) {
        (Some(left), Some(right)) => (left, right),
        (Some(mut ty), None) | (None, Some(mut ty)) => {
            ty.scalar = promote_small_integer(ty.scalar);
            ty.nullable = true;
            return Some(Some(ty));
        }
        (None, None) => return Some(None),
    };
    left.nullable |= right.nullable;
    if left
        == (ColumnType {
            nullable: left.nullable,
            ..right
        })
    {
        return Some(Some(left));
    }
    if let (Some(left_integer), Some(right_integer)) = (left.scalar.integer(), right.scalar.integer()) {
        left.precision = numeric_accuracy(left).0.max(numeric_accuracy(right).0);
        left.scalar = merge_integers(left_integer, right_integer);
        left.length = left.length.max(right.length);
    } else if let Some(scalar) = decimal_merge(left.scalar, right.scalar) {
        let (left_digits, left_scale) = numeric_accuracy(left);
        let (right_digits, right_scale) = numeric_accuracy(right);
        left.scale = left_scale.max(right_scale).min(30);
        left.precision = (left_digits.max(right_digits) + left.scale).min(65);
        left.scalar = scalar;
    } else if let Some(ty) = merge_varchar_integer(left, right) {
        left = ty;
    } else if left.scalar == right.scalar
        && left.collation == right.collation
        && left.length_in_characters == right.length_in_characters
        && left.precision == right.precision
        && left.scale == right.scale
        && left.scalar == ScalarType::Varchar
    {
        left.length = left.length.max(right.length);
    } else {
        return None;
    }
    Some(Some(left))
}

pub(crate) fn numeric_accuracy(ty: ColumnType) -> (i16, i16) {
    match ty.scalar.integer() {
        Some(integer) => (ty.precision.max(crate::types::integer_display_precision(integer)), 0),
        None => (ty.precision - ty.scale, ty.scale),
    }
}

pub(crate) fn promote_small_integer(ty: ScalarType) -> ScalarType {
    match ty {
        ScalarType::Integer(Signed(Bits8 | Bits16 | Bits24)) => ScalarType::Integer(Signed(Bits32)),
        ScalarType::Integer(Unsigned(Bits8 | Bits16 | Bits24)) => {
            ScalarType::Integer(Unsigned(Bits32))
        }
        _ => ty,
    }
}

fn decimal_merge(left: ScalarType, right: ScalarType) -> Option<ScalarType> {
    use ScalarType::*;
    if matches!(left, Decimal | UnsignedDecimal | CompactDecimal) {
        match right {
            CompactDecimal if left == CompactDecimal => Some(CompactDecimal),
            Decimal | UnsignedDecimal | CompactDecimal => {
                Some(if left == UnsignedDecimal && right == UnsignedDecimal {
                    UnsignedDecimal
                } else {
                    Decimal
                })
            }
            Integer(integer) => Some(match left {
                UnsignedDecimal if matches!(integer, Signed(_)) => Decimal,
                decimal => decimal,
            }),
            _ => None,
        }
    } else if left.integer().is_some() {
        decimal_merge(right, left)
    } else {
        None
    }
}

fn merge_varchar_integer(left: ColumnType, right: ColumnType) -> Option<ColumnType> {
    let (mut string, integer) = if left.scalar == ScalarType::Varchar {
        (left, right)
    } else {
        (right, left)
    };
    if string.scalar != ScalarType::Varchar || integer.scalar.integer().is_none() {
        return None;
    }
    string.length = string.length.max(i32::from(numeric_accuracy(integer).0));
    string.nullable |= integer.nullable;
    Some(string)
}

fn merge_integers(left: IntegerType, right: IntegerType) -> ScalarType {
    use ScalarType::{Decimal, Integer};
    if left == right {
        return Integer(left);
    }
    match (left, right) {
        (Signed(Bits64), Signed(_)) | (Signed(_), Signed(Bits64)) => Integer(Signed(Bits64)),
        (Signed(_), Signed(_)) => Integer(Signed(Bits32)),
        (Unsigned(Bits64), Unsigned(_)) | (Unsigned(_), Unsigned(Bits64)) => Integer(Unsigned(Bits64)),
        (Unsigned(_), Unsigned(_)) => Integer(Unsigned(Bits32)),
        (Unsigned(Bits64), _) | (_, Unsigned(Bits64)) => Decimal,
        (Signed(Bits64) | Unsigned(Bits32), _) | (_, Signed(Bits64) | Unsigned(Bits32)) => {
            Integer(Signed(Bits64))
        }
        _ => Integer(Signed(Bits32)),
    }
}
