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
mod diagnostic;
mod point_read;

mod rows;
fn compile_row_expression(
    expr: &query::Expr,
    columns: &[u64],
) -> Result<row_store::RowExpression, ::catalog::Error> {
    use sql_types::postgres::routines::SessionFunction;
    let rights = expr.owner_rights();
    let mut allowed;
    let expr = if matches!(rights, query::OwnerRights::Denied(..)) {
        allowed = expr.clone();
        allowed.assume_owner_rights();
        &allowed
    } else { expr };
    let program = plan_builder::build_row_expression(expr, columns)
        .map_err(|_| ::catalog::Error::UnsupportedConstraint)?;
    let owner_function = expr.owner_function();
    Ok(::catalog::apply_owner_rights(rights, row_store::RowExpression::new(program.retained_bytes(), move |row, notice, relation, calls, owner| {
        let failure = std::cell::RefCell::new(None);
        let dispatch = |function, args: &[values::ScalarValue]| {
            let Some(call) = calls else {
                // Without a session there is no way to become the owner.
                if let (Some(name), SessionFunction::Stored(_)) = (&owner_function, function) {
                    failure.replace(Some(::catalog::Error::OwnerFunction(name.clone()).into()));
                    return Err(sql_function::FunctionError::Service);
                }
                return Err(sql_function::FunctionError::MissingInput);
            };
            call(function, args).map_err(|err| {
                failure.replace(Some(err));
                sql_function::FunctionError::Service
            })
        };
        let result = sql_function::with_relation_context(relation, Some(&dispatch), |functions| {
            let stored = session::StoredCalls(owner);
            let functions = sql_function::FunctionContext {
                services: if owner.is_some() && owner_function.is_none() { &stored } else { functions.services },
                ..functions
            };
            let state = physical_expr::ExpressionState::default();
            let context = physical_expr::EvalContext::new(functions, &state, Default::default());
            Ok(program.evaluate_with_context(row, physical_expr::EvalContext { notice, ..context })?)
        });
        failure.into_inner().map_or(result, Err)
    })))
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
    active_workers: std::sync::Arc<std::sync::atomic::AtomicUsize>,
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
        Err(::catalog::Error::DatabaseNotFound.into())
    }

    fn engine(&self) -> &std::sync::Arc<engine::DatabaseStore> {
        &self.engine
    }
}

/// Parse a PostgreSQL protocol value using the same input conversion as SQL literals.
pub fn postgres_input(raw: String, ty: sql_types::Oid, modifier: i32) -> error::Result<values::ScalarValue> {
    Ok(physical_expr::postgres_input(raw, ty, modifier)?)
}

pub fn array_element(value: &str, element: sql_types::Oid) -> error::Result<values::ScalarValue> {
    Ok(physical_expr::array_element(value, element)?)
}

pub fn array_item_text(value: &values::ScalarValue, element: sql_types::Oid) -> error::Result<String> {
    Ok(physical_expr::array_item_text(value, element)?)
}

pub fn int4_range_error(error: sql_types::postgres::Int4RangeError) -> error::Error {
    physical_expr::Error::from(sql_function::conversion::int4_range_error(error)).into()
}

pub fn array_input_error(raw: &str, error: sql_types::postgres::ArrayInputError) -> error::Error {
    physical_expr::Error::from(sql_function::conversion::array_input_error(raw, error)).into()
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
pub use session::{CopyOutput, CopySummary, CopyRequest, Notice, ObjectNames, PreparedMetadata, PreparedStatement, Reply, RowSerializer, Session};


use ddl::Command as DdlStatement;
use parser::{TransactionAccess, TransactionIsolation, TransactionSetting, VariableScope};
use point_read::PointRead;
use row_store::Error as RowStoreError;
type RowCursor<'a> = row_store::RowCursor<'a, engine::ScannedRows>;
use select::{prepare_select, CompiledQuery, ReadCatalog, ReadTable};
use settings::CompileSettings;
use statement::{
    ParsedStatement, QuerySource, SavepointCommand, SessionCommand,
    Statement, TableReference, TransactionCommand,
    VariableAssignment, VariableValue, WriteSource,
};
use write::{prepare_write, ColumnDefault, CompiledWrite, WriteColumn, WriteKind, WriteTable};
