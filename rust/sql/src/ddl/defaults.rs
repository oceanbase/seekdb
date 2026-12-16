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

//! A column default belongs to future writes. Only ADD COLUMN also needs
//! a value for tuples written before the column existed.
use crate::catalog::{Parameters, Snapshot};
use binding::BindingContext;
use catalog::Resolver;
use catalog_types::column_history::ColumnDefinition;
use parser::{Node, NodeKind};

pub(crate) fn declaration<'a>(
    resolver: Resolver<'_, '_>,
    context: BindingContext<'_>,
    column: &mut ColumnDefinition,
    attributes: &[Node],
    addition: Option<scalar::EvalContext<'a>>,
) -> error::Result<Option<row_store::RowTransform<'a>>> {
    if let Some(node) = attributes
        .iter()
        .find(|n| n.kind() == NodeKind::ColumnDefault)
    {
        return set(resolver, context, column, Some(node), addition);
    }
    Ok(None)
}

pub(crate) fn set<'a>(
    resolver: Resolver<'_, '_>,
    context: BindingContext<'_>,
    column: &mut ColumnDefinition,
    value: Option<&Node>,
    addition: Option<scalar::EvalContext<'a>>,
) -> error::Result<Option<row_store::RowTransform<'a>>> {
    let node = value.map(parser::default_source);
    if let Some(node) = node.filter(|n| n.kind() != NodeKind::Null) {
        let lookup = Snapshot::new(
            |_: &catalog_types::TableName<'_>| Err(sql_error::unsupported()),
            Parameters::Simple,
            Some(resolver),
        );
        let ty = column.sql_type.clone().ok_or_else(sql_error::unsupported)?;
        let input = binding::bind_default(node, context, &lookup)?;
        let assigned = binding::assignment_expression(&lookup, input, ty)?;
        let literal = node
            .literal()
            .is_some_and(|v| v.kind == parser::LiteralKind::String);
        return install(resolver, column, assigned, addition, literal);
    }
    column.storage.has_current_default = false;
    column.storage.current_default_is_expression = false;
    column.storage.current_default.clear();
    Ok(None)
}

pub(crate) fn serial<'a>(
    resolver: Resolver<'_, '_>,
    column: &mut ColumnDefinition,
    sequence: catalog::Oid,
    addition: Option<scalar::EvalContext<'a>>,
) -> error::Result<Option<row_store::RowTransform<'a>>> {
    let lookup = Snapshot::new(
        |_: &catalog_types::TableName<'_>| Err::<catalog_types::RelationLookup, _>(sql_error::unsupported()),
        Parameters::Simple,
        Some(resolver),
    );
    let ty = column.sql_type.clone().ok_or_else(sql_error::unsupported)?;
    let assigned = binding::ddl::serial_default(&lookup, sequence, ty)?;
    install(resolver, column, assigned, addition, false)
}

fn install<'a>(
    resolver: Resolver<'_, '_>,
    column: &mut ColumnDefinition,
    assigned: query::Expr,
    addition: Option<scalar::EvalContext<'a>>,
    literal: bool,
) -> error::Result<Option<row_store::RowTransform<'a>>> {
    let program = super::compile_assignment(&assigned, &[], column)?;
    let volatile = assigned.exceeds_volatility(sql_types::postgres::routines::Volatility::Stable);
    let encoded =
        query::codec::encode_default(assigned, &resolver).map_err(|_| sql_error::unsupported())?;
    let mut per_row = None;
    // Validate unknown strings with the type input function. Only an
    // addition needs a missing value or a program for preexisting rows.
    if let Some(context) = addition.filter(|_| volatile) {
        per_row = Some(crate::row_transform(program, context));
    } else if addition.is_some() || literal {
        let value = program.evaluate_with_context(&[], addition.unwrap_or_default())?;
        if addition.is_some() {
            row_store::set_missing_value(column, value)?;
        }
    }
    column.storage.has_current_default = true;
    column.storage.current_default_is_expression = true;
    column.storage.current_default = encoded;
    Ok(per_row)
}
