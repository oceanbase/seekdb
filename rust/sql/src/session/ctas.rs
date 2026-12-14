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

use crate::rows::Writer;
use executor::{ScanReader, StatementWriter};
use row_data::OwnedRow;
use crate::compiler::{CreateTable, SelectColumn, Statement};
use sql_types::{IntegerType, IntegerWidth, SqlType};

use crate::session::{parse, QueryError, Session};

impl Session {
    pub(crate) fn create_ctas(&mut self, table: &CreateTable<'_>, source: &[u8]) -> Result<(), QueryError> {
        let snapshot = self
            .instance
            .engine()
            .snapshot(self.active.as_ref())
            .map_err(QueryError::Transaction)?;
        let name = crate::rows::table_name(self.database.as_bytes(), table.target)?;
        if self
            .instance
            .find_table(&snapshot, name)
            .map_err(QueryError::catalog)?
            .is_some()
        {
            if table.if_not_exists {
                self.notices.push(format!(
                    "relation {:?} already exists, skipping",
                    String::from_utf8_lossy(table.target.name),
                ));
                return Ok(());
            }
            return Err(QueryError::semantic(
                "42P07",
                format!(
                    "relation {:?} already exists",
                    String::from_utf8_lossy(table.target.name)
                ),
            ));
        }
        let prepared;
        let query = if let Some(execute) = table.execute {
            let key = std::str::from_utf8(execute).map_err(|_| QueryError::Syntax)?;
            let sql = self.prepared_sql.get(key).ok_or_else(|| {
                QueryError::semantic("26000", format!("prepared statement {key:?} does not exist"))
            })?;
            prepared = parse(sql.as_bytes(), self.compile_settings())?;
            let Statement::Select { query, explain: None } =
                prepared.classify::<QueryError>().map_err(QueryError::plan)?
            else {
                return Err(QueryError::Unsupported);
            };
            query
        } else {
            table
                .query_source(source, self.compile_settings())
                .ok_or(QueryError::Unsupported)?
        };
        let (columns, rows) = if query.single_table().is_some_and(|target| {
            target.name == b"pg_class" && target.database.is_none_or(|db| db == b"pg_catalog")
        }) {
            crate::relation_catalog::select(&self.instance, &snapshot, &self.database, query)?
        } else {
            let access = crate::rows::Access { dependencies: None,
                instance: &self.instance,
                snapshot,
                database: self.database.as_bytes(),
            };
            let plan = super::compile_read(&access, query, false)?;
            let columns = plan.columns().to_vec();
            let mut rows = Vec::new();
            plan.execute(
                &[],
                &access,
                Default::default(),
                Default::default(),
                |mut batches| {
                    while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                        rows.extend(batch);
                    }
                    Ok(())
                },
            )?;
            (columns, rows)
        };
        let definition = definition(table, &columns)?;
        // Persist the same schema representation as a regular table. Validate
        // its storage layout before publishing the schema and typed rows together.
        let parsed = parse(&definition, self.compile_settings())?;
        let Statement::Ddl {
            command: crate::compiler::DdlStatement::CreateTable(schema),
            ..
        } = parsed.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::InvalidRow);
        };
        let fields = schema
            .bind_elements_for_storage::<QueryError>(true)
            .map_err(QueryError::plan)?;
        crate::rows::Table::layout_for(fields.columns)?;
        let database = self.database.clone();
        let name = crate::rows::table_name(database.as_bytes(), table.target)?;
        self.with_schema_change(|session, tx| {
            session
                .instance
                .create_postgres_table_in(tx, name, &definition, &definition, 1, None)
                .map_err(QueryError::catalog)?;
            if rows.is_empty() {
                return Ok(());
            }
            let engine = session.instance.engine();
            let statement = engine.begin_statement(tx).map_err(QueryError::Transaction)?;
            let result = (|| {
                let snapshot = engine
                    .statement_snapshot(&statement)
                    .map_err(QueryError::Transaction)?;
                let access = crate::rows::Access { dependencies: None,
                    instance: &session.instance,
                    snapshot,
                    database: database.as_bytes(),
                };
                let target = access.table(table.target)?;
                let storage = access.prepare(&target)?;
                let mut writer = Writer {
                    instance: &session.instance,
                    tx,
                    statement: &statement,
                };
                let layout = Writer::layout(&storage);
                for chunk in rows.chunks(128) {
                    let batch = chunk
                        .iter()
                        .map(|row| OwnedRow::new(layout, row.clone()).map_err(|_| QueryError::InvalidRow))
                        .collect::<Result<Vec<_>, _>>()?;
                    writer.insert_batch(&storage, &batch, Default::default())?;
                }
                Ok(())
            })();
            engine
                .end_statement(tx, &statement, result.is_err())
                .map_err(QueryError::Transaction)?;
            result
        })
    }
}

fn definition(table: &CreateTable<'_>, columns: &[SelectColumn]) -> Result<Vec<u8>, QueryError> {
    let persistence = if table.temporary {
        "TEMP "
    } else if table.unlogged {
        "UNLOGGED "
    } else {
        ""
    };
    let mut sql = format!(
        "CREATE {persistence}TABLE `{}` (",
        String::from_utf8_lossy(table.target.name).replace('`', "``")
    );
    for (index, column) in columns.iter().enumerate() {
        if index != 0 {
            sql.push_str(", ");
        }
        sql.push('`');
        sql.push_str(&String::from_utf8_lossy(&column.name).replace('`', "``"));
        sql.push_str("` ");
        sql.push_str(declaration(column.descriptor.ty)?);
    }
    sql.push(')');
    Ok(sql.into_bytes())
}

fn declaration(ty: SqlType) -> Result<&'static str, QueryError> {
    match ty {
        SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits8)) => Ok("TINYINT"),
        SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits16)) => Ok("SMALLINT"),
        SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits24 | IntegerWidth::Bits32)) => Ok("INT"),
        SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64)) => Ok("BIGINT"),
        SqlType::Varchar(_) | SqlType::Text(_) => Ok("TEXT"),
        SqlType::Char(_) => Ok("CHAR(1)"),
        _ => Err(QueryError::Unsupported),
    }
}
