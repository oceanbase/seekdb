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

use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};

use engine_runtime::{Index, IndexBuildWrite, IndexDefinition, IndexKind, Instance};
use executor::ExecContext;
use fulltext::ranker::{DocId, Posting};
use fulltext_analysis::{AnalysisError, AnalyzerConfig, Parser, TermBatch, TextError};
use row_data::Value;
use sql_types::{SqlCollation, SqlType, TextCollation, TextType, collation::equality_key};
use tablet_storage::TabletRead;
use transaction::{Isolation, Mutation, ScanRange, Snapshot};

use super::{RowKey, Table, Writer};
use crate::session::QueryError;

type PostingValue = [u8; 16];

// Posting keys always include a terminated term prefix and a document key.
const STATISTICS_KEY: &[u8] = &[0];
const STATISTICS_CHECK_ROWS: usize = 256;

pub(super) fn text_type(ty: SqlType) -> Option<TextType> {
    match ty {
        SqlType::Varchar(column) | SqlType::Char(column) => Some(column.text),
        SqlType::Text(column) => Some(column.text),
        _ => None,
    }
}

pub(super) struct IndexSettings {
    pub slots: Vec<usize>,
    pub config: AnalyzerConfig,
    pub collation: TextCollation,
}

pub(super) fn settings(table: &Table, index: &Index) -> Result<IndexSettings, QueryError> {
    settings_for(table, index.column, &index.kind)
}

fn settings_for(table: &Table, first: u64, kind: &IndexKind) -> Result<IndexSettings, QueryError> {
    let IndexKind::Fulltext { additional_columns, parser, properties } = kind else {
        return Err(QueryError::InvalidRow);
    };
    let mut slots = Vec::new();
    slots.try_reserve_exact(additional_columns.len() + 1).map_err(|_| QueryError::RowTooLarge)?;
    let mut collation = None;
    for id in std::iter::once(&first).chain(additional_columns) {
        let slot = table.columns.iter().position(|item| item.id == *id)
            .ok_or(QueryError::InvalidRow)?;
        let column = table.layout.column(slot).and_then(|column| text_type(column.ty))
            .ok_or(QueryError::InvalidRow)?;
        let SqlCollation::Supported(current) = column.collation else {
            return Err(QueryError::Unsupported);
        };
        if collation.is_some_and(|expected| expected != current) {
            return Err(QueryError::Unsupported);
        }
        collation = Some(current);
        slots.push(slot);
    }
    let parser = if parser.is_empty() { Parser::Space } else {
        Parser::parse(parser).map_err(|_| QueryError::InvalidRow)?
    };
    let config = AnalyzerConfig::parse(parser, properties).map_err(|_| QueryError::InvalidRow)?;
    Ok(IndexSettings { slots, config, collation: collation.ok_or(QueryError::InvalidRow)? })
}

pub(super) fn analyze(
    config: AnalyzerConfig,
    bytes: &[u8],
    collation: TextCollation,
    control: ExecContext<'_>,
    mut reserve: impl FnMut(usize) -> Result<(), executor::MemoryLimit>,
) -> Result<TermBatch, QueryError> {
    config.analyze_text(
        bytes, collation, || control.check().map_err(QueryError::from),
        |bytes| reserve(bytes).map_err(QueryError::from),
    )
        .map_err(|error| match error {
            AnalysisError::UnsupportedCharset => QueryError::Unsupported,
            AnalysisError::TextSemantics(TextError::Interrupted(error)) => error,
            AnalysisError::Allocation | AnalysisError::TextSemantics(TextError::Allocation) => {
                QueryError::RowTooLarge
            }
            AnalysisError::InvalidEncoding | AnalysisError::TextSemantics(TextError::InvalidToken) => {
                QueryError::InvalidRow
            }
        })
}

