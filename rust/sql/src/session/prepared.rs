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

//! Named statements outlive transactions. Every execution
//! binds against the current catalog snapshot and checks the result shape.
pub(super) mod keys;
mod scan;
pub(super) use scan::{plan, PlanChoice};
use super::{explain, Access, Parameters, PreparedMetadata, QueryRows, ReadPlan, Session, Statement};
use sql_error::{Diagnostic, SqlState};
use std::sync::{Arc, atomic::{AtomicI64, Ordering}};
use values::ScalarValue;

#[derive(Default)]
pub(super) struct PlanUsage {
    generic: AtomicI64,
    custom: AtomicI64,
    custom_cost: AtomicI64,
    cost_samples: AtomicI64,
}

impl PlanUsage {
    pub(super) fn record(&self, generic: bool) {
        let counter = if generic { &self.generic } else { &self.custom };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) type Statements = std::collections::BTreeMap<String, Option<Arc<PreparedStatement>>>;

pub(crate) fn rows(statements: &Statements) -> Vec<Vec<values::ScalarValue>> {
    use crate::system_view::text;
    use values::ScalarValue;

    statements.iter().filter_map(|(name, statement)| {
        let statement = statement.as_ref()?;
        let usage = &statement.metadata.usage;
        let source = statement.declaration.as_deref().unwrap_or(&statement.sql);
        let types = |items| text(sql_types::postgres::Array::vector(1, items).to_string());
        let parameters = types(statement.metadata.parameters.iter()
            .map(|ty| ty.as_ref().map(|ty| ty.oid().0.to_string())).collect());
        let columns = &statement.metadata.columns;
        let result = if columns.is_empty() {
            ScalarValue::NULL
        } else {
            types(columns.iter().map(|c| Some(c.descriptor.sql_type.oid().0.to_string())).collect())
        };
        Some(vec![
            text(name), text(source), parameters, result, ScalarValue::bigint(statement.declaration.is_some().into()),
            ScalarValue::bigint(usage.generic.load(Ordering::Relaxed)),
            ScalarValue::bigint(usage.custom.load(Ordering::Relaxed)),
        ])
    }).collect()
}

pub struct PreparedStatement {
    pub sql: String,
    pub metadata: PreparedMetadata,
    declaration: Option<String>,
}

// Keep the plan and its choice together until the statement snapshot is
// accepted. Only rendering the selected plan charges pg_prepared_statements.
pub(super) struct ExplainedRead<'a> {
    plan: ReadPlan,
    origins: Box<explain::Origins>,
    choice: PlanChoice,
    values: &'a [ScalarValue],
    types: Parameters<'a>,
    output: explain::PlanOutput,
    summary: Option<explain::Summary>,
}

impl<'a> ExplainedRead<'a> {
    pub(super) fn compile(
        access: &Access<'_>,
        query: crate::QuerySource<'_>,
        metadata: &'a PreparedMetadata,
        values: &'a [ScalarValue],
        output: explain::PlanOutput,
    ) -> error::Result<Self> {
        let ((plan, origins, choice), summary) =
            explain::Summary::planning(output.options, || plan(access, query, metadata, values, true))?;
        Ok(Self {
            plan, origins: origins.ok_or_else(sql_error::invalid_row)?, choice, values,
            types: metadata.binding_parameters(), output, summary,
        })
    }

    pub(super) fn describe(self, access: &Access<'_>) -> error::Result<QueryRows> {
        let description = self.origins.prepared(
            access, &self.plan, &self.choice, self.values, self.output.options, None,
        )?;
        description.rows(access, self.output, None, self.summary.as_ref())
    }

