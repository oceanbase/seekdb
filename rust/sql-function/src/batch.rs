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
use sql_types::{postgres::routines::SessionFunction, SqlType};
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

    pub(super) fn argument_sources(
        self,
        control: &dyn ExecutionControl,
    ) -> Result<Vec<Option<usize>>, FunctionError> {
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
        Ok(sources)
    }

    fn read_into(
        self,
        row: usize,
        sources: &[Option<usize>],
        slots: &mut Vec<ScalarValue>,
    ) -> Result<(), FunctionError> {
        slots.clear();
        slots
            .try_reserve_exact(self.arguments.len())
            .map_err(|_| column_batch::BatchError::MemoryLimit)?;
        for (argument, source) in self.arguments.iter().zip(sources) {
            slots.push(match source {
                Some(index) => slots[*index].clone(),
                None => argument.read(row)?,
            });
        }
        Ok(())
    }

    /// Materialize parameters retained by an SQL body or set iterator,
    /// sharing repeated inputs just as the built-in function kernels do.
    pub fn read(
        self,
        row: usize,
        control: &dyn ExecutionControl,
    ) -> Result<Vec<ScalarValue>, FunctionError> {
        if row >= self.row_count() {
            return Err(FunctionError::InvalidRow);
        }
        let mut slots = Vec::new();
        self.read_into(row, &self.argument_sources(control)?, &mut slots)?;
        Ok(slots)
    }

    pub fn for_each_row(
        self,
        control: &dyn ExecutionControl,
        output: &mut ColumnWriter<'_>,
        mut body: impl FnMut(usize, &[ScalarValue]) -> Result<ScalarValue, FunctionError>,
    ) -> Result<(), FunctionError> {
        let sources = self.argument_sources(control)?;
        let mut slots = Vec::new();
        self.map_rows(control, output, |row, position| {
            self.read_into(row, &sources, &mut slots)?;
            body(position, &slots)
        })
    }

    /// The ordinal addresses each argument through its own selection. The
    /// original position is for diagnostics and can differ even on one row.
    pub(super) fn map_rows(
        self,
        control: &dyn ExecutionControl,
        output: &mut ColumnWriter<'_>,
        mut body: impl FnMut(usize, usize) -> Result<ScalarValue, FunctionError>,
    ) -> Result<(), FunctionError> {
        for row in 0..self.row_count() {
            control.check()?;
            let position = self.position(row).ok_or(FunctionError::InvalidRow)?;
            output.append(&body(row, position)?)?;
        }
        Ok(())
    }
}

/// Run a prepared scalar over the selected input. All argument expressions
/// have finished before strictness removes positions containing SQL NULL.
/// A dense singleton can retain its original source index for diagnostics.
pub fn execute<'a>(
    function: &dyn ScalarFunction,
    context: &FunctionContext<'_>,
    arguments: impl IntoIterator<Item = (&'a Vector, &'a SqlType)> + Clone,
    result: &SqlType,
    rows: &RowSet,
    physical_len: usize,
    cache: &VectorCache,
) -> Result<Vector, FunctionError> {
    context.control.check()?;
    if !rows.is_valid(physical_len) {
        return Err(FunctionError::InvalidRow);
    }
    let selected = if function.strict() {
        rows.filter(physical_len, cache, |position| {
            for (argument, _) in arguments.clone() {
                if argument.is_null(position)? {
                    return Ok::<_, FunctionError>(false);
                }
            }
            Ok(true)
        })?
    } else {
        rows.clone()
    };
    if selected.len(physical_len) == 0 {
        return Ok(Vector::Constant(ScalarValue::NULL));
    }
    let views = arguments
        .into_iter()
        .map(|(column, declaration)| VectorRef::new(column, declaration, &selected, physical_len))
        .collect::<Result<Vec<_>, _>>()?;
    let original;
    let input = match context.batch_row {
        Some((position, _)) => {
            if physical_len != 1 || position >= MAX_ROWS {
                return Err(FunctionError::InvalidRow);
            }
            original = RowSet::Range(position..position + 1);
            FunctionInput::new(&views, &original, position + 1, cache)?
        }
        None => FunctionInput::new(&views, &selected, physical_len, cache)?,
    };
    let mut output = ColumnWriter::for_rows(result, physical_len, selected.clone(), cache)?;
    function.execute(context, input, &mut output)?;
    Ok(output.seal()?)
}

pub trait ScalarFunction {
    fn strict(&self) -> bool;

    fn execute(
        &self,
        context: &FunctionContext<'_>,
        input: FunctionInput<'_>,
        output: &mut ColumnWriter<'_>,
    ) -> Result<(), FunctionError>;
}

impl ScalarFunction for FunctionInfo {
    fn strict(&self) -> bool {
        self.is_strict()
    }

    fn execute(
        &self,
        context: &FunctionContext<'_>,
        input: FunctionInput<'_>,
        output: &mut ColumnWriter<'_>,
    ) -> Result<(), FunctionError> {
        if self.description.argument_types.len() != input.arguments().len() {
            return Err(FunctionError::InvalidProgram);
        }
        (self.entry)(self, context, input, output)
    }
}

impl ScalarFunction for SessionFunction {
    fn strict(&self) -> bool {
        SessionFunction::strict(*self)
    }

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
            .execute(*self, context, input, output)?;
        context.control.check()
    }
}
