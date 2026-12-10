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

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, VecDeque},
};

use crate::bm25::{AverageLength, CorpusStats, DocumentCount, TermScorer};
use crate::query::BooleanExpression;

/// An order-preserving, reversible key within one storage layout.
pub type DocId = [u8; 16];

#[derive(Clone, Copy, Debug)]
pub struct Posting {
    pub id: DocId,
    pub frequency: u64,
    pub length: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Block {
    pub first: DocId,
    pub last: DocId,
    pub reference_frequency: u64,
    pub reference_length: u64,
}

impl Block {
    pub fn from_posting(posting: Posting) -> Self {
        Self {
            first: posting.id,
            last: posting.id,
            reference_frequency: posting.frequency,
            reference_length: posting.length,
        }
    }

    /// Extend a block with its next document and retain the strongest pair at average length one.
    pub fn extend(&mut self, posting: Posting) {
        use crate::bm25::document_weight;
        debug_assert!(self.last < posting.id);
        self.last = posting.id;
        if document_weight(posting.frequency as f64, posting.length as f64)
            > document_weight(self.reference_frequency as f64, self.reference_length as f64)
        {
            self.reference_frequency = posting.frequency;
            self.reference_length = posting.length;
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Hit {
    pub id: DocId,
    pub score: f64,
}

#[derive(Clone, Copy)]
pub enum Start {
    Continue,
    Restart(Option<DocId>),
    After(DocId),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    NonPositiveFieldBoost,
    NoMemory,
    Source(i32),
}

/// A source serves one read snapshot. A read fills at most the supplied window;
/// the returned flag indicates that the term has no more rows.
pub trait Source {
    fn corpus_stats(&mut self) -> Result<CorpusStats, Error>;
    fn document_frequency(&mut self, term: usize) -> Result<DocumentCount, Error>;

    /// A source may rank documents against independent corpora and merge the hits.
    fn scoring_groups(&self) -> usize { 1 }
    fn scoring_group(&self, _document: DocId) -> Result<usize, Error> { Ok(0) }
    fn group_statistics(&mut self, _out: &mut [CorpusStats]) -> Result<(), Error> { Err(Error::Invalid) }
    fn group_frequencies(&mut self, _term: usize, _out: &mut [DocumentCount]) -> Result<(), Error> {
        Err(Error::Invalid)
    }

    fn postings(
        &mut self,
        term: usize,
        start: Start,
        out: &mut [Posting],
    ) -> Result<(usize, bool), Error>;
    fn block(&mut self, _term: usize, _id: DocId) -> Result<Option<Block>, Error> {
        Ok(None)
    }
    fn filter(&mut self, _hits: &[Hit], passed: &mut [u8]) -> Result<(), Error> {
        passed.fill(1);
        Ok(())
    }
}

/// Exact posting reads for scoring a known document.
pub trait PointSource: Source {
    /// Read one posting without moving the term's scan cursor.
    fn posting(&mut self, term: usize, id: DocId) -> Result<Option<Posting>, Error>;
}

pub enum MatchRule {
    Minimum(usize),
    Boolean(std::sync::Arc<BooleanExpression>),
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Ordered,
    TopK(usize),
    /// Select the highest scores, preferring smaller document IDs in ties.
    StableTopK(usize),
    Accumulate,
}

impl Mode {
    fn top_k_size(self) -> Option<usize> {
        match self {
            Self::TopK(size) | Self::StableTopK(size) => Some(size),
            Self::Ordered | Self::Accumulate => None,
        }
    }
}

pub struct Query {
    pub boosts: Vec<f64>,
    pub field_boost: f64,
    pub rule: MatchRule,
    pub score: bool,
    pub mode: Mode,
    pub offset: usize,
    pub limit: Option<usize>,
    /// Preserves input position and duplicates, including zero scores for misses.
    pub lookup: Option<Vec<DocId>>,
}

const EMPTY_POSTING: Posting = Posting {
    id: [0; 16],
    frequency: 0,
    length: 0,
};
const POSTING_ROWS: usize = 64;
const FILTER_ROWS: usize = 64;
const ACCUMULATE_ROWS: usize = 4096;

pub(super) fn reserved<T>(capacity: usize) -> Result<Vec<T>, Error> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(capacity)
        .map_err(|_| Error::NoMemory)?;
    Ok(values)
}

struct Cursor {
    rows: Vec<Posting>,
    index: usize,
    count: usize,
    end: bool,
    block: Option<(Block, f64)>,
}

impl Cursor {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            index: 0,
            count: 0,
            end: false,
            block: None,
        }
    }

