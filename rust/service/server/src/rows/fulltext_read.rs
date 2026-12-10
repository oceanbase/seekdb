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

use std::ops::Bound::{self, Excluded, Included, Unbounded};
use std::ops::Range;
use std::sync::Arc;

use engine_runtime::{IndexKind, Instance};
use executor::{ExecContext, FulltextReader, FulltextSource, MemoryLimit};
use fulltext::{
    bm25::{AverageLength, CorpusStats, DocumentCount},
    query::{BooleanExpression, QueryError as BooleanError, compile_boolean},
    ranker::{Block, DocId, Error as RankError, MatchRule, PointSource, Posting, Source, Start},
};
use physical_plan::FulltextSearch;
use row_data::{Value, ValueRef};
use sql_types::{CharacterSet, SqlCollation, TextCollation};
use sql_types::collation::{LikeError, LikePattern, utf8mb4::append_lowercase};
use sql_types::query::FulltextMode;
use tablet_storage::TabletRead;
use transaction::{ScanRange, Snapshot};

use super::{
    fulltext::{IndexSettings, analyze, corpus_lengths, decode_posting, document_partition, document_id, posting_key, settings, term_prefix},
    Access, NoIndex, Table,
};
use crate::session::QueryError;

struct TermStream {
    prefix: Vec<u8>,
    upper: Vec<u8>,
    last: Option<DocId>,
    blocks: Range<usize>,
}

const POSTINGS_PER_BLOCK: u64 = 256;
const MAX_CACHED_BLOCKS: usize = 512;

struct PhraseFilter {
    slots: Vec<usize>,
    pattern: Option<LikePattern>,
}

pub(super) struct PostingSource<'a> {
    table: &'a Table,
    base: Vec<TabletRead>,
    documents: Option<TabletRead>,
    index: TabletRead,
    streams: Vec<TermStream>,
    boolean: Option<Arc<BooleanExpression>>,
    phrase: Option<PhraseFilter>,
    blocks: Vec<Block>,
    cache_blocks: bool,
    control: ExecContext<'a>,
    read_error: Option<QueryError>,
}

impl FulltextReader for Access<'_> {
    fn fulltext<'a>(
        &'a self,
        table: &'a Table,
        search: &FulltextSearch,
        query: ValueRef<'_>,
        control: ExecContext<'a>,
        reserve: &mut impl FnMut(usize) -> Result<(), MemoryLimit>,
    ) -> Result<impl FulltextSource<Error = QueryError> + 'a, QueryError> {
        open_source(self.instance, &self.snapshot, table, search, query, control, reserve)
    }
}

