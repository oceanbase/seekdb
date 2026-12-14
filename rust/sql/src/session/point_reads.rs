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

use native_catalog::{Catalog, TableName};
use row_data::TypedValue;
use crate::{CompileSettings, PointRead, QuerySource, Statement};
use sql_types::{LogicalType};

use super::{compile_read, parse, QueryError, ReadExecution, ReadPlan};
use crate::rows::Access;

const MAX_PLANS: usize = 16;

struct Entry {
    database: Vec<u8>,
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    settings: CompileSettings,
    tablet: engine::TabletId,
    revision: u64,
    max_key: u64,
    plan: Arc<ReadPlan>,
}

impl Entry {
    fn matches(&self, database: &[u8], point: PointRead<'_>, settings: CompileSettings) -> bool {
        let (prefix, suffix) = point.shape();
        self.database == database
            && self.prefix == prefix
            && self.suffix == suffix
            && self.settings == settings
    }
}

#[derive(Default)]
pub(super) struct PointReads(VecDeque<Entry>);

impl PointReads {
    pub(super) fn contains(
        &self,
        database: &[u8],
        point: PointRead<'_>,
        settings: CompileSettings,
    ) -> bool {
        self.0
            .iter()
            .any(|entry| entry.matches(database, point, settings))
    }

    pub(super) fn compile(
        &mut self,
        access: &Access<'_>,
        point: PointRead<'_>,
        query: Option<QuerySource<'_>>,
        settings: CompileSettings,
    ) -> Result<ReadExecution, QueryError> {
        if let Some(index) = self
            .0
            .iter()
            .position(|entry| entry.matches(access.database, point, settings))
        {
            let entry = &self.0[index];
            let current = Catalog::new(access.instance.engine())
                .find_table(
                    &access.snapshot,
                    TableName {
                        database: std::str::from_utf8(access.database)
                            .map_err(|_| QueryError::Syntax)?,
                        table: std::str::from_utf8(point.table()).map_err(|_| QueryError::Syntax)?,
                    },
                )
                .map_err(QueryError::catalog)?;
            if current.is_some_and(|table| {
                table.tablet == entry.tablet && table.revision.get() == entry.revision
            }) {
                if point.value() as u64 <= entry.max_key {
                    return Ok(ReadExecution::Point(
                        Arc::clone(&entry.plan),
                        TypedValue::bigint(point.value()),
                    ));
                }
                return compile_literal(access, point, query, settings);
            }
            self.0.remove(index);
        }

        if let Some(entry) = compile_template(access, point, settings) {
            let execution =
                ReadExecution::Point(Arc::clone(&entry.plan), TypedValue::bigint(point.value()));
            if self.0.len() == MAX_PLANS {
                self.0.pop_front();
            }
            self.0.push_back(entry);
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
    } = parsed.classify::<QueryError>().ok()?
    else {
        return None;
    };
    let plan = compile_read(access, query, true).ok()?;
    let table = plan.primary_point_table()?;
    let Some(width) = plan
        .parameter_types(1)
        .into_iter()
        .next()
        .flatten()
        .as_ref()
        .and_then(LogicalType::integer_id)
        .filter(|id| id.is_signed_integer())
    else {
        return None;
    };
    let max_key = (width.integer_bounds()?.1 as u64).min(table.max_primary_key()?);
    if point.value() as u64 > max_key {
        return None;
    }
    let (tablet, revision) = table.identity();
    let (prefix, suffix) = point.shape();
    Some(Entry {
        database: access.database.to_vec(),
        prefix: prefix.to_vec(),
        suffix: suffix.to_vec(),
        settings,
        tablet,
        revision,
        max_key,
        plan: Arc::new(plan),
    })
}

fn compile_literal(
    access: &Access<'_>,
    point: PointRead<'_>,
    query: Option<QuerySource<'_>>,
    settings: CompileSettings,
) -> Result<ReadExecution, QueryError> {
    let parsed;
    let query = if let Some(query) = query {
        query
    } else {
        parsed = parse(point.sql(), settings)?;
        let Statement::Select {
            query,
            explain: None,
        } = parsed.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::Unsupported);
        };
        query
    };
    let plan = compile_read(access, query, false)?;
    Ok(ReadExecution::Ordinary(plan, Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        use super::super::ddl::Ddl;

        fn columns(sql: &[u8]) -> catalog_metadata::native_table::VersionedColumns {
            let parsed = super::super::parse(sql, Default::default()).unwrap();
            let Ok(crate::Statement::Ddl(crate::DdlStatement::CreateTable(table))) = parsed.classify::<()>() else {
                panic!("expected CREATE TABLE");
            };
            let Ok(elements) = table.bind_elements_for_storage::<()>(true) else {
                panic!("invalid table definition");
            };
            catalog_metadata::native_table::VersionedColumns::initial(elements.columns)
        }

        let directory = tempfile::tempdir().unwrap();
        let instance = crate::session::tests::Instance::open(directory.path()).unwrap().main;
        let tablet = Ddl::new(instance.engine())
            .create_table(
                "items",
                &columns(b"CREATE TABLE items(id INT PRIMARY KEY, c CHAR(60))"),
            )
            .unwrap();
        let access = || Access {
            instance: &instance,
            snapshot: instance.engine().snapshot(None).unwrap(),
            database: b"test",
            dependencies: None,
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
        let ReadExecution::Point(first, value) =
            compile(b"SELECT c FROM items WHERE id=1")
        else {
            panic!("expected a compiled primary point plan")
        };
        assert_eq!(value.as_i64(),Ok(Some(1)));
        let ReadExecution::Point(second, value) =
            compile(b"SELECT c FROM items WHERE id=42")
        else {
            panic!("expected reuse with the current literal")
        };
        assert_eq!(value.as_i64(),Ok(Some(42)));
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.primary_point_table().unwrap().identity().0, tablet);

        let oversized = compile(b"SELECT c FROM items WHERE id=2147483648");
        assert!(matches!(oversized, ReadExecution::Ordinary(_, _)));

        Ddl::new(instance.engine()).drop_table("items").unwrap();
        let replacement = Ddl::new(instance.engine())
            .create_table("items", &columns(b"CREATE TABLE items(id BIGINT PRIMARY KEY, c INT)"))
            .unwrap();
        let ReadExecution::Point(third, value) =
            compile(b"SELECT c FROM items WHERE id=2")
        else {
            panic!("expected a new plan for the replacement table")
        };
        assert_eq!(value.as_i64(),Ok(Some(2)));
        assert!(!Arc::ptr_eq(&first, &third));
        assert_eq!(
            third.primary_point_table().unwrap().identity().0,
            replacement
        );
    }
}
