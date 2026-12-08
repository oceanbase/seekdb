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

use std::ops::ControlFlow;

use crate::bridge::ffi;
use crate::{checked, with_transaction, Error, Result};

/// Physical identities from the built-in system catalog.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u64)]
pub enum CatalogTable {
    CoreCells = 1,
    TableDefinitions = 3,
    ColumnDefinitions = 4,
    DdlOperations = 5,
    TableHistory = 12,
    ColumnHistory = 13,
    Partitions = 100,
    PartitionHistory = 101,
    Subpartitions = 102,
    SubpartitionHistory = 103,
    PartitionTemplate = 106,
    PartitionTemplateHistory = 107,
    SystemVariableHistory = 108,
    ForeignKeyHistory = 110,
    ConstraintDefinitions = 111,
    ConstraintHistory = 112,
    TriggerHistory = 114,
    Users = 1000,
    UserHistory = 1001,
    Databases = 1002,
    DatabaseHistory = 1003,
    TablePrivilegeHistory = 1007,
    DatabasePrivileges = 1008,
    DatabasePrivilegeHistory = 1009,
    SystemVariables = 1010,
    SystemStatistics = 1011,
    OutlineHistory = 1019,
    ForeignKeyColumnHistory = 1023,
    AutoIncrement = 1024,
    RoutineHistory = 1027,
    PackageHistory = 1031,
    OriginalTableVersion = 1033,
    RoleGranteeHistory = 1041,
    SystemPrivilegeHistory = 1044,
    ObjectPrivilegeHistory = 1046,
    TimeZoneNames = 1049,
    TimeZoneTransitions = 1050,
    TimeZoneTypes = 1051,
    ConstraintColumnHistory = 1053,
    DdlTaskStatus = 1060,
    OptimizerPreferences = 1068,
    TabletMapping = 1070,
    TabletMappingHistory = 1071,
    FreezeInfo = 1080,
    MockForeignKeyParent = 1081,
    MockForeignKeyParentHistory = 1082,
    MockForeignKeyParentColumnHistory = 1084,
    SpatialReferenceSystems = 1085,
    AllocatedObjectLocks = 1098,
    RoutinePrivilegeHistory = 1102,
    ColumnPrivilegeHistory = 1108,
    ObjectLockDetectors = 1111,
    VectorTasks = 1124,
    VectorTaskHistory = 1125,
    AiModelHistory = 1129,
    MysqlObjectPrivilegeHistory = 1134,
    TablesByDataTable = 100001,
    TablesByDatabaseAndName = 100002,
    TablesByName = 100003,
    ColumnsByTableAndName = 100004,
    ColumnsByName = 100005,
    DdlOperationsByType = 100006,
    TableHistoryByDataTable = 100012,
    UsersByName = 102001,
    DatabasesByName = 102002,
    DatabasePrivilegesByName = 102034,
}

/// Complete primary keys for physical point lookups.
pub enum PrimaryKey<'a> {
    Bytes(&'a [u8]),
    Integer(i64),
    IntegerPair(i64, i64),
}

enum Selection<'a> {
    Point(PrimaryKey<'a>),
    Forward,
    BytesPrefix(&'a [u8]),
    Descending(Option<i64>),
    IntegerPrefix(i64),
}

/// A projected row borrows its field data for one synchronous visit.
/// The visitor can return owned data, such as a copy made with `slice.to_vec()`.
///
/// ```compile_fail
/// use table_access::{CatalogTable, ReadStatement, Result};
///
/// fn retain<'statement>(statement: &ReadStatement<'statement>) -> Result<Option<Option<&'statement [u8]>>> {
///     statement.get(CatalogTable::TimeZoneNames, b"UTC", &["Name"], |row| row.bytes(0))
/// }
/// ```
pub struct ProjectedRow<'row>(&'row [ffi::ReadCell<'row>]);

/// One catalog revision within the caller's visibility window. A missing
/// value represents a tombstone for this key.
pub(crate) struct Revision<K, T> {
    pub(crate) key: K,
    pub(crate) value: Option<T>,
}

impl ProjectedRow<'_> {
    pub fn integer(&self, index: usize) -> Result<Option<i64>> {
        let cell = self.0.get(index).ok_or(Error::InvalidArgument)?;
        match cell.kind {
            ffi::CellKind::Null => Ok(None),
            ffi::CellKind::Extended => Err(Error::Unexpected),
            ffi::CellKind::Integer => Ok(Some(cell.integer)),
            _ => Err(Error::InvalidData),
        }
    }

    pub fn unsigned(&self, index: usize) -> Result<Option<u64>> {
        let cell = self.0.get(index).ok_or(Error::InvalidArgument)?;
        match cell.kind {
            ffi::CellKind::Null => Ok(None),
            ffi::CellKind::Extended => Err(Error::Unexpected),
            ffi::CellKind::Unsigned => Ok(Some(cell.unsigned_value)),
            _ => Err(Error::InvalidData),
        }
    }

    /// Microseconds since the Unix epoch, as stored by the engine.
    pub fn timestamp_micros(&self, index: usize) -> Result<Option<i64>> {
        let cell = self.0.get(index).ok_or(Error::InvalidArgument)?;
        match cell.kind {
            ffi::CellKind::Null => Ok(None),
            ffi::CellKind::Extended => Err(Error::Unexpected),
            ffi::CellKind::Timestamp => Ok(Some(cell.integer)),
            _ => Err(Error::InvalidData),
        }
    }

    /// Compare a stored text field with a literal using the physical column's collation.
    pub fn text_equals(&self, index: usize, literal: &[u8]) -> Result<bool> {
        let Some(bytes) = self.bytes(index)? else {
            return Ok(false);
        };
        let collation = sql_types::TextCollation::from_sql_name(self.0[index].collation.as_bytes())
            .ok_or(Error::Unsupported)?;
        Ok(sql_types::collation::compare(collation, bytes, literal).is_eq())
    }

    pub fn bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        let cell = self.0.get(index).ok_or(Error::InvalidArgument)?;
        match cell.kind {
            ffi::CellKind::Null => Ok(None),
            ffi::CellKind::Extended => Err(Error::Unexpected),
            ffi::CellKind::Bytes => Ok(Some(cell.bytes)),
            _ => Err(Error::InvalidData),
        }
    }
}

