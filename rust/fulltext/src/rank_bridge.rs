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

use std::pin::Pin;

use crate::{
    bm25::{AverageLength, CorpusStats, DocumentCount},
    ranker::{self, Boolean, MatchRule, Mode, Occurrence, Query, Ranker, Source, Start},
};

#[cxx::bridge(namespace = "oceanbase::fulltext")]
mod ffi {
    #[derive(Clone, Copy)]
    struct DocKey {
        bytes: [u8; 16],
    }

    #[derive(Clone, Copy)]
    struct Posting {
        id: DocKey,
        frequency: u64,
        length: u64,
    }

    #[derive(Clone, Copy)]
    struct Block {
        first: DocKey,
        last: DocKey,
        reference_frequency: u64,
        reference_length: u64,
        available: bool,
    }

    #[derive(Clone, Copy)]
    struct Hit {
        id: DocKey,
        score: f64,
    }

    enum ScanStart {
        Continue,
        Restart,
        RestartAfter,
        After,
    }

    enum RankMode {
        Ordered,
        TopK,
        Accumulate,
    }

    struct RankOptions {
        mode: RankMode,
        scored: bool,
        lookup: bool,
        top_k: usize,
        field_boost: f64,
        minimum_match: usize,
        offset: usize,
        has_limit: bool,
        limit: usize,
    }

    struct BooleanNode {
        term: i32,
        children: u32,
        occurrence: u8,
    }

    struct Corpus {
        count: u64,
        count_exact: bool,
        average_length: f64,
        average_estimated: bool,
    }

    struct Count {
        value: u64,
        exact: bool,
    }

    struct ReadResult {
        count: usize,
        end: bool,
    }

    enum RankCode {
        Ok,
        Invalid,
        NoMemory,
        Source,
    }

    struct RankStatus {
        code: RankCode,
        source_error: i32,
    }

    impl Vec<DocKey> {}
    impl Vec<BooleanNode> {}

    unsafe extern "C++" {
        include!("rust/fulltext/include/posting_source.h");

        type PostingSource;

        fn corpus_stats(self: Pin<&mut PostingSource>, out: &mut Corpus) -> i32;
        fn document_frequency(self: Pin<&mut PostingSource>, term: usize, out: &mut Count) -> i32;
        fn read_postings(
            self: Pin<&mut PostingSource>,
            term: usize,
            start: ScanStart,
            after: DocKey,
            out: &mut [Posting],
            result: &mut ReadResult,
        ) -> i32;
        fn read_block(
            self: Pin<&mut PostingSource>,
            term: usize,
            id: DocKey,
            out: &mut Block,
        ) -> i32;
        fn filter_hits(self: Pin<&mut PostingSource>, hits: &[Hit], passed: &mut [u8]) -> i32;
    }

    extern "Rust" {
        type Ranking;

        fn new_ranking(
            options: RankOptions,
            boosts: &[f64],
            boolean: &[BooleanNode],
            keys: &[DocKey],
            status: &mut RankStatus,
        ) -> Box<Ranking>;
        fn pull_ranking(
            self: &mut Ranking,
            source: Pin<&mut PostingSource>,
            out: &mut [Hit],
            count: &mut usize,
        ) -> RankStatus;
        fn max_query_score(
            self: &mut Ranking,
            source: Pin<&mut PostingSource>,
            score: &mut f64,
        ) -> RankStatus;
    }
}

use ffi::{DocKey, RankCode, RankStatus};

const EMPTY_KEY: DocKey = DocKey { bytes: [0; 16] };
const EMPTY_POSTING: ffi::Posting = ffi::Posting {
    id: EMPTY_KEY,
    frequency: 0,
    length: 0,
};
const EMPTY_HIT: ffi::Hit = ffi::Hit {
    id: EMPTY_KEY,
    score: 0.0,
};
const BATCH_ROWS: usize = 64;

struct Adapter<'a>(Pin<&'a mut ffi::PostingSource>);

fn check(status: i32) -> Result<(), ranker::Error> {
    if status == 0 {
        Ok(())
    } else {
        Err(ranker::Error::Source(status))
    }
}

fn document_count(value: u64, exact: bool) -> DocumentCount {
    if exact {
        DocumentCount::Exact(value)
    } else {
        DocumentCount::Estimated(value)
    }
}

