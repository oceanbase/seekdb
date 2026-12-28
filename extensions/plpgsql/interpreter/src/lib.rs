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
mod syntax;
mod trigger;

use compile::{Program, ReturnSpec, Scope};
use datum::{Datum, Field};
use exec::{Execution, Frame};
use params::Bindings;
use read::Destination;
use sql_error::{Diagnostic, SqlState};
use sql_spi::{
    locate_body, Call, Definition, Host, Invocation, Language, Projection, Returned, Set,
    Trigger, Types, Validation,
};
use sql_types::{Oid, SqlType};
use values::{record, ScalarValue};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
type Resolver<'a> = &'a dyn Types;

fn text(value: impl AsRef<[u8]>) -> ScalarValue {
    ScalarValue::binary(value.as_ref().into())
}

const MAX_PROGRAMS: usize = 16;
const MAX_SOURCE_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub struct Handler {
    // Owned by one handler instance. Never hold this lock while compiling,
    // calling the host, or executing a function (which may recurse).
    programs: Mutex<VecDeque<Compiled>>,
}

struct Compiled {
    oid: Oid,
    name: Box<str>,
    source: Box<[u8]>,
    names: Box<[String]>,
    args: Box<[SqlType]>,
    result: SqlType,
    program: Arc<Program>,
}