    fn read(
        &mut self,
        source: &mut impl Source,
        term: usize,
        start: Start,
    ) -> Result<Option<DocId>, Error> {
        if self.rows.is_empty() {
            self.rows
                .try_reserve_exact(POSTING_ROWS)
                .map_err(|_| Error::NoMemory)?;
            self.rows.resize(POSTING_ROWS, EMPTY_POSTING);
        }
        let (count, end) = source.postings(term, start, &mut self.rows)?;
        if count > POSTING_ROWS || (count == 0 && !end) {
            return Err(Error::Invalid);
        }
        self.index = 0;
        self.count = count;
        self.end = end;
        Ok(self.current().map(|row| row.id))
    }

    fn current(&self) -> Option<Posting> {
        (self.index < self.count).then(|| self.rows[self.index])
    }

    fn advance(&mut self, source: &mut impl Source, term: usize) -> Result<Option<DocId>, Error> {
        if self.index < self.count {
            self.index += 1;
        }
        if self.index < self.count || self.end {
            Ok(self.current().map(|row| row.id))
        } else {
            self.read(source, term, Start::Continue)
        }
    }

    fn seek_after(
        &mut self,
        source: &mut impl Source,
        term: usize,
        id: DocId,
    ) -> Result<Option<DocId>, Error> {
        self.index += self.rows[self.index..self.count].partition_point(|row| row.id <= id);
        if self.index < self.count || self.end {
            Ok(self.current().map(|row| row.id))
        } else {
            self.read(source, term, Start::After(id))
        }
    }
}

struct Ordered {
    cursors: Vec<Cursor>,
    heap: BinaryHeap<Reverse<(DocId, usize)>>,
    started: bool,
    matching: Vec<usize>,
    unprunable: Option<(DocId, f64)>,
}

impl Ordered {
    fn new(terms: usize) -> Result<Self, Error> {
        let mut cursors = reserved(terms)?;
        cursors.resize_with(terms, Cursor::new);
        let mut heap = BinaryHeap::new();
        heap.try_reserve_exact(terms).map_err(|_| Error::NoMemory)?;
        Ok(Self {
            cursors,
            heap,
            started: false,
            matching: reserved(terms)?,
            unprunable: None,
        })
    }

    fn init_or_advance(&mut self, source: &mut impl Source) -> Result<(), Error> {
        if self.started {
            for term in self.matching.drain(..) {
                if let Some(id) = self.cursors[term].advance(source, term)? {
                    self.heap.push(Reverse((id, term)));
                }
            }
        } else {
            for (term, cursor) in self.cursors.iter_mut().enumerate() {
                if let Some(id) = cursor.read(source, term, Start::Continue)? {
                    self.heap.push(Reverse((id, term)));
                }
            }
            self.started = true;
        }
        Ok(())
    }

    fn skip_block(
        &mut self,
        source: &mut impl Source,
        scoring: &Scoring,
        threshold: f64,
    ) -> Result<bool, Error> {
        let Some(&Reverse((first, _))) = self.heap.peek() else {
            return Ok(false);
        };
        if self
            .unprunable
            .is_some_and(|(last, bound)| first <= last && threshold <= bound)
        {
            return Ok(false);
        }
        let mut last = [u8::MAX; 16];
        let mut upper = 0.0;
        // Every term starting before the common endpoint has a covering
        // bound. Terms starting later cannot contribute to the window.
        for (term, cursor) in self.cursors.iter_mut().enumerate() {
            if let Some(posting) = cursor.current() {
                if posting.id <= last {
                    let contains =
                        |block: &Block| block.first <= posting.id && posting.id <= block.last;
                    if !cursor.block.is_some_and(|(block, _)| contains(&block)) {
                        cursor.block = source.block(term, posting.id)?.and_then(|block| {
                            contains(&block)
                                .then(|| (block, scoring.block_upper_bound(term, block).next_up()))
                        });
                    }
                    let Some((block, contribution)) = cursor.block else {
                        return Ok(false);
                    };
                    last = last.min(block.last);
                    // Boolean groups can add these weights in a different order.
                    upper = (upper + contribution).next_up();
                }
            }
        }

        if upper >= threshold {
            // Recheck when crossing this window or when the heap can prune
            // against its bound. Walking postings inside it needs no new test.
            self.unprunable = Some((last, upper));
            return Ok(false);
        }
        self.unprunable = None;
        self.heap.clear();
        for (term, cursor) in self.cursors.iter_mut().enumerate() {
            if let Some(posting) = cursor.current() {
                let id = if posting.id <= last {
                    cursor.seek_after(source, term, last)?
                } else {
                    Some(posting.id)
                };
                if let Some(id) = id {
                    self.heap.push(Reverse((id, term)));
                }
            }
        }
        Ok(true)
    }

