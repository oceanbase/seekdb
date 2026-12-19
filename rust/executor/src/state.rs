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

//! A state owns one activation. Only the caller owns the output buffer.
use scalar::Error;
use std::cell::Cell;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};
use values::ScalarValue;

pub(crate) type OuterBindings<'a> = Option<&'a [ScalarValue]>;
type Row = Vec<ScalarValue>;

/// Demand does not imply capacity. A point miss needs no row allocation.
pub struct RowBatch {
    rows: Vec<Row>,
    count: usize,
    required_rows: NonZeroUsize,
}

impl RowBatch {
    pub fn new(required_rows: NonZeroUsize) -> Self {
        Self {
            rows: Vec::new(),
            count: 0,
            required_rows,
        }
    }

    pub fn required_rows(&self) -> NonZeroUsize {
        self.required_rows
    }
    pub fn set_required_rows(&mut self, demand: NonZeroUsize) {
        self.required_rows = demand;
    }
    pub fn rows(&self) -> &[Row] {
        &self.rows[..self.count]
    }
    pub fn len(&self) -> usize {
        self.count
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    pub fn take_rows(&mut self) -> Vec<Row> {
        self.rows.truncate(self.count);
        self.count = 0;
        std::mem::take(&mut self.rows)
    }
    pub(crate) fn rows_mut(&mut self) -> &mut [Row] {
        &mut self.rows[..self.count]
    }
    pub(crate) fn push(&mut self, row: Row) {
        if self.rows.len() == self.count {
            self.rows.push(row);
        } else {
            self.rows[self.count] = row;
        }
        self.count += 1;
    }
    pub(crate) fn write_row(
        &mut self,
        write: impl FnOnce(&mut Row) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.count == self.rows.len() {
            self.rows.push(Row::new());
        }
        let row = &mut self.rows[self.count];
        row.clear();
        if let Err(error) = write(row) {
            row.clear();
            return Err(error);
        }
        self.count += 1;
        Ok(())
    }
    pub(crate) fn truncate(&mut self, len: usize) {
        if len < self.count {
            for row in &mut self.rows[len..self.count] {
                row.clear();
            }
            self.count = len;
        }
    }
    pub(crate) fn clear(&mut self) {
        self.truncate(0);
    }
    pub(crate) fn replace_rows(&mut self, rows: Vec<Row>) {
        self.count = rows.len();
        self.rows = rows;
    }
    pub(crate) fn append(&mut self, from: &mut Self) {
        for row in from.rows_mut() {
            self.push(std::mem::take(row));
        }
        from.count = 0;
    }
}

/// The state wrapper handles open, failure, EOF and close uniformly. A child
/// borrows the current outer row for this call only, including after rescan.
pub(crate) trait OperatorState<E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E>;
    fn rescan(&mut self) -> Result<(), E>;

    /// Only the current outer row changes. An independent inner relation
    /// may keep its materialized rows until the parent join is reset.
    fn rebind(&mut self) -> Result<(), E> {
        self.rescan()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Dormant,
    Ready,
    Rebinding,
    Running,
    Exhausted,
    Failed,
    Closed,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperatorStatistics {
    /// Pre-order position in this activation tree. A child's output row
    /// count is its parent's input count on that edge.
    pub node_id: usize,
    pub parent_id: Option<usize>,
    pub operator: &'static str,
    pub pulls: u64,
    pub exhausted: u64,
    pub filtered: u64,
    pub null_extended: u64,
    /// Time spent inside this node, including calls into children.
    pub inclusive_time: Duration,
    pub first_batch_time: Option<Duration>,
    pub opens: u64,
    pub batches: u64,
    pub rows: u64,
    pub rescans: u64,
    pub failures: u64,
    pub early_closes: u64,
}

/// Empty when instrumentation is disabled. No clock is read on that path.
#[derive(Clone, Copy, Default)]
pub(crate) struct Counters<'a>(pub Option<&'a Cell<OperatorStatistics>>);

impl Counters<'_> {
    pub fn record(self, update: impl FnOnce(&mut OperatorStatistics)) {
        if let Some(cell) = self.0 {
            let mut stats = cell.get();
            update(&mut stats);
            cell.set(stats);
        }
    }

    fn start(self) -> Option<Instant> {
        self.0.map(|_| Instant::now())
    }

    fn finish(self, start: Option<Instant>) {
        if let Some(start) = start {
            self.record(|stats| stats.inclusive_time += start.elapsed());
        }
    }
}

pub(crate) struct State<'execution, E> {
    operator: Option<Box<dyn OperatorState<E> + 'execution>>,
    phase: Phase,
    statistics: Counters<'execution>,
}

impl<'execution, E: From<Error>> State<'execution, E> {
    pub(crate) fn new(operator: impl OperatorState<E> + 'execution) -> Self {
        Self {
            operator: Some(Box::new(operator)),
            phase: Phase::Dormant,
            statistics: Counters::default(),
        }
    }

