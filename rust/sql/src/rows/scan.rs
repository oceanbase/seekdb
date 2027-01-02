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
use physical_plan::{AnnSearch, FulltextSearch};
use executor::{
    AnnReader, CandidateLookup, Cursor, FulltextReader, FulltextSource, IndexReader,
    PartitionReader, PartitionedReader, ReadTypes, ScanBounds, ScanOwner, ScanReader,
};
use fulltext::{
    bm25::{CorpusStats, DocumentCount},
    ranker::{DocId, Error as RankError, Posting, Source, Start},
};
use sql_types::RowLayout;
use values::{RowAccess, ScalarValue};
use row_store::IndexEncoding;
use std::cell::{Cell, OnceCell};
use std::ops::{RangeInclusive, Bound::{Excluded, Included, Unbounded}};

pub(crate) enum BaseRead {
    Stored { table: Relation, reads: Vec<(usize, TabletRead)>, extended: Option<RowLayout> },
    Virtual { layout: RowLayout, source: VirtualSource, oid: Oid, replay: CatalogReplay },
    Transition { layout: RowLayout, rows: std::sync::Arc<VirtualRows> },
}

impl VirtualSource {
    // Opt in only views derived from the bound catalog snapshot. Sequences,
    // activity, locks, settings and new providers read live data by default.
    fn stable_metadata(self) -> bool {
        use catalog::SystemView::*;
        matches!(self, Self::System(
            Tables | Views | Indexes | UserMappings | Roles | InfoSchemata
            | InfoSequences | InfoTables | InfoViews | InfoColumns
        ))
    }
}

type VirtualRows = Vec<Vec<ScalarValue>>;

/// A descriptor may replay a small catalog expansion on repeated scans.
/// Single-pass scans move rows directly out of the cursor.
#[derive(Default)]
pub(crate) struct CatalogReplay {
    seen: Cell<bool>,
    rows: OnceCell<VirtualRows>,
}

impl CatalogReplay {
    fn fits(rows: &VirtualRows) -> bool {
        const MAX_BYTES: usize = 1024 * 1024;
        let mut bytes = rows.capacity().saturating_mul(size_of::<Vec<ScalarValue>>());
        for row in rows {
            bytes = bytes.saturating_add(row.capacity().saturating_mul(size_of::<ScalarValue>()));
            for value in row {
                bytes = bytes.saturating_add(value.retained_payload_bytes());
            }
            if bytes > MAX_BYTES {
                return false;
            }
        }
        bytes <= MAX_BYTES
    }

    fn open<'a>(
        &'a self,
        layout: &'a RowLayout,
        source: VirtualSource,
        read: impl FnOnce() -> error::Result<VirtualRows>,
    ) -> error::Result<QueryCursor<'a>> {
        let repeated = source.stable_metadata() && self.seen.replace(true);
        if repeated {
            if let Some(rows) = self.rows.get() {
                return Ok(QueryCursor::Catalog(layout, rows.iter()));
            }
        }
        let rows = read()?;
        if repeated && Self::fits(&rows) {
            let saved = self.rows.get_or_init(|| rows);
            Ok(QueryCursor::Catalog(layout, saved.iter()))
        } else {
            Ok(QueryCursor::Virtual { layout, rows: rows.into_iter() })
        }
    }
}

fn signed_projection(codec: &row_store::RowCodec, slot: usize, bytes: &[u8], payload: &[u8])
    -> error::Result<Vec<ScalarValue>> {
    let id = row_store::RowCodec::signed_index_locator(bytes, payload)?;
    let mut values = vec![ScalarValue::NULL; codec.layout().len()];
    values[codec.primary_slot()] = ScalarValue::bigint(id);
    // Only non-unique nullable keys carry the sentinel followed
    // by a locator. MAX with a MAX locator is still just 16 bytes.
    values[slot] = match bytes.len() {
        8 | 16 => ScalarValue::bigint(row_store::LocatorBitmap::locator(bytes)?),
        24 if bytes.starts_with(&[u8::MAX; 16]) => ScalarValue::NULL,
        _ => return Err(sql_error::invalid_row()),
    };
    Ok(values)
}

fn index_leaf<'a>(table: &'a Relation, reads: &[(usize, TabletRead)]) -> error::Result<&'a Relation> {
    let [(slot, _)] = reads else { return Err(sql_error::invalid_row()) };
    table.leaves().get(*slot).ok_or_else(sql_error::invalid_row)
}

pub(crate) enum Probe {
    Clustered,
    PackedCatalog(IndexEncoding),
    Secondary(TabletRead, IndexEncoding, Oid, row_store::KeyFormat),
}

impl Access<'_> {
    fn virtual_rows(&self, source: VirtualSource, oid: Oid) -> error::Result<VirtualRows> {
        use catalog::SystemView;
        let (config, settings) = self.settings.ok_or_else(sql_error::invalid_row)?;
        let rows = match source {
            VirtualSource::System(SystemView::Cursors) =>
                self.cursors.ok_or_else(sql_error::invalid_row)?.rows(),
            VirtualSource::System(SystemView::PreparedStatements) => {
                crate::session::prepared::rows(self.prepared.ok_or_else(sql_error::invalid_row)?)
            }
            VirtualSource::System(SystemView::CopyProgress) => self.instance.backends.copy_rows(settings),
            VirtualSource::System(SystemView::Activity) => {
                let waiting = self.instance.engine().lock_waiting_clients();
                self.instance.backends.rows(&waiting, settings)
            }
            VirtualSource::System(SystemView::Settings) => {
                self.with_scan_settings(settings, |current| {
                    crate::Session::settings_rows(config, current, self.owner, |_, row| row.into())
                })
            }
            VirtualSource::System(SystemView::FileSettings) => crate::system_view::file_settings(config)?,
            _ => {
                let tx = self.owner.map(|owner| self.instance.engine().catalog_transaction(owner));
                let tx: &dyn catalog_storage::SequenceRead = match &tx {
                    Some(edit) => edit,
                    None => self.instance.engine().as_ref(),
                };
                let role = Oid(settings.current_role());
                let resolver = self.resolver()?;
                match source {
                    VirtualSource::Toast => {
                        resolver.check_toast_access(oid, role)?;
                        return Err(sql_error::unsupported());
                    }
                    VirtualSource::Sequence => vec![resolver.sequence_row(oid, role, tx)?],
                    VirtualSource::System(view) => resolver.metadata(view, role, tx)?,
                }
            }
        };
        Ok(rows)
    }

    // The data snapshot may have been refreshed inside a SQL wrapper.
    // Read the current statement's settings without replacing its identity.
    fn with_scan_settings<T>(&self, active: &variables::SessionSettings,
        read: impl FnOnce(&variables::SessionSettings) -> T,
    ) -> T {
        let pending = self.statement_settings.map(|frame| frame.borrow());
        let settings = pending.as_deref().and_then(Option::as_deref)
            .filter(|settings| settings.current_role() == active.current_role())
            .unwrap_or(active);
        read(settings)
    }

    fn open_base(&self, version: &BindingId, slots: Option<&[usize]>, bounds: ScanBounds) -> error::Result<BaseRead> {
        if let Some(slot) = version.common_slot() {
            let entry = self.common.iter().chain(self.transition_tables).nth(slot).ok_or_else(sql_error::invalid_row)?;
            return Ok(BaseRead::Transition {
                layout: RowLayout::new(entry.columns.iter().map(|column| column.descriptor.clone()).collect()),
                rows: entry.rows.clone(),
            });
        }
        if let ScanSource::Virtual(source) = version.source {
            // A join can prepare its inner table without ever probing it.
            // Reject TOAST here, checking privileges before reporting unsupported.
            if source == VirtualSource::Toast {
                self.virtual_rows(source, version.version.oid)?;
            }
            return Ok(BaseRead::Virtual {
                layout: crate::system_view::layout(source.fields()),
                source, oid: version.version.oid, replay: CatalogReplay::default(),
            });
        }
        let table = self.resolve(version)?;
        let layout = table.codec().layout();
        let xid_slot = layout.len() + 1;
        let need_xid = slots.is_none_or(|s| s.contains(&xid_slot));
        let extended = slots.is_none_or(|s| s.iter().any(|&i| i >= layout.len())).then(|| {
            let mut columns: Vec<_> = (0..layout.len()).map(|i| layout.column(i).unwrap().clone()).collect();
            columns.push(sql_types::ColumnDesc { sql_type: sql_types::Oid::OID.sql_type(), nullable: false });
            if need_xid {
                columns.push(sql_types::ColumnDesc { sql_type: sql_types::Oid::XID.sql_type(), nullable: false });
            }
            RowLayout::new(columns)
        });
        // Sorted system slots follow all stored columns. The physical key
        // travels separately even when no user values are selected.
        let slots = slots.filter(|_| !table.has_row_security()).map(|s| &s[..s.partition_point(|&i| i < layout.len())]);
        let (start, count) = match bounds {
            ScanBounds::Leaves { start, end } => (start, end - start),
            _ => (0, usize::MAX),
        };
        let reads = self.binding(version)?
            .leaves().skip(start).take(count)
            .map(|(i, leaf)| {
                let mut projection = match slots {
                    Some(slots) => leaf.codec().projection(&leaf.leaf_slots(slots)?)?,
                    None => None,
                };
                if need_xid {
                    if let Some(ids) = &mut projection {
                        ids.push(storage_row::Layout::WRITER_XID);
                    }
                }
                Ok((i, self.instance.engine().read(
                    leaf.leaf()?.base.tablet,
                    &self.snapshot,
                    projection.as_deref(),
                )?))
            })
            .collect::<error::Result<_>>()?;
        Ok(BaseRead::Stored { table, reads, extended })
    }
}

