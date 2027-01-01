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

//! DDL chooses when a row type becomes visible. Binding resolves the expression.
use crate::{
    host::{Execution, StatementAccess},
    ExpressionUse,
};
use catalog::{Resolver, TableName};

pub(crate) fn bind_row(
    runtime: &impl Execution,
    name: TableName<'_>,
    resolver: Resolver<'_, '_>,
    table: catalog_types::Table,
    node: &parser::Node,
    usage: ExpressionUse,
) -> error::Result<query::Expr> {
    // Checks and generation can refer to a row type staged since the initial lookup.
    let current;
    let resolver = match usage {
        ExpressionUse::Generated { .. } | ExpressionUse::Check | ExpressionUse::Policy | ExpressionUse::Filter => {
            current = runtime.access()?;
            current.resolver()?
        }
        _ => resolver,
    };
    let is_index = matches!(usage, ExpressionUse::Index);
    let context = runtime.binding(name.schema);
    let lookup = binding::state::Binder::simple(resolver);
    let expr = binding::bind_row_expression(node, table, name.table.as_bytes(), context, &lookup, usage)?;
    if is_index && (expr.requires_session_routine() || expr.has_plpgsql_routine()) {
        if expr.requires_session_routine() && expr.has_setting_sensitive_cast() {
            return Err(catalog::Error::UnsupportedConstraint.into());
        }
        runtime.validate_index_expression(resolver, &expr)?;
    }
    Ok(expr)
}

pub(crate) fn parse_stored(runtime: &impl Execution, schema: &str, sql: &str) -> error::Result<parser::Parsed> {
    let mode =
        parser::SqlMode { plpgsql: false, no_backslash_escapes: runtime.binding(schema).no_backslash_escapes };
    parser::parse(
        sql.as_bytes(),
        mode,
        parser::ParseMode::Expression,
        parser::StackBounds { low: 0, high: usize::MAX },
    )
    .map_err(|_| sql_error::unsupported())
}
