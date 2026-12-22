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
use super::{Ddl, Session};
use crate::session::{functions, parse, spi, Access, Parameters};
use sql_error::{Diagnostic, SqlState};
use sql_types::{Oid, SqlType};
use values::ScalarValue;

impl Session {
    fn sql_source_plan(
        &self,
        access: &Access<'_>,
        source: &[u8],
        args: &[SqlType],
        result: Oid,
    ) -> error::Result<crate::session::ReadPlan> {
        let current = access.settings.map(|(_, s)| s).unwrap_or(&self.settings);
        let parsed = parse(source, Self::compile_settings_for(current))?;
        parsed.check_parameters(args.len())?;
        let crate::Statement::Select {
            query,
            explain: None,
        } = parsed.classify()?
        else {
            return Err(sql_error::unsupported());
        };
        let types = args.iter().cloned().map(Some).collect::<Vec<_>>();
        let plan =
            spi::prepare_select(access, query, Parameters::Prepared(&types)).map_err(|error| {
                match error.downcast::<sql_error::LocatedDiagnostic>() {
                    Ok(located) => {
                        let leading = source.len() - source.trim_ascii_start().len();
                        located
                            .diagnostic
                            .at_offset(leading + located.offset)
                            .into()
                    }
                    Err(error) => error,
                }
            })?;
        let [column] = plan.columns() else {
            return Err(sql_error::unsupported());
        };
        if column.descriptor.sql_type.oid() != result {
            return Err(sql_error::unsupported());
        }
        Ok(plan)
    }

    pub(super) fn validate_sql_source(
        &self,
        ddl: &Ddl<'_>,
        source: &[u8],
        args: &[SqlType],
        result: Oid,
    ) -> error::Result<()> {
        let env = self.environment(ddl.storage().transaction(), &Default::default());
        self.sql_source_plan(&env.access()?, source, args, result)?;
        Ok(())
    }

    pub(in crate::session) fn call_sql_source(
        &self,
        access: &Access<'_>,
        oid: Oid,
        args: &[ScalarValue],
        pending: Option<&mut crate::rows::DeferredChecks>,
        settings: &functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        Self::with_routine_depth(&self.sql_source_depth, || {
            let (name, source, def) = access.resolver()?.sql_source(oid)?;
            let plan = self
                .sql_source_plan(access, source.as_bytes(), &def.args, def.result.oid())
                .map_err(|error| {
                    let error = spi::locate_body(error, source.as_bytes(), parser::Span::default());
                    spi::annotate(error, |report| {
                        spi::add_context(
                            report,
                            format!(r#"SQL function "{name}" during startup"#),
                        );
                    })
                })?;
            let probe = self.cancellation_probe();
            let run = spi::Run {
                control: self.read_control(&probe),
                settings,
            };
            let destination = spi::Demand::First;
            let rows = spi::read(self, access, &plan, args, destination, pending, run).map_err(
                |error| {
                    spi::annotate(error, |report| {
                        spi::add_context(report, format!(r#"SQL function "{name}" statement 1"#));
                    })
                },
            )?;
            Ok(rows
                .first
                .and_then(|mut row| row.pop())
                .unwrap_or(ScalarValue::NULL))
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