    fn candidate(
        &mut self,
        source: &mut impl Source,
        scoring: &mut Scoring,
        threshold: Option<f64>,
    ) -> Result<Option<Hit>, Error> {
        self.init_or_advance(source)?;
        if let Some(threshold) = threshold {
            while self.skip_block(source, scoring, threshold)? {}
        }
        let Some(Reverse((id, term))) = self.heap.pop() else {
            return Ok(None);
        };
        self.matching.push(term);
        while let Some(&Reverse((next_id, term))) = self.heap.peek() {
            if next_id != id {
                break;
            }
            self.heap.pop();
            self.matching.push(term);
        }
        let group = scoring.group(source, id)?;
        let values = self
            .matching
            .iter()
            .filter_map(|&term| self.cursors[term].current().map(|row| (term, row)));
        Ok(Some(Hit {
            id,
            score: scoring.collect(group, values),
        }))
    }
}

struct Scoring {
    rule: MatchRule,
    scorers: Vec<TermScorer>,
    groups: usize,
    boosts: Vec<f64>,
    field_boost: f64,
    boolean_scores: Vec<f64>,
}

impl Scoring {
    fn group(&self, source: &impl Source, document: DocId) -> Result<usize, Error> {
        if self.groups == 1 { return Ok(0); }
        let group = source.scoring_group(document)?;
        if group < self.groups { Ok(group) } else { Err(Error::Invalid) }
    }

    fn term_scorers(&self, term: usize) -> &[TermScorer] {
        let offset = term * self.groups;
        &self.scorers[offset..offset + self.groups]
    }

    fn contribution(&self, group: usize, term: usize, frequency: u64, length: u64) -> f64 {
        if self.scorers.is_empty() {
            1.0
        } else {
            self.term_scorers(term)[group].score(frequency, length) * self.field_boost * self.boosts[term]
        }
    }

    fn block_upper_bound(&self, term: usize, block: Block) -> f64 {
        self.term_scorers(term).iter().map(|scorer| {
            scorer.block_upper_bound(block.reference_frequency, block.reference_length)
        }).fold(0.0, f64::max) * self.field_boost * self.boosts[term]
    }

    fn collect(&mut self, group: usize, rows: impl Iterator<Item = (usize, Posting)>) -> f64 {
        let mut sum = 0.0;
        let mut count = 0;
        for (term, posting) in rows {
            let score = self.contribution(group, term, posting.frequency, posting.length);
            sum += score;
            count += 1;
            if !self.boolean_scores.is_empty() {
                self.boolean_scores[term] = score;
            }
        }
        match &self.rule {
            MatchRule::Minimum(minimum) => {
                if count >= *minimum {
                    sum
                } else {
                    -1.0
                }
            }
            MatchRule::Boolean(tree) => {
                let score = tree.matches(&self.boolean_scores);
                self.boolean_scores.fill(0.0);
                score
            }
        }
    }
}

struct Accumulate {
    cursor: Cursor,
    last: Option<DocId>,
    results: VecDeque<Hit>,
    scores: HashMap<DocId, (f64, usize)>,
    keys: BinaryHeap<DocId>,
    window_rows: usize,
    end: bool,
}

impl Accumulate {
    fn new(window_rows: usize) -> Self {
        Self {
            cursor: Cursor::new(),
            last: None,
            results: VecDeque::new(),
            scores: HashMap::new(),
            keys: BinaryHeap::new(),
            window_rows,
            end: false,
        }
    }

    fn refill(&mut self, source: &mut impl Source, scoring: &Scoring) -> Result<(), Error> {
        let mut later = false;
        for term in 0..scoring.boosts.len() {
            self.cursor.read(source, term, Start::Restart(self.last))?;
            while let Some(posting) = self.cursor.current() {
                if self.scores.len() == self.window_rows {
                    let last = *self.keys.peek().ok_or(Error::Invalid)?;
                    if posting.id > last {
                        later = true;
                        break;
                    }
                    if !self.scores.contains_key(&posting.id) {
                        self.keys.pop();
                        self.scores.remove(&last);
                        later = true;
                    }
                }
                let group = scoring.group(source, posting.id)?;
                let contribution = scoring.contribution(group, term, posting.frequency, posting.length);
                if let Some(score) = self.scores.get_mut(&posting.id) {
                    score.0 += contribution;
                    score.1 += 1;
                } else {
                    self.scores.try_reserve(1).map_err(|_| Error::NoMemory)?;
                    self.keys.try_reserve(1).map_err(|_| Error::NoMemory)?;
                    self.scores.insert(posting.id, (contribution, 1));
                    self.keys.push(posting.id);
                }
                self.cursor.advance(source, term)?;
            }
        }
        self.end = !later;
        if let Some(&id) = self.keys.peek() {
            self.last = Some(id);
        }
        let MatchRule::Minimum(minimum) = scoring.rule else {
            return Err(Error::Invalid);
        };
        self.results
            .try_reserve(self.keys.len())
            .map_err(|_| Error::NoMemory)?;
        while let Some(id) = self.keys.pop() {
            let (score, count) = self.scores.remove(&id).ok_or(Error::Invalid)?;
            self.results.push_front(Hit {
                id,
                score: if count >= minimum { score } else { -1.0 },
            });
        }
        Ok(())
    }

