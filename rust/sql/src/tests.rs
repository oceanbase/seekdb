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
    num::NonZeroUsize,
    ops::RangeInclusive,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use catalog_metadata::{Column, ColumnVisibility, FulltextIndex, Table};
use executor::{
    AnnReader, CandidateLookup, Cursor, FulltextReader, FulltextSource, IndexReader,
    PartitionReader, PartitionedReader, ExecContext, ReadInterruption, ReadTypes, ScanBounds, ScanReader,
};
use fulltext::{bm25::{CorpusStats, DocumentCount}, ranker::{DocId, Error as RankError, Posting, Source, Start}};
use executor::plan::{AnnSearch, FulltextSearch};
use types::{ColumnDesc, RowLayout};
use values::{Row, RowAccess, ScalarValue, ScalarValueView};
use types::LogicalType;

use crate::{parse_statement, prepare_select, StatementError, ReadCatalog, ReadTable, StackBounds, Statement,
    TableReference};

#[derive(Debug, Clone, Eq, PartialEq)]
enum StorageError {
    AccessDenied,
    Storage,
    Interrupted(ReadInterruption),
    MemoryLimit,
}

impl From<scalar::Error> for StorageError {
    fn from(_: scalar::Error) -> Self { Self::Storage }
}

impl From<ReadInterruption> for StorageError {
    fn from(error: ReadInterruption) -> Self { Self::Interrupted(error) }
}

impl From<executor::MemoryLimit> for StorageError {
    fn from(_: executor::MemoryLimit) -> Self { Self::MemoryLimit }
}

struct LocalCatalog;
impl ReadCatalog for LocalCatalog {
    type Metadata = bool;
    type Table = ();
    type Index = ();
    type Error = StorageError;

    fn lookup_table(&mut self, source: TableReference<'_>) -> Result<ReadTable<bool>, StatementError<StorageError>> {
        assert!(matches!(source.name, b"sample" | b"protected"));
        Ok(ReadTable {
            handle: source.name == b"sample",
            database: b"test".to_vec(),
            name: source.name.to_vec(),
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
                    column_type: types::ColumnDesc::new(LogicalType::I32, false),
                    width: catalog_metadata::ColumnWidth::Default,
                }],
            },
            slots: vec![16],
            primary_key: Some(16),
            ordinary_columns: true,
            fulltext_columns: false,
        })
    }

    fn authorize_select(&mut self, allowed: bool) -> Result<(), StorageError> {
        allowed.then_some(()).ok_or(StorageError::AccessDenied)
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
    keys: RangeInclusive<i64>,
    reader: &'a PointReader,
}

impl Cursor for PointCursor<'_> {
    type Error = StorageError;
    fn advance(&mut self) -> Result<Option<impl RowAccess + '_>, StorageError> {
        self.reader.advances.fetch_add(1, Ordering::Relaxed);
        Ok(self.keys.next().map(|key| Row::new(self.layout, vec![ScalarValue::bigint(key)]).unwrap()))
    }
}

impl Drop for PointCursor<'_> {
    fn drop(&mut self) {
        self.reader.closed.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct PointReader {
    advances: AtomicUsize,
    closed: AtomicUsize,
}

impl ReadTypes for PointReader {
    type Table = ();
    type Error = StorageError;
}

impl ScanReader for PointReader {
    type Storage = RowLayout;
    type Cursor<'a> = PointCursor<'a>;

    fn prepare(&self, _: &()) -> Result<RowLayout, StorageError> {
        Ok(RowLayout::new(vec![ColumnDesc {
            logical_type: LogicalType::I32,
            nullable: false,
        }]))
    }

    fn scan<'a>(&'a self, layout: &'a RowLayout, selection: ScanBounds) -> Result<PointCursor<'a>, StorageError> {
        let keys = match selection {
            ScanBounds::PrimaryKey(key) => key..=key,
            ScanBounds::PrimaryRange { first, last } => first..=last,
            ScanBounds::Full => panic!("expected a bounded primary key access"),
        };
        Ok(PointCursor { layout, keys, reader: self })
    }
}

impl IndexReader for PointReader {
    type Index = ();
    const INVALID_ROW: StorageError = StorageError::Storage;

    fn lookup<'a>(&'a self, _: &'a RowLayout, _: &'a (), _: &ScalarValue) -> Result<PointCursor<'a>, StorageError> {
        panic!("unexpected index lookup")
    }
}

impl AnnReader for PointReader {
    fn ann(&self, _: &(), _: &AnnSearch) -> Result<(Vec<u64>, impl CandidateLookup<Error = StorageError>), StorageError> {
        Err::<(Vec<u64>, Self), _>(StorageError::Storage)
    }
}

impl FulltextReader for PointReader {
    fn fulltext(&self, _: &(), _: &FulltextSearch) -> Result<impl FulltextSource<Error = StorageError>, StorageError> {
        Err::<Self, _>(StorageError::Storage)
    }
}

impl PartitionedReader for PointReader {
    const WORKER_UNAVAILABLE: StorageError = StorageError::Storage;

    fn layout(storage: &RowLayout) -> &RowLayout { storage }

    fn snapshot(&self, _: &RowLayout) -> Result<impl PartitionReader<Error = StorageError>, StorageError> {
        Err::<Self, _>(StorageError::Storage)
    }
}

impl CandidateLookup for PointReader {
    type Error = StorageError;
    fn lookup(&mut self, _: u64) -> Result<Option<ScalarValue>, StorageError> { Err(StorageError::Storage) }
}

impl PartitionReader for PointReader {
    type Error = StorageError;
    fn open(&self, _: RangeInclusive<i64>) -> Result<impl Cursor<Error = StorageError> + '_, StorageError> {
        Err::<PointCursor<'_>, _>(StorageError::Storage)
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
    fn lookup_document(&mut self, _: DocId) -> Result<Option<ScalarValue>, StorageError> { Err(StorageError::Storage) }
    fn rank_error(&self, _: RankError) -> StorageError { StorageError::Storage }
}

#[test]
fn internal_select_delivers_typed_rows_with_the_bound_column_name() {
    let source = b"SELECT id + 1 AS n FROM sample WHERE id = 7";
    let statement = parse_statement(source, StackBounds {
        low: 0, high: usize::MAX,
    }, crate::CompileSettings::default()).unwrap_or_else(|_| panic!("failed to parse SELECT"));
    let Statement::Select { query, explain: None } = statement.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("failed to classify SELECT")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("failed to plan SELECT"));
    let mut values = Vec::new();
    plan.execute(&[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
        assert_eq!(plan.columns()[0].name, b"n");
        while let Some(batch) = batches.next_batch(NonZeroUsize::new(1).unwrap())? {
            values.extend(batch);
        }
        Ok(())
    }).unwrap();
    assert_eq!(plan.columns()[0].name, b"n");
    assert_eq!(plan.columns()[0].database, b"test");
    assert_eq!(plan.columns()[0].original_table, b"sample");
    assert_eq!(values, [vec![ScalarValue::bigint(8)]]);
}

