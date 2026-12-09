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

use crate::connection_id::ConnectionId;
use crate::runtime_settings::{Autocommit, DefinitionHistory, RuntimeSettingsHistory};
use crate::core_history::CoreSchemaHistory;
use catalog_metadata::integer_defaults::{DecodeError, IntegerDefault, StoredDefaults};

fn runtime_settings_history(upper: i64) -> Box<RuntimeSettingsHistory> {
    Box::new(RuntimeSettingsHistory::new(upper))
}

impl RuntimeSettingsHistory {
    fn published_settings(&self, facts: &mut ffi::PublishedRuntimeSettings) -> bool {
        let Some(settings) = self.settings() else { return false };
        facts.version = settings.version;
        facts.case_mode = settings.case_mode;
        facts.read_only = settings.read_only;
        facts.autocommit = match settings.autocommit {
            Autocommit::Missing => -1,
            Autocommit::Invalid => -2,
            Autocommit::Known(value) => i8::from(value),
        };
        true
    }
}

struct VariableDefinitions(DefinitionHistory<ffi::VariableDefinition>);

fn variable_definitions(upper: i64) -> Box<VariableDefinitions> {
    Box::new(VariableDefinitions(DefinitionHistory::new(upper)))
}

impl VariableDefinitions {
    fn observe_definition(&mut self, row: ffi::VariableDefinitionRef<'_>) {
        self.0.observe(row.name, row.version, row.deleted, || ffi::VariableDefinition {
            name: row.name.to_vec(), version: row.version, data_type: row.data_type, flags: row.flags,
            value: row.value.to_vec(), minimum: row.minimum.to_vec(), maximum: row.maximum.to_vec(),
            info: row.info.to_vec(),
        });
    }
}

fn publish_definitions(history: Box<VariableDefinitions>, version: &mut i64, rows: &mut Vec<ffi::VariableDefinition>) -> bool {
    let Some((latest, definitions)) = history.0.publish() else { return false };
    *version = latest;
    *rows = definitions;
    true
}

fn acquire_connection_id() -> Box<ConnectionId> {
    Box::new(ConnectionId::acquire())
}

fn core_schema_history(upper: i64) -> Box<CoreSchemaHistory> {
    Box::new(CoreSchemaHistory::as_of(upper))
}

fn decode_catalog_integer_defaults(
    physical_type: i32,
    fields: &ffi::CatalogIntegerDefaultFields<'_>,
    original: &mut ffi::CatalogIntegerDefault,
    current: &mut ffi::CatalogIntegerDefault,
) -> ffi::CatalogIntegerDefaultStatus {
    use ffi::CatalogIntegerDefaultStatus;

    let Some(kind) = catalog_metadata::column_history::catalog_integer_type(i64::from(physical_type)) else {
        return CatalogIntegerDefaultStatus::Invalid;
    };
    let stored = StoredDefaults {
        original: fields.original.as_option(),
        current: fields.current.as_option(),
        original_v2: fields.original_v2.as_option(),
        current_v2: fields.current_v2.as_option(),
    };
    match stored.decode(kind) {
        Ok((original_value, current_value)) => {
            *original = original_value.into();
            *current = current_value.into();
            CatalogIntegerDefaultStatus::Ok
        }
        Err(DecodeError::Invalid) => CatalogIntegerDefaultStatus::Invalid,
        Err(DecodeError::OutOfRange) => CatalogIntegerDefaultStatus::OutOfRange,
    }
}

impl<'a> ffi::CatalogDefaultBytes<'a> {
    fn as_option(&self) -> Option<&'a [u8]> {
        self.present.then_some(self.bytes)
    }
}

impl From<Option<IntegerDefault>> for ffi::CatalogIntegerDefault {
    fn from(value: Option<IntegerDefault>) -> Self {
        let mut output = Self {
            present: value.is_some(),
            signed_value: 0,
            unsigned_value: 0,
        };
        match value {
            Some(IntegerDefault::Signed(value)) => output.signed_value = value,
            Some(IntegerDefault::Unsigned(value)) => output.unsigned_value = value,
            None => {}
        }
        output
    }
}

