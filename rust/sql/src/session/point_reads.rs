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

use std::{collections::VecDeque, sync::Arc};

use crate::{CompileSettings, PointRead, QuerySource, Statement};

use values::ScalarValueView;
use query::Expr;

use super::{compile_read, parse, ReadExecution, ReadPlan};
use crate::rows::Access;

const MAX_PLANS: usize = 16;

enum Shape {
    Literal { prefix: Vec<u8>, suffix: Vec<u8>, max_key: u64 },
    Prepared(Vec<u8>),
}

struct Entry {
    shape: Shape,
    settings: CompileSettings,
    table_name: String,
    plan: Arc<ReadPlan>,
}

pub(super) fn rebind(access: &Access<'_>, table_name: &str, plan: &ReadPlan) -> error::Result<bool> {
    let current = access.cached_table(catalog::TableName {
        schema: "", table: table_name,
    })?;
    let Some(table) = current.filter(|table| {
        !table.has_descendants() && plan.primary_point_table().map(|id| id.version) == Some(table.version())
    }) else { return Ok(false) };
    access.bind(table);
    Ok(true)
}

pub(super) fn parameter_table(
    access: &Access<'_>, plan: &ReadPlan, ty: &sql_types::SqlType,
) -> error::Result<Option<String>> {
    let Some(id) = plan.primary_point_table().filter(|_| {
        matches!(plan.columns(), [column] if !column.computed) && plan.parameter_type(0) == Some(ty)
    }) else { return Ok(None) };
    let table = access.resolve(id)?;
    Ok((!table.is_partitioned()).then(|| table.name.clone()))
}

impl Entry {
    fn matches(&self, point: PointRead<'_>, settings: CompileSettings) -> bool {
        matches!(&self.shape, Shape::Literal { prefix, suffix, .. }
            if (prefix.as_slice(), suffix.as_slice()) == point.shape() && self.settings == settings
                && self.plan.parameter_type(0) == Some(Expr::signed_integer_type(point.value())))
    }

    fn bind(&self, point: PointRead<'_>) -> error::Result<ReadExecution> {
        let ty = self.plan.parameter_type(0).ok_or_else(sql_error::invalid_parameters)?;
        let key = ScalarValueView::signed_with_type(ty, point.value())
            .map_err(|_| sql_error::invalid_parameters())?;
        Ok(ReadExecution::Point(Arc::clone(&self.plan), key.into_owned()))
    }
}

#[derive(Default)]
pub(super) struct PointReads {
    entries: VecDeque<Entry>,
    generation: u64,
}

impl PointReads {
    // pg_operator and pg_proc can change without a table revision.
    // Private and older snapshots must neither import nor publish templates.
    fn current(&mut self, access: &Access<'_>) -> bool {
        let Some(generation) = access.snapshot.catalog_generation() else { return false };
        if self.generation != generation {
            self.entries.clear();
            self.generation = generation;
        }
        true
    }

    fn insert(&mut self, entry: Entry) {
        if self.entries.len() == MAX_PLANS {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    // Only a direct column lookup has all its dependencies covered by
    // the table revision. Other statements still plan from type hints
    // alone, but must bind their relations again on each snapshot.
    pub(super) fn generic(
        &mut self, access: &Access<'_>, query: QuerySource<'_>,
        metadata: &super::PreparedMetadata, value: &values::ScalarValue,
    ) -> error::Result<ReadExecution> {
        let [Some(ty)] = metadata.parameters.as_slice() else { return Err(sql_error::invalid_parameters()) };
        let compile = || super::plan_read(access, query, binding::state::Parameters::Prepared(&metadata.parameters),
            super::ScanParameters::Execute(std::slice::from_ref(value)));
        if !self.current(access) {
            let plan = compile()?;
            metadata.validate_result(plan.columns())?;
            return Ok(ReadExecution::Ordinary(plan, vec![value.clone()]));
        }
        if let Some(index) = self.entries.iter().position(|entry| {
            matches!(&entry.shape, Shape::Prepared(sql) if sql == query.source)
                && entry.settings == query.settings && entry.plan.parameter_type(0) == Some(ty)
        }) {
            let entry = &self.entries[index];
            if rebind(access, &entry.table_name, &entry.plan)? {
                metadata.validate_result(entry.plan.columns())?;
                return Ok(ReadExecution::Point(Arc::clone(&entry.plan), value.clone()));
            }
            self.entries.remove(index);
        }
        let plan = compile()?;
        metadata.validate_result(plan.columns())?;
        if let Some(table_name) = parameter_table(access, &plan, ty)? {
            let plan = Arc::new(plan);
            self.insert(Entry {
                shape: Shape::Prepared(query.source.to_vec()), settings: query.settings,
                table_name, plan: Arc::clone(&plan),
            });
            return Ok(ReadExecution::Point(plan, value.clone()));
        }
        Ok(ReadExecution::Ordinary(plan, vec![value.clone()]))
    }

    pub(super) fn contains(
        &self,
        point: PointRead<'_>,
        settings: CompileSettings,
    ) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.matches(point, settings))
    }