impl Source for Adapter<'_> {
    fn corpus_stats(&mut self) -> Result<CorpusStats, ranker::Error> {
        let mut out = ffi::Corpus {
            count: 0,
            count_exact: false,
            average_length: 0.0,
            average_estimated: false,
        };
        check(self.0.as_mut().corpus_stats(&mut out))?;
        Ok(CorpusStats {
            document_count: document_count(out.count, out.count_exact),
            average_length: if out.average_estimated {
                AverageLength::Estimated(out.average_length)
            } else {
                AverageLength::Default
            },
        })
    }

    fn document_frequency(&mut self, term: usize) -> Result<DocumentCount, ranker::Error> {
        let mut out = ffi::Count {
            value: 0,
            exact: false,
        };
        check(self.0.as_mut().document_frequency(term, &mut out))?;
        Ok(document_count(out.value, out.exact))
    }

    fn postings(
        &mut self,
        term: usize,
        start: Start,
        out: &mut [ranker::Posting],
    ) -> Result<(usize, bool), ranker::Error> {
        let (command, id) = match start {
            Start::Continue => (ffi::ScanStart::Continue, EMPTY_KEY),
            Start::Restart(None) => (ffi::ScanStart::Restart, EMPTY_KEY),
            Start::Restart(Some(bytes)) => (ffi::ScanStart::RestartAfter, DocKey { bytes }),
            Start::After(bytes) => (ffi::ScanStart::After, DocKey { bytes }),
        };
        let mut rows = [EMPTY_POSTING; BATCH_ROWS];
        let capacity = rows.len().min(out.len());
        let mut result = ffi::ReadResult {
            count: 0,
            end: false,
        };
        check(self.0.as_mut().read_postings(
            term,
            command,
            id,
            &mut rows[..capacity],
            &mut result,
        ))?;
        let rows = rows[..capacity]
            .get(..result.count)
            .ok_or(ranker::Error::Invalid)?;
        for (src, dst) in rows.iter().zip(out) {
            *dst = ranker::Posting {
                id: src.id.bytes,
                frequency: src.frequency,
                length: src.length,
            };
        }
        Ok((result.count, result.end))
    }

    fn block(
        &mut self,
        term: usize,
        id: ranker::DocId,
    ) -> Result<Option<ranker::Block>, ranker::Error> {
        let mut out = ffi::Block {
            first: EMPTY_KEY,
            last: EMPTY_KEY,
            reference_frequency: 0,
            reference_length: 0,
            available: false,
        };
        check(
            self.0
                .as_mut()
                .read_block(term, DocKey { bytes: id }, &mut out),
        )?;
        Ok(out.available.then_some(ranker::Block {
            first: out.first.bytes,
            last: out.last.bytes,
            reference_frequency: out.reference_frequency,
            reference_length: out.reference_length,
        }))
    }

    fn filter(&mut self, hits: &[ranker::Hit], passed: &mut [u8]) -> Result<(), ranker::Error> {
        if hits.len() > BATCH_ROWS {
            return Err(ranker::Error::Invalid);
        }
        let mut rows = [EMPTY_HIT; BATCH_ROWS];
        for (src, dst) in hits.iter().zip(&mut rows) {
            *dst = ffi::Hit {
                id: DocKey { bytes: src.id },
                score: src.score,
            };
        }
        check(self.0.as_mut().filter_hits(&rows[..hits.len()], passed))
    }
}

impl From<Result<(), ranker::Error>> for RankStatus {
    fn from(result: Result<(), ranker::Error>) -> Self {
        let (code, source_error) = match result {
            Ok(()) => (RankCode::Ok, 0),
            Err(ranker::Error::Invalid) => (RankCode::Invalid, 0),
            Err(ranker::Error::NoMemory) => (RankCode::NoMemory, 0),
            Err(ranker::Error::Source(code)) => (RankCode::Source, code),
        };
        Self { code, source_error }
    }
}

