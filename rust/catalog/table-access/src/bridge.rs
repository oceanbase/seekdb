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

use crate::catalog::TabletMappings;
use table_scan::{Cell, index_search::{self, Bound, ColumnOrder, Datum}};
use crate::read::RowVisitor;
use crate::{
    checked, parse_watermark, renew_watermark, write_transaction, Error, Result,
};
use crate::catalog_bootstrap::{bootstrap_system_catalog, provisional_system_variables};
use crate::catalog_publication::{CatalogRevisionClock, PublicationEpoch, StreamReadiness};
use crate::catalog::{catalog_role_active, set_catalog_role_active};
use crate::vector_catalog::VectorIndexInventory;
use std::pin::Pin;
use std::cmp::Ordering;

fn index_datum<'a>(cell: &ffi::PhysicalIndexCell<'a>) -> Option<(Datum<'a>, Option<ColumnOrder>)> {
    use ffi::PhysicalIndexKind as Kind;
    Some(match cell.kind {
        Kind::Minimum => (Datum::Minimum, None),
        Kind::Null => (Datum::Value(Cell::Null), None),
        Kind::Signed => (Datum::Value(Cell::Signed(cell.integer)), Some(ColumnOrder::Signed)),
        Kind::Binary => (Datum::Value(Cell::Bytes(cell.bytes)), Some(ColumnOrder::Binary)),
        Kind::Utf8mb4GeneralCi => (Datum::Value(Cell::Bytes(cell.bytes)), Some(ColumnOrder::Utf8mb4GeneralCi)),
        Kind::Maximum => (Datum::Maximum, None),
        _ => return None,
    })
}

fn compare_index_cell(left: &ffi::PhysicalIndexCell<'_>, right: &ffi::PhysicalIndexCell<'_>) -> Option<Ordering> {
    let (left, left_order) = index_datum(left)?;
    let (right, right_order) = index_datum(right)?;
    if matches!((left_order, right_order), (Some(left), Some(right)) if left != right) {
        return None;
    }
    index_search::compare_datum(left_order.or(right_order).unwrap_or(ColumnOrder::Signed), left, right)
}

fn compare_index_cells(left: &[ffi::PhysicalIndexCell<'_>], right: &[ffi::PhysicalIndexCell<'_>], cmp: &mut i32) -> i32 {
    if left.len() != right.len() {
        return Error::InvalidArgument.code();
    }
    for (left, right) in left.iter().zip(right) {
        match compare_index_cell(left, right) {
            None => return Error::InvalidData.code(),
            Some(Ordering::Equal) => {}
            Some(ordering) => {
                *cmp = ordering as i32;
                return 0;
            }
        }
    }
    *cmp = 0;
    0
}

