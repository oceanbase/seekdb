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

use super::{Access, BindingId, ScanSource, VirtualSource};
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
use sql_types::RowLayout;
use values::{RowAccess, ScalarValue};
use row_store::{IndexEncoding, KeyFormat};
use std::ops::RangeInclusive;

pub(crate) enum BaseRead {
    Stored { table: Relation, reads: Vec<(usize, TabletRead)>, with_oid: Option<RowLayout>, for_update: bool },
    Virtual { layout: RowLayout, rows: std::sync::Arc<Vec<Vec<ScalarValue>>> },
}

pub(crate) enum Probe {
    Clustered(IndexEncoding),
    Secondary { read: TabletRead, encoding: IndexEncoding, format: KeyFormat, id: Oid },
}

impl Access<'_> {
    fn open_base(&self, version: &BindingId, slots: Option<&[usize]>) -> error::Result<BaseRead> {
        if let ScanSource::Transition(image) = version.source {
            return self.transitions.as_ref().ok_or_else(sql_error::invalid_row)?.scan(image);
        }
        if let ScanSource::Virtual(source) = version.source {
            use catalog::SystemView;
            let (config, settings) = self.settings.ok_or_else(sql_error::invalid_row)?;
            let rows = match source {
                VirtualSource::System(SystemView::Activity) => self.instance.backends.rows(),
                VirtualSource::System(SystemView::Settings) => {
                    crate::Session::settings_rows(config, settings, self.owner)
                }
                VirtualSource::System(SystemView::FileSettings) => crate::system_view::file_settings(config)?,
                _ => {
                    let tx = self.owner.map(|owner| self.instance.engine().catalog_transaction(owner));
                    let tx = tx.as_ref().map(|tx| tx as &dyn catalog_storage::Edit);
                    let role = Oid(settings.current_role());
                    let resolver = self.resolver()?;
                    match source {
                        VirtualSource::Sequence => vec![resolver.sequence_row(version.version.oid, role, tx)?],
                        VirtualSource::System(view) => resolver.metadata(view, role, tx)?,
                    }
                }
            };
            return Ok(BaseRead::Virtual {
                layout: crate::system_view::layout(source.fields()),
                rows: std::sync::Arc::new(rows),
            });
        }
        let table = self.resolve(version)?;
        let layout = table.codec().layout();
        let with_oid = slots.is_none_or(|s| s.contains(&layout.len())).then(|| {
            let columns = (0..layout.len()).map(|i| layout.column(i).unwrap().clone());
            RowLayout::new(columns.chain([sql_types::ColumnDesc {
                sql_type: sql_types::Oid::OID.sql_type(),
                nullable: false,
            }]).collect())
        });
        // Selected slots are ordered and deduplicated by the executor.
        // Only pass real attributes through the parent-to-leaf mapping.
        let slots = slots.map(|s| s.strip_suffix(&[layout.len()]).unwrap_or(s));
        let reads = self.binding(version)?
            .leaves()
            .map(|(i, leaf)| {
                let projection = match slots {
                    Some(slots) => leaf.codec().projection(&leaf.leaf_slots(slots)?)?,
                    None => None,
                };
                Ok((i, self.instance.engine().read(
                    leaf.leaf()?.base.tablet,
                    &self.snapshot,
                    projection.as_deref(),
                )?))
            })
            .collect::<error::Result<_>>()?;
        Ok(BaseRead::Stored { table, reads, with_oid, for_update: self.binding(version)?.for_update })
    }
}

pub(super) struct LeafCursor<'a> {
    parent: &'a RowLayout,
    table: &'a Relation,
    rows: crate::RowCursor<'a>,
    lock: Option<(engine::CatalogTransaction<'a>, u64)>,
}

impl<'a> LeafCursor<'a> {
    pub(super) fn advance(&mut self) -> error::Result<Option<values::Row>> {
        let Some((key, row)) = self.rows.advance_keyed()? else { return Ok(None) };
        if let Some((tx, version)) = &self.lock {
            use catalog_storage::{Edit, RowLockResult};
            match tx.lock_row(self.table.leaf()?.base.tablet, &key, *version)? {
                RowLockResult::Locked => {}
                RowLockResult::Updated | RowLockResult::Deleted =>
                    return Err(error::transaction::Failure::StaleWrite.into()),
            }
        }
        Ok(Some(self.table.parent_row(self.parent, row)?))
    }
}

