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

//! A column's current default, missing value for historical rows, and
//! optional per-row rewrite are different consequences of one definition.
use crate::host::{Evaluator, Expressions};
use catalog::Resolver;
use catalog_types::column_history::ColumnDefinition;
use parser::{Node, NodeKind};
use row_store::{RowCodec, RowTransform};

/// A change to future inserts leaves the historical value alone.
pub(crate) fn current(
    runtime: &impl Expressions,
    resolver: Resolver<'_, '_>,
    schema: &str,
    column: &ColumnDefinition,
    value: Option<&Node>,
) -> error::Result<Option<Vec<u8>>> {
    let context = runtime.binding(schema);
    let Some(assigned) = binding::bind_column_default(resolver, context, column.sql_type.as_ref(), value)? else {
        return Ok(None);
    };
    // Type input runs at definition time. A bounded character length
    // is enforced only when the value is assigned to a row.
    let bounded = column
        .sql_type
        .as_ref()
        .is_some_and(|ty| !ty.is_domain() && (ty.is_char() || ty.is_varchar()) && ty.max_chars().is_some());
    let literal = value
        .map(parser::default_source)
        .and_then(Node::literal)
        .is_some_and(|v| v.kind == parser::LiteralKind::String);
    runtime.validate_default(&assigned, &RowCodec::column_type(column)?.sql_type, !bounded && literal)?;
    encode(resolver, assigned).map(Some)
}

pub(super) fn identity_error(relname: &str, column_name: &[u8], dropping: bool) -> error::Error {
    let mut report = sql_error::Diagnostic::error(
        sql_error::SqlState::SYNTAX_ERROR,
        format!(
            r#"column "{}" of relation "{relname}" is an identity column"#,
            String::from_utf8_lossy(column_name)
        ),
    );
    if dropping {
        report.hint = Some("Use ALTER TABLE ... ALTER COLUMN ... DROP IDENTITY instead.".into());
    }
    report.into()
}

pub(super) fn alter(
    runtime: &impl Expressions,
    resolver: Resolver<'_, '_>,
    owner: catalog::TableName<'_>,
    column: &ColumnDefinition,
    value: Option<&Node>,
) -> error::Result<Option<Vec<u8>>> {
    let relname = owner.table;
    let column_name = &column.name;
    if column.identity.is_some() {
        return Err(identity_error(relname, column_name, value.is_none()));
    }
    if column.generated {
        let mut report = sql_error::Diagnostic::error(
            sql_error::SqlState::SYNTAX_ERROR,
            format!(
                r#"column "{}" of relation "{relname}" is a generated column"#,
                String::from_utf8_lossy(column_name)
            ),
        );
        let action = if value.is_some() { "SET" } else { "DROP" };
        if !column.storage.virtual_only || value.is_some() {
            report.hint = Some(format!("Use ALTER TABLE ... ALTER COLUMN ... {action} EXPRESSION instead."));
        }
        return Err(report.into());
    }
    current(runtime, resolver, owner.schema, column, value)
}

pub(super) fn addition<'a>(
    runtime: &impl Expressions,
    resolver: Resolver<'_, '_>,
    schema: &str,
    column: &mut ColumnDefinition,
    attributes: &[Node],
    evaluator: &'a dyn Evaluator,
) -> error::Result<Option<RowTransform<'a>>> {
    if let Some(node) = attributes.iter().find(|n| n.kind() == NodeKind::ColumnDefault) {
        let context = runtime.binding(schema);
        let Some(assigned) =
            binding::bind_column_default(resolver, context, column.sql_type.as_ref(), Some(node))?
        else {
            column.storage.replace_default_expression(None);
            return Ok(None);
        };
        let transform = backfill(column, &assigned, evaluator)?;
        column.storage.replace_default_expression(Some(encode(resolver, assigned)?));
        return Ok(transform);
    }
    if !column.generated && column.identity.is_none() {
        if let Some(ty) = column.sql_type.as_ref().filter(|ty| ty.is_domain()) {
            if let Some(value) = resolver.domain_default(ty.oid())? {
                // Future inserts must continue consulting the domain.
                return backfill(column, &value, evaluator);
            }
        }
    }
    Ok(None)
}

pub(super) fn serial<'a>(
    runtime: &impl Expressions,
    column: &mut ColumnDefinition,
    sequence: catalog::Oid,
    addition: Option<&'a dyn Evaluator>,
) -> error::Result<Option<RowTransform<'a>>> {
    // The sequence was just staged and is absent from the original snapshot.
    runtime.with_resolver(|resolver| {
        let lookup = binding::state::Binder::simple(resolver);
        let ty = column.sql_type.clone().ok_or_else(sql_error::unsupported)?;
        let assigned = binding::serial_default(&lookup, sequence, ty)?;
        let transform = match addition {
            Some(evaluator) => backfill(column, &assigned, evaluator)?,
            None => {
                runtime.validate_default(&assigned, &RowCodec::column_type(column)?.sql_type, false)?;
                None
            }
        };
        column.storage.replace_default_expression(Some(encode(resolver, assigned)?));
        Ok(transform)
    })
}

fn backfill<'a>(
    column: &mut ColumnDefinition,
    assigned: &query::Expr,
    evaluator: &'a dyn Evaluator,
) -> error::Result<Option<RowTransform<'a>>> {
    let program = evaluator.default_assignment(assigned, RowCodec::column_type(column)?.sql_type)?;
    if assigned.exceeds_volatility(sql_types::postgres::routines::Volatility::Stable) {
        return Ok(Some(program));
    }
    row_store::set_missing_value(column, program(&[])?)?;
    Ok(None)
}

fn encode(resolver: Resolver<'_, '_>, assigned: query::Expr) -> error::Result<Vec<u8>> {
    query::codec::encode_default(assigned, &resolver).map_err(|_| sql_error::unsupported())
}