    pub(super) fn compile(
        &mut self,
        access: &Access<'_>,
        point: PointRead<'_>,
        query: Option<QuerySource<'_>>,
        settings: CompileSettings,
    ) -> error::Result<ReadExecution> {
        if !self.current(access) {
            return compile_literal(access, point, query, settings);
        }
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.matches(point, settings))
        {
            let entry = &self.entries[index];
            let Shape::Literal { max_key, .. } = entry.shape else { unreachable!() };
            if point.value() as u64 > max_key {
                return compile_literal(access, point, query, settings);
            }
            if rebind(access, &entry.table_name, &entry.plan)? {
                return entry.bind(point);
            }
            self.entries.remove(index);
        }

        if let Some(entry) = compile_template(access, point, settings) {
            let execution = entry.bind(point)?;
            self.insert(entry);
            return Ok(execution);
        }

        compile_literal(access, point, query, settings)
    }
}

fn compile_template(
    access: &Access<'_>,
    point: PointRead<'_>,
    settings: CompileSettings,
) -> Option<Entry> {
    let template = point.template();
    let parsed = parse(&template, settings).ok()?;
    let Statement::Select {
        query,
        explain: None,
    } = parsed.classify().ok()?
    else {
        return None;
    };
    // Inferring the parameter from a BIGINT key would turn int84eq into int8eq.
    let literal = Expr::signed_integer_type(point.value());
    let parameters = [Some(literal.clone())];
    let resolver = access.resolver().ok()?;
    // A point plan caches one table version. A partition tree must be
    // routed again for each literal in the current snapshot.
    let analyzed = crate::select::analyze_select(
        resolver,
        b"",
        query,
        crate::select::SelectPurpose::Execute(binding::state::Parameters::Prepared(&parameters)),
        || Ok(access),
    ).ok()?;
    let base = analyzed.single_base_table()?;
    base.primary_key?;
    let crate::rows::Source::Stored(source, _, None) = &base.handle else { return None };
    if source.is_partitioned() {
        return None;
    }
    let plan = analyzed.plan(resolver).ok()?;
    // The relation version covers a direct column read. A computed value
    // such as current_schema also depends on namespaces with no such table.
    if !matches!(plan.columns(), [column] if !column.computed) {
        return None;
    }
    let table = access.resolve(plan.primary_point_table()?).ok()?;
    if plan.parameter_type(0)? != literal {
        return None;
    }
    let max_key = table.codec().max_primary_key()?;
    if point.value() as u64 > max_key {
        return None;
    }
    let (prefix, suffix) = point.shape();
    Some(Entry {
        shape: Shape::Literal { prefix: prefix.to_vec(), suffix: suffix.to_vec(), max_key },
        settings,
        table_name: table.name.clone(),
        plan: Arc::new(plan),
    })
}

