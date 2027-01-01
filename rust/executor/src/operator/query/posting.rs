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

//! Posting payloads can cover a key-only projection if they prove
//! the entire predicate. Keep the adjacent filter for candidates.
use super::{batch, Context, Invocation};
use crate::operator::{PostingBatch, ProbeStats, StatementReader};
use physical_expr::ExpressionGroup;
use physical_plan::{HeapFetch, IndexSearch, Operator, PostingProof, ScanAccess};
use std::num::NonZeroUsize;

pub(super) struct Source<'a, T, I> {
    input: &'a Operator<T, I>,
    table: &'a T,
    index: &'a I,
    proofs: &'a [PostingProof],
    predicates: &'a ExpressionGroup,
}

impl<'a, T, I> Source<'a, T, I> {
    pub(super) fn bind(node: &'a Operator<T, I>) -> Option<Self> {
        let Operator::Filter { input, predicates } = node else {
            return None;
        };
        let Operator::Scan {
            table,
            access:
                ScanAccess::Secondary {
                    index,
                    key: IndexSearch::Tuple(bounds),
                },
        } = input.as_ref()
        else {
            return None;
        };
        let HeapFetch::Inverted {
            predicate: 0,
            proofs: Some(proofs),
            ..
        } = bounds.heap.as_ref()?
        else {
            return None;
        };
        (predicates.len() == 1).then_some(Self {
            input,
            table,
            index,
            proofs,
            predicates,
        })
    }

    pub(super) fn open<R: StatementReader<Table = T, Index = I>>(
        self,
        node: &Operator<T, I>,
        ctx: Context<'_, R>,
        consume: &mut impl FnMut(&mut batch::Stream<'_, R::Error>) -> Result<(), R::Error>,
    ) -> Result<(), R::Error> {
        let Context {
            reader,
            control,
            inputs,
            eval,
            ..
        } = ctx;
        control.check()?;
        let storage = match inputs.scan_slots {
            Some(slots) => reader.prepare_selected(self.table, slots)?,
            None => reader.prepare(self.table)?,
        };
        let probe = reader.prepare_index(&storage, self.index)?;
        let mut check = || Ok(control.check()?);
        let mut probes = 0;
        let mut removed = 0;
        let mut fetched = 0;
        let mut sample = control.metrics.map(|m| Invocation::new(m, self.input));
        let mut rows =
            reader.covered_postings(&storage, &probe, self.proofs, &mut probes, &mut check)?;
        let workspace = self.predicates.workspace();
        let mut filter = control.metrics.map(|m| Invocation::new(m, node));
        let result = consume(&mut |max, mut output| {
            let mut produce = || {
                let mut matched = 0;
                while let Some(remaining) = NonZeroUsize::new(max.get() - matched) {
                    control.check()?;
                    let mut read = || rows(remaining, output.as_deref_mut());
                    let batch = match &mut sample {
                        Some(scan) => {
                            scan.pull(read, |b| b.covered + usize::from(b.candidate.is_some()))
                        }
                        None => read(),
                    }?;
                    let Some(PostingBatch { covered, candidate }) = batch else {
                        break;
                    };
                    matched += covered;
                    if let Some(row) = candidate {
                        fetched += 1;
                        if self
                            .predicates
                            .matches(&row, inputs.parameters, eval, &workspace)?
                        {
                            matched += 1;
                            if let Some(dest) = &mut output {
                                dest.push(row);
                            }
                        } else {
                            removed += 1;
                        }
                    }
                }
                Ok(NonZeroUsize::new(matched))
            };
            match &mut filter {
                Some(sample) => sample.pull(produce, |n| n.get()),
                None => produce(),
            }
        });
        drop(rows);
        if let Some(metrics) = control.metrics {
            metrics.record_probes(
                self.input,
                ProbeStats {
                    loops: 1,
                    rows: probes,
                },
            );
            metrics.record_heap_fetches(node, fetched);
            metrics.record_filter(node, removed);
            metrics.record_recheck(node, removed);
        }
        result
    }
}
