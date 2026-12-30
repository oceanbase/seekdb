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

//! Bind each range occurrence once, before view expansion and reordering.
//! Only explicit copies of one probe may reuse a prepared scan descriptor.

use super::{ColumnOrigin, PlanOrigins, ReadCatalog, ReadTable, RelationRef, ScanParameters, ScanTable};
use query::ScanSlot;
use std::collections::BTreeMap;

pub(super) struct ScanBindings<'a, C: ReadCatalog> {
    slots: Vec<Slot<C::Metadata, C::Table>>,
    // Parameter values and the Describe/Execute mode are fixed for every
    // use of a slot. Another execution always binds a new set of ranges.
    parameters: ScanParameters<'a>,
}

enum Slot<M, T> {
    Pending(ReadTable<M>),
    Shared(Box<SharedScan<T>>),
    Consumed,
}

struct SharedScan<T> {
    id: catalog_types::Oid,
    version: std::num::NonZeroU64,
    only: bool,
    filters: Vec<query::Predicate>,
    scan: ScanTable<T>,
    reorderable: bool,
}

impl<T> SharedScan<T> {
    fn matches(&self, source: &RelationRef<'_>) -> bool {
        source.shared_binding && source.id == self.id && source.version == self.version
            && source.only == self.only
    }
}

pub(super) struct ScanMetadata<'a> {
    pub(super) slots: &'a [u64],
    pub(super) columns: &'a [catalog_types::Column],
    pub(super) reorderable: bool,
}

impl<'a, C: ReadCatalog> ScanBindings<'a, C> {
    pub(super) fn bind(
        query: &mut query::Query<'_>,
        tables: Vec<ReadTable<C::Metadata>>,
        parameters: ScanParameters<'a>,
    ) -> Self {
        type Slots = BTreeMap<(catalog_types::Oid, std::num::NonZeroU64), Vec<ScanSlot>>;
        fn bind(query: &mut query::Query<'_>, slots: &mut Slots) {
            for entry in &mut query.relations {
                match entry {
                    query::RangeTableEntry::Table(table) => {
                        table.binding = slots.get_mut(&(table.id, table.version)).and_then(Vec::pop);
                    }
                    query::RangeTableEntry::Derived { query, .. } => bind(query, slots),
                    _ => {}
                }
            }
            for child in query.block_mut().nested_queries() {
                bind(child, slots);
            }
        }
        // Preserve the binder's occurrence order for aliases and self joins.
        if !tables.is_empty() {
            let mut slots = Slots::new();
            for (index, table) in tables.iter().enumerate().rev() {
                slots.entry((table.columns.id, table.columns.version)).or_default().push(ScanSlot(index));
            }
            bind(query, &mut slots);
        }
        Self { slots: tables.into_iter().map(Slot::Pending).collect(), parameters }
    }

    pub(super) fn register(&mut self, source: &mut RelationRef<'_>, table: ReadTable<C::Metadata>) {
        source.binding = Some(ScanSlot(self.slots.len()));
        self.slots.push(Slot::Pending(table));
    }

    pub(super) fn tables(&self) -> impl Iterator<Item = &ReadTable<C::Metadata>> {
        self.slots.iter().filter_map(|slot| match slot {
            Slot::Pending(table) => Some(table),
            _ => None,
        })
    }

    pub(super) fn table(&self, source: &RelationRef<'_>) -> Option<&ReadTable<C::Metadata>> {
        let Slot::Pending(table) = self.slots.get(source.binding?.0)? else { return None };
        (table.columns.id == source.id && table.columns.version == source.version).then_some(table)
    }

    pub(super) fn executing(&self) -> bool {
        matches!(self.parameters, ScanParameters::Execute(_))
    }

    // Index selection and costing precede scan preparation, including on
    // subsequent uses. Both views of a slot expose the original layout.
    pub(super) fn metadata(&self, source: &RelationRef<'_>, catalog: &C) -> Option<ScanMetadata<'_>> {
        if let Slot::Shared(entry) = self.slots.get(source.binding?.0)? {
            return entry.matches(source).then_some(ScanMetadata {
                slots: &entry.scan.slots, columns: &entry.scan.columns, reorderable: entry.reorderable,
            });
        }
        let table = self.table(source)?;
        Some(ScanMetadata {
            slots: &table.slots, columns: &table.columns.columns,
            reorderable: table.virtuals.is_empty() && catalog.can_reorder_scan(&table.handle),
        })
    }

    fn take(&mut self, source: &RelationRef<'_>) -> error::Result<ReadTable<C::Metadata>> {
        let slot = source.binding.ok_or_else(sql_error::unsupported)?;
        let entry = self.slots.get_mut(slot.0).ok_or_else(sql_error::unsupported)?;
        let Slot::Pending(table) = entry else { return Err(sql_error::unsupported()) };
        if table.columns.id != source.id || table.columns.version != source.version {
            return Err(sql_error::unsupported());
        }
        let Slot::Pending(table) = std::mem::replace(entry, Slot::Consumed) else { unreachable!() };
        Ok(table)
    }

    pub(super) fn discard(&mut self, source: &RelationRef<'_>) -> error::Result<()> {
        self.take(source).map(drop)
    }

    pub(super) fn finish(&self) -> error::Result<()> {
        if self.tables().next().is_some() { return Err(sql_error::unsupported()); }
        Ok(())
    }

    pub(super) fn prepare(
        &mut self,
        catalog: &mut C,
        source: &RelationRef<'_>,
        filters: &[query::Predicate],
        locks_rows: bool,
        observer: &mut Option<&mut dyn PlanOrigins<C::Table, C::Index>>,
    ) -> error::Result<ScanTable<C::Table>> {
        let slot = source.binding.ok_or_else(sql_error::unsupported)?;
        if let Some(Slot::Shared(entry)) = self.slots.get(slot.0) {
            // Preparation can prune partitions and inherited children. Never
            // apply that selection to a different range or restriction.
            if !entry.matches(source) || entry.filters != filters {
                return Err(sql_error::unsupported());
            }
            return Ok(entry.scan.clone());
        }
        let table = self.take(source)?;
        let reorderable = source.shared_binding
            && table.virtuals.is_empty() && catalog.can_reorder_scan(&table.handle);
        let handle = catalog.prepare_scan(table.handle, slot, source.only, filters, table.virtuals, self.parameters)?;
        let partition_key = if locks_rows { catalog.partition_lock_columns(&handle)? } else { None };
        let row_key = partition_key.unwrap_or(table.row_key).into_iter().map(|id| {
            let column = table.columns.columns.iter().find(|c| c.id == id).ok_or_else(sql_error::invalid_row)?;
            Ok((id, column.column_type.sql_type.clone()))
        }).collect::<error::Result<_>>()?;
        let scan = ScanTable {
            handle, slots: table.slots, ordinary: table.ordinary_columns,
            columns: table.columns.columns,
            fulltext: table.fulltext_columns,
            origin: ColumnOrigin {
                schema: table.columns.schema, table: table.name, primary_key: table.primary_key, row_key,
                alias: source.alias.as_deref().unwrap_or(&source.name).to_vec(),
            },
        };
        if let Some(observer) = observer { observer.scan(&scan, source.column_labels.as_deref()); }
        if source.shared_binding {
            self.slots[slot.0] = Slot::Shared(Box::new(SharedScan {
                id: source.id, version: source.version, only: source.only, filters: filters.to_vec(),
                scan: scan.clone(), reorderable,
            }));
        }
        Ok(scan)
    }
}