/// Escape the terminator, then append the ordered primary key at the caller.
/// Equality weights keep distinct spellings of the same word in one prefix.
pub(super) fn term_prefix(collation: TextCollation, bytes: &[u8]) -> Result<Vec<u8>, QueryError> {
    let weights = equality_key(collation, bytes).map_err(|_| QueryError::RowTooLarge)?;
    let mut key = Vec::new();
    key.try_reserve(weights.len().saturating_mul(2).saturating_add(18))
        .map_err(|_| QueryError::RowTooLarge)?;
    for byte in weights {
        key.push(byte);
        if byte == 0 {
            key.push(u8::MAX);
        }
    }
    key.extend_from_slice(&[0, 0]);
    Ok(key)
}

pub(super) fn posting_key(id: DocId) -> RowKey {
    if id.starts_with(&[0; 8]) {
        let mut key = [0; 8];
        key.copy_from_slice(&id[8..]);
        RowKey::Signed(key)
    } else {
        RowKey::Identifier(id)
    }
}

pub(super) fn document_id(key_tail: &[u8]) -> Result<DocId, QueryError> {
    let mut id = [0; 16];
    match key_tail.len() {
        8 => id[8..].copy_from_slice(key_tail),
        16 if !key_tail.starts_with(&[0; 8]) => id.copy_from_slice(key_tail),
        _ => return Err(QueryError::InvalidRow),
    }
    Ok(id)
}

pub(super) fn decode_posting(key_tail: &[u8], value: &[u8]) -> Result<Posting, QueryError> {
    let id = document_id(key_tail)?;
    let (frequency, length) = posting_counts(value)?;
    Ok(Posting { id, frequency, length })
}

fn posting_counts(mut value: &[u8]) -> Result<(u64, u64), QueryError> {
    let frequency = u64::from_le_bytes(super::take(&mut value)?);
    let length = u64::from_le_bytes(super::take(&mut value)?);
    if !value.is_empty() || frequency == 0 || frequency > length {
        return Err(QueryError::InvalidRow);
    }
    Ok((frequency, length))
}

pub(super) fn document_partition(id: DocId, leaves: usize) -> Result<usize, QueryError> {
    if leaves == 1 { return Ok(0); }
    let sequence = u64::from_be_bytes(id[8..].try_into().unwrap());
    let ordinal = (sequence % engine_runtime::MAX_PARTITIONS as u64) as usize;
    if ordinal < leaves { Ok(ordinal) } else { Err(QueryError::InvalidRow) }
}

pub(super) struct CorpusLengths {
    version: u64,
    row: std::sync::Arc<[u8]>,
}

impl CorpusLengths {
    pub(super) fn tokens(&self, ordinal: usize) -> u128 {
        let offset = 8 + ordinal * size_of::<u128>();
        u128::from_le_bytes(self.row[offset..offset + size_of::<u128>()].try_into().unwrap())
    }
}

pub(super) fn corpus_lengths(read: &TabletRead, leaves: usize) -> Result<Option<CorpusLengths>, QueryError> {
    let Some(row) = read.get_many(&[STATISTICS_KEY])?.pop().flatten() else {
        return Ok(None);
    };
    let mut bytes = row.value.as_ref();
    let version = u64::from_le_bytes(super::take(&mut bytes)?);
    if bytes.len() != leaves * size_of::<u128>() || version == 0 {
        return Err(QueryError::InvalidRow);
    }
    Ok(Some(CorpusLengths { version, row: row.value }))
}