    pub(crate) fn track(mut self, counters: Counters<'execution>) -> Self {
        self.statistics = counters;
        self
    }

    pub(crate) fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        output.clear();
        let start = self.statistics.start();
        self.statistics.record(|stats| stats.pulls += 1);
        match self.phase {
            Phase::Dormant => {
                self.phase = Phase::Running;
                self.statistics.record(|stats| stats.opens += 1);
            }
            Phase::Ready | Phase::Rebinding => {
                self.phase = Phase::Running;
                self.statistics.record(|stats| stats.rescans += 1);
            }
            Phase::Running => (),
            Phase::Exhausted => return Ok(()),
            Phase::Failed | Phase::Closed => return Err(Error::InvalidProgram.into()),
        }
        let demand = output.required_rows();
        let result = self.operator.as_mut().unwrap().next_batch(output, outer);
        self.statistics.finish(start);
        output.set_required_rows(demand);
        if let Err(error) = result {
            output.clear();
            return self.fail(error);
        }
        if output.len() > demand.get() {
            output.clear();
            return self.fail(Error::InvalidRow.into());
        }
        if output.is_empty() {
            self.phase = Phase::Exhausted;
            self.statistics.record(|stats| stats.exhausted += 1);
        } else {
            self.statistics.record(|stats| {
                stats.first_batch_time.get_or_insert(stats.inclusive_time);
                stats.batches += 1;
                stats.rows += output.len() as u64;
            });
        }
        Ok(())
    }

    pub(crate) fn rescan(&mut self) -> Result<(), E> {
        self.reset(Phase::Ready)
    }

    pub(crate) fn rebind(&mut self) -> Result<(), E> {
        self.reset(Phase::Rebinding)
    }

    fn reset(&mut self, next: Phase) -> Result<(), E> {
        match self.phase {
            Phase::Rebinding if next == Phase::Rebinding => return Ok(()),
            Phase::Dormant | Phase::Ready => return Ok(()),
            Phase::Closed | Phase::Failed => return Err(Error::InvalidProgram.into()),
            Phase::Running | Phase::Exhausted | Phase::Rebinding => (),
        }
        // Reset may be requested by LIMIT or EXISTS before the next outer
        // binding exists. Count a new round only when it is actually pulled.
        if self.phase == Phase::Running {
            self.statistics.record(|stats| stats.early_closes += 1);
        }
        let start = self.statistics.start();
        let operator = self.operator.as_mut().unwrap();
        let result = if next == Phase::Rebinding {
            operator.rebind()
        } else {
            operator.rescan()
        };
        self.statistics.finish(start);
        if let Err(error) = result {
            return self.fail(error);
        }
        self.phase = next;
        Ok(())
    }

    fn fail(&mut self, error: E) -> Result<(), E> {
        self.statistics.record(|stats| stats.failures += 1);
        self.phase = Phase::Failed;
        self.operator = None;
        Err(error)
    }
}

impl<E> State<'_, E> {
    pub(crate) fn close(&mut self) {
        if self.phase == Phase::Running {
            self.statistics.record(|stats| stats.early_closes += 1);
        }
        self.phase = Phase::Closed;
        if self.operator.is_some() {
            let start = self.statistics.start();
            self.operator = None;
            self.statistics.finish(start);
        }
    }
}

impl<E> Drop for State<'_, E> {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingOperator;

    impl OperatorState<Error> for FailingOperator {
        fn next_batch(&mut self, output: &mut RowBatch, _: OuterBindings<'_>) -> Result<(), Error> {
            output.set_required_rows(NonZeroUsize::MIN);
            output.push(vec![ScalarValue::integer(1)]);
            Err(Error::MissingInput)
        }
        fn rescan(&mut self) -> Result<(), Error> {
            panic!("failed operators must never be rescanned")
        }
    }

    #[test]
    fn failure_discards_partial_output_and_closes_once() {
        let statistics = Cell::new(OperatorStatistics::default());
        let mut state = State::new(FailingOperator).track(Counters(Some(&statistics)));
        let demand = NonZeroUsize::new(2048).unwrap();
        let mut output = RowBatch::new(demand);
        assert_eq!(output.rows.capacity(), 0);
        assert_eq!(state.next_batch(&mut output, None), Err(Error::MissingInput));
        assert!(output.is_empty());
        assert_eq!(output.required_rows(), demand);
        assert_eq!(state.rescan(), Err(Error::InvalidProgram));
        assert_eq!(state.next_batch(&mut output, None), Err(Error::InvalidProgram));
        state.close();
        state.close();
        assert_eq!(state.rescan(), Err(Error::InvalidProgram));
        let counts = statistics.get();
        assert_eq!((counts.opens, counts.pulls, counts.failures), (1, 2, 1));
        assert_eq!((counts.rows, counts.batches, counts.early_closes), (0, 0, 0));
        assert_eq!(counts.first_batch_time, None);
    }
}