impl Handler {
    fn program(&self, call: &Call<'_>) -> error::Result<Arc<Program>> {
        if let Some(program) = call.program.and_then(sql_spi::ProgramSlot::get) {
            return Ok(program);
        }
        let def = &call.definition;
        // Across statement entries an OID alone is insufficient. Check the
        // whole definition and resolve local types outside the handler lock.
        let cacheable = !def.returns_set
            && def.outputs.is_empty()
            && def.bindings.is_empty()
            && def.source.len() <= MAX_SOURCE_BYTES
            && def.args.len() <= 64;
        if cacheable {
            let cached = self.programs.lock().unwrap().iter().rev()
                .find(|entry| entry.oid == call.oid
                    && entry.source.as_ref() == def.source
                    && entry.name.as_ref() == def.name
                    && entry.names.as_ref() == def.names
                    && entry.args.as_ref() == def.args
                    && &entry.result == def.result)
                .map(|entry| entry.program.clone());
            if let Some(program) = cached {
                if program.types_match(call.types)? {
                    if let Some(slot) = call.program {
                        slot.remember(&program);
                    }
                    return Ok(program);
                }
            }
        }
        let program = Arc::new(compile(call.types, def)?);
        // A void result has no output layout to resolve. Other pseudo-types
        // can depend on the actual call. Keep the same input and local type
        // checks for procedures as for scalar functions.
        let scalar = |ty: &SqlType| {
            ty.builtin().and_then(Oid::as_builtin).is_some_and(|oid| !oid.pseudo())
        };
        if cacheable
            && program.type_names.is_some()
            && (def.result.builtin() == Some(Oid::VOID) || scalar(def.result))
            && def.args.iter().all(scalar)
        {
            let mut programs = self.programs.lock().unwrap();
            programs.retain(|p| p.oid != call.oid || p.args.as_ref() != def.args);
            // Share the source budget across definitions. Active frames
            // hold their own references to displaced programs.
            let mut bytes = def.source.len() + programs.iter().map(|p| p.source.len()).sum::<usize>();
            while let Some(oldest) = programs.front() {
                if programs.len() < MAX_PROGRAMS && bytes <= MAX_SOURCE_BYTES {
                    break;
                }
                bytes -= oldest.source.len();
                programs.pop_front();
            }
            programs.push_back(Compiled {
                oid: call.oid,
                name: def.name.into(),
                source: def.source.into(),
                names: def.names.into(),
                args: def.args.into(),
                result: def.result.clone(),
                program: program.clone(),
            });
            if let Some(slot) = call.program {
                slot.remember(&program);
            }
        }
        Ok(program)
    }
}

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
    /// A projected expression can fail outside an interpreter frame. Recover its
    /// source location only for that diagnostic, using the language's own parser.
    fn return_context(&self, signature: &str, source: &[u8]) -> Option<String> {
        let program = syntax::parse(source).ok()?;
        let syntax::BlockStatement {
            offset, action: syntax::BlockAction::Return(_), ..
        } = program.body.last()? else { return None };
        let line = 1 + source.get(..*offset)?.iter().filter(|&&b| b == b'\n').count();
        Some(self.context(signature, line, "RETURN"))
    }

    fn context(&self, signature: &str, line: usize, label: &str) -> String {
        format!("PL/pgSQL function {signature} line {line} at {label}")
    }

    fn validate(&self, input: Validation<'_>) -> error::Result<()> {
        let (types, def, span, setting, notice, projection) = match input {
            Validation::Trigger(source) => {
                crate::syntax::parse(source).map_err(|_| {
                    Diagnostic::error(SqlState::SYNTAX_ERROR, "invalid PL/pgSQL trigger body")
                })?;
                return Ok(());
            }
            Validation::Function {
                types,
                definition,
                span,
                setting,
                notice,
                projection,
            } => (types, definition, span, setting, notice, projection),
        };
        if def.result.is_composite()
            && !def.returns_set
            && !def.args.iter().any(|ty| ty.oid().family().is_some())
        {
            if let Some(record) = crate::syntax::record_body(def.source) {
                *projection = Some(record.projection(types, &def)?);
                return Ok(());
            }
        }
        let program = compile(types, &def).map_err(|e| locate_body(e, def.source, span))?;
        program.check_shadows(setting, notice, def.source, span)?;
        *projection = program.stored_expression();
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
            Invocation::Function(ref call, set) => self.function(host, call, set).map(Returned::Value),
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
            let slot = fields
                .iter()
                .position(|(name, _)| name == &field)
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
        &self,
        host: &dyn Host,
        call: &Call<'_>,
        mut set: Option<Set<'_>>,
    ) -> error::Result<ScalarValue> {
        let program = self.program(call)?;
        let def = &call.definition;
        let resolver = call.types;
        let signature = call.signature;
        let outputs = def.outputs;
        let result = {
            let mut exec = Execution {
                host,
                frame: Frame::new(&program, resolver, def.args, call.arguments)?,
                signature,
            };
            exec.frame.routine_oid = call.oid;
            if def.returns_set {
                let context = set.as_mut().ok_or_else(sql_error::unsupported)?;
                exec.frame.set = Some(exec::SetResult::new(
                    context, resolver, def.result, outputs,
                )?);
            }
            exec.run()
        };
        match (result?, def.result.oid()) {
                _ if def.returns_set => Ok(ScalarValue::NULL),
                (_, Oid::VOID) => Ok(ScalarValue::binary(Default::default())),
                (Some(value), _) if def.result.is_domain() => value.into_domain(host, &def.result)
                    .and_then(|v| v.scalar()).map_err(|error| exec::annotate(host,error, |report| {
                        report.context = Some(format!("PL/pgSQL function {signature} while casting return value to function's return type"));
                    })),
                (Some(value), ty) if set.is_some() && (ty == Oid::RECORD || def.result.is_composite()) => {
                    let mut context = set.ok_or_else(sql_error::invalid_row)?;
                    exec::SetResult::new(&mut context, resolver, &def.result, outputs)?
                        .append_record(resolver, value, "returned record type does not match expected record type")
                        .map_err(|error| exec::annotate(host,error, |report| {
                            report.context = Some(format!("PL/pgSQL function {signature} while casting return value to function's return type"));
                        }))?;
                    Ok(ScalarValue::NULL)
                }
                (Some(value), ty) if set.is_some() => {
                    let mut context = set.ok_or_else(sql_error::invalid_row)?;
                    let scalar = value.assignment(host, ty)?.scalar()?;
                    exec::SetResult::new(&mut context, resolver, &def.result, outputs)?.append(vec![scalar])?;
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
        let purpose = if matches!(destination, Destination::Expression(_) | Destination::Subscript) {
            sql_spi::Purpose::Expression
        } else {
            sql_spi::Purpose::Query
        };
        let plan = locals.bind(self.host, |bind| self.host.prepare(source, bind, purpose))?;
        self.read_plan(source, destination, &*plan)
    }

    fn read_rows(
        &self,
        source: &[u8],
        destination: Destination<'_>,
        plan: &dyn sql_spi::Plan,
    ) -> error::Result<sql_spi::Output> {
        if matches!(destination, Destination::Subscript) {
            if let [column] = plan.columns() {
                read::check_subscript(self.host.types(), column.1.oid())?;
            }
        }
        let rows = plan.read(destination.demand())
            .map_err(|err| self.read_error(source, destination, plan.constant(), err))?;
        read::check_cardinality(destination, rows.processed)?;
        Ok(rows)
    }

    fn read_error(
        &self,
        source: &[u8],
        destination: Destination<'_>,
        constant: bool,
        err: error::Error,
    ) -> error::Error {
        let Destination::Expression(prefix) = destination else {
            return err;
        };
        if !constant {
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
    }

    fn read_plan(
        &self,
        source: &[u8],
        destination: Destination<'_>,
        plan: &dyn sql_spi::Plan,
    ) -> error::Result<QueryResult> {
        let rows = self.read_rows(source, destination, plan)?;
        let mut row = Datum::query_row(self.host.types(), plan.columns(), rows.first)?;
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
            parameterized: plan.parameterized(),
        })
    }
}
