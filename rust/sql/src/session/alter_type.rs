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

use super::{QueryError, Reply, Session};
use crate::postgres_ddl;

impl Session {
    pub(super) fn alter_postgres_type(
        &mut self,
        database: &str,
        name: &str,
        actions: &[String],
        cascade: bool,
    ) -> Result<Reply, QueryError> {
        if !self.catalog.types.contains_key(name) {
            return Err(QueryError::semantic("42P01", format!("relation {name:?} does not exist")));
        }
        if !cascade && self.catalog.typed_tables.contains_key(name) {
            return Err(QueryError::semantic(
                "0A000",
                format!("cannot alter type {name:?} because it is the type of a typed table"),
            ).hinted("Use ALTER ... CASCADE to alter the typed tables too."));
        }
        for action in actions {
            self.alter_postgres_type_action(database, name, action, cascade)?;
        }
        Ok(Reply::Command("ALTER TYPE", None))
    }

    fn alter_postgres_type_action(
        &mut self,
        database: &str,
        name: &str,
        action: &str,
        cascade: bool,
    ) -> Result<(), QueryError> {
        let definition = self.catalog.types.get(name).cloned().ok_or(QueryError::UnknownTable)?;
        if let Some(attribute) = action.strip_prefix("add attribute ") {
            let column = attribute.split_whitespace().next().ok_or(QueryError::Syntax)?;
            if postgres_ddl::column_index(&definition, column).is_some() {
                return Err(QueryError::semantic(
                    "42701", format!("column {column:?} of relation {name:?} already exists"),
                ));
            }
            let revised = postgres_ddl::add_column(&definition, attribute, false).ok_or(QueryError::Syntax)?;
            self.catalog.types.insert(name.to_owned(), revised);
            self.rewrite_composite_references(database, name, None)?;
            if cascade {
                if let Some(table) = self.catalog.typed_tables.get(name).cloned() {
                    self.add_postgres_column(database, &table, attribute, false)?;
                }
            }
            return Ok(());
        }
        if let Some(attribute) = action.strip_prefix("drop attribute ") {
            let (if_exists, column) = attribute.strip_prefix("if exists ").map_or((false, attribute), |rest| (true, rest));
            let column = column.trim();
            let Some(slot) = postgres_ddl::column_index(&definition, column) else {
                if if_exists {
                    self.notices.push(format!("column {column:?} of relation {name:?} does not exist, skipping"));
                    return Ok(());
                }
                return Err(QueryError::semantic(
                    "42703", format!("column {column:?} of relation {name:?} does not exist"),
                ));
            };
            let revised = postgres_ddl::drop_column(&definition, column).flatten().ok_or(QueryError::Syntax)?;
            self.catalog.types.insert(name.to_owned(), revised);
            self.rewrite_composite_references(database, name, Some(slot))?;
            if cascade {
                if let Some(table) = self.catalog.typed_tables.get(name).cloned() {
                    self.drop_postgres_column(database, &table, column, if_exists)?;
                }
            }
            return Ok(());
        }
        if let Some(attribute) = action.strip_prefix("rename attribute ") {
            let (column, replacement) = attribute.split_once(" to ").ok_or(QueryError::Syntax)?;
            let revised = postgres_ddl::rename_column(&definition, column.trim(), replacement.trim()).flatten()
                .ok_or_else(|| QueryError::semantic("42703", format!("column {column:?} does not exist")))?;
            self.catalog.types.insert(name.to_owned(), revised);
            if cascade {
                if let Some(table) = self.catalog.typed_tables.get(name).cloned() {
                    self.rename_postgres_column(database, &table, column.trim(), replacement.trim(), false)?;
                }
            }
            return Ok(());
        }
        if let Some(attribute) = action.strip_prefix("alter attribute ") {
            let attribute = attribute.strip_prefix("set data ").unwrap_or(attribute);
            let (column, data_type) = attribute.split_once(" type ").ok_or(QueryError::Syntax)?;
            let column = column.trim();
            let data_type = data_type.trim();
            let revised = postgres_ddl::alter_column_type(&definition, column, data_type, false).flatten()
                .ok_or_else(|| QueryError::semantic("42703", format!("column {column:?} does not exist")))?;
            self.catalog.types.insert(name.to_owned(), revised);
            if cascade {
                if let Some(table) = self.catalog.typed_tables.get(name).cloned() {
                    self.alter_postgres_column_type(database, &table, column, data_type, false)?;
                }
            }
            return Ok(());
        }
        Err(QueryError::Unsupported)
    }
}
