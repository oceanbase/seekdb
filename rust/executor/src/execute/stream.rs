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

use super::*;
use scalar::{ExpressionGroup, ExpressionWorkspace};

pub(super) struct LimitState<'a, E> {
    pub input: State<'a, E>,
    pub count: u64,
    pub offset: u64,
    pub remaining: u64,
    pub skip: u64,
}

impl<E: From<Error>> OperatorState<E> for LimitState<'_, E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        let limit = output.required_rows();
        let demand =
            |rows| limit.min(NonZeroUsize::new(usize::try_from(rows).unwrap_or(usize::MAX)).unwrap());
        while self.skip != 0 {
            output.set_required_rows(demand(self.skip));
            self.input.next_batch(output, outer)?;
            if output.is_empty() {
                return Ok(());
            }
            self.skip -= output.len() as u64;
        }
        output.clear();
        if self.remaining != 0 {
            output.set_required_rows(demand(self.remaining));
            self.input.next_batch(output, outer)?;
            self.remaining -= output.len() as u64;
            if self.remaining == 0 {
                // Release any retained sort tail, cursor or worker before
                // another append arm starts spending the statement budget.
                self.input.rescan()?;
            }
        }
        Ok(())
    }

    fn rescan(&mut self) -> Result<(), E> {
        self.remaining = self.count;
        self.skip = self.offset;
        self.input.rescan()
    }
}

pub(super) struct ValuesState<'a> {
    pub rows: Option<&'a [ExpressionGroup]>,
    pub workspace: ExpressionWorkspace,
    pub position: usize,
    pub evaluation: Evaluation<'a>,
}

impl<E: From<Error>> OperatorState<E> for ValuesState<'_> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        let Some(rows) = self.rows else {
            if self.position == 0 {
                self.position = 1;
                output.push(Vec::new());
            }
            return Ok(());
        };
        let context = self.evaluation.bind(outer);
        for group in rows[self.position..].iter().take(output.required_rows().get()) {
            context.check_iteration(self.position)?;
            output.push(group.evaluate_values(self.evaluation.parameters, context, &self.workspace)?);
            self.position += 1;
        }
        Ok(())
    }
    fn rescan(&mut self) -> Result<(), E> {
        self.position = 0;
        Ok(())
    }
}

pub(super) struct FunctionScanState<'a> {
    pub function: &'a scalar::PhysicalExpr,
    pub ordinality: bool,
    pub evaluation: Evaluation<'a>,
    pub rows: Option<Box<dyn Iterator<Item = Vec<ScalarValue>>>>,
}

impl<E: From<Error>> OperatorState<E> for FunctionScanState<'_> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        let eval = self.evaluation.bind(outer);
        if self.rows.is_none() {
            self.rows = Some(function_rows(
                self.function,
                self.ordinality,
                self.evaluation.parameters,
                eval,
            )?);
        }
        for row in self.rows.as_mut().unwrap().take(output.required_rows().get()) {
            eval.check_iteration(output.len())?;
            output.push(row);
        }
        Ok(())
    }
    fn rescan(&mut self) -> Result<(), E> {
        self.rows = None;
        Ok(())
    }
}

pub(super) struct PrefixState<'a, E> {
    pub input: State<'a, E>,
    pub width: usize,
}

impl<E: From<Error>> OperatorState<E> for PrefixState<'_, E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        self.input.next_batch(output, outer)?;
        for row in output.rows_mut() {
            if row.len() < self.width {
                return Err(Error::InvalidRow.into());
            }
            row.truncate(self.width);
        }
        Ok(())
    }

    fn rescan(&mut self) -> Result<(), E> {
        self.input.rescan()
    }
}

pub(super) struct ProjectionState<'a, E> {
    pub input: State<'a, E>,
    pub pending: RowBatch,
    pub project: Project<'a>,
    pub evaluation: Evaluation<'a>,
}