impl CoreSchemaHistory {
    fn retain_revision(&mut self, table: u64, column: u64, version: i64, deleted: bool, slot: &mut usize) -> bool {
        if let Some(index) = self.retain(table, column, version, deleted) {
            *slot = index;
            true
        } else {
            false
        }
    }
}

#[cxx::bridge(namespace = "oceanbase::sql::binding")]
pub(crate) mod ffi {
    #[derive(Debug)]
    enum NativeConnectionCode {
        Ok,
        AccessDenied,
        UnknownDatabase,
        CatalogChanged,
        Syntax,
        Unsupported,
        NoDatabase,
        UnknownTable,
        UnknownColumn,
        TableAccessDenied,
        LoginDenied,
        AccountLocked,
        PeerDenied,
        PasswordExpired,
        OutOfRange,
        NullKey,
        TooManyStatements,
        UnknownStatement,
        MalformedExecute,
        ResultTooLarge,
        Internal,
        Engine,
        WriteConflict,
    }

    struct NativeConnectionResult {
        code: NativeConnectionCode,
        engine_error: i32,
        error_message: Vec<u8>,
        statement_id: u32,
        count: u16,
        affected_rows: u64,
        matched_rows: u64,
    }

    #[derive(Clone)]
    struct NativePointColumn {
        database: Vec<u8>,
        table: Vec<u8>,
        original_table: Vec<u8>,
        name: Vec<u8>,
        original_name: Vec<u8>,
        size: u32,
        nullable: bool,
    }

    #[derive(Clone)]
    struct NativeRowLayout {
        // Physical projection order, with rowkey columns first.
        columns: Vec<NativeStorageColumn>,
        key_columns: u32,
    }

    struct NativeAnnIndex {
        id: u64,
        version: i64,
        name: Vec<u8>,
        column: u64,
        dimension: u16,
    }

