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

use query::Expr;
use values::ScalarValueView;

use super::{compile_read, parse, ReadExecution, ReadPlan};
use crate::rows::Access;

const MAX_PLANS: usize = 16;

struct Entry {
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    settings: CompileSettings,
    table_name: String,
    max_key: u64,
    plan: Arc<ReadPlan>,
}

impl Entry {
    fn matches(&self, point: PointRead<'_>, settings: CompileSettings) -> bool {
        let (prefix, suffix) = point.shape();
        self.prefix == prefix
            && self.suffix == suffix
            && self.settings == settings
            && self.plan.parameter_type(0) == Some(Expr::signed_integer_type(point.value()))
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
    generation: u64,
    entries: VecDeque<Entry>,
}

impl PointReads {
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
        // A relation revision alone cannot guard pg_operator and pg_proc.
        // Neither import nor publish templates for private or older catalogs.
        let Some(generation) = access.snapshot.catalog_generation() else {
            return compile_literal(access, point, query, settings);
        };
        if generation != self.generation {
            self.entries.clear();
            self.generation = generation;
        }
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.matches(point, settings))
        {
            let entry = &self.entries[index];
            let current = access.cached_table(catalog::TableName {
                schema: "", table: &entry.table_name,
            })?;
            if let Some(table) = current.filter(|table| {
                !table.has_descendants() && entry.plan.primary_point_table().map(|id| id.version) == Some(table.version())
            }) {
                if point.value() as u64 <= entry.max_key {
                    access.bind(table);
                    return entry.bind(point);
                }
                return compile_literal(access, point, query, settings);
            }
            self.entries.remove(index);
        }

        if let Some(entry) = compile_template(access, point, settings) {
            let execution = entry.bind(point)?;
            if self.entries.len() == MAX_PLANS {
                self.entries.pop_front();
            }
            self.entries.push_back(entry);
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
    let template = point.template()?;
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
    let plan = compile_read(access, query, crate::catalog::Parameters::Prepared(&parameters)).ok()?;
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
        prefix: prefix.to_vec(),
        suffix: suffix.to_vec(),
        settings,
        table_name: table.name.clone(),
        max_key,
        plan: Arc::new(plan),
    })
}

fn compile_literal(
    access: &Access<'_>,
    point: PointRead<'_>,
    query: Option<QuerySource<'_>>,
    settings: CompileSettings,
) -> error::Result<ReadExecution> {
    let bind = |query| compile_read(access, query, crate::catalog::Parameters::Simple);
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
    fn only_single_integer_point_shapes_are_eligible() {
        let point = PointRead::recognize(b"select c FROM sbtest1 where id = 42;").unwrap();
        assert_eq!(point.value(), 42);
        assert_eq!(
            point.template().unwrap().trim_ascii_end(),
            b"select c FROM sbtest1 where id = ?;"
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
            parallel_worker: false,
            settings: None,
            path: catalog::SearchPath::new(&names, "root"),
            bindings: Default::default(),
            transitions: None,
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
        assert_eq!(parameter, ScalarValue::integer(2));
        assert_eq!(third.parameter_type(0), Some(&sql_types::Oid::INT4.sql_type()));
        assert!(!Arc::ptr_eq(&first, &third));
        let (replacement, new_tablet) = current();
        assert_eq!(third.primary_point_table().unwrap().version, replacement);
        assert_ne!(original, replacement);
        assert_ne!(tablet, new_tablet);
    }
}
