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

use fulltext::ranker::{self, DocId, Hit, MatchRule, Mode, PointSource, Query, Ranker};
use physical_plan::FulltextOutput;
use row_data::Value;
use std::num::NonZeroUsize;

use crate::{BatchSource, ExecContext, MemoryLimit, ReadInterruption, memory::Reservation};

/// Performs a heap lookup under the snapshot used to search the index.
pub trait CandidateLookup {
    type Error: From<ReadInterruption>;

    fn lookup(&mut self, key: u64) -> Result<Option<Value>, Self::Error>;
}

/// An analyzed query and its physical posting streams on one snapshot.
pub trait FulltextSource: PointSource {
    type Error: From<ReadInterruption> + From<MemoryLimit>;

    fn terms(&self) -> usize;
    fn match_rule(&self) -> MatchRule { MatchRule::Minimum(1) }
    /// Reserve optional block bounds after the required ranking state.
    fn reserve_block_bounds(&mut self, _reserve: &mut dyn FnMut(usize) -> Result<(), MemoryLimit>) {}
    /// Return a base row in the same column order as an ordinary scan.
    fn lookup_document(&mut self, id: DocId) -> Result<Option<Vec<Value>>, Self::Error>;
    /// Evaluate the original-column LIKE predicate for a phrase search.
    fn phrase_match(&self, _: &[Value]) -> Result<Option<bool>, Self::Error> {
        Err(self.rank_error(ranker::Error::Invalid))
    }
    fn row_document_id(&self, _: &[Value]) -> Result<Option<DocId>, Self::Error> {
        Err(self.rank_error(ranker::Error::Invalid))
    }
    /// Check a known row for a natural or phrase match using exact postings.
    fn matches_document(&mut self, row: &[Value], phrase: bool) -> Result<bool, Self::Error> {
        if self.terms() == 0 || (phrase && self.phrase_match(row)? != Some(true)) {
            return Ok(false);
        }
        let Some(id) = self.row_document_id(row)? else { return Ok(false) };
        for term in 0..self.terms() {
            if self.posting(term, id).map_err(|error| self.rank_error(error))?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }
    fn rank_error(&self, error: ranker::Error) -> Self::Error;
}

pub(crate) struct FulltextScan<'a, S> {
    source: S,
    control: ExecContext<'a>,
    ranker: Option<Ranker>,
    output: FulltextOutput,
    top_hits: Option<Vec<Hit>>,
}

impl<'a, S: FulltextSource> FulltextScan<'a, S> {
    pub(crate) fn new(
        mut source: S, output: FulltextOutput, control: ExecContext<'a>, memory: &mut Reservation<'_>,
    ) -> Result<Self, S::Error> {
        let terms = source.terms();
        let ranker = if terms == 0 {
            None
        } else {
            let rule = source.match_rule();
            let boolean = matches!(rule, MatchRule::Boolean(_));
            let score = output != FulltextOutput::Matches || boolean;
            memory.grow(Ranker::ordered_bytes(terms, score).ok_or(MemoryLimit)?)?;
            if score {
                memory.grow(Ranker::grouped_score_bytes(terms, source.scoring_groups()).ok_or(MemoryLimit)?)?;
            }
            if boolean {
                memory.grow(terms.checked_mul(size_of::<f64>()).ok_or(MemoryLimit)?)?;
            }
            let mode = match output {
                FulltextOutput::TopK(count) => {
                    let count = count.get();
                    // The heap grows geometrically. The output buffer holds at most K hits.
                    let heap = count.max(4).checked_next_power_of_two().ok_or(MemoryLimit)?;
                    let bytes = heap.checked_add(count)
                        .and_then(|slots| slots.checked_mul(size_of::<Hit>()))
                        .ok_or(MemoryLimit)?;
                    memory.grow(bytes)?;
                    source.reserve_block_bounds(&mut |bytes| memory.grow(bytes));
                    Mode::StableTopK(count)
                }
                FulltextOutput::Matches | FulltextOutput::Scores => Mode::Ordered,
            };
            let mut boosts = Vec::new();
            boosts.try_reserve_exact(terms).map_err(|_| MemoryLimit)?;
            boosts.resize(terms, 1.0);
            Some(Ranker::new(Query {
                boosts,
                field_boost: 1.0,
                rule,
                score,
                mode,
                offset: 0,
                limit: None,
                lookup: None,
            }).map_err(|error| source.rank_error(error))?)
        };
        Ok(Self { source, ranker, control, output, top_hits: None })
    }

    fn next_hit(&mut self) -> Result<Option<Hit>, S::Error> {
        let Some(ranker) = &mut self.ranker else { return Ok(None) };
        self.control.check()?;
        let mut hit = Hit { id: [0; 16], score: 0.0 };
        if let FulltextOutput::TopK(limit) = self.output {
            if let Some(hits) = &mut self.top_hits {
                return Ok(hits.pop());
            }
            let mut hits = Vec::new();
            hits.try_reserve_exact(limit.get()).map_err(|_| MemoryLimit)?;
            hits.resize(limit.get(), hit);
            let count = ranker.pull(&mut self.source, &mut hits)
                .map_err(|error| self.source.rank_error(error))?;
            hits.truncate(count);
            // Ranker drains its min-heap first. Emit the higher scores first.
            hits.sort_unstable_by(|left, right| {
                left.score.total_cmp(&right.score).then_with(|| right.id.cmp(&left.id))
            });
            let next = hits.pop();
            self.top_hits = Some(hits);
            return Ok(next);
        }
        let count = ranker.pull(&mut self.source, std::slice::from_mut(&mut hit))
            .map_err(|error| self.source.rank_error(error))?;
        Ok((count != 0).then_some(hit))
    }

    fn score(&mut self, row: &[Value]) -> Result<f64, S::Error> {
        let Some(ranker) = &mut self.ranker else { return Ok(0.0) };
        let Some(id) = self.source.row_document_id(row)? else { return Ok(0.0) };
        ranker.score_document(&mut self.source, id)
            .map_err(|error| self.source.rank_error(error))
    }

    pub(crate) fn append_score(
        &mut self, row: &mut Vec<Value>, first: usize, phrase: bool,
    ) -> Result<(), S::Error> {
        self.control.check()?;
        let values = row.get(first..).ok_or_else(|| self.source.rank_error(ranker::Error::Invalid))?;
        let matched = if phrase { self.source.phrase_match(values)? } else { Some(true) };
        // UNKNOWN can still affect a comparison with the natural score.
        let score = if matched != Some(false) { self.score(values)? } else { 0.0 };
        row.push(Value::Float64(score));
        if phrase {
            row.push(matched.map_or(Value::Null, |matches| Value::Signed(i64::from(matches))));
        }
        Ok(())
    }

    pub(crate) fn next(&mut self) -> Result<Option<Vec<Value>>, S::Error> {
        while let Some(hit) = self.next_hit()? {
            if let Some(mut row) = self.source.lookup_document(hit.id)? {
                if self.output != FulltextOutput::Matches {
                    row.try_reserve_exact(1).map_err(|_| MemoryLimit)?;
                    row.push(Value::Float64(hit.score));
                }
                return Ok(Some(row));
            }
        }
        Ok(None)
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
