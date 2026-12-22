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
    Stored { table: Relation, reads: Vec<(usize, TabletRead)>, with_oid: Option<RowLayout> },
    Virtual { layout: RowLayout, rows: std::sync::Arc<Vec<Vec<ScalarValue>>> },
}

pub(crate) enum Probe {
    Clustered,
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
        Ok(BaseRead::Stored { table, reads, with_oid })
    }
}

pub(super) struct LeafCursor<'a> {
    parent: &'a RowLayout,
    table: &'a Relation,
    rows: crate::RowCursor<'a>,
}

impl<'a> LeafCursor<'a> {
    pub(super) fn advance(&mut self) -> error::Result<Option<values::Row>> {
        Ok(self
            .rows
            .advance()?
            .map(|row| self.table.parent_row(self.parent, row))
            .transpose()?)
    }
}

fn endpoints(bounds: ScanBounds) -> (Option<i64>, Option<i64>) {
    match bounds {
        ScanBounds::Full => (None, None),
        ScanBounds::PrimaryKey(key) => (Some(key), Some(key)),
        ScanBounds::PrimaryRange { first, last } => (Some(first), Some(last)),
    }
}

// Storage cursors borrow worker-local MVCC pages. Keep the snapshot and
// exclusive physical key. Buffer bounded raw records only after a second
// request. SQL decoding, predicates and projections remain demand driven.
#[derive(Clone)]
struct Resumable {
    memory: executor::MemoryBudget,
    engine: std::sync::Arc<engine::StorageEngine>,
    snapshot: engine::Snapshot,
    tablet: engine::TabletId,
    columns: Option<Vec<u32>>,
}

impl Resumable {
    fn new(access: &Access<'_>, read: &TabletRead, tablet: engine::TabletId) -> Self {
        Self {
            memory: access.memory.clone(),
            engine: access.instance.engine().clone(),
            snapshot: access.snapshot.clone(),
            tablet,
            columns: read.columns().map(<[u32]>::to_vec),
        }
    }

    fn open(&self) -> error::Result<TabletRead> {
        Ok(self.engine.read(self.tablet, &self.snapshot, self.columns.as_deref())?)
    }
}

impl storage_row::RowRead for Resumable {
    type Rows = Box<dyn Iterator<Item = error::Result<storage_row::ScannedRow>> + Send>;

    fn columns(&self) -> Option<&[u32]> { self.columns.as_deref() }

    fn contains_key(&self, key: &[u8]) -> error::Result<bool> { self.open()?.contains_key(key) }

    fn scan(&self, range: engine::ScanRange<'_>) -> error::Result<Self::Rows> {
        use std::ops::Bound::Excluded;
        let read = self.clone();
        let mut lower = range.lower.map(<[u8]>::to_vec);
        let mut upper = range.upper.map(<[u8]>::to_vec);
        let reverse = range.reverse;
        let mut remaining = range.limit;
        let mut page = Vec::new().into_iter();
        let mut charge = None;
        let mut width = 1;
        Ok(Box::new(std::iter::from_fn(move || {
            if let Some(record) = page.next() {
                return Some(Ok(record));
            }
            drop(charge.take());
            if remaining == 0 { return None; }
            let range = engine::ScanRange {
                lower: lower.as_ref().map(Vec::as_slice),
                upper: upper.as_ref().map(Vec::as_slice),
                reverse,
                limit: width.min(remaining),
            };
            let mut scan = match read.open().and_then(|r| storage_row::RowRead::scan(&r, range)) {
                Ok(scan) => scan,
                Err(e) => return Some(Err(e)),
            };
            let first = match scan.next()? {
                Ok(row) => row,
                Err(e) => return Some(Err(e)),
            };
            let mut buffer = Vec::new();
            let mut reserved = read.memory.reserve();
            for row in scan {
                // If the next record fails or does not fit, retry it on demand
                // from the last retained key. Never mask or expose an error early.
                let Ok((key, value)) = row else { break };
                if reserved.reserve_slot(&mut buffer).is_err()
                    || reserved.grow(key.capacity() + value.len()).is_err() {
                    break;
                }
                buffer.push((key, value));
            }
            let last = buffer.last().unwrap_or(&first);
            let bound = if reverse { &mut upper } else { &mut lower };
            *bound = Excluded(last.0.clone());
            remaining -= buffer.len() + 1;
            width = (width * 4).min(64);
            page = buffer.into_iter();
            charge = Some(reserved);
            Some(Ok(first))
        })))
    }
}

