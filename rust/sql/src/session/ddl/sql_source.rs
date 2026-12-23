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

//! LANGUAGE SQL functions use the same statement services as nested queries.
use super::{Notices, Session};
use crate::session::{functions, nested::NestedSql, parse, Access, Parameters};

use sql_error::{Diagnostic, SqlState};
use sql_types::Oid;
use values::ScalarValue;

impl Session {
    pub(crate) fn reference_function(
        &self,
        tx: &engine::Transaction,
        oid: Oid,
        args: &[ScalarValue],
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<ScalarValue> {
        let access = Access {
            memory: &self.memory,
            statement: None,
            path: self.search_path(),
            prepared: Some(&self.statements),
            cursors: Some(&self.activity.cursors),
            commands: Some(&self.commands),
            settings: Some((self.config.as_ref(), self.execution_settings())),
            statement_settings: None,
            bindings: Default::default(),
            common: &[],
            transition_tables: &[],
            owner: Some(tx),
            reads: None,
            instance: &self.instance,
            snapshot: self.instance.engine().catalog_snapshot(tx)?,
        };
        let resolver = access.resolver()?;
        let def = resolver.cast_function(oid)?;
        if let query::FunctionBody::Expression(expr) = &def.body {
            let columns = (1..=args.len() as u64).collect::<Vec<_>>();
            return crate::compile_row_expression(expr, &columns)?.evaluate(args);
        }
        let settings = Default::default();
        match def.language {
            sql_types::postgres::routines::RoutineLanguage::Sql => {
                self.call_sql_source(&access, oid, args, Some(pending), &settings)
            }
            language => self.invoke_language(
                language,
                &access,
                oid,
                Default::default(),
                args,
                None,
                Some(pending),
                &settings,
            ),
        }
    }

    fn sql_utility(
        &self,
        owner: &engine::Transaction,
        source: &[u8],
        volatility: sql_types::postgres::routines::Volatility,
        control: executor::ExecContext<'_>,
        pending: Option<&mut crate::rows::DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let parsed = parse(source, self.compile_settings())?;
        if let crate::Statement::Write(write) = parsed.classify()? {
            if volatility != sql_types::postgres::routines::Volatility::Volatile {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    "UPDATE is not allowed in a non-volatile function",
                )
                .into());
            }
            NestedSql::new(self, owner, control).write(
                pending.ok_or_else(sql_error::unsupported)?,
                write,
                (Parameters::Simple, &[]),
            )?;
            return Ok(ScalarValue::NULL);
        }
        let crate::Statement::Ddl(command @ crate::DdlStatement::CreateAs { .. }) =
            parsed.classify()?
        else {
            return Err(sql_error::unsupported());
        };
        if volatility != sql_types::postgres::routines::Volatility::Volatile {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "CREATE TABLE AS is not allowed in a non-volatile function",
            )
            .into());
        }
        let mut notices = Notices::default();
        let notice = |message| self.function_notice(message);
        let ddl = self.ddl_context(owner)?.with_notice(&notice);
        let result = NestedSql::new(self, owner, control).utility(
            &ddl,
            command,
            &mut notices,
            &mut None,
            pending.ok_or_else(sql_error::unsupported)?,
        );
        self.notices.borrow_mut().extend(notices.0);
        result?;
        // A SQL utility statement has no result tuple, including for VOID.
        Ok(ScalarValue::NULL)
    }

    pub(in crate::session) fn call_sql_source(
        &self,
        access: &Access<'_>,
        oid: Oid,
        args: &[ScalarValue],
        pending: Option<&mut crate::rows::DeferredChecks>,
        _settings: &functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        Self::with_routine_depth(&self.sql_source_depth, || {
            let owner = access.owner.ok_or_else(sql_error::unsupported)?;
            let resolver = access.resolver()?;
            let (source, names, def) = resolver.block_function(oid)?;
            let probe = self.cancellation_probe();
            let control = self.nested_control(owner, &probe)?;
            // SQL and PL use the same visibility rule. Only volatile functions
            // see rows already modified by the calling statement.
            let current;
            let access = if def.volatility == sql_types::postgres::routines::Volatility::Volatile
                && def.result.oid() != Oid::VOID
            {
                current = self.access_for(Some(owner), None)?;
                &current
            } else {
                access
            };
            let utility = def.result.oid() == Oid::VOID
                && matches!(
                    parse(source.as_bytes(), self.compile_settings())?.classify()?,
                    crate::Statement::Ddl(_) | crate::Statement::Write(_)
                );

            let result = if utility {
                self.sql_utility(owner, source.as_bytes(), def.volatility, control, pending)
                    .map(Some)
            } else {
                self.function_query(
                    access,
                    source.as_bytes(),
                    &names,
                    &def.args,
                    &def.result,
                    Some((args, control)),
                    None,
                )
            };

            // A row constructor is non-strict. It cannot be inlined across
            // a STRICT function boundary, so keep the SQL call context.
            if def.strict && def.result.base_type().is_composite() {
                if let Err(error) = result {
                    let mut report = crate::diagnostic::into_diagnostic(error)?;
                    let name = resolver.object_name(Oid::REGPROC, oid)?;
                    report
                        .context
                        .get_or_insert_with(|| format!(r#"SQL function "{name}" statement 1"#));
                    return Err(report.into());
                }
            }
            result?.ok_or_else(sql_error::invalid_row)
        })
    }
    pub(super) fn with_routine_depth<T>(
        counter: &std::cell::Cell<usize>,
        run: impl FnOnce() -> error::Result<T>,
    ) -> error::Result<T> {
        let depth = counter.get();
        if depth >= 16 {
            return Err(Diagnostic::error(
                SqlState::STATEMENT_TOO_COMPLEX,
                "stack depth limit exceeded",
            )
            .into());
        }
        struct Depth<'a>(&'a std::cell::Cell<usize>, usize);
        impl Drop for Depth<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }
        let _restore = Depth(counter, depth);
        counter.set(depth + 1);
        stacker::maybe_grow(1024 * 1024, 2 * 1024 * 1024, run)
    }
}