    struct NativeAnnRequest<'a> {
        table: u64,
        table_version: i64,
        catalog_version: i64,
        index: u64,
        index_version: i64,
        projection: u64,
        vector: &'a [f32],
        ef_search: u32,
        count: u32,
    }

    struct NativeIntegerRow {
        value: i64,
        is_null: bool,
    }

    struct NativeFulltextIndex {
        id: u64,
        version: i64,
        name: Vec<u8>,
        column: u64,
    }

    struct NativeFulltextRequest<'a> {
        table: u64,
        table_version: i64,
        catalog_version: i64,
        index: u64,
        index_version: i64,
        projection: u64,
        search: &'a [u8],
    }

    enum NativePostingStart {
        Continue,
        Beginning,
        After,
    }

    enum NativeScanKind {
        Full,
        IntegerPoint,
        Range,
    }

    enum NativeBoundCellKind {
        Signed,
        Bytes,
        Minimum,
        Maximum,
    }

    struct NativeBoundCell<'a> {
        kind: NativeBoundCellKind,
        integer: i64,
        bytes: &'a [u8],
    }

    struct NativeScanRequest<'a> {
        table_id: u64,
        tablet_id: u64,
        catalog_version: i64,
        table_version: i64,
        kind: NativeScanKind,
        integer: i64,
        start: &'a [NativeBoundCell<'a>],
        end: &'a [NativeBoundCell<'a>],
    }

    enum NativeMutation {
        Insert,
        Update,
        Delete,
    }

    enum NativeWriteCellKind {
        Null,
        Signed,
        Bytes,
        MysqlDateTime,
    }

    struct NativeWriteCell<'a> {
        kind: NativeWriteCellKind,
        integer: i64,
        bytes: &'a [u8],
    }

    struct NativeRowWrite<'a> {
        table_id: u64,
        tablet_id: u64,
        catalog_version: i64,
        table_version: i64,
        local_index: bool,
        creating_index: bool,
        mutation: NativeMutation,
        before: &'a [NativeWriteCell<'a>],
        after: &'a [NativeWriteCell<'a>],
        updated_columns: &'a [u64],
    }

    enum NativePointCellKind {
        Invalid,
        Null,
        Bytes,
    }

    struct NativePointCell<'a> {
        kind: NativePointCellKind,
        bytes: &'a [u8],
    }

    #[derive(Clone)]
    struct NativeStorageColumn {
        id: u64,
        data_type: NativeColumnType,
        size: u32,
        precision: i16,
        scale: i16,
        descending: bool,
        autoincrement: bool,
        nullable_for_read: bool,
        nullable_for_write: bool,
        skip_index_attr: u64,
        has_original_default: bool,
        original_default: Vec<u8>,
        has_current_default: bool,
        current_default_is_expression: bool,
        current_default: Vec<u8>,
    }

    #[derive(Default)]
    struct NativeTextResult {
        columns: Vec<NativeTextColumn>,
        rows: Vec<NativeTextRow>,
    }

    #[derive(Clone)]
    struct NativeTextColumn {
        field: NativePointColumn,
        kind: NativeColumnType,
        is_unsigned: bool,
        is_binary: bool,
        is_primary_key: bool,
        collation: u16,
        decimals: u8,
    }

    struct NativeTextRow {
        cells: Vec<NativeTextCell>,
    }

    struct NativeTextCell {
        bytes: Vec<u8>,
        is_null: bool,
    }

    struct NativeCreateColumn {
        id: u64,
        name: Vec<u8>,
        kind: NativeColumnType,
        size: u32,
        precision: i16,
        scale: i16,
        key: bool,
        nullable: bool,
    }

    struct NativeCreateTable {
        tenant_id: u64,
        user_id: u64,
        case_mode: i32,
        catalog_version: i64,
        database_id: u64,
        database_version: i64,
        database: Vec<u8>,
        table: Vec<u8>,
        sql: Vec<u8>,
        columns: Vec<NativeCreateColumn>,
        index_base_id: u64,
        index_base_version: i64,
        index_base_tablet: u64,
        index_key_slot: usize,
        index_base_layout: NativeRowLayout,
    }

    struct VariableDefinitionRef<'a> {
        name: &'a [u8],
        version: i64,
        deleted: bool,
        data_type: i64,
        flags: i64,
        value: &'a [u8],
        minimum: &'a [u8],
        maximum: &'a [u8],
        info: &'a [u8],
    }

    struct VariableDefinition {
        name: Vec<u8>,
        version: i64,
        data_type: i64,
        flags: i64,
        value: Vec<u8>,
        minimum: Vec<u8>,
        maximum: Vec<u8>,
        info: Vec<u8>,
    }

    struct PublishedRuntimeSettings {
        version: i64,
        case_mode: i32,
        read_only: bool,
        autocommit: i8,
    }

    struct CatalogDefaultBytes<'a> {
        present: bool,
        bytes: &'a [u8],
    }

    struct CatalogIntegerDefaultFields<'a> {
        original: CatalogDefaultBytes<'a>,
        current: CatalogDefaultBytes<'a>,
        original_v2: CatalogDefaultBytes<'a>,
        current_v2: CatalogDefaultBytes<'a>,
    }

    struct CatalogIntegerDefault {
        present: bool,
        signed_value: i64,
        unsigned_value: u64,
    }

    enum CatalogIntegerDefaultStatus {
        Ok,
        Invalid,
        OutOfRange,
    }

    extern "Rust" {
        type VariableDefinitions;
        fn variable_definitions(upper: i64) -> Box<VariableDefinitions>;
        fn observe_definition(self: &mut VariableDefinitions, row: VariableDefinitionRef<'_>);
        fn publish_definitions(history: Box<VariableDefinitions>, version: &mut i64,
                               rows: &mut Vec<VariableDefinition>) -> bool;

        type RuntimeSettingsHistory;
        fn runtime_settings_history(upper: i64) -> Box<RuntimeSettingsHistory>;
        fn observe_setting(self: &mut RuntimeSettingsHistory, name: &[u8], version: i64,
                           deleted: bool, integer: bool, value: &[u8]);
        fn published_settings(self: &RuntimeSettingsHistory, facts: &mut PublishedRuntimeSettings) -> bool;

        type CoreSchemaHistory;
        fn core_schema_history(upper: i64) -> Box<CoreSchemaHistory>;
        fn includes_version(self: &CoreSchemaHistory, version: i64) -> bool;
        fn retain_revision(self: &mut CoreSchemaHistory, table: u64, column: u64, version: i64,
                           deleted: bool, slot: &mut usize) -> bool;
        fn visible_tables(self: &CoreSchemaHistory) -> Vec<usize>;
        fn visible_columns(self: &CoreSchemaHistory) -> Vec<usize>;
        fn decode_catalog_integer_defaults(
            physical_type: i32,
            fields: &CatalogIntegerDefaultFields<'_>,
            original: &mut CatalogIntegerDefault,
            current: &mut CatalogIntegerDefault,
        ) -> CatalogIntegerDefaultStatus;

        type ConnectionId;
        fn acquire_connection_id() -> Box<ConnectionId>;
        fn value(self: &ConnectionId) -> u32;

    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum NativeColumnType {
        Other,
        Signed32,
        Signed64,
        Varbinary,
        Signed16,
        Utf8mb4GeneralCi,
        Signed8,
        Signed24,
        Utf8mb4CharGeneralCi,
        DecimalResult,
        DateTimeResult,
        Timestamp,
        MysqlDateTime,
    }

    #[derive(Clone)]
    struct NativeColumnDefinition {
        id: i64,
        name: Vec<u8>,
        data_type: NativeColumnType,
        size: u32,
        key_position: i64,
        nullable: bool,
        visible: bool,
        generated: bool,
        not_null_relied: bool,
        not_null_validated: bool,
        not_null_enabled: bool,
        storage: NativeStorageColumn,
    }

    unsafe extern "C++" {
        include!("rust/service/sql-session/include/native_catalog.h");
        include!("rust/service/sql-session/include/native_transaction.h");

        #[namespace = "oceanbase::table_access"]
        type EngineStatement = table_access::point_adapter::EngineStatement;
        type NativeScanRow;
        type ScanSnapshot;
        fn capture_scan_snapshot(statement: &EngineStatement, code: &mut i32) -> UniquePtr<ScanSnapshot>;
        fn open_partition(self: &ScanSnapshot, table: u64, tablet: u64, catalog_version: i64,
            version: i64, layout: &NativeRowLayout, first: i64, last: i64, code: &mut i32) -> UniquePtr<NativeScanRow>;
        fn physical_schema_version(version: &mut i64) -> i32;
        type TimeZoneSnapshot;
        fn snapshot_time_zone(name: &[u8], refresh: bool, code: &mut i32) -> UniquePtr<TimeZoneSnapshot>;
        fn offset_at(self: &TimeZoneSnapshot, seconds: i64, from_utc: bool, offset: &mut i32) -> i32;
        fn allocate_native_object_id(deadline: i64, id: &mut u64) -> i32;
        fn allocate_native_schema_revision(version: &mut i64) -> i32;
        fn create_native_tablet(statement: Pin<&mut EngineStatement>, request: &NativeCreateTable,
            catalog_name: &[u8], id: u64, tablet: u64, version: i64) -> i32;
        fn remove_native_tablets(statement: Pin<&mut EngineStatement>, tablets: &[u64]) -> i32;
        fn lock_native_index_base(statement: Pin<&mut EngineStatement>, id: u64) -> i32;
        fn refresh_physical_catalog(expected_version: i64, deadline: i64) -> i32;
        fn mysql_datetime_epoch(storage: i64, epoch: &mut i64) -> i32;
        fn insert_native_point(
            statement: Pin<&mut EngineStatement>,
            table_id: u64,
            catalog_version: i64,
            table_version: i64,
            tablet_id: u64,
            layout: &NativeRowLayout,
            key: i64,
            has_payload: bool,
            payload: &[u8],
        ) -> i32;
        fn update_native_point(
            statement: Pin<&mut EngineStatement>,
            table_id: u64,
            catalog_version: i64,
            table_version: i64,
            tablet_id: u64,
            layout: &NativeRowLayout,
            key: i64,
            has_payload: bool,
            payload: &[u8],
            before: UniquePtr<NativeScanRow>,
        ) -> i32;
        fn get_native_point(
            statement: Pin<&mut EngineStatement>,
            table_id: u64,
            catalog_version: i64,
            table_version: i64,
            tablet_id: u64,
            layout: &NativeRowLayout,
            key: i64,
            code: &mut i32,
        ) -> UniquePtr<NativeScanRow>;
        fn cell<'a>(self: &'a NativeScanRow, column: usize) -> NativePointCell<'a>;
        type NativeFulltextScan;
        fn native_fulltext_indexes(table: u64, version: i64, catalog_version: i64,
            out: &mut Vec<NativeFulltextIndex>) -> i32;
        fn open_native_fulltext(statement: Pin<&mut EngineStatement>, request: &NativeFulltextRequest,
            code: &mut i32) -> UniquePtr<NativeFulltextScan>;
        fn terms(self: &NativeFulltextScan) -> usize;
        fn postings(self: Pin<&mut NativeFulltextScan>, term: usize, start: NativePostingStart,
            after: u64, out: &mut [u64], count: &mut usize, end: &mut bool) -> i32;
        fn lookup(self: Pin<&mut NativeFulltextScan>, doc: u64, row: &mut NativeIntegerRow,
            found: &mut bool) -> i32;
        fn native_ann_indexes(table: u64, version: i64, catalog_version: i64,
            out: &mut Vec<NativeAnnIndex>) -> i32;
        type NativeAnnScan;
        fn open_native_ann(statement: Pin<&mut EngineStatement>, request: &NativeAnnRequest,
            candidates: &mut Vec<u64>, code: &mut i32) -> UniquePtr<NativeAnnScan>;
        fn lookup(self: Pin<&mut NativeAnnScan>, vid: u64, row: &mut NativeIntegerRow,
            found: &mut bool) -> i32;
        fn scan_native_rows(
            statement: Pin<&mut EngineStatement>,
            request: &NativeScanRequest,
            layout: &NativeRowLayout,
            code: &mut i32,
        ) -> UniquePtr<NativeScanRow>;
        fn advance(self: Pin<&mut NativeScanRow>, found: &mut bool) -> i32;
        fn write_native_row(
            statement: Pin<&mut EngineStatement>, request: &NativeRowWrite, layout: &NativeRowLayout,
        ) -> i32;
    }
}

impl ffi::NativeColumnType {
    pub(crate) fn signed_width(self) -> Option<sql_types::IntegerWidth> {
        use sql_types::IntegerWidth;
        match self {
            Self::Signed8 => Some(IntegerWidth::Bits8),
            Self::Signed16 => Some(IntegerWidth::Bits16),
            Self::Signed24 => Some(IntegerWidth::Bits24),
            Self::Signed32 => Some(IntegerWidth::Bits32),
            Self::Signed64 => Some(IntegerWidth::Bits64),
            _ => None,
        }
    }

    pub fn is_utf8mb4(self) -> bool {
        matches!(self, Self::Utf8mb4GeneralCi | Self::Utf8mb4CharGeneralCi)
    }

    pub fn signed_column(width: sql_types::IntegerWidth) -> (Self, u32) {
        use sql_types::IntegerWidth;
        match width {
            IntegerWidth::Bits8 => (Self::Signed8, 4),
            IntegerWidth::Bits16 => (Self::Signed16, 6),
            IntegerWidth::Bits24 => (Self::Signed24, 9),
            IntegerWidth::Bits32 => (Self::Signed32, 11),
            IntegerWidth::Bits64 => (Self::Signed64, 20),
        }
    }
}
