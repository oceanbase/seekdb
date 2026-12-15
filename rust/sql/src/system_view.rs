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

use catalog_types::{Column, ColumnWidth, ColumnVisibility, FulltextIndex, Table};
use executor::{
    AnnReader, CandidateLookup, Cursor, FulltextReader, FulltextSource, IndexReader,
    PartitionReader, PartitionedReader, ReadTypes, ScanBounds, ScanReader,
};
use executor::plan::{AnnSearch, FulltextSearch};
use values::{Row, RowAccess, ScalarValue};
use types::{ColumnDesc, RowLayout};
use crate::{QuerySource, ReadCatalog, ReadTable, SelectColumn, TableReference};
use ::types::postgres::Builtin;
use variables::{instance::Config, Key, SessionSettings, Value as Setting};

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

    fn field_type(self, slot: usize) -> (Builtin, ColumnDesc) {
        let builtin = match self.fields()[slot] {
            b"pending_restart" | b"applied" => Builtin::Bool,
            b"sourceline" | b"seqno" => Builtin::Int4,
            _ => Builtin::Text,
        };
        let nullable = self == Self::FileSettings && matches!(self.fields()[slot], b"setting" | b"error");
        (builtin, ColumnDesc::new(builtin.value_type(), nullable))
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

pub(crate) fn text(value: impl AsRef<[u8]>) -> ScalarValue {
    ScalarValue::text(value.as_ref().into(), charset::TextCollation::C)
        .expect("system strings are UTF-8")
}

pub(crate) fn column(name: &[u8], ty: Builtin) -> SelectColumn {
    SelectColumn {
        logical_type: Some(ty.type_ref()),
        display_length: None,
        computed: true,
        primary_key: false,
        descriptor: ColumnDesc {
            logical_type: ty.value_type(),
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

pub(crate) fn settings(config: &Config, session: &SessionSettings) -> Vec<Vec<ScalarValue>> {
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
                ScalarValue::bigint(i64::from(snapshot.pending_restart(key))),
            ]
        })
        .collect()
}

pub(crate) fn file_settings(config: &Config) -> error::Result<Vec<Vec<ScalarValue>>> {
    let (path, entries) = config.file_settings()?;
    let path = path.to_string_lossy();
    Ok(entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            vec![
                text(path.as_bytes()),
                ScalarValue::bigint(entry.line as i64),
                ScalarValue::bigint(index as i64 + 1),
                text(entry.name),
                entry.setting.map_or(ScalarValue::NULL, text),
                ScalarValue::bigint(i64::from(entry.applied)),
                entry.error.map_or(ScalarValue::NULL, text),
            ]
        })
        .collect())
}

pub(crate) fn select(
    access: &Access<'_>,
    query: QuerySource<'_>,
    relation: Relation,
    rows: Vec<Vec<ScalarValue>>,
    types: crate::catalog::Parameters<'_>,
    parameters: &[ScalarValue],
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
            while let Some(batch) = batches.next_chunk(NonZeroUsize::new(64).unwrap())? {
                rows.extend(batch.into_rows());
            }
            Ok(())
        },
    )?;
    Ok((plan.columns().to_vec(), rows))
}

struct View {
    relation: Relation,
    rows: Vec<Vec<ScalarValue>>,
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
                    column_type: ty,
                    width: ColumnWidth::Default,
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
    rows: std::slice::Iter<'a, Vec<ScalarValue>>,
    layout: &'static RowLayout,
}

impl Cursor for ViewCursor<'_> {
    type Error = error::Error;

    fn advance(&mut self) -> error::Result<Option<impl RowAccess + '_>> {
        self.rows
            .next()
            .map(|row| Row::new(self.layout, row.clone()).map_err(|_| sql_error::invalid_row()))
            .transpose()
    }
}

fn row_layout(relation: Relation) -> RowLayout {
    RowLayout::new(
        (0..relation.fields().len())
            .map(|slot| relation.field_type(slot).1)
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

    fn lookup(&self, _: &Relation, _: &Self::Probe, _: &ScalarValue)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_columns_keep_declared_types_independent_of_payloads() {
        let layout = Relation::FileSettings.layout();
        let setting = layout.column(4).unwrap();
        assert!(setting.nullable);
        assert_eq!(setting.logical_type, Builtin::Text.value_type());
        assert_eq!(layout.column(1).unwrap().logical_type, Builtin::Int4.value_type());
        assert_eq!(layout.column(5).unwrap().logical_type, Builtin::Bool.value_type());
        let mut writer = values::DataChunkWriter::with_types(3, std::iter::once(Some(&setting.logical_type)));
        let output = writer.column(0).unwrap();
        for (index, value) in [text("x"), text("a longer string"), ScalarValue::NULL].into_iter().enumerate() {
            output.set(index, value).unwrap();
        }
        let result = writer.finish().unwrap();
        for row in result.into_rows() {
            assert_eq!(row[0].to_logical_type(), setting.logical_type);
        }
    }
}
