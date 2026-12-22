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

//! PL/pgSQL compiler and interpreter. Only the session owns SQL execution,
//! transaction state and named cursors.
mod compile;
mod datum;
mod diagnostics;
mod exec;
mod extra;
mod params;
mod raise;
mod read;
mod trigger;
mod syntax;

use compile::{Program, ReturnSpec, Scope};
use datum::{Datum, Field};
use exec::{Execution, Frame};
use params::Bindings;
use read::Destination;
use sql_error::{Diagnostic, SqlState};
use sql_spi::{locate_body, Call, Definition, Host, Language, Row, Set, Trigger, Types, Invocation, Projection, Returned, Validation};
use sql_types::{postgres::routines::RoutineLanguage, Oid, SqlType};
use values::{record, ScalarValue};
type Resolver<'a> = &'a dyn Types;

fn stack_bounds() -> parser::StackBounds {
    parser::StackBounds::with_remaining(stacker::remaining_stack().unwrap_or(1024 * 1024))
}
fn text(value: impl AsRef<[u8]>) -> ScalarValue {
    ScalarValue::binary(value.as_ref().into())
}

pub struct Handler;

fn compile(types: &dyn sql_spi::TypeCatalog, def: &Definition<'_>) -> error::Result<Program> {
    Program::compile_function(
        types,
        def.source,
        def.name,
        def.names,
        def.args,
        ReturnSpec {
            ty: def.result.base_type().oid(),
            returns_set: def.returns_set,
            outputs: def.outputs,
            bindings: def.bindings,
        },
    )
}

impl Language for Handler {
    fn context(&self, signature: &str, line: usize, label: &str) -> String {
        format!("PL/pgSQL function {signature} line {line} at {label}")
    }

    fn language(&self) -> RoutineLanguage {
        RoutineLanguage::Procedural(sql_types::postgres::routines::PLPGSQL_LANGUAGE)
    }
    fn validate(&self, input: Validation<'_>) -> error::Result<()> {
        let (types, def, span, setting, notice, projection) = match input {
            Validation::Trigger(source) => {
                crate::syntax::anonymous_block(source, stack_bounds()).map_err(|_| {
                    Diagnostic::error(SqlState::SYNTAX_ERROR, "invalid PL/pgSQL trigger body")
                })?;
                return Ok(());
            }
            Validation::Function { types, definition, span, setting, notice, projection } => {
                (types, definition, span, setting, notice, projection)
            }
        };
        if def.result.is_composite()
            && !def.returns_set
            && !def.args.iter().any(|ty| ty.oid().family().is_some())
        {
            if let Some(record) = crate::syntax::record_body(def.source, stack_bounds()) {
                *projection = Some(record.projection(types, &def)?);
                return Ok(());
            }
        }
        let program = compile(types, &def).map_err(|e| locate_body(e, def.source, span))?;
        program.check_shadows(setting, notice, def.source, span)?;
        *projection = program.stored_expression()
            .map(|(sql, notices)| Projection::Scalar(sql.into_owned(), notices));
        Ok(())
    }

    fn unresolved_argument(&self, name: &str, ty: Oid) -> error::Error {
        diagnostics::unresolved_argument(name, ty)
    }

    fn inline(&self, host: &dyn Host, source: &[u8]) -> error::Result<()> {
        let name = "inline_code_block";
        let program = Program::compile(host.types(), source, name, &[], &[], Oid::VOID, false)?;
        let frame = Frame::new(&program, host.types(), &[], &[])?;
        Execution {
            host,
            frame,
            signature: name,
        }
        .run()?;
        Ok(())
    }

    fn call(&self, host: &dyn Host, input: Invocation<'_, '_>) -> error::Result<Returned> {
        match input {
            Invocation::Function(call, set) => Self::function(host, call, set).map(Returned::Value),
            Invocation::Trigger(call) => trigger::invoke(host, call).map(Returned::Trigger),
        }
    }
}

impl syntax::RecordBody {
    fn projection(
        self,
        types: &dyn sql_spi::TypeCatalog,
        def: &Definition<'_>,
    ) -> error::Result<Projection> {
        if types.type_oid(self.schema.as_deref(), &self.ty)? != Some(def.result.oid()) {
            return Err(sql_error::unsupported());
        }
        let fields = types.composite_fields(def.result.oid())?;
        let mut columns = vec![None; fields.len()];
        for (field, span) in self.fields {
            let slot = fields.iter().position(|(name, _)| name == &field)
                .ok_or_else(|| sql_error::undefined_column(field.as_bytes()))?;
            if columns[slot].is_some() {
                return Err(sql_error::unsupported());
            }
            let expr = &def.source[span.start..span.end];
            columns[slot] = Some([b"SELECT ".as_slice(), expr].concat());
        }
        Ok(Projection::Row(columns))
    }
}

