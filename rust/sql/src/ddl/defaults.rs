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
    languages: crate::LanguageRegistry,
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
        return set(languages, resolver, context, column, Some(node), addition);
    }
    if let Some(context) = addition.filter(|_| !column.generated && column.identity.is_none()) {
        if let Some(ty) = column.sql_type.as_ref().filter(|ty| ty.is_domain()) {
            if let Some(value) = resolver.domain_default(ty.oid())? {
                // ADD needs the historical value, but future writes should
                // still consult the type, not a copied column default.
                let program = super::compile_assignment(&value, &[], column)?;
                return backfill(column, program, &value, Some(context), false);
            }
        }
    }
    Ok(None)
}

pub(crate) fn set<'a>(
    languages: crate::LanguageRegistry,
    resolver: Resolver<'_, '_>,
    context: BindingContext<'_>,
    column: &mut ColumnDefinition,
    value: Option<&Node>,
    addition: Option<scalar::EvalContext<'a>>,
) -> error::Result<Option<row_store::RowTransform<'a>>> {
    let node = value.map(parser::default_source);
    // A typed NULL suppresses an inherited default. DROP DEFAULT has no node.
    if let Some(node) = node.filter(|n| n.kind() != NodeKind::Null
        || column.sql_type.as_ref().is_some_and(|ty| ty.is_domain())) {
        let lookup = Snapshot::new(
            |_: &catalog_types::TableName<'_>| Err(sql_error::unsupported()),
            Parameters::Simple,
            resolver,
        ).with_languages(languages);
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
        resolver,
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
    let transform = backfill(column, program, &assigned, addition, literal)?;
    column.storage.current_default =
        query::codec::encode_default(assigned, &resolver).map_err(|_| sql_error::unsupported())?;
    column.storage.has_current_default = true;
    column.storage.current_default_is_expression = true;
    Ok(transform)
}

fn backfill<'a>(
    column: &mut ColumnDefinition,
    program: std::sync::Arc<scalar::PhysicalExpr>,
    assigned: &query::Expr,
    addition: Option<scalar::EvalContext<'a>>,
    literal: bool,
) -> error::Result<Option<row_store::RowTransform<'a>>> {
    let volatile = assigned.exceeds_volatility(sql_types::postgres::routines::Volatility::Stable);
    let mut per_row = None;
    // Validate unknown strings with the type input function. Only an
    // addition needs a missing value or a program for preexisting rows.
    if let Some(context) = addition.filter(|_| volatile) {
        per_row = Some(crate::row_transform(program, context));
    } else if addition.is_some() || literal {
        let value = match addition {
            Some(context) => program.evaluate_with_context(&[], context)?,
            None => program.evaluate(&[])?,
        };
        if addition.is_some() {
            row_store::set_missing_value(column, value)?;
        }
    }
    Ok(per_row)
}