    fn candidate(
        &mut self,
        source: &mut impl Source,
        scoring: &Scoring,
    ) -> Result<Option<Hit>, Error> {
        if self.results.is_empty() && !self.end {
            self.refill(source, scoring)?;
        }
        Ok(self.results.pop_front())
    }
}

#[derive(Default)]
struct TopHits {
    hits: Vec<Hit>,
    stable_ties: bool,
}

impl TopHits {
    fn worse(&self, left: Hit, right: Hit) -> bool {
        left.score < right.score
            || (self.stable_ties && left.score == right.score && left.id > right.id)
    }

    fn push(&mut self, hit: Hit) -> Result<(), Error> {
        self.hits.try_reserve(1).map_err(|_| Error::NoMemory)?;
        self.hits.push(hit);
        let mut index = self.hits.len() - 1;
        while index > 0 {
            let parent = (index - 1) / 2;
            if !self.worse(hit, self.hits[parent]) {
                break;
            }
            self.hits[index] = self.hits[parent];
            index = parent;
        }
        self.hits[index] = hit;
        Ok(())
    }

    fn pop(&mut self) -> Option<Hit> {
        let last = self.hits.pop()?;
        if self.hits.is_empty() {
            return Some(last);
        }
        let root = self.hits[0];
        let mut index = 0;
        while let Some(&left) = self.hits.get(2 * index + 1) {
            let child_index = 2 * index + 1;
            let child = match self.hits.get(child_index + 1) {
                Some(&right) if self.worse(right, left) => child_index + 1,
                _ => child_index,
            };
            if !self.worse(self.hits[child], last) {
                break;
            }
            self.hits[index] = self.hits[child];
            index = child;
        }
        self.hits[index] = last;
        Some(root)
    }

    fn threshold(&self, size: usize) -> Option<f64> {
        (self.hits.len() == size)
            .then(|| self.hits.first().map(|hit| hit.score))
            .flatten()
    }

    fn consider(&mut self, hit: Hit, size: usize) -> Result<(), Error> {
        if self.hits.len() < size {
            return self.push(hit);
        }
        if self.hits.first().is_some_and(|&worst| self.worse(worst, hit)) {
            self.pop();
            self.push(hit)?;
        }
        Ok(())
    }
}

pub struct Ranker {
    ordered: Ordered,
    accumulate: Accumulate,
    scoring: Scoring,
    mode: Mode,
    need_score: bool,
    stats_ready: bool,
    top: TopHits,
    staged: Vec<Hit>,
    staged_index: usize,
    offset: usize,
    remaining: Option<usize>,
    lookup: Option<Vec<DocId>>,
    lookup_frontier: usize,
    lookup_results: Vec<Hit>,
    end: bool,
    failure: Option<Error>,
}

impl Ranker {
    /// Heap bytes reserved by an ordered natural-language query without point lookup.
    pub fn ordered_bytes(terms: usize, score: bool) -> Option<usize> {
        let scoring_bytes = if score { size_of::<TermScorer>() } else { 0 };
        let per_term = size_of::<Cursor>()
            + size_of::<Reverse<(DocId, usize)>>()
            + size_of::<usize>()
            + size_of::<f64>()
            + scoring_bytes
            + POSTING_ROWS * size_of::<Posting>();
        terms.checked_mul(per_term)?.checked_add(FILTER_ROWS * size_of::<Hit>())
    }

    /// Temporary statistics and additional term scorers for multiple corpora.
    pub fn grouped_score_bytes(terms: usize, groups: usize) -> Option<usize> {
        if groups <= 1 { return Some(0); }
        let extra = terms.checked_mul(groups - 1)?.checked_mul(size_of::<TermScorer>())?;
        extra.checked_add(groups.checked_mul(size_of::<CorpusStats>() + size_of::<DocumentCount>())?)
    }

