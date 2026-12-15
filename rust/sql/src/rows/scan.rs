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

use super::{Access, RelationVersion};
use catalog::{Oid, Relation};
use engine::TabletRead;
use executor::plan::{AnnSearch, FulltextSearch};
use executor::{
    AnnReader, CandidateLookup, Cursor, FulltextReader, FulltextSource, IndexReader,
    PartitionReader, PartitionedReader, ReadTypes, ScanBounds, ScanReader,
};
use fulltext::{
    bm25::{CorpusStats, DocumentCount},
    ranker::{DocId, Error as RankError, Posting, Source, Start},
};
use types::RowLayout;
use values::{RowAccess, ScalarValue};
use row_store::IndexEncoding;
use std::ops::RangeInclusive;

pub(crate) struct BaseRead {
    table: Relation,
    read: TabletRead,
}

pub(crate) enum Probe {
    Clustered,
    Secondary(TabletRead, IndexEncoding),
}

impl Access<'_> {
    fn open_base(
        &self,
        version: &RelationVersion,
        slots: Option<&[usize]>,
    ) -> error::Result<BaseRead> {
        let table = self.resolve(version)?;
        let projection = match slots {
            Some(slots) => table.codec().projection(slots)?,
            None => None,
        };
        let read = self.instance.engine().read(
            table.leaf().base.tablet,
            &self.snapshot,
            projection.as_deref(),
        )?;
        Ok(BaseRead { table, read })
    }
}

pub(super) fn scan<'a>(
    table: &'a Relation,
    read: &'a TabletRead,
    selection: ScanBounds,
) -> error::Result<crate::RowCursor<'a>> {
    let (first, last) = match selection {
        ScanBounds::Full => (None, None),
        ScanBounds::PrimaryKey(key) => (Some(key), Some(key)),
        ScanBounds::PrimaryRange { first, last } => (Some(first), Some(last)),
    };
    Ok(table.codec().scan(read, first, last)?)
}

pub(crate) struct QueryCursor<'a>(crate::RowCursor<'a>);

impl Cursor for QueryCursor<'_> {
    type Error = error::Error;

    fn advance(&mut self) -> error::Result<Option<impl RowAccess + '_>> {
        Ok(self.0.advance()?)
    }

    fn advance_into(&mut self, output: &mut values::DataChunkWriter, row_index: usize) -> error::Result<bool> {
        Ok(self.0.advance_into(output, row_index)?)
    }
}

impl ReadTypes for Access<'_> {
    type Table = RelationVersion;
    type Error = error::Error;
}

impl ScanReader for Access<'_> {
    type Storage = BaseRead;
    type Cursor<'a>
        = QueryCursor<'a>
    where
        Self: 'a;

    fn prepare(&self, table: &RelationVersion) -> error::Result<BaseRead> {
        self.open_base(table, None)
    }

    fn prepare_selected(
        &self,
        table: &RelationVersion,
        slots: &[usize],
    ) -> error::Result<BaseRead> {
        self.open_base(table, Some(slots))
    }

    fn scan<'a>(
        &'a self,
        table: &'a BaseRead,
        selection: ScanBounds,
    ) -> error::Result<QueryCursor<'a>> {
        Ok(QueryCursor(scan(&table.table, &table.read, selection)?))
    }
}

impl<'tx> IndexReader for Access<'tx> {
    type Index = Oid;
    type Probe = Probe;

    fn invalid_row() -> error::Error {
        sql_error::invalid_row()
    }

    fn prepare_index(&self, base: &BaseRead, id: &Oid) -> error::Result<Probe> {
        let target = base.table.index_target(*id)?;
        if target.tablet == base.table.leaf().base.tablet {
            return Ok(Probe::Clustered);
        }
        let read = self
            .instance
            .engine()
            .read(target.tablet, &self.snapshot, None)?;
        Ok(Probe::Secondary(read, target.encoding))
    }

    fn lookup(
        &self,
        base: &BaseRead,
        probe: &Probe,
        key: &ScalarValue,
    ) -> error::Result<impl Iterator<Item = error::Result<i64>> + use<'tx>> {
        let (read, encoding) = match probe {
            Probe::Clustered => (&base.read, IndexEncoding::PackedColumn),
            Probe::Secondary(read, encoding) => (read, *encoding),
        };
        Ok(row_store::lookup(read, encoding, key)?.map(|key| key.map_err(Into::into)))
    }
}

impl AnnReader for Access<'_> {
    fn ann(
        &self,
        _: &RelationVersion,
        _: &AnnSearch,
    ) -> error::Result<(Vec<u64>, impl CandidateLookup<Error = error::Error>)> {
        Err::<(Vec<u64>, NoIndex), _>(sql_error::unsupported())
    }
}

impl FulltextReader for Access<'_> {
    fn fulltext(
        &self,
        _: &RelationVersion,
        _: &FulltextSearch,
    ) -> error::Result<impl FulltextSource<Error = error::Error>> {
        Err::<NoIndex, _>(sql_error::unsupported())
    }
}

impl PartitionedReader for Access<'_> {
    fn worker_unavailable() -> error::Error {
        sql_error::unsupported()
    }

    fn layout(storage: &BaseRead) -> &RowLayout {
        storage.table.codec().layout()
    }
    fn snapshot<'a>(
        &'a self,
        _: &'a BaseRead,
    ) -> error::Result<impl PartitionReader<Error = error::Error> + 'a> {
        Err::<NoIndex, _>(sql_error::unsupported())
    }
}

impl PartitionReader for NoIndex {
    type Error = error::Error;
    fn open(
        &self,
        _: RangeInclusive<i64>,
    ) -> error::Result<impl Cursor<Error = error::Error> + '_> {
        Err::<QueryCursor<'_>, _>(sql_error::unsupported())
    }
}

pub(crate) struct NoIndex;

impl CandidateLookup for NoIndex {
    type Error = error::Error;
    fn lookup(&mut self, _: u64) -> error::Result<Option<ScalarValue>> {
        Err(sql_error::unsupported())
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

impl FulltextSource for NoIndex {
    type Error = error::Error;
    fn terms(&self) -> usize {
        0
    }
    fn lookup_document(&mut self, _: DocId) -> error::Result<Option<ScalarValue>> {
        Err(sql_error::unsupported())
    }
    fn rank_error(&self, _: RankError) -> error::Error {
        sql_error::unsupported()
    }
}
