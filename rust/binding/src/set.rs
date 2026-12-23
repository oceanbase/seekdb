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
use ::sql_types::{Oid, SqlType};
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
    // VALUES resolves whole columns at once. A SELECT set must retain
    // its branches: a later input can widen a completed binary result.
    let values = union
        && (!context.catalog_types || query.values_list())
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
    let mut value_options = SelectOptions { values_list: query.values_list(), ..Default::default() };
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
                    return Err(crate::diagnostic::generated_insert(column.table, column.name, context.catalog_types));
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
                    sql_type: input_type.as_ref().map(|(ty, _)| ty.clone()),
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
                column.sql_type = merged.as_ref().map(|(ty, _)| ty.clone());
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
                execution: Default::default(),
            });
        }
    }

    if let Some(builtins) = catalog.builtins() {
        let width = projection.len();
        let separate = set.operator == SetOperator::UnionAll && !values
            && branches.iter().all(|branch| branch.query.set.is_none());
        let mut boundaries = std::collections::BTreeMap::new();
        let construct = match set.operator {
            SetOperator::Intersect | SetOperator::IntersectAll => "INTERSECT",
            SetOperator::Except | SetOperator::ExceptAll => "EXCEPT",
            _ => "UNION",
        };
        let construct = if query.values_list() { "VALUES" } else { construct };
        for (index, column) in projection.iter_mut().enumerate() {
            let mut inputs: Vec<_> = if values {
                value_rows.iter_mut().skip(index).step_by(width).collect()
            } else {
                branches.iter_mut().map(|b| &mut b.query.projection[index].expression).collect()
            };
            let position = |row: usize| {
                let projection = set.operands.get(row)?.as_query()?.projections().nth(index)?;
                Some(crate::boolean::offset(projection.expression().as_node()))
            };
            // The parser flattens like operators. SQL set operations still
            // form a binary tree, whereas VALUES resolves the entire column.
            let first = if query.values_list() { inputs.len() } else { inputs.len().min(2) };
            let mut ty = crate::overload::common_at(builtins, &mut inputs[..first], construct, position)?;
            for row in first..inputs.len() {
                let mut prior = set_output(index, Some((ty.sql_type.clone(), ColumnWidth::Default)), ty.nullable);
                let next = crate::overload::common_at(
                    builtins, &mut [&mut prior, inputs[row]], construct, |side| position(row - 1 + side),
                )?;
                if separate && ty.sql_type != next.sql_type {
                    // common_at bound the coercion to the result of the
                    // prefix. Do not repeat it below earlier set boundaries.
                    boundaries.entry(row).or_insert_with(|| vec![None; width])[index] = Some(prior);
                } else if ty.sql_type != next.sql_type {
                    for expr in &mut inputs[..row] {
                        crate::overload::coerce_common(builtins, expr, &next.sql_type)?;
                    }
                }
                ty = next;
            }
            for branch in &mut branches {
                let input = &mut branch.query.projection[index];
                if separate {
                    input.sql_type = input.expression.sql_type();
                } else if input.sql_type.as_ref() != Some(&ty.sql_type) {
                    // A nested VALUES node emits its cells directly.
                    if let Some(SetOperation { input: SetInput::Values { rows, .. }, .. }) = branch.query.set.as_deref_mut() {
                        for cell in rows.iter_mut().skip(index).step_by(width) {
                            crate::overload::coerce_common(builtins, cell, &ty.sql_type)?;
                        }
                        input.expression = set_output(index, Some((ty.sql_type.clone(), ColumnWidth::Default)), ty.nullable);
                    }
                    input.sql_type = Some(ty.sql_type.clone());
                }
            }
            column.sql_type = Some(ty.sql_type.clone());
            column.expression = set_output(index, Some((ty.sql_type, ColumnWidth::Default)), ty.nullable);
        }
        if !boundaries.is_empty() {
            branches = group_prefixes(branches, boundaries);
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
        query.options.values_list = set.values_list;
        query
    }))
}