    pub fn new(query: Query) -> Result<Self, Error> {
        let terms = query.boosts.len();
        let is_boolean = matches!(query.rule, MatchRule::Boolean(_));
        if query.field_boost <= 0.0 {
            return Err(Error::NonPositiveFieldBoost);
        }
        if !query.field_boost.is_finite()
            || query
                .boosts
                .iter()
                .any(|boost| !boost.is_finite() || *boost <= 0.0)
            || (query.mode.top_k_size().is_some() && (!query.score || query.lookup.is_some()))
            || (is_boolean && (matches!(query.mode, Mode::Accumulate) || !query.score))
            || matches!(&query.rule, MatchRule::Boolean(tree) if tree.term_count() != terms)
        {
            return Err(Error::Invalid);
        }
        // Point-range sources already bound the scan to one caller batch.
        // Accumulate it in one pass without seeking outside its set of keys.
        let window_rows = query
            .lookup
            .as_ref()
            .map_or(ACCUMULATE_ROWS, |keys| ACCUMULATE_ROWS.max(keys.len()));
        let boolean_terms = if is_boolean { terms } else { 0 };
        let mut boolean_scores = reserved(boolean_terms)?;
        boolean_scores.resize(boolean_terms, 0.0);
        Ok(Self {
            ordered: Ordered::new(if query.mode == Mode::Accumulate {
                0
            } else {
                terms
            })?,
            accumulate: Accumulate::new(window_rows),
            scoring: Scoring {
                rule: query.rule,
                scorers: Vec::new(),
                groups: 1,
                boosts: query.boosts,
                field_boost: query.field_boost,
                boolean_scores,
            },
            mode: query.mode,
            need_score: query.score,
            stats_ready: false,
            top: TopHits {
                stable_ties: matches!(query.mode, Mode::StableTopK(_)),
                ..TopHits::default()
            },
            staged: reserved(FILTER_ROWS)?,
            staged_index: 0,
            offset: query.offset,
            remaining: query.limit,
            lookup: query.lookup,
            lookup_frontier: 0,
            lookup_results: Vec::new(),
            end: false,
            failure: None,
        })
    }

    fn stats(&mut self, source: &mut impl Source) -> Result<(), Error> {
        if !self.stats_ready {
            if self.need_score && !self.scoring.boosts.is_empty() {
                let groups = source.scoring_groups();
                if groups == 0 { return Err(Error::Invalid); }
                let terms = self.scoring.boosts.len();
                let mut scorers = reserved(terms.checked_mul(groups).ok_or(Error::NoMemory)?)?;
                if groups == 1 {
                    let corpus = source.corpus_stats()?;
                    for term in 0..terms {
                        scorers.push(corpus.term(source.document_frequency(term)?));
                    }
                } else {
                    let mut corpora = reserved(groups)?;
                    let mut frequencies = reserved(groups)?;
                    corpora.resize(groups, CorpusStats {
                        document_count: DocumentCount::Exact(0),
                        average_length: AverageLength::Default,
                    });
                    frequencies.resize(groups, DocumentCount::Exact(0));
                    source.group_statistics(&mut corpora)?;
                    for term in 0..terms {
                        source.group_frequencies(term, &mut frequencies)?;
                        scorers.extend(corpora.iter().zip(&frequencies).map(|(corpus, frequency)| {
                            corpus.term(*frequency)
                        }));
                    }
                }
                self.scoring.groups = groups;
                self.scoring.scorers = scorers;
            }
            self.stats_ready = true;
        }
        Ok(())
    }

    pub fn query_max_score(&mut self, source: &mut impl Source) -> Result<f64, Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if let Err(error) = self.stats(source) {
            self.failure = Some(error);
            return Err(error);
        }
        Ok(self.scoring.scorers.chunks_exact(self.scoring.groups)
            .zip(&self.scoring.boosts)
            .map(|(scorers, boost)| {
                scorers.iter().map(|scorer| scorer.max_score()).fold(0.0, f64::max)
                    * self.scoring.field_boost * boost
            }).sum())
    }

    fn stage(
        &mut self,
        source: &mut impl Source,
        threshold: Option<f64>,
        size: usize,
    ) -> Result<(), Error> {
        self.staged.clear();
        self.staged_index = 0;
        while self.staged.len() < size {
            let hit = if self.mode == Mode::Accumulate {
                self.accumulate.candidate(source, &self.scoring)?
            } else {
                self.ordered
                    .candidate(source, &mut self.scoring, threshold)?
            };
            let Some(hit) = hit else {
                self.end = true;
                break;
            };
            if !hit.score.is_finite() {
                return Err(Error::Invalid);
            }
            if hit.score >= 0.0
                && (!matches!(self.scoring.rule, MatchRule::Boolean(_)) || hit.score > 0.0)
            {
                self.staged.push(hit);
            }
        }
        if !self.staged.is_empty() {
            let mut passed = [0; FILTER_ROWS];
            source.filter(&self.staged, &mut passed[..self.staged.len()])?;
            let mut index = 0;
            self.staged.retain(|_| {
                let accepted = passed[index] != 0;
                index += 1;
                accepted
            });
        }
        Ok(())
    }

    fn rank_top(&mut self, source: &mut impl Source, size: usize) -> Result<(), Error> {
        while !self.end {
            let missing = size - self.top.hits.len();
            let rows = if missing == 0 {
                FILTER_ROWS
            } else {
                missing.min(FILTER_ROWS)
            };
            self.stage(source, self.top.threshold(size), rows)?;
            for &hit in &self.staged {
                self.top.consider(hit, size)?;
            }
        }
        Ok(())
    }