#[test]
fn denied_table_hides_column_names_and_cte_references_use_their_own_scope() {
    for sql in [b"SELECT id FROM protected".as_slice(), b"SELECT missing FROM protected"] {
        let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, Default::default()).unwrap_or_else(|_| panic!("invalid test SQL"));
        let Statement::Select { query, .. } = parsed.classify::<StorageError>().unwrap_or_else(|_| panic!("classification failed")) else { panic!("expected SELECT") };
        assert!(matches!(prepare_select(b"test", query, false, || Ok(LocalCatalog)),
            Err(StatementError::Catalog(StorageError::AccessDenied))));
    }
    let sql = b"WITH unused AS (SELECT 9 AS id), protected AS (SELECT 7 AS id) SELECT id FROM protected";
    let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, Default::default()).unwrap_or_else(|_| panic!("invalid test SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>().unwrap_or_else(|_| panic!("classification failed")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog)).unwrap_or_else(|_| panic!("CTE binding failed"));
    plan.execute(&[], &PointReader::default(), Default::default(), Default::default(), |mut batches| {
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?, Some(vec![vec![ScalarValue::bigint(7)]]));
        Ok(())
    }).unwrap();
}

#[test]
fn routine_syntax_parses_without_preparing_the_body_for_execution() {
    for source in [
        "CREATE PROCEDURE p() BEGIN INSERT INTO sample VALUES (1); END",
        "CREATE FUNCTION f() RETURNS INT RETURN 1",
        "CALL p()",
        "DO 1",
        "SIGNAL SQLSTATE '45000'",
    ] {
        let parsed = parse_statement(source.as_bytes(), StackBounds { low: 0, high: usize::MAX }, Default::default())
            .unwrap_or_else(|_| panic!("failed to parse {source}"));
        let result = match parsed.classify::<StorageError>() {
            Ok(Statement::Write(write)) => crate::prepare_write::<(), _>(write, false, |_, _| {
                panic!("unexpected table lookup for {source}")
            }),
            Err(error) => Err(error),
            _ => panic!("unexpected executable statement for {source}"),
        };
        assert!(matches!(result, Err(StatementError::Unsupported)), "{source}");
    }
}

#[test]
fn reject_unsupported_results_before_running_native_expressions() {
    for source in [
        b"SELECT ABS('123')".as_slice(),
        b"SELECT ROUND(X'FF', 1)",
        b"SELECT X'FF'",
        b"SELECT X'01' UNION ALL SELECT NULL",
        b"SELECT CASE WHEN id = 1 THEN X'FF' ELSE NULL END FROM sample WHERE id=1",
    ] {
        let parsed = parse_statement(source, StackBounds { low: 0, high: usize::MAX }, Default::default())
            .unwrap_or_else(|_| panic!("invalid test SQL"));
        let Statement::Select { query, .. } = parsed.classify::<StorageError>()
            .unwrap_or_else(|_| panic!("classification failed")) else { panic!("expected SELECT") };
        assert!(matches!(prepare_select(b"test", query, false, || Ok(LocalCatalog)),
            Err(StatementError::Unsupported)), "{}", String::from_utf8_lossy(source));
    }
}

#[test]
fn native_signed_arithmetic_preserves_smallint_boundary() {
    let source = b"SELECT -32768, -32767-1, 8+1 FROM sample WHERE id=1";
    let statement = parse_statement(source, StackBounds {
        low: 0, high: usize::MAX,
    }, crate::CompileSettings::default()).unwrap_or_else(|_| panic!("failed to parse SELECT"));
    let Statement::Select { query, explain: None } = statement.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("failed to classify SELECT")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("failed to plan signed arithmetic"));
    let mut values = Vec::new();
    plan.execute(&[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
        while let Some(batch) = batches.next_batch(NonZeroUsize::new(1).unwrap())? {
            values.extend(batch);
        }
        Ok(())
    }).unwrap();
    assert_eq!(values, [vec![ScalarValue::bigint(-32768), ScalarValue::bigint(-32768), ScalarValue::bigint(9)]]);
}

#[test]
fn prepared_range_reuses_owned_plan_and_executes_typed_operators() {
    let compile = |source: Vec<u8>| {
        let statement = parse_statement(&source, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
            .unwrap_or_else(|_| panic!("failed to parse prepared SELECT"));
        assert_eq!(statement.parameter_count().unwrap(), 2);
        let Statement::Select { query, explain: None } = statement.classify::<StorageError>()
            .unwrap_or_else(|_| panic!("failed to classify SELECT")) else { panic!("expected SELECT") };
        prepare_select(b"test", query, true, || Ok(LocalCatalog))
            .unwrap_or_else(|_| panic!("failed to plan prepared range: {}", String::from_utf8_lossy(&source)))
    };
    let run = |plan: &crate::CompiledQuery<(), ()>, bounds: [ScalarValue; 2]| {
        let mut values = Vec::new();
        plan.execute(&bounds, &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
            while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                values.extend(batch);
            }
            Ok(())
        }).unwrap();
        values
    };

    let ordered = compile(
        b"SELECT DISTINCT id FROM sample WHERE id BETWEEN ? AND ? ORDER BY id DESC".to_vec(),
    );
    let key_type = LogicalType::I32;
    assert_eq!(
        ordered.parameter_types(2),
        [Some(key_type.clone()), Some(key_type)]
    );
    assert_eq!(
        run(&ordered, [ScalarValue::bigint(1), ScalarValue::bigint(3)]),
        [
            vec![ScalarValue::integer(3)],
            vec![ScalarValue::integer(2)],
            vec![ScalarValue::integer(1)]
        ],
    );
    assert!(run(&ordered, [ScalarValue::bigint(3), ScalarValue::bigint(1)]).is_empty());
    assert!(run(&ordered, [ScalarValue::NULL, ScalarValue::bigint(1)]).is_empty());

    let hidden_key = compile(b"SELECT id + 10 FROM sample WHERE id BETWEEN ? AND ? ORDER BY id DESC LIMIT 2".to_vec());
    assert_eq!(
        run(&hidden_key, [ScalarValue::bigint(1), ScalarValue::bigint(3)]),
        [vec![ScalarValue::bigint(13)], vec![ScalarValue::bigint(12)]],
    );

    let no_rows = compile(b"SELECT id + 10 FROM sample WHERE id BETWEEN ? AND ? ORDER BY id LIMIT 0".to_vec());
    assert!(run(&no_rows, [ScalarValue::bigint(1), ScalarValue::bigint(3)]).is_empty());

    let distinct = compile(b"SELECT DISTINCT id > 1 AS v FROM sample WHERE id BETWEEN ? AND ? ORDER BY v".to_vec());
    assert_eq!(
        run(&distinct, [ScalarValue::bigint(1), ScalarValue::bigint(4)]),
        [vec![ScalarValue::integer(0)], vec![ScalarValue::integer(1)]],
    );

    let sum = compile(b"SELECT SUM(id) FROM sample WHERE id BETWEEN ? AND ?".to_vec());
    let values = run(&sum, [ScalarValue::bigint(1), ScalarValue::bigint(3)]);
    let value=values[0][0].as_decimal().unwrap().unwrap();
    assert_eq!(value.to_sql_text(), "6");
    assert_eq!(run(&sum, [ScalarValue::bigint(3), ScalarValue::bigint(1)]), [vec![ScalarValue::null(sum.columns()[0].descriptor.logical_type.clone())]]);

    let count = compile(b"SELECT COUNT(*), COUNT(id), COUNT(NULL), SUM(id) FROM sample WHERE id BETWEEN ? AND ?".to_vec());
    let values = run(&count, [ScalarValue::bigint(1), ScalarValue::bigint(3)]);
    assert_eq!(&values[0][..3], [ScalarValue::bigint(3),ScalarValue::bigint(3),ScalarValue::bigint(0)]);
    let total=values[0][3].as_decimal().unwrap().unwrap();
    assert_eq!(total.to_sql_text(), "6");
    assert_eq!(run(&count, [ScalarValue::bigint(3), ScalarValue::bigint(1)]), [vec![
        ScalarValue::bigint(0), ScalarValue::bigint(0), ScalarValue::bigint(0), ScalarValue::null(count.columns()[3].descriptor.logical_type.clone()),
    ]]);
}