pub(super) struct LeafCursor<'a> {
    parent: &'a Relation,
    table: &'a Relation,
    rows: crate::RowCursor<'a>,
}

impl<'a> LeafCursor<'a> {
    pub(super) fn visit(
        mut self,
        probing_conflict: bool,
        mut consume: impl FnMut(values::Row) -> error::Result<()>,
    ) -> error::Result<()> {
        // The conflict guard checks USING on the conflicting row before
        // evaluating user expressions. Hiding it here would cause a retry.
        while let Some(row) = if probing_conflict { self.advance_for_arbiter()? } else { self.advance()? } {
            consume(row)?;
        }
        Ok(())
    }

    pub(super) fn advance_for_arbiter(&mut self) -> error::Result<Option<values::Row>> {
        Ok(self.rows.advance()?.map(|row| self.table.parent_row(self.parent.codec().layout(), row)).transpose()?)
    }

    pub(super) fn advance(&mut self) -> error::Result<Option<values::Row>> {
        Ok(self.advance_with_writer()?.map(|(row, _)| row))
    }

    pub(super) fn advance_with_writer(&mut self) -> error::Result<Option<(values::Row, Option<u32>)>> {
        while let Some((row, writer)) = self.rows.advance_with_writer()? {
            let row = self.table.parent_row(self.parent.codec().layout(), row)?;
            if self.parent.policy_allows(row.values(), false)? { return Ok(Some((row, writer))); }
        }
        Ok(None)
    }
}

// Storage cursors borrow worker-local MVCC pages. Keep the snapshot and
// exclusive physical key. Buffer bounded raw records only after a second
// request. SQL decoding, predicates and projections remain demand driven.
#[derive(Clone)]
struct Resumable {
    memory: executor::MemoryBudget,
    engine: std::sync::Arc<engine::DatabaseStore>,
    snapshot: engine::Snapshot,
    tablet: engine::TabletId,
    columns: Option<Vec<u32>>,
}