fn endpoints(bounds: ScanBounds) -> (Option<i64>, Option<i64>) {
    match bounds {
        ScanBounds::Full => (None, None),
        ScanBounds::PrimaryKey(key) => (Some(key), Some(key)),
        ScanBounds::PrimaryRange { first, last } => (Some(first), Some(last)),
    }
}

impl executor::PortalReader for Access<'_> {
    fn portal_scan(
        &self, version: &BindingId, slots: Option<&[usize]>, bounds: ScanBounds,
    ) -> error::Result<executor::PortalScan<error::Error>> {
        match self.open_base(version, slots)? {
            BaseRead::Virtual { rows, .. } if matches!(bounds, ScanBounds::Full) =>
                Ok(Box::new((0..rows.len()).map(move |index| Ok(rows[index].clone())))),
            BaseRead::Virtual { .. } => Err(sql_error::unsupported()),
            BaseRead::Stored { for_update: true, .. } => Err(sql_error::unsupported()),
            BaseRead::Stored { table, reads, with_oid, .. } => {
                use std::ops::Bound::{Included, Excluded, Unbounded};
                let (first, last) = endpoints(bounds);
                let streams = reads.into_iter().map(|(index, read)| {
                    let engine = self.instance.engine().clone();
                    let snapshot = self.snapshot.clone();
                    let columns = read.columns().map(<[u32]>::to_vec);
                    let table = table.clone();
                    let with_oid = with_oid.clone();
                    let mut lower = first.map_or(Unbounded, |n| Included(row_store::key(n).to_vec()));
                    let upper = last.map(row_store::key);
                    // A tablet scan borrows MVCC pages on its worker. Suspend at the
                    // exclusive physical key so the next command can run on any worker.
                    std::iter::from_fn(move || {
                        let next = || -> error::Result<Option<_>> {
                            let leaf = &table.leaves()[index];
                            let read = engine.read(leaf.leaf()?.base.tablet, &snapshot, columns.as_deref())?;
                            let mut scan = read.scan(engine::ScanRange {
                                lower: lower.as_ref().map(Vec::as_slice),
                                upper: upper.as_ref().map_or(Unbounded, |key| Included(key.as_slice())),
                                reverse: false,
                                limit: 1,
                            })?;
                            let Some((key, value)) = scan.next().transpose()? else { return Ok(None) };
                            let data = leaf.codec().decode(&key, &value.value, read.columns())?;
                            let parent = table.codec().layout();
                            let row = ScanRow {
                                data: leaf.parent_row(parent, data)?,
                                origin: with_oid.as_ref().map(|layout| (layout, leaf.oid())),
                            };
                            let values = row.into_row_values(with_oid.as_ref().unwrap_or(parent))
                                .map_err(scalar::Error::from)?;
                            Ok(Some((key, values)))
                        };
                        next().transpose().map(|record| record.map(|(key, values)| {
                            lower = Excluded(key);
                            values
                        }))
                    })
                }).collect::<Vec<_>>();
                Ok(Box::new(streams.into_iter().flatten()))
            }
        }
    }
}

pub(super) fn scan<'a>(
    parent: &'a Relation,
    table: &'a Relation,
    read: &'a TabletRead,
    selection: ScanBounds,
) -> error::Result<LeafCursor<'a>> {
    let (first, last) = endpoints(selection);
    Ok(LeafCursor {
        parent: parent.codec().layout(),
        table,
        rows: row_store::scan(table.codec(), read, first, last)?,
        lock: None,
    })
}

pub(crate) enum QueryCursor<'a> {
    Stored(std::vec::IntoIter<LeafCursor<'a>>, Option<&'a RowLayout>),
    Virtual { layout: &'a RowLayout, rows: std::slice::Iter<'a, Vec<ScalarValue>> },
}

/// A scan can expose the physical leaf identity without extending the
/// stored row or growing its value buffer.
struct ScanRow<'a> {
    data: values::Row,
    origin: Option<(&'a RowLayout, Oid)>,
}

