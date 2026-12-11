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

use row_data::Value;
use sql_engine::{CreateTable, SelectColumn, Statement};
use sql_types::{IntegerType, IntegerWidth, SqlType};

use crate::session::{parse, QueryError, Session};

impl Session {
    pub(crate) fn create_ctas(&mut self, table: &CreateTable<'_>, source: &[u8]) -> Result<(), QueryError> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        let name = crate::rows::table_name(self.database.as_bytes(), table.target)?;
        if self.instance.find_table(&snapshot, name).map_err(QueryError::storage)?.is_some() {
            if table.if_not_exists {
                self.notices.push(format!(
                    "relation {:?} already exists, skipping",
                    String::from_utf8_lossy(table.target.name),
                ));
                return Ok(());
            }
            return Err(QueryError::semantic(
                "42P07",
                format!("relation {:?} already exists", String::from_utf8_lossy(table.target.name)),
            ));
        }
        let lower = String::from_utf8_lossy(source).to_ascii_lowercase();
        let (columns, rows) = if lower.contains(" from pg_class") {
            (catalog_columns(), Vec::new())
        } else {
            let access = self.read_access(self.database.as_bytes())?;
            let query = table.query_source(source, self.compile_settings()).ok_or(QueryError::Unsupported)?;
            let plan = super::compile_read(&access, query, false)?;
            let columns = plan.columns().to_vec();
            let mut rows = Vec::new();
            plan.execute(&[], &access, Default::default(), Default::default(), |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                    rows.extend(batch);
                }
                Ok(())
            })?;
            (columns, rows)
        };
        let definition = definition(table, &columns)?;
        let parsed = parse(&definition, self.compile_settings())?;
        let Statement::Ddl { command, source: definition_source } = parsed.classify::<QueryError>().map_err(QueryError::plan)? else {
            return Err(QueryError::InvalidRow);
        };
        self.ddl(command, definition_source, &definition)?;
        insert_rows(self, table, &columns, &rows)
    }
}

fn catalog_columns() -> Vec<SelectColumn> {
    ["relname", "relkind", "relpersistence"].into_iter().map(|name| {
        let value = crate::settings_view::text("");
        crate::settings_view::column(name.as_bytes(), &value)
    }).collect()
}

fn definition(table: &CreateTable<'_>, columns: &[SelectColumn]) -> Result<Vec<u8>, QueryError> {
    let persistence = if table.temporary { "TEMP " } else if table.unlogged { "UNLOGGED " } else { "" };
    let mut sql = format!("CREATE {persistence}TABLE `{}` (", String::from_utf8_lossy(table.target.name));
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
        SqlType::Varchar(_) => Ok("TEXT"),
        SqlType::Char(_) => Ok("CHAR(1)"),
        _ => Err(QueryError::Unsupported),
    }
}

fn insert_rows(
    session: &mut Session,
    table: &CreateTable<'_>,
    columns: &[SelectColumn],
    rows: &[Vec<Value>],
) -> Result<(), QueryError> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut sql = format!("INSERT INTO `{}` (", String::from_utf8_lossy(table.target.name));
    for (index, column) in columns.iter().enumerate() {
        if index != 0 { sql.push_str(", "); }
        sql.push('`');
        sql.push_str(&String::from_utf8_lossy(&column.name));
        sql.push('`');
    }
    sql.push_str(") VALUES ");
    for (index, row) in rows.iter().enumerate() {
        if index != 0 { sql.push_str(", "); }
        sql.push('(');
        for (column, value) in row.iter().enumerate() {
            if column != 0 { sql.push_str(", "); }
            match value {
                Value::Null => sql.push_str("NULL"),
                Value::Signed(value) => sql.push_str(&value.to_string()),
                Value::Unsigned(value) => sql.push_str(&value.to_string()),
                Value::Text(value, _) => {
                    sql.push('\'');
                    sql.push_str(&String::from_utf8_lossy(value).replace('\'', "''"));
                    sql.push('\'');
                }
                _ => return Err(QueryError::Unsupported),
            }
        }
        sql.push(')');
    }
    let parsed = parse(sql.as_bytes(), session.compile_settings())?;
    let Statement::Write(write) = parsed.classify::<QueryError>().map_err(QueryError::plan)? else {
        return Err(QueryError::InvalidRow);
    };
    let database = session.database.clone();
    session.write(database.as_bytes(), write, None)?;
    Ok(())
}