impl Resumable {
    fn new(memory: &executor::MemoryBudget, access: &Access<'_>, read: &TabletRead, tablet: engine::TabletId) -> Self {
        Self {
            memory: memory.clone(),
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
            // The exclusive restart key survives even a one-row fetch. A
            // non-unique secondary key can include a large primary key.
            let mut restart_bytes = first.0.len();
            if let Err(error) = reserved.grow(restart_bytes) {
                return Some(Err(error.into()));
            }
            for row in scan {
                // If the next record fails or does not fit, retry it on demand
                // from the last retained key. Never mask or expose an error early.
                let Ok((key, value)) = row else { break };
                let extra = key.len().saturating_sub(restart_bytes);
                if reserved.reserve_slot(&mut buffer).is_err()
                    || reserved.grow(key.capacity() + value.len() + extra).is_err() {
                    break;
                }
                restart_bytes = restart_bytes.max(key.len());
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
fn clustered_tuple<T>(
    codec: &row_store::RowCodec, key: &physical_plan::TupleSearch,
    open: impl FnOnce(engine::ScanRange<'_>) -> error::Result<T>,
) -> error::Result<Option<T>> {
    use sql_types::postgres::Comparison;
    let prefix = (!key.bound.is_empty()).then(|| codec.encode_primary(&key.bound)).transpose()?;
    let after = prefix.as_ref().and_then(|bytes| row_store::prefix_end(bytes.to_vec()));
    let (lower, upper) = match key.comparison {
        Comparison::Eq => (prefix.as_deref().map_or(Unbounded, Included), after.as_deref().map_or(Unbounded, Excluded)),
        Comparison::Ge => (prefix.as_deref().map_or(Unbounded, Included), Unbounded),
        Comparison::Le => (Unbounded, after.as_deref().map_or(Unbounded, Excluded)),
        Comparison::Lt => (Unbounded, prefix.as_deref().map_or(Unbounded, Excluded)),
        Comparison::Gt => {
            let Some(after) = after.as_deref() else { return Ok(None) };
            (Included(after), Unbounded)
        }
        _ => return Err(sql_error::invalid_row()),
    };
    let reverse = matches!(key.heap, Some(physical_plan::HeapFetch::CoveredBackward));
    open(engine::ScanRange { lower, upper, reverse, limit: usize::MAX }).map(Some)
}

fn clustered_range<T>(
    codec: &row_store::RowCodec, key: &physical_plan::IndexSearch,
    open: impl FnOnce(engine::ScanRange<'_>) -> error::Result<T>,
) -> error::Result<T> {
    use physical_plan::IndexSearch;
    let (lower, upper) = match key {
        IndexSearch::Point(value) => {
            let values = std::slice::from_ref(value);
            if codec.primary_slots().len() == 1 {
                let key = codec.encode_primary(values)?;
                return open(engine::ScanRange {
                    lower: Included(&key), upper: Included(&key), reverse: false, limit: usize::MAX,
                });
            }
            let prefix = codec.encode_primary(values)?;
            let end = row_store::prefix_end(prefix.to_vec());
            (prefix, end)
        }
        IndexSearch::SignedRange { lower, upper } => {
            if codec.compact_primary() {
                return open(engine::ScanRange {
                    lower: Included(&row_store::key(*lower)), upper: Included(&row_store::key(*upper)),
                    reverse: false, limit: usize::MAX,
                });
            }
            let first = codec.encode_primary(&[ScalarValue::bigint(*lower)])?;
            let last = codec.encode_primary(&[ScalarValue::bigint(*upper)])?;
            (first, row_store::prefix_end(last.into_vec()))
        }
        _ => return Err(sql_error::invalid_row()),
    };
    open(engine::ScanRange {
        lower: Included(&lower), upper: upper.as_deref().map_or(Unbounded, Excluded),
        reverse: false, limit: usize::MAX,
    })
}

// The partial tuple path uses a single ascending signed key. An open
// upper end would also visit NULLs, sorted after the largest integer.
fn partial_tuple_rows<R: storage_row::RowRead>(
    read: &R, target: &row_store::IndexTarget, key: &physical_plan::TupleSearch,
) -> error::Result<R::Rows> {
    use sql_types::postgres::Comparison;
    // An unbounded covering walk must include even NULL keys.
    if key.bound.is_empty() {
        return Ok(row_store::tuple_range(read, target, None, None)?);
    }
    if matches!(key.heap, Some(physical_plan::HeapFetch::BoundedRange)) {
        let [lower, upper] = key.bound.as_slice() else { return Err(sql_error::invalid_row()) };
        return Ok(row_store::tuple_range(read, target,
            Some(std::slice::from_ref(lower)), Some(std::slice::from_ref(upper)))?);
    }
    let bound = Some(key.bound.as_slice());
    let maximum = [ScalarValue::bigint(i64::MAX)];
    let (lower, upper) = match key.comparison {
        Comparison::Eq => (bound, bound),
        Comparison::Le => (None, bound),
        Comparison::Ge => (bound, Some(maximum.as_slice())),
        _ => return Err(sql_error::invalid_row()),
    };
    Ok(row_store::tuple_range(read, target, lower, upper)?)
}

fn locator_cursor<R: storage_row::RowRead>(
    read: &R, encoding: IndexEncoding, format: row_store::KeyFormat, key: &physical_plan::IndexSearch,
) -> error::Result<row_store::IndexCursor<R::Rows>> {
    use physical_plan::IndexSearch;
    Ok(match key {
        IndexSearch::Point(value) => row_store::lookup(read, encoding, format, value)?,
        IndexSearch::Tuple(search) if encoding == IndexEncoding::PackedColumn
            && search.comparison == sql_types::postgres::Comparison::Eq => row_store::packed_column(read, &search.bound)?,
        IndexSearch::SignedRange { lower, upper } if encoding == IndexEncoding::Signed =>
            row_store::signed_range(read, *lower, *upper)?,
        _ => return Err(sql_error::invalid_row()),
    })
}

// The index key and its locator supply both projected values. Use the same
// decoding for a borrowed scan and a cursor resumed from a physical key.
fn covered_signed_point<R: storage_row::RowRead>(
    read: &R, leaf: &Relation, index: Oid, format: row_store::KeyFormat,
    value: &ScalarValue, extended: Option<&RowLayout>,
) -> error::Result<impl Iterator<Item = error::Result<Vec<ScalarValue>>> + use<R>> {
    let column = leaf.index_target(index)?.column;
    let slot = leaf.codec().columns().iter().position(|c| c.id == column)
        .ok_or_else(sql_error::invalid_row)?;
    let rows = row_store::lookup(read, IndexEncoding::Signed, format, value)?.signed();
    let (leaf, value, width) = (leaf.clone(), value.clone(), extended.map(RowLayout::len));
    Ok(rows.map(move |id| {
        let codec = leaf.codec();
        let mut values = vec![ScalarValue::NULL; codec.layout().len()];
        values[codec.primary_slot()] = ScalarValue::bigint(id?);
        values[slot] = value.clone();
        if let std::borrow::Cow::Owned(mapped) = leaf.parent_values(&values)? { values = mapped; }
        if let Some(width) = width { values.resize(width, ScalarValue::NULL); }
        Ok(values)
    }))
}

fn resume_leaf(
    table: Relation, index: usize, extended: Option<RowLayout>, read: Resumable,
    range: engine::ScanRange<'_>,
) -> error::Result<executor::OwnedScan<error::Error>> {
    use storage_row::RowRead;
    let rows = read.scan(range)?;
    Ok(Box::new(rows.filter_map(move |record| {
        let next = || -> error::Result<Option<Vec<ScalarValue>>> {
            let (key, value) = record?;
            let leaf = &table.leaves()[index];
            let (data, writer) = leaf.codec().decode_with_writer(&key, storage_row::RowView::Shared(&value), read.columns())?;
            let parent = table.codec().layout();
            let data = leaf.parent_row(parent, data)?;
            if !table.policy_allows(data.values(), false)? { return Ok(None); }
            let row = ScanRow {
                data, origin: extended.as_ref().map(|l| (l, leaf.oid(), writer)),
            };
            Ok(Some(row.into_row_values(extended.as_ref().unwrap_or(parent)).map_err(physical_expr::Error::from)?))
        };
        next().transpose()
    })))
}

// Hold the snapshot across pulls. Advancing a candidate
// opens one heap point and lets the caller check cancellation before the next.
fn resume_locators(
    table: Relation, index: usize, extended: Option<RowLayout>, heap: Resumable,
    mut next: impl FnMut(&row_store::RowCodec) -> Option<Result<row_store::RowKey, row_store::Error>> + Send + 'static,
) -> executor::ScanRows<error::Error> {
    let candidates = std::iter::from_fn(move || {
        let leaf = &table.leaves()[index];
        next(leaf.codec()).map(|key| {
            let key = key?;
            let read = heap.open()?;
            let mut cursor = scan(&table, leaf, &read, ScanBounds::Encoded(key.as_ref()))?;
            let Some((data, writer)) = cursor.advance_with_writer()? else { return Ok(None) };
            let row = ScanRow { data, origin: extended.as_ref().map(|l| (l, leaf.oid(), writer)) };
            let layout = extended.as_ref().unwrap_or_else(|| table.codec().layout());
            Ok(Some(row.into_row_values(layout).map_err(physical_expr::Error::from)?))
        })
    });
    executor::ScanRows::Candidates(Box::new(candidates))
}

impl executor::ResumableReader for Access<'_> {
    fn resume_index(
        &self, memory: &executor::MemoryBudget, base: &BaseRead, probe: &Probe,
        key: &physical_plan::IndexSearch, check: &mut dyn FnMut() -> error::Result<()>,
    ) -> error::Result<executor::ScanRows<error::Error>> {
        use executor::ScanRows;
        use physical_plan::{HeapFetch, IndexSearch};
        let BaseRead::Stored { table, reads, extended } = base else { return Err(sql_error::invalid_row()) };
        let leaf = index_leaf(table, reads)?;
        let (index, read) = &reads[0];
        if matches!(probe, Probe::Clustered) {
            let open = |range: engine::ScanRange<'_>| {
                let read = Resumable::new(memory, self, read, leaf.leaf()?.base.tablet);
                resume_leaf(table.clone(), *index, extended.clone(), read, range)
            };
            match key {
                IndexSearch::Tuple(search) if !matches!(search.heap, Some(
                    HeapFetch::BitmapPoints | HeapFetch::BitmapRecheck { points: true, .. }
                )) => {
                    return Ok(ScanRows::Visible(clustered_tuple(leaf.codec(), search, open)?
                        .unwrap_or_else(|| Box::new(std::iter::empty()))));
                }
                IndexSearch::Tuple(_) => {}
                _ => return clustered_range(leaf.codec(), key, open).map(ScanRows::Visible),
            }
        }
        // Append and suspended cursors may stop after a single match. Page
        // the index on the same snapshot and fetch heap rows only on demand.
        let heap = Resumable::new(memory, self, read, leaf.leaf()?.base.tablet);
        let mut keys = match (probe, key) {
            (Probe::Secondary(read, _, id, _), IndexSearch::Tuple(physical_plan::TupleSearch {
                heap: Some(HeapFetch::Inverted { query, .. }), ..
            })) => {
                if let Some(value) = super::postings::ordered_term(leaf, query) {
                    check()?;
                    let target = leaf.index_target(*id)?;
                    let source = Resumable::new(memory, self, read, target.tablet);
                    let mut keys = super::postings::signed(&source, target, value)?;
                    return Ok(resume_locators(table.clone(), *index, extended.clone(), heap, move |_| {
                        keys.next().map(|id| id.map(|n| row_store::RowKey::from_slice(&row_store::key(n))))
                    }));
                }
                let (bitmap, charge) = super::postings::scan(read, leaf, *id, query, memory, check)?;
                let mut keys = bitmap.keys();
                return Ok(resume_locators(table.clone(), *index, extended.clone(), heap, move |_| {
                    let _keep = &charge;
                    keys.next().map(Ok)
                }));
            }
            (Probe::Secondary(read, IndexEncoding::Tuple, id, _), IndexSearch::Tuple(bounds))
                if bounds.bitmap && matches!(bounds.heap, Some(
                    HeapFetch::BitmapPoints | HeapFetch::BitmapRecheck { points: true, .. }
                )) => {
                let mut bitmap = row_store::LocatorBitmap::default();
                let mut charge = memory.reserve();
                let codec = leaf.codec();
                let target = leaf.index_target(*id)?;
                for value in &bounds.bound {
                    check()?;
                    let prefix = Some(std::slice::from_ref(value));
                    for entry in row_store::tuple_range(read, target, prefix, prefix)? {
                        check()?;
                        charge.grow(bitmap.insert_entry(codec, entry?)?)?;
                    }
                }
                let mut keys = bitmap.keys();
                return Ok(resume_locators(table.clone(), *index, extended.clone(), heap, move |_| {
                    let _keep = &charge;
                    keys.next().map(Ok)
                }));
            }
            (Probe::Secondary(read, IndexEncoding::Tuple, id, _), IndexSearch::Tuple(bounds))
                if matches!(bounds.heap, Some(
                    HeapFetch::Condition(_) | HeapFetch::BoundedRange | HeapFetch::CoveredPrefix
                )) && !bounds.bitmap && leaf.index_target(*id)?.predicate.is_some() => {
                let target = leaf.index_target(*id)?;
                let index = Resumable::new(memory, self, read, target.tablet);
                let rows = partial_tuple_rows(&index, target, bounds)?;
                // The stream owns the snapshot and resume key. Decode only
                // the requested index entries, including across FETCH calls.
                if matches!(bounds.heap, Some(HeapFetch::CoveredPrefix)) {
                    let covering = target.projected_key(table.codec(), &[]).ok_or_else(sql_error::invalid_row)?;
                    let table = table.clone();
                    let width = extended.as_ref().map(RowLayout::len);
                    return Ok(ScanRows::Visible(Box::new(rows.map(move |entry| {
                        let (key, payload) = entry?;
                        let mut values = covering.decode(table.codec(), &key, &payload)?;
                        if let Some(width) = width { values.resize(width, ScalarValue::NULL); }
                        Ok(values)
                    }))));
                }
                row_store::IndexCursor::tuple(rows)
            }
            (_, IndexSearch::Tuple(bounds)) => {
                if let (Probe::Secondary(read, IndexEncoding::Signed, id, format),
                    Some(HeapFetch::Member { position: 0, covered: true }), [value],
                    sql_types::postgres::Comparison::Eq, false) =
                    (probe, bounds.heap.as_ref(), bounds.bound.as_slice(), bounds.comparison, bounds.bitmap)
                {
                    let read = Resumable::new(memory, self, read, leaf.index_target(*id)?.tablet);
                    let rows = covered_signed_point(&read, leaf, *id, format.clone(), value, extended.as_ref())?;
                    return Ok(ScanRows::Visible(Box::new(rows)));
                }
                let rows = self.tuple_rows(base, &[(probe, bounds)], None, None, check)?;
                return memory.retain_scan(rows).map(ScanRows::Visible);
            }
            (Probe::Clustered, _) => return Err(sql_error::invalid_row()),
            (Probe::PackedCatalog(encoding), _) => locator_cursor(&heap, *encoding, Default::default(), key)?,
            (Probe::Secondary(read, encoding, id, format), _) => {
                let index = Resumable::new(memory, self, read, leaf.index_target(*id)?.tablet);
                locator_cursor(&index, *encoding, format.clone(), key)?
            }
        };
        Ok(resume_locators(table.clone(), *index, extended.clone(), heap,
            move |codec| keys.next_locator(codec)))
    }

    fn resume_scan(
        &self, memory: &executor::MemoryBudget, version: &BindingId,
        slots: Option<&[usize]>, bounds: ScanBounds<'_>,
    ) -> error::Result<executor::OwnedScan<error::Error>> {
        let base = self.open_base(version, slots, bounds)?;
        match base {
            BaseRead::Virtual { source, oid, .. } if matches!(bounds, ScanBounds::Full) =>
                Ok(Box::new(self.virtual_rows(source, oid)?.into_iter().map(Ok))),
            BaseRead::Transition { rows, .. } if matches!(bounds, ScanBounds::Full) =>
                Ok(Box::new((0..rows.len()).map(move |i| Ok(rows[i].clone())))),
            BaseRead::Virtual { .. } | BaseRead::Transition { .. } => Err(sql_error::unsupported()),
            BaseRead::Stored { table, reads, extended } => {
                let streams = reads.into_iter().map(|(index, read)| {
                    let table = table.clone();
                    let extended = extended.clone();
                    let leaf = &table.leaves()[index];
                    let read = Resumable::new(memory, self, &read, leaf.leaf()?.base.tablet);
                    let (first, last) = match bounds {
                        ScanBounds::Full | ScanBounds::Leaves { .. } => (None, None),
                        ScanBounds::PrimaryKey(key) => {
                            let key = row_store::key(key).to_vec();
                            (Some(key.clone()), Some(key))
                        }
                        ScanBounds::PrimaryRange { first, last } =>
                            (Some(row_store::key(first).to_vec()), Some(row_store::key(last).to_vec())),
                        ScanBounds::Point(values) => {
                            let key = leaf.codec().encode_primary(values)?.into_vec();
                            (Some(key.clone()), Some(key))
                        }
                        ScanBounds::Encoded(key) => (Some(key.to_vec()), Some(key.to_vec())),
                    };
                    resume_leaf(table, index, extended, read, engine::ScanRange {
                        lower: first.as_deref().map_or(Unbounded, Included),
                        upper: last.as_deref().map_or(Unbounded, Included),
                        reverse: false,
                        limit: usize::MAX,
                    })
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
    let (first, last) = match selection {
        ScanBounds::Full | ScanBounds::Leaves { .. } => (None, None),
        ScanBounds::Point(values) => {
            let key = table.codec().encode_primary(values)?;
            return scan(parent, table, read, ScanBounds::Encoded(&key));
        }
        ScanBounds::Encoded(key) => return Ok(LeafCursor {
            parent, table,
            rows: row_store::scan_bytes(table.codec(), read, read.columns(), Included(key), Included(key))?,
        }),
        ScanBounds::PrimaryKey(key) => (Some(key), Some(key)),
        ScanBounds::PrimaryRange { first, last } => (Some(first), Some(last)),
    };
    Ok(LeafCursor {
        parent,
        table,
        rows: row_store::scan(table.codec(), read, first, last)?,
    })
}

pub(crate) struct MeasuredCursor<'a> {
    cursor: StoredCursor<'a>,
    owner: ScanOwner<'a>,
    leaves: Vec<executor::ProbeStats>,
    end: usize,
}

impl Drop for MeasuredCursor<'_> {
    fn drop(&mut self) {
        self.owner.record(std::mem::take(&mut self.leaves));
    }
}

pub(crate) enum QueryCursor<'a> {
    Stored(StoredCursor<'a>),
    Measured(Box<MeasuredCursor<'a>>),
    Virtual { layout: &'a RowLayout, rows: std::vec::IntoIter<Vec<ScalarValue>> },
    Catalog(&'a RowLayout, std::slice::Iter<'a, Vec<ScalarValue>>),
}

impl<'a> QueryCursor<'a> {
    fn base(
        table: &'a Relation,
        reads: &'a [(usize, TabletRead)],
        selection: ScanBounds,
        extended: Option<&'a RowLayout>,
        owner: Option<ScanOwner<'a>>,
    ) -> error::Result<Self> {
        // Slice before opening any cursor. Measurements retain the original
        // ordinal of each leaf even when different probes skip a prefix.
        let count = reads.len();
        let (start, end) = match selection {
            ScanBounds::Leaves { start, end } => (start, end),
            _ => (0, count),
        };
        let inputs = reads.get(start..end).ok_or_else(sql_error::invalid_row)?;
        let cursors = inputs.iter()
            .map(|(i, read)| scan(table, &table.leaves()[*i], read, selection))
            .collect::<error::Result<Vec<_>>>()?;
        let cursor = StoredCursor { cursors: cursors.into_iter(), extended };
        if let Some(owner) = owner.filter(|_| count > 1) {
            let leaves = vec![executor::ProbeStats::default(); count];
            Ok(Self::Measured(Box::new(MeasuredCursor { cursor, owner, leaves, end })))
        } else {
            Ok(Self::Stored(cursor))
        }
    }
}

/// A scan can expose the physical leaf identity without extending the
/// stored row or growing its value buffer.
struct ScanRow<'a> {
    data: values::Row,
    origin: Option<(&'a RowLayout, Oid, Option<u32>)>,
}

impl RowAccess for ScanRow<'_> {
    fn column_count(&self) -> usize {
        self.origin.map_or_else(|| self.data.column_count(), |(layout, ..)| layout.len())
    }
    fn value<'a>(
        &'a self,
        slot: usize,
        ty: &'a sql_types::SqlType,
    ) -> Result<values::ScalarValueView<'a>, values::Error> {
        if let Some((layout, oid, writer)) = self.origin {
            if slot == self.data.column_count() {
                return values::ScalarValueView::signed_with_type(ty, oid.into());
            }
            if slot > self.data.column_count() && slot < layout.len()
                && layout.column(slot).is_some_and(|c| c.sql_type.oid() == sql_types::Oid::XID)
            {
                let xid = writer.ok_or(values::Error::InvalidRow)?;
                return values::ScalarValueView::signed_with_type(ty, i64::from(xid));
            }
        }
        self.data.value(slot, ty)
    }

    fn into_row_values(self, layout: &RowLayout) -> Result<Vec<ScalarValue>, values::Error> {
        // Preserve per-value metadata such as the element type of pg_stats
        // arrays. Only synthesized system columns need materialization.
        if self.origin.is_none() {
            return self.data.into_row_values(layout);
        }
        if self.column_count() != layout.len() {
            return Err(values::Error::InvalidRow);
        }
        let suffix = (self.data.column_count()..layout.len())
            .map(|slot| self.value(slot, &layout.columns()[slot].sql_type).map(values::ScalarValueView::into_owned))
            .collect::<Result<Vec<_>, _>>()?;
        let mut row = self.data.into_values();
        row.extend(suffix);
        Ok(row)
    }
}

pub(crate) struct StoredCursor<'a> {
    cursors: std::vec::IntoIter<LeafCursor<'a>>,
    extended: Option<&'a RowLayout>,
}

impl<'a> StoredCursor<'a> {
    fn advance(&mut self, mut visited: impl FnMut(usize, bool)) -> error::Result<Option<ScanRow<'a>>> {
        while self.cursors.len() != 0 {
            let remaining = self.cursors.len();
            let cursor = &mut self.cursors.as_mut_slice()[0];
            let next = cursor.advance_with_writer()?;
            visited(remaining, next.is_some());
            if let Some((row, writer)) = next {
                return Ok(Some(ScanRow {
                    data: row,
                    origin: self.extended.map(|layout| (layout, cursor.table.oid(), writer)),
                }));
            }
            self.cursors.next();
        }
        Ok(None)
    }
}

impl Cursor for QueryCursor<'_> {
    type Error = error::Error;

    fn visit_batch(
        &mut self, layout: &RowLayout, limit: usize,
        borrow: Option<values::JsonFields<usize>>, check: impl FnMut() -> error::Result<()>,
        mut visit: impl FnMut(values::BatchRow<'_>) -> error::Result<bool>,
    ) -> error::Result<usize> {
        // Only a direct leaf has the parent layout without remapping.
        // Policies, system columns and partition metrics need ordinary pulls.
        if let Self::Stored(StoredCursor { cursors, extended: None }) = self {
            if let [leaf] = cursors.as_mut_slice() {
                if std::ptr::eq(leaf.table, leaf.parent)
                    && !leaf.parent.has_row_security()
                    && layout.len() == leaf.table.codec().layout().len()
                {
                    return leaf.rows.visit_batch(limit, borrow, check, visit);
                }
            }
        }
        self.visit_rows(layout, limit, check, |row| visit(values::BatchRow::Decoded(row)).map(|_| ()))
    }

    fn advance(&mut self) -> error::Result<Option<impl RowAccess + '_>> {
        let (layout, row) = match self {
            Self::Stored(cursor) => return cursor.advance(|_, _| {}),
            Self::Measured(scan) => return scan.cursor.advance(|remaining, returned| {
                let leaf = &mut scan.leaves[scan.end - remaining];
                leaf.loops = 1;
                leaf.rows += u64::from(returned);
            }),
            Self::Catalog(layout, rows) => (*layout, rows.next().cloned()),
            Self::Virtual { layout, rows } => (*layout, rows.next()),
        };
        row.map(|row| values::Row::new(layout, row)
            .map(|data| ScanRow { data, origin: None })
            .map_err(|_| sql_error::invalid_row()))
            .transpose()
    }
}

impl ReadTypes for Access<'_> {
    fn memory_budget(&self) -> Option<&executor::MemoryBudget> { Some(self.memory) }
    type Table = BindingId;
    type Error = error::Error;
}

impl ScanReader for Access<'_> {
    fn layout(storage: &BaseRead) -> &RowLayout {
        match storage {
            BaseRead::Stored { table, extended, .. } => {
                extended.as_ref().unwrap_or_else(|| table.codec().layout())
            }
            BaseRead::Virtual { layout, .. } | BaseRead::Transition { layout, .. } => layout,
        }
    }

    type Storage = BaseRead;
    type Cursor<'a>
        = QueryCursor<'a>
    where
        Self: 'a;

    fn prepare_row_lock(&self, table: &BindingId) -> error::Result<()> {
        let tx = self.owner.ok_or_else(sql_error::unsupported)?;
        if tx.is_read_only() { return Err(error::transaction::Failure::ReadOnly.into()); }
        let relation = self.resolve(table)?;
        let catalog = self.instance.catalog()?;
        let edit = self.instance.engine().catalog_transaction(tx);
        catalog.lock_relation(&edit, relation.oid(), engine::ObjectLockMode::RowShare, false)?;
        if relation.is_partitioned() || relation.has_descendants() {
            for leaf in relation.leaves().iter().filter(|leaf| leaf.oid() != relation.oid()) {
                catalog.lock_relation(&edit, leaf.oid(), engine::ObjectLockMode::RowShare, false)?;
            }
        }
        Ok(())
    }

    fn try_lock_group(
        &self, table: &BindingId, rows: &[Vec<ScalarValue>], slots: std::ops::Range<usize>,
    ) -> error::Result<bool> {
        let tx = self.owner.ok_or_else(sql_error::unsupported)?;
        let statement = self.statement.ok_or_else(sql_error::unsupported)?;
        let binding = self.binding(table)?;
        let mut batch = Vec::with_capacity(rows.len());
        for row in rows {
            let key = row.get(slots.clone()).ok_or_else(sql_error::invalid_row)?;
            batch.push(binding.lock_key(key)?);
        }
        drop(binding);
        let Some(&(target, _)) = batch.first() else { return Ok(false) };
        if batch.iter().any(|(t, _)| t.tablet != target.tablet || t.schema_version != target.schema_version) {
            return Ok(false);
        }
        let keys: Vec<&[u8]> = batch.iter().map(|(_, key)| key.as_slice()).collect();
        self.instance.engine().try_lock_group(tx, statement, target, &keys)
    }

    fn lock_row(&self, table: &BindingId, keys: &[ScalarValue], policy: physical_plan::LockPolicy) -> error::Result<bool> {
        use physical_plan::LockPolicy;
        let tx = self.owner.ok_or_else(sql_error::unsupported)?;
        let statement = self.statement.ok_or_else(sql_error::unsupported)?;
        let binding = self.binding(table)?;
        let (target, key) = binding.lock_key(keys)?;
        drop(binding);
        use engine::RowLockMode as Mode;
        use LockPolicy::*;
        let mode = match policy {
            KeyShare | KeyShareNoWait | KeyShareSkipLocked => Mode::KeyShare,
            Share | ShareNoWait | ShareSkipLocked => Mode::Share,
            NoKeyUpdate | NoKeyUpdateNoWait | NoKeyUpdateSkipLocked => Mode::NoKeyUpdate,
            Wait | NoWait | SkipLocked => Mode::Update,
        };
        let wait = matches!(policy, Wait | KeyShare | Share | NoKeyUpdate);
        let locked = self.instance.engine().lock_row(tx, statement, target, &key, mode, wait)?;
        if !locked && matches!(policy, NoWait | KeyShareNoWait | ShareNoWait | NoKeyUpdateNoWait) {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::LOCK_NOT_AVAILABLE,
                "could not obtain lock on row in relation").into());
        }
        Ok(locked)
    }

    fn prepare(&self, table: &BindingId) -> error::Result<BaseRead> {
        self.open_base(table, None, ScanBounds::Full)
    }

    fn validate(&self, table: &BindingId) -> error::Result<()> {
        // LIMIT 0 skips the live sequence read that checks SELECT privileges.
        match table.source {
            ScanSource::Virtual(source @ VirtualSource::Sequence) => {
                self.virtual_rows(source, table.version.oid).map(drop)
            }
            _ => self.prepare(table).map(drop),
        }
    }

    fn cacheable(&self, table: &BindingId) -> bool {
        match table.source {
            ScanSource::Virtual(source) => source.stable_metadata(),
            ScanSource::Stored(_) | ScanSource::Common { .. } => true,
        }
    }

    fn join_scan_slots(&self, table: &BindingId, mut slots: Vec<usize>) -> error::Result<Option<(usize, Vec<usize>)>> {
        if !matches!(table.source, ScanSource::Stored(_)) {
            return Ok(None);
        }
        let width = self.binding(table)?.table.codec().layout().len();
        slots.retain(|&slot| slot < width);
        // An unprojected scan includes tableoid and xmin. Asking for xmin
        // preserves both slots, including when only the right side is output.
        slots.push(width + 1);
        slots.sort_unstable();
        slots.dedup();
        Ok(Some((width + 2, slots)))
    }

    fn prepare_selected(
        &self,
        table: &BindingId,
        slots: &[usize],
    ) -> error::Result<BaseRead> {
        self.open_base(table, Some(slots), ScanBounds::Full)
    }

    fn scan<'a>(
        &'a self,
        table: &'a BaseRead,
        selection: ScanBounds,
    ) -> error::Result<QueryCursor<'a>> {
        match table {
            BaseRead::Stored { table, reads, extended } => QueryCursor::base(
                table, reads, selection, extended.as_ref(), None,
            ),
            BaseRead::Virtual { layout, source, oid, replay } if matches!(selection, ScanBounds::Full) =>
                replay.open(layout, *source, || self.virtual_rows(*source, *oid)),
            BaseRead::Transition { layout, rows } if matches!(selection, ScanBounds::Full) =>
                Ok(QueryCursor::Catalog(layout, rows.iter())),
            _ => Err(sql_error::unsupported()),
        }
    }

    fn measured_scan<'a>(
        &'a self, table: &'a BaseRead, selection: ScanBounds, owner: ScanOwner<'a>,
    ) -> error::Result<QueryCursor<'a>> {
        match table {
            BaseRead::Stored { table, reads, extended } => QueryCursor::base(
                table, reads, selection, extended.as_ref(), Some(owner),
            ),
            _ => self.scan(table, selection),
        }
    }
}

