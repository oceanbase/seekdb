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

//! SQL sessions, planning and execution over the storage engine.

pub mod copy_files;
mod ddl;
mod diagnostic;
mod point_read;

mod rows;
fn compile_row_expression(
    expr: &query::Expr,
    columns: &[u64],
) -> Result<row_store::RowExpression, ::catalog::Error> {
    let program = plan_builder::build_row_expression(expr, columns)
        .map_err(|_| ::catalog::Error::UnsupportedConstraint)?;
    Ok(row_store::RowExpression::new(program.retained_bytes(), move |row, notice, relation, calls, owner| {
        let failure = std::cell::RefCell::new(None);
        let dispatch = |function, args: &[values::ScalarValue]| {
            let call = calls.ok_or(sql_function::FunctionError::MissingInput)?;
            call(function, args).map_err(|err| {
                failure.replace(Some(err));
                sql_function::FunctionError::Service
            })
        };
        let result = sql_function::with_relation_context(relation, Some(&dispatch), |functions| {
            let stored = session::StoredCalls(owner);
            let functions = sql_function::FunctionContext {
                services: if owner.is_some() { &stored } else { functions.services },
                ..functions
            };
            let state = physical_expr::ExpressionState::default();
            let context = physical_expr::EvalContext::new(functions, &state, Default::default());
            Ok(program.evaluate_with_context(row, physical_expr::EvalContext { notice, ..context })?)
        });
        failure.into_inner().map_or(result, Err)
    }))
}

fn row_transform<'a>(program: std::sync::Arc<physical_expr::PhysicalExpr>, context: physical_expr::EvalContext<'a>) -> row_store::RowTransform<'a> {
    Box::new(move |row| Ok(program.evaluate_with_context(row, context)?))
}

mod select;
mod session;
pub use session::{LoginRole, ScramVerifier};
mod relation_names;
mod evaluation;
pub use relation_names::RelationNames;
mod settings;
mod statement;
mod system_view;
mod extensions;
mod temporal;
pub use temporal::StatementClock;
mod write;

#[derive(Clone)]
pub struct RowStore {
    wasm: std::sync::Arc<wasm_runtime::Runtime>,
    languages: LanguageRegistry,
    engine: std::sync::Arc<engine::DatabaseStore>,
    cache: std::sync::Arc<::catalog::Cache>,
    directory: std::sync::Arc<::catalog::Directory>,
    backends: std::sync::Arc<system_view::Backends>,
    connection: Option<std::sync::Arc<::catalog::Connection>>,
}
mod instance;
mod languages;
pub use languages::LanguageRegistry;
pub use instance::RowDirectory;
pub const DEFAULT_DATABASE: &str = ::catalog::DEFAULT_DATABASE;

impl RowStore {
    fn catalog(&self) -> error::Result<::catalog::DatabaseCatalog<'_>> {
        if let Some(connection) = &self.connection {
            return Ok(connection
                .catalog()
                .with_cache(&self.cache)
                .with_expression_compiler(compile_row_expression));
        }
        #[cfg(test)]
        return Ok(::catalog::ClusterCatalog
            .database(&self.engine().snapshot(None)?, ::catalog::DEFAULT_DATABASE)?
            .with_cache(&self.cache)
            .with_expression_compiler(compile_row_expression));
        #[cfg(not(test))]
        Err(::catalog::Error::DatabaseNotFound.into())
    }

    fn engine(&self) -> &std::sync::Arc<engine::DatabaseStore> {
        &self.engine
    }
}

/// Encode a PostgreSQL bytea protocol value with the SQL output rules.
pub fn bytea_output(bytes: &[u8], escape: bool) -> String {
    sql_function::bytea_output(bytes, escape)
}

/// Parse a PostgreSQL protocol value using the same input conversion as SQL literals.
pub fn postgres_input(raw: String, ty: sql_types::Oid, modifier: i32) -> error::Result<values::ScalarValue> {
    Ok(physical_expr::postgres_input(raw, ty, modifier)?)
}

pub mod interval {
    use pg_interval::Interval;

    pub fn parse(text: &str) -> error::Result<Interval> {
        Ok(sql_function::interval::parse(text)?)
    }

    pub fn render(span: Interval) -> String {
        sql_function::interval::render(span)
    }

    pub fn format(span: Interval, style: &str) -> String {
        sql_function::interval::format(span, style)
    }

    pub fn infinity(span: &Interval) -> Option<&'static str> {
        sql_function::interval::infinity(span)
    }
}

pub use select::SelectColumn;
pub use diagnostic::{into_diagnostic, OutputError};
pub use session::{CopyOutput, CopySummary, CopyRequest, Notice, ObjectNames, PreparedMetadata, PreparedStatement, Reply, Session};
pub use session::trigger::native::INativeTriggerHost;


use ddl::{ColumnChange, DdlStatement};
use parser::{TransactionAccess, TransactionIsolation, TransactionSetting, VariableScope};
use point_read::PointRead;
use row_store::Error as RowStoreError;
type RowCursor<'a> = row_store::RowCursor<'a, engine::ScannedRows>;
use select::{prepare_select, CompiledQuery, ReadCatalog, ReadTable};
use settings::CompileSettings;
#[cfg(test)]
use statement::parse_statement;
use statement::{
    ParsedStatement, QuerySource, SavepointCommand, SessionCommand,
    StackBounds, Statement, TableReference, TransactionCommand,
    VariableAssignment, VariableValue, WriteSource,
};
use write::{prepare_write, ColumnDefault, CompiledWrite, WriteColumn, WriteKind, WriteTable};

#[cfg(test)]
mod tests;

const REWRITER: rewrite::Rewriter<error::Error> = rewrite::Rewriter::new(|failure| {
    use rewrite::{ExpansionKind, Failure};
    use sql_error::{Diagnostic, SqlState};
    match failure {
        Failure::InvalidViewColumn => return sql_error::unsupported(),
        Failure::Recursion(kind) => {
            let state = match kind {
                ExpansionKind::View => SqlState::INVALID_RECURSION,
                ExpansionKind::Rule => SqlState::INVALID_OBJECT_DEFINITION,
            };
            Diagnostic::error(state, "infinite recursion detected in rules for relation")
        }
        Failure::Limit(kind) => {
            let message = match kind {
                ExpansionKind::View => "view nesting limit exceeded",
                ExpansionKind::Rule => "rule expansion limit exceeded",
            };
            Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED, message)
        }
    }
    .into()
});
