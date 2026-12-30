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

//! Batched retrieval over candidate indexes and snapshot-bound row lookups.

use fulltext::ranker::{self, DocId, Hit, MatchRule, Mode, Query, Ranker, Source};
use values::ScalarValue;
use std::num::NonZeroUsize;

use crate::operator::{BatchSource, ExecContext, ReadInterruption};

const BATCH_ROWS: usize = 64;

/// Performs a heap lookup under the snapshot used to search the index.
pub trait CandidateLookup {
    type Error: From<ReadInterruption>;

    fn lookup(&mut self, key: u64) -> Result<Option<ScalarValue>, Self::Error>;
}

/// An analyzed query and its physical posting streams on one snapshot.
pub trait FulltextSource: Source {
    type Error: From<ReadInterruption>;

    fn terms(&self) -> usize;
    fn lookup_document(&mut self, id: DocId) -> Result<Option<ScalarValue>, Self::Error>;
    fn rank_error(&self, error: ranker::Error) -> Self::Error;
}

fn make_ranker<S: FulltextSource>(source: &S) -> Result<Option<Ranker>, S::Error> {
    let terms = source.terms();
    let ranker = if terms == 0 {
        None
    } else {
        Some(Ranker::new(Query {
            boosts: vec![1.0; terms],
            field_boost: 1.0,
            rule: MatchRule::Minimum(1),
            score: false,
            mode: Mode::Ordered,
            offset: 0,
            limit: None,
            lookup: None,
        }).map_err(|error| source.rank_error(error))?)
    };
    Ok(ranker)
}

// A portal retains posting positions and the original snapshot lookup,
// never the execution control borrowed by the previous FETCH.
pub(super) fn documents<S: FulltextSource>(
    mut source: S,
) -> Result<impl Iterator<Item = Result<Option<Vec<ScalarValue>>, S::Error>>, S::Error> {
    let mut ranker = make_ranker(&source)?;
    Ok(std::iter::from_fn(move || {
        let mut hit = [Hit { id: [0; 16], score: 0.0 }];
        match ranker.as_mut()?.pull(&mut source, &mut hit) {
            Err(error) => Some(Err(source.rank_error(error))),
            Ok(0) => None,
            Ok(_) => Some(source.lookup_document(hit[0].id).map(|value| value.map(|v| vec![v]))),
        }
    }))
}

pub(crate) struct FulltextScan<'a, S> {
    source: S,
    control: ExecContext<'a>,
    ranker: Option<Ranker>,
}

impl<'a, S: FulltextSource> FulltextScan<'a, S> {
    pub(crate) fn new(source: S, control: ExecContext<'a>) -> Result<Self, S::Error> {
        let ranker = make_ranker(&source)?;
        Ok(Self { source, ranker, control })
    }
}

impl<S: FulltextSource> BatchSource for FulltextScan<'_, S> {
    type Row = ScalarValue;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, S::Error> {
        let Some(ranker) = &mut self.ranker else { return Ok(None) };
        let max = max_rows.get().min(BATCH_ROWS);
        let mut rows = Vec::new();
        let mut hits = [Hit { id: [0; 16], score: 0.0 }; BATCH_ROWS];
        while rows.len() < max {
            self.control.check()?;
            let count = ranker.pull(&mut self.source, &mut hits[..max - rows.len()])
                .map_err(|error| self.source.rank_error(error))?;
            if count == 0 {
                break;
            }
            for hit in &hits[..count] {
                if let Some(value) = self.source.lookup_document(hit.id)? {
                    rows.push(value);
                }
            }
        }
        Ok((!rows.is_empty()).then_some(rows))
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
    type Row = ScalarValue;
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