// ORDER BY resolves against the leftmost output. Other branch labels
// remain available for diagnostics, never for binding an expression.
fn hidden_columns(input: &SetInput<'_>, name: &[u8], catalog: &impl BindingCatalog) -> usize {
    let SetInput::Compound(branches) = input else { return 0 };
    branches.iter().map(|branch| {
        if let Some(set) = &branch.query.set {
            if matches!(set.input, SetInput::Compound(_)) {
                return hidden_columns(&set.input, name, catalog);
            }
        }
        usize::from(branch.query.projection.iter()
            .any(|item| catalog.identifier_names_equal(&item.display_name, name)))
    }).sum()
}

// Sortable immutable constants do not affect the grouping order.
pub(super) fn group_key_type(expr: &Expr) -> Option<&SqlType> {
    let ty = expr.try_return_type()?;
    let oid = ty.base_type().oid();
    if matches!(oid.array_element().unwrap_or(oid), Oid::XID | Oid::ACLITEM)
        || expr.depends_on_row() || !expr.is_immutable() || expr.uses_parameter() {
        Some(ty)
    } else {
        None
    }
}

// A single group operation must be able to compare every key by the
// same method. For array keys this also depends on the element operator.
pub(super) fn check_group_keys<'a>(operation: &str, keys: impl Iterator<Item = &'a SqlType>) -> error::Result<()> {
    let mut hash = true;
    let mut sort = true;
    for ty in keys {
        let oid = ty.base_type().oid();
        match oid.array_element().unwrap_or(oid) {
            Oid::XID | Oid::ACLITEM => sort = false,
            Oid::TSVECTOR | Oid::BIT | Oid::VARBIT => hash = false,
            _ => {}
        }
    }
    if !hash && !sort {
        let mut report = sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            format!("could not implement {operation}"));
        report.detail = Some("Some of the datatypes only support hashing, while others only support sorting.".into());
        return Err(report.into());
    }
    Ok(())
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
        Err(error) if context.catalog_types => {
            let Some(LookupError::UnknownColumn(name, crate::ColumnScope::Order, offset)) =
                error.downcast_ref::<LookupError>() else { return Err(error) };
            let matches = hidden_columns(&set.input, name, catalog);
            if matches == 0 {
                return Err(error);
            }
            let mut report = crate::diagnostic::unknown_column(name);
            let label = String::from_utf8_lossy(name);
            if matches == 1 {
                report.detail = Some(format!(
                    r#"There is a column named "{label}" in table "unnamed_subquery", but it cannot be referenced from this part of the query."#,
                ));
            } else {
                report.detail = Some(format!(
                    r#"There are columns named "{label}", but they are in tables that cannot be referenced from this part of the query."#,
                ));
                report.hint = Some("Try using a table-qualified name.".into());
            }
            return Err(match offset {
                Some(offset) => report.at_offset(*offset).into(),
                None => report.into(),
            });
        }
        result => result?,
    };
    if context.catalog_types {
        let operation = match set.operator {
            SetOperator::Union => Some("UNION"),
            SetOperator::Intersect | SetOperator::IntersectAll => Some("INTERSECT"),
            SetOperator::Except | SetOperator::ExceptAll => Some("EXCEPT"),
            _ => None,
        };
        if let Some(operation) = operation {
            check_group_keys(operation, projection.iter().filter_map(|item| item.sql_type.as_ref()))?;
        }
    }
    let Some(tail) = tail else {
        return Ok(None);
    };
    let mut query = set_query(set, projection);
    query.order = tail.order;
    query.limit = tail.limit;
    query.subqueries = frame.state.subqueries.take();
    query.common_tables = common_tables;
    Ok(Some(query))
}

fn set_query<'sql>(set: SetOperation<'sql>, projection: Vec<TargetEntry<'sql>>) -> Query<'sql> {
    Query {
        options: SelectOptions::default(),
        hints: crate::options::QueryHints::default(),
        lock: None,
        lock_targets: Vec::new(),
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
        order: Vec::new(),
        limit: None,
        subqueries: Vec::new(),
        common_tables: Vec::new(),
        set: Some(Box::new(set)),
    }
}

