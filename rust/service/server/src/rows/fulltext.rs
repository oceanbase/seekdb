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

pub(super) fn settings(
    table: &Table,
    index: &Index,
) -> Result<(usize, AnalyzerConfig, TextCollation), QueryError> {
    let IndexKind::Fulltext { parser, properties } = &index.kind else {
        return Err(QueryError::InvalidRow);
    };
    settings_for(table, index.column, parser, properties)
}

fn settings_for(
    table: &Table,
    column: u64,
    parser: &[u8],
    properties: &[u8],
) -> Result<(usize, AnalyzerConfig, TextCollation), QueryError> {
    let slot = table.columns.iter().position(|item| item.id == column)
        .ok_or(QueryError::InvalidRow)?;
    let column = table.layout.column(slot).and_then(|column| text_type(column.ty))
        .ok_or(QueryError::InvalidRow)?;
    let SqlCollation::Supported(collation) = column.collation else {
        return Err(QueryError::Unsupported);
    };
    let parser = if parser.is_empty() { Parser::Space } else {
        Parser::parse(parser).map_err(|_| QueryError::InvalidRow)?
    };
    let config = AnalyzerConfig::parse(parser, properties).map_err(|_| QueryError::InvalidRow)?;
    Ok((slot, config, collation))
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

pub(super) fn primary_key(id: DocId) -> RowKey {
    if id.starts_with(&[0; 8]) {
        let mut key = [0; 8];
        key.copy_from_slice(&id[8..]);
        RowKey::Signed(key)
    } else {
        RowKey::Heap(id)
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

pub(super) fn corpus_length(read: &TabletRead) -> Result<Option<(u64, u128)>, QueryError> {
    let Some(row) = read.get_many(&[STATISTICS_KEY])?.pop().flatten() else {
        return Ok(None);
    };
    let mut value = row.value.as_ref();
    let version = u64::from_le_bytes(super::take(&mut value)?);
    let tokens = u128::from_le_bytes(super::take(&mut value)?);
    if !value.is_empty() || version == 0 {
        return Err(QueryError::InvalidRow);
    }
    Ok(Some((version, tokens)))
}

pub(crate) fn refresh_statistics(
    instance: &Instance,
    source: &Snapshot,
    check: &impl Fn() -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    let engine = instance.engine();
    let tablets = instance.tablets();
    for index in instance.fulltext_index_tablets(source).map_err(QueryError::storage)? {
        check()?;
        let read = tablets.pin_read(index, source)?;
        let rows = read.scan(ScanRange {
            lower: Excluded(STATISTICS_KEY),
            upper: Unbounded,
            reverse: false,
            limit: usize::MAX,
        })?;
        // Sum the frequency of each term once for each visible posting.
        let mut tokens = 0u128;
        for (position, row) in rows.enumerate() {
            // Poll the connection between bounded groups of postings.
            if position.is_multiple_of(STATISTICS_CHECK_ROWS) {
                check()?;
            }
            let (_, row) = row?;
            let (frequency, _) = posting_counts(&row.value)?;
            tokens = tokens.checked_add(u128::from(frequency)).ok_or(QueryError::InvalidRow)?;
        }
        let mut value = [0; 24];
        value[..8].copy_from_slice(&source.version().to_le_bytes());
        value[8..].copy_from_slice(&tokens.to_le_bytes());
        check()?;
        let tx = engine.begin(Isolation::ReadCommitted, false).map_err(QueryError::Transaction)?;
        let staged = (|| {
            let statement = engine.begin_statement(&tx).map_err(QueryError::Transaction)?;
            let write = (|| {
                engine.lock_statement_batch(&tx, &statement, index, &[STATISTICS_KEY])
                    .map_err(QueryError::Transaction)?;
                let current = engine.statement_snapshot(&statement).map_err(QueryError::Transaction)?;
                let read = tablets.pin_read(index, &current)?;
                if corpus_length(&read)?.is_some_and(|(version, _)| version >= source.version()) {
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

fn postings(
    config: AnalyzerConfig,
    collation: TextCollation,
    control: ExecContext<'_>,
    primary: &[u8],
    field: Option<&Value>,
) -> Result<BTreeMap<Vec<u8>, PostingValue>, QueryError> {
    let mut postings = BTreeMap::new();
    let bytes = match field {
        None | Some(Value::Null) => return Ok(postings),
        Some(Value::Text(bytes, _)) => bytes,
        Some(_) => return Err(QueryError::InvalidRow),
    };
    let batch = analyze(config, bytes, collation, control, |_| Ok(()))?;
    let length = u64::try_from(batch.document_length).map_err(|_| QueryError::RowTooLarge)?;
    for term in batch.terms {
        control.check()?;
        let mut key = term_prefix(collation, &term.bytes)?;
        key.extend_from_slice(primary);
        let count = u64::try_from(term.frequency).map_err(|_| QueryError::RowTooLarge)?;
        let mut value: PostingValue = [0; 16];
        value[..8].copy_from_slice(&count.to_le_bytes());
        value[8..].copy_from_slice(&length.to_le_bytes());
        postings.insert(key, value);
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
    apply(settings(table, index)?, writer.control, primary, before, after, &mut stage)
}

pub(crate) struct Backfill<'a> {
    table: &'a Table,
    settings: (usize, AnalyzerConfig, TextCollation),
    control: ExecContext<'a>,
}

impl<'a> Backfill<'a> {
    pub(crate) fn new(
        table: &'a Table,
        index: &IndexDefinition,
        control: ExecContext<'a>,
    ) -> Result<Self, QueryError> {
        let IndexKind::Fulltext { parser, properties } = &index.kind else {
            return Err(QueryError::InvalidRow);
        };
        Ok(Self {
            table,
            settings: settings_for(table, index.column, parser, properties)?,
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
            self.settings,
            self.control,
            primary,
            before.as_ref().map(|row| row.values()),
            after.as_ref().map(|row| row.values()),
            write,
        )
    }
}

fn apply(
    (slot, config, collation): (usize, AnalyzerConfig, TextCollation),
    control: ExecContext<'_>,
    primary: &[u8],
    before: Option<&[Value]>,
    after: Option<&[Value]>,
    write: &mut IndexBuildWrite<'_, QueryError>,
) -> Result<(), QueryError> {
    let before = before.map(|row| row.get(slot).ok_or(QueryError::InvalidRow)).transpose()?;
    let after = after.map(|row| row.get(slot).ok_or(QueryError::InvalidRow)).transpose()?;
    if before == after {
        return Ok(());
    }
    let old = postings(config, collation, control, primary, before)?;
    let mut new = postings(config, collation, control, primary, after)?;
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
        let words = |text: &[u8]| {
            let field = Value::Text(text.into(), text_type);
            postings(parser, collation, ExecContext::default(), &primary, Some(&field)).unwrap()
        };
        let before = words(b"database database engine");
        let after = words(b"database engine");
        for (word, frequency) in [(b"database".as_slice(), 2), (b"engine".as_slice(), 1)] {
            let mut key = term_prefix(collation, word).unwrap();
            key.extend_from_slice(&primary);
            let old = decode_posting(&primary, &before[&key]).unwrap();
            let updated = decode_posting(&primary, &after[&key]).unwrap();
            assert_eq!((old.frequency, old.length), (frequency, 3));
            assert_eq!((updated.frequency, updated.length), (1, 2));
            assert_eq!(primary_key(updated.id).as_ref(), primary);
        }
    }
}