pub(super) fn open_source<'a>(
    instance: &Instance,
    snapshot: &Snapshot,
    table: &'a Table,
    search: &FulltextSearch,
    query: ValueRef<'_>,
    control: ExecContext<'a>,
    reserve: &mut impl FnMut(usize) -> Result<(), MemoryLimit>,
) -> Result<PostingSource<'a>, QueryError> {
    let index = table
        .indexes
        .iter()
        .find(|index| {
            index.tablet.0 == search.index_id
                && table.revision == search.index_version
                && matches!(index.kind, IndexKind::Fulltext { .. })
        })
        .ok_or(QueryError::Transaction(transaction::Error::StaleSchema))?;
    let IndexSettings { slots, config, collation } = settings(table, index)?;
    let bytes = match query {
        ValueRef::Null => &[],
        ValueRef::Binary(bytes) => bytes,
        ValueRef::Text(bytes, text) => {
            let SqlCollation::Supported(source) = text.collation else {
                return Err(QueryError::Unsupported);
            };
            if source.character_set() != collation.character_set() {
                return Err(QueryError::Unsupported);
            }
            bytes
        }
        _ => return Err(scalar::Error::TypeMismatch.into()),
    };
    let (streams, boolean) = match search.mode {
        FulltextMode::Natural | FulltextMode::Phrase => {
            let terms = analyze(config, bytes, collation, control, &mut *reserve)?.terms;
            (term_streams(terms.iter().map(|term| term.bytes.as_slice()), collation, control, reserve)?, None)
        }
        FulltextMode::Boolean => {
            let lowered = lower_boolean_input(collation, bytes, reserve)?;
            let query = compile_boolean(&lowered).map_err(|error| match error {
                BooleanError::Syntax => QueryError::Syntax,
                BooleanError::NoMemory => MemoryLimit.into(),
                BooleanError::InvalidBoost => QueryError::Unsupported,
            })?;
            if let Some(expression) = &query.boolean {
                reserve(expression.heap_bytes().ok_or(MemoryLimit)?)?;
            }
            let terms = query.terms.iter().map(|term| &query.bytes[term.bytes.clone()]);
            (term_streams(terms, collation, control, reserve)?, query.boolean)
        }
        _ => return Err(QueryError::Unsupported),
    };

    let phrase = if search.mode == FulltextMode::Phrase {
        let pattern = if matches!(query, ValueRef::Null) {
            None
        } else {
            let length = bytes.len().checked_add(2).ok_or(MemoryLimit)?;
            let pattern_bytes = LikePattern::allocation_bytes(length).ok_or(MemoryLimit)?;
            reserve(length.checked_add(pattern_bytes).ok_or(MemoryLimit)?)?;
            let mut raw = Vec::new();
            raw.try_reserve_exact(length).map_err(|_| MemoryLimit)?;
            raw.push(b'%');
            raw.extend_from_slice(bytes);
            raw.push(b'%');
            let pattern = LikePattern::compile(collation, &raw, Some(u32::from(b'\\')))
                .map_err(|error| match error {
                    LikeError::InvalidEncoding => QueryError::Syntax,
                    LikeError::Allocation => MemoryLimit.into(),
                })?;
            Some(pattern)
        };
        Some(PhraseFilter { slots, pattern })
    } else {
        None
    };
    let tablets = instance.tablets();
    let base = table.base_tablets.iter().map(|&id| tablets.pin_read(id, snapshot))
        .collect::<Result<_, _>>().map_err(QueryError::tablet)?;
    let documents = table.document_mapping.map(|tablet| tablets.pin_read(tablet, snapshot))
        .transpose().map_err(QueryError::tablet)?;
    let index = tablets
        .pin_read(index.tablet, snapshot)
        .map_err(QueryError::tablet)?;
    Ok(PostingSource {
        table,
        base,
        documents,
        index,
        streams,
        boolean,
        phrase,
        blocks: Vec::new(),
        cache_blocks: false,
        control,
        read_error: None,
    })
}

fn lower_boolean_input(
    collation: TextCollation, bytes: &[u8],
    reserve: &mut impl FnMut(usize) -> Result<(), MemoryLimit>,
) -> Result<Vec<u8>, QueryError> {
    if collation.character_set() != CharacterSet::Utf8mb4 {
        return Err(QueryError::Unsupported);
    }
    std::str::from_utf8(bytes).map_err(|_| QueryError::Syntax)?;
    reserve(bytes.len())?;
    let mut lowered = Vec::new();
    lowered.try_reserve_exact(bytes.len()).map_err(|_| MemoryLimit)?;
    append_lowercase(&mut lowered, bytes);
    Ok(lowered)
}

fn term_streams<'a>(
    terms: impl ExactSizeIterator<Item = &'a [u8]>, collation: TextCollation,
    control: ExecContext<'_>, reserve: &mut impl FnMut(usize) -> Result<(), MemoryLimit>,
) -> Result<Vec<TermStream>, QueryError> {
    reserve(terms.len().checked_mul(size_of::<TermStream>()).ok_or(MemoryLimit)?)?;
    let mut streams = Vec::new();
    streams.try_reserve_exact(terms.len()).map_err(|_| MemoryLimit)?;
    for term in terms {
        control.check()?;
        let prefix = term_prefix(collation, term)?;
        let upper_length = prefix.len().checked_add(16).ok_or(MemoryLimit)?;
        reserve(prefix.capacity().checked_add(upper_length).ok_or(MemoryLimit)?)?;
        let mut upper = Vec::new();
        upper.try_reserve_exact(upper_length).map_err(|_| MemoryLimit)?;
        upper.extend_from_slice(&prefix);
        upper.extend_from_slice(&[u8::MAX; 16]);
        streams.push(TermStream { prefix, upper, last: None, blocks: 0..0 });
    }
    Ok(streams)
}