fn read_boolean(
    nodes: &mut &[ffi::BooleanNode],
    depth: usize,
) -> Result<(Occurrence, Boolean), ranker::Error> {
    if depth >= 256 {
        return Err(ranker::Error::Invalid);
    }
    let (node, rest) = nodes.split_first().ok_or(ranker::Error::Invalid)?;
    *nodes = rest;
    let occurrence = match node.occurrence {
        0 => Occurrence::Optional,
        1 => Occurrence::Required,
        2 => Occurrence::Excluded,
        3 => Occurrence::Alternative,
        _ => return Err(ranker::Error::Invalid),
    };
    let value = if node.term >= 0 {
        if node.children != 0 {
            return Err(ranker::Error::Invalid);
        }
        Boolean::Term(node.term as usize)
    } else {
        if node.children as usize > nodes.len() {
            return Err(ranker::Error::Invalid);
        }
        let mut children = ranker::reserved(node.children as usize)?;
        for _ in 0..node.children {
            children.push(read_boolean(nodes, depth + 1)?);
        }
        Boolean::Group(children)
    };
    Ok((occurrence, value))
}

pub struct Ranking(Option<Ranker>);

fn build_ranking(
    options: ffi::RankOptions,
    boosts: &[f64],
    mut boolean: &[ffi::BooleanNode],
    keys: &[DocKey],
) -> Result<Ranker, ranker::Error> {
    let rule = if boolean.is_empty() {
        MatchRule::Minimum(options.minimum_match)
    } else {
        let (_, tree) = read_boolean(&mut boolean, 0)?;
        if !boolean.is_empty() {
            return Err(ranker::Error::Invalid);
        }
        MatchRule::Boolean(tree)
    };
    let mode = match options.mode {
        ffi::RankMode::Ordered => Mode::Ordered,
        ffi::RankMode::TopK => Mode::TopK(options.top_k),
        ffi::RankMode::Accumulate => Mode::Accumulate,
        _ => return Err(ranker::Error::Invalid),
    };
    let mut weights = ranker::reserved(boosts.len())?;
    weights.extend_from_slice(boosts);
    let lookup = if options.lookup {
        let mut ids = ranker::reserved(keys.len())?;
        ids.extend(keys.iter().map(|key| key.bytes));
        Some(ids)
    } else {
        None
    };
    Ranker::new(Query {
        boosts: weights,
        field_boost: options.field_boost,
        rule,
        score: options.scored,
        mode,
        offset: options.offset,
        limit: options.has_limit.then_some(options.limit),
        lookup,
    })
}

fn new_ranking(
    options: ffi::RankOptions,
    boosts: &[f64],
    boolean: &[ffi::BooleanNode],
    keys: &[DocKey],
    status: &mut RankStatus,
) -> Box<Ranking> {
    let ranking = build_ranking(options, boosts, boolean, keys);
    *status = ranking.as_ref().map(|_| ()).map_err(|&error| error).into();
    Box::new(Ranking(ranking.ok()))
}

impl Ranking {
    fn pull_ranking(
        &mut self,
        source: Pin<&mut ffi::PostingSource>,
        out: &mut [ffi::Hit],
        count: &mut usize,
    ) -> RankStatus {
        let mut rows = [ranker::Hit {
            id: [0; 16],
            score: 0.0,
        }; BATCH_ROWS];
        *count = 0;
        let result = self
            .0
            .as_mut()
            .ok_or(ranker::Error::Invalid)
            .and_then(|ranker| {
                let mut source = Adapter(source);
                while *count < out.len() {
                    let capacity = rows.len().min(out.len() - *count);
                    let read = ranker.pull(&mut source, &mut rows[..capacity])?;
                    for (src, dst) in rows[..read].iter().zip(&mut out[*count..]) {
                        *dst = ffi::Hit {
                            id: DocKey { bytes: src.id },
                            score: src.score,
                        };
                    }
                    *count += read;
                    if read < capacity {
                        break;
                    }
                }
                Ok(())
            });
        if result.is_err() {
            *count = 0;
        }
        result.into()
    }

    fn max_query_score(
        &mut self,
        source: Pin<&mut ffi::PostingSource>,
        score: &mut f64,
    ) -> RankStatus {
        self.0
            .as_mut()
            .ok_or(ranker::Error::Invalid)
            .and_then(|ranker| ranker.query_max_score(&mut Adapter(source)))
            .map(|value| *score = value)
            .into()
    }
}
