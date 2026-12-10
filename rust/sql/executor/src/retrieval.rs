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

//! Batch operators over candidate indexes and snapshot-bound row lookups.

use fulltext::ranker::{self, DocId, Hit, MatchRule, Mode, Query, Ranker, Source};
use row_data::Value;
use std::num::NonZeroUsize;

use crate::{BatchSource, ExecContext, MemoryLimit, ReadInterruption, memory::Reservation};

/// Performs a heap lookup under the snapshot used to search the index.
pub trait CandidateLookup {
    type Error: From<ReadInterruption>;

    fn lookup(&mut self, key: u64) -> Result<Option<Value>, Self::Error>;
}

/// An analyzed query and its physical posting streams on one snapshot.
pub trait FulltextSource: Source {
    type Error: From<ReadInterruption> + From<MemoryLimit>;

    fn terms(&self) -> usize;
    /// Return a base row in the same column order as an ordinary scan.
    fn lookup_document(&mut self, id: DocId) -> Result<Option<Vec<Value>>, Self::Error>;
    fn rank_error(&self, error: ranker::Error) -> Self::Error;
}

pub(crate) struct FulltextScan<'a, S> {
    source: S,
    control: ExecContext<'a>,
    ranker: Option<Ranker>,
    score: bool,
}

impl<'a, S: FulltextSource> FulltextScan<'a, S> {
    pub(crate) fn new(
        source: S, score: bool, control: ExecContext<'a>, memory: &mut Reservation<'_>,
    ) -> Result<Self, S::Error> {
        let terms = source.terms();
        let ranker = if terms == 0 {
            None
        } else {
            memory.grow(Ranker::ordered_bytes(terms, score).ok_or(MemoryLimit)?)?;
            let mut boosts = Vec::new();
            boosts.try_reserve_exact(terms).map_err(|_| MemoryLimit)?;
            boosts.resize(terms, 1.0);
            Some(Ranker::new(Query {
                boosts,
                field_boost: 1.0,
                rule: MatchRule::Minimum(1),
                score,
                mode: Mode::Ordered,
                offset: 0,
                limit: None,
                lookup: None,
            }).map_err(|error| source.rank_error(error))?)
        };
        Ok(Self { source, ranker, control, score })
    }

    pub(crate) fn next(&mut self) -> Result<Option<Vec<Value>>, S::Error> {
        let Some(ranker) = &mut self.ranker else { return Ok(None) };
        let mut hit = Hit { id: [0; 16], score: 0.0 };
        loop {
            self.control.check()?;
            let count = ranker.pull(&mut self.source, std::slice::from_mut(&mut hit))
                .map_err(|error| self.source.rank_error(error))?;
            if count == 0 {
                return Ok(None);
            }
            if let Some(mut row) = self.source.lookup_document(hit.id)? {
                if self.score {
                    row.try_reserve_exact(1).map_err(|_| MemoryLimit)?;
                    row.push(Value::Float64(hit.score));
                }
                return Ok(Some(row));
            }
        }
    }
}

pub(crate) struct AnnScan<'a, S> {
    candidates: std::vec::IntoIter<u64>,
    source: S,
    control: ExecContext<'a>,
}

impl<'a, S> AnnScan<'a, S> {
    pub(crate) fn new(candidates: Vec<u64>, source: S, control: ExecContext<'a>) -> Self {
        Self { candidates: candidates.into_iter(), source, control }
    }
}

impl<S: CandidateLookup> BatchSource for AnnScan<'_, S> {
    type Row = Value;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, S::Error> {
        let mut rows = Vec::new();
        while rows.len() < max_rows.get() {
            self.control.check()?;
            let Some(key) = self.candidates.next() else { break };
            if let Some(value) = self.source.lookup(key)? {
                rows.push(value);
            }
        }
        Ok((!rows.is_empty()).then_some(rows))
    }
}