fn compile_literal(
    access: &Access<'_>,
    point: PointRead<'_>,
    query: Option<QuerySource<'_>>,
    settings: CompileSettings,
) -> error::Result<ReadExecution> {
    let bind = |query| compile_read(access, query, binding::state::Parameters::Simple);
    let plan = if let Some(query) = query {
        bind(query)?
    } else {
        // A cached fast path has no outer ParsedStatement to locate errors
        // when a schema change invalidates the point plan.
        let parsed = parse(point.sql(), settings)?;
        let Statement::Select { query, explain: None } =
            parsed.classify().map_err(|err| parsed.locate(err))?
        else {
            return Err(sql_error::unsupported());
        };
        bind(query).map_err(|err| parsed.locate(err))?
    };
    Ok(ReadExecution::Ordinary(plan, Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use values::ScalarValue;

    #[test]
    fn prepared_keys_follow_mode_and_table_replacement() {
        use super::super::tests::{query, Instance};
        use crate::Session;
        use values::ScalarValue;
        use variables::instance::Config;

        let dir = tempfile::tempdir().unwrap();
        let instance = Instance::open(dir.path()).unwrap();
        let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
        let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
        let create = "CREATE TABLE items (id int PRIMARY KEY, c int)";
        query(&mut session, create).unwrap();
        query(&mut session, "INSERT INTO items VALUES (1,10),(2,20)").unwrap();
        let sql = b"SELECT c FROM items WHERE id=$1";
        let metadata = session.describe_prepared(sql, &[]).unwrap().unwrap();
        let read = |session: &mut Session, key| {
            let mut values = Vec::new();
            session.query(sql, Some((&metadata, &[key])), false, |_, rows, _| {
                values.extend(rows.into_iter().map(|row| row[0].as_i64().unwrap().unwrap()));
                Ok(())
            }).unwrap();
            values
        };
        query(&mut session, "SET plan_cache_mode = force_custom_plan").unwrap();
        assert_eq!(read(&mut session, ScalarValue::integer(2)), [20]);
        assert!(session.point_reads.entries.is_empty());
        query(&mut session, "BEGIN").unwrap();
        query(&mut session, "SET LOCAL plan_cache_mode = force_generic_plan").unwrap();
        assert_eq!(read(&mut session, ScalarValue::integer(1)), [10]);
        let cached = Arc::clone(&session.point_reads.entries.front().unwrap().plan);
        assert_eq!(read(&mut session, ScalarValue::integer(2)), [20]);
        assert!(read(&mut session, ScalarValue::NULL).is_empty());
        assert_eq!(session.point_reads.entries.len(), 1);
        assert!(Arc::ptr_eq(&cached, &session.point_reads.entries[0].plan));
        query(&mut session, "COMMIT").unwrap();
        query(&mut session, "DROP TABLE items").unwrap();
        query(&mut session, create).unwrap();
        query(&mut session, "INSERT INTO items VALUES (1,30)").unwrap();
        assert_eq!(read(&mut session, ScalarValue::integer(1)), [30]);
        query(&mut session, "SET plan_cache_mode = force_generic_plan").unwrap();
        assert_eq!(read(&mut session, ScalarValue::integer(1)), [30]);
        assert!(!Arc::ptr_eq(&cached, &session.point_reads.entries[0].plan));
    }

    #[test]
    fn only_single_integer_point_shapes_are_eligible() {
        assert!(PointRead::parameterized(b"SELECT c FROM t WHERE id = $1;"));
        assert!(!PointRead::parameterized(b"SELECT c FROM t WHERE id = $10"));
        assert!(!PointRead::parameterized(b"SELECT c FROM t WHERE id = $1 OR id = 2"));
        let point = PointRead::recognize(b"select c FROM sbtest1 where id = 42;").unwrap();
        assert_eq!(point.value(), 42);
        assert_eq!(
            point.template().trim_ascii_end(),
            b"select c FROM sbtest1 where id = $1;"
        );
        for sql in [
            &b"SELECT c FROM t WHERE id=-1"[..],
            b"SELECT c FROM t WHERE id=01",
            b"SELECT c FROM t WHERE id=1.0",
            b"SELECT c FROM t WHERE id=1 OR id=2",
            b"SELECT c FROM t WHERE id=1; SELECT 1",
            b"SELECT c FROM test.t WHERE id=1",
            b"SELECT c FROM t WHERE id=9223372036854775808",
            b"SELECT /*+ QUERY_TIMEOUT(1) */ c FROM t WHERE id=1",
        ] {
            assert!(PointRead::recognize(sql).is_none(), "{sql:?}");
        }
    }

    #[test]
    fn point_plan_reuses_parameters_and_follows_table_replacement() {
        use super::super::tests::run_ddl;

        fn columns(sql: &[u8]) -> catalog_types::native_table::VersionedColumns {
            let parsed = super::super::parse(sql, Default::default()).unwrap();
            let Ok(crate::Statement::Ddl(crate::DdlStatement::CreateTable(table))) =
                parsed.classify()
            else {
                panic!("expected CREATE TABLE");
            };
            let Ok(elements) = table.bind_elements() else {
                panic!("invalid table definition");
            };
            catalog_types::native_table::VersionedColumns::initial(elements.columns)
        }

        let directory = tempfile::tempdir().unwrap();
        let instance = crate::session::tests::Instance::open(directory.path())
            .unwrap()
            .main;
        run_ddl(instance.engine(), |ddl| ddl.create_table(
                "items",
                &columns(b"CREATE TABLE items(id INT PRIMARY KEY, c CHAR(60))"),
            ))
            .unwrap();
        let names = vec!["public".to_string()];
        let memory = executor::MemoryBudget::default();
        let access = || Access {
            memory: &memory,
            statement: None,
            prepared: None, cursors: None,
            settings: None,
            path: catalog::SearchPath::new(&names, "root"),
            statement_settings: None,
            bindings: Default::default(),
            common: &[], transition_tables: &[],
            reads: None,
            owner: None,
            instance: &instance,
            snapshot: instance.engine().snapshot(None).unwrap(),
        };
        let settings = CompileSettings::default();
        let mut cache = PointReads::default();
        let mut compile = |sql| {
            cache
                .compile(
                    &access(),
                    PointRead::recognize(sql).unwrap(),
                    None,
                    settings,
                )
                .unwrap()
        };
        let ReadExecution::Point(first, parameter) =
            compile(b"SELECT c FROM items WHERE id=1")
        else {
            panic!("expected a compiled primary point plan")
        };
        assert_eq!(parameter, ScalarValue::integer(1));
        let ReadExecution::Point(second, parameter) =
            compile(b"SELECT c FROM items WHERE id=42")
        else {
            panic!("expected reuse with the current literal")
        };
        assert_eq!(parameter, ScalarValue::integer(42));
        assert!(Arc::ptr_eq(&first, &second));
        let current = || {
            let view = access();
            let table = view.lookup("items".into(), engine::ObjectLockMode::AccessShare)
                .unwrap().unwrap();
            (table.version(), table.leaf().unwrap().base.tablet)
        };
        let (original, tablet) = current();
        assert_eq!(first.primary_point_table().unwrap().version, original);

        let oversized = compile(b"SELECT c FROM items WHERE id=2147483648");
        assert!(matches!(oversized, ReadExecution::Ordinary(_, _)));

        run_ddl(instance.engine(), |ddl| ddl.drop_table("items")).unwrap();
        run_ddl(instance.engine(), |ddl| ddl.create_table(
                "items",
                &columns(b"CREATE TABLE items(id BIGINT PRIMARY KEY, c INT)"),
            ))
            .unwrap();
        let ReadExecution::Point(third, parameter) =
            compile(b"SELECT c FROM items WHERE id=2")
        else {
            panic!("expected a new plan for the replacement table")
        };
        assert_eq!(parameter, ScalarValue::bigint(2));
        assert!(!Arc::ptr_eq(&first, &third));
        let (replacement, new_tablet) = current();
        assert_eq!(third.primary_point_table().unwrap().version, replacement);
        assert_ne!(original, replacement);
        assert_ne!(tablet, new_tablet);
    }
}
