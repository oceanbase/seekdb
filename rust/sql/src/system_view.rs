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
use native_catalog::Catalog;

use catalog_metadata::{Column, ColumnVisibility, FulltextIndex, Table};
use executor::{
    AnnReader, CandidateLookup, Cursor, FulltextReader, FulltextSource, IndexReader,
    PartitionReader, PartitionedReader, ReadTypes, ScanBounds, ScanReader,
};
use executor::plan::{AnnSearch, FulltextSearch};
use types::{ColumnDesc, RowLayout};
use values::{Row, RowAccess, ScalarValue};
use crate::{QuerySource, ReadCatalog, ReadTable, SelectColumn, TableReference};
use types::{LogicalType};
use variables::{instance::Snapshot, Key};

use crate::rows::NoIndex;
use crate::session::QueryRows;

const INFORMATION_SCHEMA: &[u8] = b"information_schema";
const PG_CATALOG: &[u8] = b"pg_catalog";
const PUBLIC_NAMESPACE_OID: i64 = 2200;
const PG_CATALOG_NAMESPACE_OID: i64 = 11;
const SETTINGS_FIELDS: [&[u8]; 5] = [
    b"name",
    b"current_value",
    b"file_value",
    b"source",
    b"pending_restart",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relation {
    InstanceSettings,
    Class,
    Namespace,
}

impl Relation {
    fn schema(self) -> &'static [u8] {
        match self {
            Self::InstanceSettings => INFORMATION_SCHEMA,
            Self::Class | Self::Namespace => PG_CATALOG,
        }
    }

    fn name(self) -> &'static [u8] {
        match self {
            Self::InstanceSettings => b"instance_settings",
            Self::Class => b"pg_class",
            Self::Namespace => b"pg_namespace",
        }
    }

    fn fields(self) -> &'static [&'static [u8]] {
        match self {
            Self::InstanceSettings => &SETTINGS_FIELDS,
            Self::Class => &[b"oid", b"relname", b"relnamespace", b"relkind"],
            Self::Namespace => &[b"oid", b"nspname"],
        }
    }

    fn field_type(self, slot: usize) -> ColumnDesc {
        match (self, slot) {
            (Self::InstanceSettings, 4) | (Self::Class, 0 | 2) | (Self::Namespace, 0) => {
                ColumnDesc::new(LogicalType::I64, false)
            }
            (Self::InstanceSettings, 2) => text_type(true),
            _ => text_type(false),
        }
    }

    fn layout(self) -> &'static RowLayout {
        static SETTINGS: LazyLock<RowLayout> =
            LazyLock::new(|| row_layout(Relation::InstanceSettings));
        static CLASS: LazyLock<RowLayout> = LazyLock::new(|| row_layout(Relation::Class));
        static NAMESPACE: LazyLock<RowLayout> = LazyLock::new(|| row_layout(Relation::Namespace));
        match self {
            Self::InstanceSettings => &SETTINGS,
            Self::Class => &CLASS,
            Self::Namespace => &NAMESPACE,
        }
    }
}

pub(crate) fn reserved_schema(schema: &[u8]) -> bool {
    schema.eq_ignore_ascii_case(INFORMATION_SCHEMA) || schema.eq_ignore_ascii_case(PG_CATALOG)
}

pub(crate) fn resolve(source: TableReference<'_>) -> Option<Relation> {
    [
        Relation::InstanceSettings,
        Relation::Class,
        Relation::Namespace,
    ]
    .into_iter()
    .find(|relation| {
        source.name.eq_ignore_ascii_case(relation.name())
            && match source.database {
                Some(schema) => schema.eq_ignore_ascii_case(relation.schema()),
                None => relation.schema() == PG_CATALOG,
            }
    })
}

fn text_type(nullable: bool) -> ColumnDesc {
    ColumnDesc::new(
        LogicalType::varchar(256, charset::TextCollation::DEFAULT),
        nullable,
    )
}

pub(crate) fn text(value: impl AsRef<str>) -> ScalarValue {
    ScalarValue::text(value.as_ref().as_bytes().into(), charset::CharacterSet::Utf8mb4.default_collation())
        .expect("system strings are Rust UTF-8")
}

