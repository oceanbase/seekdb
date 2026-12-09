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

//! Rust name binding and authorization over published schema facts.

use std::collections::BTreeSet;


use crate::native_bridge::ffi::{NativeColumnDefinition, NativeColumnType};

pub(crate) const LOCAL_TENANT_ID: u64 = 1;

/// Authenticated identity supplied by the trusted connection boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionIdentity {
    tenant_id: u64,
    connection_id: u32,
    user_id: u64,
    active_roles: Vec<u64>,
}

impl SessionIdentity {
    pub fn from_authenticated_user(
        tenant_id: u64, connection_id: u32, user_id: u64, mut active_roles: Vec<u64>,
    ) -> Self {
        active_roles.sort_unstable();
        active_roles.dedup();
        Self { tenant_id, connection_id, user_id, active_roles }
    }
}

pub struct Session {
    identity: SessionIdentity,
    database: Option<Vec<u8>>,
}

impl Session {
    pub fn new(identity: SessionIdentity, database: Option<Vec<u8>>) -> Self {
        Self { identity, database }
    }

    pub(crate) fn database_name(&self) -> &[u8] {
        self.database.as_deref().unwrap_or_default()
    }

    pub(crate) fn connection_id(&self) -> u32 {
        self.identity.connection_id
    }

    pub(crate) fn account_id(&self) -> u64 {
        self.identity.user_id
    }

    pub(crate) fn active_roles(&self) -> &[u64] {
        &self.identity.active_roles
    }

    pub(crate) fn set_role_activation(&mut self, activation: sql_engine::RoleActivation) -> Result<(), CatalogError> {
        use sql_engine::RoleActivation;

        let mut roles = match activation {
            RoleActivation::None => Vec::new(),
            RoleActivation::Default | RoleActivation::All => {
                let version = current_catalog_version()?;
                let active = crate::native_principal::active_roles_at(
                    version, self.identity.user_id, matches!(activation, RoleActivation::All),
                )?;
                ensure_login_version(version)?;
                active
            }
        };
        roles.sort_unstable();
        roles.dedup();
        self.identity.active_roles = roles;
        Ok(())
    }

    pub fn use_database(&mut self, name: &[u8]) -> Result<(), CatalogError> {
        let database = {
            let mut catalog = self.catalog()?;
            let database = catalog.database(Some(name))?;
            if catalog.permissions(&database.name, None)? == 0 {
                return Err(CatalogError::AccessDenied);
            }
            catalog.ensure_current()?;
            database.name
        };
        self.database = Some(database);
        Ok(())
    }

    pub fn catalog(&self) -> Result<Catalog<'_>, CatalogError> {
        self.catalog_from(EngineSnapshot::open()?)
    }

    pub fn catalog_from<S: SnapshotSource>(&self, snapshot: S) -> Result<Catalog<'_, S>, CatalogError> {
        let stamp = snapshot.stamp();
        if stamp.tenant_id != self.identity.tenant_id {
            return Err(CatalogError::WrongTenant);
        }
        Ok(Catalog { session: self, snapshot, stamp })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Select,
    Insert,
    Update,
    Delete,
    Create,
    Index,
    Drop,
}

