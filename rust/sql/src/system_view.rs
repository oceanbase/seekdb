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

use std::num::NonZeroUsize;
use std::sync::LazyLock;

use crate::rows::Access;

use catalog_types::{Column, ColumnType, ColumnVisibility, FulltextIndex, Table};
use executor::{
    AnnReader, CandidateLookup, Cursor, FulltextReader, FulltextSource, IndexReader,
    PartitionReader, PartitionedReader, ReadTypes, ScanBounds, ScanReader,
};
use executor::plan::{AnnSearch, FulltextSearch};
use row_data::{ColumnDesc, OwnedRow, Row, RowLayout, Value};
use crate::{QuerySource, ReadCatalog, ReadTable, SelectColumn, TableReference};
use sql_types::postgres::Builtin;
use sql_types::{column::ScalarType, CollationCoercibility, IntegerType, IntegerWidth, SqlType};
use variables::{instance::Configuration, Key, SessionSettings, Value as Setting};

use crate::rows::NoIndex;
use crate::session::QueryRows;

const PG_CATALOG: &[u8] = b"pg_catalog";
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relation {
    Settings,
    FileSettings,
}

impl Relation {
    fn name(self) -> &'static [u8] {
        match self {
            Self::Settings => b"pg_settings",
            Self::FileSettings => b"pg_file_settings",
        }
    }

    fn fields(self) -> &'static [&'static [u8]] {
        match self {
            Self::Settings => &[
                b"name",
                b"setting",
                b"context",
                b"vartype",
                b"source",
                b"pending_restart",
            ],
            Self::FileSettings => &[
                b"sourcefile",
                b"sourceline",
                b"seqno",
                b"name",
                b"setting",
                b"applied",
                b"error",
            ],
        }
    }

    fn field_type(self, slot: usize) -> (Builtin, ColumnType) {
        let (builtin, width) = match self.fields()[slot] {
            b"pending_restart" | b"applied" => (Builtin::Bool, IntegerWidth::Bits8),
            b"sourceline" | b"seqno" => (Builtin::Int4, IntegerWidth::Bits32),
            b"setting" | b"error" if self == Self::FileSettings => return (Builtin::Text, text_type(true)),
            _ => return (Builtin::Text, text_type(false)),
        };
        (builtin, ColumnType {
            scalar: ScalarType::Integer(IntegerType::Signed(width)),
            ..text_type(false)
        })
    }

    fn layout(self) -> &'static RowLayout {
        static SETTINGS: LazyLock<RowLayout> = LazyLock::new(|| row_layout(Relation::Settings));
        static FILE_SETTINGS: LazyLock<RowLayout> =
            LazyLock::new(|| row_layout(Relation::FileSettings));
        match self {
            Self::Settings => &SETTINGS,
            Self::FileSettings => &FILE_SETTINGS,
        }
    }
}

pub(crate) fn resolve(source: TableReference<'_>) -> Option<Relation> {
    if source.schema.is_some_and(|schema| schema != PG_CATALOG) {
        return None;
    }
    [Relation::Settings, Relation::FileSettings]
        .into_iter()
        .find(|relation| source.name == relation.name())
}

fn text_type(nullable: bool) -> ColumnType {
    ColumnType {
        scalar: ScalarType::Varchar,
        nullable,
        precision: 0,
        scale: 0,
        length: 256,
        length_in_characters: true,
        collation: 45,
    }
}

pub(crate) fn text(value: impl AsRef<[u8]>) -> Value {
    let SqlType::Varchar(kind) = text_type(false)
        .sql_type(CollationCoercibility::Implicit)
        .unwrap()
    else {
        unreachable!();
    };
    Value::Text(value.as_ref().into(), kind.text)
}

pub(crate) fn column(name: &[u8], ty: Builtin) -> SelectColumn {
    SelectColumn {
        logical_type: Some(ty.type_ref()),
        display_length: None,
        computed: true,
        primary_key: false,
        descriptor: ColumnDesc {
            ty: ty.value_type(),
            nullable: false,
        },
        schema: Vec::new(),
        table: Vec::new(),
        original_table: Vec::new(),
        name: name.to_vec(),
        original_name: Vec::new(),
    }
}

