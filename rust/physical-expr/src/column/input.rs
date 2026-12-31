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

//! A stored tuple, an argument list, and a selected chunk position each
//! supply a one-row column domain. A slot is fetched only on demand.

use super::*;
use crate::InputSlot;
use values::RowAccess;

// Fetch only requested slots. An owned value can carry a record or array
// descriptor that cannot be reconstructed from a byte view.
type BorrowedInput<'a> = dyn Fn(InputSlot, &SqlType) -> Result<ScalarValue, Error> + 'a;

pub(super) enum Source<'a> {
    Chunk(&'a DataChunk),
    Position(&'a DataChunk, usize),
    Values(&'a [ScalarValue]),
    Borrowed(&'a BorrowedInput<'a>),
    Columns(&'a dyn Fn(InputSlot) -> Result<Vector, Error>),
}

impl ExpressionWorkspace {
    fn bind<'a>(
        &'a self,
        mut evaluation: ColumnEvaluation<'a>,
    ) -> Result<ColumnEvaluation<'a>, Error> {
        if self.active.replace(true) {
            return Err(Error::InvalidProgram);
        }
        evaluation.workspace = Some(self);
        Ok(evaluation)
    }

    pub fn batch<'a>(
        &'a self,
        input: &'a DataChunk,
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
        cache: &VectorCache,
    ) -> Result<ColumnEvaluation<'a>, Error> {
        self.bind(ColumnEvaluation::new(
            Source::Chunk(input),
            parameters,
            context,
            cache.clone(),
        ))
    }

    pub fn position<'a>(
        &'a self,
        input: &'a DataChunk,
        position: usize,
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
        cache: &VectorCache,
    ) -> Result<ColumnEvaluation<'a>, Error> {
        if !input.rows().contains(position, input.physical_len()) {
            return Err(Error::InvalidRow);
        }
        self.bind(ColumnEvaluation::new(
            Source::Position(input, position),
            parameters,
            context,
            cache.clone(),
        ))
    }

    pub fn values<'a>(
        &'a self,
        inputs: &'a [ScalarValue],
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
    ) -> Result<ColumnEvaluation<'a>, Error> {
        self.bind(ColumnEvaluation::values(inputs, parameters, context))
    }

    pub fn borrowed<'a>(
        &'a self,
        input: &'a BorrowedInput<'a>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
    ) -> Result<ColumnEvaluation<'a>, Error> {
        self.bind(ColumnEvaluation::borrowed(input, parameters, context))
    }
}

impl<'a> ColumnEvaluation<'a> {
    fn new(
        input: Source<'a>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
        cache: VectorCache,
    ) -> Self {
        Self {
            input,
            parameters,
            context,
            cache,
            workspace: None,
            nested: false,
        }
    }

    pub fn values(
        inputs: &'a [ScalarValue],
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
    ) -> Self {
        Self::new(
            Source::Values(inputs),
            parameters,
            context,
            context.column_cache().clone(),
        )
    }

    pub fn borrowed(
        input: &'a BorrowedInput<'a>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
    ) -> Self {
        Self::new(
            Source::Borrowed(input),
            parameters,
            context,
            context.column_cache().clone(),
        )
    }

    /// A joined position may combine constants with single-row Arrow
    /// slices. Resolve only the slots read by the current expression.
    pub fn borrowed_columns(
        input: &'a dyn Fn(InputSlot) -> Result<Vector, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
    ) -> Self {
        Self::new(Source::Columns(input), parameters, context, context.column_cache().clone())
    }

    pub(super) fn length(&self) -> usize {
        match self.input {
            Source::Chunk(chunk) => chunk.physical_len(),
            _ => 1,
        }
    }

    pub(super) fn rows(&self) -> &RowSet {
        match self.input {
            Source::Chunk(chunk) => chunk.rows(),
            _ => &RowSet::All,
        }
    }

    /// The position reported by a function belongs to its original input,
    /// even when the current temporary columns have dense length one.
    pub(super) fn source_position(&self, position: usize) -> usize {
        match self.input {
            Source::Chunk(_) => position,
            Source::Position(_, original) => original,
            _ => self
                .context
                .functions
                .batch_row
                .map_or(position, |(original, _)| original),
        }
    }