pub(crate) fn column(name: &[u8], value: &ScalarValue) -> SelectColumn {
    let logical_type = if value.is_null() || value.type_id().is_text() {
        text_type(false).logical_type
    } else {
        value.to_logical_type()
    };
    SelectColumn {
        computed: true,
        primary_key: false,
        descriptor: ColumnDesc {
            logical_type,
            nullable: value.is_null(),
        },
        database: Vec::new(),
        table: Vec::new(),
        original_table: Vec::new(),
        name: name.to_vec(),
        original_name: Vec::new(),
    }
}

pub(crate) fn select_plan(
    query: QuerySource<'_>,
    relation: Relation,
    parameters: bool,
) -> error::Result<crate::CompiledQuery<Relation, ()>> {
    crate::prepare_select(relation.schema(), query, parameters, || {
        Ok(View {
            relation,
            rows: Vec::new(),
        })
    })
}

pub(crate) fn select(
    access: &Access<'_>,
    query: QuerySource<'_>,
    relation: Relation,
    config: &Snapshot,
    parameters: Option<&[ScalarValue]>,
) -> error::Result<QueryRows> {
    let plan = select_plan(query, relation, parameters.is_some())?;
    let view = View {
        relation,
        rows: match relation {
            Relation::InstanceSettings => Key::all()
                .map(|key| {
                    vec![
                        text(key.name()),
                        text(config.effective.get(key).to_string()),
                        config
                            .file_value(key)
                            .map_or(ScalarValue::NULL, |value| text(value.to_string())),
                        text(config.source(key)),
                        ScalarValue::bigint(i64::from(config.pending_restart(key))),
                    ]
                })
                .collect(),
            Relation::Class => {
                let database =
                    std::str::from_utf8(access.database).map_err(|_| sql_error::syntax())?;
                Catalog::new(access.instance.engine())
                    .list_tables(&access.snapshot, database)?
                    .into_iter()
                    .map(|(name, oid)| {
                        vec![
                            ScalarValue::bigint(i64::from(oid)),
                            text(name),
                            ScalarValue::bigint(PUBLIC_NAMESPACE_OID),
                            text("r"),
                        ]
                    })
                    .collect()
            }
            Relation::Namespace => vec![
                vec![ScalarValue::bigint(PUBLIC_NAMESPACE_OID), text("public")],
                vec![ScalarValue::bigint(PG_CATALOG_NAMESPACE_OID), text("pg_catalog")],
            ],
        },
    };
    let mut rows = Vec::new();
    plan.execute(
        parameters.unwrap_or_default(),
        &view,
        Default::default(),
        crate::statement::evaluation_context(),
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
                let column_type = self.relation.field_type(slot);
                Column {
                    id: slot as u64,
                    name: name.to_vec(),
                    visibility: ColumnVisibility::Visible,
                    not_null_for_read: !column_type.nullable,
                    auto_increment: false,
                    generated: false,
                    column_type,
                    width: catalog_metadata::ColumnWidth::Default,
                }
            })
            .collect();
        Ok(ReadTable {
            handle: self.relation,
            database: self.relation.schema().to_vec(),
            name: self.relation.name().to_vec(),
            columns: Table {
                id: 0,
                version: 0,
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
            .map(|slot| {
                let column = relation.field_type(slot);
                ColumnDesc {
                    logical_type: column.logical_type,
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
    fn invalid_row() -> error::Error { sql_error::invalid_row() }

    fn lookup<'a>(
        &'a self,
        _: &'a Relation,
        _: &'a (),
        _: &ScalarValue,
    ) -> error::Result<ViewCursor<'a>> {
        Err(sql_error::unsupported())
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
    fn view_columns_keep_the_declared_text_width_and_other_payload_types() {
        let text_type = LogicalType::varchar(256, charset::TextCollation::DEFAULT);
        for value in [text("x"), text("a longer string"), ScalarValue::null(LogicalType::I64)] {
            let desc = column(b"title", &value).descriptor;
            assert_eq!(desc.logical_type, text_type);
            assert_eq!(desc.nullable, value.is_null());
        }
        for value in [ScalarValue::bigint(5), ScalarValue::binary(b"ok".as_slice().into())] {
            assert_eq!(column(b"v", &value).descriptor.logical_type, value.to_logical_type());
        }
    }
}
