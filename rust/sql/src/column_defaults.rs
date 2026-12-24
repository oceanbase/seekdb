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
use binding::state::Binder;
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
        if addition.is_none() {
            let expression = current(resolver, context, column, Some(node))?;
            column.storage.replace_default_expression(expression);
            return Ok(None);
        }
        let Some(assigned) = bind(resolver, context, column, Some(node))? else {
            column.storage.replace_default_expression(None);
            return Ok(None);
        };
        return install(resolver, column, assigned, addition);
    }
    if let Some(context) = addition.filter(|_| !column.generated && column.identity.is_none()) {
        if let Some(ty) = column.sql_type.as_ref().filter(|ty| ty.is_domain()) {
            if let Some(value) = resolver.domain_default(ty.oid())? {
                // ADD needs the historical value, but future writes should
                // still consult the type, not a copied column default.
                let program = compile(&value, column)?;
                return backfill(column, program, &value, context);
            }
        }
    }
    Ok(None)
}

pub(crate) fn current(
    resolver: Resolver<'_, '_>,
    context: BindingContext<'_>,
    column: &ColumnDefinition,
    value: Option<&Node>,
) -> error::Result<Option<Vec<u8>>> {
    let Some(assigned) = bind(resolver, context, column, value)? else {
        return Ok(None);
    };
    let program = compile(&assigned, column)?;
    // Type input runs at definition time. Character length restrictions
    // apply at assignment, when the default is actually needed.
    let bounded = column.sql_type.as_ref().is_some_and(|ty|
        !ty.is_domain() && (ty.is_char() || ty.is_varchar()) && ty.max_chars().is_some());
    if !bounded && value.map(parser::default_source).and_then(Node::literal)
        .is_some_and(|v| v.kind == parser::LiteralKind::String) {
        program.evaluate(&[])?;
    }
    encode(resolver, assigned).map(Some)
}

fn bind(
    resolver: Resolver<'_, '_>,
    context: BindingContext<'_>,
    column: &ColumnDefinition,
    value: Option<&Node>,
) -> error::Result<Option<query::Expr>> {
    let node = value.map(parser::default_source);
    // A typed NULL suppresses an inherited default. DROP DEFAULT has no node.
    if let Some(node) = node.filter(|n| n.kind() != NodeKind::Null
        || column.sql_type.as_ref().is_some_and(|ty| ty.is_domain())) {
        let lookup = Binder::simple(resolver);
        let ty = column.sql_type.clone().ok_or_else(sql_error::unsupported)?;
        let input = binding::bind_scalar_expression(node, context, &lookup, binding::ScalarUse::Default)?;
        reject_shared_constants(&input)?;
        let assigned = binding::assignment_expression(&lookup, input, ty)?;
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

fn encode(resolver: Resolver<'_, '_>, assigned: query::Expr) -> error::Result<Vec<u8>> {
    query::codec::encode_default(assigned, &resolver).map_err(|_| sql_error::unsupported())
}

pub(crate) fn serial<'a>(
    resolver: Resolver<'_, '_>,
    column: &mut ColumnDefinition,
    sequence: catalog::Oid,
    addition: Option<scalar::EvalContext<'a>>,
) -> error::Result<Option<row_store::RowTransform<'a>>> {
    let lookup = Binder::simple(resolver);
    let ty = column.sql_type.clone().ok_or_else(sql_error::unsupported)?;
    let assigned = binding::serial_default(&lookup, sequence, ty)?;
    install(resolver, column, assigned, addition)
}

fn compile(
    expression: &query::Expr,
    column: &ColumnDefinition,
) -> error::Result<std::sync::Arc<scalar::PhysicalExpr>> {
    let target = row_store::RowCodec::column_type(column)?.sql_type;
    codegen::default_assignment(expression, target).map_err(|_| sql_error::unsupported())
}

fn install<'a>(
    resolver: Resolver<'_, '_>,
    column: &mut ColumnDefinition,
    assigned: query::Expr,
    addition: Option<scalar::EvalContext<'a>>,
) -> error::Result<Option<row_store::RowTransform<'a>>> {
    let program = compile(&assigned, column)?;
    let transform = match addition {
        Some(context) => backfill(column, program, &assigned, context)?,
        None => None,
    };
    column.storage.replace_default_expression(Some(encode(resolver, assigned)?));
    Ok(transform)
}

fn backfill<'a>(
    column: &mut ColumnDefinition,
    program: std::sync::Arc<scalar::PhysicalExpr>,
    assigned: &query::Expr,
    context: scalar::EvalContext<'a>,
) -> error::Result<Option<row_store::RowTransform<'a>>> {
    if assigned.exceeds_volatility(sql_types::postgres::routines::Volatility::Stable) {
        return Ok(Some(crate::row_transform(program, context)));
    }
    let value = program.evaluate_with_context(&[], context)?;
    row_store::set_missing_value(column, value)?;
    Ok(None)
}

pub(crate) fn compile_assignment(
    expression: &query::Expr,
    input: &[u64],
    column: &catalog_types::column_history::ColumnDefinition,
) -> error::Result<std::sync::Arc<scalar::PhysicalExpr>> {
    let target = row_store::RowCodec::column_type(column)?.sql_type;
    codegen::row_assignment(expression, input, target).map_err(|_| sql_error::unsupported())
}

pub(crate) fn resolve_column<'a>(
    resolver: catalog::Resolver<'_, '_>,
    context: binding::BindingContext<'_>,
    syntax: parser::ColumnDefinition<'_>,
    column: &mut ColumnDefinition,
    addition: Option<scalar::EvalContext<'a>>,
) -> error::Result<Option<row_store::RowTransform<'a>>> {
    ddl::command::resolve_column_declaration(resolver, syntax.data_type, syntax.attributes, column)?;
    declaration(resolver, context, column, syntax.attributes, addition)
}

pub(crate) fn resolve_types(
    table: &ddl::command::CreateTable<'_>,
    resolver: catalog::Resolver<'_, '_>,
    bound: &mut ddl::command::definition::TableElements<'_>,
    context: binding::BindingContext<'_>,
) -> error::Result<()> {
    for column in table.elements.iter().filter_map(Node::as_column_definition) {
        let [name] = parser::name_parts(column.name) else { return Err(sql_error::syntax()) };
        let def = bound.columns.iter_mut().find(|c| c.name == name.as_text()).ok_or(catalog::Error::MissingColumn)?;
        resolve_column(resolver, context, column, def, None)?;
    }
    bound.validate_index_types()
}