#[test]
fn compile_settings_capture_lexical_semantics_and_literal_collation() {
    use crate::compiler::{CompileSettings, SqlMode};
    use charset::TextCollation;

    let compile = |sql: &[u8], settings| {
        let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, settings)
            .unwrap_or_else(|_| panic!("expected SQL"));
        let Statement::Select { query, .. } = parsed.classify::<StorageError>()
            .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
        prepare_select(b"test", query, true, || Ok(LocalCatalog))
            .unwrap_or_else(|_| panic!("expected executable SQL"))
    };
    let run = |plan: &crate::CompiledQuery<(), ()>| {
        let mut result = None;
        plan.execute(&[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
            result = batches.next_batch(NonZeroUsize::MIN)?;
            Ok(())
        }).unwrap();
        result.unwrap()
    };
    let mut settings = CompileSettings::default();
    let source = br"SELECT LENGTH('a\nb'), 'a'='A'";
    let first = compile(source, settings);
    settings.sql_mode = SqlMode::parse(b"NO_BACKSLASH_ESCAPES").unwrap();
    settings.connection_collation = TextCollation::Utf8mb4Bin;
    let second = compile(source, settings);
    assert_eq!(run(&second), [vec![ScalarValue::bigint(4), ScalarValue::integer(0)]]);
    assert_eq!(run(&first), [vec![ScalarValue::bigint(3), ScalarValue::integer(1)]]);

    let bytes = b"SELECT LENGTH(X'FF'), CHAR_LENGTH(X'FF')";
    assert_eq!(run(&compile(bytes, settings)), [vec![ScalarValue::bigint(1), ScalarValue::bigint(1)]]);
    assert_eq!(run(&compile("SELECT LENGTH('é'), CHAR_LENGTH('é')".as_bytes(), settings)), [
        vec![ScalarValue::bigint(2), ScalarValue::bigint(1)],
    ]);
}

#[test]
fn prepared_plan_inputs_exclude_execution_only_sql_modes() {
    use crate::compiler::{CompileSettings, SqlMode};

    let base = CompileSettings { sql_mode: SqlMode::parse(b"").unwrap(), ..CompileSettings::default() };
    let execution = CompileSettings {
        sql_mode: SqlMode::parse(b"STRICT_ALL_TABLES,ERROR_FOR_DIVISION_BY_ZERO,NO_ZERO_DATE,TIME_TRUNCATE_FRACTIONAL").unwrap(),
        ..base
    };
    assert!(execution.same_plan_inputs(base));
    assert!(execution.sql_mode.division_by_zero_is_error());
    assert!(execution.sql_mode.assignment_mode().truncate_fraction);

    for mode in [b"NO_BACKSLASH_ESCAPES".as_slice(), b"ANSI_QUOTES", b"NO_UNSIGNED_SUBTRACTION"] {
        let changed = CompileSettings { sql_mode: SqlMode::parse(mode).unwrap(), ..base };
        assert!(!changed.same_plan_inputs(base));
    }
    assert!(!CompileSettings { connection_collation: charset::TextCollation::Utf8mb4Bin, ..base }.same_plan_inputs(base));
}

#[test]
fn parallel_select_retains_its_statement_timeout() {
    let sql = b"SELECT /*+ PARALLEL(2) QUERY_TIMEOUT(700000) */ id FROM sample WHERE id = ?";
    let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT"); };
    let plan = prepare_select(b"test", query, true, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected executable SQL"));
    assert_eq!(plan.timeout_hint_us(), Some(700_000));
}

#[test]
fn extended_explain_describes_the_physical_operators() {
    let sql = b"EXPLAIN EXTENDED SELECT id + 1 FROM sample WHERE id IN (1) AND id + 2 > 0";
    let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, explain: Some(crate::compiler::ExplainFormat::Extended) } = parsed.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected EXPLAIN")) else { panic!("expected EXPLAIN EXTENDED"); };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected executable SQL"));
    let access = plan.explain(|_| b"the_index").unwrap();
    assert_eq!((access.access, access.key), (b"PRIMARY KEY LOOKUP".as_slice(), Some(b"PRIMARY".as_slice())));
    let description = plan.explain_extended(|_| b"sample", |_| b"the_index");
    let lines = description.lines().collect::<Vec<_>>();
    assert!(matches!(lines.as_slice(), [projection, filter, scan]
        if projection.starts_with("Projection") && projection.contains("AddSigned")
            && filter.starts_with("  Filter") && filter.contains("AddSigned")
            && *scan == "    PRIMARY KEY LOOKUP on sample using PRIMARY"), "{description}");
}

#[test]
fn statement_timestamp_uses_the_execution_clock_and_session_offset() {
    use scalar::{EvalContext, Temporal, TimestampTimeZone};

    struct Zone;
    impl TimestampTimeZone for Zone {
        fn offset_at_utc(&self, _: i64) -> Result<i32, values::Error> { Ok(19_800) }
        fn offset_at_local(&self, _: i64) -> Result<i32, values::Error> { Ok(19_800) }
    }

    let sql = b"SELECT NOW(6), CURRENT_TIMESTAMP(6), UTC_TIMESTAMP(6), NOW()";
    let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT"); };
    let plan = prepare_select(b"test", query, true, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected executable SQL"));
    let timestamp = 1_700_000_000_987_654;
    let value = |timestamp| ScalarValue::temporal(Temporal::DateTime(Some(timestamp)));
    let context = EvalContext { time_zone: Some(&Zone), statement_timestamp: Some(timestamp), ..scalar::EvalContext::default() };
    plan.execute(&[], &PointReader::default(), ExecContext::default(), context, |mut batches| {
        let local = timestamp + 19_800_000_000;
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?.unwrap(), [vec![
            value(local), value(local), value(timestamp), value(local / 1_000_000 * 1_000_000).with_type(&plan.columns()[3].descriptor.logical_type).unwrap(),
        ]]);
        Ok(())
    }).unwrap();
}