pub(crate) fn refresh_statistics(
    instance: &Instance,
    source: &Snapshot,
    check: &impl Fn() -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    let engine = instance.engine();
    let tablets = instance.tablets();
    for (index, leaves) in instance.fulltext_index_tablets(source).map_err(QueryError::storage)? {
        check()?;
        let read = tablets.pin_read(index, source)?;
        let rows = read.scan(ScanRange {
            lower: Excluded(STATISTICS_KEY),
            upper: Unbounded,
            reverse: false,
            limit: usize::MAX,
        })?;
        // Sum the frequency of each term once for each visible posting.
        let mut tokens = vec![0u128; leaves];
        for (position, row) in rows.enumerate() {
            // Poll the connection between bounded groups of postings.
            if position.is_multiple_of(STATISTICS_CHECK_ROWS) {
                check()?;
            }
            let (key, row) = row?;
            let ordinal = if leaves > 1 {
                let (_, document) = key.split_last_chunk::<16>().ok_or(QueryError::InvalidRow)?;
                document_partition(*document, leaves)?
            } else { 0 };
            let (frequency, _) = posting_counts(&row.value)?;
            tokens[ordinal] = tokens[ordinal].checked_add(u128::from(frequency)).ok_or(QueryError::InvalidRow)?;
        }
        let mut value = Vec::with_capacity(8 + leaves * size_of::<u128>());
        value.extend_from_slice(&source.version().to_le_bytes());
        for tokens in tokens { value.extend_from_slice(&tokens.to_le_bytes()); }
        check()?;
        let tx = engine.begin(Isolation::ReadCommitted, false).map_err(QueryError::Transaction)?;
        let staged = (|| {
            let statement = engine.begin_statement(&tx).map_err(QueryError::Transaction)?;
            let write = (|| {
                engine.lock_statement_batch(&tx, &statement, index, &[STATISTICS_KEY])
                    .map_err(QueryError::Transaction)?;
                let current = engine.statement_snapshot(&statement).map_err(QueryError::Transaction)?;
                let read = tablets.pin_read(index, &current)?;
                if corpus_lengths(&read, leaves)?.is_some_and(|lengths| lengths.version >= source.version()) {
                    return Ok(());
                }
                let mutation = Mutation::put(STATISTICS_KEY, &value);
                engine.write_statement_batch(&tx, &statement, index, &[mutation])
                    .map_err(QueryError::Transaction)
            })();
            let end = engine.end_statement(&tx, &statement, write.is_err());
            write?;
            end.map_err(QueryError::Transaction)
        })();
        if let Err(error) = staged.and_then(|()| check()) {
            engine.abort(&tx).map_err(QueryError::Transaction)?;
            return Err(error);
        }
        engine.commit(&tx).map_err(QueryError::Transaction)?;
    }
    Ok(())
}

fn postings<'a>(
    settings: &IndexSettings,
    control: ExecContext<'_>,
    primary: &[u8],
    fields: impl Iterator<Item = Result<&'a Value, QueryError>>,
) -> Result<BTreeMap<Vec<u8>, PostingValue>, QueryError> {
    let mut postings = BTreeMap::<_, PostingValue>::new();
    let mut document_length = 0u64;
    for field in fields {
        let bytes = match field? {
            Value::Null => continue,
            Value::Text(bytes, _) => bytes,
            _ => return Err(QueryError::InvalidRow),
        };
        let batch = analyze(settings.config, bytes, settings.collation, control, |_| Ok(()))?;
        let length = u64::try_from(batch.document_length).map_err(|_| QueryError::RowTooLarge)?;
        document_length = document_length.checked_add(length).ok_or(QueryError::RowTooLarge)?;
        for term in batch.terms {
            control.check()?;
            let mut key = term_prefix(settings.collation, &term.bytes)?;
            key.extend_from_slice(primary);
            let count = u64::try_from(term.frequency).map_err(|_| QueryError::RowTooLarge)?;
            let value = postings.entry(key).or_default();
            let previous = u64::from_le_bytes(value[..8].try_into().unwrap());
            let frequency = previous.checked_add(count).ok_or(QueryError::RowTooLarge)?;
            value[..8].copy_from_slice(&frequency.to_le_bytes());
        }
    }
    for value in postings.values_mut() {
        control.check()?;
        value[8..].copy_from_slice(&document_length.to_le_bytes());
    }
    Ok(postings)
}

pub(super) fn maintain(
    writer: &Writer<'_>,
    table: &Table,
    index: &Index,
    primary: &[u8],
    before: Option<&[Value]>,
    after: Option<&[Value]>,
) -> Result<(), QueryError> {
    let mut stage = |mutation: Mutation<'_>| writer.instance
        .write_index_row(writer.tx, writer.statement, index, mutation)
        .map_err(QueryError::storage);
    apply(table, &settings(table, index)?, writer.control, primary, before, after, &mut stage)
}