impl Access {
    fn mask(self) -> u8 {
        match self {
            Self::Select => 1,
            Self::Insert => 2,
            // The point predicate reads the key and the assignment writes the payload.
            Self::Update => 1 | 4,
            Self::Delete => 1 | 8,
            Self::Create => 16,
            Self::Index => 32,
            Self::Drop => 64,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogError {
    NoDatabase,
    InvalidIdentifier,
    UnknownDatabase,
    UnknownTable,
    AmbiguousName,
    UnsupportedTable,
    AccessDenied,
    StaleCatalog,
    WrongTenant,
    WrongSession,
    WrongAccess,
    Engine(i32),
    InvalidSnapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SnapshotStamp {
    pub tenant_id: u64,
    pub version: i64,
    pub case_sensitive: bool,
}

pub struct DatabaseDefinition {
    pub id: u64,
    pub version: i64,
    pub name: Vec<u8>,
    pub recycled: bool,
}

pub struct TableDefinition {
    pub id: u64,
    pub version: i64,
    pub name: Vec<u8>,
    pub ordinary: bool,
    pub hidden: bool,
    pub recycled: bool,
    pub index: bool,
}

pub(crate) struct NativeIndexFact {
    pub id: u64,
    pub version: i64,
    pub tablet_id: u64,
    pub name: Vec<u8>,
    pub ordinary_local: bool,
    pub available: bool,
    pub partitioned: bool,
}

struct TableStorageFacts {
    version: i64,
    tablet_id: u64,
    partitioned: bool,
    index_organized: bool,
}

pub use catalog_metadata::grants::Grant;

pub struct Principal {
    pub locked: bool,
    pub is_role: bool,
    pub privileges: u8,
    pub roles: Vec<u64>,
    pub grants: Vec<Grant>,
}

/// All metadata methods read the pinned stamp. Only current_stamp reads the
/// latest publication, so the caller can reject stale plans before execution.
pub trait SnapshotSource {
    fn stamp(&self) -> SnapshotStamp;
    fn current_stamp(&self) -> Result<SnapshotStamp, CatalogError>;
    fn databases(&mut self) -> Result<Vec<DatabaseDefinition>, CatalogError>;
    fn tables(&mut self, database_id: u64) -> Result<Vec<TableDefinition>, CatalogError>;
    fn principal(&mut self, id: u64) -> Result<Option<Principal>, CatalogError>;
}

pub struct Catalog<'session, S = EngineSnapshot> {
    session: &'session Session,
    snapshot: S,
    stamp: SnapshotStamp,
}

pub struct TableMetadata {
    database_id: u64,
    database_version: i64,
    database_name: Vec<u8>,
    table_name: Vec<u8>,
    table_id: u64,
    table_version: i64,
    stamp: SnapshotStamp,
}

pub struct Table {
    metadata: TableMetadata,
    identity: SessionIdentity,
    access: Access,
}

impl std::ops::Deref for Table {
    type Target = TableMetadata;

    fn deref(&self) -> &TableMetadata {
        &self.metadata
    }
}

impl TableMetadata {
    pub(crate) fn catalog_version(&self) -> i64 {
        self.stamp.version
    }

    pub fn database_id(&self) -> u64 {
        self.database_id
    }

    pub fn database_version(&self) -> i64 {
        self.database_version
    }

    pub fn id(&self) -> u64 {
        self.table_id
    }

    pub fn version(&self) -> i64 {
        self.table_version
    }

    pub(crate) fn names(&self) -> (&[u8], &[u8]) {
        (&self.database_name, &self.table_name)
    }
}

impl Catalog<'_, EngineSnapshot> {
    pub(crate) fn create_target(
        &mut self, database: Option<&[u8]>, name: &[u8],
    ) -> Result<(DatabaseDefinition, Vec<u8>, bool), CatalogError> {
        if !valid_identifier(name) {
            return Err(CatalogError::InvalidIdentifier);
        }
        let database = self.database(database)?;
        let name = if self.snapshot.case_mode == 1 { name.to_ascii_lowercase() } else { name.to_vec() };
        let mask = Access::Create.mask();
        if self.permissions(&database.name, Some(&name))? & mask != mask {
            return Err(CatalogError::AccessDenied);
        }
        let occupied = self.snapshot.tables(database.id)?.into_iter().any(|table| {
            !table.hidden && !table.recycled && !table.index
                && name_matches(self.stamp.case_sensitive, &name, &table.name)
        });
        self.ensure_current()?;
        Ok((database, name, occupied))
    }

    pub(crate) fn create_database_target(&mut self, name: &[u8]) -> Result<(Vec<u8>, bool), CatalogError> {
        if !valid_identifier(name) || name.len() > 64 {
            return Err(CatalogError::InvalidIdentifier);
        }
        let name = if self.snapshot.case_mode == 1 { name.to_ascii_lowercase() } else { name.to_vec() };
        if self.permissions(&name, None)? & Access::Create.mask() == 0 {
            return Err(CatalogError::AccessDenied);
        }
        let exists = self.snapshot.databases()?.into_iter().any(|database| {
            !database.recycled && name_matches(self.stamp.case_sensitive, &database.name, &name)
        });
        self.ensure_current()?;
        Ok((name, exists))
    }

    pub(crate) fn authorize_index_create(&mut self, database: u64, base: u64) -> Result<(), CatalogError> {
        let target = self.snapshot.tables(database)?.into_iter()
            .find(|table| table.id == base).ok_or(CatalogError::StaleCatalog)?;
        let database = self.snapshot.databases()?.into_iter()
            .find(|candidate| candidate.id == database && !candidate.recycled)
            .ok_or(CatalogError::StaleCatalog)?;
        self.resolve(Some(&database.name), &target.name, Access::Index)?;
        Ok(())
    }

    pub(crate) fn ddl_identity(&self) -> (u64, u64, i32) {
        (self.stamp.tenant_id, self.session.identity.user_id, self.snapshot.case_mode)
    }
    pub(crate) fn require_row_storage(&mut self, table: &Table) -> Result<u64, CatalogError> {
        self.require_base_storage(table, false)
    }

    pub(crate) fn require_base_storage(&mut self, table: &Table, allow_indexes: bool) -> Result<u64, CatalogError> {
        self.ensure_current()?;
        if table.stamp != self.stamp {
            return Err(CatalogError::StaleCatalog);
        }
        let (facts, has_indexes) = table_access::read_transaction(|statement| {
            use table_access::tables;
            let mut facts = None;
            tables::visit_definitions(statement, self.stamp.version, Some(&[table.id()]), |row| {
                facts = Some(TableStorageFacts {
                    version: row.version,
                    tablet_id: row.tablet,
                    partitioned: row.is_partitioned(),
                    index_organized: row.is_index_organized(),
                });
                Ok(())
            })?;
            let mut has_indexes = false;
            if !allow_indexes {
                tables::visit_indexes(statement, table.id(), self.stamp.version, |_| {
                    has_indexes = true;
                    Ok(())
                })?;
            }
            Ok((facts.ok_or(table_access::Error::TableNotExist)?, has_indexes))
        })
        .map_err(|error| CatalogError::Engine(error.code()))?;
        if facts.version != table.version() {
            return Err(CatalogError::StaleCatalog);
        }
        if facts.partitioned || !facts.index_organized || has_indexes {
            return Err(CatalogError::UnsupportedTable);
        }
        if facts.tablet_id == 0 {
            return Err(CatalogError::InvalidSnapshot);
        }
        use table_access::relations::Relation;
        let restricted = table_access::read_transaction(|statement| {
            for relation in [Relation::Constraint, Relation::ForeignKey, Relation::Trigger] {
                let mut found = false;
                relation.visit_live(statement, table.id(), table.version(), |_| {
                    found = true;
                    Ok(())
                })?;
                if found {
                    return Ok(true);
                }
            }
            Ok(false)
        }).map_err(|error| match error {
            table_access::Error::InvalidData => CatalogError::InvalidSnapshot,
            _ => CatalogError::Engine(error.code()),
        })?;
        self.ensure_current()?;
        if restricted { Err(CatalogError::UnsupportedTable) } else { Ok(facts.tablet_id) }
    }

    pub(crate) fn columns(&mut self, table: &Table) -> Result<Vec<NativeColumnDefinition>, CatalogError> {
        if table.identity != self.session.identity {
            return Err(CatalogError::WrongSession);
        }
        if table.stamp != self.stamp {
            return Err(CatalogError::StaleCatalog);
        }
        self.columns_at(table.id(), table.version())
    }

    pub(crate) fn fulltext_indexes(&mut self, table: &Table) -> Result<Vec<catalog_metadata::FulltextIndex>, CatalogError> {
        self.validate(table, Access::Select)?;
        let mut indexes = Vec::new();
        let code = crate::native_bridge::ffi::native_fulltext_indexes(
            table.id(), table.version(), table.catalog_version(), &mut indexes,
        );
        if code != 0 {
            return Err(CatalogError::Engine(code));
        }
        self.ensure_current()?;
        Ok(indexes.into_iter().map(|index| catalog_metadata::FulltextIndex {
            id: index.id, version: index.version, name: index.name, column: index.column,
        }).collect())
    }

    pub(crate) fn ann_indexes(&mut self, table: &TableMetadata) -> Result<Vec<catalog_metadata::AnnIndex>, CatalogError> {
        if table.stamp != self.stamp {
            return Err(CatalogError::StaleCatalog);
        }
        let mut indexes = Vec::new();
        let code = crate::native_bridge::ffi::native_ann_indexes(
            table.id(), table.version(), table.catalog_version(), &mut indexes,
        );
        if code != 0 {
            return Err(CatalogError::Engine(code));
        }
        self.ensure_current()?;
        Ok(indexes.into_iter().map(|index| catalog_metadata::AnnIndex {
            id: index.id, version: index.version, name: index.name,
            column: index.column, dimension: index.dimension,
        }).collect())
    }

    pub(crate) fn indexes(&mut self, table: &Table) -> Result<Vec<NativeIndexFact>, CatalogError> {
        if table.identity != self.session.identity || table.stamp != self.stamp {
            return Err(CatalogError::StaleCatalog);
        }
        self.ensure_current()?;
        let mut indexes = table_access::read_transaction(|statement| {
            let mut indexes = Vec::new();
            table_access::tables::visit_indexes(statement, table.id(), self.stamp.version, |row| {
                let name = row.index_name().ok_or(table_access::Error::InvalidData)?;
                indexes.push(NativeIndexFact {
                    id: row.id,
                    version: row.version,
                    tablet_id: row.tablet,
                    name: name.to_vec(),
                    ordinary_local: row.is_ordinary_local_index(),
                    available: row.is_available_index(),
                    partitioned: row.is_partitioned(),
                });
                Ok(())
            })?;
            Ok(indexes)
        })
        .map_err(|error| CatalogError::Engine(error.code()))?;
        self.ensure_current()?;
        indexes.sort_by_key(|index| index.id);
        Ok(indexes)
    }

    pub(crate) fn column_definitions(&self, table: &Table)
        -> Result<Vec<catalog_metadata::column_history::ColumnDefinition>, CatalogError> {
        if table.identity != self.session.identity {
            return Err(CatalogError::WrongSession);
        }
        if table.stamp != self.stamp {
            return Err(CatalogError::StaleCatalog);
        }
        self.ensure_current()?;
        let result = columns::definitions(table.id(), table.version())?;
        self.ensure_current()?;
        Ok(result)
    }

    pub(crate) fn columns_at(
        &self, id: u64, version: i64,
    ) -> Result<Vec<NativeColumnDefinition>, CatalogError> {
        self.ensure_current()?;
        let columns = columns::columns(id, version)?;
        self.ensure_current()?;
        Ok(columns)
    }
}

pub(crate) fn latest_catalog_rows<T>(
    version: i64, history: Vec<T>, identity: impl Fn(&T) -> (i64, i64),
) -> Result<std::collections::BTreeMap<i64, T>, CatalogError> {
    catalog_metadata::revision::latest_rows(version, history, identity)
        .map_err(|_| CatalogError::InvalidSnapshot)
}

pub(crate) fn row_columns(columns: &[NativeColumnDefinition])
    -> Option<(&NativeColumnDefinition, &NativeColumnDefinition)>
{
    let [first, second] = columns else {
        return None;
    };
    let (key, payload) = if first.key_position == 1 {
        (first, second)
    } else {
        (second, first)
    };
    (key.key_position == 1
        && matches!(key.data_type, NativeColumnType::Signed32 | NativeColumnType::Signed64)
        && payload.key_position == 0
        && payload.data_type == NativeColumnType::Varbinary
        && columns.iter().all(|column| column.visible && !column.generated))
        .then_some((key, payload))
}

pub(crate) fn point_layout(
    key: &NativeColumnDefinition, payload: &NativeColumnDefinition,
) -> crate::native_bridge::ffi::NativeRowLayout {
    crate::native_bridge::ffi::NativeRowLayout {
        columns: vec![storage_column(key), storage_column(payload)],
        key_columns: 1,
    }
}

pub(crate) fn storage_column(
    column: &NativeColumnDefinition,
) -> crate::native_bridge::ffi::NativeStorageColumn {
    let mut storage = column.storage.clone();
    storage.nullable_for_read = column.nullable && !column.not_null_relied && !column.not_null_validated;
    storage.nullable_for_write = column.nullable && !column.not_null_enabled;
    storage
}

impl<S: SnapshotSource> Catalog<'_, S> {
    pub fn version(&self) -> i64 {
        self.stamp.version
    }

    pub fn validate(&mut self, table: &Table, access: Access) -> Result<(), CatalogError> {
        if table.identity != self.session.identity {
            return Err(CatalogError::WrongSession);
        }
        if table.access != access {
            return Err(CatalogError::WrongAccess);
        }
        if table.stamp != self.stamp {
            return Err(CatalogError::StaleCatalog);
        }
        let current = self.resolve(Some(&table.database_name), &table.table_name, access)?;
        if (current.database_id, current.database_version, current.table_id, current.table_version)
            != (table.database_id, table.database_version, table.table_id, table.table_version)
        {
            return Err(CatalogError::StaleCatalog);
        }
        Ok(())
    }

    pub(crate) fn authorize_drop(
        &mut self, database: Option<&[u8]>, table: &[u8],
    ) -> Result<Vec<u8>, CatalogError> {
        if !valid_identifier(table) {
            return Err(CatalogError::InvalidIdentifier);
        }
        let database = self.database(database)?;
        let name = if self.stamp.case_sensitive { table.to_vec() } else { table.to_ascii_lowercase() };
        if self.permissions(&database.name, Some(&name))? & Access::Drop.mask() == 0 {
            return Err(CatalogError::AccessDenied);
        }
        Ok(database.name)
    }

    pub fn resolve(
        &mut self, database: Option<&[u8]>, table: &[u8], access: Access,
    ) -> Result<Table, CatalogError> {
        let table = self.lookup_table(database, table)?;
        self.authorize(table, access)
    }

    pub(crate) fn lookup_table(
        &mut self, database: Option<&[u8]>, table: &[u8],
    ) -> Result<TableMetadata, CatalogError> {
        if !valid_identifier(table) {
            return Err(CatalogError::InvalidIdentifier);
        }
        let db = self.database(database)?;
        let sensitive = self.stamp.case_sensitive;
        let table = one_match(
            self.snapshot.tables(db.id)?.into_iter().filter(|fact| {
                !fact.hidden && !fact.recycled && !fact.index && name_matches(sensitive, table, &fact.name)
            }),
            CatalogError::UnknownTable,
        )?;
        if !table.ordinary {
            return Err(CatalogError::UnsupportedTable);
        }
        Ok(TableMetadata {
            database_id: db.id,
            database_version: db.version,
            database_name: db.name,
            table_name: table.name,
            table_id: table.id,
            table_version: table.version,
            stamp: self.stamp,
        })
    }

    pub(crate) fn authorize(&mut self, metadata: TableMetadata, access: Access) -> Result<Table, CatalogError> {
        if metadata.stamp != self.stamp {
            return Err(CatalogError::StaleCatalog);
        }
        self.ensure_current()?;
        let permission = self.permissions(&metadata.database_name, Some(&metadata.table_name))?;
        if (permission & access.mask()) != access.mask() {
            return Err(CatalogError::AccessDenied);
        }
        Ok(Table { metadata, identity: self.session.identity.clone(), access })
    }

    fn database(&mut self, name: Option<&[u8]>) -> Result<DatabaseDefinition, CatalogError> {
        let database = name.or(self.session.database.as_deref()).ok_or(CatalogError::NoDatabase)?;
        if !valid_identifier(database) {
            return Err(CatalogError::InvalidIdentifier);
        }
        self.ensure_current()?;
        let sensitive = self.stamp.case_sensitive;
        one_match(
            self.snapshot.databases()?.into_iter()
                .filter(|fact| !fact.recycled && name_matches(sensitive, database, &fact.name)),
            CatalogError::UnknownDatabase,
        )
    }

    fn ensure_current(&self) -> Result<(), CatalogError> {
        if self.snapshot.current_stamp()? != self.stamp {
            return Err(CatalogError::StaleCatalog);
        }
        Ok(())
    }

    fn permissions(&mut self, database: &[u8], table: Option<&[u8]>) -> Result<u8, CatalogError> {
        let identity = &self.session.identity;
        let user = self.snapshot.principal(identity.user_id)?.filter(|user| !user.locked && !user.is_role)
            .ok_or(CatalogError::AccessDenied)?;
        let mut privileges = privileges_for(&user, database, table);
        let mut pending: Vec<_> = identity.active_roles.iter().copied()
            .filter(|role| user.roles.contains(role)).collect();
        let mut visited = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if visited.insert(id) {
                if let Some(role) = self.snapshot.principal(id)?.filter(|principal| principal.is_role) {
                    privileges |= privileges_for(&role, database, table);
                    pending.extend(role.roles);
                }
            }
        }
        Ok(privileges)
    }
}