#[test]
fn unix_time_conversion_uses_the_offset_at_each_input_instant() {
    use scalar::{EvalContext, Temporal, TimestampTimeZone};

    struct Transition;
    impl TimestampTimeZone for Transition {
        fn offset_at_utc(&self, seconds: i64) -> Result<i32, values::Error> {
            Ok(if seconds < 7200 { 7200 } else { 3600 })
        }

        fn offset_at_local(&self, _: i64) -> Result<i32, values::Error> {
            Err(values::Error::InvalidTemporal)
        }
    }

    let parsed = parse_statement(
        b"SELECT FROM_UNIXTIME(3600.125), FROM_UNIXTIME(7200.125), FROM_UNIXTIME(-1), FROM_UNIXTIME(NULL)",
        StackBounds { low: 0, high: usize::MAX },
        crate::CompileSettings::default(),
    ).unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected an executable time conversion"));
    let context = EvalContext { time_zone: Some(&Transition), ..EvalContext::default() };
    plan.execute(&[], &PointReader::default(), ExecContext::default(), context, |mut batches| {
        let repeated = ScalarValue::temporal(Temporal::DateTime(Some(10_800_125_000))).with_type(&plan.columns()[0].descriptor.logical_type).unwrap();
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?, Some(vec![vec![
            repeated.clone(), repeated, ScalarValue::null(plan.columns()[2].descriptor.logical_type.clone()), ScalarValue::null(plan.columns()[3].descriptor.logical_type.clone()),
        ]]));
        Ok(())
    }).unwrap();
}

#[test]
fn explicit_collation_survives_composite_text_and_rejects_conflicts() {
    use charset::TextCollation;

    let bounds = || StackBounds { low: 0, high: usize::MAX };
    let sql = b"SELECT CASE WHEN 1=1 THEN 'a' COLLATE utf8mb4_bin ELSE 'A' END = 'A', CONCAT('a' COLLATE utf8mb4_bin,'A') = 'Aa'";
    let parsed = parse_statement(sql, bounds(), crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected binary collation on both comparisons"));
    plan.execute(&[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?, Some(vec![vec![
            ScalarValue::integer(0), ScalarValue::integer(0),
        ]]));
        Ok(())
    }).unwrap();

    let sql = b"SELECT 'a' COLLATE utf8mb4_general_ci IN ('A' COLLATE utf8mb4_unicode_ci, 'b')";
    let parsed = parse_statement(sql, bounds(), crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
    assert!(matches!(
        prepare_select(b"test", query, false, || Ok(LocalCatalog)),
        Err(StatementError::CollationConflict(TextCollation::Utf8mb4GeneralCi, TextCollation::Utf8mb4UnicodeCi)),
    ));
}

#[test]
fn membership_uses_three_valued_logic_for_lists() {
    let sql = b"SELECT 2 IN (1,2,NULL), 3 IN (1,2,NULL), 2 NOT IN (1,2,NULL), 3 NOT IN (1,2), NULL NOT IN (1,2), 'a' IN ('b','A')";
    let parsed = parse_statement(
        sql,
        StackBounds {
            low: 0,
            high: usize::MAX,
        },
        crate::CompileSettings::default(),
    )
    .unwrap_or_else(|_| panic!("expected membership expressions"));
    let Statement::Select { query, .. } = parsed
        .classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT"))
    else {
        panic!("expected SELECT")
    };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected an executable membership plan"));
    plan.execute(
        &[],
        &PointReader::default(),
        ExecContext::default(),
        scalar::EvalContext::default(),
        |mut batches| {
            assert_eq!(
                batches.next_batch(NonZeroUsize::MIN)?,
                Some(vec![vec![
                    ScalarValue::integer(1),
                    ScalarValue::null(LogicalType::I32),
                    ScalarValue::integer(0),
                    ScalarValue::integer(1),
                    ScalarValue::null(LogicalType::I32),
                    ScalarValue::integer(1),
                ]])
            );
            Ok(())
        },
    )
    .unwrap();
}

#[test]
fn searched_case_converts_only_the_selected_result() {
    let compile = |sql: &[u8]| {
        let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
            .unwrap_or_else(|_| panic!("expected SQL"));
        let Statement::Select { query, .. } = parsed.classify::<StorageError>()
            .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
        prepare_select(b"test", query, false, || Ok(LocalCatalog))
            .unwrap_or_else(|_| panic!("expected executable SQL"))
    };
    let plan = compile(b"SELECT CASE WHEN 1 = 1 THEN 7 ELSE 9223372036854775807 + 1 END, CASE WHEN NULL THEN 3 END");
    plan.execute(
        &[],
        &PointReader::default(),
        ExecContext::default(),
        scalar::EvalContext::default(),
        |mut batches| {
            assert_eq!(
                batches.next_batch(NonZeroUsize::MIN)?.unwrap(),
                [vec![
                    ScalarValue::bigint(7),
                    ScalarValue::null(LogicalType::I64)
                ]]
            );
            Ok(())
        },
    )
    .unwrap();
    let overflow = compile(b"SELECT CASE WHEN 1 = 0 THEN 7 ELSE 9223372036854775807 + 1 END");
    assert!(overflow
        .execute(
            &[],
            &PointReader::default(),
            ExecContext::default(),
            scalar::EvalContext::default(),
            |mut batches| { batches.next_batch(NonZeroUsize::MIN).map(|_| ()) }
        )
        .is_err());
}

#[test]
fn projection_shares_computed_values_and_keeps_context_calls_independent() {
    use std::cell::Cell;
    use scalar::{EvalContext, TimestampTimeZone};

    #[derive(Default)]
    struct Zone(Cell<usize>);
    impl TimestampTimeZone for Zone {
        fn offset_at_utc(&self, _: i64) -> Result<i32, values::Error> {
            self.0.set(self.0.get() + 1);
            Ok(0)
        }
        fn offset_at_local(&self, _: i64) -> Result<i32, values::Error> { Ok(0) }
    }

    let compile = |sql: &[u8]| {
        let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
            .unwrap_or_else(|_| panic!("expected SQL"));
        let Statement::Select { query, .. } = parsed.classify::<StorageError>()
            .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
        prepare_select(b"test", query, false, || Ok(LocalCatalog))
    };
    let plan = compile(b"SELECT CONCAT('abcdefgh', 'i'), CASE WHEN 1=0 THEN CONCAT('bad','bad') ELSE CONCAT('abcdefgh', 'i') END, NOW(6), NOW(6)")
        .unwrap_or_else(|_| panic!("expected executable SQL"));
    let zone = Zone::default();
    let context = EvalContext { time_zone: Some(&zone), statement_timestamp: Some(1_700_000_000_100_000), ..scalar::EvalContext::default() };
    plan.execute(&[], &PointReader::default(), ExecContext::default(), context, |mut batches| {
        let batch = batches.next_batch(NonZeroUsize::MIN)?.unwrap();
        let [left, right, first_time, second_time] = batch[0].as_slice() else {
            panic!("expected two strings and two clocks");
        };
        let left=left.as_bytes().unwrap().unwrap();
        let right=right.as_bytes().unwrap().unwrap();
        assert_eq!(left,b"abcdefghi");
        assert!(std::ptr::eq(left,right));
        assert_eq!(first_time, second_time);
        Ok(())
    }).unwrap();
    assert_eq!(zone.0.get(), 2);
    let unreachable = compile(b"SELECT CASE WHEN 1=1 THEN 7 ELSE 9223372036854775807+1 END, \
        1=0 AND (9223372036854775807+1)=0, 1=1 OR (9223372036854775807+1)=0").unwrap_or_else(|_| panic!("expected executable SQL"));
    unreachable.execute(&[], &PointReader::default(), ExecContext::default(), context, |mut batches| {
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?, Some(vec![
            vec![ScalarValue::bigint(7), ScalarValue::integer(0), ScalarValue::integer(1)],
        ]));
        Ok(())
    }).unwrap();
    assert!(matches!(compile(b"SELECT RAND(), RAND()"), Err(StatementError::Unsupported)));
}

