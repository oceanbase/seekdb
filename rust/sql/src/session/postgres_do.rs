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

use std::collections::HashMap;

use row_data::Value;

use super::{QueryError, Session};
use crate::postgres_ddl;

#[derive(Clone)]
struct Origin {
    sql: String,
    record: bool,
    filter: Option<(String, String)>,
}

impl Origin {
    fn new(sql: String, record: bool) -> Self {
        let lower = sql.to_ascii_lowercase();
        if let Some(where_clause) = lower.rfind(" where ") {
            let filter = &sql[where_clause + 7..];
            if let Some((column, expected)) = filter.split_once('=') {
                return Self {
                    sql: sql[..where_clause].to_owned(),
                    record,
                    filter: Some((column.trim().to_owned(), expected.trim().trim_matches('\'').to_owned())),
                };
            }
        }
        Self { sql, record, filter: None }
    }
}

impl Session {
    pub(super) fn execute_postgres_do(&mut self, source: &str, failed_transaction: bool) -> Result<(), QueryError> {
        let lower = source.to_ascii_lowercase();
        let begin = lower.find("begin").map(|offset| offset + 5).ok_or(QueryError::Syntax)?;
        let end = lower.rfind("end;").ok_or(QueryError::Syntax)?;
        let mut origins = HashMap::<String, Origin>::new();
        for statement in statements(&source[begin..end]) {
            let statement = strip_comments(statement);
            let statement = statement.trim();
            if statement.is_empty() {
                continue;
            }
            let lower = statement.to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("select * into ") {
                let (name, _) = rest.split_once(" from ").ok_or(QueryError::Syntax)?;
                let from = statement.find(" from ").ok_or(QueryError::Syntax)?;
                origins.insert(name.trim().to_owned(), Origin::new(format!("select *{}", &statement[from..]), true));
                continue;
            }
            if lower.starts_with("raise notice ") {
                let notice = self.evaluate_notice(statement, &origins, failed_transaction)?;
                self.notices.push(notice);
                continue;
            }
            if lower.starts_with("alter table ") {
                self.execute_query(statement.as_bytes(), None, failed_transaction, &mut |_, _| Ok(()))?;
                continue;
            }
            if let Some((name, expression)) = statement.split_once(" = ") {
                let name = name.trim();
                if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') {
                    return Err(QueryError::Unsupported);
                }
                if let Some(from) = expression.to_ascii_lowercase().find(" from ") {
                    let projected = expression[..from].trim();
                    let tail = &expression[from..];
                    let from_body = tail[6..].trim_start();
                    let alias = from_body.split_whitespace().nth(1)
                        .filter(|alias| !matches!(*alias, "where" | "order" | "limit"));
                    let record = alias == Some(projected);
                    let projection = if record { "*" } else { projected };
                    origins.insert(name.to_owned(), Origin::new(format!("select {projection}{tail}"), record));
                } else if let Some((parent, field)) = expression.split_once('.') {
                    let origin = origins.get(parent.trim()).ok_or(QueryError::Unsupported)?;
                    let from = origin.sql.to_ascii_lowercase().find(" from ").ok_or(QueryError::Syntax)?;
                    let sql = format!("select {}{}", field.trim(), &origin.sql[from..]);
                    let filter = origin.filter.clone();
                    let mut projected = Origin::new(sql, false);
                    projected.filter = filter;
                    origins.insert(name.to_owned(), projected);
                } else {
                    return Err(QueryError::Unsupported);
                }
                continue;
            }
            return Err(QueryError::Unsupported);
        }
        Ok(())
    }

    fn evaluate_notice(
        &mut self,
        statement: &str,
        origins: &HashMap<String, Origin>,
        failed_transaction: bool,
    ) -> Result<String, QueryError> {
        let rest = statement["raise notice ".len()..].trim_start();
        let end = rest[1..].find('\'').map(|offset| offset + 1).ok_or(QueryError::Syntax)?;
        let mut notice = rest[1..end].replace("''", "'");
        let arguments = rest[end + 1..].trim_start().strip_prefix(',').unwrap_or("").trim();
        for argument in arguments.split(',').map(str::trim).filter(|argument| !argument.is_empty()) {
            let origin = origins.get(argument).ok_or(QueryError::Unsupported)?.clone();
            let mut rows = Vec::new();
            let mut columns = Vec::new();
            let sql = without_table_alias(&origin.sql);
            let sql = if !origin.record {
                if let Some((column, _)) = &origin.filter {
                    let lower = sql.to_ascii_lowercase();
                    let from = lower.find(" from ").ok_or(QueryError::Syntax)?;
                    format!("{}, {}{}", &sql[..from], column, &sql[from..])
                } else {
                    sql
                }
            } else {
                sql
            };
            let sql = postgres_ddl::quote_native_identifiers(&sql, &["key"]);
            let result = self.execute_query(sql.as_bytes(), None, failed_transaction, &mut |fields, batch| {
                columns = fields.to_vec();
                rows.extend(batch);
                Ok(())
            });
            if let Err(error) = result {
                return Err(error);
            }
            let row = origin.filter.as_ref().and_then(|(column, expected)| {
                let slot = columns.iter().position(|field| field.name == column.as_bytes())?;
                rows.iter().find(|row| display_value(&row[slot]).ok().flatten().as_deref() == Some(expected.as_str()))
            }).or_else(|| rows.first()).ok_or(QueryError::InvalidRow)?;
            let value = if origin.record {
                let fields = row.iter().map(display_value).collect::<Result<Vec<_>, _>>()?;
                postgres_ddl::format_composite(&fields)
            } else {
                display_value(&row[0])?.unwrap_or_default()
            };
            notice = notice.replacen('%', &value, 1);
        }
        Ok(notice)
    }
}

fn display_value(value: &Value) -> Result<Option<String>, QueryError> {
    match value {
        Value::Null => Ok(None),
        Value::Signed(value) => Ok(Some(value.to_string())),
        Value::Unsigned(value) => Ok(Some(value.to_string())),
        Value::Float32(value) => Ok(Some(value.to_string())),
        Value::Float64(value) => Ok(Some(value.to_string())),
        Value::Decimal(value) => Ok(Some(value.to_sql_text())),
        Value::Text(bytes, _) => Ok(Some(std::str::from_utf8(bytes).map_err(|_| QueryError::InvalidRow)?.to_owned())),
        _ => Err(QueryError::Unsupported),
    }
}

fn statements(source: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut depth = 0usize;
    let mut previous = '\0';
    for (index, character) in source.char_indices() {
        if character == '\'' && previous != '\\' {
            quoted = !quoted;
        }
        if !quoted {
            match character {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                ';' if depth == 0 => {
                    result.push(&source[start..index]);
                    start = index + 1;
                }
                _ => {}
            }
        }
        previous = character;
    }
    result.push(&source[start..]);
    result
}

fn strip_comments(source: &str) -> String {
    source.lines().filter(|line| !line.trim_start().starts_with("--")).collect::<Vec<_>>().join("\n")
}

fn without_table_alias(source: &str) -> String {
    let lower = source.to_ascii_lowercase();
    let Some(from) = lower.find(" from ") else { return source.to_owned() };
    let tail = &source[from + 6..];
    let mut parts = tail.splitn(3, char::is_whitespace);
    let relation = parts.next().unwrap_or_default();
    let alias = parts.next().unwrap_or_default();
    let rest = parts.next().unwrap_or_default();
    if alias.is_empty() || matches!(alias.to_ascii_lowercase().as_str(), "where" | "order" | "limit") {
        return source.to_owned();
    }
    format!("{} from {} {}", &source[..from], relation, rest)
}
