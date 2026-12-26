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

//! Operator activations and storage interfaces for one statement.

mod retrieval;
pub use retrieval::{CandidateLookup, FulltextSource};

mod access;
mod projection;
mod groups;
mod query;
mod sort;
mod memory;
mod spill;
pub use memory::{MemoryBudget, MemoryLimit, Reservation};
pub use query::{execute, QueryBatches, RowBatch, QueryExecution, ResumableReader, OwnedScan, ScanRows};
pub use access::ScanBounds;

mod reader;
pub use reader::{
    BuildStats, CacheStats, MergeInputStats, NodeStats, PlanMetrics, ProbeStats, RecursiveStats, ScanOwner, SortStats,
    AnnReader, Cursor, FulltextReader, IndexReader, PartitionReader, PartitionedReader,
    ExecContext, ReadInterruption, ReadTypes, ScanReader, StatementReader,
};

mod gather;
mod parallel;
use gather::with_partitions;

use std::num::NonZeroUsize;

pub trait BatchSource {
    type Row;
    type Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, Self::Error>;
}

impl<S: BatchSource + ?Sized> BatchSource for &mut S {
    type Row = S::Row;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, Self::Error> {
        (**self).next_batch(max_rows)
    }
}

/// The storage callback advances until it produces one qualifying output or reaches EOF.
struct Scan<F>(F);

impl<F, R, E> BatchSource for Scan<F>
where
    F: FnMut() -> Result<Option<R>, E>,
{
    type Row = R;
    type Error = E;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<R>>, E> {
        let mut rows = Vec::new();
        while rows.len() < max_rows.get() {
            match self.0()? {
                Some(row) => rows.push(row),
                None => break,
            }
        }
        Ok((!rows.is_empty()).then_some(rows))
    }
}

mod merge_join;
mod full_hash;
pub use full_hash::IntChains;
mod nested_loop;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_stop_interrupts_the_next_expression_after_a_frontend_probe() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stopped = AtomicBool::new(false);
        let stop = |_| stopped.load(Ordering::Acquire);
        let frontend = ExecContext::default().with_frontend_probe(&|_| false);
        let worker = frontend.with_cancellation_probe(&stop);
        let shared = physical_expr::InterruptPoll::default();
        assert_eq!(frontend.check_with_poll(Some(&shared)), Ok(()));
        physical_expr::with_test_context(|eval| {
            let execution = worker.execution();
            let poll = worker.expression_poll();
            let eval = physical_expr::EvalContext {
                interrupt_poll: poll.as_ref(),
                ..eval.with_control(&execution)
            };
            assert_eq!(eval.check_iteration(0), Ok(()));
            stopped.store(true, Ordering::Release);
            assert_eq!(worker.check_with_poll(Some(&shared)), Err(ReadInterruption::Cancelled));
            assert_eq!(
                eval.check_iteration(0),
                Err(physical_expr::Error::Interrupted(ReadInterruption::Cancelled))
            );
        });
    }

    #[test]
    fn selective_limit_stops_after_the_last_qualifying_row() {
        use values::ScalarValue;
        let mut reads = 0i64;
        {
            let mut filtered = |max| query::collect_rows(max, |request| {
                let mut rows = Vec::new();
                for _ in 0..request.get() {
                    reads += 1;
                    if reads % 3 == 0 { rows.push(vec![ScalarValue::bigint(reads)]); }
                }
                Ok::<_, physical_expr::Error>(Some(rows))
            });
            let mut remaining = 2;
            for expected in [3, 6] {
                let rows = query::limited(&mut filtered, &mut remaining, NonZeroUsize::MIN).unwrap().unwrap();
                assert_eq!(rows, [vec![ScalarValue::bigint(expected)]]);
            }
            assert!(query::limited(&mut filtered, &mut remaining, NonZeroUsize::new(64).unwrap()).unwrap().is_none());
        }
        assert_eq!(reads, 6);
    }
}

mod write;
pub use write::{read_images, execute_insert, WriteState, ImageStats, StatementWriter, WriteBatch};