#[test]
fn datetime_cast_and_timestamp_literal_keep_typed_calendar_values() {
    use scalar::Temporal;

    let sql = b"SELECT CAST('2026-12-09 13:45:51.123999' AS DATETIME(3)), \
        TIMESTAMP '2026-12-09 13:45:51.123', CAST('2026-12-09' AS DATETIME), \
        CAST('0000-00-00 00:00:00' AS DATETIME), CAST('2026-02-30' AS DATETIME), CAST(NULL AS DATETIME)";
    let parsed = parse_statement(
        sql,
        StackBounds {
            low: 0,
            high: usize::MAX,
        },
        crate::CompileSettings::default(),
    )
    .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed
        .classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT"))
    else {
        panic!("expected SELECT")
    };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected executable SQL"));
    let datetime = |value, precision| {
        ScalarValue::temporal_at(
            Temporal::DateTime(value),
            types::LogicalType::check_fractional_seconds(precision).unwrap(),
        )
        .unwrap()
    };
    plan.execute(
        &[],
        &PointReader::default(),
        ExecContext::default(),
        scalar::EvalContext::default(),
        |mut batches| {
            assert_eq!(
                batches.next_batch(NonZeroUsize::MIN)?.unwrap(),
                [vec![
                    datetime(Some(1_796_823_951_124_000), 3),
                    datetime(Some(1_796_823_951_123_000), 3),
                    datetime(Some(1_796_774_400_000_000), 0),
                    datetime(None, 0),
                    ScalarValue::null(plan.columns()[4].descriptor.logical_type.clone()),
                    ScalarValue::null(plan.columns()[5].descriptor.logical_type.clone()),
                ]]
            );
            Ok(())
        },
    )
    .unwrap();
}

#[test]
fn explicit_charset_conversion_reports_each_reached_distinct_conversion() {
    let sql = b"SELECT CONVERT(X'C3A9' USING utf8mb4), CONVERT(X'41F090' USING utf8mb4), \
        CONVERT(X'FF' USING utf8mb4), LENGTH(CONVERT(X'FF' USING utf8mb4)), \
        CASE WHEN 1=0 THEN CONVERT(X'FE' USING utf8mb4) END, NULL DIV 0";
    let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected executable SQL"));
    let warnings = std::cell::RefCell::new(Vec::new());
    let warn = |warning: scalar::Warning<'_>| match warning {
        scalar::Warning::InvalidUtf8(bytes) => warnings.borrow_mut().push(bytes.to_vec()),
        scalar::Warning::Assignment(diagnostic) => panic!("unexpected assignment diagnostic: {diagnostic:?}"),
    };
    let eval = scalar::EvalContext { warning: Some(&warn), ..scalar::EvalContext::default() };
    plan.execute(&[], &PointReader::default(), ExecContext::default(), eval, |mut batches| {
        let rows = batches.next_batch(NonZeroUsize::MIN)?.unwrap();
        assert_eq!(rows[0].len(),6);
        assert!(rows[0][1..].iter().all(ScalarValue::is_null));
        assert_eq!(rows[0][0].as_bytes().unwrap().unwrap(), "é".as_bytes());
        Ok(())
    }).unwrap();
    assert_eq!(warnings.into_inner(), [vec![0xf0, 0x90], vec![0xff]]);
}

#[test]
fn sort_releases_the_cursor_on_memory_limit_and_cancel() {
    let sql = b"SELECT id FROM sample WHERE id BETWEEN 1 AND 10 ORDER BY id + 1 DESC";
    let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected executable SQL"));
    let reader = PointReader::default();
    let eval = scalar::EvalContext::default();
    let tiny_budget = ExecContext::default().with_memory_budget_bytes(1);
    let result = plan.execute(&[], &reader, tiny_budget, eval, |mut batches| {
        batches.next_batch(NonZeroUsize::MIN).map(|_| ())
    });
    assert_eq!(result, Err(StorageError::MemoryLimit));
    assert_eq!(reader.closed.load(Ordering::Relaxed), 1);

    let cancelled = AtomicBool::new(false);
    let control = ExecContext::new(Instant::now() + Duration::from_secs(1), Some(&cancelled));
    let result = plan.execute(&[], &reader, control, eval, |mut batches| {
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?.unwrap(), [vec![ScalarValue::integer(10)]]);
        cancelled.store(true, Ordering::Release);
        batches.next_batch(NonZeroUsize::MIN).map(|_| ())
    });
    assert_eq!(result, Err(StorageError::Interrupted(ReadInterruption::Cancelled)));
    assert_eq!(reader.closed.load(Ordering::Relaxed), 2);
}

#[test]
fn row_number_uses_window_order_and_retains_partition_state() {
    let sql = b"SELECT id, ROW_NUMBER() OVER (PARTITION BY id % 2 ORDER BY id DESC) AS n \
        FROM sample WHERE id BETWEEN 1 AND 4 ORDER BY id";
    let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected executable SQL"));
    assert!(!plan.columns()[1].descriptor.nullable);
    plan.execute(&[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
        for (id, number) in [(1, 2), (2, 2), (3, 1), (4, 1)] {
            assert_eq!(batches.next_batch(NonZeroUsize::MIN)?.unwrap(), [vec![ScalarValue::integer(id), ScalarValue::unsigned(number)]]);
        }
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?, None);
        Ok(())
    }).unwrap();
}

#[test]
fn scalar_subquery_enforces_cardinality_when_pulled() {
    let run = |sql: &[u8], nullable: bool| {
        let parsed = parse_statement(
            sql,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
            crate::CompileSettings::default(),
        )
        .unwrap_or_else(|_| panic!("expected SQL"));
        let Statement::Select { query, .. } = parsed
            .classify::<StorageError>()
            .unwrap_or_else(|_| panic!("expected SELECT"))
        else {
            panic!("expected SELECT")
        };
        let plan =
            prepare_select(b"test", query, false, || Ok(LocalCatalog)).unwrap_or_else(|_| {
                panic!("expected executable SQL: {}", String::from_utf8_lossy(sql))
            });
        assert_eq!(plan.columns()[0].descriptor.nullable, nullable);
        let mut output = None;
        plan.execute(
            &[],
            &PointReader::default(),
            ExecContext::default(),
            scalar::EvalContext::default(),
            |mut batches| {
                output = batches.next_batch(NonZeroUsize::MIN)?;
                assert!(batches.next_batch(NonZeroUsize::MIN)?.is_none());
                Ok(())
            },
        )?;
        Ok::<_, StorageError>(output)
    };
    assert_eq!(
        run(b"SELECT (SELECT 42)", false).unwrap(),
        Some(vec![vec![ScalarValue::bigint(42)]])
    );
    assert_eq!(
        run(b"SELECT (SELECT 42 WHERE 1 = 0)", true).unwrap(),
        Some(vec![vec![ScalarValue::null(LogicalType::I64)]])
    );
    assert!(run(b"SELECT (SELECT 42 UNION ALL SELECT 43)", true).is_err());
    assert!(run(b"SELECT (SELECT 42 UNION ALL SELECT 43) LIMIT 0", true)
        .unwrap()
        .is_none());
}