fn privileges_for(principal: &Principal, database: &[u8], table: Option<&[u8]>) -> u8 {
    principal.privileges | catalog_metadata::grants::for_object(&principal.grants, database, table)
}

pub(crate) use catalog_metadata::name_matches;

fn valid_identifier(name: &[u8]) -> bool {
    !name.is_empty() && std::str::from_utf8(name).is_ok() && !name.contains(&0)
}

fn one_match<T>(mut matches: impl Iterator<Item = T>, missing: CatalogError) -> Result<T, CatalogError> {
    let first = matches.next().ok_or(missing)?;
    if matches.next().is_some() {
        return Err(CatalogError::AmbiguousName);
    }
    Ok(first)
}

pub struct EngineSnapshot {
    catalog: table_access::snapshot::CatalogSnapshot,
    stamp: SnapshotStamp,
    case_mode: i32,
}

impl EngineSnapshot {
    fn open() -> Result<Self, CatalogError> {
        use crate::runtime_settings::RuntimeSettingsHistory;
        use table_access::{CatalogTable, Error, read_transaction, snapshot::CatalogSnapshot};

        const CATALOG_INTEGER_TYPE: i64 = 5;
        let (catalog, case_mode) = read_transaction(|statement| {
            let catalog = CatalogSnapshot::capture(statement)?;
            let mut history = RuntimeSettingsHistory::new(catalog.version());
            statement.scan_text_prefix(
                CatalogTable::SystemVariableHistory,
                b"lower_case_table_names",
                &["name", "schema_version", "is_deleted", "data_type", "value"],
                |row| {
                    let name = row.bytes(0)?.ok_or(Error::NullValue)?;
                    let revision = row.integer(1)?.ok_or(Error::NullValue)?;
                    let deleted = row.integer(2)?.ok_or(Error::NullValue)? != 0;
                    let integer = row.integer(3)? == Some(CATALOG_INTEGER_TYPE);
                    let value = row.bytes(4)?.unwrap_or_default();
                    history.observe_setting(name, revision, deleted, integer, value);
                    Ok(())
                },
            )?;
            Ok((catalog, history.name_case_mode()))
        })
        .map_err(|error| CatalogError::Engine(error.code()))?;
        let case_mode = case_mode.ok_or(CatalogError::InvalidSnapshot)?;
        let stamp = SnapshotStamp {
            tenant_id: LOCAL_TENANT_ID,
            version: catalog.version(),
            case_sensitive: case_mode == 0,
        };
        Ok(Self { catalog, stamp, case_mode })
    }
}

