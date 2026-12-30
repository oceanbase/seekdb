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

//! One call contract for bound SQL scalars and session implementations.

use crate::{ExecutionControl, FunctionContext, FunctionError, FunctionInfo};
use column_batch::{ColumnWriter, RowSet, Vector, VectorCache, VectorRef, MAX_ROWS};
use sql_types::postgres::routines::SessionFunction;
use values::ScalarValue;

/// Argument positions are independent. The source mapping identifies the
/// original row for diagnostics, including calls without arguments.
#[derive(Clone, Copy)]
pub struct FunctionInput<'a> {
    arguments: &'a [VectorRef<'a>],
    source: &'a RowSet,
    cache: &'a VectorCache,
    physical_len: usize,
}

impl<'a> FunctionInput<'a> {
    pub fn new(
        arguments: &'a [VectorRef<'a>],
        source: &'a RowSet,
        physical_len: usize,
        cache: &'a VectorCache,
    ) -> Result<Self, FunctionError> {
        if physical_len > MAX_ROWS
            || !source.is_valid(physical_len)
            || arguments
                .iter()
                .any(|argument| argument.len() != source.len(physical_len))
        {
            return Err(FunctionError::InvalidRow);
        }
        Ok(Self {
            arguments,
            source,
            cache,
            physical_len,
        })
    }

    pub fn cache(self) -> &'a VectorCache {
        self.cache
    }
    pub fn row_count(self) -> usize {
        self.source.len(self.physical_len)
    }
    pub fn arguments(self) -> &'a [VectorRef<'a>] {
        self.arguments
    }
    pub fn position(self, row: usize) -> Option<usize> {
        self.source.position(row, self.physical_len)
    }

    pub fn for_each_row(
        self,
        control: &dyn ExecutionControl,
        output: &mut ColumnWriter<'_>,
        mut body: impl FnMut(usize, &[ScalarValue]) -> Result<ScalarValue, FunctionError>,
    ) -> Result<(), FunctionError> {
        let mut slots: Vec<ScalarValue> = Vec::new();
        slots
            .try_reserve_exact(self.arguments.len())
            .map_err(|_| column_batch::BatchError::MemoryLimit)?;
        // Repeated references to a wide column must not materialize an
        // independent copy of its payload for every argument slot.
        let mut sources = Vec::new();
        sources
            .try_reserve_exact(self.arguments.len())
            .map_err(|_| column_batch::BatchError::MemoryLimit)?;
        let mut first = std::collections::HashMap::new();
        for (index, argument) in self.arguments.iter().enumerate() {
            if index.is_multiple_of(64) {
                control.check()?;
            }
            let prior = if let Some(key) = argument.source_key() {
                if self.arguments.len() <= 8 {
                    self.arguments[..index]
                        .iter()
                        .position(|prior| prior.source_key().as_ref() == Some(&key))
                } else {
                    first
                        .try_reserve(1)
                        .map_err(|_| column_batch::BatchError::MemoryLimit)?;
                    match first.entry(key) {
                        std::collections::hash_map::Entry::Occupied(entry) => Some(*entry.get()),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(index);
                            None
                        }
                    }
                }
            } else {
                None
            };
            sources.push(prior);
        }
        for row in 0..self.row_count() {
            control.check()?;
            for (argument, source) in self.arguments.iter().zip(&sources) {
                slots.push(match source {
                    Some(index) => slots[*index].clone(),
                    None => argument.read(row)?,
                });
            }
            let value = body(self.position(row).ok_or(FunctionError::InvalidRow)?, &slots)?;
            output.append(&value)?;
            slots.clear();
        }
        Ok(())
    }
}

pub trait ScalarFunction {
    fn execute(
        &self,
        context: &FunctionContext<'_>,
        input: FunctionInput<'_>,
        output: &mut ColumnWriter<'_>,
    ) -> Result<(), FunctionError>;
}

impl ScalarFunction for FunctionInfo {
    fn execute(
        &self,
        context: &FunctionContext<'_>,
        input: FunctionInput<'_>,
        output: &mut ColumnWriter<'_>,
    ) -> Result<(), FunctionError> {
        if self.description.argument_types.len() != input.arguments().len() {
            return Err(FunctionError::InvalidProgram);
        }
        input.for_each_row(context.control, output, |position, values| {
            self.invoke(
                values,
                &FunctionContext {
                    batch_row: Some((position, input.cache())),
                    ..*context
                },
            )
        })
    }
}

impl ScalarFunction for SessionFunction {
    fn execute(
        &self,
        context: &FunctionContext<'_>,
        input: FunctionInput<'_>,
        output: &mut ColumnWriter<'_>,
    ) -> Result<(), FunctionError> {
        if input.row_count() == 0 {
            return Ok(());
        }
        context.control.check()?;
        context
            .services
            .execute(*self, context.control, input, output)?;
        context.control.check()
    }
}

/// Row-oriented consumers, including stored CHECK expressions, use exactly
/// the same function entry as a projection. The caller can supply its worker
/// and original position even when the result itself is dense.
pub fn execute_one<'a>(
    function: &impl ScalarFunction,
    arguments: impl ExactSizeIterator<Item = &'a sql_types::SqlType>,
    values: &[ScalarValue],
    result: &sql_types::SqlType,
    context: &FunctionContext<'_>,
    batch_row: Option<(usize, &VectorCache)>,
) -> Result<ScalarValue, FunctionError> {
    if arguments.len() != values.len() {
        return Err(FunctionError::InvalidProgram);
    }
    let cache;
    let (position, storage) = match batch_row {
        Some((position, cache)) if position < MAX_ROWS => (position, cache),
        Some(_) => return Err(FunctionError::InvalidRow),
        None => {
            cache = context.services.column_cache();
            (0, &cache)
        }
    };
    let source = RowSet::Range(position..position + 1);
    let constants = values
        .iter()
        .cloned()
        .map(Vector::Constant)
        .collect::<Vec<_>>();
    let views = constants
        .iter()
        .zip(arguments)
        .map(|(constant, declaration)| VectorRef::new(constant, declaration, &RowSet::All, 1))
        .collect::<Result<Vec<_>, _>>()?;
    let input = FunctionInput::new(&views, &source, position + 1, storage)?;
    let mut output = ColumnWriter::for_rows(result, 1, RowSet::All, storage)?;
    function.execute(context, input, &mut output)?;
    Ok(output.seal()?.read(result, 0)?)
}