#[test]
fn inline_queries_read_bound_output_ordinals() {
    let run = |sql: &[u8]| {
        let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
            .unwrap_or_else(|_| panic!("expected SQL"));
        let Statement::Select { query, .. } = parsed.classify::<StorageError>()
            .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
        let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
            .unwrap_or_else(|_| panic!("expected executable SQL: {}", String::from_utf8_lossy(sql)));
        let mut output = Vec::new();
        plan.execute(&[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
            while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                output.extend(batch);
            }
            Ok(())
        }).unwrap();
        output
    };
    assert_eq!(run(b"WITH c AS (SELECT 11 AS n UNION ALL SELECT 12) SELECT n + 1 FROM c WHERE n > 11"), [vec![ScalarValue::bigint(13)]]);
    assert_eq!(run(b"SELECT d.b, d.a FROM (SELECT 7 AS a, 9 AS b) AS d"), [vec![ScalarValue::bigint(9), ScalarValue::bigint(7)]]);
}

#[test]
fn literal_union_respects_duplicates_nulls_and_global_order() {
    let run = |sql: &[u8]| {
        let parsed = parse_statement(
            sql,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
            crate::CompileSettings::default(),
        )
        .unwrap_or_else(|_| panic!("expected SQL"));
        let Statement::Select { query, .. } = parsed
            .classify::<StorageError>()
            .unwrap_or_else(|_| panic!("expected SELECT"))
        else {
            panic!("expected SELECT")
        };
        let plan =
            prepare_select(b"test", query, false, || Ok(LocalCatalog)).unwrap_or_else(|_| {
                panic!("expected executable SQL: {}", String::from_utf8_lossy(sql))
            });
        let mut rows = Vec::new();
        plan.execute(
            &[],
            &PointReader::default(),
            ExecContext::default(),
            scalar::EvalContext::default(),
            |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                    rows.extend(batch);
                }
                Ok(())
            },
        )
        .unwrap();
        rows
    };
    assert_eq!(
        run(b"SELECT 7 AS n UNION ALL SELECT NULL UNION ALL SELECT 7 ORDER BY n DESC"),
        [
            vec![ScalarValue::bigint(7)],
            vec![ScalarValue::bigint(7)],
            vec![ScalarValue::null(LogicalType::I64)],
        ]
    );
    assert_eq!(
        run(b"SELECT 2 AS n UNION SELECT 2 UNION SELECT 1 ORDER BY n LIMIT 1"),
        [vec![ScalarValue::bigint(1)]]
    );
    assert_eq!(
        run(b"SELECT NULL UNION SELECT NULL"),
        [vec![ScalarValue::NULL]]
    );
    assert!(run(b"SELECT 2 AS n UNION SELECT 2 UNION SELECT 1 ORDER BY n LIMIT 0").is_empty());
}

#[test]
fn grouped_counts_pull_across_multiple_output_batches() {
    let sql = b"SELECT id, COUNT(*), COUNT(id) FROM sample WHERE id BETWEEN 1 AND 4 GROUP BY id ORDER BY id DESC";
    let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected executable SQL"));
    plan.execute(&[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
        for id in (1..=4).rev() {
            assert_eq!(batches.next_batch(NonZeroUsize::MIN)?.unwrap(), [vec![
                ScalarValue::integer(id), ScalarValue::bigint(1), ScalarValue::bigint(1),
            ]]);
        }
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?, None);
        Ok(())
    }).unwrap();
}

#[test]
fn hidden_sort_projection_keeps_the_earlier_batch_owned() {
    let sql = b"SELECT id FROM sample WHERE id BETWEEN 1 AND 5 ORDER BY id + 1 DESC";
    let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected executable SQL"));
    let two = NonZeroUsize::new(2).unwrap();
    plan.execute(&[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
        let first = batches.next_batch(two)?.unwrap();
        assert_eq!(batches.next_batch(two)?.unwrap(), [vec![ScalarValue::integer(3)], vec![ScalarValue::integer(2)]]);
        assert_eq!(batches.next_batch(two)?.unwrap(), [vec![ScalarValue::integer(1)]]);
        assert_eq!(batches.next_batch(two)?, None);
        assert_eq!(first, [vec![ScalarValue::integer(5)], vec![ScalarValue::integer(4)]]);
        Ok(())
    }).unwrap();
}

#[test]
fn composed_projections_evaluate_the_child_output() {
    use executor::plan::{PhysicalNode, Projection};
    use scalar::{BinaryOp, InputSlot, PhysicalExpr, PhysicalExprKind};

    let layout = RowLayout::new(vec![ColumnDesc {
        logical_type: LogicalType::I64,
        nullable: false,
    }]);
    let project = |input, expression| PhysicalNode::Projection {
        input: Box::new(input),
        expressions: Projection::bind(vec![expression], std::slice::from_ref(layout.column(0).unwrap()), 0).unwrap(),
    };
    let first = project(PhysicalNode::OneRow, PhysicalExpr::constant(ScalarValue::bigint(19)));
    let second = project(first, PhysicalExpr::try_new(PhysicalExprKind::Binary(
        BinaryOp::AddSigned,
        PhysicalExpr::input(InputSlot(0)),
        PhysicalExpr::constant(ScalarValue::bigint(23)),
    )).unwrap());

    let plan = executor::plan::PhysicalPlan { root: second, output: layout.clone() };
    executor::execute(&plan, &[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
        assert_eq!(batches.layout(), &layout);
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?, Some(vec![vec![ScalarValue::bigint(42)]]));
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?, None);
        Ok(())
    }).unwrap();
}

#[test]
fn select_exposes_forwarded_columns_and_dense_results_at_both_pull_sizes() {
    let sql = b"SELECT id AS x, id * 2 AS total, id AS y FROM sample WHERE id BETWEEN 1 AND 5 AND id > 2";
    let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected SQL"));
    let Statement::Select { query, .. } = parsed.classify::<StorageError>().unwrap_or_else(|_| panic!("expected query"))
        else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog)).unwrap_or_else(|_| panic!("expected plan"));
    assert_eq!(plan.columns().iter().map(|c| c.name.as_slice()).collect::<Vec<_>>(), [b"x".as_slice(), b"total", b"y"]);
    for requested in [1, 8] {
        let mut results = Vec::new();
        plan.execute(&[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
            while let Some(batch) = batches.next_columns(NonZeroUsize::new(requested).unwrap())? {
                let col = |slot| batch.column(slot).unwrap();
                for row in 0..batch.row_count() {
                    results.push([0, 1, 2].map(|i| col(i).read_i64(row).unwrap().unwrap()));
                }
                let values::I64View::Dense { values: first, .. } = col(0).i64_view().unwrap() else { panic!() };
                let values::I64View::Dense { values: last, .. } = col(2).i64_view().unwrap() else { panic!() };
                assert_eq!(first.as_ptr(), last.as_ptr());
            }
            Ok(())
        }).unwrap();
        assert_eq!(results, [[3, 6, 3], [4, 8, 4], [5, 10, 5]]);
    }
}