impl SnapshotSource for EngineSnapshot {
    fn stamp(&self) -> SnapshotStamp {
        self.stamp
    }

    fn current_stamp(&self) -> Result<SnapshotStamp, CatalogError> {
        let version = current_catalog_version()?;
        if version == self.stamp.version {
            Ok(self.stamp)
        } else {
            Ok(Self::open()?.stamp)
        }
    }

    fn databases(&mut self) -> Result<Vec<DatabaseDefinition>, CatalogError> {
        self.catalog.read(|statement, version| {
            let mut rows = Vec::new();
            table_access::catalog::visit_databases(statement, version, None, |database| {
                rows.push(DatabaseDefinition {
                    id: database.id, version: database.version,
                    name: database.name.to_vec(), recycled: database.recycled,
                });
                Ok(())
            })?;
            Ok(rows)
        }).map_err(|err| CatalogError::Engine(err.code()))
    }

    fn tables(&mut self, database_id: u64) -> Result<Vec<TableDefinition>, CatalogError> {
        self.catalog.read(|statement, version| {
            let mut rows = Vec::new();
            table_access::tables::visit_definitions(statement, version, None, |table| {
                if table.database == database_id {
                    rows.push(TableDefinition {
                        id: table.id,
                        version: table.version,
                        name: table.name.to_vec(),
                        ordinary: table.is_user_table(),
                        hidden: table.is_user_hidden(),
                        recycled: table.is_recycled(),
                        index: table.is_index(),
                    });
                }
                Ok(())
            })?;
            Ok(rows)
        })
        .map_err(|error| CatalogError::Engine(error.code()))
    }

