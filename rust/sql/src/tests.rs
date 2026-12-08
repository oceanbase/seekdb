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

use std::{num::NonZeroUsize, ops::RangeInclusive};

use catalog_metadata::{Column, ColumnType, ColumnVisibility, Table};
use executor::{CandidateLookup, Cursor, FulltextSource, PartitionReader, StatementReader};
use fulltext::{bm25::{CorpusStats, DocumentCount}, ranker::{DocId, Error as RankError, Posting, Source, Start}};
use optimizer::FulltextIndex;
use parser::{ParseMode, SqlMode, StackBounds, query::NamedTable};
use physical_plan::{AnnSearch, FulltextSearch, RowSelection};
use row_data::{ColumnDesc, OwnedRow, Row, RowLayout, Value};
use sql_types::{IntegerType, IntegerWidth, SqlType, column::{BINARY_COLLATION, ScalarType}};

use crate::{prepare_select, QueryError, ReadCatalog, ReadTable};

#[derive(Debug, Clone)]
struct StorageError;

impl From<scalar::Error> for StorageError {
    fn from(_: scalar::Error) -> Self { Self }
}

struct LocalCatalog;
impl ReadCatalog for LocalCatalog {
    type Table = ();
    type Index = ();
    type Error = StorageError;

    fn resolve(&mut self, source: &NamedTable<'_>) -> Result<ReadTable<()>, QueryError<StorageError>> {
        assert_eq!(source.name.as_text(), b"sample");
        Ok(ReadTable {
            handle: (),
            database: b"test".to_vec(),
            name: b"sample".to_vec(),
            columns: Table {
                id: 1,
                version: 1,
                has_triggers: false,
                columns: vec![Column {
                    id: 16,
                    name: b"id".to_vec(),
                    visibility: ColumnVisibility::Visible,
                    not_null_for_read: true,
                    auto_increment: false,
                    generated: false,
                    ty: ColumnType {
                        scalar: ScalarType::Integer(IntegerType::Signed(IntegerWidth::Bits32)),
                        nullable: false, precision: 11, scale: 0, length: 11, length_in_characters: false,
                        collation: BINARY_COLLATION,
                    },
                }],
            },
            slots: vec![16],
            primary_key: Some(16),
            ann_indexes: vec![],
            ordinary_columns: true,
            fulltext_columns: false,
        })
    }

    fn require_base_storage(&mut self, _: &()) -> Result<(), StorageError> { Ok(()) }

    fn fulltext_indexes(&mut self, _: &()) -> Result<Vec<FulltextIndex>, StorageError> {
        panic!("point read must not open a fulltext index")
    }

    fn find_index<V>(
        &mut self, _: &(), _: u64, _: impl Fn(&[u8]) -> bool, _: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<((), V)>, StorageError> {
        panic!("primary key lookup must not open a secondary index")
    }
}

struct PointCursor<'a> {
    layout: &'a RowLayout,
    key: Option<i64>,
}

impl Cursor for PointCursor<'_> {
    type Error = StorageError;
    fn advance(&mut self) -> Result<Option<impl Row + '_>, StorageError> {
        Ok(self.key.take().map(|key| OwnedRow::new(self.layout, vec![Value::Signed(key)]).unwrap()))
    }
}

struct PointReader;

impl StatementReader for PointReader {
    type Table = ();
    type Storage = RowLayout;
    type Index = ();
    type Cursor<'a> = PointCursor<'a>;
    type Error = StorageError;
    const INVALID_ROW: StorageError = StorageError;
    const WORKER_UNAVAILABLE: StorageError = StorageError;

    fn prepare(&mut self, _: &()) -> Result<RowLayout, StorageError> {
        Ok(RowLayout::new(vec![ColumnDesc {
            ty: SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits32)), nullable: false,
        }]))
    }

    fn layout(storage: &RowLayout) -> &RowLayout { storage }

    fn scan<'a>(&'a self, layout: &'a RowLayout, selection: RowSelection) -> Result<PointCursor<'a>, StorageError> {
        let RowSelection::PrimaryKey(key) = selection else { panic!("expected a primary key lookup") };
        Ok(PointCursor { layout, key: Some(key) })
    }

    fn lookup<'a>(&'a self, _: &'a RowLayout, _: &'a (), _: &Value) -> Result<PointCursor<'a>, StorageError> {
        panic!("unexpected index lookup")
    }

    fn ann(&self, _: &(), _: &AnnSearch, _: u64) -> Result<(Vec<u64>, impl CandidateLookup<Error = StorageError>), StorageError> {
        Err::<(Vec<u64>, Self), _>(StorageError)
    }

    fn fulltext(&self, _: &(), _: &FulltextSearch) -> Result<impl FulltextSource<Error = StorageError>, StorageError> {
        Err::<Self, _>(StorageError)
    }

    fn snapshot(&self, _: &RowLayout) -> Result<impl PartitionReader<Error = StorageError>, StorageError> {
        Err::<Self, _>(StorageError)
    }
}

impl CandidateLookup for PointReader {
    type Error = StorageError;
    fn lookup(&mut self, _: u64) -> Result<Option<Value>, StorageError> { Err(StorageError) }
    fn check_cancelled(&self) -> Result<(), StorageError> { Err(StorageError) }
}

impl PartitionReader for PointReader {
    type Error = StorageError;
    fn open(&self, _: RangeInclusive<i64>) -> Result<impl Cursor<Error = StorageError> + '_, StorageError> {
        Err::<PointCursor<'_>, _>(StorageError)
    }
}

impl Source for PointReader {
    fn corpus_stats(&mut self) -> Result<CorpusStats, RankError> { panic!("unexpected fulltext read") }
    fn document_frequency(&mut self, _: usize) -> Result<DocumentCount, RankError> { panic!("unexpected fulltext read") }
    fn postings(&mut self, _: usize, _: Start, _: &mut [Posting]) -> Result<(usize, bool), RankError> {
        panic!("unexpected fulltext read")
    }
}

impl FulltextSource for PointReader {
    type Error = StorageError;
    fn terms(&self) -> usize { panic!("unexpected fulltext read") }
    fn lookup_document(&mut self, _: DocId) -> Result<Option<Value>, StorageError> { Err(StorageError) }
    fn check_cancelled(&self) -> Result<(), StorageError> { Err(StorageError) }
    fn rank_error(&self, _: RankError) -> StorageError { StorageError }
}

#[test]
fn internal_select_delivers_typed_rows_with_the_bound_column_name() {
    let source = b"SELECT id + 1 AS n FROM sample WHERE id = 7";
    let parsed = parser::parse(source, SqlMode::default(), ParseMode::Sql, StackBounds {
        low: 0, high: usize::MAX,
    }).unwrap_or_else(|_| panic!("failed to parse SELECT"));
    let plan = prepare_select(b"test", parsed.root(), source, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("failed to plan SELECT"));
    let mut values = Vec::new();
    let columns = plan.execute(&mut PointReader, NonZeroUsize::new(1).unwrap(), |columns, batch| {
        assert_eq!(columns[0].name, b"n");
        values.extend(batch);
        Ok(())
    }).unwrap();
    assert_eq!(columns[0].name, b"n");
    assert_eq!(values, [vec![Value::Signed(8)]]);
}