impl<E: From<Error>> OperatorState<E> for ProjectionState<'_, E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        self.pending.set_required_rows(output.required_rows());
        self.input.next_batch(&mut self.pending, outer)?;
        let eval = self.evaluation.bind(outer);
        for (index, row) in self.pending.rows().iter().enumerate() {
            eval.check_iteration(index)?;
            output.write_row(|target| {
                self.project
                    .project_into(row, self.evaluation.parameters, eval, target)
            })?;
        }
        self.pending.clear();
        Ok(())
    }
    fn rescan(&mut self) -> Result<(), E> {
        self.pending.clear();
        self.input.rescan()
    }
}

pub(super) struct FilterState<'a, E> {
    pub counters: Counters<'a>,
    pub input: State<'a, E>,
    pub pending: RowBatch,
    pub predicates: &'a ExpressionGroup,
    pub workspace: ExpressionWorkspace,
    pub evaluation: Evaluation<'a>,
}

impl<E: From<Error>> OperatorState<E> for FilterState<'_, E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        let eval = self.evaluation.bind(outer);
        // The consumer may have tightened demand for LIMIT. After rejecting a
        // candidate, only ask for the missing rows, never a full new batch.
        while let Some(demand) = NonZeroUsize::new(output.required_rows().get() - output.len()) {
            self.pending.set_required_rows(demand);
            self.input.next_batch(&mut self.pending, outer)?;
            if self.pending.is_empty() {
                break;
            }
            for (index, row) in self.pending.rows_mut().iter_mut().enumerate() {
                eval.check_iteration(index)?;
                if self
                    .predicates
                    .matches(row, self.evaluation.parameters, eval, &self.workspace)?
                {
                    output.push(std::mem::take(row));
                } else {
                    self.counters.record(|stats| stats.filtered += 1);
                }
            }
            self.pending.clear();
        }
        Ok(())
    }
    fn rescan(&mut self) -> Result<(), E> {
        self.pending.clear();
        self.input.rescan()
    }
}

pub(super) struct BindOuterState<'a, E>(pub State<'a, E>);
impl<E: From<Error>> OperatorState<E> for BindOuterState<'_, E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        let parent = outer.ok_or(Error::MissingInput)?;
        self.0.next_batch(output, outer)?;
        for row in output.rows_mut() {
            *row = [parent, row.as_slice()].concat();
        }
        Ok(())
    }
    fn rescan(&mut self) -> Result<(), E> {
        self.0.rescan()
    }
}

pub(super) struct AppendState<'a, E> {
    pub inputs: Vec<State<'a, E>>,
    pub current: usize,
}
impl<E: From<Error>> OperatorState<E> for AppendState<'_, E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        while let Some(child) = self.inputs.get_mut(self.current) {
            child.next_batch(output, outer)?;
            if !output.is_empty() {
                break;
            }
            child.rescan()?;
            self.current += 1;
        }
        Ok(())
    }
    fn rescan(&mut self) -> Result<(), E> {
        for child in self.inputs.iter_mut().take(self.current + 1) {
            child.rescan()?;
        }
        self.current = 0;
        Ok(())
    }
}

pub(super) struct ScalarSubqueryState<'a, E> {
    pub input: State<'a, E>,
    pub result_type: &'a sql_types::SqlType,
    pub delivered: bool,
}
impl<E: From<Error>> OperatorState<E> for ScalarSubqueryState<'_, E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        if self.delivered {
            return Ok(());
        }
        self.delivered = true;
        output.set_required_rows(NonZeroUsize::MIN);
        self.input.next_batch(output, outer)?;
        if output.is_empty() {
            output.push(vec![ScalarValue::NULL]);
            return Ok(());
        }
        if output.rows()[0].len() != 1 {
            return Err(Error::InvalidRow.into());
        }
        let mut second = RowBatch::new(NonZeroUsize::MIN);
        self.input.next_batch(&mut second, outer)?;
        if !second.is_empty() {
            return Err(Error::SubqueryCardinality.into());
        }
        output.rows()[0][0]
            .validate_type(self.result_type)
            .map_err(Error::from)?;
        Ok(())
    }
    fn rescan(&mut self) -> Result<(), E> {
        self.delivered = false;
        self.input.rescan()
    }
}
