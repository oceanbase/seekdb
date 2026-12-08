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

use cxx::UniquePtr;
use fulltext::bm25::{CorpusStats, DocumentCount};
use fulltext::ranker::{self, DocId, Hit, MatchRule, Mode, Posting, Query, Ranker, Source, Start};
use physical_plan::FulltextSearch;
use row_data::{OwnedRow, Row, RowLayout, Value};
use sql_executor::Cursor;
use std::sync::atomic::AtomicBool;
use table_access::point_adapter;

use crate::native_bridge::ffi::{
    open_native_fulltext, NativeFulltextRequest, NativeFulltextScan, NativeIntegerRow, NativePostingStart,
};
use crate::native_catalog::{Access, Table};
use super::{check_code, ExecutionError, ReadStatement, INVALID_PHYSICAL_ROW};

struct PostingSource(UniquePtr<NativeFulltextScan>);

fn doc_id(id: u64) -> DocId {
    u128::from(id).to_be_bytes()
}

fn heap_key(id: DocId) -> u64 {
    u128::from_be_bytes(id) as u64
}

impl Source for PostingSource {
    fn corpus_stats(&mut self) -> Result<CorpusStats, ranker::Error> {
        Err(ranker::Error::Invalid)
    }

    fn document_frequency(&mut self, _term: usize) -> Result<DocumentCount, ranker::Error> {
        Err(ranker::Error::Invalid)
    }

    fn postings(&mut self, term: usize, start: Start, out: &mut [Posting])
        -> Result<(usize, bool), ranker::Error>
    {
        let (kind, after) = match start {
            Start::Continue => (NativePostingStart::Continue, 0),
            Start::Restart(None) => (NativePostingStart::Beginning, 0),
            Start::After(id) | Start::Restart(Some(id)) => (NativePostingStart::After, heap_key(id)),
        };
        let mut docs = [0; 64];
        let batch = out.len().min(docs.len());
        let mut count = 0;
        let mut end = false;
        let code = self.0.pin_mut().postings(term, kind, after, &mut docs[..batch], &mut count, &mut end);
        if code != 0 {
            return Err(ranker::Error::Source(code));
        }
        if count > batch {
            return Err(ranker::Error::Invalid);
        }
        for (slot, id) in out.iter_mut().zip(docs).take(count) {
            *slot = Posting { id: doc_id(id), frequency: 0, length: 0 };
        }
        Ok((count, end))
    }
}

struct FulltextCursor<'a> {
    source: PostingSource,
    ranker: Option<Ranker>,
    layout: &'a RowLayout,
    closed: Option<&'a AtomicBool>,
}

fn rank_error(error: ranker::Error) -> ExecutionError {
    match error {
        ranker::Error::Source(code) => ExecutionError::Engine(code),
        ranker::Error::NoMemory => ExecutionError::Engine(-4013),
        _ => INVALID_PHYSICAL_ROW,
    }
}

impl Cursor for FulltextCursor<'_> {
    type Error = ExecutionError;

    fn advance(&mut self) -> Result<Option<impl Row + '_>, ExecutionError> {
        if crate::native_connection::disconnected(self.closed) {
            return Err(ExecutionError::Engine(crate::native_connection::QUERY_INTERRUPTED));
        }
        let Some(ranker) = &mut self.ranker else { return Ok(None) };
        let mut hits = [Hit { id: [0; 16], score: 0.0 }];
        loop {
            if ranker.pull(&mut self.source, &mut hits).map_err(rank_error)? == 0 {
                return Ok(None);
            }
            let mut row = NativeIntegerRow { value: 0, is_null: false };
            let mut found = false;
            check_code(self.source.0.pin_mut().lookup(heap_key(hits[0].id), &mut row, &mut found))?;
            if found {
                let value = if row.is_null { Value::Null } else { Value::Signed(row.value) };
                return OwnedRow::new(self.layout, vec![value]).map(Some).map_err(|_| INVALID_PHYSICAL_ROW);
            }
        }
    }
}

pub(super) fn open<'a>(
    reader: &'a ReadStatement<'_, '_, '_>, table: &Table, search: &FulltextSearch,
    layout: &'a RowLayout, _count: u64,
) -> Result<impl Cursor<Error = ExecutionError> + 'a, ExecutionError> {
    let mut statement = reader.statement.borrow_mut();
    statement.validate(table, Access::Select)?;
    let request = NativeFulltextRequest {
        table: table.id(), table_version: table.version(), catalog_version: table.catalog_version(),
        index: search.index_id, index_version: search.index_version,
        projection: search.output_column, search: &search.search,
    };
    let mut code = 0;
    let owner = open_native_fulltext(point_adapter::statement(&mut statement.inner), &request, &mut code);
    check_code(code)?;
    let terms = owner.as_ref().ok_or(ExecutionError::InvalidHandle)?.terms();
    let ranker = if terms == 0 {
        None
    } else {
        Some(Ranker::new(Query {
            boosts: vec![1.0; terms], field_boost: 1.0, rule: MatchRule::Minimum(1),
            score: false, mode: Mode::Ordered, offset: 0, limit: None, lookup: None,
        }).map_err(rank_error)?)
    };
    Ok(FulltextCursor { source: PostingSource(owner), ranker, layout, closed: reader.closed })
}