#[test]
fn typed_query_evaluation_uses_the_supplied_statement_date_and_time_zone() {
    use executor::plan::{PhysicalNode, Projection};
    use scalar::{
        DateRepresentation, EvalContext, FractionalSecondsMode, OverflowPolicy, PhysicalExpr,
        PhysicalExprKind, Temporal, TimestampTimeZone,
    };

    struct FixedOffset(i32);

    impl TimestampTimeZone for FixedOffset {
        fn offset_at_utc(&self, _: i64) -> Result<i32, values::Error> { Ok(self.0) }

        fn offset_at_local(&self, _: i64) -> Result<i32, values::Error> { Ok(self.0) }
    }

    let target = types::LogicalType::timestamp(6).unwrap();
    let layout = RowLayout::new(vec![ColumnDesc {
        logical_type: target.clone(),
        nullable: false,
    }]);
    let cast = PhysicalExpr::try_new(PhysicalExprKind::AssignTemporal {
        input: PhysicalExpr::constant(ScalarValue::temporal(Temporal::Time(3_600_000_000))),
        target,
        mode: FractionalSecondsMode::Round,
        dates: DateRepresentation::Epoch,
        overflow: OverflowPolicy::Error,
    }).unwrap();
    let plan = PhysicalNode::Projection {
        input: Box::new(PhysicalNode::OneRow),
        expressions: Projection::bind(vec![cast], std::slice::from_ref(layout.column(0).unwrap()), 0).unwrap(),
    };

    let plan = executor::plan::PhysicalPlan { root: plan, output: layout };
    for (offset, timestamp, expected) in [
        (0, 86_400_000_000, 90_000_000_000),
        (7200, 86_400_000_000, 82_800_000_000),
        (0, 172_800_000_000, 176_400_000_000),
    ] {
        let zone = FixedOffset(offset);
        let eval = EvalContext { time_zone: Some(&zone), statement_timestamp: Some(timestamp), ..scalar::EvalContext::default() };
        executor::execute(&plan, &[], &PointReader::default(), ExecContext::default(), eval, |mut batches| {
            assert_eq!(batches.next_batch(NonZeroUsize::MIN)?,
                Some(vec![vec![ScalarValue::temporal(Temporal::Timestamp(Some(expected)))]]));
            Ok(())
        }).unwrap();
    }
}

#[test]
fn a_failed_projection_emits_only_warnings_from_reached_input_rows() {
    use executor::plan::{PhysicalNode, PhysicalPlan, Projection};
    use scalar::{BinaryOp, InputSlot, PhysicalExpr, PhysicalExprKind as Kind, TextCollation};
    let text = TextCollation::Utf8mb4Bin;
    let int = ColumnDesc {
        logical_type: LogicalType::I64,
        nullable: false,
    };
    let string = ColumnDesc {
        logical_type: LogicalType::varchar(8, text),
        nullable: true,
    };
    let rows = [0xff, 0xfe]
        .map(|b| vec![PhysicalExpr::constant(ScalarValue::binary(vec![b].into()))])
        .into();
    let convert = PhysicalExpr::try_new(Kind::ConvertUtf8 {
        input: PhysicalExpr::input(InputSlot(0)),
        target: text,
    })
    .unwrap();
    let warn = PhysicalNode::Projection {
        input: Box::new(PhysicalNode::Values { rows }),
        expressions: Projection::bind(vec![convert], &[string], 0).unwrap(),
    };
    let overflow = PhysicalExpr::try_new(Kind::Binary(
        BinaryOp::MulSigned,
        PhysicalExpr::constant(ScalarValue::bigint(i64::MAX)),
        PhysicalExpr::constant(ScalarValue::bigint(2)),
    ))
    .unwrap();
    let plan = PhysicalPlan {
        root: PhysicalNode::Projection {
            input: Box::new(warn),
            expressions: Projection::bind(vec![overflow], std::slice::from_ref(&int), 0).unwrap(),
        },
        output: RowLayout::new(vec![int]),
    };
    let seen = std::cell::RefCell::new(Vec::new());
    let warning = |w: scalar::Warning<'_>| if let scalar::Warning::InvalidUtf8(b) = w { seen.borrow_mut().push(b.to_vec()); };
    let eval = scalar::EvalContext { warning: Some(&warning), ..Default::default() };
    let result = executor::execute(&plan, &[], &PointReader::default(), ExecContext::default(), eval, |mut batches| {
        let error = batches.next_columns(NonZeroUsize::new(8).unwrap()).unwrap_err();
        assert!(batches.next_columns(NonZeroUsize::MIN)?.is_none());
        Err(error)
    });
    assert!(result.is_err());
    assert_eq!(*seen.borrow(), [vec![0xff]]);
}

#[test]
fn filtered_limit_and_cancelled_pull_release_the_live_cursor() {
    let compile = |sql: &[u8]| {
        let parsed = parse_statement(sql, StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
            .unwrap_or_else(|_| panic!("expected a query"));
        let Statement::Select { query, .. } = parsed.classify::<StorageError>()
            .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
        prepare_select(b"test", query, false, || Ok(LocalCatalog))
            .unwrap_or_else(|_| panic!("expected a physical plan"))
    };
    let limited = compile(b"SELECT id FROM sample WHERE id BETWEEN 1 AND 100 AND id > 3 LIMIT 2");
    let reader = PointReader::default();
    limited.execute(&[], &reader, ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
        assert_eq!(batches.next_batch(NonZeroUsize::new(64).unwrap())?, Some(vec![
            vec![ScalarValue::integer(4)], vec![ScalarValue::integer(5)],
        ]));
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?, None);
        Ok(())
    }).unwrap();
    assert_eq!(reader.advances.load(Ordering::Relaxed), 5);
    assert_eq!(reader.closed.load(Ordering::Relaxed), 1);

    let reader = PointReader::default();
    let cancelled = AtomicBool::new(false);
    let control = ExecContext::new(Instant::now() + Duration::from_secs(10), Some(&cancelled));
    let result = limited.execute(&[], &reader, control, scalar::EvalContext::default(), |mut batches| {
        assert_eq!(batches.next_batch(NonZeroUsize::MIN)?, Some(vec![vec![ScalarValue::integer(4)]]));
        cancelled.store(true, Ordering::Release);
        batches.next_batch(NonZeroUsize::MIN)?;
        panic!("pull succeeded after cancellation");
    });
    assert!(result.is_err());
    assert_eq!(reader.advances.load(Ordering::Relaxed), 4);
    assert_eq!(reader.closed.load(Ordering::Relaxed), 1);
}

#[test]
fn native_abs_and_round_execute_exact_values() {
    let statement = parse_statement(
        b"SELECT ABS(-42), ABS(-12.30), ROUND(-15, -1), ROUND(-1.25, 1), ROUND(ROUND(1.499, 2), 0)",
        StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default(),
    ).unwrap_or_else(|_| panic!("expected numeric projections"));
    let Statement::Select { query, .. } = statement.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected an executable numeric projection"));
    let mut values = Vec::new();
    plan.execute(&[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
        while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
            values.extend(batch);
        }
        Ok(())
    }).unwrap();
    let [result] = values.as_slice() else { panic!("expected one row") };
    assert_eq!(result[0], ScalarValue::bigint(42));
    assert_eq!(result[2], ScalarValue::bigint(-20));
    for (slot, text) in [(1, "12.30"), (3, "-1.3"), (4, "2")] {
        let value=result[slot].as_decimal().unwrap().unwrap();
        assert_eq!(value.to_sql_text(), text);
    }
}