    fn principal(&mut self, id: u64) -> Result<Option<Principal>, CatalogError> {
        crate::native_principal::principal(self.stamp.version, id)
    }
}

pub(crate) fn login_candidates(version: i64, name: &[u8]) -> Result<Vec<(u64, i64)>, CatalogError> {
    use table_access::{read_transaction, CatalogTable, Error};
    let history = read_transaction(|statement| {
        let mut revisions = Vec::new();
        statement.scan(CatalogTable::UserHistory, &["user_id", "schema_version", "is_deleted", "user_name"], |row| {
            let id = row.integer(0)?.ok_or(Error::Unexpected)?;
            let revision = row.integer(1)?.ok_or(Error::Unexpected)?;
            let deleted = row.integer(2)?.ok_or(Error::Unexpected)? != 0;
            let matches = !deleted && row.bytes(3)?.ok_or(Error::Unexpected)? == name;
            revisions.push((id, revision, matches));
            Ok(())
        })?;
        Ok(revisions)
    }).map_err(|e| CatalogError::Engine(e.code()))?;
    Ok(latest_catalog_rows(version, history, |&(id, revision, _)| (id, revision))?.into_values()
        .filter_map(|(id, version, matches)| matches.then_some((id as u64, version)))
        .collect())
}

pub(crate) struct LoginPolicy {
    pub invited_nodes: Vec<u8>,
    pub activate_all_roles: bool,
    pub requires_init_connect: bool,
    pub password_lifetime_days: u16,
}

