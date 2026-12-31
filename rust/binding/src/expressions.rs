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

//! Expression contexts shared by initial binding and revalidation.
use super::{
    BindingContext, CatalogSnapshot, Expr, Node, ParameterFacts, RangeTable, RelationLookup,
    SourceName, append_relation, assignment_expression, bind_schema_expression,
};

/// OLD and NEW are distinct range entries even when the event allows only
/// one of them. Their indexes are part of the stored condition's contract.
pub fn bind_trigger_condition(
    node: &Node, table: Option<(catalog_types::Table, &[u8])>,
    mut context: BindingContext<'_>, catalog: &(impl CatalogSnapshot + ParameterFacts),
) -> error::Result<Expr> {
    use sql_error::{Diagnostic, SqlState};
    if node.contains_subquery() {
        return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
            "cannot use subquery in trigger WHEN condition").at_offset(node.span().start).into());
    }
    context.set_catalog_mode(true);
    context.view_definition = true;
    let mut tables = RangeTable::default();
    if let Some((mut table, name)) = table {
        table.columns.push(catalog_types::Column {
            id: ::catalog::TABLE_OID_COLUMN,
            name: ::catalog::TABLE_OID_NAME.as_bytes().to_vec(),
            visibility: catalog_types::ColumnVisibility::Hidden,
            width: catalog_types::ColumnWidth::Default,
            not_null_for_read: true, auto_increment: false, generated: false,
            column_type: crate::column_type(sql_types::Oid::OID.sql_type(), false)?,
        });
        for alias in [b"old", b"new"] {
            let source = SourceName {
                only: false, offset: None, schema: table.schema.clone(), name: name.to_vec(),
                alias: Some(alias), schema_explicit: false, index_hints: None, sampling: None,
            };
            append_relation(&mut tables, source, Ok(RelationLookup::Table(table.clone())), context)?
                .ok_or_else(sql_error::unsupported)?;
        }
    }
    let expr = bind_schema_expression(node, &tables, context, catalog, true)?;
    let builtins = catalog.builtins().ok_or_else(sql_error::unsupported)?;
    crate::boolean::coerce(builtins, expr, "WHEN", crate::boolean::offset(node))
}

/// Resolve one target row without imposing rules for stored expressions.
/// ON CONFLICT uses the result only to infer an existing arbiter index.
pub fn bind_table_expression(
    node: &Node,
    table: catalog_types::Table,
    name: &[u8],
    context: BindingContext<'_>,
    catalog: &(impl CatalogSnapshot + ParameterFacts),
) -> error::Result<Expr> {
    bind_table_expression_at(node, table, name, context, catalog, false)
}

fn bind_table_expression_at(
    node: &Node,
    table: catalog_types::Table,
    name: &[u8],
    mut context: BindingContext<'_>,
    catalog: &dyn crate::BindingCatalog,
    preserve_position: bool,
) -> error::Result<Expr> {
    context.set_catalog_mode(true);
    context.view_definition = true;
    let mut tables = RangeTable::default();
    let source = SourceName {
        only: false,
        offset: None,
        schema: table.schema.clone(),
        name: name.to_vec(),
        alias: None,
        schema_explicit: false,
        index_hints: None,
        sampling: None,
    };
    append_relation(
        &mut tables,
        source,
        Ok(RelationLookup::Table(table)),
        context,
    )?
    .ok_or_else(sql_error::unsupported)?;
    bind_schema_expression(node, &tables, context, catalog, preserve_position)
}

