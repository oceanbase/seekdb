// Copyright (c) 2025 OceanBase.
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

use crate::{ColumnChange, TableReference};
use catalog_types::native_table::{ColumnLifetime, VersionedColumn};
use ddl::{NotNullCheck, Rewrite};

use row_store::RowCodec;

use super::{Ddl, Session};

impl Session {
    pub(super) fn alter_column(
        &self,
        ddl: Ddl<'_>,
        table: TableReference<'_>,
        change: ColumnChange<'_>,
    ) -> error::Result<()> {
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let path = self.instance.environment.search_path();
        let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(path);
        let relation = resolver.relation(crate::rows::table_name(table)?)?
            .ok_or(catalog::Error::TableNotFound)?;
        let name = relation.name();
        let table = relation.table()?;
        let mut schema = table.schema().clone();
        let generation = schema
            .generation
            .checked_add(1)
            .ok_or_else(sql_error::unsupported)?;
        let column_name = match &change {
            ColumnChange::Add(name, _) => *name,
            ColumnChange::Drop(name, _)
            | ColumnChange::Primary { column: name, .. }
            | ColumnChange::NotNull(name, _)
            | ColumnChange::Type(name, _)
            | ColumnChange::Rename(name, _)
            | ColumnChange::Default(name, _) => *name,
        };
        if let ColumnChange::Rename(_, dest) = &change {
            if schema.columns.iter().any(|c| {
                c.definition.visible
                    && c.lifetime.contains(schema.generation)
                    && catalog_types::name_matches(true, &c.definition.name, dest)
            }) {
                return Err(crate::diagnostic::duplicate_column());
            }
        }
        if matches!(change, ColumnChange::Primary { .. }) {
            if schema.primary_key().is_some() {
                if matches!(change, ColumnChange::Primary { drop: None, .. }) {
                    return Err(crate::diagnostic::invalid_definition());
                }
                for column in &mut schema.columns {
                    column.definition.key_position = 0;
                }
            } else {
                schema.columns.remove(0);
            }
        }
        let found = schema.columns.iter_mut().find(|column| {
            column.definition.visible
                && column.lifetime.contains(schema.generation)
                && catalog_types::name_matches(true, &column.definition.name, column_name)
        });
        let mut check = None;
        let mut not_null = Vec::new();
        let drop_behavior = match (change, found) {
            (ColumnChange::Add(..), Some(_)) => return Err(crate::diagnostic::duplicate_column()),
            (ColumnChange::Rename(_, dest), Some(column)) => {
                column.definition.name = dest.to_vec();
                None
            }
            (
                ColumnChange::Primary {
                    name: constraint,
                    drop,
                    ..
                },
                Some(column),
            ) => {
                column.definition.key_position = 1;
                column.definition.nullable = false;
                column.lifetime.added = 0;
                column.definition.storage.has_original_default = false;
                column.definition.storage.original_default.clear();
                schema.generation = generation;
                RowCodec::validate_columns(&schema)?;
                return ddl.rewrite_table(
                    name,
                    &table,
                    &schema,
                    Rewrite::Primary {
                        name: constraint,
                        drop,
                    },
                );
            }
            (ColumnChange::Type(_, data_type), Some(column)) => {
                crate::ddl::resolve_column_type(resolver, data_type)?;
                use catalog_types::column_history::ColumnKind;
                let syntax = parser::expression::type_syntax(data_type);
                let ty = syntax.integer_declaration()
                    .and_then(|input| {
                        input
                            .map(sql_types::declaration::IntegerDeclarationInput::bind)
                            .transpose()
                    })
                    .map_err(|_| sql_error::unsupported())?
                    .ok_or_else(sql_error::unsupported)?;
                let sql_types::IntegerType::Signed(width) = ty.ty else {
                    return Err(sql_error::unsupported());
                };
                let kind = match syntax.name {
                    parser::TypeName::Boolean => ColumnKind::Boolean,
                    _ => ColumnKind::Signed(width),
                };
                let previous = column.definition.data_type;
                if previous == kind {
                    return Ok(());
                }
                let (ColumnKind::Signed(_), ColumnKind::Signed(width)) = (previous, kind) else {
                    return Err(sql_error::Diagnostic::error(
                        sql_error::SqlState::DATATYPE_MISMATCH, "column cannot be cast automatically",
                    ).into());
                };
                // The rewrite materializes every old missing value using
                // the source layout. The new root has no pre-addition rows.
                column.lifetime.added = 0;
                column.definition.storage.original_default.clear();
                column.definition.storage.has_original_default = false;
                let size = sql_types::column::integer_display_precision(
                    sql_types::IntegerType::Signed(width),
                ) as u32;
                column.definition.change_type(kind, size);
                schema.generation = generation;
                RowCodec::validate_columns(&schema)?;
                return ddl.rewrite_table(name, &table, &schema, Rewrite::Columns);
            }
            (ColumnChange::NotNull(_, enabled), Some(column)) => {
                if !enabled && column.definition.key_position != 0 {
                    return Err(crate::diagnostic::invalid_definition());
                }
                column.definition.nullable = !enabled;
                if enabled {
                    check = Some(NotNullCheck::Existing(column.definition.storage.id));
                }
                None
            }
            (ColumnChange::Default(_, value), Some(column)) => {
                let def = &mut column.definition;
                let raw = value
                    .map(|node| binding::ddl::column_default(def.data_type, def.size, node))
                    .transpose()
                    .map_err(crate::ddl::column_error)?
                    .flatten();
                def.storage.has_current_default = raw.is_some();
                def.storage.current_default = raw.unwrap_or_default();
                None
            }
            (
                ColumnChange::Drop(..)
                | ColumnChange::Rename(..)
                | ColumnChange::Default(..)
                | ColumnChange::Primary { .. }
                | ColumnChange::Type(..)
                | ColumnChange::NotNull(..),
                None,
            ) => return Err(crate::diagnostic::unknown_column()),
            (ColumnChange::Drop(_, behavior), Some(column)) => {
                column.lifetime.dropped = Some(generation);
                if column.definition.key_position != 0 {
                    schema.generation = generation;
                    schema.use_row_id().map_err(|_| sql_error::invalid_row())?;
                    return ddl.rewrite_table(
                        name,
                        &table,
                        &schema,
                        Rewrite::DropColumn(behavior),
                    );
                }
                Some(behavior)
            }
            (ColumnChange::Add(_, definition), None) => {
                let target = definition.as_column_definition().ok_or_else(sql_error::unsupported)?;
                crate::ddl::resolve_column_type(resolver, target.data_type)?;
                let (mut column, names) = binding::ddl::bind_added_column(definition)
                    .map_err(crate::ddl::column_error)?;
                not_null = names;
                if !column.nullable && !column.storage.has_current_default {
                    check = Some(NotNullCheck::AddedWithoutDefault);
                }
                let previous = schema.columns.last().ok_or_else(sql_error::invalid_row)?;
                column.id = previous
                    .definition
                    .id
                    .checked_add(1)
                    .ok_or_else(sql_error::unsupported)?
                    .max(catalog_types::change::FIRST_USER_COLUMN_ID);
                column.storage.id = column.id as u64;
                schema.columns.push(VersionedColumn {
                    definition: column,
                    lifetime: ColumnLifetime {
                        added: generation,
                        dropped: None,
                    },
                });
                None
            }
        };
        schema.generation = generation;
        RowCodec::validate_columns(&schema)?;
        match check {
            Some(check) => {
                ddl.set_not_null(name, &table, &schema, check, &not_null)
            }
            None => ddl.revise_table(name, &table, &schema, drop_behavior, &not_null),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use crate::session::tests::Instance;
    use row_data::Value;
    use variables::instance::Config;

    use super::Session;
    use crate::session::tests::database;

    fn query(session: &mut Session, sql: &str) -> Vec<Vec<Value>> {
        let mut rows = Vec::new();
        session
            .query(sql.as_bytes(), None, false, |_, batch| {
                rows.extend(batch);
                Ok(())
            })
            .unwrap();
        rows
    }

    #[test]
    fn projected_history_crosses_flush_patch_delete_and_reinsert() {
        let dir = tempfile::tempdir().unwrap();
        let Instance { main, kv } = Instance::open(dir.path()).unwrap();
        let config_path = dir.path().join("etc/test.conf");
        let config = Arc::new(Config::open(&config_path, Default::default()).unwrap());
        let mut session = Session::new(main.clone(), config, || false, 1);
        query(
            &mut session,
            "CREATE TABLE people(id BIGINT PRIMARY KEY, city BIGINT, age BIGINT)",
        );
        query(&mut session, "INSERT INTO people VALUES(1, 10, 20)");
        main.engine().checkpoint().unwrap();
        let engine = main.engine().transaction_engine();
        let snapshot = || engine.snapshot(None).unwrap();
        let tablet = database(main.engine())
            .find_table(&snapshot(), "people")
            .unwrap()
            .unwrap()
            .tablet;
        let layout = main
            .engine()
            .physical_layout(tablet, &snapshot())
            .unwrap()
            .unwrap();
        let city = layout.columns()[1].id;
        let age = layout.columns()[2].id;
        let key = (1_u64 ^ (1 << 63)).to_be_bytes();
        let read = |view: &engine::Snapshot, ids: &[u32]| {
            let read = main
                .engine()
                .tablets()
                .pin_columns(tablet, view, ids)
                .unwrap();
            let row = read.get_many(&[&key]).unwrap().pop().unwrap()?;
            let mut values = Vec::new();
            layout
                .visit_projected(&row.value, ids, |_, value| {
                    values.push(value.map(|v| i64::from_le_bytes(v.try_into().unwrap())));
                    Some(())
                })
                .unwrap();
            Some(values)
        };
        let base = snapshot();
        query(&mut session, "UPDATE people SET city=11 WHERE id=1");
        let middle = snapshot();
        query(&mut session, "UPDATE people SET age=21 WHERE id=1");
        assert_eq!(read(&middle, &[city, age]), Some(vec![Some(11), Some(20)]));
        assert_eq!(read(&snapshot(), &[age]), Some(vec![Some(21)]));
        main.engine().checkpoint().unwrap();
        query(&mut session, "DELETE FROM people WHERE id=1");
        let deleted = snapshot();
        query(&mut session, "INSERT INTO people VALUES(1, 12, NULL)");
        main.engine().checkpoint().unwrap();
        main.engine()
            .tablets()
            .compact_history(engine.reader(), tablet)
            .unwrap();
        assert_eq!(read(&base, &[city]), Some(vec![Some(10)]));
        assert_eq!(read(&middle, &[city, age]), Some(vec![Some(11), Some(20)]));
        assert_eq!(read(&deleted, &[age]), None);
        assert_eq!(read(&snapshot(), &[city, age]), Some(vec![Some(12), None]));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 0..32u8 {
                    let mut tx = kv.begin().unwrap();
                    tx.put(b"concurrent/component", &[n; 4096]).unwrap();
                    tx.commit().unwrap();
                }
            });
            for n in 0..32 {
                query(
                    &mut session,
                    &format!("UPDATE people SET city={n} WHERE id=1"),
                );
                if n % 8 == 0 {
                    main.engine().checkpoint().unwrap();
                }
            }
        });
        assert_eq!(
            kv.get(b"concurrent/component").unwrap().unwrap(),
            [31; 4096]
        );
        assert_eq!(read(&snapshot(), &[city, age]), Some(vec![Some(31), None]));
        assert_eq!(read(&middle, &[city, age]), Some(vec![Some(11), Some(20)]));
    }

    #[test]
    fn mixed_column_layouts_remain_readable_after_storage_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let instance = Instance::open(dir.path()).unwrap().main;
        let config_path = dir.path().join("etc/test.conf");
        let config = Arc::new(Config::open(&config_path, Default::default()).unwrap());
        let mut session = Session::new(instance.clone(), config, || false, 1);

        query(
            &mut session,
            "CREATE TABLE events (id BIGINT PRIMARY KEY, old_value BIGINT)",
        );
        query(&mut session, "INSERT INTO events VALUES (1, 10), (2, 20)");
        let engine = instance.engine().transaction_engine();
        let tablets = instance.engine().tablets();
        let tablet = database(instance.engine())
            .find_table(&engine.snapshot(None).unwrap(), "events")
            .unwrap()
            .unwrap()
            .tablet;
        let flush = || {
            let installed = tablets.flush(engine, tablet).unwrap().unwrap();
            assert!(
                installed
                    .evict(engine, NonZeroUsize::new(128).unwrap())
                    .unwrap()
                    .0
                    > 0
            );
        };
        flush();
        let pinned = engine.snapshot(None).unwrap();

        query(
            &mut session,
            "ALTER TABLE events ADD COLUMN score BIGINT NOT NULL DEFAULT 7",
        );
        let layout = instance
            .engine()
            .physical_layout(tablet, &pinned)
            .unwrap()
            .unwrap();
        assert_eq!(layout.generation(), 0);
        drop(pinned);
        query(&mut session, "INSERT INTO events VALUES (3, 30, 13)");
        flush();

        {
            let snapshot = engine.snapshot(None).unwrap();
            let layout = instance
                .engine()
                .physical_layout(tablet, &snapshot)
                .unwrap()
                .unwrap();
            let score = layout.columns()[2].id;
            let read = tablets.pin_columns(tablet, &snapshot, &[score]).unwrap();
            let keys = [1_u64, 3].map(|id| (id ^ (1 << 63)).to_be_bytes());
            let rows = read.get_many(&[&keys[0], &keys[1]]).unwrap();
            let mut values = Vec::new();
            for row in rows {
                let row = row.unwrap();
                assert!(layout
                    .visit(&row.value, Default::default(), |_, _| Some(()))
                    .is_none());
                layout
                    .visit_projected(&row.value, &[score], |id, bytes| {
                        values.push((id, i64::from_le_bytes(bytes?.try_into().ok()?)));
                        Some(())
                    })
                    .unwrap();
            }
            assert_eq!(values, [(score, 7), (score, 13)]);
        }

        query(&mut session, "ALTER TABLE events DROP COLUMN old_value");
        query(&mut session, "UPDATE events SET score = 9 WHERE id = 2");
        flush();

        let floor = engine.snapshot(None).unwrap().version();
        engine.advance_history_floor(floor).unwrap();
        assert!(tablets.compact_history(engine.reader(), tablet).unwrap() > 0);
        assert_eq!(
            query(&mut session, "SELECT id, score FROM events ORDER BY id"),
            [
                vec![Value::Signed(1), Value::Signed(7)],
                vec![Value::Signed(2), Value::Signed(9)],
                vec![Value::Signed(3), Value::Signed(13)],
            ]
        );
        instance.engine().checkpoint().unwrap();
        drop(session);
        drop(instance);
        let reopened = Instance::open(dir.path()).unwrap().main;
        let snapshot = reopened.engine().snapshot(None).unwrap();
        let layout = reopened
            .engine()
            .physical_layout(tablet, &snapshot)
            .unwrap()
            .unwrap();
        assert_eq!(layout.generation(), 2);
        // The original and patched rows must decode using only the recovered
        // physical layout, even after the history floor has advanced.
        let read = reopened
            .engine()
            .tablets()
            .pin_read(tablet, &snapshot)
            .unwrap();
        let keys = [1_u64, 2, 3].map(|id| (id ^ (1 << 63)).to_be_bytes());
        let rows = read.get_many(&[&keys[0], &keys[1], &keys[2]]).unwrap();
        let mut scores = Vec::new();
        for row in rows {
            layout
                .visit(&row.unwrap().value, Default::default(), |_, value| {
                    scores.push(i64::from_le_bytes(value?.try_into().ok()?));
                    Some(())
                })
                .unwrap();
        }
        assert_eq!(scores, [7, 9, 13]);
    }
}