pub(crate) fn login_policy(version: i64) -> Result<LoginPolicy, CatalogError> {
    use table_access::{CatalogTable, Error, read_transaction};

    #[derive(Clone, Copy)]
    enum LoginSetting {
        ActivateAllRoles = 1,
        InitConnect,
        PasswordLifetime,
        InvitedNodes,
    }

    let revisions = read_transaction(|statement| {
        let mut revisions = Vec::new();
        statement.scan(
            CatalogTable::SystemVariableHistory,
            &["name", "schema_version", "is_deleted", "value"],
            |row| {
                let name = row.bytes(0)?.ok_or(Error::Unexpected)?;
                let version = row.integer(1)?.ok_or(Error::Unexpected)?;
                let deleted = row.integer(2)?.ok_or(Error::Unexpected)? != 0;
                let setting = match name {
                    b"activate_all_roles_on_login" => LoginSetting::ActivateAllRoles,
                    b"init_connect" => LoginSetting::InitConnect,
                    b"default_password_lifetime" => LoginSetting::PasswordLifetime,
                    b"ob_tcp_invited_nodes" => LoginSetting::InvitedNodes,
                    _ => return Ok(()),
                };
                let value = if deleted {
                    None
                } else {
                    Some(row.bytes(3)?.ok_or(Error::Unexpected)?.to_vec())
                };
                revisions.push((setting, version, value));
                Ok(())
            },
        )?;
        Ok(revisions)
    })
    .map_err(|error| CatalogError::Engine(error.code()))?;
    let visible = latest_catalog_rows(version, revisions, |row| (row.0 as i64, row.1))?;
    let value = |setting: LoginSetting| {
        visible
            .get(&(setting as i64))
            .and_then(|row| row.2.as_deref())
            .ok_or(CatalogError::InvalidSnapshot)
    };
    let activate_all = match value(LoginSetting::ActivateAllRoles)? {
        b"1" => true,
        b"0" => false,
        _ => return Err(CatalogError::InvalidSnapshot),
    };
    let init_connect = !value(LoginSetting::InitConnect)?.is_empty();
    let password_lifetime_days = std::str::from_utf8(value(LoginSetting::PasswordLifetime)?).ok()
        .and_then(|s| s.parse::<u16>().ok()).ok_or(CatalogError::InvalidSnapshot)?;
    Ok(LoginPolicy {
        invited_nodes: value(LoginSetting::InvitedNodes)?.to_vec(), activate_all_roles: activate_all,
        requires_init_connect: init_connect, password_lifetime_days,
    })
}

pub(crate) fn ensure_login_version(version: i64) -> Result<(), CatalogError> {
    if current_catalog_version()? != version {
        return Err(CatalogError::StaleCatalog);
    }
    Ok(())
}

pub(crate) fn current_catalog_version() -> Result<i64, CatalogError> {
    table_access::read_transaction(table_access::catalog::committed_schema_version)
        .map_err(|error| CatalogError::Engine(error.code()))
}

mod columns;
pub(crate) use columns::adapt as adapt_column;
