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

//! An operator that consumes its whole input can borrow the current row.
//! Operators that stop and resume keep the normal bounded pull protocol.

use super::{
    function_rows, instantiate, Context, Error, NonZeroUsize, Operator, ProjectionExt, Run,
    ScalarValue, StatementReader,
};
use crate::operator::projection::{project_into, project_item};

type Receive<'a, E> = dyn FnMut(&[ScalarValue]) -> Result<(), E> + 'a;

pub(in crate::operator) enum InputConsumer<'a, 'stream, E> {
    Batches(&'a mut Run<'stream, E>),
    Rows(&'a mut Receive<'stream, E>),
}

impl<E> InputConsumer<'_, '_, E> {
    /// Keep the original row order for a source with arbitrary effects.
    pub(in crate::operator) fn read_batches(
        self,
        open: impl FnOnce(&mut Run<'_, E>) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::Batches(run) => open(run),
            Self::Rows(consume) => open(&mut |source| {
                while let Some(rows) = source(NonZeroUsize::MIN)? {
                    for row in rows {
                        consume(&row)?;
                    }
                }
                Ok(())
            }),
        }
    }

    pub(super) fn read<R: StatementReader<Error = E>>(
        self,
        node: &Operator<R::Table, R::Index>,
        ctx: Context<'_, R>,
    ) -> Result<(), E> {
        // EXPLAIN ANALYZE must still observe each physical operator.
        if ctx.control.metrics.is_none() {
            if let Self::Rows(consume) = self {
                return projected_rows(node, ctx, consume);
            }
        }
        let Context {
            inputs,
            reader,
            control,
            eval,
            memory,
        } = ctx;
        self.read_batches(|run| instantiate(node, inputs, reader, control, eval, memory, run))
    }
}

fn projected_rows<R: StatementReader>(
    node: &Operator<R::Table, R::Index>,
    ctx: Context<'_, R>,
    consume: &mut Receive<'_, R::Error>,
) -> Result<(), R::Error> {
    let Operator::Projection { input, expressions } = node else {
        return rows(node, ctx, consume);
    };
    let eval = ctx.eval;
    let params = ctx.inputs.parameters;
    if let Some(width) = expressions.prefix_width() {
        return rows(input, ctx, |row| {
            consume(row.get(..width).ok_or(Error::InvalidRow)?)
        });
    }
    let workspace = expressions.workspace();
    // A consumer that finishes a scalar row synchronously can borrow
    // the result itself. Drop row-local expression state before calling it.
    if let physical_plan::Projection::Expressions { items, .. } = expressions {
        if let [item] = items.as_slice() {
            return rows(input, ctx, |row| {
                let value = project_item(
                    item, 0, |slot| row.get(slot).ok_or(Error::MissingInput),
                    params, &eval, &workspace.row(&eval)?,
                )?;
                consume(std::slice::from_ref(&value))
            });
        }
    }
    let mut output = Vec::new();
    rows(input, ctx, |row| {
        project_into(
            expressions,
            |slot| row.get(slot).ok_or(Error::MissingInput),
            params,
            &eval,
            &workspace,
            &mut output,
        )?;
        consume(&output)?;
        output.clear();
        Ok(())
    })
}

fn rows<R: StatementReader>(
    node: &Operator<R::Table, R::Index>,
    ctx: Context<'_, R>,
    mut consume: impl FnMut(&[ScalarValue]) -> Result<(), R::Error>,
) -> Result<(), R::Error> {
    let Context {
        inputs,
        reader,
        control,
        eval,
        memory,
    } = ctx;
    if let Operator::FunctionScan {
        function,
        ordinality,
        input: None,
    } = node
    {
        let mut charge = memory.reserve();
        let mut source =
            function_rows(function, *ordinality, inputs.parameters, eval, &mut charge)?;
        loop {
            control.check_with_poll(eval.interrupt_poll)?;
            let Some(row) = super::next_function_row(&mut source)? else {
                return Ok(());
            };
            consume(row.as_slice())?;
        }
    }
    InputConsumer::Rows(&mut consume)
        .read_batches(|run| instantiate(node, inputs, reader, control, eval, memory, run))
}
