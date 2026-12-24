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

/// The executor consumes the operator tree selected by the optimizer.
pub mod plan {
    pub use physical_plan::{
        AggregateCall, AggregateExpr, AnnSearch, ExistsStrategy, FulltextSearch, GatherMode,
        GroupingSet, HeapFetch, IndexEndpoint, IndexNestedLoopJoin, IndexProbe, IndexSearch, Inner,
        InnerReuse, JoinCondition, JoinMethod, JoinOutput, KeyArgument, LockPolicy, LockSource,
        OrderedSetCall, PhysicalNode, PhysicalPlan, PrimaryKeyOperand, PrimaryKeySelection,
        PrimaryScan, ProbeKind, Projection, ProjectionItem, RecordKey, RowBound, RowMark,
        ScalarApplication, ScalarOutput, ScalarProbe, ScanAccess, SortKey, SubqueryTest, TextProbe,
        Transition, TransitionPhase, TupleSearch, WindowCondition, WindowConditions, WindowFrame,
        WindowInput, WindowValue, hash_group_keys, hashable_group_column, write,
    };
    pub(crate) use physical_plan::{
        scan_slots, simple_predicate, validate_projection_result, BoundSortKey,
    };
}
mod retrieval;
pub use retrieval::{CandidateLookup, FulltextSource};

mod access;
mod projection;
mod groups;
mod execute;
mod operators;
mod memory;
mod spill;
pub use memory::{MemoryBudget, MemoryLimit, Reservation};
pub use execute::{execute, QueryBatches, QueryExecution, ResumableReader, OwnedScan};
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
    fn selective_limit_stops_after_the_last_qualifying_row() {
        use values::ScalarValue;
        let mut reads = 0i64;
        {
            let mut filtered = |max| execute::collect_rows(max, |request| {
                let mut rows = Vec::new();
                for _ in 0..request.get() {
                    reads += 1;
                    if reads % 3 == 0 { rows.push(vec![ScalarValue::bigint(reads)]); }
                }
                Ok::<_, scalar::Error>(Some(rows))
            });
            let mut remaining = 2;
            for expected in [3, 6] {
                let rows = execute::limited(&mut filtered, &mut remaining, NonZeroUsize::MIN).unwrap().unwrap();
                assert_eq!(rows, [vec![ScalarValue::bigint(expected)]]);
            }
            assert!(execute::limited(&mut filtered, &mut remaining, NonZeroUsize::new(64).unwrap()).unwrap().is_none());
        }
        assert_eq!(reads, 6);
    }
}

mod write;
pub use write::{read_images, execute_insert, execute_write, execute_write_batch, execute_write_checked, ImageStats, StatementWriter, WriteBatch};