// Fold only prefixes with a type boundary. Same-type runs stay flat and
// can still use the ordinary append and predicate pushdown paths.
fn group_prefixes<'sql>(
    branches: Vec<SetBranch<'sql>>,
    mut boundaries: std::collections::BTreeMap<usize, Vec<Option<Expr>>>,
) -> Vec<SetBranch<'sql>> {
    let mut group: Vec<SetBranch<'sql>> = Vec::new();
    for (row, branch) in branches.into_iter().enumerate() {
        if let Some(casts) = boundaries.remove(&row) {
            let projection = group[0].query.projection.iter().zip(casts).enumerate()
                .map(|(i, (column, cast))| {
                    let expression = cast.unwrap_or_else(|| {
                        let mut reference = column.reference(crate::OutputOrdinal(i));
                        if let Expr::OutputRef { nullable, .. } = &mut reference {
                            *nullable = group.iter().any(|b| b.query.projection[i].expression.nullable());
                        }
                        reference
                    });
                    TargetEntry {
                        sql_type: expression.sql_type(), expression,
                        source_name: column.source_name.clone(), display_name: column.display_name.clone(),
                        original_name: None, from_star: false, explicit_alias: column.explicit_alias,
                        parameter_template: None,
                    }
                }).collect();
            let set = SetOperation { operator: SetOperator::UnionAll, input: SetInput::Compound(group) };
            group = vec![SetBranch { query: set_query(set, projection), pull_up: false, execution: Default::default() }];
        }
        group.push(branch);
    }
    group
}

// Only these specific empty results contribute a NULL input to set inference.
// A missing parameter constraint alone must never be treated as NULL.
pub(crate) fn is_null_output(expression: &Expr) -> bool {
    expression.is_null_literal()
        || matches!(
            expression,
            Expr::OutputRef {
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
    output: Option<(SqlType, ColumnWidth)>,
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

fn set_input_type(expression: &Expr) -> Option<Option<(SqlType, ColumnWidth)>> {
    if is_null_output(expression) {
        return Some(None);
    }
    // Preserve the original operand for ordering inside its branch.
    let declaration = expression.operand_type()?;
    Some(Some((declaration.clone(), expression.width())))
}

/// Widen a compatible string bound without changing the collation or the
/// display attributes of an unrelated type.
pub(crate) fn widen_string(left: &mut SqlType, right: &SqlType) {
    if ((left.is_char() && right.is_char())
        || (left.is_varchar() && right.is_varchar())
        || (left.is_varbinary() && right.is_varbinary()))
        && left.collation() == right.collation()
        && (right.max_chars() > left.max_chars() || right.binary_width() > left.binary_width())
    {
        *left = right.clone();
    }
}

pub(crate) fn merge_types(
    left: Option<(SqlType, ColumnWidth)>,
    right: Option<(SqlType, ColumnWidth)>,
) -> Option<Option<(SqlType, ColumnWidth)>> {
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
    if left.is_integer() && right.is_integer() {
        let precision = numeric_accuracy(&left, left_width)
            .0
            .max(numeric_accuracy(&right, right_width).0);
        let merged = if left == Oid::INT8.sql_type() || right == Oid::INT8.sql_type() {
            Oid::INT8.sql_type()
        } else {
            Oid::INT4.sql_type()
        };
        return Some(Some((
            merged,
            ColumnWidth::declared(precision, precision.into()),
        )));
    }
    let exact = |value: &SqlType| value.is_integer() || value.decimal_parts().is_some();
    if exact(&left) && exact(&right) {
        let (left_digits, left_scale) = numeric_accuracy(&left, left_width);
        let (right_digits, right_scale) = numeric_accuracy(&right, right_width);
        let scale = left_scale.max(right_scale).min(30);
        let precision = (left_digits.max(right_digits) + scale).min(65);
        return Some(Some((
            crate::types::number(Oid::NUMERIC.sql_type(), precision, scale)?,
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
            string = SqlType::varchar(length, string.collation()?);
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

pub(crate) fn numeric_accuracy(declaration: &SqlType, width: ColumnWidth) -> (i16, i16) {
    let precision = width.precision(declaration);
    match declaration.integer_width() {
        Some(integer) => (
            precision.max(crate::types::integer_display_precision(integer)),
            0,
        ),
        None => (precision - declaration.scale(), declaration.scale()),
    }
}

pub(crate) fn promote_small_integer(declaration: &mut SqlType) {
    if *declaration == Oid::INT2.sql_type() {
        *declaration = Oid::INT4.sql_type();
    }
}
