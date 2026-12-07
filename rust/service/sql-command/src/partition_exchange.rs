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


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Single,
    Composite,
    Other,
}

#[derive(Clone, Copy)]
pub(crate) enum Family {
    Range,
    List,
    Other,
}

pub(crate) struct Facts {
    pub user_tables: bool,
    pub incoming_partitioned: bool,
    pub base_level: Level,
    pub incoming_level: Level,
    pub requested_level: Level,
    pub base_family: Family,
    pub base_child_family: Family,
    pub incoming_family: Family,
    pub matching_family: bool,
    pub incoming_count: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Lookup<E> {
    Missing(E),
    Catalog(E),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Catalog(E),
    InvalidLayout,
    TableType,
    RangeOnly,
    UseSubpartition,
    CompositeAndPartitionedOnly,
    RangeOrListOnly,
    PartitionType,
    PartitionCount,
    PartitionKeys,
    PartitionBounds,
}

pub(crate) struct Pair {
    pub base_rows: i64,
    pub incoming_rows: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    ParentAndTable,
    ChildAndTable,
    ChildrenAndPartitions,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TabletError<E> {
    Catalog(E),
    InvalidBase,
    MissingPartition,
    InvalidIndex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabletSource {
    IncomingTable,
    BaseParent,
    BaseChild,
    BaseChildren,
    IncomingPartitions,
}

pub(crate) struct TabletTarget {
    pub base_valid: bool,
    pub parent_present: bool,
    pub child_present: bool,
    pub parent_index_valid: bool,
    pub child_index_valid: bool,
}

pub(crate) trait TabletCatalog {
    type Error;

    fn base_target(&self) -> TabletTarget;
    fn append(&mut self, source: TabletSource) -> Result<(), Self::Error>;
}

pub(crate) fn collect_tablets<C: TabletCatalog>(
    catalog: &mut C, route: Route,
) -> Result<(), TabletError<C::Error>> {
    use TabletError as Error;
    use TabletSource as Source;
    let (first, second) = match route {
        Route::ParentAndTable => (Source::IncomingTable, Source::BaseParent),
        Route::ChildAndTable => (Source::IncomingTable, Source::BaseChild),
        Route::ChildrenAndPartitions => (Source::BaseChildren, Source::IncomingPartitions),
    };
    for source in [first, second] {
        if matches!(source, Source::BaseParent | Source::BaseChild | Source::BaseChildren) {
            let target = catalog.base_target();
            let needs_child = source == Source::BaseChild;
            if !target.base_valid {
                return Err(Error::InvalidBase);
            }
            if !target.parent_present || (needs_child && !target.child_present) {
                return Err(Error::MissingPartition);
            }
            if !target.parent_index_valid || (needs_child && !target.child_index_valid) {
                return Err(Error::InvalidIndex);
            }
        }
        catalog.append(source).map_err(Error::Catalog)?;
    }
    Ok(())
}

pub(crate) trait Catalog {
    type Error;

    fn lookup_parent(&mut self) -> Result<Option<i64>, Lookup<Self::Error>>;
    fn lookup_child(&mut self) -> Result<bool, Self::Error>;
    fn keys_equal(&self) -> bool;
    fn has_bounds(&self) -> bool;
    fn pair(&self, slot: i64) -> Result<Pair, Self::Error>;
    fn range_equal(&self, slot: i64) -> bool;
    fn list_row_equal(&self, slot: i64, row: i64) -> bool;
}

pub(crate) fn validate<C: Catalog>(
    catalog: &mut C, facts: Facts,
) -> Result<Route, Error<C::Error>> {
    if !facts.user_tables {
        return Err(Error::TableType);
    }
    if !facts.incoming_partitioned {
        if facts.requested_level != facts.base_level || facts.requested_level == Level::Other {
            return Err(Error::InvalidLayout);
        }
        let (family, route) = if facts.requested_level == Level::Single {
            parent_count(catalog)?;
            (facts.base_family, Route::ParentAndTable)
        } else {
            match catalog.lookup_parent() {
                Ok(_) => return Err(Error::UseSubpartition),
                Err(Lookup::Catalog(error)) => return Err(Error::Catalog(error)),
                Err(Lookup::Missing(_)) => (),
            }
            if !catalog.lookup_child().map_err(Error::Catalog)? {
                return Err(Error::InvalidLayout);
            }
            (facts.base_child_family, Route::ChildAndTable)
        };
        return if matches!(family, Family::Range) { Ok(route) } else { Err(Error::RangeOnly) };
    }
    if (facts.base_level, facts.incoming_level, facts.requested_level)
        != (Level::Composite, Level::Single, Level::Single)
    {
        return Err(Error::CompositeAndPartitionedOnly);
    }
    if !matches!(facts.base_family, Family::Range | Family::List) {
        return Err(Error::RangeOrListOnly);
    }
    if !facts.matching_family {
        return Err(Error::PartitionType);
    }
    if parent_count(catalog)? != facts.incoming_count {
        return Err(Error::PartitionCount);
    }
    if !catalog.keys_equal() {
        return Err(Error::PartitionKeys);
    }
    if !catalog.has_bounds() {
        return Err(Error::InvalidLayout);
    }
    for slot in 0..facts.incoming_count {
        let pair = catalog.pair(slot).map_err(Error::Catalog)?;
        let equal = match facts.incoming_family {
            Family::Range => catalog.range_equal(slot),
            // Match the stored order of the base rows and require each counterpart to exist.
            Family::List => pair.base_rows <= pair.incoming_rows
                && (0..pair.base_rows).all(|row| catalog.list_row_equal(slot, row)),
            Family::Other => true,
        };
        if !equal {
            return Err(Error::PartitionBounds);
        }
    }
    Ok(Route::ChildrenAndPartitions)
}

fn parent_count<C: Catalog>(catalog: &mut C) -> Result<i64, Error<C::Error>> {
    match catalog.lookup_parent() {
        Ok(Some(count)) => Ok(count),
        Ok(None) => Err(Error::InvalidLayout),
        Err(Lookup::Missing(error) | Lookup::Catalog(error)) => Err(Error::Catalog(error)),
    }
}

#[derive(Clone, Copy)]
pub(crate) enum AuxiliaryKind {
    LocalIndex,
    LobMeta,
    LobPiece,
    Other,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AuxiliaryError<E> {
    Catalog(E),
    InvalidKind,
    InvalidCatalog,
    Definitions,
    Allocation,
}

pub(crate) struct AuxiliaryStorage {
    pub table_id: u64,
    pub index: bool,
    pub lob: bool,
    pub local_storage: bool,
    pub global_storage: bool,
    pub available: bool,
}

pub(crate) trait AuxiliaryScan {
    type Error;

    fn read_index(&mut self, slot: usize) -> Result<AuxiliaryStorage, Self::Error>;
    fn read_lob(&mut self, meta: bool) -> Result<AuxiliaryStorage, Self::Error>;
    fn retain(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn collect_exchange_indexes<C: AuxiliaryScan>(
    catalog: &mut C, index_count: usize, has_lob_meta: bool, has_lob_piece: bool,
) -> Result<Vec<u64>, AuxiliaryError<C::Error>> {
    if has_lob_meta != has_lob_piece {
        return Err(AuxiliaryError::InvalidCatalog);
    }
    let mut globals = Vec::new();
    for slot in 0..index_count {
        let fact = catalog.read_index(slot).map_err(AuxiliaryError::Catalog)?;
        collect_auxiliary(catalog, fact, &mut globals)?;
    }
    if has_lob_meta {
        for meta in [true, false] {
            let fact = catalog.read_lob(meta).map_err(AuxiliaryError::Catalog)?;
            collect_auxiliary(catalog, fact, &mut globals)?;
        }
    }
    Ok(globals)
}

fn collect_auxiliary<C: AuxiliaryScan>(
    catalog: &mut C, fact: AuxiliaryStorage, globals: &mut Vec<u64>,
) -> Result<(), AuxiliaryError<C::Error>> {
    if !fact.index && !fact.lob {
        return Err(AuxiliaryError::InvalidCatalog);
    }
    if fact.index && fact.local_storage && !fact.available {
        return Err(AuxiliaryError::Definitions);
    }
    if fact.index && fact.global_storage {
        globals.try_reserve(1).map_err(|_| AuxiliaryError::Allocation)?;
        globals.push(fact.table_id);
    } else {
        catalog.retain().map_err(AuxiliaryError::Catalog)?;
    }
    Ok(())
}

pub(crate) fn invalidate_exchange_indexes<E>(
    base: &[u64], incoming: &[u64], mut invalidate: impl FnMut(bool, u64) -> Result<(), E>,
) -> Result<(), E> {
    for (incoming, indexes) in [(false, base), (true, incoming)] {
        for &index in indexes {
            invalidate(incoming, index)?;
        }
    }
    Ok(())
}

pub(crate) trait AuxiliaryCatalog {
    type Error;

    fn kind(&self, incoming: bool, slot: usize) -> Result<AuxiliaryKind, Self::Error>;
    fn index_name(&self, incoming: bool, slot: usize) -> Result<&[u8], Self::Error>;
    fn check_index(&mut self, base: usize, incoming: usize) -> Result<(), Self::Error>;
    fn record(&mut self, base: usize, incoming: usize) -> Result<(), Self::Error>;
}

pub(crate) fn map_auxiliary_tables<C: AuxiliaryCatalog>(
    catalog: &mut C,
    base_count: usize,
    incoming_count: usize,
) -> Result<(), AuxiliaryError<C::Error>> {
    use AuxiliaryKind::{LobMeta, LobPiece, LocalIndex};

    if base_count != incoming_count {
        return Err(AuxiliaryError::Definitions);
    }
    let mut used = Vec::new();
    used.try_reserve_exact(incoming_count)
        .map_err(|_| AuxiliaryError::Allocation)?;
    used.resize(incoming_count, false);
    for base in 0..base_count {
        let base_kind = catalog.kind(false, base).map_err(AuxiliaryError::Catalog)?;
        if matches!(base_kind, AuxiliaryKind::Other) {
            return Err(AuxiliaryError::InvalidKind);
        }
        let mut paired = false;
        for (incoming, used) in used.iter_mut().enumerate() {
            let kind = catalog.kind(true, incoming).map_err(AuxiliaryError::Catalog)?;
            if *used {
                continue;
            }
            match (base_kind, kind) {
                (LocalIndex, LocalIndex) => {
                    let base_name = catalog.index_name(false, base).map_err(AuxiliaryError::Catalog)?;
                    let incoming_name = catalog.index_name(true, incoming).map_err(AuxiliaryError::Catalog)?;
                    if base_name != incoming_name {
                        continue;
                    }
                    catalog.check_index(base, incoming).map_err(AuxiliaryError::Catalog)?;
                }
                (LobMeta, LobMeta) | (LobPiece, LobPiece) => {}
                _ => continue,
            }
            catalog.record(base, incoming).map_err(AuxiliaryError::Catalog)?;
            *used = true;
            paired = true;
            break;
        }
        if !paired {
            return Err(AuxiliaryError::Definitions);
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuxiliaryTabletLayout {
    Table,
    Partition,
    Subpartition,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AuxiliaryTabletError<E> {
    Catalog(E),
    InvalidSource,
    MissingPartition,
    DifferentPartition,
}

pub(crate) struct AuxiliaryPartition {
    pub tablet: u64,
    pub same_bounds: bool,
}

pub(crate) trait AuxiliaryTabletCatalog {
    type Error;

    fn table_tablet(&self, incoming: bool) -> u64;
    fn locate_data_partition(
        &mut self, incoming: bool, slot: usize, child: bool,
    ) -> Result<bool, Self::Error>;
    fn auxiliary_parent(&mut self) -> Result<Option<AuxiliaryPartition>, Self::Error>;
    fn auxiliary_child(&self) -> Result<Option<AuxiliaryPartition>, Self::Error>;
    fn append_pair(&mut self, base: u64, incoming: u64) -> Result<(), Self::Error>;
}

pub(crate) fn collect_auxiliary_tablets<C: AuxiliaryTabletCatalog>(
    catalog: &mut C,
    base: AuxiliaryTabletLayout,
    incoming: AuxiliaryTabletLayout,
    count: usize,
) -> Result<(), AuxiliaryTabletError<C::Error>> {
    for slot in 0..count {
        let base = auxiliary_tablet(catalog, false, slot, base)?;
        let incoming = auxiliary_tablet(catalog, true, slot, incoming)?;
        catalog.append_pair(base, incoming).map_err(AuxiliaryTabletError::Catalog)?;
    }
    Ok(())
}

fn auxiliary_tablet<C: AuxiliaryTabletCatalog>(
    catalog: &mut C,
    incoming: bool,
    slot: usize,
    layout: AuxiliaryTabletLayout,
) -> Result<u64, AuxiliaryTabletError<C::Error>> {
    use AuxiliaryTabletError::*;
    if layout == AuxiliaryTabletLayout::Table {
        return Ok(catalog.table_tablet(incoming));
    }
    let child = layout == AuxiliaryTabletLayout::Subpartition;
    if !catalog.locate_data_partition(incoming, slot, child).map_err(Catalog)? {
        return Err(InvalidSource);
    }
    let parent = catalog.auxiliary_parent().map_err(Catalog)?.ok_or(MissingPartition)?;
    if !parent.same_bounds {
        return Err(DifferentPartition);
    }
    if child {
        let leaf = catalog.auxiliary_child().map_err(Catalog)?.ok_or(MissingPartition)?;
        if !leaf.same_bounds {
            return Err(DifferentPartition);
        }
        Ok(leaf.tablet)
    } else {
        Ok(parent.tablet)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MetadataSide {
    Base,
    Incoming,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatisticsLevel {
    Table,
    Partition,
    Subpartition,
}

#[derive(Clone, Copy)]
pub(crate) struct MetadataTable {
    pub tablet_count: usize,
    pub old_partition_count: usize,
    pub new_partition_count: usize,
    pub auxiliary: bool,
}

pub(crate) struct MetadataFacts {
    pub base: MetadataTable,
    pub incoming: MetadataTable,
    pub base_subpartitioned: bool,
    pub incoming_partitioned: bool,
    pub exchange_partition_ids: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MetadataError<E> {
    InvalidArguments,
    Write(E),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MetadataWrite {
    LiveOwner(MetadataSide, MetadataSide, usize),
    Statistics(MetadataSide, MetadataSide, usize, StatisticsLevel),
    DmlMonitor(MetadataSide, MetadataSide, usize),
    PartitionDefinition(MetadataSide),
    PrepareHistory(MetadataSide, MetadataSide, usize),
    RefreshVersion(MetadataSide),
    History(MetadataSide),
    TableAttributes(MetadataSide),
    ProtectWrites(MetadataSide, MetadataSide),
}

pub(crate) trait MetadataWriter {
    type Error;

    fn schemas_valid(&self) -> bool;
    fn apply(&mut self, write: MetadataWrite) -> Result<(), Self::Error>;
}

pub(crate) fn apply_metadata<W: MetadataWriter>(
    writer: &mut W, facts: MetadataFacts,
) -> Result<(), MetadataError<W::Error>> {
    use MetadataSide::{Base, Incoming};
    use MetadataWrite::*;

    let partition_level = if facts.base_subpartitioned {
        StatisticsLevel::Subpartition
    } else {
        StatisticsLevel::Partition
    };
    let incoming_level = if facts.incoming_partitioned { partition_level } else { StatisticsLevel::Table };
    let mut apply = |write| writer.apply(write).map_err(MetadataError::Write);
    for (table, source, destination, level) in [
        (facts.base, Base, Incoming, incoming_level),
        (facts.incoming, Incoming, Base, partition_level),
    ] {
        if table.old_partition_count != table.new_partition_count || table.tablet_count == 0 {
            return Err(MetadataError::InvalidArguments);
        }
        for slot in 0..table.tablet_count {
            apply(LiveOwner(source, destination, slot))?;
        }
        if !table.auxiliary {
            for slot in 0..table.tablet_count {
                if facts.exchange_partition_ids {
                    if slot >= table.old_partition_count {
                        return Err(MetadataError::InvalidArguments);
                    }
                    apply(Statistics(source, destination, slot, level))?;
                } else {
                    apply(DmlMonitor(source, destination, slot))?;
                }
            }
        }
    }
    apply(PartitionDefinition(Base))?;
    if facts.incoming_partitioned {
        apply(PartitionDefinition(Incoming))?;
    }
    if facts.base.tablet_count != facts.incoming.tablet_count || !writer.schemas_valid() {
        return Err(MetadataError::InvalidArguments);
    }
    let mut apply = |write| writer.apply(write).map_err(MetadataError::Write);
    for (count, source, destination) in [
        (facts.incoming.tablet_count, Incoming, Base),
        (facts.base.tablet_count, Base, Incoming),
    ] {
        for slot in 0..count {
            apply(PrepareHistory(source, destination, slot))?;
        }
    }
    for write in [
        RefreshVersion(Incoming), RefreshVersion(Base), History(Base), History(Incoming),
        TableAttributes(Incoming), TableAttributes(Base),
    ] {
        apply(write)?;
    }
    if facts.base.auxiliary && facts.incoming.auxiliary {
        apply(ProtectWrites(Base, Incoming))?;
        apply(ProtectWrites(Incoming, Base))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_indexes_select_global_storage_and_preserve_local_availability_checks() {
        #[derive(Default)]
        struct Scan { local_available: bool, retained: usize }

        impl AuxiliaryScan for Scan {
            type Error = ();

            fn read_index(&mut self, slot: usize) -> Result<AuxiliaryStorage, ()> {
                Ok(AuxiliaryStorage {
                    table_id: 10 + slot as u64, index: true, lob: false,
                    local_storage: slot == 0, global_storage: slot == 1,
                    available: slot == 0 && self.local_available,
                })
            }

            fn read_lob(&mut self, meta: bool) -> Result<AuxiliaryStorage, ()> {
                Ok(AuxiliaryStorage {
                    table_id: if meta { 12 } else { 13 }, index: false, lob: true,
                    local_storage: false, global_storage: false, available: false,
                })
            }

            fn retain(&mut self) -> Result<(), ()> {
                self.retained += 1;
                Ok(())
            }
        }

        let mut scan = Scan::default();
        assert_eq!(collect_exchange_indexes(&mut scan, 2, true, false), Err(AuxiliaryError::InvalidCatalog));
        assert_eq!(collect_exchange_indexes(&mut scan, 2, true, true), Err(AuxiliaryError::Definitions));
        assert_eq!(scan.retained, 0);
        scan.local_available = true;
        assert_eq!(collect_exchange_indexes(&mut scan, 2, true, true), Ok(vec![11]));
        assert_eq!(scan.retained, 3);

        let mut visited = Vec::new();
        let result = invalidate_exchange_indexes(&[11, 21], &[31, 41], |incoming, id| {
            visited.push((incoming, id));
            if id == 31 { Err(id) } else { Ok(()) }
        });
        assert_eq!(result, Err(31));
        assert_eq!(visited, [(false, 11), (false, 21), (true, 31)]);
    }

    #[test]
    fn exchange_metadata_orders_history_and_auxiliary_write_protection() {
        use MetadataSide::{Base, Incoming};
        use MetadataWrite::*;

        #[derive(Default)]
        struct Writer {
            writes: Vec<MetadataWrite>,
            fail_on: Option<MetadataWrite>,
        }

        impl MetadataWriter for Writer {
            type Error = MetadataWrite;

            fn schemas_valid(&self) -> bool {
                true
            }

            fn apply(&mut self, write: MetadataWrite) -> Result<(), Self::Error> {
                self.writes.push(write);
                if self.fail_on == Some(write) { Err(write) } else { Ok(()) }
            }
        }

        let facts = |auxiliary, incoming_partitioned, exchange_partition_ids| {
            let table = MetadataTable {
                tablet_count: 1,
                old_partition_count: 1,
                new_partition_count: 1,
                auxiliary,
            };
            MetadataFacts {
                base: table, incoming: table, base_subpartitioned: true,
                incoming_partitioned, exchange_partition_ids,
            }
        };
        let mut writer = Writer::default();
        assert_eq!(apply_metadata(&mut writer, facts(true, true, false)), Ok(()));
        assert_eq!(writer.writes, [
            LiveOwner(Base, Incoming, 0), LiveOwner(Incoming, Base, 0),
            PartitionDefinition(Base), PartitionDefinition(Incoming),
            PrepareHistory(Incoming, Base, 0), PrepareHistory(Base, Incoming, 0),
            RefreshVersion(Incoming), RefreshVersion(Base), History(Base), History(Incoming),
            TableAttributes(Incoming), TableAttributes(Base),
            ProtectWrites(Base, Incoming), ProtectWrites(Incoming, Base),
        ]);

        writer.writes.clear();
        writer.fail_on = Some(History(Base));
        assert_eq!(
            apply_metadata(&mut writer, facts(false, false, true)),
            Err(MetadataError::Write(History(Base)))
        );
        assert_eq!(writer.writes, [
            LiveOwner(Base, Incoming, 0), Statistics(Base, Incoming, 0, StatisticsLevel::Table),
            LiveOwner(Incoming, Base, 0), Statistics(Incoming, Base, 0, StatisticsLevel::Subpartition),
            PartitionDefinition(Base), PrepareHistory(Incoming, Base, 0), PrepareHistory(Base, Incoming, 0),
            RefreshVersion(Incoming), RefreshVersion(Base), History(Base),
        ]);
    }

    #[test]
    fn auxiliary_tablets_use_the_admitted_depth_and_require_matching_parent_bounds() {
        use AuxiliaryTabletLayout::*;
        #[derive(Default)]
        struct Tablets {
            offset: u64,
            mismatched_parent: bool,
            pairs: Vec<(u64, u64)>,
        }

        impl AuxiliaryTabletCatalog for Tablets {
            type Error = ();

            fn table_tablet(&self, _: bool) -> u64 {
                30
            }

            fn locate_data_partition(&mut self, incoming: bool, slot: usize, _: bool) -> Result<bool, ()> {
                self.offset = (if incoming { 20 } else { 10 }) + 2 * slot as u64;
                Ok(true)
            }

            fn auxiliary_parent(&mut self) -> Result<Option<AuxiliaryPartition>, ()> {
                Ok(Some(AuxiliaryPartition { tablet: self.offset, same_bounds: !self.mismatched_parent }))
            }

            fn auxiliary_child(&self) -> Result<Option<AuxiliaryPartition>, ()> {
                Ok(Some(AuxiliaryPartition { tablet: self.offset + 1, same_bounds: true }))
            }

            fn append_pair(&mut self, base: u64, incoming: u64) -> Result<(), ()> {
                self.pairs.push((base, incoming));
                Ok(())
            }
        }

        let mut catalog = Tablets::default();
        assert_eq!(collect_auxiliary_tablets(&mut catalog, Partition, Table, 1), Ok(()));
        assert_eq!(collect_auxiliary_tablets(&mut catalog, Subpartition, Table, 1), Ok(()));
        assert_eq!(collect_auxiliary_tablets(&mut catalog, Subpartition, Partition, 2), Ok(()));
        assert_eq!(catalog.pairs, [(10, 30), (11, 30), (11, 20), (13, 22)]);
        catalog.pairs.clear();
        catalog.mismatched_parent = true;
        assert_eq!(
            collect_auxiliary_tablets(&mut catalog, Subpartition, Table, 1),
            Err(AuxiliaryTabletError::DifferentPartition)
        );
        assert!(catalog.pairs.is_empty());
    }

    struct AuxiliaryTables<'a> {
        base: &'a [(AuxiliaryKind, &'a [u8])],
        incoming: &'a [(AuxiliaryKind, &'a [u8])],
        incompatible: Option<usize>,
        pairs: Vec<(usize, usize)>,
    }

    impl AuxiliaryCatalog for AuxiliaryTables<'_> {
        type Error = usize;

        fn kind(&self, incoming: bool, slot: usize) -> Result<AuxiliaryKind, usize> {
            Ok(if incoming { self.incoming } else { self.base }[slot].0)
        }

        fn index_name(&self, incoming: bool, slot: usize) -> Result<&[u8], usize> {
            Ok(if incoming { self.incoming } else { self.base }[slot].1)
        }

        fn check_index(&mut self, _: usize, incoming: usize) -> Result<(), usize> {
            if self.incompatible == Some(incoming) { Err(incoming) } else { Ok(()) }
        }

        fn record(&mut self, base: usize, incoming: usize) -> Result<(), usize> {
            self.pairs.push((base, incoming));
            Ok(())
        }
    }

    #[test]
    fn auxiliary_pairing_uses_exact_index_names_and_lob_kinds_once() {
        use AuxiliaryKind::*;
        let mut catalog = AuxiliaryTables {
            base: &[(LocalIndex, b"I"), (LocalIndex, b"i"), (LobMeta, b""), (LobPiece, b"")],
            incoming: &[(LobPiece, b""), (LocalIndex, b"i"), (LobMeta, b""), (LocalIndex, b"I")],
            incompatible: None,
            pairs: Vec::new(),
        };
        assert_eq!(map_auxiliary_tables(&mut catalog, 4, 4), Ok(()));
        assert_eq!(catalog.pairs, [(0, 3), (1, 1), (2, 2), (3, 0)]);

        catalog.base = &[(LocalIndex, b"i"), (LocalIndex, b"i")];
        catalog.incoming = &[(LocalIndex, b"i"), (LocalIndex, b"I")];
        catalog.pairs.clear();
        assert_eq!(map_auxiliary_tables(&mut catalog, 2, 2), Err(AuxiliaryError::Definitions));
        assert_eq!(catalog.pairs, [(0, 0)]);
    }

    #[test]
    fn auxiliary_pairing_returns_the_first_matching_indexes_compatibility_error() {
        use AuxiliaryKind::LocalIndex;
        let mut catalog = AuxiliaryTables {
            base: &[(LocalIndex, b"i"), (LocalIndex, b"j")],
            incoming: &[(LocalIndex, b"i"), (LocalIndex, b"i")],
            incompatible: Some(0),
            pairs: Vec::new(),
        };
        assert_eq!(map_auxiliary_tables(&mut catalog, 2, 2), Err(AuxiliaryError::Catalog(0)));
        assert!(catalog.pairs.is_empty());
    }

    #[test]
    fn tablet_sources_follow_the_admitted_exchange_and_require_valid_source_indexes() {
        use TabletSource::*;
        struct Tablets { source_has_child_index: bool, order: Vec<TabletSource> }
        impl TabletCatalog for Tablets {
            type Error = ();

            fn base_target(&self) -> TabletTarget {
                TabletTarget {
                    base_valid: true, parent_present: true, child_present: true,
                    parent_index_valid: true, child_index_valid: self.source_has_child_index,
                }
            }

            fn append(&mut self, source: TabletSource) -> Result<(), ()> {
                self.order.push(source);
                Ok(())
            }
        }
        let mut catalog = Tablets { source_has_child_index: true, order: Vec::new() };
        for (route, expected) in [
            (Route::ParentAndTable, [IncomingTable, BaseParent]),
            (Route::ChildAndTable, [IncomingTable, BaseChild]),
            (Route::ChildrenAndPartitions, [BaseChildren, IncomingPartitions]),
        ] {
            catalog.order.clear();
            assert_eq!(collect_tablets(&mut catalog, route), Ok(()));
            assert_eq!(catalog.order, expected);
        }
        catalog.order.clear();
        catalog.source_has_child_index = false;
        assert_eq!(collect_tablets(&mut catalog, Route::ChildAndTable), Err(TabletError::InvalidIndex));
        assert_eq!(catalog.order, [IncomingTable]);
    }

    struct Exchange {
        found: bool,
        parent_count: i64,
        keys: bool,
        base_rows: i64,
        incoming_rows: i64,
    }

    impl Catalog for Exchange {
        type Error = i32;

        fn lookup_parent(&mut self) -> Result<Option<i64>, Lookup<i32>> {
            if self.found { Ok(Some(self.parent_count)) } else { Err(Lookup::Missing(1735)) }
        }
        fn lookup_child(&mut self) -> Result<bool, i32> { Ok(true) }
        fn keys_equal(&self) -> bool { self.keys }
        fn has_bounds(&self) -> bool { true }
        fn pair(&self, _: i64) -> Result<Pair, i32> {
            Ok(Pair { base_rows: self.base_rows, incoming_rows: self.incoming_rows })
        }
        fn range_equal(&self, _: i64) -> bool { false }
        fn list_row_equal(&self, _: i64, row: i64) -> bool { row < self.incoming_rows }
    }

    fn partitioned_exchange() -> Facts {
        Facts {
            user_tables: true, incoming_partitioned: true, base_level: Level::Composite,
            incoming_level: Level::Single, requested_level: Level::Single,
            base_family: Family::Range, base_child_family: Family::List, incoming_family: Family::List,
            matching_family: true, incoming_count: 2,
        }
    }

    #[test]
    fn exchange_checks_type_before_lookup_and_count_before_keys() {
        let mut catalog = Exchange { found: false, parent_count: 1, keys: false, base_rows: 0, incoming_rows: 0 };
        assert_eq!(validate(&mut catalog, Facts { matching_family: false, ..partitioned_exchange() }), Err(Error::PartitionType));
        assert_eq!(validate(&mut catalog, partitioned_exchange()), Err(Error::Catalog(1735)));
        catalog.found = true;
        assert_eq!(validate(&mut catalog, partitioned_exchange()), Err(Error::PartitionCount));
        catalog.parent_count = 2;
        assert_eq!(validate(&mut catalog, partitioned_exchange()), Err(Error::PartitionKeys));
    }

    #[test]
    fn list_exchange_rejects_missing_rows_and_checks_the_base_prefix() {
        let mut catalog = Exchange { found: true, parent_count: 2, keys: true, base_rows: 2, incoming_rows: 1 };
        assert_eq!(validate(&mut catalog, partitioned_exchange()), Err(Error::PartitionBounds));
        catalog.incoming_rows = 3;
        assert_eq!(validate(&mut catalog, partitioned_exchange()), Ok(Route::ChildrenAndPartitions));
        assert_eq!(validate(&mut catalog, Facts { incoming_family: Family::Range, ..partitioned_exchange() }), Err(Error::PartitionBounds));
    }
}
