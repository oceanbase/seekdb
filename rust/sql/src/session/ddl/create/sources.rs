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

//! Expand LIKE in declaration order before binding inherited and local columns.

use super::super::column_changes::{check_bound_merge, check_generation, check_merge};
use super::{CreateTable, Ddl, Notices};
use catalog::{Parents, Resolver, TableCopy};
use catalog_types::column_history::ColumnDefinition;
use parser::{ColumnGeneration, NodeKind};
use sql_error::{Diagnostic, SqlState};

pub(super) fn expand(
    ddl: &Ddl<'_>,
    resolver: Resolver<'_, '_>,
    table: &CreateTable<'_>,
    notices: &mut Notices,
) -> error::Result<(Parents, Vec<TableCopy>)> {
    let mut parents = catalog::Parents::default();
    if !table.inherits.is_empty() {
        if table.partition.is_some() {
            return Err(Diagnostic::error(
                SqlState::INVALID_OBJECT_DEFINITION,
                "cannot create partitioned table as inheritance child",
            )
            .into());
        }
        for &parent in &table.inherits {
            let parent = crate::rows::table_name(parent)?;
            let relation = resolver.relation(parent)?.ok_or_else(|| {
                Diagnostic::error(
                    SqlState::UNDEFINED_TABLE,
                    format!(r#"relation "{}" does not exist"#, parent.table),
                )
            })?;
            if relation.is_partitioned_table() {
                return Err(Diagnostic::error(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!(
                        r#"cannot inherit from partitioned table "{}""#,
                        parent.table
                    ),
                )
                .into());
            }
            let source = ddl.inheritance_source(relation.name())?;
            for column in &source.columns {
                if let Some(existing) = parents.columns.iter().find(|c| c.name == column.name) {
                    let name = std::str::from_utf8(&column.name)?;
                    notices.push((
                        SqlState::SUCCESSFUL_COMPLETION,
                        format!(r#"merging multiple inherited definitions of column "{name}""#),
                    ));
                    check_bound_merge(resolver, existing, column, true)?;
                    let generated = |copy: &TableCopy| copy.generated.iter().any(|(n, _)| n == &column.name);
                    if parents.copies.iter().any(generated) != generated(&source)
                        || existing.storage.virtual_only != column.storage.virtual_only {
                        return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                            format!(r#"inherited column "{name}" has a generation conflict"#)).into());
                    }
                }
            }
            parents.add(source)?;
        }
    }
    let mut copies = Vec::new();
    for clause in table.elements.iter().filter_map(parser::Node::like_clause) {
        let source = crate::rows::table_name(crate::TableReference {
            schema: clause.source.schema.map(parser::Node::as_text),
            name: clause.source.table.as_text(),
        })?;
        let source = resolver.relation(source)?.ok_or_else(|| {
            let name = if source.schema.is_empty() {
                source.table.to_owned()
            } else {
                format!("{}.{}", source.schema, source.table)
            };
            sql_error::Diagnostic::error(
                sql_error::SqlState::UNDEFINED_TABLE,
                format!(r#"relation "{name}" does not exist"#),
            )
            .at_offset(
                clause
                    .source
                    .schema
                    .unwrap_or(clause.source.table)
                    .span()
                    .start,
            )
        })?;
        if source.is_index() || source.is_sequence() {
            let kind = if source.is_index() {
                "indexes"
            } else {
                "sequences"
            };
            let mut report = sql_error::Diagnostic::error(
                sql_error::SqlState::WRONG_OBJECT_TYPE,
                format!(
                    r#"relation "{}" is invalid in LIKE clause"#,
                    source.name().table
                ),
            );
            report.detail = Some(format!("This operation is not supported for {kind}."));
            return Err(report
                .at_offset(
                    clause
                        .source
                        .schema
                        .unwrap_or(clause.source.table)
                        .span()
                        .start,
                )
                .into());
        }
        let mut copy = ddl.copy_definition(
            source.name(),
            catalog::LikeOptions {
                defaults: clause.defaults,
                constraints: clause.constraints,
                indexes: clause.indexes && table.foreign_server.is_none(),
                identity: clause.identity && table.foreign_server.is_none(),
                generated: clause.generated,
                comments: clause.comments,
                statistics: clause.statistics,
                storage: clause.storage && table.foreign_server.is_none(),
                compression: clause.compression && table.foreign_server.is_none(),
            },
        )?;
        copy.checks.sort_by(|a, b| a.name.cmp(&b.name));
        copies.push(copy);
    }
    if !parents.copies.is_empty() {
        merge_locals(resolver, table, &mut parents, &copies, notices)?;
        if let Some(column) = parents.columns.iter().find(|c| parents.conflicting_defaults.contains(&c.name)) {
            let name = std::str::from_utf8(&column.name)?;
            let mut report = Diagnostic::error(SqlState::INVALID_COLUMN_DEFINITION,
                format!(r#"column "{name}" inherits conflicting default values"#));
            report.hint = Some("To resolve the conflict, specify a default explicitly.".into());
            return Err(report.into());
        }
    }
    Ok((parents, copies))
}

enum LocalColumn<'a> {
    Explicit(parser::ColumnDefinition<'a>),
    Copied(&'a ColumnDefinition, bool),
}

fn merge_locals(
    resolver: Resolver<'_, '_>,
    table: &CreateTable<'_>,
    parents: &mut Parents,
    copies: &[TableCopy],
    notices: &mut Notices,
) -> error::Result<()> {
    let mut sources = copies.iter();
    let mut columns = Vec::new();
    for node in table.elements {
        if let Some(decl) = node.as_column_definition() {
            let [name] = parser::name_parts(decl.name) else {
                return Err(sql_error::syntax());
            };
            columns.push((name.as_text(), LocalColumn::Explicit(decl)));
        } else if node.like_clause().is_some() {
            let copy = sources.next().ok_or(catalog::Error::InvalidCatalog)?;
            for column in &copy.columns {
                let generated = copy.generated.iter().any(|(name, _)| *name == column.name);
                columns.push((
                    column.name.as_slice(),
                    LocalColumn::Copied(column, generated),
                ));
            }
        }
    }
    for (position, (column, local)) in columns.into_iter().enumerate() {
        if !parents.local.insert(column.to_vec()) {
            return Err(crate::ddl::column_error(
                binding::ddl::ColumnError::DuplicateColumn(column.to_vec()),
            ));
        }
        let Some((index, parent)) = parents
            .columns
            .iter()
            .enumerate()
            .find(|(_, c)| c.name == column)
        else {
            continue;
        };
        let name = std::str::from_utf8(column)?;
        if position == index {
            notices.push((
                SqlState::SUCCESSFUL_COMPLETION,
                format!(r#"merging column "{name}" with inherited definition"#),
            ));
        } else {
            notices.detail(
                format!(r#"moving and merging column "{name}" with inherited definition"#),
                "User-specified column moved to the position of the inherited column.".into(),
            );
        }
        let (generation, conflict) = match local {
            LocalColumn::Explicit(decl) => {
                check_merge(resolver, parent, decl.data_type, decl.attributes)?;
                if !parent.nullable && decl.attributes.iter().any(|a|
                    a.kind() == NodeKind::NotNull && a.not_null_no_inherit()) {
                    let mut error = Diagnostic::error(SqlState::INVALID_TABLE_DEFINITION,
                        format!(r#"cannot define not-null constraint with NO INHERIT on column "{name}""#));
                    error.detail = Some("The column has an inherited not-null constraint.".into());
                    return Err(error.into());
                }
                let conflict = decl.attributes.iter().find_map(|attr| match attr.kind() {
                    NodeKind::ColumnDefault => Some("default"),
                    NodeKind::IdentityColumn => Some("identity"),
                    _ => None,
                });
                (decl.generation, conflict)
            }
            LocalColumn::Copied(def, generated) => {
                check_bound_merge(resolver, parent, def, false)?;
                let generation = match (generated, def.storage.virtual_only) {
                    (false, _) => ColumnGeneration::None,
                    (true, true) => ColumnGeneration::Virtual,
                    (true, false) => ColumnGeneration::Stored,
                };
                let conflict = if def.identity.is_some() {
                    Some("identity")
                } else if def.storage.has_current_default {
                    Some("default")
                } else {
                    None
                };
                (generation, conflict)
            }
        };
        if conflict == Some("default") {
            parents.conflicting_defaults.remove(column);
        }
        let inherited = parents
            .copies
            .iter()
            .any(|copy| copy.generated.iter().any(|(n, _)| n == column));
        check_generation(
            name,
            inherited,
            parent.storage.virtual_only,
            generation,
            conflict,
        )?;
        if generation != ColumnGeneration::None {
            for copy in &mut parents.copies {
                copy.generated.retain(|(n, _)| n != column);
            }
        }
    }
    Ok(())
}