impl PostingSource<'_> {
    fn source_error(&mut self, error: QueryError) -> RankError {
        self.read_error = Some(error);
        RankError::Source(-1)
    }

    fn count_term(&mut self, term: usize, mut groups: Option<&mut [DocumentCount]>) -> Result<DocumentCount, QueryError> {
        if let Some(counts) = &mut groups {
            counts.fill(DocumentCount::Exact(0));
        }
        let stream = self.streams.get_mut(term).ok_or(QueryError::InvalidRow)?;
        let cached_bounds = self.cache_blocks && self.blocks.len() < MAX_CACHED_BLOCKS;
        if groups.is_none() && !cached_bounds {
            return count_documents(&self.index, Included(&stream.prefix), Included(&stream.upper), self.control);
        }
        let range = ScanRange {
            lower: Included(&stream.prefix),
            upper: Included(&stream.upper),
            reverse: false,
            limit: usize::MAX,
        };
        let mut count = 0;
        let first = self.blocks.len();
        let mut summary: Option<Block> = None;
        for row in self.index.scan(range)? {
            self.control.check()?;
            let (key, row) = row?;
            count += 1;
            let use_bound = cached_bounds && self.blocks.len() < MAX_CACHED_BLOCKS;
            if groups.is_none() && !use_bound { continue; }
            let key = key.strip_prefix(stream.prefix.as_slice()).ok_or(QueryError::InvalidRow)?;
            let posting = decode_posting(key, &row.value)?;
            if let Some(counts) = &mut groups {
                let group = document_partition(posting.id, counts.len())?;
                counts[group] = DocumentCount::Exact(counts[group].value() + 1);
            }
            if use_bound {
                if let Some(block) = &mut summary {
                    block.extend(posting);
                } else {
                    summary = Some(Block::from_posting(posting));
                }
                if count % POSTINGS_PER_BLOCK == 0 {
                    self.blocks.extend(summary.take());
                }
            }
        }
        self.blocks.extend(summary);
        stream.blocks = first..self.blocks.len();
        Ok(DocumentCount::Exact(count))
    }

    fn read_postings(
        &mut self,
        term: usize,
        start: Start,
        out: &mut [Posting],
    ) -> Result<(usize, bool), QueryError> {
        let stream = self.streams.get_mut(term).ok_or(QueryError::InvalidRow)?;
        let after = match start {
            Start::Continue => stream.last,
            Start::Restart(after) => after,
            Start::After(id) => Some(id),
        };
        let lower_key;
        let lower = if let Some(id) = after {
            lower_key = [stream.prefix.as_slice(), posting_key(id).as_ref()].concat();
            Excluded(lower_key.as_slice())
        } else {
            Included(stream.prefix.as_slice())
        };
        self.control.check()?;
        let mut scan = self
            .index
            .scan(ScanRange {
                lower,
                upper: Included(&stream.upper),
                reverse: false,
                limit: if self.table.selected_leaves.is_some() { usize::MAX } else { out.len() },
            })
            .map_err(QueryError::tablet)?;

        stream.last = after;
        for (count, posting) in out.iter_mut().enumerate() {
            loop {
                self.control.check()?;
                let Some((key, row)) = scan.next().transpose().map_err(QueryError::tablet)? else {
                    return Ok((count, true));
                };
                let key_tail = key
                    .strip_prefix(stream.prefix.as_slice())
                    .ok_or(QueryError::InvalidRow)?;
                let candidate = decode_posting(key_tail, &row.value)?;
                stream.last = Some(candidate.id);
                if self.table.selected_leaves.is_none()
                    || self.table.leaf_selected(self.table.partition_of_document(candidate.id)?)
                {
                    *posting = candidate;
                    break;
                }
            }
        }
        Ok((out.len(), false))
    }
}

