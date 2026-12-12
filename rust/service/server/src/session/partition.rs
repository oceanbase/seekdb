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

use super::{checks, parse, table_name, DdlStatement, QueryError, Session, Statement, TableReference};
use catalog_metadata::column_history::ColumnKind;
use parser::{CreatePartitionSyntax, PartitionBoundSyntax, PartitionKind};

pub(super) fn validate_parent(table: &sql_engine::CreateTable<'_>) -> Result<(), QueryError> {
    if table.inheritance.is_some() {
        return Err(QueryError::semantic(
            "0A000",
            "cannot create partitioned table as inheritance child",
        ));
    }
    if table.has_non_inherited_check() {
        return Err(QueryError::semantic(
            "0A000",
            format!(
                "cannot add NO INHERIT constraint to partitioned table {:?}",
                String::from_utf8_lossy(table.target.name)
            ),
        ));
    }
    if let Ok(elements) = table.bind_elements_for_storage::<QueryError>(true) {
        if let Some(key) = elements.partition {
            if matches!(
                elements.columns[key.slot].data_type,
                ColumnKind::Domain(sql_types::DomainType::Point)
            ) {
                return Err(QueryError::semantic("0A000","data type point has no default operator class for access method \"btree\"")
                    .hinted("You must specify a btree operator class or define a default btree operator class for the data type."));
            }
        }
    }
    Ok(())
}

impl Session {
    pub(super) fn create_partition(
        &mut self,
        child: CreatePartitionSyntax<'_>,
        source: &[u8],
    ) -> Result<bool, QueryError> {
        if child.subpartition.is_some() || child.overrides().next().is_some() {
            return Ok(false);
        }
        let reference = TableReference {
            database: child.parent.database.map(parser::Node::as_text),
            name: child.parent.table.as_text(),
        };
        let selected = self.database.clone();
        let name = table_name(selected.as_bytes(), reference)?;
        let access = self.read_access(name.database.as_bytes())?;
        let parent = self
            .instance
            .find_table(&access.snapshot, name)
            .map_err(QueryError::storage)?
            .ok_or_else(|| {
                QueryError::semantic("42P01", format!("relation {:?} does not exist", name.table))
            })?;
        let parsed = parse(&parent.definition, self.compile_settings())?;
        let Statement::Ddl {
            command: DdlStatement::CreateTable(schema),
            ..
        } = parsed.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::InvalidRow);
        };
        if parent
            .postgres_definition
            .as_ref()
            .is_some_and(|sql| sql.trim_ascii() != parent.definition.trim_ascii())
        {
            return Ok(false);
        }
        let Some(key) = schema.partition_key() else {
            return Err(QueryError::semantic(
                "0A000",
                format!("{:?} is not partitioned", name.table),
            ));
        };
        if schema.temporary {
            return Err(QueryError::semantic(
                "0A000",
                format!(
                    "cannot create a permanent relation as partition of temporary relation {:?}",
                    name.table
                ),
            ));
        }
        match (key.kind, child.bound) {
            (PartitionKind::Range, PartitionBoundSyntax::Range(..) | PartitionBoundSyntax::Default)
            | (PartitionKind::List, PartitionBoundSyntax::List(_) | PartitionBoundSyntax::Default) => {}
            _ => return Ok(false),
        }
        let slot = schema
            .bind_elements_for_storage::<QueryError>(true)
            .map_err(QueryError::plan)?
            .partition
            .ok_or(QueryError::InvalidRow)?
            .slot;
        access
            .table(reference)?
            .validate_partition(&access, slot, &child)?;
        if let Some(default) = self.catalog.default_partitions.get(name.table) {
            access.table(TableReference { database: None, name: default.as_bytes() })?
                .validate_default(&access, default, slot, child.bound)?;
        }
        // A partition inherits column declarations, including their original
        // type parameters and defaults. Use AST spans so quoted commas survive.
        let mut definition = b"CREATE TABLE \"".to_vec();
        for &byte in child.name.table.as_text() {
            if byte == b'"' {
                definition.push(byte);
            }
            definition.push(byte);
        }
        definition.extend_from_slice(b"\" (");
        for (i, span) in schema.column_spans().enumerate() {
            if i != 0 {
                definition.push(b',');
            }
            definition.extend_from_slice(
                parent
                    .definition
                    .get(span.start..span.end)
                    .ok_or(QueryError::InvalidRow)?,
            );
        }
        definition.push(b')');
        let definition = checks::partition_checks(definition, source, &parent.definition, &mut self.notices)?;
        let parsed = parse(&definition, self.compile_settings())?;
        let Statement::Ddl {
            command: DdlStatement::CreateTable(schema),
            ..
        } = parsed.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::InvalidRow);
        };
        self.publish_table(schema, &definition, source)?;
        Ok(true)
    }
}