impl<'tx> IndexReader for Access<'tx> {
    type Index = Oid;
    type Probe = Probe;
    type Locator = row_store::RowKey;

    fn invalid_row() -> error::Error {
        sql_error::invalid_row()
    }

    fn prepare_index(&self, base: &BaseRead, id: &Oid) -> error::Result<Probe> {
        let BaseRead::Stored { table, reads, .. } = base else {
            return Err(sql_error::invalid_row());
        };
        let table = index_leaf(table, reads)?;
        if table.primary_index_oid() == Some(*id) { return Ok(Probe::Clustered); }
        let target = table.index_target(*id)?;
        if target.tablet == table.leaf()?.base.tablet {
            return Ok(Probe::PackedCatalog(target.encoding));
        }
        let read = self
            .instance
            .engine()
            .read(target.tablet, &self.snapshot, None)?;
        Ok(Probe::Secondary(read, target.encoding, *id, target.key_format(0)))
    }

    fn index_endpoint(&self, base: &BaseRead, probe: &Probe, bounds: &physical_plan::IndexEndpoint)
        -> error::Result<Option<i64>> {
        if matches!(probe, Probe::Clustered) {
            if bounds.lower > bounds.upper { return Ok(None); }
            let BaseRead::Stored { table, reads, .. } = base else { return Err(sql_error::invalid_row()) };
            let leaf = index_leaf(table, reads)?;
            let codec = leaf.codec();
            let slot = *codec.primary_slots().get(bounds.prefix.len()).ok_or_else(sql_error::invalid_row)?;
            let bound = |n| {
                let values = bounds.prefix.iter().copied().chain([n]).map(ScalarValue::bigint).collect::<Vec<_>>();
                codec.encode_primary(&values)
            };
            let lower = bound(bounds.lower)?;
            let upper = row_store::prefix_end(bound(bounds.upper)?.into_vec());
            let read = &reads[0].1;
            let mut rows = row_store::scan_physical(codec, read, read.columns(), storage_row::ScanRange {
                lower: Included(&lower), upper: upper.as_deref().map_or(Unbounded, Excluded),
                reverse: bounds.reverse, limit: 1,
            })?;
            let Some(row) = rows.advance()? else { return Ok(None) };
            return Ok(row.values()[slot].as_i64().map_err(physical_expr::Error::from)?);
        }
        let Probe::Secondary(index, encoding, ..) = probe else { return Err(sql_error::invalid_row()) };
        Ok(row_store::signed_endpoint(index, *encoding, &bounds.prefix,
            bounds.lower, bounds.upper, bounds.reverse, row_store::KeyOrder {
                descending: bounds.descending, nulls_first: bounds.nulls_first,
            })?)
    }