    pub(super) fn analyze(
        mut self, session: &Session, access: &Access<'_>, control: executor::ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<QueryRows> {
        let start = explain::Summary::start_planning(&self.summary);
        let bound = crate::relation_names::bind(access, self.types, self.values)?;
        explain::Summary::planned(&mut self.summary, start);
        let mut run = explain::Analysis::new(session, control, pending, &bound, self.output);
        run.summary = self.summary;
        let description = self.origins.prepared(
            access, &self.plan, &self.choice, self.values, self.output.options, Some(&mut run),
        )?;
        run.output(access, description)
    }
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

#[derive(Default)]
pub(super) struct ExecuteArguments {
    programs: Vec<Arc<physical_expr::PhysicalExpr>>,
    pub(super) requires_transaction: bool,
}

impl ExecuteArguments {
    pub(super) fn evaluate(
        &self,
        session: &Session,
        access: &crate::rows::Access<'_>,
        settings: Option<&super::AttemptSettings>,
    ) -> error::Result<Vec<values::ScalarValue>> {
        if self.programs.is_empty() {
            return Ok(Vec::new());
        }
        // A transaction owner for a language handler does not give the parameter
        // its own write snapshot or a queue for deferred constraints. Keep that
        // restriction active across nested SQL, even when it creates a local queue.
        struct Restore<'a>(&'a std::cell::Cell<bool>, bool);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }
        let flag = &session.procedural_argument;
        // Even a read-only argument may inherit pending changes from a DO
        // block. It cannot write through that shared frame via set_config.
        let _restore = (self.requires_transaction || settings.is_some())
            .then(|| Restore(flag, flag.replace(true)));
        let mut functions = super::functions::Calls::new(session, access);
        if let Some(settings) = settings {
            functions = functions.with_settings(settings);
        }
        let values = functions.evaluate(|eval| {
            self.programs
                .iter()
                .map(|program| Ok(program.evaluate_with_context(&[], eval)?))
                .collect()
        })?;
        if functions.changes().is_some() {
            return Err(sql_error::unsupported());
        }
        Ok(values)
    }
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
        declaration: &[u8],
        query: &[u8],
        types: &[parser::Node],
    ) -> error::Result<()> {
        self.reset_wait_limits();
        let view = self.wire_input();
        let declared = {
            let resolver = view.access()?.resolver()?;
            types
                .iter()
                .map(|ty| {
                    match binding::declaration::declared_type_oid(resolver, ty)? {
                        Some(catalog::Oid::UNKNOWN) => return Ok(None),
                        Some(oid) if !oid.is_builtin() && ty.collection_children().is_some() => {
                            let array = resolver.function_type(oid)?;
                            if array.enum_element().is_some_and(|element| element.is_named_enum()) {
                                return Ok(Some(array));
                            }
                        }
                        _ => {}
                    }
                    binding::declaration::signature_type(resolver, ty).map(Some)
                })
                .collect::<error::Result<Vec<_>>>()?
        };
        let mut metadata = self.describe_in(query, &declared, &view)?.ok_or_else(sql_error::syntax)?;
        drop(view);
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
            Some(Arc::new(PreparedStatement { sql, metadata, declaration: Some(name(declaration)?.to_owned()) })),
        )
    }

    pub(super) fn bind_execute_arguments(
        &self,
        access: &crate::rows::Access<'_>,
        metadata: &PreparedMetadata,
        args: &[parser::Node],
    ) -> error::Result<ExecuteArguments> {
        if args.is_empty() {
            return Ok(ExecuteArguments::default());
        }
        let resolver = access.resolver()?;
        let catalog = binding::state::Binder::simple(resolver);
        let context = self.compile_settings().binding(b"", false);
        let mut programs = Vec::with_capacity(args.len());
        let mut requires_transaction = false;
        for (slot, (node, ty)) in args.iter().zip(&metadata.parameters).enumerate() {
            let ty = ty.as_ref().ok_or_else(sql_error::unsupported)?;
            let expr = binding::bind_scalar_expression(node, context, &catalog, binding::ScalarUse::ExecuteArgument)?;
            if expr.contains_set_returning_call() {
                return Err(Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "set-returning functions are not allowed in EXECUTE parameters",
                ).at_offset(node.span().start).into());
            }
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
            requires_transaction |= value.calls_procedural_function();
            programs.push(plan_builder::build_session_assignment(&value, &[], ty.clone())?);
        }
        Ok(ExecuteArguments { programs, requires_transaction })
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
    pub fn protocol(sql: String, metadata: PreparedMetadata) -> Self {
        Self { sql, metadata, declaration: None }
    }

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
            _ => Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
                "prepared statement is not a SELECT").into()),
        }
    }
}

impl PreparedMetadata {
    pub(super) fn validate_result(&self, columns: &[crate::SelectColumn]) -> error::Result<()> {
        Self::check_signature(&self.columns, columns)
    }

    pub fn check_signature(expected: &[crate::SelectColumn], columns: &[crate::SelectColumn]) -> error::Result<()> {
        if expected.len() != columns.len() || expected.iter().zip(columns).any(|(a, b)| {
            let left = &a.descriptor.sql_type;
            let right = &b.descriptor.sql_type;
            a.name != b.name || left.oid() != right.oid() || left.typmod() != right.typmod()
                || left.collation_oid() != right.collation_oid()
        }) {
            return Err(Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                "cached plan must not change result type",
            )
            .into());
        }
        Ok(())
    }
}
