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

//! A single posting can cover a key-only projection if its payload
//! proves the entire predicate. Keep the adjacent filter for candidates.
use super::{send_rows, Context, Invocation, Run, Scan};
use crate::operator::{PostingHit, ProbeStats, StatementReader};
use physical_expr::ExpressionGroup;
use physical_plan::{HeapFetch, IndexSearch, Operator, PostingQuery, ScanAccess};
use values::ScalarValue;

pub(super) struct Source<'a, T, I> {
    input: &'a Operator<T, I>,
    table: &'a T,
    index: &'a I,
    term: &'a ScalarValue,
    witness: &'a [u8],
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
            query,
            witness: Some(witness),
        } = bounds.heap.as_ref()?
        else {
            return None;
        };
        let PostingQuery::Term(term) = query.as_ref() else {
            return None;
        };
        (predicates.len() == 1).then_some(Self {
            input,
            table,
            index,
            term,
            witness,
            predicates,
        })
    }

    pub(super) fn open<R: StatementReader<Table = T, Index = I>>(
        self,
        node: &Operator<T, I>,
        ctx: Context<'_, R>,
        run: &mut Run<'_, R::Error>,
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
        let mut rows = reader.covered_postings(
            &storage,
            &probe,
            self.term,
            self.witness,
            &mut probes,
            &mut check,
        )?;
        let workspace = self.predicates.workspace();
        let result = send_rows(
            Scan(|| loop {
                control.check()?;
                let hit = Invocation::row(&mut sample, || rows.next().transpose())?;
                match hit {
                    None => return Ok(None),
                    Some(PostingHit::Covered(row)) => return Ok(Some(row)),
                    Some(PostingHit::Candidate(row)) => {
                        fetched += 1;
                        if self
                            .predicates
                            .matches(&row, inputs.parameters, eval, &workspace)?
                        {
                            return Ok(Some(row));
                        }
                        removed += 1;
                    }
                }
            }),
            run,
        );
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
