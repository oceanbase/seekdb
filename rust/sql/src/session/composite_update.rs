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

use row_data::Value;

use super::{QueryError, Reply, Session};
use crate::postgres_ddl;

enum Operation {
    Replace(String),
    Negate(usize),
    Append(usize, String),
}

struct Assignment {
    slot: usize,
    field: usize,
    operation: Operation,
}

impl Session {
    pub(super) fn update_postgres_composite(&mut self, database: &str, source: &str) -> Result<Reply, QueryError> {
        let lower = source.to_ascii_lowercase();
        let rest = lower.strip_prefix("update ").ok_or(QueryError::Syntax)?;
        let (relation, rest) = rest.split_once(" set ").ok_or(QueryError::Syntax)?;
        let relation = relation.trim();
        let (assignments, filter) = rest.split_once(" where ").map_or((rest, None), |parts| (parts.0, Some(parts.1)));
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        let catalog = self.instance.find_table(&snapshot, native_catalog::TableName { database, table: relation })
            .map_err(QueryError::catalog)?.ok_or(QueryError::UnknownTable)?;
        let postgres = catalog.postgres_definition.as_deref().unwrap_or(&catalog.definition);
        let columns = postgres_ddl::table_column_types(postgres).ok_or(QueryError::Syntax)?;
        let filter = filter.map(|filter| {
            let (column, expected) = filter.split_once('=').ok_or(QueryError::Syntax)?;
            let slot = columns.iter().position(|(name, _)| name == column.trim()).ok_or(QueryError::Syntax)?;
            Ok::<_, QueryError>((slot, expected.trim().trim_matches('\'').to_owned()))
        }).transpose()?;
        let mut parsed = Vec::new();
        for assignment in assignments.split(',') {
            let (target, expression) = assignment.split_once('=').ok_or(QueryError::Syntax)?;
            let (column, field) = target.trim().split_once('.').ok_or(QueryError::Syntax)?;
            let (slot, data_type) = columns.iter().enumerate().find(|(_, (name, _))| name == column)
                .map(|(slot, (_, data_type))| (slot, data_type)).ok_or(QueryError::Syntax)?;
            let data_type = data_type.clone();
            let fields = self.composite_type_fields(&snapshot, database, &data_type)?;
            let field_index = fields.iter().position(|name| name == field).ok_or(QueryError::Syntax)?;
            let expression = expression.trim();
            let operation = if let Some(inner) = expression.strip_prefix('-') {
                if inner.starts_with('(') {
                    Operation::Negate(field_index)
                } else {
                    Operation::Replace(expression.to_owned())
                }
            } else if expression.starts_with('(') && expression.contains("||") {
                let suffix = expression.split("||").nth(1).ok_or(QueryError::Syntax)?.trim().trim_matches('\'');
                Operation::Append(field_index, suffix.to_owned())
            } else {
                Operation::Replace(expression.trim_matches('\'').to_owned())
            };
            parsed.push(Assignment { slot, field: field_index, operation });
        }
        let definition = catalog.definition.clone();
        let postgres = postgres.to_vec();
        drop(snapshot);
        let mut updated = 0u64;
        self.revise_postgres_columns(database, relation, false, definition, postgres, None, |mut values, _| {
            if filter.as_ref().is_some_and(|(slot, expected)| value_text(values.get(*slot)).as_deref() != Some(expected.as_str())) {
                return Ok(values);
            }
            for assignment in &parsed {
                let Value::Text(bytes, text_type) = &values[assignment.slot] else { continue };
                let text = std::str::from_utf8(bytes).map_err(|_| QueryError::InvalidRow)?;
                let Some(mut fields) = postgres_ddl::parse_composite(text) else { continue };
                if matches!(&assignment.operation, Operation::Append(field, _)
                    if fields.get(*field).is_none_or(Option::is_none))
                {
                    continue;
                }
                let operation = match &assignment.operation {
                    Operation::Replace(value) => value.clone(),
                    Operation::Negate(field) => {
                        let current = fields.get(*field).and_then(|value| value.as_deref()).unwrap_or("0");
                        current.parse::<i64>().map(|value| (-value).to_string())
                            .or_else(|_| current.parse::<f64>().map(|value| (-value).to_string()))
                            .map_err(|_| QueryError::InvalidRow)?
                    }
                    Operation::Append(field, suffix) => {
                        format!("{}{}", fields.get(*field).and_then(|value| value.as_deref()).unwrap_or_default(), suffix)
                    }
                };
                if assignment.field >= fields.len() {
                    fields.resize(assignment.field + 1, None);
                }
                fields[assignment.field] = Some(operation);
                values[assignment.slot] = Value::Text(
                    postgres_ddl::format_composite(&fields).into_bytes().into(),
                    *text_type,
                );
            }
            updated += 1;
            Ok(values)
        })?;
        Ok(Reply::Command("UPDATE", Some(updated)))
    }

    fn composite_type_fields(
        &self,
        snapshot: &engine::Snapshot,
        database: &str,
        data_type: &str,
    ) -> Result<Vec<String>, QueryError> {
        if let Some(table) = self.instance.find_table(snapshot, native_catalog::TableName { database, table: data_type })
            .map_err(QueryError::catalog)?
        {
            let source = table.postgres_definition.as_deref().unwrap_or(&table.definition);
            return Ok(postgres_ddl::table_column_types(source).unwrap_or_default().into_iter().map(|(name, _)| name).collect());
        }
        self.catalog.types.get(data_type).map(|source| {
            postgres_ddl::table_column_types(source).unwrap_or_default().into_iter().map(|(name, _)| name).collect()
        }).ok_or(QueryError::UnknownTable)
    }
}

fn value_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Text(bytes, _) => std::str::from_utf8(bytes).ok().map(str::to_owned),
        Value::Signed(value) => Some(value.to_string()),
        Value::Unsigned(value) => Some(value.to_string()),
        _ => None,
    }
}
