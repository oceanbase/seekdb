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

    pub(super) fn prepare_named(
        &mut self,
        key: &[u8],
        query: &[u8],
        types: &[parser::Node],
    ) -> error::Result<()> {
        let declared = {
            let access = self.read_access()?;
            let resolver = access.resolver()?;
            types
                .iter()
                .map(|ty| crate::ddl::signature_type(resolver, ty).map(Some))
                .collect::<error::Result<Vec<_>>>()?
        };
        let mut metadata = self.describe_prepared(query, &declared)?;
        // Declared but unused trailing parameters still belong to the signature.
        metadata
            .parameters
            .extend(declared.into_iter().skip(metadata.parameters.len()));
        if let Some(index) = metadata.parameters.iter().position(Option::is_none) {
            return Err(Diagnostic::error(
                SqlState::INDETERMINATE_DATATYPE,
                format!("could not determine data type of parameter ${}", index + 1),
            )
            .into());
        }
        let sql = name(query)?.to_owned();
        self.register_statement(
            name(key)?,
            Some(Arc::new(PreparedStatement { sql, metadata })),
        )
    }

    pub(super) fn execute_arguments(
        &self,
        metadata: &PreparedMetadata,
        args: &[parser::Node],
    ) -> error::Result<Vec<values::ScalarValue>> {
        if args.is_empty() {
            return Ok(Vec::new());
        }
        let access = self.read_access()?;
        let resolver = access.resolver()?;
        let catalog = crate::catalog::Snapshot::new(
            |_: &catalog_types::TableName<'_>| Err(sql_error::unsupported()),
            crate::catalog::Parameters::Simple,
            resolver,
        ).with_languages(self.instance.languages);
        let context = self.compile_settings().binding(b"", false);
        let mut programs = Vec::with_capacity(args.len());
        for (slot, (node, ty)) in args.iter().zip(&metadata.parameters).enumerate() {
            let ty = ty.as_ref().ok_or_else(sql_error::unsupported)?;
            let expr = binding::bind_execute_argument(node, context, &catalog)?;
            let input = expr.sql_type().and_then(|ty| ty.builtin());
            let value =
                binding::assignment_expression(&catalog, expr, ty.clone()).map_err(|e| {
                    let mut report = match e.downcast::<Diagnostic>() {
                        Ok(report) => report,
                        Err(other) => return other,
                    };
                    let Some(from) = input.filter(|_| report.state == SqlState::DATATYPE_MISMATCH) else {
                        return report.at_offset(node.span().start).into();
                    };
                    report = Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        format!(
                            "parameter ${} of type {} cannot be coerced to the expected type {}",
                            slot + 1, from.display_name(), ty.oid().display_name()
                        ),
                    );
                    report.hint = Some("You will need to rewrite or cast the expression.".into());
                    report.at_offset(node.span().start).into()
                })?;
            programs.push(codegen::row_assignment(&value, &[], ty.clone())?);
        }
        let functions = super::functions::Calls::new(self, &access);
        let values = functions.evaluate(|eval| {
            programs
                .iter()
                .map(|p| Ok(p.evaluate_with_context(&[], eval)?))
                .collect()
        })?;
        if functions.changes().is_some() {
            return Err(sql_error::unsupported());
        }
        Ok(values)
    }

    pub(super) fn deallocate(&mut self, key: &[u8]) -> error::Result<super::Reply> {
        let name = name(key)?;
        if !self.close_statement(name) {
            return Err(missing(name));
        }
        Ok(super::Reply::Deallocate(name.to_owned()))
    }

    pub(super) fn require_statement(
        &self,
        key: &[u8],
        count: usize,
    ) -> error::Result<Arc<PreparedStatement>> {
        let name = name(key)?;
        let statement = self.named_statement(name).ok_or_else(|| missing(name))?;
        let expected = statement.metadata.parameters.len();
        if expected != count {
            let mut report = Diagnostic::error(
                SqlState::SYNTAX_ERROR,
                format!(r#"wrong number of parameters for prepared statement "{name}""#),
            );
            report.detail = Some(format!("Expected {expected} parameters but got {count}."));
            return Err(report.into());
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
        self.metadata.validate_result(columns)
    }
}

impl PreparedMetadata {
    pub(super) fn validate_result(&self, columns: &[crate::SelectColumn]) -> error::Result<()> {
        if self.columns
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
