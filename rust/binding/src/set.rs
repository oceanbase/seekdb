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
    if matches!(set.operator, SetOperator::IntersectAll | SetOperator::ExceptAll) {
        let name = if set.operator == SetOperator::IntersectAll { "INTERSECT" } else { "EXCEPT" };
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED, format!("{name} ALL is not supported"),
        ).into());
    }
    let union = matches!(set.operator, SetOperator::Union | SetOperator::UnionAll);
    let values = union
        && context.allow_union_values
        && !query.has_into()
        && set.operands.len() >= 2
        && set.operands.iter().all(|operand| {
            operand
                .as_query()
                .is_some_and(|q| q.is_literal_query() && (!context.catalog_types || q.options().is_empty()))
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
        if !context.catalog_types {
            defer_host_group_checks(&branch, frame.deferred_child_checks);
        }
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
        let mut projected = branches.iter().map(|branch| set_references(&branch.query))
            .collect::<error::Result<Vec<_>>>()?;
        for (index, column) in projection.iter_mut().enumerate() {
            let ty = if values {
                crate::overload::common(
                    builtins, value_rows.iter_mut().skip(index).step_by(width), construct,
                )?
            } else {
                let expressions = branches.iter_mut().zip(&mut projected).map(|(branch, outputs)| {
                    outputs.get_mut(index).and_then(Option::as_mut)
                        .unwrap_or(&mut branch.query.projection[index].expression)
                });
                let ty = crate::overload::common(builtins, expressions, construct)?;
                for (branch, outputs) in branches.iter_mut().zip(&projected) {
                    if outputs.get(index).is_none_or(Option::is_none) {
                        branch.query.projection[index].sql_type = Some(ty.sql_type.clone());
                    }
                }
                ty
            };
            column.sql_type = Some(ty.sql_type.clone());
            column.expression = set_output(index, Some((ty.sql_type, ColumnWidth::Default)), ty.nullable);
        }
        for (branch, outputs) in branches.iter_mut().zip(projected) {
            if outputs.iter().flatten().any(|expr| !matches!(expr, Expr::Column(_))) {
                project_set_result(&mut branch.query, outputs)?;
                branch.pull_up = false;
            }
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

// Preserve the types used by the child for grouping, ordering and duplicate
// removal. Only unreferenced unknown literals can take the parent's type.
fn set_references(query: &Query<'_>) -> error::Result<Vec<Option<Expr>>> {
    let all = query.set.is_some() || query.options.distinct;
    let groups = query.grouping.as_ref().map_or(&[][..], |group| group.keys.as_slice());
    if !all && groups.is_empty() && query.order.is_empty() {
        return Ok(Vec::new());
    }
    query.projection.iter().enumerate().map(|(slot, column)| {
        let key = all || query.order.iter().chain(groups).any(|key| match &key.expression {
            Expr::OutputRef { index, .. } => index.0 == slot,
            expression => expression.is_immutable() && *expression == column.expression,
        });
        key.then(|| set_reference(slot, column)).transpose()
    }).collect()
}

fn set_reference(slot: usize, column: &TargetEntry<'_>) -> error::Result<Expr> {
    use query::{ColumnIdentity, ColumnRef, OutputOrdinal, RelationIndex, Var};
    let ty = column.sql_type.clone().ok_or_else(sql_error::unsupported)?;
    Ok(Expr::Column(ColumnRef::Column(Var {
        relation: RelationIndex(0),
        identity: ColumnIdentity::Output(OutputOrdinal(slot)),
        column_type: sql_types::ColumnDesc::new(ty, column.expression.nullable()),
        width: column.expression.width(),
        generated: false,
    })))
}

fn project_set_result(query: &mut Query<'_>, outputs: Vec<Option<Expr>>) -> error::Result<()> {
    use query::{RangeTableEntry, RelationIndex, Source, SourceId};
    let mut projection = Vec::with_capacity(outputs.len());
    for (slot, (target, output)) in query.projection.iter().zip(outputs).enumerate() {
        let expression = match output {
            Some(reference) => reference,
            None => set_reference(slot, target)?,
        };
        projection.push(TargetEntry {
            sql_type: expression.sql_type(),
            expression,
            source_name: target.source_name.clone(),
            original_name: target.original_name.clone(),
            display_name: target.display_name.clone(),
            from_star: false,
            explicit_alias: target.explicit_alias,
            parameter_template: None,
        });
    }
    let child = std::mem::replace(query, Query {
        projection,
        relations: Vec::new(),
        sources: Sources {
            nodes: vec![(SourceId(0), Source::Table(RelationIndex(0)))],
            roots: vec![SourceId(0)],
        },
        options: Default::default(),
        hints: Default::default(),
        lock: None,
        output_target: None,
        filter: Vec::new(),
        named_window_columns: Vec::new(),
        grouping: None,
        having: Vec::new(),
        warnings: Vec::new(),
        order: Vec::new(),
        limit: None,
        subqueries: Vec::new(),
        common_tables: Vec::new(),
        set: None,
    });
    query.relations.push(RangeTableEntry::Derived {
        query: Box::new(child),
        alias: std::borrow::Cow::Borrowed(b""),
        anonymous_id: None,
        column_aliases: Vec::new(),
        snapshot: None,
        hybrid_search: false,
        lateral: false,
    });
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
