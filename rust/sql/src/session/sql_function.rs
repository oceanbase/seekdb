// Copyright (c) 2025 OceanBase.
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

use super::{parse, Access, QueryError, Session};
use native_catalog::{relation::DefinitionKind, TableName};
use parser::{routine::IntegerFunction, Node};

fn signature(name: &str, argument: bool) -> String {
    format!("{}({})", name, if argument { "integer" } else { "" })
}

impl Access<'_> {
    pub(crate) fn bind_partition_function(&self, node: &Node) -> Result<Option<Node>, QueryError> {
        let Some((name, arguments)) = node.unqualified_function() else {
            return Ok(None);
        };
        if arguments.len() > 1 {
            return Ok(None);
        }
        let signature = signature(name, !arguments.is_empty());
        let target = TableName {
            database: std::str::from_utf8(self.database).map_err(|_| QueryError::Syntax)?,
            table: &signature,
        };
        let Some(body) = self
            .instance
            .find_definition(DefinitionKind::Function, &self.snapshot, target)
            .map_err(QueryError::catalog)?
        else {
            return Ok(None);
        };
        let parsed = parse(&body, crate::compiler::CompileSettings::postgres())?;
        let function = parsed.integer_function().ok_or(QueryError::InvalidRow)?;
        if function.returns_set {
            return Err(QueryError::semantic(
                "0A000",
                "set-returning functions are not allowed in partition key expressions",
            ));
        }
        let expression = function.instantiate(arguments).ok_or(QueryError::Unsupported)?;
        if expression.calls_function(b"random") || expression.statement_timestamp().is_some() {
            return Err(QueryError::semantic(
                "42P17",
                "functions in partition key expression must be marked IMMUTABLE",
            ));
        }
        Ok(Some(expression))
    }
}

impl Session {
    pub(super) fn integer_function(
        &mut self,
        function: IntegerFunction<'_>,
        source: &[u8],
    ) -> Result<bool, QueryError> {
        let id = std::str::from_utf8(function.name).map_err(|_| QueryError::Syntax)?;
        let signature = signature(id, function.parameter.is_some());
        let definition = function.body.map(|_| source);
        let kind = DefinitionKind::Function;
        if definition.is_none() {
            let access = self.read_access(self.database.as_bytes())?;
            let name = TableName {
                database: &self.database,
                table: &signature,
            };
            if self
                .instance
                .find_definition(kind, &access.snapshot, name)
                .map_err(QueryError::catalog)?
                .is_none()
            {
                return Ok(false);
            }
        }
        self.with_schema_change(|session, tx| {
            let name = TableName {
                database: &session.database,
                table: &signature,
            };
            if definition.is_none() {
                let snapshot = session
                    .instance
                    .engine()
                    .snapshot(Some(tx))
                    .map_err(QueryError::Transaction)?;
                for table in session
                    .instance
                    .list_tables(&snapshot, name.database)
                    .map_err(QueryError::catalog)?
                {
                    let parsed = parse(&table.table.definition, session.compile_settings())?;
                    let Ok(super::Statement::Ddl {
                        command: super::DdlStatement::CreateTable(create),
                        ..
                    }) = parsed.classify::<QueryError>()
                    else {
                        continue;
                    };
                    if create.partition_key().is_some_and(|key| {
                        key.key_expressions()
                            .iter()
                            .any(|term| term.calls_function(function.name))
                    }) {
                        return Err(QueryError::semantic(
                            "2BP01",
                            format!("cannot drop function {signature} because other objects depend on it"),
                        )
                        .detailed(format!("table {} depends on function {signature}", table.name))
                        .hinted("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                }
            }
            session
                .instance
                .change_definition(kind, tx, name, definition, false)
                .map_err(|error| match error {
                    native_catalog::Error::TableExists => {
                        QueryError::semantic("42723", format!("function {signature} already exists"))
                    }
                    other => QueryError::catalog(other),
                })?;
            Ok(())
        })?;
        Ok(true)
    }
}
