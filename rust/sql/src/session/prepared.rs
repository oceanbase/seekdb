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

//! Named statements outlive transactions. Plans do not: every execution
//! binds against the current catalog snapshot and checks the result shape.
use super::{PreparedMetadata, Session, Statement};
use sql_error::{Diagnostic, SqlState};
use std::sync::Arc;

pub struct PreparedStatement {
    pub sql: String,
    pub metadata: PreparedMetadata,
}

fn name(bytes: &[u8]) -> error::Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| sql_error::syntax())
}

fn missing(name: &str) -> error::Error {
    Diagnostic::error(
        SqlState::INVALID_SQL_STATEMENT_NAME,
        format!("prepared statement \"{name}\" does not exist"),
    )
    .into()
}

impl Session {
    pub fn register_statement(
        &mut self,
        name: &str,
        statement: Option<Arc<PreparedStatement>>,
    ) -> error::Result<()> {
        if self.statements.contains_key(name) {
            return Err(Diagnostic::error(
                SqlState::DUPLICATE_PREPARED_STATEMENT,
                format!("prepared statement \"{name}\" already exists"),
            )
            .into());
        }
        self.statements.insert(name.to_owned(), statement);
        Ok(())
    }

    pub fn close_statement(&mut self, name: &str) -> bool {
        self.statements.remove(name).is_some()
    }

    pub fn named_statement(&self, name: &str) -> Option<Arc<PreparedStatement>> {
        self.statements.get(name)?.clone()
    }

    pub(super) fn prepare_select(&mut self, key: &[u8], query: &[u8]) -> error::Result<()> {
        let metadata = self.describe_prepared(query, &[])?;
        if !metadata.parameters.is_empty() {
            return Err(sql_error::unsupported());
        }
        let sql = name(query)?.to_owned();
        self.register_statement(
            name(key)?,
            Some(Arc::new(PreparedStatement { sql, metadata })),
        )
    }

    pub(super) fn deallocate(&mut self, key: &[u8]) -> error::Result<super::Reply> {
        let name = name(key)?;
        if !self.close_statement(name) {
            return Err(missing(name));
        }
        Ok(super::Reply::Deallocate(name.to_owned()))
    }

    pub(super) fn select_statement(&self, key: &[u8]) -> error::Result<Arc<PreparedStatement>> {
        let name = name(key)?;
        let statement = self.named_statement(name).ok_or_else(|| missing(name))?;
        if !statement.metadata.parameters.is_empty() {
            return Err(Diagnostic::error(
                SqlState::SYNTAX_ERROR,
                format!("wrong number of parameters for prepared statement \"{name}\""),
            )
            .into());
        }
        Ok(statement)
    }
}

impl PreparedStatement {
    pub(super) fn parse(
        &self,
        settings: crate::CompileSettings,
    ) -> error::Result<crate::ParsedStatement<'_>> {
        super::parse(self.sql.as_bytes(), settings)
    }

    pub(super) fn select<'a>(
        &self,
        parsed: &'a crate::ParsedStatement<'_>,
    ) -> error::Result<crate::QuerySource<'a>> {
        match parsed.classify()? {
            Statement::Select {
                query,
                explain: None,
            } => Ok(query),
            _ => Err(sql_error::unsupported()),
        }
    }

    pub(super) fn validate_result(&self, columns: &[crate::SelectColumn]) -> error::Result<()> {
        if self
            .metadata
            .columns
            .iter()
            .map(|c| &c.descriptor.sql_type)
            .ne(columns.iter().map(|c| &c.descriptor.sql_type))
        {
            return Err(Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                "cached plan must not change result type",
            )
            .into());
        }
        Ok(())
    }
}
