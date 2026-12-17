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
    aggregate, append_relation, assignment_expression, bind_schema_expression, BindingContext,
    CatalogSnapshot, Expr, Node, ParameterFacts, RangeTable, RelationLookup, SourceName,
};

/// Schema expressions see exactly one table, without subquery scopes or parameters.
pub fn bind_row_expression(
    node: &Node,
    table: catalog_types::Table,
    name: &[u8],
    mut context: BindingContext<'_>,
    catalog: &(impl CatalogSnapshot + ParameterFacts),
    usage: query::RowExpressionKind,
) -> error::Result<Expr> {
    use query::RowExpressionKind::*;
    use sql_error::{Diagnostic, SqlState};
    if matches!(usage, PartitionKey) {
        if node.window_call().is_some() {
            return Err(Diagnostic::error(
                SqlState::WINDOWING_ERROR,
                "window functions are not allowed in partition key expressions",
            )
            .into());
        }
        if aggregate::AggregateInput::read(node, context, 0).is_some() {
            return Err(Diagnostic::error(
                SqlState::GROUPING_ERROR,
                "aggregate functions are not allowed in partition key expressions",
            )
            .into());
        }
        if node.contains_subquery() {
            return Err(Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                "cannot use subquery in partition key expression",
            )
            .into());
        }
    }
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
    let value = bind_schema_expression(node, &tables, context, catalog)?;
    if value.contains_set_returning_call() {
        let location = match usage {
            Check => "check constraints",
            Index => "index expressions",
            Statistics => "statistics expressions",
            Assignment(_) | Generated { .. } => "column expressions",
            PartitionKey => "partition key expressions",
        };
        return Err(Diagnostic::error(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("set-returning functions are not allowed in {location}"),
        )
        .into());
    }
    match usage {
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
        Index | PartitionKey
            if value.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable) =>
        {
            let name = if matches!(usage, Index) {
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
        Check
            if !matches!(value, query::Expr::Null)
                && value.sql_type() != Some(sql_types::postgres::Oid::BOOL.sql_type()) =>
        {
            Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                "argument of CHECK must be type boolean",
            )
            .into())
        }
        _ => Ok(value),
    }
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
            return bind_schema_expression(node, &[], context, catalog);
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
    if crate::aggregate::AggregateInput::read(source, context, 0).is_some() {
        // PostgreSQL reports illegal argument references before the aggregate.
        for argument in source.aggregate_call().1 {
            if argument.kind() != parser::NodeKind::Star {
                bind_scalar_expression(argument, context, catalog, usage)?;
            }
        }
        return Err(fail(
            SqlState::GROUPING_ERROR,
            format!("aggregate functions are not allowed in {plural}"),
        ));
    }
    let value = crate::bind_schema_expression(source, &[], context, catalog).map_err(|error| {
        if error.downcast_ref::<Diagnostic>().is_some_and(|d| {
            matches!(
                d.state,
                SqlState::UNDEFINED_COLUMN | SqlState::UNDEFINED_TABLE
            )
        }) {
            fail(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot use column reference in {reference}"),
            )
        } else {
            error
        }
    })?;
    if value.contains_set_returning_call() {
        return Err(fail(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("set-returning functions are not allowed in {plural}"),
        ));
    }
    Ok(value)
}
