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

use super::{Calls, Oid, ScalarValue, Session};
use column_batch::{ColumnWriter, Content};
use sql_function::{ExecutionControl, ExecutionInterruption, FunctionError, FunctionInput};
use sql_types::{postgres::routines::Volatility, SqlType};
use std::sync::Arc;
use wasm_runtime::{
    BatchExecution, BatchInput, BatchOutput, ColumnType, FixedValue, HostResult, InputValue,
    Output, OutputBuffer, Runtime,
};

pub(super) struct BoundExecution {
    routine: catalog::BlockFunction,
    execution: Execution,
}

impl BoundExecution {
    pub(super) fn revalidate(&self, calls: &Calls<'_>) -> error::Result<()> {
        let bound = &self.routine;
        // Resolve through the current portal access to repeat the EXECUTE
        // check, then validate the package without replacing guest state.
        let current = calls.access.resolver()?.block_function(bound.oid)?;
        if current.definition != bound.definition
            || current.source != bound.source
            || current.role != bound.role
            || current.definer != bound.definer
            || current.config != bound.config
        {
            return Err(failure("function changed during execution"));
        }
        checked_module(&current.definition.body)?;
        Ok(())
    }
}

fn checked_module(body: &query::FunctionBody) -> error::Result<Vec<u8>> {
    let query::FunctionBody::Wasm {
        library, digest, ..
    } = body
    else {
        return Err(sql_error::invalid_row());
    };
    let bytes = read_module(library)?;
    if Runtime::digest(&bytes) != *digest {
        return Err(failure("component changed since registration"));
    }
    Ok(bytes)
}

enum Execution {
    Component(wasm_runtime::Execution),
    Core {
        execution: Box<BatchExecution<GuestContent>>,
        arguments: Vec<ColumnType>,
    },
}

fn failure(reason: impl std::fmt::Display) -> error::Error {
    sql_error::Diagnostic::error(
        sql_error::SqlState::EXTERNAL_ROUTINE_EXCEPTION,
        format!("WASM: {reason}"),
    )
    .into()
}

fn read_module(path: &str) -> error::Result<Vec<u8>> {
    let name = path.strip_prefix("$libdir/").ok_or_else(|| {
        sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            "expected $libdir/module".to_owned(),
        )
    })?;
    crate::extensions::read_package_file(name, &format!("{name}.wasm"), 8 << 20)
}

fn column(oid: Oid) -> error::Result<ColumnType> {
    match oid {
        Oid::FLOAT8 => Ok(ColumnType::Float8),
        Oid::BOOL => Ok(ColumnType::Bool),
        Oid::VARCHAR => Ok(ColumnType::Varchar),
        Oid::TEXT => Ok(ColumnType::Text),
        Oid::BYTEA => Ok(ColumnType::Bytea),
        _ => Err(sql_error::unsupported()),
    }
}

fn bind(
    runtime: &Runtime,
    bytes: &[u8],
    export: &str,
    args: &[SqlType],
    result: Oid,
    pure: bool,
) -> error::Result<Execution> {
    if !Runtime::is_batch_module(bytes) {
        if !matches!(result, Oid::FLOAT8 | Oid::BOOL)
            || args.iter().any(|arg| arg.oid() != Oid::FLOAT8)
        {
            return Err(sql_error::unsupported());
        }
        return Ok(Execution::Component(
            runtime
                .bind(bytes, export, args.len(), result == Oid::BOOL)
                .map_err(failure)?,
        ));
    }
    let arguments = args
        .iter()
        .map(|arg| column(arg.oid()))
        .collect::<error::Result<Vec<_>>>()?;
    let execution = runtime
        .bind_batch(bytes, export, &arguments, column(result)?, pure)
        .map_err(failure)?;
    Ok(Execution::Core {
        execution: Box::new(execution),
        arguments,
    })
}

impl Session {
    pub(in crate::session) fn bind_wasm(
        &self,
        module: &str,
        export: &str,
        args: &[SqlType],
        result: Oid,
    ) -> error::Result<query::FunctionBody> {
        let bytes = read_module(module)?;
        let execution = bind(&self.instance.wasm, &bytes, export, args, result, false)?;
        let independent =
            matches!(execution, Execution::Core { execution, .. } if execution.independent());
        Ok(query::FunctionBody::Wasm {
            independent,
            library: module.to_owned(),
            digest: Runtime::digest(&bytes),
            result,
        })
    }
}

struct Inputs<'a> {
    arguments: &'a [ColumnType],
    input: FunctionInput<'a>,
    control: &'a dyn ExecutionControl,
}

