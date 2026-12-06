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
use crate::native_connection::{NativeConnection, complete_native_login, new_native_connection};
use crate::native_ddl::persist_native_table;
use crate::native_catalog::{native_login_candidates, native_login_credential, native_login_policy};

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
        PasswordExpired,
        OutOfRange,
        NullKey,
        TooManyStatements,
        UnknownStatement,
        Internal,
        Engine,
    }

    struct NativeConnectionResult {
        code: NativeConnectionCode,
        engine_error: i32,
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

    #[derive(Clone, Copy, Default)]
    struct NativePointParameter {
        mysql_type: u16,
        type_flags: u8,
        present: bool,
    }

    enum NativeKeyKind {
        Null,
        Signed,
        Unsigned,
    }

    struct NativeKeyValue {
        kind: NativeKeyKind,
        value: u64,
    }

    #[derive(Clone)]
    struct NativeRowLayout {
        // Physical projection order, with rowkey columns first.
        columns: Vec<NativeStorageColumn>,
        key_columns: u32,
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

    struct NativePointRow {
        found: bool,
        is_null: bool,
        payload: Vec<u8>,
    }

    #[derive(Default)]
    struct NativeTextResult {
        columns: Vec<NativeTextColumn>,
        rows: Vec<NativeTextRow>,
    }

    struct NativeTextColumn {
        field: NativePointColumn,
        kind: NativeColumnType,
        is_unsigned: bool,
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

        fn native_login_credential(id: u64, version: i64, out: &mut LoginCredential) -> NativeConnectionResult;
        fn native_login_candidates(version: i64, name: &[u8],
            candidates: &mut Vec<NativeLoginKey>) -> NativeConnectionResult;
        fn native_login_policy(source: &NativeCatalog, version: i64,
            policy: &mut NativeLoginPolicy) -> NativeConnectionResult;
        fn complete_native_login(source: &NativeCatalog, version: i64, user: u64, policy: &NativeLoginPolicy,
            password_changed_at: i64, now: i64, roles: &mut Vec<u64>) -> NativeConnectionResult;

        type ConnectionId;
        fn acquire_connection_id() -> Box<ConnectionId>;
        fn value(self: &ConnectionId) -> u32;

        type NativeConnection;
        fn persist_native_table(request: &NativeCreateTable, deadline: i64) -> i32;
        fn new_native_connection(tenant: u64, connection: Box<ConnectionId>, user: u64, roles: &[u64]) -> Box<NativeConnection>;
        fn native_in_transaction(self: &NativeConnection) -> bool;
        fn native_autocommit(self: &NativeConnection) -> bool;
        fn native_use_database(self: &mut NativeConnection, name: &[u8]) -> NativeConnectionResult;
        fn native_query(
            self: &mut NativeConnection, sql: &[u8], timeout_us: u64, low: usize, high: usize,
            out: &mut NativeTextResult,
        ) -> NativeConnectionResult;
        fn native_prepare(
            self: &mut NativeConnection, sql: &[u8], low: usize, high: usize,
            columns: &mut Vec<NativePointColumn>,
        ) -> NativeConnectionResult;
        fn native_point_parameter(self: &NativeConnection, id: u32, meta: &mut NativePointParameter)
            -> NativeConnectionResult;
        fn native_point_select(
            self: &mut NativeConnection, id: u32, key: NativeKeyValue,
            meta: NativePointParameter, columns: &mut Vec<NativePointColumn>, row: &mut NativePointRow,
        ) -> NativeConnectionResult;
        fn native_close_statement(self: &mut NativeConnection, id: u32);
        fn native_disconnect(self: &mut NativeConnection) -> NativeConnectionResult;
    }

    struct NativeCatalogStamp {
        tenant_id: u64,
        version: i64,
        case_mode: i32,
    }

    struct NativeTableDefinition {
        id: u64,
        version: i64,
        name: Vec<u8>,
        ordinary: bool,
        hidden: bool,
        recycled: bool,
        index: bool,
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

    struct NativeColumnHistory {
        version: i64,
        deleted: bool,
        column: NativeColumnDefinition,
    }

    struct NativeTableStorageFacts {
        version: i64,
        tablet_id: u64,
        partitioned: bool,
        index_organized: bool,
        secondary_index_count: i64,
    }

    struct NativeIndexFact {
        id: u64,
        version: i64,
        tablet_id: u64,
        name: Vec<u8>,
        ordinary_local: bool,
        available: bool,
        partitioned: bool,
    }

    struct NativeGrantRevision {
        version: i64,
        deleted: bool,
        database: Vec<u8>,
        table: Vec<u8>,
        privileges: u8,
    }

    struct NativeAccountRevision {
        id: i64,
        version: i64,
        deleted: bool,
        locked: bool,
        is_role: bool,
        privileges: u8,
    }

    struct LoginCredential {
        host: Vec<u8>,
        verifier: Vec<u8>,
        cipher: Vec<u8>,
        issuer: Vec<u8>,
        subject: Vec<u8>,
        changed_at: i64,
        tls_type: i64,
        locked: bool,
        role: bool,
    }

    struct NativeLoginKey {
        id: u64,
        version: i64,
    }

    #[repr(u8)]
    enum LoginSetting { ActivateAllRoles = 1, InitConnect, PasswordLifetime, InvitedNodes }

    struct NativeLoginSetting {
        setting: LoginSetting,
        version: i64,
        deleted: bool,
        value: Vec<u8>,
    }

    struct NativeLoginPolicy {
        invited_nodes: Vec<u8>,
        activate_all_roles: bool,
        requires_init_connect: bool,
        password_lifetime_days: u16,
    }

    struct NativeRoleRevision {
        id: i64,
        version: i64,
        deleted: bool,
        disabled: bool,
    }

    struct NativePrincipal {
        accounts: Vec<NativeAccountRevision>,
        roles: Vec<NativeRoleRevision>,
        grants: Vec<NativeGrantRevision>,
    }

    unsafe extern "C++" {
        include!("rust/sql-binding/include/native_catalog.h");

        type NativeCatalog;
        fn native_catalog_stamp(stamp: &mut NativeCatalogStamp) -> i32;
        fn open_native_catalog(stamp: &mut NativeCatalogStamp, code: &mut i32) -> UniquePtr<NativeCatalog>;
        fn tables(
            self: Pin<&mut NativeCatalog>,
            database_id: u64,
            out: &mut Vec<NativeTableDefinition>,
        ) -> i32;
        fn column_history(
            self: &NativeCatalog,
            table_id: u64,
            out: &mut Vec<NativeColumnHistory>,
        ) -> i32;
        fn table_storage_facts(
            self: Pin<&mut NativeCatalog>,
            table_id: u64,
            out: &mut NativeTableStorageFacts,
        ) -> i32;
        fn index_facts(self: Pin<&mut NativeCatalog>, table_id: u64, out: &mut Vec<NativeIndexFact>) -> i32;
        fn login_settings(self: &NativeCatalog, out: &mut Vec<NativeLoginSetting>) -> i32;
        fn account_history(self: &NativeCatalog, id: u64, out: &mut Vec<NativeAccountRevision>) -> i32;
        fn role_history(self: &NativeCatalog, id: u64, out: &mut Vec<NativeRoleRevision>) -> i32;
        fn principal(self: &NativeCatalog, id: u64, out: &mut NativePrincipal) -> i32;
    }

    unsafe extern "C++" {
        include!("rust/sql-binding/include/native_transaction.h");

        #[namespace = "oceanbase::table_access"]
        type EngineStatement = table_access::point_adapter::EngineStatement;
        type NativeScanRow;
        fn publish_native_table(request: &NativeCreateTable) -> i32;
        fn stage_native_table(statement: Pin<&mut EngineStatement>, request: &NativeCreateTable,
            id: u64, tablet: u64, version: &mut i64) -> i32;
        fn lock_native_index_base(statement: Pin<&mut EngineStatement>, id: u64) -> i32;
        fn refresh_native_catalog() -> i32;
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

    pub(crate) fn signed_column(width: sql_types::IntegerWidth) -> (Self, u32) {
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