fn count_documents(
    tablet: &TabletRead,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
    control: ExecContext<'_>,
) -> Result<DocumentCount, QueryError> {
    let (count, complete) = tablet.count_range_rows_with(lower, upper, usize::MAX, || {
        control.check().map_err(QueryError::from)
    })?;
    if !complete {
        return Err(QueryError::InvalidRow);
    }
    Ok(DocumentCount::Exact(count as u64))
}

impl Source for PostingSource<'_> {
    fn corpus_stats(&mut self) -> Result<CorpusStats, RankError> {
        let mut out = [CorpusStats {
            document_count: DocumentCount::Exact(0),
            average_length: AverageLength::Default,
        }];
        self.group_statistics(&mut out)?;
        Ok(out[0])
    }

    fn document_frequency(&mut self, term: usize) -> Result<DocumentCount, RankError> {
        self.count_term(term, None).map_err(|error| self.source_error(error))
    }

    fn scoring_groups(&self) -> usize {
        self.base.len()
    }

    fn scoring_group(&self, id: DocId) -> Result<usize, RankError> {
        self.table.partition_of_document(id).map_err(|_| RankError::Invalid)
    }

    fn group_statistics(&mut self, out: &mut [CorpusStats]) -> Result<(), RankError> {
        let result = (|| {
            if out.len() != self.base.len() {
                return Err(QueryError::InvalidRow);
            }
            let lengths = corpus_lengths(&self.index, self.base.len())?;
            for (ordinal, (stats, base)) in out.iter_mut().zip(&self.base).enumerate() {
                let document_count = count_documents(base, Unbounded, Unbounded, self.control)?;
                let average_length = match (&lengths, document_count.value()) {
                    (Some(lengths), count) if count != 0 => {
                        AverageLength::Estimated(lengths.tokens(ordinal) as f64 / count as f64)
                    }
                    _ => AverageLength::Default,
                };
                *stats = CorpusStats { document_count, average_length };
            }
            Ok(())
        })();
        result.map_err(|error| self.source_error(error))
    }

    fn group_frequencies(&mut self, term: usize, out: &mut [DocumentCount]) -> Result<(), RankError> {
        if out.len() != self.base.len() {
            return Err(RankError::Invalid);
        }
        self.count_term(term, Some(out)).map(|_| ()).map_err(|error| self.source_error(error))
    }

    fn block(&mut self, term: usize, id: DocId) -> Result<Option<Block>, RankError> {
        let stream = self.streams.get(term).ok_or(RankError::Invalid)?;
        let blocks = &self.blocks[stream.blocks.clone()];
        let block = blocks.partition_point(|block| block.last < id);
        Ok(blocks.get(block).filter(|block| block.first <= id).copied())
    }

    fn postings(
        &mut self,
        term: usize,
        start: Start,
        out: &mut [Posting],
    ) -> Result<(usize, bool), RankError> {
        self.read_postings(term, start, out).map_err(|error| self.source_error(error))
    }
}

impl PointSource for PostingSource<'_> {
    fn posting(&mut self, term: usize, id: DocId) -> Result<Option<Posting>, RankError> {
        let read = (|| -> Result<_, QueryError> {
            self.control.check()?;
            let stream = self.streams.get(term).ok_or(QueryError::InvalidRow)?;
            let primary = posting_key(id);
            let primary = primary.as_ref();
            let mut key = Vec::new();
            key.try_reserve_exact(stream.prefix.len() + primary.len()).map_err(|_| MemoryLimit)?;
            key.extend_from_slice(&stream.prefix);
            key.extend_from_slice(primary);
            let row = self.index.get_many(&[&key])?.pop().flatten();
            row.map(|row| decode_posting(primary, &row.value)).transpose()
        })();
        read.map_err(|error| self.source_error(error))
    }
}