    fn covered_postings<'a>(
        &'a self, base: &'a BaseRead, probe: &'a Probe,
        proofs: &'a [physical_plan::PostingProof], count: &'a mut u64,
        check: &'a mut dyn FnMut() -> error::Result<()>,
    ) -> error::Result<executor::PostingRows<'a, error::Error>> {
        use executor::PostingBatch;
        use row_store::DenseLocators;
        let BaseRead::Stored { table, reads, extended } = base else { return Err(sql_error::invalid_row()) };
        let leaf = index_leaf(table, reads)?;
        let Probe::Secondary(index, IndexEncoding::JsonbOps | IndexEncoding::JsonbPath, id, _) = probe
            else { return Err(sql_error::invalid_row()) };
        if table.has_row_security() || !leaf.codec().compact_primary() {
            return Err(sql_error::invalid_row());
        }
        let width = extended.as_ref().unwrap_or_else(|| table.codec().layout()).len();
        let codec = leaf.codec();
        let mut charge = self.memory.reserve();
        charge.grow(DenseLocators::MASK_BYTES)?;
        let mut postings = super::postings::Intersection::open(index, leaf.index_target(*id)?, proofs, count, &mut charge)?;
        let mut rows = DenseLocators::scan_postings(codec, &reads[0].1, move |check| postings.next(check), check);
        Ok(Box::new(move |max, mut output| {
            let _keep = &charge;
            let mut covered = 0;
            while covered < max.get() {
                match rows.next().transpose()? {
                    Some(row_store::PostingHit::Covered(id)) => {
                        if let Some(dest) = &mut output {
                            let mut values = vec![ScalarValue::NULL; width];
                            values[codec.primary_slot()] = ScalarValue::bigint(id);
                            dest.push(values);
                        }
                        covered += 1;
                    }
                    Some(row_store::PostingHit::Candidate(row, _)) => {
                        let mut values = row.into_values();
                        values.resize(width, ScalarValue::NULL);
                        return Ok(Some(PostingBatch { covered, candidate: Some(values) }));
                    }
                    None => break,
                }
            }
            Ok((covered != 0).then_some(PostingBatch { covered, candidate: None }))
        }))
    }

    fn tuple_rows<'a>(
        &'a self, base: &'a BaseRead, searches: &[(&'a Probe, &physical_plan::TupleSearch)],
        bitmap_rows: Option<&'a mut Option<u64>>,
        mut inputs: Option<&mut [executor::ProbeStats]>,
        check: &'a mut dyn FnMut() -> error::Result<()>,
    ) -> error::Result<Box<dyn Iterator<Item = error::Result<Vec<ScalarValue>>> + 'a>> {
        use sql_types::postgres::Comparison;
        let BaseRead::Stored { table, reads, extended } = base else { return Err(sql_error::invalid_row()) };
        let leaf = index_leaf(table, reads)?;
        let &(probe, key) = searches.first().ok_or_else(sql_error::invalid_row)?;
        if searches.len() > 1 && !key.bitmap { return Err(sql_error::invalid_row()); }
        let lower = (!key.bound.is_empty() && key.comparison != Comparison::Le).then_some(key.bound.as_slice());
        let upper = (!key.bound.is_empty() && key.comparison != Comparison::Ge).then_some(key.bound.as_slice());
        let need_xid = extended.as_ref().is_some_and(|layout| {
            layout.column(layout.len() - 1).is_some_and(|c| c.sql_type.oid() == sql_types::Oid::XID)
        });
        let key_only = matches!(key.heap, Some(physical_plan::HeapFetch::Member { covered: true, .. }
            | physical_plan::HeapFetch::CoveredPrefix | physical_plan::HeapFetch::CoveredBackward));
        let finish = move |mut values: Vec<ScalarValue>, writer: Option<u32>| -> error::Result<_> {
            // A covering probe requests no system columns. Keep BindOuter's
            // slot offsets without looking up a heap writer for unused slots.
            if key_only {
                if let Some(layout) = extended { values.resize(layout.len(), ScalarValue::NULL); }
                return Ok(values);
            }
            if extended.is_some() {
                values.push(ScalarValue::bigint(i64::from(leaf.oid())));
            }
            if need_xid {
                values.push(ScalarValue::bigint(i64::from(writer.ok_or_else(sql_error::invalid_row)?)));
            }
            Ok(values)
        };
        use physical_plan::HeapFetch;
        let points = matches!(key.heap, Some(HeapFetch::BitmapPoints | HeapFetch::BitmapRecheck { points: true, .. }));
        if matches!(probe, Probe::Clustered) {
            let [(_, read)] = reads.as_slice() else { return Err(sql_error::invalid_row()) };
            let codec = leaf.codec();
            if points {
                // Primary probes are candidates, not postings. A miss is normal.
                if !codec.compact_primary() || searches.len() != 1 { return Err(sql_error::invalid_row()); }
                let mut bitmap = row_store::LocatorBitmap::default();
                let mut charge = self.memory.reserve();
                for value in &key.bound {
                    let id = value.as_i64().ok().flatten().ok_or_else(sql_error::invalid_row)?;
                    charge.grow(bitmap.insert_id(id))?;
                }
                return Ok(Box::new(bitmap.keys().filter_map(move |id| {
                    let _keep = &charge;
                    let point = (|| {
                        check()?;
                        let mut cursor = scan(table, leaf, read, ScanBounds::Encoded(&id))?;
                        cursor.advance_with_writer()?.map(|(row, writer)| finish(row.into_values(), writer)).transpose()
                    })();
                    point.transpose()
                })));
            }
            let Some(rows) = clustered_tuple(codec, key, |range| {
                Ok(row_store::scan_physical(codec, read, read.columns(), range)?)
            })? else { return Ok(Box::new(std::iter::empty())) };
            let mut cursor = LeafCursor {parent:table, table:leaf, rows};
            return Ok(Box::new(std::iter::from_fn(move || {
                cursor.advance_with_writer().transpose().map(|result| {
                    let (row, writer) = result?;
                    finish(row.into_values(), writer)
                })
            })));
        }
        let Probe::Secondary(index, encoding, id, format) = probe else { return Err(sql_error::invalid_row()) };
        let fetch_bitmap = |bitmap: row_store::LocatorBitmap, charge: executor::Reservation,
                            bitmap_rows: Option<&mut Option<u64>>| -> error::Result<_> {
            let [(_, read)] = reads.as_slice() else { return Err(sql_error::invalid_row()) };
            if let Some(rows) = bitmap_rows {
                *rows = Some(bitmap.cardinality());
            }
            let rows = bitmap.keys().map(move |id| {
                let _keep = &charge;
                let mut point = scan(table, leaf, read, ScanBounds::Encoded(&id))?;
                let (row, writer) = point.advance_with_writer()?.ok_or_else(sql_error::invalid_row)?;
                finish(row.into_values(), writer)
            });
            Ok(Box::new(rows) as Box<dyn Iterator<Item = error::Result<Vec<ScalarValue>>> + 'a>)
        };
        if let Some(HeapFetch::Inverted { query, .. }) = &key.heap {
            let [(_, read)] = reads.as_slice() else { return Err(sql_error::invalid_row()) };
            let finish_hit = move |item: Result<(values::Row, Option<u32>), row_store::Error>| {
                let (row, writer) = item?;
                let row = leaf.parent_row(table.codec().layout(), row)?;
                if !table.policy_allows(row.values(), false)? { return Err(sql_error::invalid_row()); }
                finish(row.into_values(), writer)
            };
            if let Some(value) = super::postings::ordered_term(leaf, query) {
                check()?;
                let postings = super::postings::signed(index, leaf.index_target(*id)?, value)?;
                let mut charge = self.memory.reserve();
                charge.grow(row_store::DenseLocators::MASK_BYTES)?;
                let mut count = bitmap_rows.map(|rows| rows.insert(0));
                let postings = postings.inspect(move |entry| {
                    let _keep = &charge;
                    if let (Ok(_), Some(n)) = (entry, &mut count) { **n += 1; }
                });
                let rows = row_store::DenseLocators::scan_ordered(leaf.codec(), read, postings, check);
                return Ok(Box::new(rows.map(finish_hit)));
            }
            let (bitmap, mut charge) = super::postings::scan(index, leaf, *id, query, self.memory, check)?;
            let (dense, count) = match bitmap.into_dense() {
                Ok(dense) => dense,
                Err(sparse) => return fetch_bitmap(sparse, charge, bitmap_rows),
            };
            if let Some(rows) = bitmap_rows {
                *rows = Some(count);
            }
            charge.grow(row_store::DenseLocators::MASK_BYTES)?;
            let rows = dense.scan(leaf.codec(), read, check);
            return Ok(Box::new(rows.map(move |item| {
                let _keep = &charge;
                finish_hit(item)
            })));
        }
        if key.bitmap && (*encoding == IndexEncoding::Signed && !key.bound.is_empty() || points || searches.len() > 1) {
            fn collect<T>(iter: impl Iterator<Item = T>, mut insert: impl FnMut(T) -> error::Result<()>,
                count: Option<&mut u64>) -> error::Result<()> {
                if let Some(count) = count {
                    for item in iter { insert(item)?; *count += 1; }
                } else {
                    for item in iter { insert(item)?; }
                }
                Ok(())
            }
            let mut bitmap = row_store::LocatorBitmap::default();
            // Point probes and BitmapOr share a single bitmap through the
            // heap scan. Both key encodings charge only new locator storage.
            // BitmapAnd discards locators between probes and owns separate inputs.
            let mut charge = (!searches.iter().any(|(_, key)|
                matches!(key.heap, Some(HeapFetch::BitmapIntersection))))
                .then(|| self.memory.reserve());
            for (ordinal, &(probe, key)) in searches.iter().enumerate() {
                let stats = inputs.as_deref_mut().and_then(|s| s.get_mut(ordinal));
                let mut entries = 0;
                let Probe::Secondary(index, encoding, id, _) = probe else { return Err(sql_error::invalid_row()) };
                let points = matches!(key.heap, Some(HeapFetch::BitmapPoints | HeapFetch::BitmapIntersection
                    | HeapFetch::BitmapRecheck { points: true, .. }));
                let previous = matches!(key.heap, Some(HeapFetch::BitmapIntersection))
                    .then(|| std::mem::take(&mut bitmap));
                if !key.bitmap || !(*encoding == IndexEncoding::Signed || points && *encoding == IndexEncoding::Tuple) {
                    return Err(sql_error::invalid_row());
                }
                for value in &key.bound {
                    check()?;
                    if points && *encoding == IndexEncoding::Tuple {
                        let prefix = Some(std::slice::from_ref(value));
                        let range = row_store::tuple_range(index, leaf.index_target(*id)?, prefix, prefix)?;
                        collect(range, |entry| {
                            check()?;
                            let bytes = bitmap.insert_entry(leaf.codec(), entry?)?;
                            if let Some(charge) = &mut charge {
                                charge.grow(bytes)?;
                            }
                            Ok(())
                        }, stats.as_ref().map(|_| &mut entries))?;
                        continue;
                    }
                    let value = value.as_i64().ok().flatten().ok_or_else(sql_error::invalid_row)?;
                    let bounds = match key.comparison {
                        Comparison::Eq if points => Some((value, value)),
                        Comparison::Lt => value.checked_sub(1).map(|hi| (i64::MIN, hi)),
                        Comparison::Le => Some((i64::MIN, value)),
                        Comparison::Gt => value.checked_add(1).map(|lo| (lo, i64::MAX)),
                        Comparison::Ge => Some((value, i64::MAX)),
                        _ => return Err(sql_error::invalid_row()),
                    };
                    if let Some((lo, hi)) = bounds {
                        collect(row_store::signed_range(index, lo, hi)?.signed(), |id| {
                            check()?;
                            let bytes = bitmap.insert_id(id?);
                            if let Some(charge) = &mut charge {
                                charge.grow(bytes)?;
                            }
                            Ok(())
                        }, stats.as_ref().map(|_| &mut entries))?;
                    }
                }
                if let Some(stats) = stats {
                    *stats = executor::ProbeStats { loops: 1, rows: entries };
                }
                if let Some(previous) = previous {
                    bitmap.intersect(&previous);
                }
            }
            let [(_, read)] = reads.as_slice() else { return Err(sql_error::invalid_row()) };
            if let Some(rows) = bitmap_rows {
                *rows = Some(bitmap.cardinality());
            }
            return Ok(Box::new(bitmap.keys().map(move |id| {
                let _keep = &charge;
                let mut point = scan(table, leaf, read, ScanBounds::Encoded(&id))?;
                let (row, writer) = point.advance_with_writer()?.ok_or_else(sql_error::invalid_row)?;
                finish(row.into_values(), writer)
            })));
        }
        let before = key_only && key.comparison == Comparison::Lt && !key.bitmap;
        let signed_range = *encoding == IndexEncoding::Signed && key_only && !key.bitmap
            && !key.bound.is_empty() && matches!(key.comparison,
                Comparison::Lt | Comparison::Le | Comparison::Ge);
        if *encoding == IndexEncoding::Signed && !key.bound.is_empty() && !signed_range {
            let [value] = key.bound.as_slice() else { return Err(sql_error::invalid_row()) };
            if matches!(key.heap, Some(physical_plan::HeapFetch::Member {position:0,covered:true})) {
                let rows = covered_signed_point(index, leaf, *id, format.clone(), value, extended.as_ref())?;
                return Ok(Box::new(rows));
            }
            let codec = leaf.codec();
            let target = leaf.index_target(*id)?;
            if need_xid || key.comparison != Comparison::Eq || codec.columns().len() != 2
                || codec.columns()[1 - codec.primary_slot()].id != target.column {
                return Err(sql_error::invalid_row());
            }
            let primary = codec.primary_slot();
            let value = value.clone();
            let rows = row_store::lookup(index, *encoding, format.clone(), &value)?.signed();
            return Ok(Box::new(rows.map(move |id| {
                let id = id?;
                let mut values = vec![value.clone(); 2];
                values[primary] = ScalarValue::bigint(id);
                finish(values, None)
            })));
        }
        if let Some(physical_plan::HeapFetch::Member { position, covered }) =
            key.heap.as_ref().filter(|_| !key.bound.is_empty() && !before && !signed_range).cloned()
        {
            let [bound] = key.bound.as_slice() else { return Err(sql_error::invalid_row()) };
            let value = bound.clone();
            let codec = leaf.codec();
            let target = leaf.index_target(*id)?;
            let covering = target.projected_key(codec, &[]).or_else(|| target.record_column_key(codec))
                .ok_or_else(sql_error::invalid_row)?;
            let slot = *covering.slots().get(position).ok_or_else(sql_error::invalid_row)?;
            let [(_, read)] = reads.as_slice() else { return Err(sql_error::invalid_row()) };
            let prefix = (position == 0).then_some(key.bound.as_slice());
            let mut rows = row_store::tuple_range(index, leaf.index_target(*id)?, prefix, prefix)?;
            // Without a leading equality there is no single contiguous range.
            // Inspect index tuples in key order, fetching only matching rows.
            let mut next = move || -> error::Result<Option<Vec<ScalarValue>>> {
                for entry in rows.by_ref() {
                    check()?;
                    let (bytes, payload) = entry?;
                    let values = covering.decode(codec, &bytes, &payload)?;
                    if position != 0 && values[slot] != value { continue; }
                    if covered { return finish(values, None).map(Some); }
                    let id = codec.index_locator(&bytes, &payload)?;
                    let mut point = scan(table, leaf, read, ScanBounds::Encoded(id))?;
                    let (row, writer) = point.advance_with_writer()?.ok_or_else(sql_error::invalid_row)?;
                    return finish(row.into_values(), writer).map(Some);
                }
                Ok(None)
            };
            return Ok(Box::new(std::iter::from_fn(move || next().transpose())));
        }
        let rows = match encoding {
            IndexEncoding::Tuple | IndexEncoding::Signed if key.bound.is_empty() && !key.bitmap
                && matches!(key.heap, Some(physical_plan::HeapFetch::CoveredBackward)) =>
                row_store::index_backward(index)?,
            IndexEncoding::NamePrefix if matches!(key.heap, Some(physical_plan::HeapFetch::NamePrefix(_))) =>
                row_store::name_range(index, &key.bound)?,
            IndexEncoding::Signed if signed_range => {
                let [value] = key.bound.as_slice() else { return Err(sql_error::invalid_row()) };
                let value = value.as_i64().map_err(|_| sql_error::invalid_row())?.ok_or_else(sql_error::invalid_row)?;
                let bounds = match key.comparison {
                    Comparison::Lt => value.checked_sub(1).map(|end| (i64::MIN, end)),
                    Comparison::Le => Some((i64::MIN, value)),
                    Comparison::Ge => Some((value, i64::MAX)),
                    _ => return Err(sql_error::invalid_row()),
                };
                let Some((lo, hi)) = bounds else { return Ok(Box::new(std::iter::empty())) };
                row_store::signed_partition(index, lo, hi)?
            }
            IndexEncoding::Signed if key.bound.is_empty() =>
                row_store::tuple_range(index, leaf.index_target(*id)?, None, None)?,
            IndexEncoding::Tuple if matches!(key.heap, Some(
                HeapFetch::Condition(_) | HeapFetch::BoundedRange | HeapFetch::CoveredPrefix
            )) && !key.bitmap && leaf.index_target(*id)?.predicate.is_some() =>
                partial_tuple_rows(index, leaf.index_target(*id)?, key)?,
            IndexEncoding::Tuple if key.comparison == Comparison::Lt && !key.bitmap =>
                row_store::tuple_before(index, leaf.index_target(*id)?, &key.bound)?,
            IndexEncoding::Tuple | IndexEncoding::JsonbOps | IndexEncoding::JsonbPath | IndexEncoding::Trigram
            | IndexEncoding::IntArray | IndexEncoding::TextPrefix => row_store::tuple_range(index, leaf.index_target(*id)?, lower, upper)?,
            _ => return Err(sql_error::invalid_row()),
        };
        // A subplan can request all system columns. Fetch its writers in
        // index order because a locator bitmap destroys the requested order.
        let ordered_heap = key.heap.as_ref().is_some_and(|action| !matches!(action, HeapFetch::BitmapRecheck { .. }));
        if !key_only && (ordered_heap || (need_xid && !key.bitmap)) {
            let [(_, read)] = reads.as_slice() else { return Err(sql_error::invalid_row()) };
            return Ok(Box::new(rows.map(move |row| {
                let (bytes, payload) = row?;
                let id = leaf.codec().index_locator(&bytes, &payload)?;
                let mut point = scan(table, leaf, read, ScanBounds::Encoded(id))?;
                let (row, writer) = point.advance_with_writer()?.ok_or_else(sql_error::invalid_row)?;
                finish(row.into_values(), writer)
            })));
        }
        // An unchanged covering index entry can outlive several base-row versions.
        if key.bitmap || (need_xid && !key_only) {
            let mut bitmap = row_store::LocatorBitmap::default();
            let mut charge = self.memory.reserve();
            for row in rows {
                check()?;
                charge.grow(bitmap.insert_entry(leaf.codec(), row?)?)?;
            }
            return fetch_bitmap(bitmap, charge, bitmap_rows);
        }
        let target = leaf.index_target(*id)?;
        if *encoding == IndexEncoding::Signed && (key.bound.is_empty() || signed_range) {
            let codec = table.codec();
            let leaf_slot = leaf.codec().columns().iter().position(|c| c.id == target.column)
                .ok_or_else(sql_error::invalid_row)?;
            let slots = (0..codec.columns().len()).collect::<Vec<_>>();
            let slot = leaf.leaf_slots(&slots)?.iter().position(|&s| s == leaf_slot)
                .ok_or_else(sql_error::invalid_row)?;
            return Ok(Box::new(rows.map(move |row| {
                let (bytes, payload) = row?;
                finish(signed_projection(codec, slot, &bytes, &payload)?, None)
            })));
        }
        let covering = if key_only || key.bound.is_empty() || key.comparison == Comparison::Lt {
            target.projected_key(table.codec(), &[]).or_else(|| target.record_column_key(table.codec()))
        } else {
            target.covering_key(table.codec())
        }.ok_or_else(sql_error::invalid_row)?;
        Ok(Box::new(rows.map(move |row| {
            let (key, payload) = row?;
            finish(covering.decode(table.codec(), &key, &payload)?, None)
        })))
    }

    fn clustered_scan<'a>(
        &'a self, base: &'a BaseRead, probe: &Probe, key: &physical_plan::IndexSearch,
    ) -> error::Result<Option<QueryCursor<'a>>> {
        if !matches!(probe, Probe::Clustered) { return Ok(None); }
        let BaseRead::Stored { table, reads, extended } = base else { return Err(sql_error::invalid_row()) };
        let leaf = index_leaf(table, reads)?;
        let codec = leaf.codec();
        let read = &reads[0].1;
        let rows = clustered_range(codec, key, |range| {
            Ok(row_store::scan_physical(codec, read, read.columns(), range)?)
        })?;
        let cursor = LeafCursor { parent: table, table: leaf, rows };
        Ok(Some(QueryCursor::Stored(StoredCursor {
            cursors: vec![cursor].into_iter(), extended: extended.as_ref(),
        })))
    }

    fn lookup<'a>(
        &self,
        base: &'a BaseRead,
        probe: &Probe,
        key: &physical_plan::IndexSearch,
    ) -> error::Result<impl Iterator<Item = error::Result<Self::Locator>> + use<'a,'tx>> {
        let BaseRead::Stored { table, reads, .. } = base else {
            return Err(sql_error::invalid_row());
        };
        let (read, encoding, format) = match probe {
            Probe::Clustered => return Err(sql_error::invalid_row()),
            Probe::PackedCatalog(encoding) => (
                &reads.first().ok_or_else(sql_error::invalid_row)?.1,
                *encoding,
                row_store::KeyFormat::default(),
            ),
            Probe::Secondary(read, encoding, _, format) => (read, *encoding, format.clone()),
        };
        let cursor = locator_cursor(read, encoding, format, key)?;
        Ok(cursor.locators(index_leaf(table, reads)?.codec()).map(|key| key.map_err(Into::into)))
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

type OpenRead = Box<dyn Fn() -> Result<TabletRead, engine::TabletError> + Sync>;

struct WorkerRead<'a> {
    table: &'a Relation,
    reads: Vec<(usize, OpenRead, Option<&'a [u32]>)>,
    extended: Option<&'a RowLayout>,
    index: Option<(Oid, OpenRead, &'a physical_plan::IndexSearch)>,
    locator_offset: i64,
}

impl PartitionedReader for Access<'_> {
    fn worker_reader(&self) -> Option<impl FnOnce() -> Self + Send> {
        let instance = self.instance;
        let path = self.path;
        let snapshot = self.snapshot.clone();
        let bindings = self.bindings.borrow().clone();
        // Workers share the immutable settings for this statement's scans.
        // Mutable session state stays on the leader.
        let settings = self.settings;
        let memory = self.memory;
        Some(move || Access {
            memory,
            instance, path, snapshot, bindings: std::cell::RefCell::new(bindings),
            transaction_micros: None,
            statement_settings: None, prepared: None, cursors: None,
            common: &[], transition_tables: &[], settings, owner: None,
            statement: None, reads: None,
        })
    }

    fn worker_unavailable() -> error::Error {
        sql_error::unsupported()
    }

    fn snapshot<'a>(
        &'a self,
        base: &'a BaseRead,
        index: Option<(&'a Probe, &'a physical_plan::IndexSearch)>,
    ) -> error::Result<impl PartitionReader<Error = error::Error> + 'a> {
        let BaseRead::Stored { table, reads, extended } = base else { return Err(sql_error::unsupported()) };
        let open = |read: &TabletRead| Box::new(read.worker_factory()) as OpenRead;
        let index = match index {
            None => None,
            Some((Probe::Clustered, search @ physical_plan::IndexSearch::Tuple(key)))
                if table.codec().compact_primary() && key.bound.is_empty() && !key.bitmap
                    && key.heap.is_none() && extended.is_none() => {
                let [(_, read)] = reads.as_slice() else { return Err(sql_error::invalid_row()) };
                Some((table.primary_index_oid().ok_or_else(sql_error::invalid_row)?, open(read), search))
            }
            Some((Probe::Secondary(read, IndexEncoding::Tuple | IndexEncoding::Signed, oid, _),
                  search @ physical_plan::IndexSearch::Tuple(key)))
                if key.bound.is_empty() && !key.bitmap && key.heap.is_none() && extended.is_none() =>
                Some((*oid, open(read), search)),
            Some((Probe::Secondary(read, IndexEncoding::Signed, oid, _),
                  search @ physical_plan::IndexSearch::SignedRange { .. }))
                if extended.is_none() && reads.len() == 1 => Some((*oid, open(read), search)),
            _ => return Err(sql_error::unsupported()),
        };
        // Heap locators are allocated across tables, whereas the planner
        // divides the row estimate starting at one. Anchor all participant
        // boundaries to one visible key on this statement's snapshot.
        let locator_offset = match reads.as_slice() {
            [(_, read)] if index.is_none() && super::has_heap_locator(table) => {
                let mut first = read.scan(engine::ScanRange {
                    lower: Unbounded, upper: Unbounded, reverse: false, limit: 1,
                })?;
                match first.next().transpose()? {
                    Some((key, _)) => row_store::LocatorBitmap::locator(&key)?.saturating_sub(1).max(0),
                    None => 0,
                }
            }
            _ => 0,
        };
        let reads = reads.iter().map(|(leaf, read)| (*leaf, open(read), read.columns())).collect();
        Ok(WorkerRead { table, reads, extended: extended.as_ref(), index, locator_offset })
    }
}