    fn lookup(&mut self, source: &mut impl Source) -> Result<(), Error> {
        let keys = self.lookup.take().ok_or(Error::Invalid)?;
        if keys.is_empty() {
            self.end = true;
        }
        let mut positions = reserved(keys.len())?;
        self.lookup_results
            .try_reserve_exact(keys.len())
            .map_err(|_| Error::NoMemory)?;
        for (index, id) in keys.into_iter().enumerate() {
            positions.push((id, index));
            self.lookup_results.push(Hit { id, score: 0.0 });
        }
        positions.sort_unstable();
        let mut next = 0;
        while !self.end && next < positions.len() {
            self.stage(source, None, FILTER_ROWS)?;
            for hit in &self.staged {
                while let Some(&(key, index)) = positions.get(next) {
                    if key > hit.id {
                        break;
                    }
                    if key == hit.id {
                        self.lookup_results[index].score = hit.score;
                    }
                    next += 1;
                }
            }
        }
        Ok(())
    }

    /// Evaluate one known document against the same query and snapshot.
    pub fn score_document(&mut self, source: &mut impl PointSource, id: DocId) -> Result<f64, Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let result = self.score_document_inner(source, id);
        if let Err(error) = result {
            self.failure = Some(error);
        }
        result
    }

    fn score_document_inner(&mut self, source: &mut impl PointSource, id: DocId) -> Result<f64, Error> {
        if !self.need_score {
            return Err(Error::Invalid);
        }
        self.stats(source)?;
        let group = self.scoring.group(source, id)?;
        let mut failure = None;
        let postings = (0..self.scoring.boosts.len()).map_while(|term| {
            match source.posting(term, id) {
                Ok(posting) => Some(posting.map(|posting| (term, posting))),
                Err(error) => {
                    failure = Some(error);
                    None
                }
            }
        });
        let score = self.scoring.collect(group, postings.flatten());
        if let Some(error) = failure {
            return Err(error);
        }
        if !score.is_finite() {
            return Err(Error::Invalid);
        }
        Ok(score.max(0.0))
    }

    pub fn pull(&mut self, source: &mut impl Source, out: &mut [Hit]) -> Result<usize, Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let result = self.pull_inner(source, out);
        if let Err(error) = result {
            self.failure = Some(error);
        }
        result
    }

    fn pull_inner(&mut self, source: &mut impl Source, out: &mut [Hit]) -> Result<usize, Error> {
        if out.is_empty() || self.remaining == Some(0) || self.mode.top_k_size() == Some(0) {
            return Ok(0);
        }
        self.stats(source)?;
        if self.lookup.is_some() {
            self.lookup(source)?;
        }
        if !self.lookup_results.is_empty() {
            let rest = &self.lookup_results[self.lookup_frontier..];
            let count = rest.len().min(out.len());
            out[..count].copy_from_slice(&rest[..count]);
            self.lookup_frontier += count;
            return Ok(count);
        }
        if let Some(size) = self.mode.top_k_size() {
            self.rank_top(source, size)?;
            let count = out.len().min(self.top.hits.len());
            for slot in &mut out[..count] {
                *slot = self.top.pop().ok_or(Error::Invalid)?;
            }
            return Ok(count);
        }

        let mut count = 0;
        while count < out.len() && self.remaining != Some(0) {
            if self.staged_index == self.staged.len() {
                if self.end {
                    break;
                }
                let target = self
                    .remaining
                    .unwrap_or(usize::MAX)
                    .min(out.len() - count)
                    .saturating_add(self.offset);
                self.stage(source, None, FILTER_ROWS.min(target))?;
            }
            if let Some(hit) = self.staged.get(self.staged_index) {
                self.staged_index += 1;
                if self.offset > 0 {
                    self.offset -= 1;
                } else {
                    out[count] = *hit;
                    count += 1;
                    if let Some(remaining) = &mut self.remaining {
                        *remaining -= 1;
                    }
                }
            }
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bm25::AverageLength;

    struct Lists {
        rows: Vec<Vec<Posting>>,
        positions: Vec<usize>,
        seeks: usize,
        reads: usize,
        low_block_last: Option<DocId>,
        failure: Option<Error>,
    }

    fn key(number: usize) -> DocId {
        (number as u128).to_be_bytes()
    }

    impl Lists {
        fn new(rows: Vec<Vec<Posting>>) -> Self {
            let positions = vec![0; rows.len()];
            Self {
                rows,
                positions,
                seeks: 0,
                reads: 0,
                low_block_last: None,
                failure: None,
            }
        }
    }

    impl Source for Lists {
        fn corpus_stats(&mut self) -> Result<CorpusStats, Error> {
            Ok(CorpusStats {
                document_count: DocumentCount::Exact(10000),
                average_length: AverageLength::Default,
            })
        }

        fn document_frequency(&mut self, term: usize) -> Result<DocumentCount, Error> {
            Ok(DocumentCount::Exact(self.rows[term].len() as u64))
        }

        fn postings(
            &mut self,
            term: usize,
            start: Start,
            out: &mut [Posting],
        ) -> Result<(usize, bool), Error> {
            if let Some(error) = self.failure.take() {
                return Err(error);
            }
            let rows = &self.rows[term];
            let position = &mut self.positions[term];
            match start {
                Start::Continue => (),
                Start::Restart(None) => *position = 0,
                Start::After(after) | Start::Restart(Some(after)) => {
                    self.seeks += 1;
                    *position = rows.partition_point(|row| row.id <= after);
                }
            }
            self.reads += 1;
            let count = out.len().min(rows.len() - *position);
            out[..count].copy_from_slice(&rows[*position..*position + count]);
            *position += count;
            Ok((count, *position == rows.len()))
        }

        fn block(&mut self, _term: usize, id: DocId) -> Result<Option<Block>, Error> {
            Ok(self
                .low_block_last
                .filter(|last| id <= *last && id > key(FILTER_ROWS))
                .map(|last| Block {
                    first: key(FILTER_ROWS + 1),
                    last,
                    reference_frequency: 1,
                    reference_length: 10,
                }))
        }

        fn filter(&mut self, hits: &[Hit], passed: &mut [u8]) -> Result<(), Error> {
            for (hit, flag) in hits.iter().zip(passed) {
                *flag = u8::from(hit.id != key(2));
            }
            Ok(())
        }
    }

    impl PointSource for Lists {
        fn posting(&mut self, term: usize, id: DocId) -> Result<Option<Posting>, Error> {
            let rows = &self.rows[term];
            Ok(rows.binary_search_by_key(&id, |row| row.id).ok().map(|index| rows[index]))
        }
    }

    fn default_query(terms: usize, mode: Mode) -> Query {
        Query {
            boosts: vec![1.0; terms],
            field_boost: 1.0,
            rule: MatchRule::Minimum(1),
            score: true,
            mode,
            offset: 0,
            limit: None,
            lookup: None,
        }
    }

    fn all(query: Query, source: &mut Lists) -> Vec<Hit> {
        let mut ranker = Ranker::new(query).unwrap();
        let mut out = [Hit {
            id: key(0),
            score: 0.0,
        }; 51];
        let mut all = Vec::new();
        loop {
            let n = ranker.pull(source, &mut out).unwrap();
            if n == 0 {
                return all;
            }
            all.extend_from_slice(&out[..n]);
        }
    }

    fn posting(n: usize, frequency: u64) -> Posting {
        Posting {
            id: key(n),
            frequency,
            length: 10,
        }
    }

    #[test]
    fn point_scoring_preserves_the_ordered_posting_cursor() {
        let lists = vec![
            (1..=160).map(|n| posting(n, 2)).collect(),
            (1..=160).step_by(2).map(|n| posting(n, 3)).collect(),
        ];
        let expected = all(default_query(2, Mode::Ordered), &mut Lists::new(lists.clone()));
        let mut source = Lists::new(lists);
        let mut ranker = Ranker::new(default_query(2, Mode::Ordered)).unwrap();
        let mut hit = [Hit { id: key(0), score: 0.0 }];
        assert_eq!(ranker.pull(&mut source, &mut hit).unwrap(), 1);
        assert_eq!(hit[0].id, expected[0].id);

        for id in [key(137), key(1)] {
            let score = expected.iter().find(|hit| hit.id == id).unwrap().score;
            assert!(score > 0.0);
            assert_eq!(ranker.score_document(&mut source, id).unwrap(), score);
        }
        assert_eq!(ranker.score_document(&mut source, key(161)).unwrap(), 0.0);

        for expected in &expected[1..] {
            assert_eq!(ranker.pull(&mut source, &mut hit).unwrap(), 1);
            assert_eq!(hit[0].id, expected.id);
            assert_eq!(hit[0].score, expected.score);
        }
        assert_eq!(ranker.pull(&mut source, &mut hit).unwrap(), 0);
    }

    #[test]
    fn bounded_accumulation_matches_ordered_merge_across_windows() {
        let a = (1..=ACCUMULATE_ROWS * 2)
            .step_by(2)
            .map(|n| posting(n, 2))
            .collect();
        let b = (1..=ACCUMULATE_ROWS * 2)
            .step_by(3)
            .map(|n| posting(n, 3))
            .collect();
        let lists = vec![a, b];
        let mut accumulate = Lists::new(lists.clone());
        let actual = all(default_query(2, Mode::Accumulate), &mut accumulate);
        let expected = all(default_query(2, Mode::Ordered), &mut Lists::new(lists));
        assert!(accumulate.seeks > 0);
        assert!(expected.len() > ACCUMULATE_ROWS);
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected) {
            assert_eq!(actual.id, expected.id);
            assert_eq!(actual.score, expected.score);
        }
    }

    #[test]
    fn block_bound_top_k_preserves_weighted_ties_and_applies_filter() {
        let rows: Vec<_> = (1..=3000)
            .map(|n| posting(n, if n <= FILTER_ROWS { 100 } else { 1 }))
            .collect();
        let lists = vec![rows.clone(), rows];
        let query = |mode| Query {
            boosts: vec![4.0, 2.0],
            ..default_query(2, mode)
        };
        let mut exhaustive = Lists::new(lists.clone());
        let mut expected = all(query(Mode::Ordered), &mut exhaustive);
        expected.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
        expected.truncate(4);
        expected.sort_by_key(|hit| hit.id);

        let mut pruned = Lists::new(lists);
        pruned.low_block_last = Some(key(3000));
        let mut actual = all(query(Mode::TopK(4)), &mut pruned);
        actual.sort_by_key(|hit| hit.id);
        assert!(pruned.seeks > 0);
        assert!(pruned.reads < exhaustive.reads);
        assert_eq!(
            actual.iter().map(|h| h.id).collect::<Vec<_>>(),
            expected.iter().map(|h| h.id).collect::<Vec<_>>()
        );
        assert_eq!(
            actual.iter().map(|h| h.score).collect::<Vec<_>>(),
            expected.iter().map(|h| h.score).collect::<Vec<_>>()
        );
    }

    #[test]
    fn top_k_uses_score_only_heap_ties() {
        let mut top = TopHits::default();
        for (id, score) in [(1, 0.7), (2, 0.7), (3, 0.7), (4, 1.0), (5, 0.7)] {
            top.consider(Hit { id: key(id), score }, 3).unwrap();
        }
        let ids = std::iter::from_fn(|| top.pop().map(|hit| hit.id)).collect::<Vec<_>>();
        assert_eq!(ids, [key(3), key(2), key(4)]);
    }

    #[test]
    fn stable_top_k_preserves_the_earliest_document_at_the_score_boundary() {
        let rows = vec![posting(1, 1), posting(2, 1), posting(3, 2)];
        let query = default_query(1, Mode::StableTopK(2));
        let hits = all(query, &mut Lists::new(vec![rows]));
        let ids = hits.into_iter().map(|hit| hit.id).collect::<Vec<_>>();
        assert_eq!(ids, [key(1), key(3)]);
    }

    #[test]
    fn posting_source_failure_is_terminal_until_a_new_run() {
        let mut source = Lists::new(vec![(1..100).map(|id| posting(id, 1)).collect()]);
        source.failure = Some(Error::Source(-71));
        let mut ranker = Ranker::new(default_query(1, Mode::Ordered)).unwrap();
        let mut out = [Hit {
            id: key(0),
            score: 0.0,
        }; 2];
        assert_eq!(ranker.pull(&mut source, &mut out), Err(Error::Source(-71)));
        assert!(source.failure.is_none());
        assert_eq!(ranker.pull(&mut source, &mut out), Err(Error::Source(-71)));
        assert_eq!(ranker.query_max_score(&mut source), Err(Error::Source(-71)));
        assert_eq!(source.reads, 0);
    }

    #[test]
    fn wide_point_lookup_finishes_in_one_accumulation_window() {
        let capacity = ACCUMULATE_ROWS + 100;
        let rows = (1..=capacity).map(|id| posting(id, 1)).collect();
        let query = Query {
            lookup: Some((1..=capacity).rev().map(key).collect()),
            ..default_query(1, Mode::Accumulate)
        };
        let mut source = Lists::new(vec![rows]);
        let hits = all(query, &mut source);
        assert_eq!(hits.len(), capacity);
        assert_eq!(hits[0].id, key(capacity));
        assert!(hits[0].score > 0.0);
        assert!(hits[capacity - 1].score > 0.0);
        assert_eq!(source.seeks, 0);
    }

    #[test]
    fn lookup_preserves_misses_and_repeated_input_positions() {
        let lists = vec![vec![posting(1, 3), posting(2, 3), posting(4, 1)]];
        let query = Query {
            lookup: Some(vec![key(4), key(3), key(2), key(1), key(4)]),
            ..default_query(1, Mode::Ordered)
        };
        let actual = all(query, &mut Lists::new(lists));
        assert_eq!(
            actual.iter().map(|h| h.id).collect::<Vec<_>>(),
            [key(4), key(3), key(2), key(1), key(4)]
        );
        assert_eq!(actual[1].score, 0.0);
        assert_eq!(actual[2].score, 0.0);
        assert_eq!(actual[0].score, actual[4].score);
        assert!(actual[0].score > 0.0);
        assert!(actual[3].score > actual[0].score);
    }
}