impl RowAccess for ScanRow<'_> {
    fn column_count(&self) -> usize {
        self.data.column_count() + usize::from(self.origin.is_some())
    }
    fn value<'a>(
        &'a self,
        slot: usize,
        ty: &'a sql_types::SqlType,
    ) -> Result<values::ScalarValueView<'a>, values::Error> {
        if let Some((_, oid)) = self.origin.filter(|_| slot == self.data.column_count()) {
            return values::ScalarValueView::signed_with_type(ty, oid.into());
        }
        self.data.value(slot, ty)
    }
}

impl Cursor for QueryCursor<'_> {
    type Error = error::Error;

    fn advance(&mut self) -> error::Result<Option<impl RowAccess + '_>> {
        match self {
            Self::Stored(cursors, with_oid) => {
                while let Some(cursor) = cursors.as_mut_slice().first_mut() {
                    if let Some(row) = cursor.advance()? {
                        return Ok(Some(ScanRow {
                            data: row,
                            origin: with_oid.map(|layout| (layout, cursor.table.oid())),
                        }));
                    }
                    cursors.next();
                }
                Ok(None)
            }
            Self::Virtual { layout, rows } => rows
                .next()
                .map(|row| values::Row::new(layout, row.clone())
                    .map(|data| ScanRow { data, origin: None })
                    .map_err(|_| sql_error::invalid_row()))
                .transpose(),
        }
    }
}

impl ReadTypes for Access<'_> {
    fn memory_budget(&self) -> Option<&executor::MemoryBudget> {
        Some(self.memory)
    }

    type Table = BindingId;
    type Error = error::Error;
}

impl ScanReader for Access<'_> {
    fn layout(storage: &BaseRead) -> &RowLayout {
        match storage {
            BaseRead::Stored { table, with_oid, .. } => {
                with_oid.as_ref().unwrap_or_else(|| table.codec().layout())
            }
            BaseRead::Virtual { layout, .. } => layout,
        }
    }

    type Storage = BaseRead;
    type Cursor<'a>
        = QueryCursor<'a>
    where
        Self: 'a;

    fn prepare(&self, table: &BindingId) -> error::Result<BaseRead> {
        self.open_base(table, None)
    }

    fn prepare_selected(
        &self,
        table: &BindingId,
        slots: &[usize],
    ) -> error::Result<BaseRead> {
        self.open_base(table, Some(slots))
    }

    fn scan<'a>(
        &'a self,
        table: &'a BaseRead,
        selection: ScanBounds,
    ) -> error::Result<QueryCursor<'a>> {
        match table {
            BaseRead::Stored { table, reads, with_oid, for_update } => {
                let cursors = reads.iter()
                    .map(|(i, read)| {
                        let mut cursor = scan(table, &table.leaves()[*i], read, selection)?;
                        if *for_update {
                            let tx = self.owner.ok_or_else(sql_error::invalid_row)?;
                            if tx.is_read_only() {
                                return Err(error::transaction::Failure::ReadOnly.into());
                            }
                            cursor.lock = Some((self.instance.engine().catalog_transaction(tx), self.snapshot.version()));
                        }
                        Ok(cursor)
                    })
                    .collect::<error::Result<Vec<_>>>()?;
                Ok(QueryCursor::Stored(cursors.into_iter(), with_oid.as_ref()))
            }
            BaseRead::Virtual { layout, rows } if matches!(selection, ScanBounds::Full) => {
                Ok(QueryCursor::Virtual {
                    layout,
                    rows: rows.iter(),
                })
            }
            _ => Err(sql_error::unsupported()),
        }
    }
}

impl<'tx> IndexReader for Access<'tx> {
    type Index = Oid;
    type Probe = Probe;

    fn invalid_row() -> error::Error {
        sql_error::invalid_row()
    }