pub(crate) struct Backfill<'a> {
    table: &'a Table,
    settings: IndexSettings,
    control: ExecContext<'a>,
}

impl<'a> Backfill<'a> {
    pub(crate) fn new(
        table: &'a Table,
        index: &IndexDefinition,
        control: ExecContext<'a>,
    ) -> Result<Self, QueryError> {
        Ok(Self {
            table,
            settings: settings_for(table, index.column, &index.kind)?,
            control,
        })
    }

    pub(crate) fn project(
        &self,
        primary: &[u8],
        before: Option<&[u8]>,
        after: Option<&[u8]>,
        write: &mut IndexBuildWrite<'_, QueryError>,
    ) -> Result<(), QueryError> {
        let before = before.map(|row| self.table.decode(row)).transpose()?;
        let after = after.map(|row| self.table.decode(row)).transpose()?;
        apply(
            self.table,
            &self.settings,
            self.control,
            primary,
            before.as_ref().map(|row| row.values()),
            after.as_ref().map(|row| row.values()),
            write,
        )
    }
}

fn apply<'a>(
    table: &Table,
    settings: &IndexSettings,
    control: ExecContext<'_>,
    primary: &[u8],
    before: Option<&'a [Value]>,
    after: Option<&'a [Value]>,
    write: &mut IndexBuildWrite<'_, QueryError>,
) -> Result<(), QueryError> {
    let before_key = before.map(|row| table.posting_suffix(row, primary)).transpose()?.unwrap_or(primary);
    let after_key = after.map(|row| table.posting_suffix(row, primary)).transpose()?.unwrap_or(primary);
    if let (Some(before), Some(after)) = (before, after) {
        if before_key == after_key && settings.slots.iter().all(|&slot| before.get(slot) == after.get(slot)) {
            return Ok(());
        }
    }
    let fields = |row: Option<&'a [Value]>| {
        row.into_iter().flat_map(|row| {
            settings.slots.iter().map(|&slot| row.get(slot).ok_or(QueryError::InvalidRow))
        })
    };
    let old = postings(settings, control, before_key, fields(before))?;
    let mut new = postings(settings, control, after_key, fields(after))?;
    for (key, old) in old {
        control.check()?;
        match new.remove(&key) {
            Some(value) if value != old => write(Mutation::update(&key, &value, &old))?,
            Some(_) => {}
            None => write(Mutation::delete_row(&key, Some(&key), &old))?,
        }
    }
    for (key, value) in new {
        control.check()?;
        write(Mutation::put(&key, &value))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_types::{CollationCoercibility, TextType};

    #[test]
    fn posting_storage_keeps_frequency_and_document_length_after_an_edit() {
        let parser = AnalyzerConfig::parse(Parser::Space, b"{}").unwrap();
        let collation = TextCollation::Utf8mb4GeneralCi;
        let text_type = TextType::utf8mb4(collation, CollationCoercibility::Implicit);
        let primary = super::super::key(-51);
        let settings = IndexSettings { slots: vec![1, 2], config: parser, collation };
        let words = |first: &[u8], second: &[u8]| {
            let fields = [Value::Text(first.into(), text_type), Value::Text(second.into(), text_type)];
            postings(&settings, ExecContext::default(), &primary, fields.iter().map(Ok)).unwrap()
        };
        let before = words(b"database", b"database engine");
        let after = words(b"database", b"engine");
        for (word, frequency) in [(b"database".as_slice(), 2), (b"engine".as_slice(), 1)] {
            let mut key = term_prefix(collation, word).unwrap();
            key.extend_from_slice(&primary);
            let old = decode_posting(&primary, &before[&key]).unwrap();
            let updated = decode_posting(&primary, &after[&key]).unwrap();
            assert_eq!((old.frequency, old.length), (frequency, 3));
            assert_eq!((updated.frequency, updated.length), (1, 2));
            assert_eq!(posting_key(updated.id).as_ref(), primary);
        }
    }
}