impl executor::ResumableReader for Access<'_> {
    fn resume_index(
        &self, base: &BaseRead, probe: &Probe, key: &executor::plan::IndexSearch,
        check: &mut dyn FnMut() -> error::Result<()>,
    ) -> error::Result<executor::OwnedScan<error::Error>> {
        if let executor::plan::IndexSearch::Tuple(bounds) = key {
            return Ok(Box::new(tuple_stream(base, probe, bounds, check, &|r,t| Resumable::new(self,r,t))?));
        }
        let keys = lookup_stream(base, probe, key, &|r,t| Resumable::new(self,r,t))?;
        let BaseRead::Stored { table, reads, with_oid } = base else {
            return Err(sql_error::invalid_row());
        };
        let table = table.clone();
        let reads = reads.iter().map(|(i,r)| {
            Ok((*i, Resumable::new(self,r,table.leaves()[*i].leaf()?.base.tablet)))
        }).collect::<error::Result<Vec<_>>>()?;
        let with_oid = with_oid.clone();
        Ok(Box::new(keys.filter_map(move |key| {
            let next = || -> error::Result<Option<Vec<ScalarValue>>> {
                let id = key?;
                for (index, read) in &reads {
                    let leaf = &table.leaves()[*index];
                    let read = read.open()?;
                    let mut rows = scan(&table, leaf, &read, ScanBounds::PrimaryKey(id))?;
                    if let Some(data) = rows.advance()? {
                        let row = ScanRow { data, origin: with_oid.as_ref().map(|l| (l, leaf.oid())) };
                        return Ok(Some(row.into_row_values(with_oid.as_ref().unwrap_or(table.codec().layout()))
                            .map_err(scalar::Error::from)?));
                    }
                }
                Ok(None)
            };
            next().transpose()
        })))
    }

    fn resume_scan(
        &self, version: &BindingId, slots: Option<&[usize]>, bounds: ScanBounds,
    ) -> error::Result<executor::OwnedScan<error::Error>> {
        match self.open_base(version, slots)? {
            BaseRead::Virtual { rows, .. } if matches!(bounds, ScanBounds::Full) =>
                Ok(Box::new((0..rows.len()).map(move |index| Ok(rows[index].clone())))),
            BaseRead::Virtual { .. } => Err(sql_error::unsupported()),
            BaseRead::Stored { table, reads, with_oid } => {
                use std::ops::Bound::{Included, Unbounded};
                use storage_row::RowRead;
                let (first, last) = endpoints(bounds);
                let streams = reads.into_iter().map(|(index, read)| {
                    let table = table.clone();
                    let with_oid = with_oid.clone();
                    let read = Resumable::new(self, &read, table.leaves()[index].leaf()?.base.tablet);
                    let rows = read.scan(engine::ScanRange {
                        lower: first.map(row_store::key).as_ref().map_or(Unbounded, |k| Included(k.as_slice())),
                        upper: last.map(row_store::key).as_ref().map_or(Unbounded, |k| Included(k.as_slice())),
                        reverse: false,
                        limit: usize::MAX,
                    })?;
                    Ok(rows.map(move |record| {
                        let (key, value) = record?;
                        let leaf = &table.leaves()[index];
                        let data = leaf.codec().decode(&key, &value, read.columns())?;
                        let parent = table.codec().layout();
                        let row = ScanRow {
                            data: leaf.parent_row(parent, data)?,
                            origin: with_oid.as_ref().map(|layout| (layout, leaf.oid())),
                        };
                        Ok(row.into_row_values(with_oid.as_ref().unwrap_or(parent)).map_err(scalar::Error::from)?)
                    }))
                }).collect::<error::Result<Vec<_>>>()?;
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
            BaseRead::Stored { table, reads, with_oid } => {
                let cursors = reads.iter()
                    .map(|(i, read)| scan(table, &table.leaves()[*i], read, selection))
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
            return Ok(Probe::Clustered);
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
        Ok(Box::new(tuple_stream(base, probe, key, check, &|r, _| r.clone())?))
    }

    fn lookup(
        &self,
        base: &BaseRead,
        probe: &Probe,
        key: &executor::plan::IndexSearch,
    ) -> error::Result<impl Iterator<Item = error::Result<i64>> + use<'tx>> {
        lookup_stream(base, probe, key, &|r, _| r.clone())
    }
}

fn tuple_stream<R: storage_row::RowRead>(
    base: &BaseRead, probe: &Probe, key: &executor::plan::TupleSearch,
    check: &mut dyn FnMut() -> error::Result<()>,
    wrap: &dyn Fn(&TabletRead, engine::TabletId) -> R,
) -> error::Result<impl Iterator<Item = error::Result<Vec<ScalarValue>>> + use<R>> {
        use scalar::Comparison;
        let BaseRead::Stored { table, reads, with_oid } = base else { return Err(sql_error::invalid_row()) };
        let Probe::Secondary { read: index, encoding: IndexEncoding::Tuple, id, .. } = probe else { return Err(sql_error::invalid_row()) };
        let table = table.clone();
        let has_oid = with_oid.is_some();
        let index = wrap(index, table.index_target(*id)?.tablet);
        let lower = (key.comparison != Comparison::Le).then_some(key.bound.as_slice());
        let upper = (key.comparison != Comparison::Ge).then_some(key.bound.as_slice());
        let target = table.index_target(*id)?;
        let rows = row_store::tuple_range(&index, target, lower, upper)?;
        let oid = table.oid();
        let finish = move |mut values: Vec<ScalarValue>| {
            if has_oid { values.push(ScalarValue::bigint(i64::from(oid))); }
            values
        };
        let mut rows = Some(rows);
        let mut points = None;
        let mut covering = None;
        if key.bitmap {
            let mut bitmap = row_store::LocatorBitmap::default();
            for row in rows.take().unwrap() {
                check()?;
                bitmap.insert(&row?.1)?;
            }
            let [(_, read)] = reads.as_slice() else { return Err(sql_error::invalid_row()) };
            points = Some((bitmap.locators(), wrap(read,table.leaf()?.base.tablet)));
        } else {
            covering = Some(target.covering_key(table.codec()).ok_or_else(sql_error::invalid_row)?);
        }
        Ok(std::iter::from_fn(move || {
            if let Some((ids, read)) = &mut points {
                return ids.next().map(|id| {
                    let mut point = row_store::scan(table.codec(), read, Some(id), Some(id))?;
                    let row = point.advance()?.ok_or_else(sql_error::invalid_row)?;
                    Ok(finish(row.into_values()))
                });
            }
            rows.as_mut()?.next().map(|row| {
                let (key, payload) = row?;
                Ok(finish(covering.as_ref().unwrap().decode(table.codec(), &key, &payload)?))
            })
        }))
}

fn lookup_stream<R: storage_row::RowRead>(
    base: &BaseRead, probe: &Probe, key: &executor::plan::IndexSearch,
    wrap: &dyn Fn(&TabletRead, engine::TabletId) -> R,
) -> error::Result<impl Iterator<Item = error::Result<i64>> + use<R>> {
        let BaseRead::Stored { reads, .. } = base else {
            return Err(sql_error::invalid_row());
        };
        let (read, encoding, format) = match probe {
            Probe::Clustered => (
                &reads.first().ok_or_else(sql_error::invalid_row)?.1,
                IndexEncoding::PackedColumn,
                KeyFormat::default(),
            ),
            Probe::Secondary { read, encoding, format, .. } => (read, *encoding, *format),
        };
        use executor::plan::IndexSearch;
        let BaseRead::Stored { table, .. } = base else { return Err(sql_error::invalid_row()) };
        let tablet = match probe {
            Probe::Clustered => table.leaf()?.base.tablet,
            Probe::Secondary { id, .. } => table.index_target(*id)?.tablet,
        };
        let read = wrap(read, tablet);
        let cursor = match key {
            IndexSearch::Point(value) => row_store::lookup(&read, encoding, format, value)?,
            IndexSearch::SignedRange { lower, upper } if encoding == IndexEncoding::Signed =>
                row_store::signed_range(&read, *lower, *upper)?,
            _ => return Err(sql_error::invalid_row()),
        };
        Ok(cursor.map(|key| key.map_err(Into::into)))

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