impl FulltextSource for PostingSource<'_> {
    type Error = QueryError;

    fn terms(&self) -> usize {
        self.streams.len()
    }

    fn match_rule(&self) -> MatchRule {
        self.boolean.as_ref().map_or(MatchRule::Minimum(1), |query| MatchRule::Boolean(Arc::clone(query)))
    }

    fn reserve_block_bounds(&mut self, reserve: &mut dyn FnMut(usize) -> Result<(), MemoryLimit>) {
        self.cache_blocks = reserve(MAX_CACHED_BLOCKS * size_of::<Block>()).is_ok()
            && self.blocks.try_reserve_exact(MAX_CACHED_BLOCKS).is_ok();
    }

    fn phrase_match(&self, row: &[Value]) -> Result<Option<bool>, QueryError> {
        let Some(phrase) = &self.phrase else { return Ok(Some(true)) };
        let Some(pattern) = &phrase.pattern else { return Ok(None) };
        let mut has_null = false;
        for &slot in &phrase.slots {
            match row.get(slot) {
                Some(Value::Null) => has_null = true,
                Some(Value::Text(bytes, _)) => {
                    if pattern.matches(bytes, || self.control.check().map_err(QueryError::from))? {
                        return Ok(Some(true));
                    }
                }
                _ => return Err(QueryError::InvalidRow),
            }
        }
        Ok((!has_null).then_some(false))
    }

    fn row_document_id(&self, row: &[Value]) -> Result<Option<DocId>, QueryError> {
        if self.table.primary.columns().iter().any(|&slot| matches!(row.get(slot), Some(Value::Null))) {
            return Ok(None);
        }
        let id = if self.documents.is_some() {
            document_id(self.table.posting_suffix(row, &[])?)?
        } else {
            document_id(self.table.primary_key(row)?.as_ref())?
        };
        Ok(Some(id))
    }

    fn lookup_document(&mut self, id: DocId) -> Result<Option<Vec<Value>>, QueryError> {
        self.control.check()?;
        let posting = posting_key(id);
        let mapped;
        let primary = if let Some(documents) = &self.documents {
            let Some(row) = documents.get_many(&[posting.as_ref()])?.pop().flatten() else {
                return Ok(None);
            };
            mapped = row.value;
            mapped.as_ref()
        } else {
            posting.as_ref()
        };
        let ordinal = self.table.partition_of_document(id)?;
        if !self.table.leaf_selected(ordinal) {
            return Ok(None);
        }
        let base = self.base.get(ordinal).ok_or(QueryError::InvalidRow)?;
        let mut rows = base.get_many(&[primary]).map_err(QueryError::tablet)?;
        let Some(row) = rows.pop().flatten() else { return Ok(None) };
        let row = self.table.decode(&row.value)?;
        Ok((self.phrase_match(row.values())? == Some(true)).then(|| row.into_values()))
    }

    fn rank_error(&self, error: RankError) -> QueryError {
        match error {
            RankError::Source(_) => self.read_error.clone().unwrap_or(QueryError::InvalidRow),
            RankError::NoMemory => MemoryLimit.into(),
            _ => QueryError::InvalidRow,
        }
    }
}

impl Source for NoIndex {
    fn corpus_stats(&mut self) -> Result<CorpusStats, RankError> {
        Err(RankError::Invalid)
    }

    fn document_frequency(&mut self, _: usize) -> Result<DocumentCount, RankError> {
        Err(RankError::Invalid)
    }

    fn postings(
        &mut self,
        _: usize,
        _: Start,
        _: &mut [Posting],
    ) -> Result<(usize, bool), RankError> {
        Err(RankError::Invalid)
    }
}

impl PointSource for NoIndex {
    fn posting(&mut self, _: usize, _: DocId) -> Result<Option<Posting>, RankError> {
        Err(RankError::Invalid)
    }
}

impl FulltextSource for NoIndex {
    type Error = QueryError;

    fn terms(&self) -> usize {
        0
    }

    fn lookup_document(&mut self, _: DocId) -> Result<Option<Vec<Value>>, QueryError> {
        Err(QueryError::Unsupported)
    }

    fn rank_error(&self, _: RankError) -> QueryError {
        QueryError::Unsupported
    }
}