pub(crate) fn select_plan(
    access: &Access<'_>,
    query: QuerySource<'_>,
    relation: Relation,
    parameters: crate::catalog::Parameters<'_>,
) -> error::Result<crate::CompiledQuery<Relation, ()>> {
    crate::prepare_select(Some(access.resolver()?), PG_CATALOG, query, parameters, || {
        Ok(View {
            relation,
            rows: Vec::new(),
        })
    })
}

pub(crate) fn settings(config: &dyn Configuration, session: &SessionSettings) -> Vec<Vec<Value>> {
    let snapshot = config.snapshot();
    Key::all()
        .map(|key| {
            let value = session
                .get(key)
                .unwrap_or_else(|| snapshot.effective.get(key));
            let setting = match value {
                Setting::Bool(true) => text("on"),
                Setting::Bool(false) => text("off"),
                Setting::Isolation(level) => {
                    text(level.name().replace('-', " ").to_ascii_lowercase())
                }
                _ => text(value.to_string()),
            };
            vec![
                text(key.name()),
                setting,
                text(key.context()),
                text(key.vartype()),
                text(session.source(key, &snapshot)),
                Value::Signed(i64::from(snapshot.pending_restart(key))),
            ]
        })
        .collect()
}

pub(crate) fn file_settings(config: &dyn Configuration) -> error::Result<Vec<Vec<Value>>> {
    let (path, entries) = config.file_settings()?;
    let path = path.to_string_lossy();
    Ok(entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            vec![
                text(path.as_bytes()),
                Value::Signed(entry.line as i64),
                Value::Signed(index as i64 + 1),
                text(entry.name),
                entry.setting.map_or(Value::Null, text),
                Value::Signed(i64::from(entry.applied)),
                entry.error.map_or(Value::Null, text),
            ]
        })
        .collect())
}

pub(crate) fn select(
    access: &Access<'_>,
    query: QuerySource<'_>,
    relation: Relation,
    rows: Vec<Vec<Value>>,
    types: crate::catalog::Parameters<'_>,
    parameters: &[Value],
) -> error::Result<QueryRows> {
    let plan = select_plan(access, query, relation, types)?;
    let view = View { relation, rows };
    let mut rows = Vec::new();
    plan.execute(
        parameters,
        &view,
        Default::default(),
        Default::default(),
        |mut batches| {
            while let Some(batch) = batches.next_batch(NonZeroUsize::new(64).unwrap())? {
                rows.extend(batch);
            }
            Ok(())
        },
    )?;
    Ok((plan.columns().to_vec(), rows))
}

struct View {
    relation: Relation,
    rows: Vec<Vec<Value>>,
}

impl ReadCatalog for View {
    type Metadata = Relation;
    type Table = Relation;
    type Index = ();

    fn lookup_table(
        &mut self,
        source: TableReference<'_>,
    ) -> error::Result<ReadTable<Relation>> {
        if resolve(source) != Some(self.relation) {
            return Err(crate::diagnostic::unknown_table());
        }
        let fields = self.relation.fields();
        let columns = fields
            .iter()
            .enumerate()
            .map(|(slot, name)| {
                let (builtin, ty) = self.relation.field_type(slot);
                Column {
                    logical_type: Some(builtin.type_ref()),
                    id: slot as u64,
                    name: name.to_vec(),
                    visibility: ColumnVisibility::Visible,
                    not_null_for_read: !ty.nullable,
                    auto_increment: false,
                    generated: false,
                    ty,
                }
            })
            .collect();
        Ok(ReadTable {
            handle: self.relation,
            name: self.relation.name().to_vec(),
            columns: Table {
                schema: PG_CATALOG.to_vec(),
                id: catalog_types::Oid::INVALID,
                version: std::num::NonZeroU64::MIN,
                has_triggers: false,
                columns,
            },
            slots: (0..fields.len() as u64).collect(),
            primary_key: None,
            ann_indexes: Vec::new(),
            ordinary_columns: true,
            fulltext_columns: false,
        })
    }