impl BatchInput for Inputs<'_> {
    fn rows(&self) -> usize {
        self.input.row_count()
    }
    fn arity(&self) -> usize {
        self.input.arguments().len()
    }
    fn position(&self, row: usize) -> usize {
        self.input.position(row).expect("validated batch position")
    }
    fn check(&self) -> HostResult<()> {
        Ok(self.control.check()?)
    }

    fn value(&self, row: usize, argument: usize) -> HostResult<InputValue<'_>> {
        let vector = self.input.arguments()[argument];
        let value = match self.arguments[argument] {
            ColumnType::Float8 => {
                let number = match vector.doubles() {
                    Some(values) => values[row],
                    None => vector
                        .read(row)
                        .map_err(FunctionError::from)?
                        .as_float()
                        .map_err(FunctionError::from)?
                        .ok_or(FunctionError::InvalidRow)?,
                };
                InputValue::Float8(number)
            }
            ColumnType::Text | ColumnType::Varchar | ColumnType::Bytea => {
                let bytes = vector
                    .bytes(row)
                    .map_err(FunctionError::from)?
                    .ok_or(FunctionError::InvalidRow)?;
                if self.arguments[argument] != ColumnType::Bytea {
                    let collation = vector
                        .sql_type()
                        .base_type()
                        .text_collation()
                        .ok_or(FunctionError::TypeMismatch)?;
                    // The only registered SQL character set today uses the ABI
                    // encoding. Keep this match exhaustive for new character sets.
                    match collation.charset() {
                        charset::CharacterSet::Utf8mb4 => {}
                    }
                }
                InputValue::Bytes(bytes)
            }
            ColumnType::Bool => return Err(FunctionError::TypeMismatch.into()),
        };
        Ok(value)
    }
}

pub(super) struct GuestContent(Content);
impl OutputBuffer for GuestContent {
    fn append(&mut self, bytes: &[u8]) -> HostResult<()> {
        Ok(self.0.append(bytes).map_err(FunctionError::from)?)
    }
}

struct Destination<'a, 'column>(&'a mut ColumnWriter<'column>);

impl BatchOutput<GuestContent> for Destination<'_, '_> {
    fn append(&mut self, value: Option<FixedValue>) -> HostResult<()> {
        let value = match value {
            None => ScalarValue::NULL,
            Some(FixedValue::Float8(value)) => ScalarValue::double(value),
            Some(FixedValue::Bool(value)) => ScalarValue::boolean(value),
        };
        Ok(self.0.append(&value).map_err(FunctionError::from)?)
    }

    fn begin_bytes(&mut self) -> HostResult<GuestContent> {
        Ok(GuestContent(
            self.0.take_content().map_err(FunctionError::from)?,
        ))
    }

    fn commit_bytes(
        &mut self,
        buffer: GuestContent,
        lengths: &mut dyn Iterator<Item = Option<usize>>,
    ) -> HostResult<()> {
        self.0
            .commit_content(buffer.0, lengths)
            .map_err(|error| match error {
                column_batch::BatchError::Value(values::Error::TypeMismatch) => {
                    FunctionError::Function(Box::new(sql_error::Diagnostic::error(
                        sql_error::SqlState::EXTERNAL_ROUTINE_EXCEPTION,
                        "WASM: invalid byte result",
                    )))
                }
                _ => error.into(),
            })?;
        Ok(())
    }
}

impl Calls<'_> {
    pub(super) fn execute_wasm(
        &self,
        oid: Oid,
        control: &dyn ExecutionControl,
        input: FunctionInput<'_>,
        output: &mut ColumnWriter<'_>,
    ) -> error::Result<()> {
        if input.row_count() == 0 {
            return Ok(());
        }
        use std::collections::btree_map::Entry;
        let mut executions = self.wasm.borrow_mut();
        let execution = match executions.entry(oid) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let routine = self.access.resolver()?.block_function(oid)?;
                let def = &routine.definition;
                let query::FunctionBody::Wasm {
                    result,
                    independent,
                    ..
                } = &def.body
                else {
                    return Err(sql_error::invalid_row());
                };
                let bytes = checked_module(&def.body)?;
                let execution = bind(
                    &self.session.instance.wasm,
                    &bytes,
                    &routine.source,
                    &def.args,
                    *result,
                    *independent && def.volatility == Volatility::Immutable,
                )?;
                entry.insert(BoundExecution { routine, execution })
            }
        };
        match &mut execution.execution {
            Execution::Component(execution) => {
                for row in 0..input.row_count() {
                    control.check().map_err(physical_expr::Error::from)?;
                    let result = execution.invoke(
                        input
                            .arguments()
                            .iter()
                            .map(|argument| argument.read(row).ok()?.as_float().ok().flatten()),
                    );
                    control.check().map_err(physical_expr::Error::from)?;
                    let value = match result.map_err(failure)? {
                        Output::Double(value) => ScalarValue::double(value),
                        Output::Boolean(value) => ScalarValue::boolean(value),
                    };
                    output.append(&value).map_err(physical_expr::Error::from)?;
                }
            }
            Execution::Core {
                execution,
                arguments,
            } => {
                let source = Inputs {
                    arguments,
                    input,
                    control,
                };
                let probe = self.session.cancellation_probe();
                let deadline = control.deadline();
                let interrupt = Arc::new(move || {
                    let now = std::time::Instant::now();
                    if deadline.is_some_and(|limit| now >= limit) || probe(now) {
                        return Err(
                            FunctionError::Interrupted(ExecutionInterruption::Cancelled).into()
                        );
                    }
                    Ok(())
                });
                execution
                    .invoke(&source, &mut Destination(output), interrupt)
                    .map_err(|error| {
                        if let Some(cause) = error.downcast_ref::<FunctionError>() {
                            error::Error::from(physical_expr::Error::from(cause.clone()))
                        } else {
                            failure(format_args!("{error:#}"))
                        }
                    })?;
            }
        }
        Ok(())
    }
}