    fn prepare_index(&self, base: &BaseRead, id: &Oid) -> error::Result<Probe> {
        let BaseRead::Stored { table, .. } = base else {
            return Err(sql_error::invalid_row());
        };
        let target = table.index_target(*id)?;
        if target.tablet == table.leaf()?.base.tablet {
            return Ok(Probe::Clustered(target.encoding));
        }
        let read = self
            .instance
            .engine()
            .read(target.tablet, &self.snapshot, None)?;
        Ok(Probe::Secondary {
            read,
            encoding: target.encoding,
            format: target.key_format(0).unwrap_or_default(),
            id: *id,
        })
    }

    fn tuple_rows<'a>(
        &'a self, base: &'a BaseRead, probe: &'a Probe, key: &executor::plan::TupleSearch,
        check: &mut dyn FnMut() -> error::Result<()>,
    ) -> error::Result<Box<dyn Iterator<Item = error::Result<Vec<ScalarValue>>> + 'a>> {
        use scalar::Comparison;
        let BaseRead::Stored { table, reads, with_oid, .. } = base else { return Err(sql_error::invalid_row()) };
        let Probe::Secondary { read: index, encoding: IndexEncoding::Tuple, id, .. } = probe else { return Err(sql_error::invalid_row()) };
        let lower = (key.comparison != Comparison::Le).then_some(key.bound.as_slice());
        let upper = (key.comparison != Comparison::Ge).then_some(key.bound.as_slice());
        let target = table.index_target(*id)?;
        let rows = row_store::tuple_range(index, target, lower, upper)?;
        let finish = move |mut values: Vec<ScalarValue>| {
            if with_oid.is_some() { values.push(ScalarValue::bigint(i64::from(table.oid()))); }
            values
        };
        if key.bitmap {
            let mut bitmap = row_store::LocatorBitmap::default();
            for row in rows {
                check()?;
                bitmap.insert(&row?.1)?;
            }
            let [(_, read)] = reads.as_slice() else { return Err(sql_error::invalid_row()) };
            return Ok(Box::new(bitmap.locators().map(move |id| {
                let mut point = row_store::scan(table.codec(), read, Some(id), Some(id))?;
                let row = point.advance()?.ok_or_else(sql_error::invalid_row)?;
                Ok(finish(row.into_values()))
            })));
        }
        let covering = target.covering_key(table.codec()).ok_or_else(sql_error::invalid_row)?;
        Ok(Box::new(rows.map(move |row| {
            let (key, payload) = row?;
            Ok(finish(covering.decode(table.codec(), &key, &payload)?))
        })))
    }

    fn lookup(
        &self,
        base: &BaseRead,
        probe: &Probe,
        key: &executor::plan::IndexSearch,
    ) -> error::Result<impl Iterator<Item = error::Result<i64>> + use<'tx>> {
        let BaseRead::Stored { reads, .. } = base else {
            return Err(sql_error::invalid_row());
        };
        let (read, encoding, format) = match probe {
            Probe::Clustered(encoding) => (
                &reads.first().ok_or_else(sql_error::invalid_row)?.1,
                *encoding,
                KeyFormat::default(),
            ),
            Probe::Secondary { read, encoding, format, .. } => (read, *encoding, *format),
        };
        use executor::plan::IndexSearch;
        let cursor = match key {
            IndexSearch::Point(value) => row_store::lookup(read, encoding, format, value)?,
            IndexSearch::SignedRange { lower, upper } if encoding == IndexEncoding::Signed =>
                row_store::signed_range(read, *lower, *upper)?,
            _ => return Err(sql_error::invalid_row()),
        };
        Ok(cursor.map(|key| key.map_err(Into::into)))
    }
}

impl AnnReader for Access<'_> {
    fn ann(
        &self,
        _: &BindingId,
        _: &AnnSearch,
    ) -> error::Result<(Vec<u64>, impl CandidateLookup<Error = error::Error>)> {
        Err::<(Vec<u64>, NoIndex), _>(sql_error::unsupported())
    }
}

impl FulltextReader for Access<'_> {
    fn fulltext(
        &self,
        _: &BindingId,
        _: &FulltextSearch,
    ) -> error::Result<impl FulltextSource<Error = error::Error>> {
        Err::<NoIndex, _>(sql_error::unsupported())
    }
}

impl PartitionedReader for Access<'_> {
    fn worker_unavailable() -> error::Error {
        sql_error::unsupported()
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