impl PartitionReader for WorkerRead<'_> {
    type Error = error::Error;

    fn open(&self, keys: RangeInclusive<i64>) -> error::Result<impl Cursor<Error = error::Error> + '_> {
        let (first, last) = keys.into_inner();
        // The two unbounded tails always stay open, even when the estimate
        // is stale. Reserve MAX for the final range if a split saturates.
        let first = if first == i64::MIN { first } else { first.saturating_add(self.locator_offset) };
        let last = if last == i64::MAX { last } else { last.saturating_add(self.locator_offset).min(i64::MAX - 1) };
        let reads = if first > last { &[] } else { self.reads.as_slice() };
        let cursors = reads.iter()
            .map(|(i, read, columns)| {
                let table = &self.table.leaves()[*i];
                let rows = row_store::scan_projected(table.codec(), &read()?, *columns, Some(first), Some(last))?;
                Ok(LeafCursor { parent: self.table, table, rows })
            })
            .collect::<error::Result<Vec<_>>>()?;
        Ok(QueryCursor::Stored(StoredCursor { cursors: cursors.into_iter(), extended: self.extended }))
    }

    fn ordered(&self, range: RangeInclusive<i64>) -> error::Result<Box<dyn Iterator<Item = error::Result<Vec<ScalarValue>>> + '_>> {
        let (id, open, search) = self.index.as_ref().ok_or_else(sql_error::invalid_row)?;
        let codec = self.table.codec();
        if let physical_plan::IndexSearch::SignedRange { lower, upper } = search {
            // Split by index key, not by heap locator. Unlike a full covering
            // scan, a strict signed range must exclude the trailing NULLs.
            let lower = *lower.max(range.start());
            let upper = *upper.min(range.end());
            if lower > upper { return Ok(Box::new(std::iter::empty())); }
            let [(leaf, read, _)] = self.reads.as_slice() else { return Err(sql_error::invalid_row()) };
            let leaf = &self.table.leaves()[*leaf];
            let heap = read()?;
            let locators = row_store::signed_range(&open()?, lower, upper)?.signed();
            return Ok(Box::new(locators.filter_map(move |locator| {
                let fetch = || -> error::Result<Option<Vec<ScalarValue>>> {
                    let mut point = scan(self.table, leaf, &heap, ScanBounds::PrimaryKey(locator?))?;
                    Ok(point.advance()?.map(values::Row::into_values))
                };
                fetch().transpose()
            })));
        }
        if self.table.primary_index_oid() == Some(*id) {
            let [(_, _, columns)] = self.reads.as_slice() else { return Err(sql_error::invalid_row()) };
            let mut rows = row_store::scan_projected(codec, &open()?, *columns,
                Some(*range.start()), Some(*range.end()))?;
            return Ok(Box::new(std::iter::from_fn(move || {
                rows.advance().transpose().map(|row| row.map(values::Row::into_values).map_err(Into::into))
            })));
        }
        let target = self.table.index_target(*id)?;
        if target.encoding == IndexEncoding::Signed {
            let slot = codec.columns().iter().position(|c| c.id == target.column).ok_or_else(sql_error::invalid_row)?;
            let rows = row_store::signed_partition(&open()?, *range.start(), *range.end())?;
            return Ok(Box::new(rows.map(move |row| {
                let (bytes,payload) = row?;
                signed_projection(codec,slot,&bytes,&payload)
            })));
        }
        if range != (i64::MIN..=i64::MAX) { return Err(sql_error::invalid_row()); }
        let key = target.projected_key(codec, &[]).ok_or_else(sql_error::invalid_row)?;
        let rows = row_store::tuple_range(&open()?, target, None, None)?;
        Ok(Box::new(rows.map(move |row| {
            let (bytes, payload) = row?;
            Ok(key.decode(codec, &bytes, &payload)?)
        })))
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