fn check_row_references(node: &Node, table: &catalog_types::Table, name: &[u8], generated: bool) -> error::Result<()> {
    use sql_error::{Diagnostic, SqlState};
    let Some(reference) = node.find_column_reference(|parts| {
        let Some((field, qualifiers)) = parts.split_last() else { return false };
        if !matches!(qualifiers, [] | [_]) || qualifiers.first().is_some_and(|q| q.as_text() != name) {
            return false;
        }
        let field = field.as_text();
        if ::catalog::is_system_column(field) {
            return field != ::catalog::TABLE_OID_NAME.as_bytes();
        }
        generated && match table.columns.iter().find(|c| c.name == field) {
            Some(column) => column.generated,
            None => qualifiers.is_empty() && field == name,
        }
    }) else { return Ok(()) };
    let field = reference.column_path().and_then(|p| p.last()).ok_or_else(sql_error::syntax)?.as_text();
    let label = String::from_utf8_lossy(field);
    let report = if ::catalog::is_system_column(field) {
        let message = if generated {
            format!(r#"cannot use system column "{label}" in column generation expression"#)
        } else {
            format!(r#"system column "{label}" reference in check constraint is invalid"#)
        };
        Diagnostic::error(SqlState::INVALID_COLUMN_REFERENCE, message)
    } else if table.columns.iter().any(|c| c.name == field) {
        let mut report = Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION,
            format!(r#"cannot use generated column "{label}" in column generation expression"#));
        report.detail = Some("A generated column cannot reference another generated column.".into());
        report
    } else {
        let mut report = Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION,
            "cannot use whole-row variable in column generation expression");
        report.detail = Some("This would cause the generated column to depend on its own value.".into());
        report
    };
    Err(report.at_offset(reference.span().start).into())
}

/// Schema expressions see exactly one table, without subquery scopes or parameters.
pub fn bind_row_expression(
    node: &Node,
    table: catalog_types::Table,
    name: &[u8],
    context: BindingContext<'_>,
    catalog: &crate::state::Binder<'_>,
    usage: query::RowExpressionKind,
) -> error::Result<Expr> {
    use query::RowExpressionKind::*;
    use sql_error::{Diagnostic, SqlState};
    let generated = matches!(usage, Generated { .. });
    let mut context = context;
    let copy = matches!(usage, CopyWhere);
    context.copy_where = copy;
    if copy {
        if let Some(offset) = node.subquery_offset() {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                "cannot use subquery in COPY FROM WHERE condition").at_offset(offset).into());
        }
        if let Some(reference) = node.find_column_reference(|parts| {
            let Some((field, qualifiers)) = parts.split_last() else { return false };
            (qualifiers.is_empty() || matches!(qualifiers, [q] if q.as_text() == name))
                && ::catalog::is_system_column(field.as_text())
        }) {
            let field = reference.column_path().and_then(|p| p.last()).ok_or_else(sql_error::syntax)?;
            let mut report = Diagnostic::error(SqlState::INVALID_COLUMN_REFERENCE,
                "system columns are not supported in COPY FROM WHERE conditions");
            report.detail = Some(format!(r#"Column "{}" is a system column."#, String::from_utf8_lossy(field.as_text())));
            return Err(report.into());
        }
    }
    if generated && node.contains_subquery() {
        return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
            "cannot use subquery in column generation expression").at_offset(node.span().start).into());
    }
    if (generated || matches!(usage, Check | Policy | Filter)) && !node.contains_subquery() {
        check_row_references(node, &table, name, generated)?;
    }
    let mut table = table;
    if generated || matches!(usage, Check | Policy | Filter) {
        table.columns.push(catalog_types::Column {
            id: ::catalog::TABLE_OID_COLUMN,
            name: ::catalog::TABLE_OID_NAME.as_bytes().to_vec(),
            visibility: catalog_types::ColumnVisibility::Hidden,
            width: catalog_types::ColumnWidth::Default,
            not_null_for_read: true,
            auto_increment: false,
            generated: false,
            column_type: crate::column_type(sql_types::Oid::OID.sql_type(), false)?,
        });
    }
    if matches!(usage, PartitionKey) && node.contains_subquery() {
        return Err(Diagnostic::error(
            SqlState::FEATURE_NOT_SUPPORTED,
            "cannot use subquery in partition key expression",
        )
        .into());
    }
    let located = generated || copy || matches!(usage, Assignment(_));
    let value = bind_table_expression_at(node, table, name, context, catalog, located).map_err(
        |error| {
            let clause = match usage {
                Generated { .. } => "column generation expressions",
                PartitionKey => "partition key expressions",
                _ => return error,
            };
            let (state, offset) =
                if let Some(located) = error.downcast_ref::<sql_error::LocatedDiagnostic>() {
                    (located.diagnostic.state, located.offset)
                } else if let Some(report) = error.downcast_ref::<Diagnostic>() {
                    (report.state, node.span().start)
                } else {
                    return error;
                };
            let kind = match state {
                SqlState::GROUPING_ERROR => "aggregate",
                SqlState::WINDOWING_ERROR => "window",
                _ => return error,
            };
            let report = Diagnostic::error(
                state,
                format!("{kind} functions are not allowed in {clause}"),
            );
            if generated {
                report.at_offset(offset).into()
            } else {
                report.into()
            }
        },
    )?;
    if value.contains_set_returning_call() {
        let location = match usage {
            Check => "check constraints",
            Policy => "policy expressions",
            Filter => "WHERE",
            CopyWhere => "COPY FROM WHERE conditions",
            IndexPredicate => "index predicates",
            Index => "index expressions",
            Statistics => "statistics expressions",
            Generated { .. } => return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                "set-returning functions are not allowed in column generation expressions")
                .at_offset(node.span().start).into()),
            Assignment(_) => "column expressions",
            PartitionKey => "partition key expressions",
        };
        return Err(Diagnostic::error(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("set-returning functions are not allowed in {location}"),
        )
        .into());
    }
    let boolean = match usage {
        Check => Some("CHECK"),
        Policy => Some("POLICY"),
        Filter | CopyWhere | IndexPredicate => Some("WHERE"),
        _ => None,
    };
    let value = if let Some(label) = boolean {
        crate::boolean::coerce(catalog.builtins().ok_or_else(sql_error::unsupported)?,
            value, label, crate::boolean::offset(node))?
    } else {
        value
    };
    // Resolve domain USAGE and remove constraint-free relabels before testing volatility.
    let value = if matches!(usage, Index | IndexPredicate) {
        catalog.prepare_index_expression(value)?
    } else {
        value
    };
    let index_key = matches!(usage, Index);
    let standalone = matches!(usage, Index | Generated { .. } | PartitionKey)
        || matches!(usage, IndexPredicate) && value.depends_on_row();
    let value = match usage {
        Generated { ty, virtual_column } => {
            let value = assignment_expression(
                catalog.builtins().ok_or_else(sql_error::unsupported)?,
                value,
                ty,
            )?;
            if value.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable) {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_OBJECT_DEFINITION,
                    "generation expression is not immutable",
                )
                .into());
            }
            if virtual_column {
                if let Some(dependency) = value.virtual_dependency() {
                    let kind = match dependency {
                        query::VirtualDependency::Function => "function",
                        query::VirtualDependency::Type => "type",
                    };
                    let mut error = sql_error::Diagnostic::error(
                        sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                        format!("generation expression uses user-defined {kind}"),
                    );
                    error.detail = Some(format!(
                        "Virtual generated columns that make use of user-defined {kind}s are not yet supported."
                    ));
                    if node.span().start > 0 {
                        return Err(error.at_offset(node.span().start).into());
                    }
                    return Err(error.into());
                }
            }
            Ok(value)
        }
        Assignment(ty) => assignment_expression(
            catalog.builtins().ok_or_else(sql_error::unsupported)?,
            value,
            ty,
        ),
        Index | IndexPredicate | PartitionKey
            if value.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable) =>
        {
            let name = if matches!(usage, Index | IndexPredicate) {
                "index"
            } else {
                "partition key"
            };
            Err(Diagnostic::error(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("functions in {name} expression must be marked IMMUTABLE"),
            )
            .into())
        }
        _ => Ok(value),
    }?;
    if standalone && value.requires_session_routine() {
        // Only a whole index key can be a procedural call. Its arguments and
        // every other stored expression still run without a session.
        match value.procedural_call().filter(|_| index_key) {
            Some(oid) => catalog.check_index_routine(oid)?,
            None => {
                let mut error = Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "procedural functions are not supported in this stored expression",
                );
                error.hint = Some("Call an eligible PL/pgSQL function as the whole key of an index.".into());
                return Err(error.into());
            }
        }
    }
    Ok(value)
}