impl Handler {
    fn function(
        host: &dyn Host,
        call: Call<'_>,
        mut set: Option<(Set<'_>, &mut Vec<Row>)>,
    ) -> error::Result<ScalarValue> {
        let def = call.definition;
        let resolver = call.types;
        let signature = call.signature;
        let outputs = def.outputs;
        let program = compile(resolver, &def)?;
        let mut frame = Frame::new(&program, resolver, def.args, call.arguments)?;
        frame.routine_oid = call.oid;
        if def.returns_set {
            let (context, rows) = set.as_mut().ok_or_else(sql_error::unsupported)?;
            frame.set = Some(exec::SetResult::new(
                context, rows, resolver, def.result, outputs,
            )?);
        }
        let result = Execution {
            host,
            frame,
            signature,
        }
        .run();
        match (result?, def.result.oid()) {
                _ if def.returns_set => Ok(ScalarValue::NULL),
                (_, Oid::VOID) => Ok(ScalarValue::binary(Default::default())),
                (Some(value), _) if def.result.is_domain() => value.into_domain(host, &def.result)
                    .and_then(|v| v.scalar()).map_err(|error| exec::annotate(host,error, |report| {
                        report.context = Some(format!("PL/pgSQL function {signature} while casting return value to function's return type"));
                    })),
                (Some(value), ty) if set.is_some() && (ty == Oid::RECORD || def.result.is_composite()) => {
                    let (mut context, rows) = set.ok_or_else(sql_error::invalid_row)?;
                    exec::SetResult::new(&mut context, rows, resolver, &def.result, outputs)?
                        .append_record(resolver, value, "returned record type does not match expected record type")
                        .map_err(|error| exec::annotate(host,error, |report| {
                            report.context = Some(format!("PL/pgSQL function {signature} while casting return value to function's return type"));
                        }))?;
                    Ok(ScalarValue::NULL)
                }
                (Some(value), ty) if set.is_some() => {
                    let (mut context, rows) = set.ok_or_else(sql_error::invalid_row)?;
                    let scalar = value.assignment(host, ty)?.scalar()?;
                    exec::SetResult::new(&mut context, rows, resolver, &def.result, outputs)?.append(vec![scalar])?;
                    Ok(ScalarValue::NULL)
                }
                (Some(value), ty) => match value {
                    Datum::Scalar(..) => value.assignment(host, ty).and_then(|v| v.scalar()),
                    other => other.return_value(resolver, ty),
                }.map_err(|error| {
                    exec::annotate(host,error, |report| {
                        exec::add_context(report, format!("PL/pgSQL function {signature} while casting return value to function's return type"));
                    })
                }),
                (None, _) => {
                    let mut report = Diagnostic::error(
                        SqlState::FUNCTION_EXECUTED_NO_RETURN_STATEMENT,
                        "control reached end of function without RETURN",
                    );
                    report.context = Some(format!("PL/pgSQL function {signature}"));
                    Err(report.into())
                }
            }
    }
}

struct QueryResult {
    row: Datum,
    processed: u64,
    parameterized: bool,
}

impl Execution<'_> {
    fn block_query(
        &self,
        source: &[u8],
        destination: Destination<'_>,
        locals: Bindings<'_, '_>,
    ) -> error::Result<QueryResult> {
        let print = matches!(
            destination,
            Destination::Into {
                strict: true,
                print: true,
                ..
            }
        );
        let sql_error_context = |err| match destination {
            Destination::Expression(_) | Destination::Row(_) | Destination::Subscript => err,
            Destination::Perform | Destination::Into { .. } => {
                exec::sql_context(self.host, err, source, 0)
            }
        };
        let purpose = if matches!(destination, Destination::Expression(_)) {
            sql_spi::Purpose::Expression
        } else {
            sql_spi::Purpose::Query
        };
        let plan = locals
            .bind(self.host, |bind| {
                self.host.prepare(source, bind, purpose, print)
            })
            .map_err(sql_error_context)?
            .ok_or_else(sql_error::unsupported)?;
        let args = plan.arguments();
        if matches!(destination, Destination::Subscript) {
            if let [column] = plan.columns() {
                read::check_subscript(self.host.types(), column.1.oid())?;
            }
        }
        let rows = plan.read(destination.demand()).map_err(|err| {
            let Destination::Expression(prefix) = destination else {
                return sql_error_context(err);
            };
            if !plan.constant() {
                return err;
            }
            exec::annotate(self.host, err, |report| {
                if report.context.is_none() && report.position.is_none() {
                    let body = String::from_utf8_lossy(&source[b"SELECT ".len()..]);
                    report.context = Some(match prefix {
                        Some(lhs) => format!(r#"PL/pgSQL assignment "{lhs}{body}""#),
                        None => format!(r#"PL/pgSQL expression "{body}""#),
                    });
                }
            })
        })?;
        read::check_cardinality(destination, rows.processed).map_err(|err| {
            diagnostics::strict_detail(
                self.host.types(),
                err,
                &args.names,
                &args.types,
                &args.values,
            )
        })?;
        let mut row = if matches!(destination, Destination::Perform) {
            Datum::Null
        } else {
            Datum::query_row(self.host.types(), plan.columns(), rows.first)?
        };
        if let (Destination::Row(flags), Datum::Row(_, fields)) = (destination, &mut row) {
            if flags.len() != fields.len() {
                return Err(sql_error::invalid_row());
            }
            for (i, (field, unknown)) in fields.iter_mut().zip(flags).enumerate() {
                field.name = format!("f{}", i + 1);
                if *unknown {
                    field.ty = Oid::UNKNOWN.sql_type();
                }
            }
        }
        Ok(QueryResult {
            row,
            processed: rows.processed,
            parameterized: !args.values.is_empty(),
        })
    }
}
