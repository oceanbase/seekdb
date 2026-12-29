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

//! PARTITION OF supplies options for existing parent columns, without
//! declaring their types again. Bind defaults using the inherited type.
use crate::host::Execution;
use catalog::{Resolver, TableName};
use parser::Node;
use sql_error::{Diagnostic, SqlState};
use catalog_types::{change::NotNullName, native_table::VersionedColumns};
use parser::NodeKind;

pub(super) fn bind<'a>(
    runtime: &'a impl Execution,
    resolver: Resolver<'a, 'a>,
    target: TableName<'a>,
    schema: &mut VersionedColumns,
    parent: &VersionedColumns,
    options: &'a [Node],
) -> error::Result<crate::PartitionOptions<'a>> {
    let mut result = crate::PartitionOptions::default();
    let mut generated = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for element in options {
        // Bind the foreign key after the new partition and its indexes exist.
        if element.foreign_key().is_some() {
            continue;
        }
        if let Some(check) = element.check_constraint() {
            result.checks.push(crate::table::checks::prepare_check(runtime, target, resolver, check)?);
            continue;
        }
        let attrs = element.partition_column_options().ok_or_else(sql_error::syntax)?;
        let name = element.as_text();
        let label = std::str::from_utf8(name).map_err(|_| sql_error::syntax())?;
        if !seen.insert(name) {
            return Err(Diagnostic::error(
                SqlState::DUPLICATE_COLUMN,
                format!(r#"column "{label}" specified more than once"#),
            )
            .into());
        }
        let column = schema
            .columns
            .iter_mut()
            .map(|c| &mut c.definition)
            .find(|c| c.visible && c.name == name)
            .ok_or_else(|| {
                Diagnostic::error(SqlState::UNDEFINED_COLUMN, format!(r#"column "{label}" does not exist"#))
            })?;
        let inherited = parent
            .columns
            .iter()
            .find(|c| c.lifetime.contains(parent.generation) && c.definition.name == name)
            .ok_or(catalog::Error::InvalidCatalog)?
            .definition
            .generated;
        let mut default = None;
        let mut required = None;
        // PARTITION OF inherits the parent's type and collation. Only
        // check the syntax of a local COLLATE option, as PostgreSQL does.
        crate::types::column_collation(attrs)?;
        for attr in attrs {
            if let Some(check) = attr.check_constraint() {
                result.checks.push(crate::table::checks::prepare_check(runtime, target, resolver, check)?);
                continue;
            }
            match attr.kind() {
                NodeKind::Collation => (),
                NodeKind::GeneratedColumn => {
                    let (kind, value) = attr.partition_generation().ok_or_else(sql_error::syntax)?;
                    crate::table::inheritance::check_generation(
                        label,
                        inherited,
                        column.storage.virtual_only,
                        kind,
                        None,
                    )?;
                    generated.push((name, value));
                }
                NodeKind::ColumnPrimaryKey => {
                    if result.indexes.iter().any(|key| key.primary) {
                        return Err(catalog::Error::PartitionPrimaryConflict(target.table.into()).into());
                    }
                    column.nullable = false;
                    let explicit = (!attr.as_text().is_empty()).then(|| attr.as_text());
                    result.indexes.push(crate::table::definition::primary(
                        target.table.as_bytes(),
                        vec![name.to_vec()],
                        Vec::new(),
                        explicit,
                    )?);
                }
                NodeKind::UniqueKey => {
                    let explicit = (!attr.as_text().is_empty()).then(|| attr.as_text());
                    result.indexes.push(crate::table::definition::unique(
                        target.table.as_bytes(),
                        vec![name.to_vec()],
                        Vec::new(),
                        explicit,
                        attr.unique_nulls_not_distinct(),
                    )?);
                }
                NodeKind::ColumnDefault if default.is_none() => default = Some(attr),
                NodeKind::ColumnDefault => {
                    return Err(Diagnostic::error(
                        SqlState::SYNTAX_ERROR,
                        format!(
                            r#"multiple default values specified for column "{label}" of table "{}""#,
                            target.table
                        ),
                    )
                    .into())
                }
                NodeKind::NotNull if required.is_none() => {
                    required = Some(true);
                    column.nullable = false;
                    result.not_null.push(NotNullName {
                        validated: true,
                        no_inherit: attr.not_null_no_inherit(),
                        column: name.to_vec(),
                        constraint: std::str::from_utf8(attr.as_text()).map_err(|_| sql_error::syntax())?.into(),
                    });
                }
                NodeKind::Nullable if required.is_none() => required = Some(false),
                NodeKind::Nullable | NodeKind::NotNull => return Err(sql_error::syntax()),
                _ => return Err(sql_error::unsupported()),
            }
        }
        if let Some(value) = default {
            crate::table::inheritance::check_generation(
                label,
                inherited,
                column.storage.virtual_only,
                parser::ColumnGeneration::None,
                Some("default"),
            )?;
            let expression = crate::table::defaults::current(runtime, resolver, target.schema, column, Some(value))?;
            column.storage.replace_default_expression(expression);
        }
    }
    result.generated = crate::table::checks::prepare_generation(runtime, target, resolver, generated);
    Ok(result)
}