/// Bind and coerce a default before SQL compiles or stores it.
pub fn bind_column_default(
    resolver: ::catalog::Resolver<'_, '_>,
    context: BindingContext<'_>,
    target: Option<&sql_types::SqlType>,
    value: Option<&Node>,
) -> error::Result<Option<query::Expr>> {
    let node = value.map(parser::default_source);
    // A typed NULL suppresses an inherited default. DROP DEFAULT has no node.
    if let Some(node) = node.filter(|n| n.kind() != parser::NodeKind::Null
        || target.is_some_and(|ty| ty.is_domain())) {
        let lookup = crate::state::Binder::simple(resolver).with_temporal_input(context.temporal_converter);
        let ty = target.cloned().ok_or_else(sql_error::unsupported)?;
        let input = bind_scalar_expression(node, context, &lookup, ScalarUse::Default)?;
        reject_shared_constants(&input)?;
        let assigned = assignment_expression(&lookup, input, ty)?;
        return Ok(Some(assigned));
    }
    Ok(None)
}

// A local default cannot track a dependency on a shared role or database.
fn reject_shared_constants(expr: &query::Expr) -> error::Result<()> {
    use sql_types::Oid;
    if let query::Expr::Call { function: query::Function::Cast, operands, return_type, .. } = expr {
        if matches!(return_type.oid(), Oid::REGROLE | Oid::REGDATABASE)
            && matches!(operands.as_ref(), [query::Expr::SignedInteger { .. }]) {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                format!("constant of the type {} cannot be used here", return_type.oid().name())).into());
        }
    }
    let mut result = Ok(());
    expr.for_each_child(|child| {
        if result.is_ok() { result = reject_shared_constants(child); }
    });
    result
}

