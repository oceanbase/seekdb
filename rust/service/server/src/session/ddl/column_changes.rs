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

use catalog_metadata::native_table::{ColumnLifetime, VersionedColumn};
use native_catalog::Catalog;
use sql_engine::{ColumnChange, TableReference};

use crate::rows::{table_columns, table_name};
use row_store::Table;

use super::{Ddl, QueryError, Session};

impl Session {
    pub(super) fn alter_column(
        &mut self,
        table: TableReference<'_>,
        change: ColumnChange<'_>,
    ) -> Result<(), QueryError> {
        self.begin_ddl()?;
        let name = table_name(self.database.as_bytes(), table)?;
        let snapshot = self
            .instance
            .transaction_engine()
            .snapshot(None)
            .map_err(QueryError::Transaction)?;
        let (table, options) = Catalog::new(&self.instance)
            .find_table_with_options(&snapshot, name)
            .map_err(QueryError::catalog)?;
        let table = table.ok_or(QueryError::UnknownTable)?;
        let mut schema = table_columns(&table.definition, options)?;
        let generation = schema
            .generation
            .checked_add(1)
            .ok_or(QueryError::Unsupported)?;
        let column_name = match &change {
            ColumnChange::Add(column) => column.name(),
            ColumnChange::Drop(name) => *name,
        };
        let found = schema.columns.iter_mut().find(|column| {
            column.lifetime.contains(schema.generation)
                && catalog_metadata::name_matches(false, &column.definition.name, column_name)
        });
        let dropped_column = match (change, found) {
            (ColumnChange::Add(_), Some(_)) => return Err(QueryError::DuplicateColumn),
            (ColumnChange::Drop(_), None) => return Err(QueryError::UnknownColumn),
            (ColumnChange::Drop(_), Some(column)) => {
                if column.definition.key_position != 0 {
                    return Err(QueryError::Unsupported);
                }
                column.lifetime.dropped = Some(generation);
                Some(column.definition.storage.id)
            }
            (ColumnChange::Add(added), None) => {
                let mut column = added.bind::<()>(schema.default_collation).map_err(|_| QueryError::Unsupported)?;
                if !column.nullable && !column.storage.has_current_default {
                    return Err(QueryError::Unsupported);
                }
                let previous = schema.columns.last().ok_or(QueryError::InvalidRow)?;
                column.id = previous
                    .definition
                    .id
                    .checked_add(1)
                    .ok_or(QueryError::Unsupported)?;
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
        Table::validate_columns(&schema)?;
        let definition = schema.encode().map_err(|_| QueryError::InvalidRow)?;
        Ddl::new(&self.instance)
            .revise_table(name, &table, &definition, dropped_column)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use crate::instance::Instance;
    use row_data::Value;
    use variables::instance::Config;

    use super::{Catalog, Session};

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
        Config::install(&config_path, Default::default()).unwrap();
        let config = Arc::new(Config::open(&config_path, Default::default()).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let mut session = Session::new(main.clone(), config, socket, 1);
        query(&mut session, "CREATE TABLE people(id BIGINT PRIMARY KEY, city BIGINT, age BIGINT)");
        query(&mut session, "INSERT INTO people VALUES(1, 10, 20)");
        main.checkpoint().unwrap();
        let engine = main.transaction_engine();
        let snapshot = || engine.snapshot(None).unwrap();
        let tablet = Catalog::new(&main).find_table(&snapshot(), "people").unwrap().unwrap().tablet;
        let layout = main.physical_layout(tablet, &snapshot()).unwrap().unwrap();
        let city = layout.columns()[1].id;
        let age = layout.columns()[2].id;
        let key = (1_u64 ^ (1 << 63)).to_be_bytes();
        let read = |view: &transaction::Snapshot, ids: &[u32]| {
            let read = main.tablets().pin_columns(tablet, view, ids).unwrap();
            let row = read.get_many(&[&key]).unwrap().pop().unwrap()?;
            let mut values = Vec::new();
            layout.visit_projected(&row.value, ids, |_, value| {
                values.push(value.map(|v| i64::from_le_bytes(v.try_into().unwrap())));
                Some(())
            }).unwrap();
            Some(values)
        };
        let base = snapshot();
        query(&mut session, "UPDATE people SET city=11 WHERE id=1");
        let middle = snapshot();
        query(&mut session, "UPDATE people SET age=21 WHERE id=1");
        assert_eq!(read(&middle, &[city, age]), Some(vec![Some(11), Some(20)]));
        assert_eq!(read(&snapshot(), &[age]), Some(vec![Some(21)]));
        main.checkpoint().unwrap();
        query(&mut session, "DELETE FROM people WHERE id=1");
        let deleted = snapshot();
        query(&mut session, "INSERT INTO people VALUES(1, 12, NULL)");
        main.checkpoint().unwrap();
        main.tablets().compact_history(engine.reader(), tablet).unwrap();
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
                query(&mut session, &format!("UPDATE people SET city={n} WHERE id=1"));
                if n % 8 == 0 { main.checkpoint().unwrap(); }
            }
        });
        assert_eq!(kv.get(b"concurrent/component").unwrap().unwrap(), [31; 4096]);
        assert_eq!(read(&snapshot(), &[city, age]), Some(vec![Some(31), None]));
        assert_eq!(read(&middle, &[city, age]), Some(vec![Some(11), Some(20)]));
    }