pub(crate) struct RowVisitor<'a> {
    consume: &'a mut dyn FnMut(ProjectedRow<'_>) -> Result<ControlFlow<()>>,
    error: Option<Error>,
}

impl RowVisitor<'_> {
    pub(crate) fn accept(&mut self, cells: &[ffi::ReadCell<'_>], done: &mut bool) -> i32 {
        match (self.consume)(ProjectedRow(cells)) {
            Ok(flow) => {
                *done = flow.is_break();
                0
            }
            Err(error) => {
                self.error = Some(error);
                error.code()
            }
        }
    }
}

/// A read capability scoped to one engine statement and its snapshot.
pub struct ReadStatement<'a>(&'a ffi::EngineStatement);

impl<'a> ReadStatement<'a> {
    pub(crate) fn new(engine: &'a ffi::EngineStatement) -> Self {
        Self(engine)
    }

    /// Look up a varchar primary key using its catalog collation.
    pub fn get<T>(
        &self,
        table: CatalogTable,
        key: &[u8],
        fields: &[&str],
        decode: impl FnOnce(ProjectedRow<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        self.get_key(table, PrimaryKey::Bytes(key), fields, decode)
    }

    /// Look up a single primary key. Text keys use the catalog collation.
    pub fn get_key<T>(
        &self,
        table: CatalogTable,
        key: PrimaryKey<'_>,
        fields: &[&str],
        decode: impl FnOnce(ProjectedRow<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        let mut decode = Some(decode);
        let mut result = None;
        self.visit(table, Selection::Point(key), fields, |row| {
            let decode_row = decode.take().ok_or(Error::Unexpected)?;
            result = Some(decode_row(row)?);
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(result)
    }

    pub fn scan(
        &self,
        table: CatalogTable,
        fields: &[&str],
        mut consume: impl FnMut(ProjectedRow<'_>) -> Result<()>,
    ) -> Result<()> {
        self.visit(table, Selection::Forward, fields, |row| {
            consume(row)?;
            Ok(ControlFlow::Continue(()))
        })
    }

    pub fn scan_text_prefix(
        &self,
        table: CatalogTable,
        prefix: &[u8],
        fields: &[&str],
        mut consume: impl FnMut(ProjectedRow<'_>) -> Result<()>,
    ) -> Result<()> {
        self.visit(table, Selection::BytesPrefix(prefix), fields, |row| {
            consume(row)?;
            Ok(ControlFlow::Continue(()))
        })
    }

    /// Scan the physical rows with the specified leading integer key.
    pub fn scan_integer_prefix(
        &self,
        table: CatalogTable,
        id: i64,
        fields: &[&str],
        mut consume: impl FnMut(ProjectedRow<'_>) -> Result<()>,
    ) -> Result<()> {
        self.visit(table, Selection::IntegerPrefix(id), fields, |row| {
            consume(row)?;
            Ok(ControlFlow::Continue(()))
        })
    }

    /// Composite catalog keys place their revision last. Visit each in physical
    /// order and return the last live revision of each visible key.
    pub(crate) fn collect_latest_per_key<K: Eq, T>(
        &self,
        table: CatalogTable,
        prefix: i64,
        fields: &[&str],
        mut decode: impl FnMut(ProjectedRow<'_>) -> Result<Option<Revision<K, T>>>,
    ) -> Result<Vec<T>> {
        let mut previous: Option<Revision<K, T>> = None;
        let mut live = Vec::new();
        self.scan_integer_prefix(table, prefix, fields, |row| {
            if let Some(revision) = decode(row)? {
                if let Some(old) = previous.take().filter(|old| old.key != revision.key) {
                    live.extend(old.value);
                }
                previous = Some(revision);
            }
            Ok(())
        })?;
        live.extend(previous.and_then(|revision| revision.value));
        Ok(live)
    }

    /// Visit rows in descending primary-key order. A prefix scopes the range
    /// to one value of an integer leading key of a composite primary key.
    pub fn scan_descending(
        &self,
        table: CatalogTable,
        prefix: Option<i64>,
        fields: &[&str],
        mut consume: impl FnMut(ProjectedRow<'_>) -> Result<()>,
    ) -> Result<()> {
        self.visit(table, Selection::Descending(prefix), fields, |row| {
            consume(row)?;
            Ok(ControlFlow::Continue(()))
        })
    }

    /// Stop at the first selected row, optionally within a leading text-key range.
    pub fn find_first<T>(
        &self,
        table: CatalogTable,
        leading_key: Option<&[u8]>,
        fields: &[&str],
        select: impl FnMut(ProjectedRow<'_>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let range = leading_key.map_or(Selection::Forward, Selection::BytesPrefix);
        self.select_first(table, range, fields, select)
    }

    /// Select the first matching revision in a physical integer-key prefix.
    pub fn find_latest<T>(
        &self,
        table: CatalogTable,
        id: i64,
        fields: &[&str],
        select: impl FnMut(ProjectedRow<'_>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.select_first(table, Selection::Descending(Some(id)), fields, select)
    }

    fn select_first<T>(
        &self,
        table: CatalogTable,
        range: Selection<'_>,
        fields: &[&str],
        mut select: impl FnMut(ProjectedRow<'_>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let mut found = None;
        self.visit(table, range, fields, |row| {
            found = select(row)?;
            Ok(if found.is_some() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })?;
        Ok(found)
    }

    fn visit(
        &self,
        table: CatalogTable,
        selection: Selection<'_>,
        fields: &[&str],
        mut consume: impl FnMut(ProjectedRow<'_>) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        if fields.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let fields = fields
            .iter()
            .map(|name| ffi::ColumnName { name })
            .collect::<Vec<_>>();
        let mut visitor = RowVisitor {
            consume: &mut consume,
            error: None,
        };
        let descending = matches!(selection, Selection::Descending(_));
        let (kind, integer, second_integer, bytes): (_, _, _, &[u8]) = match selection {
            Selection::Forward | Selection::Descending(None) => {
                (ffi::KeyKind::WholeTable, 0, 0, &[])
            }
            Selection::Descending(Some(id)) | Selection::IntegerPrefix(id) => {
                (ffi::KeyKind::IntegerPrefix, id, 0, &[])
            }
            Selection::BytesPrefix(bytes) => (ffi::KeyKind::BytesPrefix, 0, 0, bytes),
            Selection::Point(PrimaryKey::Integer(id)) => (ffi::KeyKind::Integer, id, 0, &[]),
            Selection::Point(PrimaryKey::IntegerPair(first, second)) => {
                (ffi::KeyKind::IntegerPair, first, second, &[])
            }
            Selection::Point(PrimaryKey::Bytes(bytes)) => (ffi::KeyKind::Bytes, 0, 0, bytes),
        };
        let key = ffi::ReadKey {
            kind,
            integer,
            second_integer,
            bytes,
            descending,
        };
        let code = ffi::visit_rows(self.0, table as u64, &fields, &key, &mut visitor);
        visitor.error.map_or_else(|| checked(code), Err)
    }
}

pub fn read_transaction<T>(work: impl FnOnce(&ReadStatement<'_>) -> Result<T>) -> Result<T> {
    read_transaction_before(0, work)
}

/// Open a read snapshot bounded by the caller's absolute storage deadline.
pub fn read_transaction_before<T>(
    deadline: i64,
    work: impl FnOnce(&ReadStatement<'_>) -> Result<T>,
) -> Result<T> {
    with_transaction(true, deadline, |engine| {
        work(&ReadStatement::new(engine.as_ref().get_ref()))
    })
}

pub(crate) fn copy_text(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut owned = Vec::new();
    owned
        .try_reserve_exact(bytes.len())
        .map_err(|_| Error::OutOfMemory)?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}