/// Expressions with no source row in scope.
#[derive(Clone, Copy)]
pub enum ScalarUse {
    ExecuteArgument,
    Default,
    PartitionBound,
}

pub fn bind_scalar_expression(
    node: &parser::Node,
    mut context: crate::BindingContext<'_>,
    catalog: &(impl crate::CatalogSnapshot + crate::ParameterFacts),
    usage: ScalarUse,
) -> error::Result<query::Expr> {
    use sql_error::{Diagnostic, SqlState};
    context.set_catalog_mode(true);
    let mut source = node;
    while source.kind() == parser::NodeKind::Parenthesized {
        source = parser::expression::parenthesized_expression(source);
    }
    let (singular, plural, reference) = match usage {
        ScalarUse::ExecuteArgument => {
            if node.contains_subquery() {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    "cannot use subquery in EXECUTE parameter",
                )
                .at_offset(node.span().start)
                .into());
            }
            return bind_schema_expression(node, &[], context, catalog, true);
        }
        ScalarUse::Default => (
            "DEFAULT expression",
            "DEFAULT expressions",
            "DEFAULT expression",
        ),
        ScalarUse::PartitionBound => (
            "partition bound",
            "partition bound",
            "partition bound expression",
        ),
    };
    context.view_definition = true;
    let fail = |state, message: String| {
        error::Error::from(Diagnostic::error(state, message).at_offset(source.span().start))
    };
    if source.scalar_query().is_some() || source.exists_query().is_some() {
        return Err(Diagnostic::error(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("cannot use subquery in {singular}"),
        )
        .at_offset(node.span().start)
        .into());
    }
    let value = crate::bind_schema_expression(source, &[], context, catalog, true).map_err(|error| {
        let (state, offset) = if let Some(located) = error.downcast_ref::<sql_error::LocatedDiagnostic>() {
            (located.diagnostic.state, located.offset)
        } else if let Some(report) = error.downcast_ref::<Diagnostic>() {
            (report.state, source.span().start)
        } else {
            return error;
        };
        let report = match state {
            SqlState::GROUPING_ERROR => Diagnostic::error(
                state, format!("aggregate functions are not allowed in {plural}"),
            ),
            // A missing regclass literal also raises 42P01. Only a column
            // reference at the error position is forbidden in this scope.
            SqlState::UNDEFINED_TABLE if source.find_column_reference(|path| {
                path.first().is_some_and(|name| name.span().start == offset)
            }).is_none() => return error,
            SqlState::UNDEFINED_COLUMN | SqlState::UNDEFINED_TABLE => Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED, format!("cannot use column reference in {reference}"),
            ),
            _ => return error,
        };
        report.at_offset(offset).into()
    })?;
    if value.contains_set_returning_call() {
        return Err(fail(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("set-returning functions are not allowed in {plural}"),
        ));
    }
    Ok(value)
}

/// SERIAL expands to a regular nextval(regclass) expression. Use the same
/// pg_proc overload selection and assignment conversion as a written DEFAULT.
pub fn serial_default(
    catalog: &dyn crate::catalog::Builtins,
    sequence: catalog_types::Oid,
    target: sql_types::SqlType,
) -> error::Result<query::Expr> {
    let reference = crate::overload::object_literal(sequence, sql_types::postgres::Oid::REGCLASS.sql_type())?;
    let value = crate::overload::function(catalog, "nextval", vec![reference])?;
    crate::assignment_expression(catalog, value, target)
}
