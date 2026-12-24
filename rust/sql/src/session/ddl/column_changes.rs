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

use catalog_types::column_history::ColumnDefinition;
use ddl::Alteration;

use super::{Ddl, Session};

impl Session {
    pub(super) fn plan_alter_commands(
        &self,
        ddl: &Ddl<'_>,
        access: &crate::rows::Access<'_>,
        relation: &catalog::ResolvedRelation<'_, '_>,
        expected: catalog::RelationVersion,
        actions: ::ddl::command::alter::AlterTable<'_>,
        notices: &mut super::Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
    ) -> error::Result<()> {
        let owner = relation.name();
        let resolver = access.resolver()?;
        let attempt = super::super::AttemptSettings::from(settings.take());
        let functions = super::super::functions::Calls::new(self, access).with_settings(&attempt);
        functions.evaluate(|eval| {
            let binding = Binding { session: self, ddl, resolver, owner, eval };
            ::ddl::command::batch::plan(ddl, &binding, resolver, relation, expected, actions, notices)
        })?;
        *settings = attempt.take();
        Ok(())
    }

    fn prepare_conversions<'eval>(
        &self,
        name: catalog::TableName<'_>,
        resolver: catalog::Resolver<'_, '_>,
        source_layout: catalog::ColumnTarget<'_>,
        plan: &mut Alteration<'eval>,
        conversions: Vec<(u64, &parser::Node, bool)>,
        eval: scalar::EvalContext<'eval>,
    ) -> error::Result<()> {
        let source = source_layout.binding_metadata(name.schema)?;
        let virtuals = source_layout.virtual_columns(resolver)?;
        let original = source_layout.schema();
        let ids: Vec<_> = original
            .columns
            .iter()
            .filter(|c| c.lifetime.contains(original.generation))
            .map(|c| c.definition.storage.id)
            .collect();
        for (id, node, explicit) in conversions {
            plan.bind_conversion(
                original,
                id,
                |target, ty| convert_generation(resolver, source_layout.oid(), target, ty),
                |target, ty| self.bind_row_expression(
                    name, resolver, source.clone(), node, ddl::ExpressionUse::Assignment(ty.clone()),
                ).map_err(|error| {
                    if error.downcast_ref::<sql_error::Diagnostic>()
                        .is_some_and(|d| d.state == sql_error::SqlState::DATATYPE_MISMATCH)
                    {
                        cast_error(&target.name, ty.clone(), if explicit { CastSource::Using } else { CastSource::Column })
                    } else {
                        error
                    }
                }),
                |old, ty| convert_default(resolver, old, ty),
                |mut expr, target| {
                    virtuals.expand_row(&mut expr);
                    let program = crate::column_defaults::compile_assignment(&expr, &ids, target)?;
                    Ok(crate::row_transform(program, eval))
                },
            )?;
        }
        Ok(())
    }
}

struct Binding<'a, 'db> {
    session: &'a Session,
    ddl: &'a Ddl<'db>,
    resolver: catalog::Resolver<'a, 'a>,
    owner: catalog::TableName<'a>,
    eval: scalar::EvalContext<'a>,
}

impl ::ddl::command::batch::Binding for Binding<'_, '_> {
    fn resolve_column(&self, target: parser::ColumnDefinition<'_>, column: &mut ColumnDefinition) -> error::Result<Option<row_store::RowTransform<'_>>> {
        let context = self.session.compile_settings().binding(self.owner.schema.as_bytes(), false);
        crate::column_defaults::resolve_column(self.resolver, context, target, column, Some(self.eval))
    }
    fn serial(&self, column: &mut ColumnDefinition, unlogged: bool) -> error::Result<(catalog::Oid, Option<row_store::RowTransform<'_>>)> {
        self.session.serial_column(self.ddl, self.owner, unlogged, column, Some(self.eval))
    }
    fn current_default(&self, column: &ColumnDefinition, value: Option<&parser::Node>) -> error::Result<Option<Vec<u8>>> {
        let context = self.session.compile_settings().binding(self.owner.schema.as_bytes(), false);
        crate::column_defaults::current(self.resolver, context, column, value)
    }
    fn conversions<'a>(&'a self, source: catalog::ColumnTarget<'_>, plan: &mut Alteration<'a>, conversions: Vec<(u64, &parser::Node, bool)>) -> error::Result<()> {
        self.session.prepare_conversions(self.owner, self.resolver, source, plan, conversions, self.eval)
    }
    fn expressions<'a>(&'a self, generated: Vec<(&'a [u8], &'a parser::Node)>, checks: Vec<parser::CheckConstraintSyntax<'a>>) -> error::Result<::ddl::TableExpressions<'a>> {
        self.session.table_expressions(self.owner, self.resolver, generated, checks)
    }
    fn rebind(&self, name: catalog::TableName<'_>, metadata: catalog_types::Table, sql: &str, usage: ::ddl::ExpressionUse) -> error::Result<query::Expr> {
        let syntax = crate::statement::parse_stored_expression(sql, self.session.compile_settings())?;
        self.session.bind_row_expression(name, self.resolver, metadata, syntax.root(), usage)
    }
}

