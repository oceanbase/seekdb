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
use crate::session::{nested::NestedSql, parse, Access, Parameters};

use sql_error::{Diagnostic, SqlState};
use sql_types::Oid;
use values::ScalarValue;

pub(super) fn missing_sql_result(name: &str, result: Oid, startup: bool) -> error::Error {
    let mut error = Diagnostic::error(
        SqlState::INVALID_FUNCTION_DEFINITION,
        format!(
            "return type mismatch in function declared to return {}",
            result.display_name()
        ),
    );
    error.detail = Some(
        "Function's final statement must be SELECT or INSERT/UPDATE/DELETE/MERGE RETURNING.".into(),
    );
    let suffix = if startup { " during startup" } else { "" };
    error.context = Some(format!(r#"SQL function "{name}"{suffix}"#));
    error.into()
}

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
            cursors: Some(crate::session::cursor::View { sql: &self.activity.cursors, procedural: &self.portals }),
            settings: Some((self.config.as_ref(), self.execution_settings())),
            transaction_micros: Some(self.transaction_timestamp),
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
        if !def.security_definer {
            if let query::FunctionBody::Expression(expr) = &def.body {
                let columns = (1..=args.len() as u64).collect::<Vec<_>>();
                return crate::compile_row_expression(expr, &columns)?.evaluate(args);
            }
        }
        let settings = Default::default();
        match def.language {
            sql_types::postgres::routines::RoutineLanguage::Sql => {
                self.call_sql_source(&access, oid, Default::default(), args, None, Some(pending), &settings)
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
        settings: &crate::session::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        let parsed = parse(source, self.compile_settings())?;
        if let crate::Statement::Write(write) = parsed.classify()? {
            if volatility != sql_types::postgres::routines::Volatility::Volatile {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    if write.node.kind() == parser::NodeKind::Merge {
                        "MERGE is not allowed in a non-volatile function"
                    } else {
                        "UPDATE is not allowed in a non-volatile function"
                    },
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
        let command = match parsed.classify()? {
            crate::Statement::Ddl(command) if command.creation().is_some() => command,
            _ => return Err(sql_error::unsupported()),
        };
        if volatility != sql_types::postgres::routines::Volatility::Volatile {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "CREATE TABLE AS is not allowed in a non-volatile function",
            )
            .into());
        }
        let mut notices = Notices::default();
        let result = NestedSql::new(self, owner, control).with_settings(settings).utility(
            command,
            &mut notices,
            pending.ok_or_else(sql_error::unsupported)?,
        );
        self.notices.borrow_mut().extend(notices.0);
        result?;
        // A SQL utility statement has no result tuple, including for VOID.
        Ok(ScalarValue::NULL)
    }

    pub(super) fn sql_record_value(
        &self,
        access: &Access<'_>,
        def: &query::SqlFunction,
        source: &[u8],
        names: &[String],
        args: &[ScalarValue],
        pending: Option<&mut crate::rows::DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let query::FunctionBody::SqlQuery { outputs, .. } = &def.body else {
            return Err(sql_error::invalid_row());
        };
        let (types, rows) = self.record_query(
            access,
            source,
            names,
            &def.args,
            outputs,
            def.volatility,
            Some((args, pending)),
        )?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(ScalarValue::NULL);
        };
        Ok(physical_expr::record::construct(row, &types)?)
    }

    pub(in crate::session) fn call_sql_source(
        &self,
        access: &Access<'_>,
        oid: Oid,
        types: sql_types::postgres::polymorphic::PolymorphicTypes,
        args: &[ScalarValue],
        mut set: Option<(sql_function::SetContext<'_>, &mut Vec<Vec<ScalarValue>>)>,
        pending: Option<&mut crate::rows::DeferredChecks>,
        settings: &crate::session::functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        Self::with_routine_depth(&self.sql_source_depth, || {
            let owner = access.owner.ok_or_else(sql_error::unsupported)?;
            let resolver = access.resolver()?;
            let mut block = resolver.block_function(oid)?;
            if types != Default::default() {
                std::sync::Arc::make_mut(&mut block.definition)
                    .specialize(types, |oid| resolver.function_type(oid))?;
            }
            if let query::FunctionBody::Expression(expr) = &block.definition.body {
                let value =
                    self.run_sql_expression(access, &block, expr, args, pending, settings)?;
                return match set {
                    Some((context, rows)) => Self::finish_sql_set(
                        resolver,
                        &block.definition,
                        &[],
                        &[],
                        value,
                        context,
                        rows,
                    ),
                    None => Ok(value),
                };
            }
            // BEGIN ATOMIC has an analyzed body. Its reconstructed statement
            // follows the existing SQL utility path, including VOID results.
            if block.source.is_empty() {
                let result = types.resolve(block.definition.result.oid());
                if result != Oid::VOID {
                    return Err(missing_sql_result(&block.name, result, true));
                }
                return Ok(ScalarValue::NULL);
            }
            let commands = if !block.definition.atomic
                || block.definer
                || !block.config.is_empty()
                || matches!(&block.definition.body, query::FunctionBody::SqlQuery {select: Some(select), ..}
                    if !select.preceding.is_empty())
                || matches!(
                    block.definition.body,
                    query::FunctionBody::SqlQuery {
                        insert: Some(_),
                        ..
                    }
                )
            {
                let parsed = parser::routine_commands(
                    block.source.as_bytes(),
                    super::language::stack_bounds(),
                );
                if (block.definer || !block.config.is_empty()) && parsed.is_none() {
                    return Err(sql_error::unsupported());
                }
                parsed.filter(|commands| {
                    block.definer
                        || !block.config.is_empty()
                        || commands.len() > 1
                        || (block.definition.result.oid() == Oid::VOID
                            && self.validate_sql_body(commands, Oid::VOID).is_ok())
                })
            } else {
                None
            };
            if let Some(commands) = commands {
                let value = self.run_sql_body(
                    access,
                    &block,
                    args,
                    &commands,
                    set.as_mut()
                        .filter(|_| block.definition.returns_set)
                        .map(|(_, rows)| &mut **rows),
                    pending,
                    settings,
                )?;
                return match set {
                    Some((context, rows)) => {
                        let outputs = match &block.definition.body {
                            query::FunctionBody::SqlQuery { outputs, .. } => outputs.as_slice(),
                            _ => &[],
                        };
                        Self::finish_sql_set(
                            resolver,
                            &block.definition,
                            outputs,
                            &[],
                            value,
                            context,
                            rows,
                        )
                    }
                    None => Ok(value),
                };
            }
            let catalog::BlockFunction {
                name,
                source,
                names,
                definition: def,
                ..
            } = block;
            let probe = self.cancellation_probe();
            let control = self.nested_control(owner, &probe)?;
            // SQL and PL use the same visibility rule. Only volatile functions
            // see rows already modified by the calling statement.
            let current;
            let access = if def.volatility == sql_types::postgres::routines::Volatility::Volatile
                && def.result.oid() != Oid::VOID
            {
                current = Access {
                    statement_settings: Some(settings),
                    ..self.access_for(Some(owner), None)?
                };
                &current
            } else {
                access
            };
            let parsed = parse(source.as_bytes(), self.compile_settings())?;
            let statement = parsed.classify()?;
            let utility = def.result.oid() == Oid::VOID
                && matches!(
                    statement,
                    crate::Statement::Ddl(_) | crate::Statement::Write(_)
                );
            let returning = !utility && matches!(statement, crate::Statement::Write(_));
            let query::FunctionBody::SqlQuery { outputs, .. } = &def.body else {
                return Err(sql_error::invalid_row());
            };
            let outputs = if outputs.is_empty() && def.result.oid() == Oid::RECORD {
                set.as_ref().map_or(&[][..], |(context, _)| context.fields)
            } else {
                outputs.as_slice()
            };
            let mut inferred = Vec::new();
            let result = if def.result.oid() == Oid::RECORD || returning {
                let scalar;
                let outputs = if def.result.oid() == Oid::RECORD || def.result.is_composite() {
                    outputs
                } else {
                    scalar = [(String::new(), def.result.oid())];
                    &scalar
                };
                let (types, mut returned) = self.record_query(
                    access,
                    source.as_bytes(),
                    &names,
                    &def.args,
                    outputs,
                    def.volatility,
                    Some((args, pending)),
                )?;
                if !def.returns_set {
                    returned.truncate(1);
                }
                if let Some((_, rows)) = set
                    .as_mut()
                    .filter(|_| def.returns_set || def.result.oid() == Oid::RECORD)
                {
                    if !def.returns_set && returned.is_empty() {
                        returned.push(vec![ScalarValue::NULL; types.len()]);
                    }
                    **rows = returned;
                    inferred = types;
                    Ok(Some(ScalarValue::NULL))
                } else {
                    let value = match returned.into_iter().next() {
                        Some(row)
                            if def.result.oid() == Oid::RECORD || def.result.is_composite() =>
                        {
                            physical_expr::record::construct(row, &types)?
                        }
                        Some(mut row) => row.pop().ok_or_else(sql_error::invalid_row)?,
                        None => ScalarValue::NULL,
                    };
                    Ok(Some(value))
                }
            } else if utility {
                self.sql_utility(owner, source.as_bytes(), def.volatility, control, pending, settings)
                    .map(Some)
            } else {
                self.function_query(
                    access,
                    &name,
                    source.as_bytes(),
                    &names,
                    &def.args,
                    &def.result,
                    Some((args, control)),
                    set.as_mut()
                        .filter(|_| def.returns_set)
                        .map(|(_, rows)| &mut **rows),
                    None,
                )
            };

            let has_source = matches!(&statement, crate::Statement::Select { query, .. }
                if query.node.as_query().is_some_and(|q| !q.sources().is_empty()));
            if has_source || def.strict && def.result.base_type().is_composite() {
                if let Err(error) = result {
                    let mut report = crate::diagnostic::into_diagnostic(parsed.locate(error))?;
                    let name = resolver.object_name(Oid::REGPROC, oid)?;
                    report
                        .context
                        .get_or_insert_with(|| format!(r#"SQL function "{name}" statement 1"#));
                    return Err(report.into());
                }
            }
            let value = result?.ok_or_else(sql_error::invalid_row)?;
            let Some((context, rows)) = set else {
                return Ok(value);
            };
            Self::finish_sql_set(resolver, &def, outputs, &inferred, value, context, rows)
        })
    }

    fn finish_sql_set(
        resolver: catalog::Resolver<'_, '_>,
        def: &query::SqlFunction,
        outputs: &[(String, Oid)],
        inferred: &[sql_types::SqlType],
        value: ScalarValue,
        context: sql_function::SetContext<'_>,
        rows: &mut Vec<Vec<ScalarValue>>,
    ) -> error::Result<ScalarValue> {
        if !def.returns_set && def.result.oid() != Oid::RECORD {
            let ty = def.result.base_type();
            rows.push(if ty.is_composite() {
                let fields = resolver.composite_fields(ty.oid())?;
                physical_expr::record::expand(&value, fields.into_iter().map(|(_, t)| t).collect())?
            } else {
                vec![value]
            });
        }
        // A projection has one output slot per call. A range function
        // exposes the individual fields to its scan instead.
        let single_record = def.result.oid() == Oid::RECORD
            && outputs.is_empty()
            && matches!(inferred, [ty] if ty.is_composite());
        if single_record {
            let oid = inferred[0].oid();
            let descriptor = values::record::Descriptor {
                oid,
                slots: resolver.composite_slots(oid)?.into(),
            };
            for row in rows.iter_mut() {
                let [value] = row.as_mut_slice() else {
                    return Err(sql_error::invalid_row());
                };
                *value = value
                    .clone()
                    .with_named_record(descriptor.clone())
                    .map_err(physical_expr::Error::from)?;
            }
        } else if context.fields.is_empty()
            && (def.result.is_composite() || def.result.oid() == Oid::RECORD)
        {
            let fields = if def.result.oid() == Oid::RECORD {
                inferred.to_vec()
            } else {
                resolver
                    .composite_fields(def.result.oid())?
                    .into_iter()
                    .map(|(_, ty)| ty)
                    .collect()
            };
            for row in rows.iter_mut() {
                *row = vec![physical_expr::record::construct(std::mem::take(row), &fields)?];
            }
        }
        let bytes = rows.iter().fold(
            rows.capacity()
                .saturating_mul(std::mem::size_of::<Vec<ScalarValue>>()),
            |bytes, row| {
                row.iter().fold(
                    bytes.saturating_add(
                        row.capacity()
                            .saturating_mul(std::mem::size_of::<Vec<ScalarValue>>()),
                    ),
                    |bytes, value| bytes.saturating_add(value.retained_payload_bytes()),
                )
            },
        );
        if !(context.reserve)(bytes) {
            return Err(Diagnostic::error(
                SqlState::OUT_OF_MEMORY,
                "query memory limit exceeded",
            )
            .into());
        }
        Ok(ScalarValue::NULL)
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