    pub(super) fn at(&self, position: usize) -> EvalContext<'_> {
        self.context.at(self.source_position(position), &self.cache)
    }

    pub(super) fn single(&self, position: usize) -> Result<Self, Error> {
        let Source::Chunk(chunk) = self.input else {
            return Err(Error::InvalidRow);
        };
        if !chunk.rows().contains(position, chunk.physical_len()) {
            return Err(Error::InvalidRow);
        }
        Ok(Self {
            input: Source::Position(chunk, position),
            parameters: self.parameters,
            context: self.context,
            cache: self.cache.clone(),
            workspace: self.workspace,
            nested: true,
        })
    }

    pub(super) fn column(
        &self,
        slot: InputSlot,
        declaration: &'a SqlType,
    ) -> Result<Vector, Error> {
        match self.input {
            Source::Chunk(chunk) => chunk
                .columns()
                .get(slot.0)
                .cloned()
                .ok_or(Error::MissingInput),
            Source::Position(chunk, index) => {
                let column = chunk.columns().get(slot.0).ok_or(Error::MissingInput)?;
                let Vector::Array(array) = column else {
                    return Ok(column.clone());
                };
                // Slicing creates a new Arrow owner. Keep one per source
                // array so aliases still share a decoded argument. The
                // original owner lives until this position guard drops.
                let source = Arc::as_ptr(array).cast::<()>().addr();
                let workspace = self.workspace.ok_or(Error::InvalidProgram)?;
                Ok(workspace
                    .slices
                    .borrow_mut()
                    .entry(source)
                    .or_insert_with(|| column.slice(index, 1))
                    .clone())
            }
            Source::Values(values) => values
                .get(slot.0)
                .cloned()
                .map(Vector::Constant)
                .ok_or(Error::MissingInput),
            Source::Borrowed(read) => read(slot, declaration).map(Vector::Constant),
            Source::Columns(read) => read(slot),
        }
    }

    pub(super) fn only_position(&self) -> Result<usize, Error> {
        let mut selected = self.rows().iter(self.length());
        if selected.len() != 1 {
            return Err(Error::InvalidRow);
        }
        selected.next().ok_or(Error::InvalidRow)
    }

    /// Consume a singleton result at a value-oriented API boundary.
    pub fn value(&self, expr: &'a PhysicalExpr) -> Result<ScalarValue, Error> {
        let position = self.only_position()?;
        Ok(self.evaluate(expr)?.read(expr.result_type(), position)?)
    }

    pub fn output(&self, expr: &'a PhysicalExpr) -> Result<(usize, ScalarValue), Error> {
        let ResultTarget::OutputColumn(column) = expr.target() else {
            return Err(Error::InvalidProgram);
        };
        self.context.check_iteration(column)?;
        Ok((column, self.value(expr)?))
    }

    pub fn project(
        &self,
        expressions: impl Iterator<Item = &'a PhysicalExpr>,
        mut write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        for expression in expressions {
            let (column, value) = self.output(expression)?;
            write(column, value)?;
        }
        Ok(())
    }

    /// Only the first rejected predicate counts, including UNKNOWN.
    pub fn matches(
        &self,
        predicates: &'a [Arc<PhysicalExpr>],
        mut rejected: impl FnMut(usize),
    ) -> Result<bool, Error> {
        self.only_position()?;
        let rows = self.select(predicates, |index, count| {
            if count != 0 {
                rejected(index)
            }
        })?;
        Ok(rows.len(self.length()) == 1)
    }
}

pub fn matches_filter(
    filter: &[Arc<PhysicalExpr>],
    row: &(impl RowAccess + ?Sized),
    parameters: &[ScalarValue],
    context: EvalContext<'_>,
) -> Result<bool, Error> {
    ColumnEvaluation::borrowed(
        &|slot, declaration| Ok(row.owned_value(slot.0, declaration)?),
        parameters,
        context,
    )
    .matches(filter, |_| {})
}