    fn authorize_select(&mut self, relation: Relation) -> error::Result<Relation> {
        Ok(relation)
    }

    fn require_base_storage(&mut self, _: &Relation) -> error::Result<()> {
        Ok(())
    }
    fn fulltext_indexes(&mut self, _: &Relation) -> error::Result<Vec<FulltextIndex>> {
        Ok(Vec::new())
    }
    fn find_index<V>(
        &mut self,
        _: &Relation,
        _: u64,
        _: impl Fn(&[u8]) -> bool,
        _: impl FnMut(u64) -> Option<V>,
    ) -> error::Result<Option<((), V)>> {
        Ok(None)
    }
}

struct ViewCursor<'a> {
    rows: std::slice::Iter<'a, Vec<Value>>,
    layout: &'static RowLayout,
}

impl Cursor for ViewCursor<'_> {
    type Error = error::Error;

    fn advance(&mut self) -> error::Result<Option<impl Row + '_>> {
        self.rows
            .next()
            .map(|row| OwnedRow::new(self.layout, row.clone()).map_err(|_| sql_error::invalid_row()))
            .transpose()
    }
}

fn row_layout(relation: Relation) -> RowLayout {
    RowLayout::new(
        (0..relation.fields().len())
            .map(|slot| {
                let (_, column) = relation.field_type(slot);
                ColumnDesc {
                    ty: column.sql_type(CollationCoercibility::Implicit).unwrap(),
                    nullable: column.nullable,
                }
            })
            .collect(),
    )
}

impl ReadTypes for View {
    type Table = Relation;
    type Error = error::Error;
}

impl ScanReader for View {
    type Storage = Relation;
    type Cursor<'a>
        = ViewCursor<'a>
    where
        Self: 'a;

    fn prepare(&self, relation: &Relation) -> error::Result<Relation> {
        Ok(*relation)
    }
    fn scan<'a>(
        &'a self,
        relation: &'a Relation,
        selection: ScanBounds,
    ) -> error::Result<ViewCursor<'a>> {
        if !matches!(selection, ScanBounds::Full) {
            return Err(sql_error::unsupported());
        }
        Ok(ViewCursor {
            rows: self.rows.iter(),
            layout: relation.layout(),
        })
    }
}

impl IndexReader for View {
    type Index = ();
    type Probe = std::convert::Infallible;
    fn invalid_row() -> error::Error { sql_error::invalid_row() }

    fn prepare_index(&self, _: &Relation, _: &()) -> error::Result<Self::Probe> {
        Err(sql_error::unsupported())
    }

    fn lookup(&self, _: &Relation, _: &Self::Probe, _: &Value)
        -> error::Result<impl Iterator<Item = error::Result<i64>> + use<>> {
        Err::<std::iter::Empty<_>, _>(sql_error::unsupported())
    }
}

impl AnnReader for View {
    fn ann(
        &self,
        _: &Relation,
        _: &AnnSearch,
    ) -> error::Result<(Vec<u64>, impl CandidateLookup<Error = error::Error>)> {
        Err::<(Vec<u64>, NoIndex), _>(sql_error::unsupported())
    }
}

impl FulltextReader for View {
    fn fulltext(
        &self,
        _: &Relation,
        _: &FulltextSearch,
    ) -> error::Result<impl FulltextSource<Error = error::Error>> {
        Err::<NoIndex, _>(sql_error::unsupported())
    }
}

impl PartitionedReader for View {
    fn worker_unavailable() -> error::Error { sql_error::unsupported() }

    fn layout(relation: &Relation) -> &RowLayout {
        relation.layout()
    }
    fn snapshot<'a>(
        &'a self,
        _: &'a Relation,
    ) -> error::Result<impl PartitionReader<Error = error::Error> + 'a> {
        Err::<NoIndex, _>(sql_error::unsupported())
    }
}
