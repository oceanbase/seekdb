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
use fulltext::ranker::{self, DocId, Posting, Source, Start};
use physical_plan::FulltextSearch;
use row_data::Value;
use sql_executor::FulltextSource;
use std::sync::atomic::AtomicBool;
use table_access::point_adapter;

use crate::native_bridge::ffi::{
    open_native_fulltext, NativeFulltextRequest, NativeFulltextScan, NativeIntegerRow, NativePostingStart,
};
use crate::native_catalog::{Access, Table};
use super::{check_code, ExecutionError, ReadStatement, INVALID_PHYSICAL_ROW};

struct PostingSource<'a> {
    scan: UniquePtr<NativeFulltextScan>,
    closed: Option<&'a AtomicBool>,
}

fn doc_id(id: u64) -> DocId {
    u128::from(id).to_be_bytes()
}

fn heap_key(id: DocId) -> u64 {
    u128::from_be_bytes(id) as u64
}

impl Source for PostingSource<'_> {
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
        let code = self.scan.pin_mut().postings(term, kind, after, &mut docs[..batch], &mut count, &mut end);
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

impl FulltextSource for PostingSource<'_> {
    type Error = ExecutionError;

    fn terms(&self) -> usize {
        self.scan.terms()
    }

    fn lookup_document(&mut self, id: DocId) -> Result<Option<Value>, ExecutionError> {
        let mut row = NativeIntegerRow { value: 0, is_null: false };
        let mut found = false;
        check_code(self.scan.pin_mut().lookup(heap_key(id), &mut row, &mut found))?;
        Ok(found.then(|| if row.is_null { Value::Null } else { Value::Signed(row.value) }))
    }

    fn check_cancelled(&self) -> Result<(), ExecutionError> {
        if crate::native_connection::disconnected(self.closed) {
            Err(ExecutionError::Engine(crate::native_connection::QUERY_INTERRUPTED))
        } else {
            Ok(())
        }
    }

    fn rank_error(&self, error: ranker::Error) -> ExecutionError {
        match error {
            ranker::Error::Source(code) => ExecutionError::Engine(code),
            ranker::Error::NoMemory => ExecutionError::Engine(-4013),
            _ => INVALID_PHYSICAL_ROW,
        }
    }
}

pub(super) fn open<'a>(
    reader: &'a ReadStatement<'_, '_, '_>, table: &Table, search: &FulltextSearch,
) -> Result<impl FulltextSource<Error = ExecutionError> + 'a, ExecutionError> {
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
    if owner.is_null() {
        return Err(ExecutionError::InvalidHandle);
    }
    Ok(PostingSource { scan: owner, closed: reader.closed })
}