fn index_position(
    probe: &ffi::IndexProbe, key: &[ffi::PhysicalIndexCell<'_>], slots: std::ops::Range<usize>, bound: Bound,
) -> std::result::Result<usize, i32> {
    index_search::locate_bound(slots, bound, |position| {
        for (slot, key) in key.iter().enumerate() {
            let mut cell = ffi::PhysicalIndexCell { kind: ffi::PhysicalIndexKind::Null, integer: 0, bytes: &[] };
            // The host node remains pinned for this call. Borrowed decoder
            // bytes are compared before the next slot or position is read.
            let code = unsafe { probe.read_index_cell(position as i64, slot as i64, &mut cell) };
            if code != 0 {
                return Err(code);
            }
            match compare_index_cell(&cell, key).ok_or_else(|| Error::InvalidData.code())? {
                Ordering::Equal => {}
                ordering => return Ok(ordering),
            }
        }
        Ok(Ordering::Equal)
    })
}

fn seek_index_position(
    probe: &ffi::IndexProbe, key: &[ffi::PhysicalIndexCell<'_>], start: i64, end: i64,
    upper: bool, position: &mut i64,
) -> i32 {
    if key.is_empty() || start < 0 || end < start {
        return Error::InvalidArgument.code();
    }
    let bound = if upper { Bound::Upper } else { Bound::Lower };
    match index_position(probe, key, start as usize..end as usize, bound) {
        Ok(result) => {
            *position = result as i64;
            0
        }
        Err(code) => code,
    }
}

fn seek_index_page(
    probe: &ffi::IndexProbe, keys: &ffi::PhysicalIndexBounds<'_>, count: i64,
    begin: &mut i64, last: &mut i64,
) -> i32 {
    let Ok(count) = usize::try_from(count) else { return Error::InvalidArgument.code(); };
    let result = (|| {
        let lower = if keys.include_start { Bound::Lower } else { Bound::Upper };
        let first = if keys.start.is_empty() { 0 } else { index_position(probe, keys.start, 0..count, lower)? };
        let past_last = if first == count || keys.end.is_empty() {
            count
        } else {
            let upper = if keys.include_end { Bound::Upper } else { Bound::Lower };
            let position = index_position(probe, keys.end, first..count, upper)?;
            // A separator is the last key of a child. The first child whose
            // separator lies beyond the bound can still contain matching keys.
            (position + usize::from(keys.child_separators)).min(count)
        };
        Ok((first, past_last))
    })();
    match result {
        Ok((first, past_last)) => {
            *begin = first as i64;
            *last = past_last as i64 - 1;
            0
        }
        Err(code) => code,
    }
}

#[cxx::bridge(namespace = "oceanbase::table_access")]
pub(crate) mod ffi {
    struct CatalogIncrementalState {
        local_version: i64,
        bootstrap_floor: i64,
        deadline: i64,
    }

    struct SchemaStatusValues {
        snapshot_timestamp: i64,
        readable_schema_version: i64,
    }

    struct StoredSchemaStatus {
        id: i64,
        values: SchemaStatusValues,
    }

    enum PhysicalIndexKind {
        Minimum,
        Null,
        Signed,
        Binary,
        Utf8mb4GeneralCi,
        Maximum,
    }

    struct PhysicalIndexCell<'a> {
        kind: PhysicalIndexKind,
        integer: i64,
        bytes: &'a [u8],
    }

    struct PhysicalIndexBounds<'a> {
        start: &'a [PhysicalIndexCell<'a>],
        end: &'a [PhysicalIndexCell<'a>],
        include_start: bool,
        include_end: bool,
        child_separators: bool,
    }

    enum KeyKind {
        WholeTable,
        IntegerPrefix,
        BytesPrefix,
        IntegerPair,
        Bytes,
        Integer,
    }

    struct ReadKey<'a> {
        kind: KeyKind,
        integer: i64,
        second_integer: i64,
        bytes: &'a [u8],
        descending: bool,
    }

    struct ColumnName<'a> {
        name: &'a str,
    }

    enum CellKind {
        Null,
        Extended,
        Timestamp,
        Integer,
        Bytes,
        Unsigned,
        DecimalInteger,
    }

    struct ReadCell<'a> {
        collation: &'a str,
        kind: CellKind,
        integer: i64,
        unsigned_value: u64,
        bytes: &'a [u8],
    }

    struct NullableBytes {
        present: bool,
        value: Vec<u8>,
    }

    struct NullableInteger {
        present: bool,
        value: i64,
    }

    struct PartitionOwner {
        table: u64,
        truncate_version: i64,
        level: i64,
        template_flags: i64,
    }

    struct CatalogReloadSelection {
        read: bool,
        read_layouts: bool,
        owners: Vec<u64>,
        partitions: Vec<PartitionOwner>,
    }

    struct CatalogPartition {
        id: i64,
        version: i64,
        index: i64,
        name: Vec<u8>,
        range_bound: NullableBytes,
        list_values: NullableBytes,
        tablet_id: i64,
        kind: i64,
    }

    struct CatalogParentPartition {
        partition: CatalogPartition,
        declared_children: i64,
        children: Vec<CatalogPartition>,
    }

    struct CatalogTopology {
        table: u64,
        parents: Vec<CatalogParentPartition>,
        template_children: Vec<CatalogPartition>,
    }

    struct ForeignKeyColumnRecord {
        child: u64,
        parent: u64,
    }

    struct ForeignKeyRecord {
        id: u64,
        child: u64,
        parent: u64,
        name: Vec<u8>,
        update_action: i64,
        delete_action: i64,
        rely: bool,
        enabled: bool,
        validation: i64,
        reference_kind: i64,
        reference_id: u64,
        mock_parent: bool,
        name_origin: i64,
        columns: Vec<ForeignKeyColumnRecord>,
    }

    struct CatalogObjectRecord {
        layouts: Vec<TableLayoutRecord>,
        tombstone_columns: Vec<ColumnLayoutRecord>,
        topologies: Vec<CatalogTopology>,
        foreign_keys: Vec<ForeignKeyRecord>,
        constraints: Vec<ConstraintRecord>,
        triggers: Vec<u64>,
    }

    struct ConstraintOwnerRecord {
        table: u64,
        rows: Vec<ConstraintRecord>,
    }

    struct CatalogBatchRecord {
        layouts: Vec<TableLayoutRecord>,
        topologies: Vec<CatalogTopology>,
        constraints: Vec<ConstraintOwnerRecord>,
    }

    enum SchemaHistoryObject {
        Table,
        Database,
    }

    struct SchemaVersionHistory {
        versions: Vec<i64>,
        newest_deleted: bool,
        minimum: i64,
    }

    struct TableVersionRecord {
        table: u64,
        version: i64,
        deleted: bool,
    }

    struct AuxiliaryTableRecord {
        table: u64,
        kind: i64,
        index_type: i64,
    }

    struct ColumnLayoutRecord {
        table_id: u64,
        column_id: u64,
        schema_version: i64,
        rowkey_position: i64,
        index_position: i64,
        partition_key_position: i64,
        data_type: i64,
        data_length: NullableInteger,
        data_precision: i64,
        data_scale: NullableInteger,
        zero_fill: i64,
        nullable: i64,
        autoincrement: i64,
        is_hidden: i64,
        on_update_current_timestamp: i64,
        collation_type: i64,
        order_in_rowkey: i64,
        column_name: Vec<u8>,
        comment: Vec<u8>,
        column_flags: i64,
        prev_column_id: u64,
        srs_id: u64,
        udt_set_id: i64,
        sub_data_type: i64,
        skip_index_attr: u64,
        lob_chunk_size: i64,
        orig_default_value: NullableBytes,
        cur_default_value: NullableBytes,
        orig_default_value_v2: NullableBytes,
        cur_default_value_v2: NullableBytes,
        extended_type_info: NullableBytes,
        local_session_vars: NullableBytes,
    }

    struct TableLayoutRecord {
        table_id: u64,
        schema_version: i64,
        database_id: u64,
        table_type: i64,
        index_type: i64,
        index_using_type: i64,
        load_type: i64,
        def_type: i64,
        rowkey_column_num: i64,
        index_column_num: i64,
        autoinc_column_id: u64,
        auto_increment: u64,
        read_only: bool,
        rowkey_split_pos: i64,
        max_used_column_id: i64,
        part_level: i64,
        block_size: i64,
        progressive_merge_num: i64,
        table_name: Vec<u8>,
        compress_func_name: Vec<u8>,
        collation_type: i64,
        data_table_id: u64,
        index_status: i64,
        partition_status: i64,
        partition_schema_version: i64,
        comment: Vec<u8>,
        parser_name: Vec<u8>,
        parser_properties: Vec<u8>,
        tablet_size: i64,
        pctfree: i64,
        view_definition: Vec<u8>,
        view_check_option: i64,
        view_is_updatable: bool,
        index_attributes_set: u64,
        session_id: u64,
        pk_comment: Vec<u8>,
        row_store_type: Vec<u8>,
        store_format: Vec<u8>,
        progressive_merge_round: i64,
        table_mode: i64,
        part_func_type: i64,
        part_num: i64,
        part_func_expr: Vec<u8>,
        sub_part_func_type: i64,
        sub_part_num: i64,
        sub_part_func_expr: Vec<u8>,
        sub_part_template_flags: i64,
        dop: i64,
        character_set_client: i64,
        collation_connection: i64,
        association_table_id: u64,
        define_user_id: u64,
        max_dependency_version: i64,
        tablet_id: u64,
        table_flags: u64,
        object_status: i64,
        truncate_version: i64,
        name_generated_type: i64,
        lob_inrow_threshold: i64,
        auto_increment_cache_size: i64,
        micro_index_clustered: bool,
        index_params: Vec<u8>,
        semistruct_encoding_type: i64,
        columns: Vec<ColumnLayoutRecord>,
    }

    struct IndexShape {
        table: u64,
        ordinary_local: bool,
        columns: Vec<u64>,
    }

    struct WriteProjection {
        table: u64,
        slots: Vec<usize>,
    }

    struct CatalogLayout {
        table: u64,
        version: i64,
    }

    struct JournalEntry<'a> {
        version: i64,
        kind: i64,
        user: i64,
        database: i64,
        database_name: &'a [u8],
        column: i64,
        table: i64,
        table_name: &'a [u8],
        sql: &'a [u8],
    }

    struct WriteField<'a> {
        name: &'a str,
        kind: CellKind,
        integer: i64,
        unsigned_value: u64,
        bytes: &'a [u8],
    }

    struct StartupVariableValue {
        name: String,
        value: Vec<u8>,
    }

    struct RuntimeVariableInputs {
        collation: i64,
        min_cpu: i64,
        workers_per_cpu: i64,
        defaults: Vec<StartupVariableValue>,
        overrides: Vec<StartupVariableValue>,
    }

    struct BootstrapVariableRow {
        name: String,
        data_type: i64,
        value: Vec<u8>,
        min_val: String,
        max_val: String,
        info: String,
        flags: i64,
    }

    enum BuiltinObjectKind {
        Table,
        View,
        LocalIndex,
        GlobalIndex,
    }

    struct BuiltinDefinition {
        id: u64,
        version: i64,
        database: u64,
        virtual_index_base: u64,
        kind: BuiltinObjectKind,
        core: bool,
        system: bool,
    }

    struct BootstrapRowGroup {
        table: u64,
        sources: Vec<u64>,
    }

    struct BuiltinValue {
        kind: CellKind,
        integer: i64,
        unsigned_value: u64,
        bytes: Vec<u8>,
    }

    struct BuiltinHistoryField {
        name: String,
        value: BuiltinValue,
    }

    struct BuiltinColumnDefaultFacts {
        table: u64,
        column: u64,
        original: BuiltinValue,
        current: BuiltinValue,
    }

    struct BuiltinColumnDefaults {
        table: u64,
        column: u64,
        original: NullableBytes,
        current: NullableBytes,
    }

    struct CoreHistoryCell<'a> {
        table: &'a str,
        row: i64,
        column: String,
        value: NullableBytes,
    }

    struct OutlineRecord {
        id: u64,
        version: i64,
        database: u64,
        name: Vec<u8>,
        signature: Vec<u8>,
        sql_id: Vec<u8>,
        format_sql_id: Vec<u8>,
        formatted: bool,
    }

    struct RoutineRecord {
        id: u64,
        version: i64,
        database: u64,
        name: Vec<u8>,
        package: u64,
        overload: u64,
        kind: i64,
        privilege_user: Vec<u8>,
    }

    struct PackageRecord {
        id: u64,
        version: i64,
        database: u64,
        name: Vec<u8>,
        kind: i64,
    }

    struct TriggerRecord {
        id: u64,
        version: i64,
        database: u64,
        name: Vec<u8>,
    }

    struct MockForeignKeyParentRecord {
        id: u64,
        version: i64,
        database: u64,
        name: Vec<u8>,
    }

    struct MockParentWrite<'a> {
        id: u64,
        database: u64,
        name: &'a [u8],
        version: i64,
        create: bool,
    }

    struct TabletMapping {
        tablet: u64,
        table: u64,
    }

    struct MockParentColumnRecord {
        id: u64,
        name: Vec<u8>,
    }

    struct MockParentCatalogRecord {
        definition: MockForeignKeyParentRecord,
        columns: Vec<MockParentColumnRecord>,
        foreign_keys: Vec<ForeignKeyRecord>,
    }

    struct AiModelRecord {
        id: u64,
        version: i64,
        kind: i64,
        name: Vec<u8>,
        model_name: Vec<u8>,
    }

    struct UserRecord {
        id: u64,
        version: i64,
        name: Vec<u8>,
        host: Vec<u8>,
        kind: u64,
    }

    struct GrantKey<'a> {
        user: u64,
        database: &'a [u8],
        table: &'a [u8],
    }

    struct GrantRecord {
        user: u64,
        database: Vec<u8>,
        table: Vec<u8>,
        version: i64,
        privileges: i64,
    }

    struct ColumnGrantRecord {
        id: u64,
        version: i64,
        user: u64,
        database: Vec<u8>,
        table: Vec<u8>,
        column: Vec<u8>,
        privileges: i64,
    }

    struct NamedGrantKey<'a> {
        user: u64,
        kind: i64,
        database: &'a [u8],
        name: &'a [u8],
    }

    struct NamedGrantRecord {
        version: i64,
        user: u64,
        kind: i64,
        database: Vec<u8>,
        name: Vec<u8>,
        privileges: i64,
    }

    struct SystemGrantRecord {
        grantee: u64,
        version: i64,
        masks: [i64; 3],
    }

    struct ObjectGrantKey {
        object: u64,
        kind: u64,
        column: u64,
        grantor: u64,
        grantee: u64,
    }

    struct ObjectGrantRecord {
        key: ObjectGrantKey,
        version: i64,
        mask: i64,
    }

    struct TableRelationName {
        table: u64,
        id: u64,
        name: Vec<u8>,
        foreign_key: bool,
    }

    struct ConstraintRecord {
        id: u64,
        version: i64,
        name: Vec<u8>,
        expression: Vec<u8>,
        kind: i64,
        rely: bool,
        enabled: bool,
        validation: i64,
        name_origin: i64,
        columns: Vec<u64>,
    }

    struct DatabaseRecord {
        id: u64,
        version: i64,
        name: Vec<u8>,
    }

    struct TablePartition {
        function: i64,
        count: i64,
        expression: Vec<u8>,
    }

    struct SimpleTableRecord {
        id: u64,
        version: i64,
        name: Vec<u8>,
        database: u64,
        data_table: u64,
        table_type: i64,
        table_mode: i32,
        index_type: i64,
        index_status: i64,
        partition_level: i64,
        partition_status: i64,
        partition_version: i64,
        partition: TablePartition,
        subpartition: TablePartition,
        subpartition_template: i64,
        session: u64,
        association: u64,
        dependency_version: i64,
        tablet: u64,
        object_status: i64,
        truncate_version: i64,
    }

    struct TimeZoneTransition<'a> {
        zone: usize,
        name: &'a [u8],
        timed: bool,
        at: i64,
        kind: i32,
        offset: i32,
        is_dst: bool,
        abbreviation: &'a [u8],
    }

    struct DdlTaskRecord<'a> {
        created: i64,
        id: i64,
        parent: i64,
        object: u64,
        schema_version: u64,
        target: u64,
        kind: i64,
        trace: &'a [u8],
        status: i64,
        snapshot: u64,
        version: i64,
        ret_code: i64,
        execution: i64,
        message: &'a [u8],
        statement: &'a [u8],
    }

    struct VectorTaskRecord<'a> {
        table_id: i64,
        tablet_id: i64,
        task_id: i64,
        task_type: i64,
        trigger_type: i64,
        status: i64,
        target_scn: i64,
        ret_code: i64,
        trace: &'a [u8],
    }

    struct ObjectLockOwner {
        kind: i64,
        id: i64,
    }

    struct ObjectLockKey {
        task: i64,
        kind: i64,
        id: i64,
        mode: i64,
    }

    #[derive(PartialEq, Eq)]
    #[repr(u8)]
    enum JournalReplayKind {
        Ignored,
        Table,
        Database,
        User,
        DatabasePrivilege,
        TablePrivilege,
        Outline,
        Routine,
        Package,
        SystemVariable,
        Trigger,
        SystemPrivilege,
        ObjectPrivilege,
        MockForeignKeyParent,
        RoutinePrivilege,
        ColumnPrivilege,
        AiModel,
        MySqlObjectPrivilege,
    }

    struct TableReplayKey {
        id: u64,
        version: i64,
    }

    #[repr(u8)]
    enum TableKeyMutation {
        EraseFetch,
        Fetch,
        Remove,
    }

    #[derive(PartialEq, Eq)]
    #[repr(u8)]
    enum VectorIndexFamily {
        Hnsw,
        Ivf,
        Spiv,
    }

    struct VectorBaseColumn<'a> {
        id: u64,
        rowkey: bool,
        partition_key: bool,
        dependencies: &'a [u64],
    }

    struct VectorIndexColumn {
        id: u64,
        vector_source: bool,
    }

    struct VectorBaseProjection {
        columns: Vec<u64>,
        extra_count: usize,
    }

    #[derive(PartialEq, Eq)]
    #[repr(u8)]
    enum VectorAuxLayout {
        Full,
        Delta,
        Bitmap,
        RowkeyVid,
        VidRowkey,
        Snapshot,
        Embedded,
    }

    #[derive(Default)]
    struct VectorAuxColumn {
        id: u64,
        vid: bool,
        hidden_pk: bool,
        operation: bool,
        vector: bool,
        chunk: bool,
        scn: bool,
        snapshot_key: bool,
        snapshot_data: bool,
    }

    struct ChangeStreamCatalogState {
        ready_version: i64,
        error: i32,
        idle: bool,
    }

    #[derive(Copy, Clone, Default)]
    struct StreamReadinessSnapshot {
        ready_version: i64,
        drained_version: i64,
        has_async: bool,
        error: i32,
    }

    unsafe extern "C++" {
        include!("rust/catalog/table-access/include/ddl_task.h");
        type DdlTaskSink;
        fn consume(self: &DdlTaskSink, record: &DdlTaskRecord) -> i32;
        type DdlTaskAction;
        fn recover(self: &DdlTaskAction) -> i32;
        type DdlRecoveryTarget;
        fn write_enabled(self: &DdlRecoveryTarget) -> bool;
        fn published_version(self: &DdlRecoveryTarget, version: &mut i64) -> i32;
        fn validate(self: &DdlRecoveryTarget, record: &DdlTaskRecord) -> i32;
        fn dispatch(self: &DdlRecoveryTarget, record: &DdlTaskRecord) -> i32;

        include!("rust/catalog/table-access/include/vector_task.h");
        type VectorTaskSink;
        fn consume(self: &VectorTaskSink, record: &VectorTaskRecord) -> i32;

        include!("rust/catalog/table-access/include/timezone.h");
        type TimeZoneSink;
        fn consume(self: &TimeZoneSink, record: &TimeZoneTransition) -> i32;

        include!("rust/catalog/table-access/include/engine.h");
        include!("rust/catalog/table-access/include/catalog_bootstrap.h");
        type CatalogBootstrap;
        type SchemaStatusStorage;
        type PreloadedCatalog;
        fn table_layout(self: &PreloadedCatalog, id: u64, partition: &mut PartitionOwner, partitioned: &mut bool) -> bool;
        fn decode_vector_storage_mode(family: VectorIndexFamily, parameters: &[u8], asynchronous: &mut bool) -> i32;
        type ChangeStreamCatalog;
        fn runtime_version(self: &ChangeStreamCatalog, version: &mut i64) -> i32;
        fn current_state(self: &ChangeStreamCatalog, state: &mut ChangeStreamCatalogState) -> i32;
        fn publish_error(self: Pin<&mut ChangeStreamCatalog>, status: i32);
        fn drain_idle(self: Pin<&mut ChangeStreamCatalog>, version: i64) -> i32;
        fn prepare_active(self: Pin<&mut ChangeStreamCatalog>, version: i64) -> i32;
        fn activate(self: Pin<&mut ChangeStreamCatalog>, version: i64);
        fn publish_active(self: Pin<&mut ChangeStreamCatalog>, version: i64);
        type JournalReplayStorage;
        fn len(self: &JournalReplayStorage) -> usize;
        fn operation_code(self: &JournalReplayStorage, index: usize) -> i64;
        fn prepare_keys(self: Pin<&mut JournalReplayStorage>) -> i32;
        fn collect_key(self: Pin<&mut JournalReplayStorage>, index: usize, kind: JournalReplayKind, reverse: bool) -> i32;
        fn collect_non_system_tables(self: Pin<&mut JournalReplayStorage>) -> i32;
        fn replay_table_key(self: &JournalReplayStorage, index: usize) -> TableReplayKey;
        fn cached_table_exists(self: &JournalReplayStorage, table_id: u64, exists: &mut bool) -> i32;
        fn mutate_table_key(self: Pin<&mut JournalReplayStorage>, key: &TableReplayKey, action: TableKeyMutation, replace: bool) -> i32;
        type CatalogDeltaStorage;
        fn available(self: &CatalogDeltaStorage) -> bool;
        fn load_runtime_variables(self: Pin<&mut CatalogDeltaStorage>) -> i32;
        fn fetch_definitions(self: Pin<&mut CatalogDeltaStorage>) -> i32;
        fn apply_definitions(self: Pin<&mut CatalogDeltaStorage>) -> i32;
        fn apply_full_table_definitions(self: Pin<&mut CatalogDeltaStorage>) -> i32;
        fn verify_cache(self: Pin<&mut CatalogDeltaStorage>) -> i32;
        type CatalogRefreshStorage;
        fn needs_full_rebuild(self: &CatalogRefreshStorage) -> bool;
        fn read_target_version(self: &CatalogRefreshStorage, version: &mut i64) -> i32;
        fn refreshed_version(self: &CatalogRefreshStorage) -> i64;
        fn apply_full(self: Pin<&mut CatalogRefreshStorage>) -> i32;
        fn begin_incremental(self: &CatalogRefreshStorage, state: &mut CatalogIncrementalState) -> i32;
        fn check_refresh_running(self: &CatalogRefreshStorage) -> i32;
        fn refresh_clock_micros(self: &CatalogRefreshStorage) -> i64;
        fn read_catalog_versions(self: &CatalogRefreshStorage, core: &mut i64, system: &mut i64) -> i32;
        fn read_core_version(self: &CatalogRefreshStorage, core: &mut i64) -> i32;
        fn read_system_changes(self: &CatalogRefreshStorage, from: i64, through: i64, changed: &mut bool) -> i32;
        fn apply_core_version(self: Pin<&mut CatalogRefreshStorage>, version: i64) -> i32;
        fn apply_system_version(self: Pin<&mut CatalogRefreshStorage>, version: i64) -> i32;
        fn apply_catalog_delta(self: Pin<&mut CatalogRefreshStorage>, from: i64, through: i64) -> i32;
        fn read_cache_version(self: &CatalogRefreshStorage, version: &mut i64) -> i32;
        fn restore_cache_version(self: Pin<&mut CatalogRefreshStorage>, version: i64);
        fn record_incremental_success(self: Pin<&mut CatalogRefreshStorage>, started_at: i64);
        fn publish_version(self: Pin<&mut CatalogRefreshStorage>, version: i64) -> i32;
        fn with_schema_status_storage(work: fn(Pin<&mut SchemaStatusStorage>) -> i32) -> i32;
        fn read(self: &SchemaStatusStorage, row: &mut StoredSchemaStatus) -> i32;
        fn write(self: Pin<&mut SchemaStatusStorage>, status: &SchemaStatusValues) -> i32;
        fn current(self: &SchemaStatusStorage) -> SchemaStatusValues;
        fn publish(self: Pin<&mut SchemaStatusStorage>, status: &SchemaStatusValues);
        fn read_catalog_version(self: Pin<&mut CatalogBootstrap>, version: &mut i64) -> i32;
        fn create_core_tablets(self: Pin<&mut CatalogBootstrap>) -> i32;
        fn enter_catalog_bootstrap(self: Pin<&mut CatalogBootstrap>) -> i32;
        fn seed_global_catalog(self: Pin<&mut CatalogBootstrap>) -> i32;
        fn build_system_definitions(
            self: Pin<&mut CatalogBootstrap>,
            definitions: &mut Vec<BuiltinDefinition>,
        ) -> i32;
        fn apply_system_definition_versions(
            self: Pin<&mut CatalogBootstrap>,
            definitions: &[BuiltinDefinition],
        ) -> i32;
        fn publish_system_definitions(self: Pin<&mut CatalogBootstrap>) -> i32;
        fn start_system_tablets(self: Pin<&mut CatalogBootstrap>) -> i32;
        fn system_column_default_facts(
            self: &CatalogBootstrap,
            defaults: &mut Vec<BuiltinColumnDefaultFacts>,
        ) -> i32;
        fn system_catalog_rows(
            self: Pin<&mut CatalogBootstrap>,
            defaults: &[BuiltinColumnDefaults],
            groups: &mut Vec<BootstrapRowGroup>,
        ) -> i32;
        fn check_bootstrap_catalog_batch() -> i32;
        fn system_definition_fields(
            self: &CatalogBootstrap,
            table: u64,
            position: i64,
            fields: &mut Vec<BuiltinHistoryField>,
        ) -> i32;
        fn write_core_history_cells(cells: &[CoreHistoryCell<'_>], rows_per_statement: i64) -> i32;
        fn write_system_catalog_rows(
            self: &CatalogBootstrap,
            source: u64,
            destination: u64,
            selection: &[i64],
            supplemental: &[WriteField<'_>],
            rows_per_statement: i64,
        ) -> i32;
        fn join_system_tablets(self: Pin<&mut CatalogBootstrap>) -> i32;
        fn seed_runtime_catalog(self: Pin<&mut CatalogBootstrap>, variables: &[BootstrapVariableRow]) -> i32;
        fn refresh_system_catalog_once(self: Pin<&mut CatalogBootstrap>) -> i32;
        type RuntimeCatalogStorage;
        fn next_revision(self: &RuntimeCatalogStorage, version: &mut i64) -> i32;
        fn seed_freeze(self: &RuntimeCatalogStorage, statement: Pin<&mut EngineStatement>) -> i32;
        fn seed_merge(self: &RuntimeCatalogStorage) -> i32;
        type IndexProbe;
        unsafe fn read_index_cell<'a>(
            self: &'a IndexProbe, position: i64, slot: i64, result: &mut PhysicalIndexCell<'a>,
        ) -> i32;
        type TransactionSlot;
        fn install_transaction(
            slot: Pin<&mut TransactionSlot>,
            owner: Box<WriteTransaction>,
        ) -> i32;
        fn first_mapped_tablet_id() -> u64;
        type EngineStatement;
        fn erase_catalog_prefix(self: Pin<&mut EngineStatement>, layouts: &[CatalogLayout], prefix: i64) -> i32;
        fn register_catalog_change(self: Pin<&mut EngineStatement>, version: i64) -> i32;
        type CatalogRowBatch;
        fn insert_catalog_rows(
            self: Pin<&mut EngineStatement>,
            batch: &CatalogRowBatch,
            targets: &[WriteProjection],
        ) -> i32;
        fn insert_catalog_fields(
            self: Pin<&mut EngineStatement>,
            layouts: &[CatalogLayout],
            fields: &[WriteField<'_>],
        ) -> i32;
        type EngineCell;
        type TimestampSource;
        type StatementHandle = transactions::StatementHandle;
        fn storage_statement(handle: Pin<&mut StatementHandle>) -> Pin<&mut EngineStatement>;
        fn deadline_micros(self: &EngineStatement) -> i64;
        fn create_savepoint(self: Pin<&mut EngineStatement>) -> i32;
        fn finish_savepoint(self: Pin<&mut EngineStatement>, rollback: bool) -> i32;
        fn renew_snapshot_for_retry(self: Pin<&mut EngineStatement>, renewed: &mut bool) -> i32;
        fn lock_unique_cell(
            self: Pin<&mut EngineStatement>,
            table: &str,
            column: &str,
            code: &mut i32,
        ) -> UniquePtr<EngineCell>;
        fn find_cell(
            self: Pin<&mut EngineStatement>,
            table: &str,
            row_id: i64,
            column: &str,
            code: &mut i32,
        ) -> UniquePtr<EngineCell>;
        fn lock_cell(
            self: Pin<&mut EngineStatement>,
            table: &str,
            row_id: i64,
            column: &str,
            code: &mut i32,
        ) -> UniquePtr<EngineCell>;
        fn visit_rows(
            statement: &EngineStatement,
            table_id: u64,
            fields: &[ColumnName],
            key: &ReadKey,
            visitor: &mut RowVisitor,
        ) -> i32;
        fn insert_tuple(
            self: Pin<&mut EngineStatement>,
            table: u64,
            version: i64,
            fields: &[WriteField],
        ) -> i32;
        fn delete_tuple(
            self: Pin<&mut EngineStatement>,
            table: u64,
            version: i64,
            fields: &[WriteField],
        ) -> i32;
        fn unlock_catalog_object(
            self: Pin<&mut EngineStatement>,
            owner: &ObjectLockOwner,
            key: &ObjectLockKey,
        ) -> i32;
        fn update_tuple(
            self: Pin<&mut EngineStatement>,
            table_id: u64,
            version: i64,
            before: &[WriteField],
            after: &[WriteField],
            changed: &[ColumnName],
        ) -> i32;
        fn lock_integer_keys(
            self: Pin<&mut EngineStatement>,
            table_id: u64,
            schema_version: i64,
            width: usize,
            keys: &[i64],
        ) -> i32;
        fn present(self: &EngineCell) -> bool;
        fn value_is_null(self: &EngineCell) -> bool;
        fn value_bytes(self: &EngineCell) -> &[u8];
        fn lock_for_update(self: Pin<&mut EngineCell>) -> i32;
        fn replace_bytes(self: Pin<&mut EngineCell>, value: &[u8]) -> i32;
        fn next_timestamp(self: Pin<&mut TimestampSource>, value: &mut u64) -> i32;
        fn lock_runtime_ddl(self: Pin<&mut EngineStatement>, timeout_us: i64) -> i32;
        fn read_freeze_bounds(latest_frozen: &mut u64, latest_pin: &mut u64) -> i32;
        fn read_freeze_schema_version(scn: u64, version: &mut i64) -> i32;
    }
    extern "Rust" {
        fn catalog_role_active() -> bool;
        fn set_catalog_role_active(active: bool);
        type CatalogRevisionClock;
        fn new_catalog_revision_clock(initial: i64) -> Box<CatalogRevisionClock>;
        fn latest(self: &CatalogRevisionClock) -> i64;
        fn allocate(self: &CatalogRevisionClock, refreshed: i64, published: i64, output: &mut i64) -> i32;
        type PublicationEpoch;
        fn new_publication_epoch() -> Box<PublicationEpoch>;
        fn open(self: &PublicationEpoch) -> i32;
        fn close(self: &PublicationEpoch);
        fn is_open(self: &PublicationEpoch) -> bool;
        fn current(self: &PublicationEpoch) -> i64;
        fn advance(self: &PublicationEpoch);
        fn wait_after(self: &PublicationEpoch, observed: &mut i64, timeout_ms: u64) -> i32;
        type StreamReadiness;
        fn new_stream_readiness() -> Box<StreamReadiness>;
        fn open(self: &StreamReadiness) -> i32;
        fn close(self: &StreamReadiness);
        fn snapshot(self: &StreamReadiness, output: &mut StreamReadinessSnapshot) -> i32;
        fn publish_ready(self: &StreamReadiness, version: i64, has_async: bool, advance_drained: bool);
        fn publish_error(self: &StreamReadiness, error: i32);
        fn reset(self: &StreamReadiness);
        fn wake(self: &StreamReadiness);
        fn wait_once(self: &StreamReadiness, version: i64, deadline_us: i64,
                     output: &mut StreamReadinessSnapshot, ready: &mut bool) -> i32;
        fn resolve_catalog_baseline(cached: i64, resolved: &mut i64) -> i32;
        fn refresh_runtime_catalog(storage: Pin<&mut CatalogRefreshStorage>) -> i32;
        fn read_async_vector_presence(version: i64, present: &mut bool) -> i32;
        type VectorIndexInventory;
        fn new_vector_index_inventory() -> Box<VectorIndexInventory>;
        fn vector_base_projection(
            index_type: i64, base: &[VectorBaseColumn], index: &[VectorIndexColumn],
            rowkey: &[u64], need_vid: bool, extra_info: bool, out: &mut VectorBaseProjection,
        ) -> i32;
        fn vector_aux_projection(
            layout: VectorAuxLayout, columns: &[VectorAuxColumn], rowkey: &[u64],
            need_all: bool, need_vid: bool, row_scn: u64, out: &mut Vec<u64>,
        ) -> i32;
        fn refresh_at(self: &mut VectorIndexInventory, version: i64) -> i32;
        fn ids(self: &VectorIndexInventory) -> &[u64];
        fn has_ivf(self: &VectorIndexInventory) -> bool;
        fn refresh_change_stream_catalog(storage: Pin<&mut ChangeStreamCatalog>, iter_ready: &mut bool) -> i32;
        fn collect_catalog_replay_keys(storage: Pin<&mut JournalReplayStorage>, reverse: bool) -> i32;
        fn apply_catalog_replay_keys(storage: Pin<&mut CatalogDeltaStorage>) -> i32;
        fn provisional_system_variables(
            inputs: &RuntimeVariableInputs, rows: &mut Vec<BootstrapVariableRow>,
        ) -> i32;
        fn bootstrap_system_catalog(
            storage: Pin<&mut CatalogBootstrap>, initial_version: i64, timeout_us: i64,
            variables: &RuntimeVariableInputs,
        ) -> i32;
        fn compare_index_cells(left: &[PhysicalIndexCell], right: &[PhysicalIndexCell], cmp: &mut i32) -> i32;
        fn seek_index_position(
            probe: &IndexProbe, key: &[PhysicalIndexCell], start: i64, end: i64, upper: bool, position: &mut i64,
        ) -> i32;
        fn seek_index_page(
            probe: &IndexProbe, keys: &PhysicalIndexBounds<'_>, count: i64, begin: &mut i64, last: &mut i64,
        ) -> i32;
        type TabletMappings;
        fn new_tablet_mappings() -> Box<TabletMappings>;
        fn lookup_table(self: &mut TabletMappings, tablet: u64, table: &mut u64) -> i32;
        type WriteTransaction;
        fn start_write_transaction(slot: Pin<&mut TransactionSlot>, deadline: i64) -> i32;
        fn plugin_statement(self: &mut WriteTransaction, code: &mut i32) -> *mut EngineStatement;
        fn publish_batch_progress(self: &mut WriteTransaction, commit_version: i64) -> i32;
        fn finish_write_transaction(owner: Box<WriteTransaction>, commit: bool) -> i32;
        type RowVisitor<'a>;
        fn accept(self: &mut RowVisitor, cells: &[ReadCell], done: &mut bool) -> i32;
        fn vector_task_memory_allows(
            available: bool, held_bytes: i64, estimated_bytes: i64, limit_bytes: i64,
        ) -> bool;
        fn resume_vector_tasks(global: bool, startup: bool, sink: &VectorTaskSink) -> i32;
        fn insert_vector_tasks(rows: &[VectorTaskRecord]) -> i32;
        fn update_vector_task_outcome(
            table_id: i64,
            tablet_id: i64,
            task_id: i64,
            status: i64,
            target_scn: i64,
            ret_code: i64,
        ) -> i32;
        fn visit_ddl_recovery_tasks(sink: &DdlTaskSink) -> i32;
        fn recover_ddl_tasks(target: &DdlRecoveryTarget) -> i32;
        fn with_ddl_recovery_lock(task_id: i64, action: &DdlTaskAction) -> i32;
        fn find_vector_task_history(task_id: i64, sink: &VectorTaskSink, found: &mut bool) -> i32;
        fn archive_vector_task_batch(moved: &mut usize) -> i32;
        fn expire_vector_task_history(now_micros: i64) -> i32;
        fn maintain_object_locks(now_micros: i64, first_kind: i64, second_kind: i64) -> i32;
        fn load_timezone_transitions(loaded: i64, sink: &TimeZoneSink, version: &mut i64) -> i32;
        fn request_timezone_refresh();
        fn read_grants(
            table_level: bool,
            version: i64,
            keys: &[GrantKey<'_>],
            rows: &mut Vec<GrantRecord>,
        ) -> i32;
        fn read_column_grants(version: i64, ids: &[u64], rows: &mut Vec<ColumnGrantRecord>) -> i32;
        fn read_named_grants(
            routine: bool,
            version: i64,
            keys: &[NamedGrantKey<'_>],
            rows: &mut Vec<NamedGrantRecord>,
        ) -> i32;
        fn read_system_grants(
            max_privilege: u64,
            version: i64,
            keys: &[u64],
            rows: &mut Vec<SystemGrantRecord>,
        ) -> i32;
        fn read_object_grants(
            max_privilege: u64,
            version: i64,
            keys: &[ObjectGrantKey],
            rows: &mut Vec<ObjectGrantRecord>,
        ) -> i32;
        fn read_table_relations(
            tables: &[u64],
            version: i64,
            rows: &mut Vec<TableRelationName>,
        ) -> i32;
        fn read_trigger_ids(owner: u64, version: i64, ids: &mut Vec<u64>) -> i32;
        fn read_user_history(version: i64, ids: &[u64], rows: &mut Vec<UserRecord>) -> i32;
        fn read_outline_history(version: i64, ids: &[u64], rows: &mut Vec<OutlineRecord>) -> i32;
        fn read_routine_history(version: i64, ids: &[u64], rows: &mut Vec<RoutineRecord>) -> i32;
        fn read_package_history(version: i64, ids: &[u64], rows: &mut Vec<PackageRecord>) -> i32;
        fn read_trigger_history(version: i64, ids: &[u64], rows: &mut Vec<TriggerRecord>) -> i32;
        fn read_mock_fk_parent_table_history(
            version: i64,
            ids: &[u64],
            rows: &mut Vec<MockForeignKeyParentRecord>,
        ) -> i32;
        fn read_ai_model_history(version: i64, ids: &[u64], rows: &mut Vec<AiModelRecord>) -> i32;
        fn read_database_history(version: i64, ids: &[u64], rows: &mut Vec<DatabaseRecord>) -> i32;
        fn table_history_timeout(
            deadline: i64,
            interval: i64,
            count: &mut i64,
            timeout: &mut i64,
        ) -> i32;
        fn read_simple_table_history(
            deadline: i64,
            version: i64,
            ids: &[u64],
            rows: &mut Vec<SimpleTableRecord>,
        ) -> i32;
        fn read_committed_auxiliary_tables(
            deadline: i64,
            table: u64,
            cutoff: i64,
            records: &mut Vec<AuxiliaryTableRecord>,
        ) -> i32;
        fn read_committed_catalog_batch(
            deadline: i64,
            version: i64,
            ids: &[u64],
            relation_owners: &[u64],
            preloaded_partitions: &[PartitionOwner],
            result: &mut CatalogBatchRecord,
        ) -> i32;
        fn select_catalog_reload(
            ids: &[u64], bootstrap: bool, layouts: &PreloadedCatalog, selection: &mut CatalogReloadSelection,
        ) -> i32;
        fn read_committed_partition_topologies(
            deadline: i64,
            cutoff: i64,
            owners: &[PartitionOwner],
            records: &mut Vec<CatalogTopology>,
        ) -> i32;
        fn read_committed_object_catalog(
            deadline: i64,
            id: u64,
            cutoff: i64,
            dependency_table: bool,
            result: &mut CatalogObjectRecord,
        ) -> i32;
        fn read_committed_ddl_object(
            deadline: i64,
            id: u64,
            dependency_table: bool,
            include_constraints: bool,
            result: &mut CatalogObjectRecord,
        ) -> i32;
        fn read_ddl_object_in(
            engine: &EngineStatement,
            id: u64,
            dependency_table: bool,
            include_constraints: bool,
            result: &mut CatalogObjectRecord,
        ) -> i32;
        fn read_committed_mock_parent_catalogs(
            deadline: i64,
            cutoff: i64,
            ids: &[u64],
            result: &mut Vec<MockParentCatalogRecord>,
        ) -> i32;
        fn read_mock_parent_catalogs_in(
            engine: &EngineStatement,
            cutoff: i64,
            ids: &[u64],
            result: &mut Vec<MockParentCatalogRecord>,
        ) -> i32;
        fn read_schema_version_history(
            deadline: i64,
            object: SchemaHistoryObject,
            id: u64,
            cutoff: i64,
            limit: usize,
            result: &mut SchemaVersionHistory,
        ) -> i32;
        fn read_original_table_version(deadline: i64, id: u64, version: &mut i64) -> i32;
        fn read_latest_table_versions(
            deadline: i64,
            tables: &[u64],
            versions: &mut Vec<TableVersionRecord>,
        ) -> i32;
        fn load_catalog_rows(
            batch: &CatalogRowBatch,
            table: u64,
            columns: &[u64],
            indexes: &[IndexShape],
        ) -> i32;
        fn load_catalog_rows_in(
            engine: Pin<&mut EngineStatement>,
            batch: &CatalogRowBatch,
            table: u64,
            columns: &[u64],
            indexes: &[IndexShape],
        ) -> i32;
        fn append_initial_operations(
            data_version: i64,
            index_version: i64,
            rows: &[JournalEntry],
            rows_per_statement: usize,
        ) -> i32;
        fn append_runtime_operation(
            engine: Pin<&mut EngineStatement>,
            data_version: i64,
            index_version: i64,
            row: &JournalEntry,
        ) -> i32;
        fn initial_database_revision_count() -> usize;
        fn seed_initial_databases(
            engine: Pin<&mut EngineStatement>,
            collation: i64,
            revisions: &[i64],
        ) -> i32;
        fn seed_initial_administrator(engine: Pin<&mut EngineStatement>, revision: i64) -> i32;
        fn seed_initial_id_counters(engine: Pin<&mut EngineStatement>) -> i32;
        fn seed_optimizer_preferences(engine: Pin<&mut EngineStatement>) -> i32;
        fn seed_spatial_reference(engine: Pin<&mut EngineStatement>) -> i32;
        fn seed_catalog_variables(
            engine: Pin<&mut EngineStatement>,
            revision: i64,
            rows: &[BootstrapVariableRow],
        ) -> i32;
        fn seed_runtime_catalog_in(
            engine: Pin<&mut EngineStatement>,
            storage: &RuntimeCatalogStorage,
            collation: i64,
            rows: &[BootstrapVariableRow],
            initial_revision: &mut i64,
        ) -> i32;
        fn append_committed_ddl_operations(deadline: i64, rows: &[JournalEntry]) -> i32;
        fn append_ddl_operations_in(
            engine: Pin<&mut EngineStatement>,
            rows: &[JournalEntry],
        ) -> i32;
        fn write_committed_mock_parent(
            deadline: i64,
            parent: &MockParentWrite,
            found: &mut bool,
        ) -> i32;
        fn write_mock_parent_in(
            engine: Pin<&mut EngineStatement>,
            parent: &MockParentWrite,
            found: &mut bool,
        ) -> i32;
        fn append_tablet_mapping_history(
            engine: Pin<&mut EngineStatement>,
            version: i64,
            rows: &[TabletMapping],
        ) -> i32;
        fn upsert_tablet_mappings(engine: Pin<&mut EngineStatement>, rows: &[TabletMapping])
            -> i32;
        fn delete_tablet_mappings(engine: Pin<&mut EngineStatement>, tablets: &[u64]) -> i32;
        fn append_tablet_tombstones(
            engine: Pin<&mut EngineStatement>,
            version: i64,
            tablets: &[u64],
        ) -> i32;
        fn replace_tablet_owner(
            engine: Pin<&mut EngineStatement>,
            tablet: u64,
            table: u64,
            changed: &mut bool,
        ) -> i32;
        fn record_bootstrap_completion(version: i64, data_version: i64, index_version: i64) -> i32;
        fn promote_ddl_epoch(version: &mut i64) -> i32;
        fn publish_bootstrap_versions(core: i64, system: i64) -> i32;
        fn load_change_stream_progress(value: &mut u64) -> i32;
        fn load_change_stream_replay_position(
            lsn: &mut i64, end_lsn: &mut i64, version: &mut i64, applied: &mut u64,
        ) -> i32;
        fn store_change_stream_replay_position(lsn: i64, end_lsn: i64, version: i64, seed_scn: i64) -> i32;
        fn load_change_stream_min_lsn(value: &mut i64) -> i32;
        fn decode_watermark(bytes: &[u8], result: &mut u64) -> i32;
        fn advance_integer_cell(
            engine: Pin<&mut EngineStatement>,
            table: &str,
            row_id: i64,
            column: &str,
            version: i64,
        ) -> i32;
        fn advance_watermark(
            cached: u64,
            clock: Pin<&mut TimestampSource>,
            committed: &mut u64,
        ) -> i32;
        fn record_major_freeze(
            cached_frozen: u64,
            data_version: i64,
            lock_timeout_us: i64,
            clock: Pin<&mut TimestampSource>,
            committed_scn: &mut u64,
            committed_schema_version: &mut i64,
        ) -> i32;
    }
}

impl From<Option<Vec<u8>>> for ffi::NullableBytes {
    fn from(value: Option<Vec<u8>>) -> Self {
        Self {
            present: value.is_some(),
            value: value.unwrap_or_default(),
        }
    }
}

impl From<Option<i64>> for ffi::NullableInteger {
    fn from(value: Option<i64>) -> Self {
        Self {
            present: value.is_some(),
            value: value.unwrap_or_default(),
        }
    }
}

impl From<crate::layout::Column> for ffi::ColumnLayoutRecord {
    fn from(column: crate::layout::Column) -> Self {
        Self {
            table_id: column.table_id,
            column_id: column.column_id,
            schema_version: column.schema_version,
            rowkey_position: column.rowkey_position,
            index_position: column.index_position,
            partition_key_position: column.partition_key_position,
            data_type: column.data_type,
            data_length: ffi::NullableInteger::from(column.data_length),
            data_precision: column.data_precision,
            data_scale: ffi::NullableInteger::from(column.data_scale),
            zero_fill: column.zero_fill,
            nullable: column.nullable,
            autoincrement: column.autoincrement,
            is_hidden: column.is_hidden,
            on_update_current_timestamp: column.on_update_current_timestamp,
            collation_type: column.collation_type,
            order_in_rowkey: column.order_in_rowkey,
            column_name: column.column_name,
            comment: column.comment,
            column_flags: column.column_flags,
            prev_column_id: column.prev_column_id,
            srs_id: column.srs_id,
            udt_set_id: column.udt_set_id,
            sub_data_type: column.sub_data_type,
            skip_index_attr: column.skip_index_attr,
            lob_chunk_size: column.lob_chunk_size,
            orig_default_value: ffi::NullableBytes::from(column.orig_default_value),
            cur_default_value: ffi::NullableBytes::from(column.cur_default_value),
            orig_default_value_v2: ffi::NullableBytes::from(column.orig_default_value_v2),
            cur_default_value_v2: ffi::NullableBytes::from(column.cur_default_value_v2),
            extended_type_info: ffi::NullableBytes::from(column.extended_type_info),
            local_session_vars: ffi::NullableBytes::from(column.local_session_vars),
        }
    }
}

impl From<crate::layout::Layout> for ffi::TableLayoutRecord {
    fn from(layout: crate::layout::Layout) -> Self {
        let table = layout.table;
        Self {
            table_id: table.table_id,
            schema_version: table.schema_version,
            database_id: table.database_id,
            table_type: table.table_type,
            index_type: table.index_type,
            index_using_type: table.index_using_type,
            load_type: table.load_type,
            def_type: table.def_type,
            rowkey_column_num: table.rowkey_column_num,
            index_column_num: table.index_column_num,
            autoinc_column_id: table.autoinc_column_id,
            auto_increment: table.auto_increment,
            read_only: table.read_only,
            rowkey_split_pos: table.rowkey_split_pos,
            max_used_column_id: table.max_used_column_id,
            part_level: table.part_level,
            block_size: table.block_size,
            progressive_merge_num: table.progressive_merge_num,
            table_name: table.table_name,
            compress_func_name: table.compress_func_name,
            collation_type: table.collation_type,
            data_table_id: table.data_table_id,
            index_status: table.index_status,
            partition_status: table.partition_status,
            partition_schema_version: table.partition_schema_version,
            comment: table.comment,
            parser_name: table.parser_name,
            parser_properties: table.parser_properties,
            tablet_size: table.tablet_size,
            pctfree: table.pctfree,
            view_definition: table.view_definition,
            view_check_option: table.view_check_option,
            view_is_updatable: table.view_is_updatable,
            index_attributes_set: table.index_attributes_set,
            session_id: table.session_id,
            pk_comment: table.pk_comment,
            row_store_type: table.row_store_type,
            store_format: table.store_format,
            progressive_merge_round: table.progressive_merge_round,
            table_mode: table.table_mode,
            part_func_type: table.part_func_type,
            part_num: table.part_num,
            part_func_expr: table.part_func_expr,
            sub_part_func_type: table.sub_part_func_type,
            sub_part_num: table.sub_part_num,
            sub_part_func_expr: table.sub_part_func_expr,
            sub_part_template_flags: table.sub_part_template_flags,
            dop: table.dop,
            character_set_client: table.character_set_client,
            collation_connection: table.collation_connection,
            association_table_id: table.association_table_id,
            define_user_id: table.define_user_id,
            max_dependency_version: table.max_dependency_version,
            tablet_id: table.tablet_id,
            table_flags: table.table_flags,
            object_status: table.object_status,
            truncate_version: table.truncate_version,
            name_generated_type: table.name_generated_type,
            lob_inrow_threshold: table.lob_inrow_threshold,
            auto_increment_cache_size: table.auto_increment_cache_size,
            micro_index_clustered: table.micro_index_clustered,
            index_params: table.index_params,
            semistruct_encoding_type: table.semistruct_encoding_type,
            columns: layout.columns.into_iter().map(Into::into).collect(),
        }
    }
}

fn read_committed_auxiliary_tables(
    deadline: i64,
    table: u64,
    cutoff: i64,
    records: &mut Vec<ffi::AuxiliaryTableRecord>,
) -> i32 {
    match crate::read::read_transaction_before(deadline, |statement| {
        crate::tables::auxiliary_tables(statement, table, cutoff)
    }) {
        Ok(tables) => {
            *records = tables
                .into_iter()
                .map(|table| ffi::AuxiliaryTableRecord {
                    table: table.id,
                    kind: table.kind as i64,
                    index_type: table.index_type,
                })
                .collect();
            0
        }
        Err(error) => error.code(),
    }
}

fn read_committed_catalog_batch(
    deadline: i64,
    cutoff: i64,
    ids: &[u64],
    relation_owners: &[u64],
    preloaded_partitions: &[ffi::PartitionOwner],
    result: &mut ffi::CatalogBatchRecord,
) -> i32 {
    let preloaded: Vec<_> = preloaded_partitions.iter().map(Into::into).collect();
    let batch = crate::read::read_transaction_before(deadline, |statement| {
        crate::layout::read_batch(statement, cutoff, ids, relation_owners, &preloaded)
    });
    match batch {
        Ok(batch) => {
            result.layouts = batch.layouts.into_iter().map(Into::into).collect();
            result.topologies = batch.topologies.into_iter().map(Into::into).collect();
            result.constraints = batch
                .constraints
                .into_iter()
                .map(|(table, rows)| ffi::ConstraintOwnerRecord {
                    table,
                    rows: rows.into_iter().map(Into::into).collect(),
                })
                .collect();
            0
        }
        Err(error) => error.code(),
    }
}

fn select_catalog_reload(
    ids: &[u64],
    bootstrap: bool,
    layouts: &ffi::PreloadedCatalog,
    selection: &mut ffi::CatalogReloadSelection,
) -> i32 {
    match crate::layout::select_reload(ids, bootstrap, |id| {
        let mut partition = ffi::PartitionOwner { table: id, truncate_version: 0, level: 0, template_flags: 0 };
        let mut partitioned = false;
        if !layouts.table_layout(id, &mut partition, &mut partitioned) {
            crate::layout::Preloaded::Missing
        } else if partitioned {
            crate::layout::Preloaded::Partitioned(partition)
        } else {
            crate::layout::Preloaded::Unpartitioned
        }
    }) {
        Ok(reload) => {
            selection.read = reload.read_layouts || !reload.owners.is_empty();
            selection.read_layouts = reload.read_layouts;
            selection.owners = reload.owners;
            selection.partitions = reload.partitions;
            0
        }
        Err(error) => error.code(),
    }
}

impl From<&ffi::PartitionOwner> for crate::partitions::Table {
    fn from(owner: &ffi::PartitionOwner) -> Self {
        Self {
            id: owner.table,
            truncate_version: owner.truncate_version,
            layout: if owner.level == 2 {
                crate::partitions::Layout::Subpartitioned {
                    template: owner.template_flags > 0,
                }
            } else {
                crate::partitions::Layout::Partitioned
            },
        }
    }
}

impl From<crate::partitions::Partition> for ffi::CatalogPartition {
    fn from(partition: crate::partitions::Partition) -> Self {
        Self {
            id: partition.id,
            version: partition.version,
            index: partition.index,
            name: partition.name,
            range_bound: partition.range_bound.into(),
            list_values: partition.list_values.into(),
            tablet_id: partition.tablet_id,
            kind: partition.kind,
        }
    }
}

impl From<crate::partitions::Topology> for ffi::CatalogTopology {
    fn from(topology: crate::partitions::Topology) -> Self {
        Self {
            table: topology.table,
            parents: topology
                .parents
                .into_iter()
                .map(|parent| ffi::CatalogParentPartition {
                    partition: parent.partition.into(),
                    declared_children: parent.declared_children,
                    children: parent.children.into_iter().map(Into::into).collect(),
                })
                .collect(),
            template_children: topology.template.into_iter().map(Into::into).collect(),
        }
    }
}

fn read_committed_partition_topologies(
    deadline: i64,
    cutoff: i64,
    owners: &[ffi::PartitionOwner],
    records: &mut Vec<ffi::CatalogTopology>,
) -> i32 {
    let tables: Vec<_> = owners.iter().map(Into::into).collect();
    let result = crate::read::read_transaction_before(deadline, |statement| {
        crate::partitions::read_topologies(statement, cutoff, &tables)
    });
    match result {
        Ok(topologies) => {
            *records = topologies.into_iter().map(Into::into).collect();
            0
        }
        Err(error) => error.code(),
    }
}

impl From<crate::relations::ForeignKey> for ffi::ForeignKeyRecord {
    fn from(key: crate::relations::ForeignKey) -> Self {
        Self {
            id: key.id,
            child: key.child,
            parent: key.parent,
            name: key.name,
            update_action: key.update_action,
            delete_action: key.delete_action,
            rely: key.rely,
            enabled: key.enabled,
            validation: key.validation,
            reference_kind: key.reference_kind,
            reference_id: key.reference_id,
            mock_parent: key.mock_parent,
            name_origin: key.name_origin,
            columns: key
                .columns
                .into_iter()
                .map(|pair| ffi::ForeignKeyColumnRecord {
                    child: pair.child,
                    parent: pair.parent,
                })
                .collect(),
        }
    }
}

impl From<crate::relations::Constraint> for ffi::ConstraintRecord {
    fn from(record: crate::relations::Constraint) -> Self {
        Self {
            id: record.id,
            version: record.version,
            name: record.name,
            expression: record.expression,
            kind: record.kind,
            rely: record.rely,
            enabled: record.enabled,
            validation: record.validation,
            name_origin: record.name_origin,
            columns: record.columns,
        }
    }
}

fn read_committed_object_catalog(
    deadline: i64,
    id: u64,
    cutoff: i64,
    dependency_table: bool,
    result: &mut ffi::CatalogObjectRecord,
) -> i32 {
    let record = crate::read::read_transaction_before(deadline, |statement| {
        crate::layout::read_object(statement, id, cutoff, dependency_table)
    });
    publish(record.map(Into::into), result)
}

fn read_committed_ddl_object(
    deadline: i64,
    id: u64,
    dependency_table: bool,
    include_constraints: bool,
    result: &mut ffi::CatalogObjectRecord,
) -> i32 {
    let record = crate::read::read_transaction_before(deadline, |statement| {
        crate::layout::read_ddl_object(statement, id, dependency_table, include_constraints)
    });
    publish(record.map(Into::into), result)
}

fn read_ddl_object_in(
    engine: &ffi::EngineStatement,
    id: u64,
    dependency_table: bool,
    include_constraints: bool,
    result: &mut ffi::CatalogObjectRecord,
) -> i32 {
    let statement = crate::ReadStatement::new(engine);
    let record =
        crate::layout::read_ddl_object(&statement, id, dependency_table, include_constraints);
    publish(record.map(Into::into), result)
}

fn read_committed_mock_parent_catalogs(
    deadline: i64,
    cutoff: i64,
    ids: &[u64],
    result: &mut Vec<ffi::MockParentCatalogRecord>,
) -> i32 {
    let records = crate::read::read_transaction_before(deadline, |statement| {
        crate::definitions::read_mock_parent_catalogs(statement, cutoff, ids)
    });
    publish(
        records.map(|records| records.into_iter().map(Into::into).collect()),
        result,
    )
}

fn read_mock_parent_catalogs_in(
    engine: &ffi::EngineStatement,
    cutoff: i64,
    ids: &[u64],
    result: &mut Vec<ffi::MockParentCatalogRecord>,
) -> i32 {
    let statement = crate::ReadStatement::new(engine);
    let records = crate::definitions::read_mock_parent_catalogs(&statement, cutoff, ids);
    publish(
        records.map(|records| records.into_iter().map(Into::into).collect()),
        result,
    )
}

impl From<crate::definitions::MockForeignKeyParent> for ffi::MockParentCatalogRecord {
    fn from(parent: crate::definitions::MockForeignKeyParent) -> Self {
        Self {
            definition: ffi::MockForeignKeyParentRecord {
                id: parent.id,
                version: parent.version,
                database: parent.database,
                name: parent.name,
            },
            columns: parent
                .columns
                .into_iter()
                .map(|column| ffi::MockParentColumnRecord {
                    id: column.id,
                    name: column.name,
                })
                .collect(),
            foreign_keys: parent.foreign_keys.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<crate::layout::ObjectCatalog> for ffi::CatalogObjectRecord {
    fn from(object: crate::layout::ObjectCatalog) -> Self {
        let columns = object.layout.columns;
        let (layouts, tombstone_columns) = if let Some(table) = object.layout.table {
            (
                vec![crate::layout::Layout { table, columns }.into()],
                Vec::new(),
            )
        } else {
            (Vec::new(), columns.into_iter().map(Into::into).collect())
        };
        Self {
            layouts,
            tombstone_columns,
            topologies: object.topology.into_iter().map(Into::into).collect(),
            foreign_keys: object.foreign_keys.into_iter().map(Into::into).collect(),
            constraints: object.constraints.into_iter().map(Into::into).collect(),
            triggers: object.triggers,
        }
    }
}

fn read_schema_version_history(
    deadline: i64,
    object: ffi::SchemaHistoryObject,
    id: u64,
    cutoff: i64,
    limit: usize,
    result: &mut ffi::SchemaVersionHistory,
) -> i32 {
    use crate::schema_versions::ObjectKind;

    let object = match object {
        ffi::SchemaHistoryObject::Table => ObjectKind::Table,
        ffi::SchemaHistoryObject::Database => ObjectKind::Database,
        _ => return Error::Unsupported.code(),
    };
    let history = crate::read::read_transaction_before(deadline, |statement| {
        crate::schema_versions::history(statement, object, id, cutoff, limit)
    });
    match history {
        Ok(history) => {
            *result = ffi::SchemaVersionHistory {
                versions: history.descending,
                newest_deleted: history.newest_deleted,
                minimum: history.minimum.unwrap_or(-1),
            };
            0
        }
        Err(error) => error.code(),
    }
}

fn read_original_table_version(deadline: i64, id: u64, version: &mut i64) -> i32 {
    use crate::schema_versions::OriginalVersion;

    let original = crate::read::read_transaction_before(deadline, |statement| {
        crate::schema_versions::original_table_version(statement, id)
    });
    match original {
        Ok(OriginalVersion::Present(value)) => {
            *version = value;
            0
        }
        Ok(OriginalVersion::Invalid(value)) => {
            *version = value;
            Error::Unexpected.code()
        }
        Ok(OriginalVersion::Missing) => Error::EndOfIteration.code(),
        Err(error) => error.code(),
    }
}

fn read_latest_table_versions(
    deadline: i64,
    tables: &[u64],
    versions: &mut Vec<ffi::TableVersionRecord>,
) -> i32 {
    let result = crate::read::read_transaction_before(deadline, |statement| {
        crate::schema_versions::latest_table_versions(statement, tables)
    });
    match result {
        Ok(rows) => {
            *versions = rows
                .into_iter()
                .map(|row| ffi::TableVersionRecord {
                    table: row.table,
                    version: row.revision,
                    deleted: row.deleted,
                })
                .collect();
            0
        }
        Err(error) => error.code(),
    }
}

fn new_tablet_mappings() -> Box<TabletMappings> {
    Box::default()
}

impl TabletMappings {
    fn lookup_table(&mut self, tablet: u64, table: &mut u64) -> i32 {
        publish(self.lookup(tablet).map(|id| id.unwrap_or(u64::MAX)), table)
    }
}

// Keeps the stream plugin's Rust-owned CXX slot separate from the native transaction API.
pub(crate) struct WriteTransaction(transactions::WriteTransaction);

fn start_write_transaction(slot: Pin<&mut ffi::TransactionSlot>, deadline: i64) -> i32 {
    match transactions::WriteTransaction::begin(deadline) {
        Ok(owner) => ffi::install_transaction(slot, Box::new(WriteTransaction(owner))),
        Err(error) => error.code(),
    }
}

impl WriteTransaction {
    // The worker group joins before the owner refreshes or closes the statement.
    fn plugin_statement(&mut self, code: &mut i32) -> *mut ffi::EngineStatement {
        match self.0.current_statement() {
            Ok(statement) => {
                *code = 0;
                // Keep the statement at its pinned address in the C++ owner.
                let statement: &mut ffi::EngineStatement = unsafe { std::pin::Pin::into_inner_unchecked(ffi::storage_statement(statement)) };
                statement
            }
            Err(error) => {
                *code = error.code();
                std::ptr::null_mut()
            }
        }
    }

    fn publish_batch_progress(&mut self, commit_version: i64) -> i32 {
        self.0.statement().map_err(Error::from)
            .and_then(|handle| {
                crate::watermark::publish_applied_scn(&mut crate::Statement::from_handle(handle), commit_version)
            })
            .err()
            .map_or(0, Error::code)
    }
}

#[expect(
    clippy::boxed_local,
    reason = "CXX transfers the transaction owner back to Rust"
)]
fn finish_write_transaction(owner: Box<WriteTransaction>, commit: bool) -> i32 {
    let owner = owner.0;
    (if commit { owner.commit() } else { owner.rollback() })
        .err().map_or(0, transactions::Error::code)
}

fn publish<T>(result: Result<T>, out: &mut T) -> i32 {
    match result {
        Ok(value) => {
            *out = value;
            0
        }
        Err(error) => error.code(),
    }
}

fn read_grants(
    table_level: bool,
    version: i64,
    keys: &[ffi::GrantKey<'_>],
    rows: &mut Vec<ffi::GrantRecord>,
) -> i32 {
    use crate::grants::{grants_at, GrantKey, Scope};
    let scope = if table_level {
        Scope::Table
    } else {
        Scope::Database
    };
    crate::read_transaction(|statement| {
        if keys.is_empty() {
            return grants_at(statement, scope, version, None);
        }
        // This host cache inserts equally ranked database patterns in publication order.
        // Each group of 100 keys is published in binary descending order.
        let mut grants = Vec::new();
        grants
            .try_reserve(keys.len())
            .map_err(|_| Error::OutOfMemory)?;
        let mut selected = std::collections::HashSet::new();
        selected
            .try_reserve(keys.len().min(CACHE_BATCH_SIZE))
            .map_err(|_| Error::OutOfMemory)?;
        for group in keys.chunks(CACHE_BATCH_SIZE) {
            selected.clear();
            selected.extend(group.iter().map(|key| GrantKey {
                user: key.user,
                database: key.database,
                table: key.table,
            }));
            grants.extend(grants_at(statement, scope, version, Some(&selected))?);
        }
        Ok(grants)
    })
    .and_then(|grants| {
        rows.try_reserve(grants.len())
            .map_err(|_| Error::OutOfMemory)?;
        rows.extend(grants.into_iter().map(|g| ffi::GrantRecord {
            user: g.user,
            database: g.database,
            table: g.table,
            version: g.version,
            privileges: g.privileges,
        }));
        Ok(())
    })
    .err()
    .map_or(0, Error::code)
}

fn read_table_relations(
    tables: &[u64],
    version: i64,
    rows: &mut Vec<ffi::TableRelationName>,
) -> i32 {
    crate::read_transaction(|statement| {
        crate::relations::table_relation_names(statement, tables, version)
    })
    .and_then(|names| {
        rows.try_reserve(names.len())
            .map_err(|_| Error::OutOfMemory)?;
        rows.extend(names.into_iter().map(|row| ffi::TableRelationName {
            table: row.table,
            id: row.id,
            name: row.name,
            foreign_key: matches!(row.relation, crate::relations::Relation::ForeignKey),
        }));
        Ok(())
    })
    .err()
    .map_or(0, Error::code)
}

fn read_trigger_ids(owner: u64, version: i64, ids: &mut Vec<u64>) -> i32 {
    crate::read_transaction(|statement| {
        crate::relations::Relation::Trigger.visit_live(statement, owner, version, |id| {
            ids.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
            ids.push(id);
            Ok(())
        })
    })
    .err()
    .map_or(0, Error::code)
}

const CACHE_BATCH_SIZE: usize = 100;

// Preserve the schema cache's order across fetch batches, all at one snapshot.
fn read_catalog_batches<Key>(
    keys: &[Key],
    mut read: impl FnMut(&crate::ReadStatement<'_>, Option<&[Key]>) -> Result<()>,
) -> i32 {
    crate::read_transaction(|statement| {
        if keys.is_empty() {
            return read(statement, None);
        }
        for batch in keys.chunks(CACHE_BATCH_SIZE) {
            read(statement, Some(batch))?;
        }
        Ok(())
    })
    .err()
    .map_or(0, Error::code)
}

fn table_history_timeout(deadline: i64, interval: i64, count: &mut i64, timeout: &mut i64) -> i32 {
    use crate::read::read_transaction_before;

    let result = read_transaction_before(deadline, crate::tables::history_count).and_then(|rows| {
        *count = rows;
        *timeout = crate::tables::refresh_timeout(rows, interval)?;
        Ok(())
    });
    result.err().map_or(0, Error::code)
}

fn read_simple_table_history(
    deadline: i64,
    version: i64,
    ids: &[u64],
    rows: &mut Vec<ffi::SimpleTableRecord>,
) -> i32 {
    use crate::read::{copy_text, read_transaction_before};

    let partition = |definition: crate::tables::Partition<'_>| -> Result<_> {
        Ok(ffi::TablePartition {
            function: definition.function,
            count: definition.count,
            expression: copy_text(definition.expression)?,
        })
    };
    read_transaction_before(deadline, |statement| {
        crate::tables::visit_definitions(
            statement,
            version,
            (!ids.is_empty()).then_some(ids),
            |table| {
                rows.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                rows.push(ffi::SimpleTableRecord {
                    id: table.id,
                    version: table.version,
                    name: copy_text(table.name)?,
                    database: table.database,
                    data_table: table.data_table,
                    table_type: table.table_type,
                    table_mode: table.table_mode,
                    index_type: table.index_type,
                    index_status: table.index_status,
                    partition_level: table.partition_level,
                    partition_status: table.partition_status,
                    partition_version: table.partition_version,
                    partition: partition(table.partition)?,
                    subpartition: partition(table.subpartition)?,
                    subpartition_template: table.subpartition_template,
                    session: table.session,
                    association: table.association,
                    dependency_version: table.dependency_version,
                    tablet: table.tablet,
                    object_status: table.object_status,
                    truncate_version: table.truncate_version,
                });
                Ok(())
            },
        )
    })
    .err()
    .map_or(0, Error::code)
}

fn read_column_grants(version: i64, ids: &[u64], rows: &mut Vec<ffi::ColumnGrantRecord>) -> i32 {
    use crate::read::copy_text;

    read_catalog_batches(ids, |statement, selection| {
        crate::grants::visit_column_grants(statement, version, selection, |grant| {
            rows.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
            rows.push(ffi::ColumnGrantRecord {
                id: grant.id,
                version: grant.version,
                user: grant.user,
                database: copy_text(grant.database)?,
                table: copy_text(grant.table)?,
                column: copy_text(grant.column)?,
                privileges: grant.privileges,
            });
            Ok(())
        })
    })
}

fn read_named_grants(
    routine: bool,
    version: i64,
    keys: &[ffi::NamedGrantKey<'_>],
    rows: &mut Vec<ffi::NamedGrantRecord>,
) -> i32 {
    use crate::grants::{visit_named_grants, NamedGrantKey, NamedScope};
    use crate::read::copy_text;

    let scope = if routine {
        NamedScope::Routine
    } else {
        NamedScope::MysqlObject
    };
    read_catalog_batches(keys, |statement, selection| {
        let keys = selection.map(|keys| {
            keys.iter()
                .map(|key| NamedGrantKey {
                    user: key.user,
                    kind: key.kind,
                    database: key.database,
                    name: key.name,
                })
                .collect::<Vec<_>>()
        });
        visit_named_grants(
            statement,
            scope,
            version,
            keys.as_deref(),
            |key, version, privileges| {
                rows.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                rows.push(ffi::NamedGrantRecord {
                    version,
                    user: key.user,
                    kind: key.kind,
                    database: copy_text(key.database)?,
                    name: copy_text(key.name)?,
                    privileges,
                });
                Ok(())
            },
        )
    })
}

fn read_system_grants(
    max_privilege: u64,
    version: i64,
    keys: &[u64],
    rows: &mut Vec<ffi::SystemGrantRecord>,
) -> i32 {
    let status = read_catalog_batches(keys, |statement, selection| {
        crate::grants::visit_system_grants(
            statement,
            version,
            selection,
            max_privilege,
            |grantee, version, masks| {
                rows.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                rows.push(ffi::SystemGrantRecord {
                    grantee,
                    version,
                    masks,
                });
                Ok(())
            },
        )
    });
    if status != 0 {
        rows.clear();
    }
    status
}

fn read_object_grants(
    max_privilege: u64,
    version: i64,
    keys: &[ffi::ObjectGrantKey],
    rows: &mut Vec<ffi::ObjectGrantRecord>,
) -> i32 {
    use crate::grants::ObjectGrantKey;

    let status = read_catalog_batches(keys, |statement, selection| {
        let mut wanted = Vec::new();
        if let Some(keys) = selection {
            wanted
                .try_reserve(keys.len())
                .map_err(|_| Error::OutOfMemory)?;
            wanted.extend(keys.iter().map(|key| ObjectGrantKey {
                object: key.object,
                kind: key.kind,
                column: key.column,
                grantor: key.grantor,
                grantee: key.grantee,
            }));
        }
        crate::grants::visit_object_grants(
            statement,
            version,
            selection.map(|_| wanted.as_slice()),
            max_privilege,
            |key, version, mask| {
                rows.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                rows.push(ffi::ObjectGrantRecord {
                    key: ffi::ObjectGrantKey {
                        object: key.object,
                        kind: key.kind,
                        column: key.column,
                        grantor: key.grantor,
                        grantee: key.grantee,
                    },
                    version,
                    mask,
                });
                Ok(())
            },
        )
    });
    if status != 0 {
        rows.clear();
    }
    status
}

fn read_user_history(version: i64, ids: &[u64], rows: &mut Vec<ffi::UserRecord>) -> i32 {
    read_catalog_batches(ids, |statement, selection| {
        crate::catalog::visit_users(statement, version, selection, |user| {
            rows.push(ffi::UserRecord {
                id: user.id,
                version: user.version,
                name: user.name.to_vec(),
                host: user.host.to_vec(),
                kind: user.kind,
            });
            Ok(())
        })
    })
}

fn read_database_history(version: i64, ids: &[u64], rows: &mut Vec<ffi::DatabaseRecord>) -> i32 {
    read_catalog_batches(ids, |statement, selection| {
        crate::catalog::visit_databases(statement, version, selection, |database| {
            rows.push(ffi::DatabaseRecord {
                id: database.id,
                version: database.version,
                name: database.name.to_vec(),
            });
            Ok(())
        })
    })
}

fn read_outline_history(version: i64, ids: &[u64], rows: &mut Vec<ffi::OutlineRecord>) -> i32 {
    read_catalog_batches(ids, |statement, selection| {
        crate::definitions::visit_outlines(statement, version, selection, |object, detail| {
            rows.push(ffi::OutlineRecord {
                id: object.id,
                version: object.version,
                database: object.database,
                name: object.name.to_vec(),
                signature: detail.signature.to_vec(),
                sql_id: detail.sql_id.to_vec(),
                format_sql_id: detail.format_sql_id.to_vec(),
                formatted: detail.formatted,
            });
            Ok(())
        })
    })
}

fn read_routine_history(version: i64, ids: &[u64], rows: &mut Vec<ffi::RoutineRecord>) -> i32 {
    read_catalog_batches(ids, |statement, selection| {
        crate::definitions::visit_routines(statement, version, selection, |object, detail| {
            rows.push(ffi::RoutineRecord {
                id: object.id,
                version: object.version,
                database: object.database,
                name: object.name.to_vec(),
                package: detail.package,
                overload: detail.overload,
                kind: detail.kind,
                privilege_user: detail.privilege_user.to_vec(),
            });
            Ok(())
        })
    })
}

fn read_package_history(version: i64, ids: &[u64], rows: &mut Vec<ffi::PackageRecord>) -> i32 {
    read_catalog_batches(ids, |statement, selection| {
        crate::definitions::visit_packages(statement, version, selection, |object, detail| {
            rows.push(ffi::PackageRecord {
                id: object.id,
                version: object.version,
                database: object.database,
                name: object.name.to_vec(),
                kind: detail,
            });
            Ok(())
        })
    })
}

fn read_trigger_history(version: i64, ids: &[u64], rows: &mut Vec<ffi::TriggerRecord>) -> i32 {
    read_catalog_batches(ids, |statement, selection| {
        crate::definitions::visit_triggers(statement, version, selection, |object| {
            rows.push(ffi::TriggerRecord {
                id: object.id,
                version: object.version,
                database: object.database,
                name: object.name.to_vec(),
            });
            Ok(())
        })
    })
}

fn read_mock_fk_parent_table_history(
    version: i64,
    ids: &[u64],
    rows: &mut Vec<ffi::MockForeignKeyParentRecord>,
) -> i32 {
    use crate::read::copy_text;

    read_catalog_batches(ids, |statement, selection| {
        crate::definitions::visit_mock_fk_parents(statement, version, selection, |parent| {
            rows.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
            rows.push(ffi::MockForeignKeyParentRecord {
                id: parent.id,
                version: parent.version,
                database: parent.database,
                name: copy_text(parent.name)?,
            });
            Ok(())
        })
    })
}

fn read_ai_model_history(version: i64, ids: &[u64], rows: &mut Vec<ffi::AiModelRecord>) -> i32 {
    use crate::read::copy_text;

    read_catalog_batches(ids, |statement, selection| {
        crate::definitions::visit_ai_models(statement, version, selection, |model| {
            rows.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
            rows.push(ffi::AiModelRecord {
                id: model.id,
                version: model.version,
                kind: model.kind,
                name: copy_text(model.name)?,
                model_name: copy_text(model.model_name)?,
            });
            Ok(())
        })
    })
}

impl<'a> From<&ffi::JournalEntry<'a>> for crate::catalog::DdlOperation<'a> {
    fn from(row: &ffi::JournalEntry<'a>) -> Self {
        Self {
            version: row.version,
            kind: row.kind,
            user: row.user,
            database: row.database,
            database_name: row.database_name,
            column: row.column,
            table: row.table,
            table_name: row.table_name,
            sql: row.sql,
        }
    }
}

fn store_catalog_rows(
    statement: &mut crate::Statement<'_>,
    batch: &ffi::CatalogRowBatch,
    table: u64,
    columns: &[u64],
    indexes: &[ffi::IndexShape],
) -> Result<()> {
    use crate::catalog_insert::{insert_projections, IndexColumns};
    let plan = insert_projections(
        table,
        columns,
        indexes.iter().map(|i| IndexColumns {
            table: i.table,
            ordinary_local: i.ordinary_local,
            columns: &i.columns,
        }),
    )?;
    let physical: Vec<_> = plan
        .into_iter()
        .map(|p| ffi::WriteProjection {
            table: p.table,
            slots: p.slots,
        })
        .collect();
    checked(
        statement
            .engine
            .as_mut()
            .insert_catalog_rows(batch, &physical),
    )
}

fn load_catalog_rows(
    batch: &ffi::CatalogRowBatch,
    table: u64,
    columns: &[u64],
    indexes: &[ffi::IndexShape],
) -> i32 {
    write_transaction(|statement| store_catalog_rows(statement, batch, table, columns, indexes))
        .err()
        .map_or(0, Error::code)
}

fn load_catalog_rows_in(
    engine: Pin<&mut ffi::EngineStatement>,
    batch: &ffi::CatalogRowBatch,
    table: u64,
    columns: &[u64],
    indexes: &[ffi::IndexShape],
) -> i32 {
    store_catalog_rows(
        &mut crate::Statement { engine },
        batch,
        table,
        columns,
        indexes,
    )
    .err()
    .map_or(0, Error::code)
}

fn append_initial_operations(
    data_version: i64,
    index_version: i64,
    rows: &[ffi::JournalEntry<'_>],
    rows_per_statement: usize,
) -> i32 {
    crate::catalog::JournalLayout {
        data_version,
        index_version,
    }
    .append_batch(rows.iter().map(Into::into), rows_per_statement)
    .err()
    .map_or(0, Error::code)
}

fn append_runtime_operation(
    engine: Pin<&mut ffi::EngineStatement>,
    data_version: i64,
    index_version: i64,
    row: &ffi::JournalEntry<'_>,
) -> i32 {
    crate::catalog::JournalLayout {
        data_version,
        index_version,
    }
    .append_in(&mut crate::Statement { engine }, row.into())
    .err()
    .map_or(0, Error::code)
}

fn initial_database_revision_count() -> usize {
    crate::catalog_bootstrap::identity::DATABASE_REVISION_COUNT
}

fn seed_initial_databases(
    engine: Pin<&mut ffi::EngineStatement>,
    collation: i64,
    revisions: &[i64],
) -> i32 {
    crate::catalog_bootstrap::identity::seed_databases(&mut crate::Statement { engine }, collation, revisions)
        .err()
        .map_or(0, Error::code)
}

fn seed_initial_administrator(engine: Pin<&mut ffi::EngineStatement>, revision: i64) -> i32 {
    crate::catalog_bootstrap::identity::seed_administrator(&mut crate::Statement { engine }, revision)
        .err()
        .map_or(0, Error::code)
}

fn seed_initial_id_counters(engine: Pin<&mut ffi::EngineStatement>) -> i32 {
    crate::catalog::seed_initial_id_counters(&mut crate::Statement { engine })
        .err()
        .map_or(0, Error::code)
}

fn seed_optimizer_preferences(engine: Pin<&mut ffi::EngineStatement>) -> i32 {
    crate::catalog_bootstrap::defaults::seed_optimizer_preferences(&mut crate::Statement { engine })
        .err()
        .map_or(0, Error::code)
}

fn seed_spatial_reference(engine: Pin<&mut ffi::EngineStatement>) -> i32 {
    crate::catalog_bootstrap::defaults::seed_spatial_reference(&mut crate::Statement { engine })
        .err()
        .map_or(0, Error::code)
}

fn seed_catalog_variables(
    engine: Pin<&mut ffi::EngineStatement>,
    revision: i64,
    rows: &[ffi::BootstrapVariableRow],
) -> i32 {
    crate::catalog_bootstrap::system_variables::seed_in(&mut crate::Statement { engine }, revision, rows)
        .err()
        .map_or(0, Error::code)
}

fn seed_runtime_catalog_in(
    engine: Pin<&mut ffi::EngineStatement>,
    storage: &ffi::RuntimeCatalogStorage,
    collation: i64,
    rows: &[ffi::BootstrapVariableRow],
    initial_revision: &mut i64,
) -> i32 {
    match crate::catalog_bootstrap::seed_runtime_in(
        &mut crate::Statement { engine },
        storage,
        collation,
        rows,
    ) {
        Ok(revision) => {
            *initial_revision = revision;
            0
        }
        Err(error) => error.code(),
    }
}

fn append_committed_ddl_operations(deadline: i64, rows: &[ffi::JournalEntry<'_>]) -> i32 {
    crate::with_transaction(false, deadline, |engine| {
        crate::catalog::append_ddl_operations(
            &mut crate::Statement { engine },
            rows.iter().map(Into::into),
        )
    })
    .err()
    .map_or(0, Error::code)
}

fn append_ddl_operations_in(
    engine: Pin<&mut ffi::EngineStatement>,
    rows: &[ffi::JournalEntry<'_>],
) -> i32 {
    crate::Statement { engine }
        .with_savepoint(|statement| {
            crate::catalog::append_ddl_operations(statement, rows.iter().map(Into::into))
        })
        .err()
        .map_or(0, Error::code)
}

fn write_mock_parent(
    engine: Pin<&mut ffi::EngineStatement>,
    parent: &ffi::MockParentWrite<'_>,
) -> Result<bool> {
    use crate::catalog::{MockParentChange, MockParentRevision};
    let revision = MockParentRevision {
        id: parent.id,
        database: parent.database,
        name: parent.name,
        version: parent.version,
    };
    let change = if parent.create {
        MockParentChange::Create
    } else {
        MockParentChange::AdvanceVersion
    };
    crate::catalog::write_mock_parent(&mut crate::Statement { engine }, revision, change)
}

fn write_committed_mock_parent(
    deadline: i64,
    parent: &ffi::MockParentWrite<'_>,
    found: &mut bool,
) -> i32 {
    publish(
        crate::with_transaction(false, deadline, |engine| write_mock_parent(engine, parent)),
        found,
    )
}

fn write_mock_parent_in(
    engine: Pin<&mut ffi::EngineStatement>,
    parent: &ffi::MockParentWrite<'_>,
    found: &mut bool,
) -> i32 {
    publish(write_mock_parent(engine, parent), found)
}

fn tablet_mappings(
    rows: &[ffi::TabletMapping],
) -> impl ExactSizeIterator<Item = crate::catalog::TabletMapping> + Clone + '_ {
    rows.iter().map(|row| crate::catalog::TabletMapping {
        tablet: row.tablet,
        table: row.table,
    })
}

fn append_tablet_mapping_history(
    engine: Pin<&mut ffi::EngineStatement>,
    version: i64,
    rows: &[ffi::TabletMapping],
) -> i32 {
    crate::catalog::append_tablet_mapping_history(
        &mut crate::Statement { engine },
        version,
        tablet_mappings(rows),
    )
    .err()
    .map_or(0, Error::code)
}

fn upsert_tablet_mappings(
    engine: Pin<&mut ffi::EngineStatement>,
    rows: &[ffi::TabletMapping],
) -> i32 {
    crate::catalog::upsert_tablet_mappings(&mut crate::Statement { engine }, tablet_mappings(rows))
        .err()
        .map_or(0, Error::code)
}

fn delete_tablet_mappings(engine: Pin<&mut ffi::EngineStatement>, tablets: &[u64]) -> i32 {
    crate::catalog::delete_tablet_mappings(&mut crate::Statement { engine }, tablets)
        .err()
        .map_or(0, Error::code)
}

fn append_tablet_tombstones(
    engine: Pin<&mut ffi::EngineStatement>,
    version: i64,
    tablets: &[u64],
) -> i32 {
    crate::catalog::append_tablet_tombstones(&mut crate::Statement { engine }, version, tablets)
        .err()
        .map_or(0, Error::code)
}

fn replace_tablet_owner(
    engine: Pin<&mut ffi::EngineStatement>,
    tablet: u64,
    table: u64,
    changed: &mut bool,
) -> i32 {
    publish(
        crate::catalog::replace_tablet_owner(&mut crate::Statement { engine }, tablet, table),
        changed,
    )
}

fn record_bootstrap_completion(version: i64, data_version: i64, index_version: i64) -> i32 {
    crate::catalog::record_bootstrap_completion(version, data_version, index_version)
        .err()
        .map_or(0, Error::code)
}

fn resolve_catalog_baseline(cached: i64, resolved: &mut i64) -> i32 {
    publish(crate::catalog::resolve_cached_baseline(cached), resolved)
}

fn new_publication_epoch() -> Box<PublicationEpoch> {
    Box::new(PublicationEpoch::default())
}

fn new_catalog_revision_clock(initial: i64) -> Box<CatalogRevisionClock> {
    Box::new(CatalogRevisionClock::new(initial))
}

fn new_stream_readiness() -> Box<StreamReadiness> {
    Box::new(StreamReadiness::default())
}

fn refresh_runtime_catalog(storage: Pin<&mut ffi::CatalogRefreshStorage>) -> i32 {
    crate::catalog_refresh::refresh_runtime_catalog(storage).err().map_or(0, Error::code)
}

fn read_async_vector_presence(version: i64, present: &mut bool) -> i32 {
    *present = false;
    publish(crate::vector_catalog::read_async_presence(version), present)
}

fn new_vector_index_inventory() -> Box<VectorIndexInventory> {
    Box::new(VectorIndexInventory::default())
}

fn vector_base_projection(
    index_type: i64,
    base: &[ffi::VectorBaseColumn],
    index: &[ffi::VectorIndexColumn],
    rowkey: &[u64],
    need_vid: bool,
    extra_info: bool,
    out: &mut ffi::VectorBaseProjection,
) -> i32 {
    publish(crate::vector_catalog::base_projection(index_type, base, index, rowkey, need_vid, extra_info), out)
}

fn vector_aux_projection(
    layout: ffi::VectorAuxLayout,
    columns: &[ffi::VectorAuxColumn],
    rowkey: &[u64],
    need_all: bool,
    need_vid: bool,
    row_scn: u64,
    out: &mut Vec<u64>,
) -> i32 {
    publish(crate::vector_catalog::aux_projection(layout, columns, rowkey, need_all, need_vid, row_scn), out)
}

impl VectorIndexInventory {
    fn refresh_at(&mut self, version: i64) -> i32 {
        self.refresh(version).err().map_or(0, Error::code)
    }
}

fn refresh_change_stream_catalog(storage: Pin<&mut ffi::ChangeStreamCatalog>, iter_ready: &mut bool) -> i32 {
    crate::vector_catalog::refresh_consumer(storage, iter_ready).err().map_or(0, Error::code)
}

fn collect_catalog_replay_keys(storage: Pin<&mut ffi::JournalReplayStorage>, reverse: bool) -> i32 {
    crate::catalog_replay::collect_keys(storage, reverse).err().map_or(0, Error::code)
}

fn apply_catalog_replay_keys(storage: Pin<&mut ffi::CatalogDeltaStorage>) -> i32 {
    crate::catalog_replay::apply_keys(storage).err().map_or(0, Error::code)
}

fn promote_ddl_epoch(version: &mut i64) -> i32 {
    publish(crate::catalog::promote_ddl_epoch(), version)
}

fn publish_bootstrap_versions(core: i64, system: i64) -> i32 {
    crate::catalog::publish_bootstrap_versions(core, system)
        .err()
        .map_or(0, Error::code)
}

fn load_change_stream_progress(value: &mut u64) -> i32 {
    publish(crate::read_transaction(crate::applied_scn), value)
}

fn load_change_stream_replay_position(lsn: &mut i64, end_lsn: &mut i64, version: &mut i64, applied: &mut u64) -> i32 {
    match crate::read_transaction(crate::watermark::replay_position) {
        Ok(position) => {
            (*lsn, *end_lsn, *version, *applied) = position;
            0
        }
        Err(error) => error.code(),
    }
}

fn store_change_stream_replay_position(lsn: i64, end_lsn: i64, version: i64, seed_scn: i64) -> i32 {
    crate::watermark::store_replay_position(lsn, end_lsn, version, (seed_scn >= 0).then_some(seed_scn))
        .err()
        .map_or(0, Error::code)
}

fn load_change_stream_min_lsn(value: &mut i64) -> i32 {
    publish(crate::read_transaction(crate::minimum_dependent_lsn), value)
}

fn decode_watermark(bytes: &[u8], result: &mut u64) -> i32 {
    publish(parse_watermark(bytes), result)
}

fn advance_integer_cell(
    engine: Pin<&mut ffi::EngineStatement>,
    table: &str,
    row_id: i64,
    column: &str,
    version: i64,
) -> i32 {
    let result = crate::Statement { engine }.advance_integer(table, row_id, column, version);
    match result {
        Ok(()) => 0,
        Err(error) => error.code(),
    }
}

fn advance_watermark(
    cached: u64,
    clock: Pin<&mut ffi::TimestampSource>,
    committed: &mut u64,
) -> i32 {
    let result = write_transaction(|statement| {
        renew_watermark(statement, cached, || {
            let mut value = 0;
            checked(clock.next_timestamp(&mut value))?;
            Ok(value)
        })
    });
    publish(result, committed)
}

fn record_major_freeze(
    cached_frozen: u64,
    data_version: i64,
    lock_timeout_us: i64,
    clock: Pin<&mut ffi::TimestampSource>,
    committed_scn: &mut u64,
    committed_schema_version: &mut i64,
) -> i32 {
    match crate::freeze::record(cached_frozen, data_version, lock_timeout_us, || {
        let mut value = 0;
        checked(clock.next_timestamp(&mut value))?;
        Ok(value)
    }) {
        Ok((scn, schema_version)) => {
            *committed_scn = scn;
            *committed_schema_version = schema_version;
            0
        }
        Err(error) => error.code(),
    }
}

fn request_timezone_refresh() {
    crate::timezone::request_refresh();
}

fn load_timezone_transitions(loaded: i64, sink: &ffi::TimeZoneSink, version: &mut i64) -> i32 {
    let refreshed = crate::timezone::visit_newer(loaded, |record| {
        checked(sink.consume(&ffi::TimeZoneTransition {
            zone: record.zone,
            name: record.name,
            timed: record.at.is_some(),
            at: record.at.unwrap_or_default(),
            kind: record.kind,
            offset: record.offset,
            is_dst: record.is_dst,
            abbreviation: record.abbreviation,
        }))
    });
    match refreshed {
        Ok(current) => {
            *version = current;
            0
        }
        Err(error) => error.code(),
    }
}

impl<'a> From<&'a crate::ddl_tasks::Task> for ffi::DdlTaskRecord<'a> {
    fn from(task: &'a crate::ddl_tasks::Task) -> Self {
        Self {
            created: task.created,
            id: task.id,
            parent: task.parent,
            object: task.object,
            schema_version: task.schema_version,
            target: task.target,
            kind: task.kind,
            trace: &task.trace,
            status: task.status,
            snapshot: task.snapshot,
            version: task.version,
            ret_code: task.ret_code,
            execution: task.execution,
            message: &task.message,
            statement: &task.statement,
        }
    }
}

fn visit_ddl_recovery_tasks(sink: &ffi::DdlTaskSink) -> i32 {
    crate::ddl_tasks::visit(|task| checked(sink.consume(&(&task).into())))
        .err()
        .map_or(0, Error::code)
}

fn recover_ddl_tasks(target: &ffi::DdlRecoveryTarget) -> i32 {
    crate::ddl_tasks::recover(
        |task| checked(target.validate(&task.into())),
        || target.write_enabled(),
        || {
            let mut version = 0;
            checked(target.published_version(&mut version))?;
            u64::try_from(version).map_err(|_| Error::InvalidData)
        },
        |task| checked(target.dispatch(&task.into())),
    )
    .err()
    .map_or(0, Error::code)
}

fn with_ddl_recovery_lock(task_id: i64, action: &ffi::DdlTaskAction) -> i32 {
    crate::ddl_tasks::with_recovery_lock(task_id, || checked(action.recover()))
        .err()
        .map_or(0, Error::code)
}

fn deliver_task(sink: &ffi::VectorTaskSink, task: crate::vector_tasks::Task) -> Result<()> {
    checked(sink.consume(&ffi::VectorTaskRecord {
        table_id: task.table_id,
        tablet_id: task.tablet_id,
        task_id: task.task_id,
        task_type: task.task_type,
        trigger_type: task.trigger_type,
        status: task.status,
        target_scn: task.target_scn,
        ret_code: task.ret_code,
        trace: &task.trace,
    }))
}

fn vector_task_memory_allows(
    available: bool,
    held_bytes: i64,
    estimated_bytes: i64,
    limit_bytes: i64,
) -> bool {
    use crate::vector_tasks::{allows_index_build, IndexBuildMemory};

    allows_index_build(available.then_some(IndexBuildMemory {
        held_bytes,
        estimated_bytes,
        limit_bytes,
    }))
}

fn resume_vector_tasks(global: bool, startup: bool, sink: &ffi::VectorTaskSink) -> i32 {
    use crate::vector_tasks::{resume, Recovery, Scope};
    let scope = if global { Scope::Global } else { Scope::Local };
    let mode = if startup {
        Recovery::Startup
    } else {
        Recovery::PollManual
    };
    resume(scope, mode, |task| deliver_task(sink, task))
        .err()
        .map_or(0, Error::code)
}

fn insert_vector_tasks(rows: &[ffi::VectorTaskRecord<'_>]) -> i32 {
    let insert = || {
        let mut tasks = Vec::new();
        tasks.try_reserve_exact(rows.len()).map_err(|_| Error::OutOfMemory)?;
        for row in rows {
            tasks.push(crate::vector_tasks::Task {
                table_id: row.table_id,
                tablet_id: row.tablet_id,
                task_id: row.task_id,
                task_type: row.task_type,
                trigger_type: row.trigger_type,
                status: row.status,
                target_scn: row.target_scn,
                ret_code: row.ret_code,
                trace: crate::read::copy_text(row.trace)?,
            });
        }
        crate::vector_tasks::insert_batch(tasks)
    };
    insert().err().map_or(0, Error::code)
}

fn update_vector_task_outcome(
    table_id: i64,
    tablet_id: i64,
    task_id: i64,
    status: i64,
    target_scn: i64,
    ret_code: i64,
) -> i32 {
    crate::vector_tasks::update_outcome([table_id, tablet_id, task_id], status, target_scn, ret_code)
        .err()
        .map_or(0, Error::code)
}

fn find_vector_task_history(task_id: i64, sink: &ffi::VectorTaskSink, found: &mut bool) -> i32 {
    match crate::vector_tasks::history(task_id, |task| deliver_task(sink, task)) {
        Ok(present) => {
            *found = present;
            0
        }
        Err(error) => error.code(),
    }
}

fn archive_vector_task_batch(moved: &mut usize) -> i32 {
    match crate::vector_tasks::archive_batch() {
        Ok(count) => {
            *moved = count;
            0
        }
        Err(error) => error.code(),
    }
}

fn expire_vector_task_history(now_micros: i64) -> i32 {
    crate::vector_tasks::expire_history(now_micros)
        .err()
        .map_or(0, Error::code)
}

fn maintain_object_locks(now_micros: i64, first_kind: i64, second_kind: i64) -> i32 {
    crate::lock_catalog::maintain_object_locks(now_micros, [first_kind, second_kind])
        .err().map_or(0, Error::code)
}
