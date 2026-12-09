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

//! Protocol prepared statement registration and recompilation.

use sql_engine::{CompileSettings, PrepareError, StackBounds, Statement, StatementTime};

use super::{reply, statement_error, CompiledStatement, NativeConnection, QueryResultSink, Reply, StatementReply};
use crate::native_bridge::ffi::NativeConnectionCode as Code;
use crate::native_catalog::current_catalog_version;

pub(super) struct PreparedStatement {
    source: Box<[u8]>,
    plan: PreparedPlan,
    parameters: u16,
}

struct PreparedPlan {
    compiled: CompiledStatement,
    dependencies: Option<PlanDependencies>,
}

/// Native catalog handles require the same publication version at use time.
/// Refresh on any publication so table/index changes and grants all pass
/// through the authorization and resolution checks in the shared compiler.
struct PlanDependencies {
    catalog_version: i64,
    database: Vec<u8>,
    active_roles: Vec<u64>,
    settings: CompileSettings,
}

impl PreparedPlan {
    fn is_valid(&self, connection: &NativeConnection) -> Result<bool, Reply> {
        let Some(required) = &self.dependencies else { return Ok(true) };
        if !required.settings.same_plan_inputs(connection.variables.compile_settings())
            || required.database != connection.session.database_name()
            || required.active_roles != connection.session.active_roles()
        {
            return Ok(false);
        }
        Ok(required.catalog_version == read_catalog_version()?)
    }
}

fn read_catalog_version() -> Result<i64, Reply> {
    current_catalog_version().map_err(|error| statement_error(super::StatementError::Catalog(error)))
}

impl NativeConnection {
    fn compile_prepared(&self, sql: &[u8], bounds: StackBounds) -> Result<(PreparedPlan, u16), Reply> {
        let settings = self.variables.compile_settings();
        let parsed = sql_engine::parse_statement(sql, bounds, settings).map_err(|_| reply(Code::Syntax))?;
        let parameters = parsed.parameter_count().map_err(|error| match error {
            PrepareError::Unsupported => reply(Code::Unsupported),
            PrepareError::TooManyParameters => reply(Code::TooManyStatements),
        })?;
        let statement = parsed.classify().map_err(statement_error)?;
        let dependencies = match &statement {
            Statement::Select { explain: None, .. } | Statement::Write(_) => Some(PlanDependencies {
                catalog_version: read_catalog_version()?,
                database: self.session.database_name().to_vec(),
                active_roles: self.session.active_roles().to_vec(),
                settings,
            }),
            _ => None,
        };
        let compiled = self.compile_statement(statement, true).map_err(statement_error)?;
        Ok((PreparedPlan { compiled, dependencies }, parameters))
    }

    pub fn native_prepare(
        &mut self, sql: &[u8], bounds: StackBounds,
        parameter_types: &mut Vec<Option<sql_types::SqlType>>,
        describe: impl FnOnce(&[sql_engine::SelectColumn]) -> bool,
    ) -> Reply {
        let (plan, parameters) = match self.compile_prepared(sql, bounds) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.warnings.clear();
                self.record_error(&error);
                return error;
            }
        };
        if let CompiledStatement::Query(query) = &plan.compiled {
            if !describe(query.columns()) {
                return reply(Code::Unsupported);
            }
        }
        let id = self.next_statement;
        let Some(next) = id.checked_add(1).filter(|_| self.prepared.len() < 16_382) else {
            return reply(Code::TooManyStatements);
        };
        let count = usize::from(parameters);
        *parameter_types = match &plan.compiled {
            CompiledStatement::Transaction(_) => Vec::new(),
            CompiledStatement::Query(plan) => plan.parameter_types(count),
            CompiledStatement::Write(plan) => plan.parameter_types(count),
        };
        self.next_statement = next;
        self.prepared.insert(id, PreparedStatement { source: sql.into(), plan, parameters });
        Reply { statement_id: id, count: parameters, ..reply(Code::Ok) }
    }

    pub fn prepared_parameter_count(&self, id: u32) -> Option<u16> {
        self.prepared.get(&id).map(|prepared| prepared.parameters)
    }

    pub fn native_execute_prepared(
        &mut self, id: u32, parameters: Vec<row_data::Value>, bounds: StackBounds,
        statement_time: StatementTime,
        sink: &mut impl QueryResultSink,
    ) -> StatementReply {
        let Some(prepared) = self.prepared.get(&id) else {
            return reply(Code::UnknownStatement).into();
        };
        if parameters.len() != usize::from(prepared.parameters) {
            return reply(Code::MalformedExecute).into();
        }
        self.warnings.clear();
        self.statement_insert_id = 0;
        let plan = match prepared.plan.is_valid(self) {
            Ok(true) => prepared.plan.compiled.clone(),
            Ok(false) => match self.compile_prepared(&prepared.source, bounds) {
                Ok((plan, count)) if count == prepared.parameters => {
                    let compiled = plan.compiled.clone();
                    self.prepared.get_mut(&id).expect("prepared statement is still registered").plan = plan;
                    compiled
                }
                Ok(_) => return reply(Code::MalformedExecute).into(),
                Err(error) => {
                    self.record_error(&error);
                    return error.into();
                }
            },
            Err(error) => return error.into(),
        };
        let response = self.run_compiled(plan, parameters, statement_time, 60_000_000, sink);
        self.finish_statement(response)
    }

    pub fn native_close_statement(&mut self, id: u32) {
        self.prepared.remove(&id);
    }
}