    #[test]
    fn mixed_column_layouts_remain_readable_after_storage_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let instance = Instance::open(dir.path()).unwrap().main;
        let config_path = dir.path().join("etc/test.conf");
        Config::install(&config_path, Default::default()).unwrap();
        let config = Arc::new(Config::open(&config_path, Default::default()).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let mut session = Session::new(instance.clone(), config, socket, 1);

        query(
            &mut session,
            "CREATE TABLE events (id BIGINT PRIMARY KEY, old_value BIGINT)",
        );
        query(&mut session, "INSERT INTO events VALUES (1, 10), (2, 20)");
        let engine = instance.transaction_engine();
        let tablets = instance.tablets();
        let tablet = Catalog::new(&instance)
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
        let layout = instance.physical_layout(tablet, &pinned).unwrap().unwrap();
        assert_eq!(layout.generation(), 0);
        drop(pinned);
        query(&mut session, "INSERT INTO events VALUES (3, 30, 13)");
        flush();

        {
            let snapshot = engine.snapshot(None).unwrap();
            let layout = instance.physical_layout(tablet, &snapshot).unwrap().unwrap();
            let score = layout.columns()[2].id;
            let read = tablets.pin_columns(tablet, &snapshot, &[score]).unwrap();
            let keys = [1_u64, 3].map(|id| (id ^ (1 << 63)).to_be_bytes());
            let rows = read.get_many(&[&keys[0], &keys[1]]).unwrap();
            let mut values = Vec::new();
            for row in rows {
                let row = row.unwrap();
                assert!(layout.visit(&row.value, Default::default(), |_, _| Some(())).is_none());
                layout.visit_projected(&row.value, &[score], |id, bytes| {
                    values.push((id, i64::from_le_bytes(bytes?.try_into().ok()?)));
                    Some(())
                }).unwrap();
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
        instance.checkpoint().unwrap();
        drop(session);
        drop(instance);
        let reopened = Instance::open(dir.path()).unwrap().main;
        let snapshot = reopened.transaction_engine().snapshot(None).unwrap();
        let layout = reopened.physical_layout(tablet, &snapshot).unwrap().unwrap();
        assert_eq!(layout.generation(), 2);
        // The original and patched rows must decode using only the recovered
        // physical layout, even after the history floor has advanced.
        let read = reopened.tablets().pin_read(tablet, &snapshot).unwrap();
        let keys = [1_u64, 2, 3].map(|id| (id ^ (1 << 63)).to_be_bytes());
        let rows = read.get_many(&[&keys[0], &keys[1], &keys[2]]).unwrap();
        let mut scores = Vec::new();
        for row in rows {
            layout.visit(&row.unwrap().value, Default::default(), |_, value| {
                scores.push(i64::from_le_bytes(value?.try_into().ok()?));
                Some(())
            }).unwrap();
        }
        assert_eq!(scores, [7, 9, 13]);
    }
}