#[test]
fn native_string_functions_use_bound_character_or_binary_output() {
    let sql = "SELECT SUBSTRING('é🙂Z', 2, 1), CONCAT('é', 123, -0.20), \
        CONCAT(X'61', '好'), SUBSTRING(X'E5A5BD', 2, 1), CONCAT('a', NULL), \
        CONCAT('é' COLLATE utf8mb4_bin, '好')";
    let statement = parse_statement(sql.as_bytes(), StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected string projections"));
    let Statement::Select { query, .. } = statement.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else { panic!("expected SELECT") };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected an executable string projection"));
    let mut values = Vec::new();
    plan.execute(
        &[],
        &PointReader::default(),
        ExecContext::default(),
        scalar::EvalContext::default(),
        |mut batches| {
            while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                values.extend(batch);
            }
            Ok(())
        },
    )
    .unwrap();
    let [result] = values.as_slice() else {
        panic!("expected one row")
    };
    assert!(matches!(result[0].view(), ScalarValueView::Text { bytes, .. } if bytes == "🙂".as_bytes()));
    assert!(
        matches!(result[1].view(), ScalarValueView::Text { bytes, .. } if bytes == "é123-0.20".as_bytes())
    );
    assert!(
        matches!(result[2].view(), ScalarValueView::Binary { bytes, .. } if bytes == "a好".as_bytes())
    );
    assert!(matches!(result[3].view(), ScalarValueView::Binary { bytes, .. } if bytes == [0xa5]));
    assert!(result[4].is_null());
    assert!(
        matches!(result[5].view(), ScalarValueView::Text { bytes, collation: text_type, .. }
        if bytes == "é好".as_bytes()
        && text_type == charset::TextCollation::Utf8mb4Bin)
    );
}

#[test]
fn charset_and_collation_use_the_declared_type_and_propagate_input_errors() {
    let run = |sql: &str| {
        let stmt = parse_statement(sql.as_bytes(), StackBounds { low: 0, high: usize::MAX }, Default::default())
            .unwrap_or_else(|_| panic!("parse {sql}"));
        let Statement::Select { query, .. } = stmt.classify::<StorageError>().unwrap_or_else(|_| panic!("classify {sql}"))
            else { panic!("expected SELECT") };
        let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog)).unwrap_or_else(|_| panic!("bind {sql}"));
        let mut rows = Vec::new();
        plan.execute(&[], &PointReader::default(), ExecContext::default(), scalar::EvalContext::default(), |mut batches| {
            while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? { rows.extend(batch); }
            Ok(())
        }).map(|()| rows)
    };
    let rows = run("SELECT CHARSET('😀'), COLLATION('ß' COLLATE UTF8_UNICODE_CI), \
                          COLLATION(NULL), COLLATION(X'FF'), CHARSET(X'FF'), CHARSET(42), CHARSET(NULL), \
                          'x' COLLATE utf8_bin = 'x ', X'78' = X'7820'").unwrap();
    let [row] = rows.as_slice() else {
        panic!("expected a single row");
    };
    for (label, expected) in
        row[..4]
            .iter()
            .zip(["utf8mb4", "utf8mb4_unicode_ci", "binary", "binary"])
    {
        assert!(
            matches!(label.view(), ScalarValueView::Text { bytes, collation: text_type, .. }
            if bytes == expected.as_bytes() && text_type == charset::TextCollation::DEFAULT)
        );
    }
    assert!(row[4..7]
        .iter()
        .all(|v| v.is_null() && v.to_logical_type().max_chars().is_some()));
    assert_eq!(&row[7..], [ScalarValue::integer(1), ScalarValue::integer(0)]);
    assert!(run("SELECT CHARSET(9223372036854775807 * 2)").is_err());
    assert!(run("SELECT COLLATION(9223372036854775807 * 2)").is_err());
}

#[test]
fn length_functions_execute_bound_text_binary_and_numeric_operands() {
    let sql = "SELECT LENGTH('好'), CHAR_LENGTH('好'), LENGTH(X'E5A5BD'), \
        CHARACTER_LENGTH(X'E5A5BD'), OCTET_LENGTH(''), LENGTH(-123), \
        CHAR_LENGTH(-12.30), LENGTH(0.00), LENGTH(NULL), CHAR_LENGTH(NULL)";
    let statement = parse_statement(sql.as_bytes(), StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default())
        .unwrap_or_else(|_| panic!("expected length projections"));
    let Statement::Select { query, .. } = statement.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else {
            panic!("expected SELECT");
        };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected an executable length projection"));
    let bigint = LogicalType::I64;
    let mut values = Vec::new();
    plan.execute(
        &[],
        &PointReader::default(),
        ExecContext::default(),
        scalar::EvalContext::default(),
        |mut batches| {
            assert_eq!(
                plan.columns()[8].descriptor,
                ColumnDesc {
                    logical_type: bigint.clone(),
                    nullable: true
                }
            );
            assert_eq!(
                plan.columns()[9].descriptor,
                ColumnDesc {
                    logical_type: LogicalType::NULL,
                    nullable: true
                }
            );
            while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                values.extend(batch);
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        values,
        [vec![
            ScalarValue::bigint(3),
            ScalarValue::bigint(1),
            ScalarValue::bigint(3),
            ScalarValue::bigint(3),
            ScalarValue::bigint(0),
            ScalarValue::bigint(4),
            ScalarValue::bigint(6),
            ScalarValue::bigint(4),
            ScalarValue::null(LogicalType::I64),
            ScalarValue::NULL,
        ]]
    );
}

#[test]
fn result_layout_uses_bound_predicate_types_and_nullability() {
    let statement = parse_statement(
        b"SELECT id = 1, id <=> NULL, id IS NULL, id = NULL FROM sample WHERE id = 1",
        StackBounds { low: 0, high: usize::MAX }, crate::CompileSettings::default(),
    ).unwrap_or_else(|_| panic!("expected SELECT"));
    let Statement::Select { query, .. } = statement.classify::<StorageError>()
        .unwrap_or_else(|_| panic!("expected SELECT")) else {
            panic!("expected SELECT");
        };
    let plan = prepare_select(b"test", query, false, || Ok(LocalCatalog))
        .unwrap_or_else(|_| panic!("expected predicate projection"));
    let logical_type = LogicalType::I32;
    let expected = [false, false, false, true].map(|nullable| ColumnDesc {
        logical_type: logical_type.clone(),
        nullable,
    });
    let mut values = Vec::new();
    plan.execute(
        &[],
        &PointReader::default(),
        ExecContext::default(),
        scalar::EvalContext::default(),
        |mut batches| {
            assert!((0..batches.layout().len())
                .map(|slot| batches.layout().column(slot).unwrap())
                .eq(&expected));
            while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                values.extend(batch);
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        values,
        [vec![
            ScalarValue::integer(1),
            ScalarValue::integer(0),
            ScalarValue::integer(0),
            ScalarValue::null(LogicalType::I32)
        ]]
    );
}