pub(super) fn bind_default(
    column: &catalog_types::column_history::ColumnDefinition,
    resolver: catalog::Resolver<'_, '_>,
    context: binding::BindingContext<'_>,
    relname: &str,
    value: Option<&parser::Node>,
) -> error::Result<Option<Vec<u8>>> {
    ::ddl::command::batch::bind_default(column, relname, value, || {
        crate::column_defaults::current(resolver, context, column, value)
    })
}

fn convert_generation(
    resolver: catalog::Resolver<'_, '_>,
    owner: catalog::Oid,
    column: &catalog_types::column_history::ColumnDefinition,
    target: sql_types::SqlType,
) -> error::Result<Vec<u8>> {
    let lookup =
        binding::state::Binder::simple(resolver);
    let storage = &column.storage;
    let expression = resolver.generation_expression(owner, &storage.current_default)?;
    let assigned = binding::assignment_expression(&lookup, expression, target.clone()).map_err(|error| {
            if !error
                .downcast_ref::<sql_error::Diagnostic>()
                .is_some_and(|d| d.state == sql_error::SqlState::DATATYPE_MISMATCH)
            {
                return error;
            }
            let source = if storage.virtual_only {
                CastSource::Virtual
            } else {
                CastSource::Stored
            };
            cast_error(&column.name, target, source)
        })?;
    let (bytes, _) =
        query::codec::encode_expressions(owner, vec![assigned], &resolver)
            .map_err(|_| sql_error::unsupported())?;
    Ok(bytes)
}

fn convert_default(
    resolver: catalog::Resolver<'_, '_>,
    old: &catalog_types::column_history::ColumnDefinition,
    target: sql_types::SqlType,
) -> error::Result<Vec<u8>> {
    let source = old.sql_type.as_ref().and_then(|ty| ty.builtin()).ok_or_else(sql_error::unsupported)?;
    let dest = target.builtin().ok_or_else(sql_error::unsupported)?;
    let lookup = binding::state::Binder::simple(resolver);
    if !binding::can_assign(&lookup, source, dest)? {
        return Err(cast_error(&old.name, target, CastSource::Default));
    }
    let value = query::codec::decode_default(&old.storage.current_default, &resolver)
        .map_err(|_| catalog::Error::InvalidCatalog)?;
    let assigned = binding::assignment_expression(&lookup, value, target)?;
    query::codec::encode_default(assigned, &resolver)
        .map_err(|_| sql_error::unsupported())
}

enum CastSource {
    Column,
    Using,
    Default,
    Stored,
    Virtual,
}

fn cast_error(name: &[u8], target: sql_types::SqlType, source: CastSource) -> error::Error {
    let name = String::from_utf8_lossy(name);
    let ty = target.builtin().map_or("unknown", |t| t.display_name());
    let prefix = match source {
        CastSource::Column | CastSource::Stored => "",
        CastSource::Using => "result of USING clause for ",
        CastSource::Default => "default for ",
        CastSource::Virtual => "generation expression for ",
    };
    let mut error = sql_error::Diagnostic::error(
        sql_error::SqlState::DATATYPE_MISMATCH,
        format!(r#"{prefix}column "{name}" cannot be cast automatically to type {ty}"#),
    );
    if matches!(source, CastSource::Using) {
        error.hint = Some("You might need to add an explicit cast.".into());
    } else if matches!(source, CastSource::Column) {
        error.hint = Some(format!(
            r#"You might need to specify "USING {name}::{ty}"."#
        ));
    }
    error.into()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use crate::session::tests::Instance;
    use values::ScalarValue;
    use variables::instance::Config;

    use super::Session;
    use crate::session::tests::database;

    fn query(session: &mut Session, sql: &str) -> Vec<Vec<ScalarValue>> {
        let mut rows = Vec::new();
        session
            .query(sql.as_bytes(), None, false, |_, batch, _| {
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
        let engine = main.engine();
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
            let read = engine.read(tablet, view, Some(ids))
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
        engine::test_support::compact_history(engine, tablet);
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
        let engine = instance.engine();
        let tablet = database(instance.engine())
            .find_table(&engine.snapshot(None).unwrap(), "events")
            .unwrap()
            .unwrap()
            .tablet;
        let flush = || {
            assert!(engine::test_support::flush(engine, tablet, NonZeroUsize::new(128)) > 0);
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
            let read = engine.read(tablet, &snapshot, Some(&[score])).unwrap();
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
        engine::test_support::advance_history_floor(engine, floor);
        assert!(engine::test_support::compact_history(engine, tablet) > 0);
        assert_eq!(
            query(&mut session, "SELECT id, score FROM events ORDER BY id"),
            [
                vec![ScalarValue::bigint(1), ScalarValue::bigint(7)],
                vec![ScalarValue::bigint(2), ScalarValue::bigint(9)],
                vec![ScalarValue::bigint(3), ScalarValue::bigint(13)],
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
            .read(tablet, &snapshot, None)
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
