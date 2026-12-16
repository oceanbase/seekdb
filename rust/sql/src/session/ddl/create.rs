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

use super::{relation_exists, Ddl, Notices, Session, TxFailure};
use crate::ddl::{CreateIndex, CreateTable};
use catalog_types::native_table::VersionedColumns;
use row_store::RowCodec;

impl Session {
    pub(super) fn create_table<'sql>(
        &self,
        ddl: Ddl<'_>,
        tx: &engine::Transaction,
        table: CreateTable<'sql>,
        notices: &mut Notices,
        references: Option<&mut Vec<crate::ddl::definition::ForeignKey<'sql>>>,
    ) -> error::Result<()> {
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot)
            .with_search_path(self.search_path());
        let name = resolver.creation_target(crate::rows::table_name(table.target)?)?;
        // Only the creation namespace matters. Concurrent creators arbitrate
        // through unique catalog keys.
        if table.if_not_exists && resolver.relation(name)?.is_some() {
            return relation_exists(name.table, true, notices);
        }
        let mut parents = catalog::Parents::default();
        if !table.inherits.is_empty() {
            use sql_error::{Diagnostic, SqlState};
            if table.partition.is_some() {
                return Err(Diagnostic::error(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    "cannot create partitioned table as inheritance child",
                ).into());
            }
            for &parent in &table.inherits {
                let parent = crate::rows::table_name(parent)?;
                let relation = resolver.relation(parent)?.ok_or_else(|| Diagnostic::error(
                    SqlState::UNDEFINED_TABLE, format!(r#"relation "{}" does not exist"#, parent.table),
                ))?;
                if relation.is_partitioned_table() {
                    return Err(Diagnostic::error(
                        SqlState::WRONG_OBJECT_TYPE,
                        format!(r#"cannot inherit from partitioned table "{}""#, parent.table),
                    ).into());
                }
                ddl.inherit_from(&mut parents,relation.name())?;
            }
            for name in &parents.merged_columns {
                notices.push((SqlState::SUCCESSFUL_COMPLETION,
                    format!(r#"merging multiple inherited definitions of column "{name}""#)));
            }
            for (position, col) in table.elements.iter().filter_map(parser::Node::as_column_definition).enumerate() {
                if let [name] = parser::name_parts(col.name) {
                    let column = name.as_text();
                    if let Some((index, parent)) = parents.columns.iter().enumerate().find(|(_, c)| c.name == column) {
                        let name = std::str::from_utf8(column)?;
                        if position == index {
                            notices.push((SqlState::SUCCESSFUL_COMPLETION,
                                format!(r#"merging column "{name}" with inherited definition"#)));
                        } else {
                            notices.detail(format!(r#"moving and merging column "{name}" with inherited definition"#),
                                "User-specified column moved to the position of the inherited column.".into());
                        }
                        super::column_changes::check_merge(resolver, parent, col.data_type, col.attributes)?;
                        let generated = parents.copies.iter().any(|copy| {
                            copy.generated.iter().any(|(n, _)| n == column)
                        });
                        super::column_changes::check_generation(name, generated, parent.storage.virtual_only, &col)?;
                        if col.generation != parser::ColumnGeneration::None {
                            // A local generation expression replaces all inherited expressions.
                            for copy in &mut parents.copies {
                                copy.generated.retain(|(n, _)| n != column);
                            }
                        }
                    }
                    parents.local.insert(column.to_vec());
                }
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
                sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_TABLE, format!(r#"relation "{name}" does not exist"#))
                    .at_offset(clause.source.schema.unwrap_or(clause.source.table).span().start)
            })?;
            copies.push(ddl.copy_definition(source.name(), catalog::LikeOptions {
                defaults: clause.defaults,
                constraints: clause.constraints,
                indexes: clause.indexes,
                identity: clause.identity,
                generated: clause.generated,
                comments: clause.comments,
                statistics: clause.statistics,
            })?);
        }
        let mut columns = crate::ddl::definition::TableElements::bind_expanded(
            table.target.name, table.elements, std::mem::take(&mut parents.columns), copies.iter_mut().map(|c| std::mem::take(&mut c.columns)),
        )?;
        let mut merged = Vec::new();
        for check in &columns.checks {
            if let Some(raw) = check.name {
                let key = std::str::from_utf8(raw)?;
                if parents.merge_local_check(key) {
                    merged.push(key.to_owned());
                }
            }
        }
        columns.not_null.append(&mut parents.required);
        for copy in &mut copies {
            columns.not_null.append(&mut copy.not_null);
        }
        for col in &columns.columns {
            crate::ddl::check_column_name(&col.name)?;
            if col.key_position != 0 && col.storage.virtual_only {
                return Err(catalog::Error::VirtualPrimary.into());
            }
        }
        table.resolve_types(resolver, &mut columns.columns, self.compile_settings().binding(name.schema.as_bytes(), false))?;
        if table.partition.is_some() {
            if let Some(key) = columns.columns.iter_mut().find(|c| c.key_position != 0) {
                key.key_position = 0;
                columns.indexes.push(crate::ddl::definition::primary(
                    table.target.name, vec![key.name.clone()], Vec::new(), columns.primary_name.take().as_deref().map(str::as_bytes),
                ));
            }
        }
        if columns.columns.iter().all(|c| c.key_position == 0) {
            columns
                .columns
                .insert(0, catalog_types::native_table::row_id());
        }
        RowCodec::validate_layout(&columns.columns)?;
        let mut schema = VersionedColumns::initial(columns.columns);
        let partition = self.prepare_partition_key(tx, name, table.unlogged, table.partition)?;
        let create = || {
            let mut owners = Vec::new();
            if !columns.serials.is_empty() {
                let attributes = schema.columns.iter_mut().filter(|c| c.definition.visible);
                for (slot, attribute) in attributes.enumerate() {
                    if columns.serials.binary_search(&slot).is_ok() {
                        let (sequence, _) = self.serial_column(
                            &ddl, name, table.unlogged, &mut attribute.definition, None,
                        )?;
                        owners.push((sequence, (slot + 1) as i64));
                    }
                }
            }
            let definition = catalog::TableDefinition {
                options: &table.storage,
                unlogged: table.unlogged,
                schema: &schema,
                primary_name: columns.primary_name.as_deref(),
                indexes: &columns.indexes,
                not_null: &columns.not_null,
            };
            let mut expressions = self.table_expressions(
                name, resolver, columns.generated, columns.checks,
            )?;
            for copy in parents.copies.iter().chain(&copies) {
                ddl.copy_expressions(copy,&mut expressions);
            }
            ddl.define_table(::ddl::CreateTable {
                name,
                definition,
                partition,
                expressions,
            })?;
            for copy in &copies {
                ddl.finish_copy(name, copy).map_err(|err| {
                    if matches!(err.downcast_ref(), Some(catalog::Error::MultiplePrimaryKeys)) {
                        return sql_error::Diagnostic::error(
                            sql_error::SqlState::INVALID_TABLE_DEFINITION,
                            format!(r#"multiple primary keys for table "{}" are not allowed"#, name.table),
                        ).into();
                    }
                    err
                })?;
            }
            if !parents.copies.is_empty() {
                ddl.link_parents(name,&parents)?;
            }
            ddl.own_sequences(name, &owners)?;
            for node in columns.exclusions {
                let mut index = crate::ddl::definition::exclusion(table.target.name, node)?
                    .ok_or_else(sql_error::unsupported)?;
                index.schema = Some(name.schema.as_bytes());
                self.create_index(&ddl, index, ::ddl::IndexKind::Exclusion, notices)?;
            }
            if let Some(references) = references {
                references.extend(columns.foreign_keys);
                Ok(())
            } else {
                self.add_foreign_keys(&ddl, name, columns.foreign_keys)
            }
        };
        match self.instance.engine().with_savepoint(tx, create) {
            Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::TableExists)) => {
                relation_exists(name.table, table.if_not_exists, notices)
            }
            Ok(()) => {
                super::merged_constraints(notices, merged);
                Ok(())
            }
            other => other,
        }
    }

    pub(super) fn serial_column<'a>(
        &self,
        ddl: &Ddl<'_>,
        name: catalog::TableName<'_>,
        unlogged: bool,
        column: &mut catalog_types::column_history::ColumnDefinition,
        addition: Option<scalar::EvalContext<'a>>,
    ) -> error::Result<(catalog::Oid, Option<row_store::RowTransform<'a>>)> {
        let options = binding::ddl::bind_sequence(std::iter::empty(), column.data_type)
            .map_err(crate::ddl::column_error)?;
        let ty = column.sql_type.clone().ok_or_else(sql_error::unsupported)?;
        let column_name = std::str::from_utf8(&column.name).map_err(|_| sql_error::syntax())?;
        let sequence = ddl.create_serial_sequence(name, column_name, ty.oid(), options, unlogged)?;
        // Bind the default against the sequence just staged in this transaction.
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot);
        let transform = crate::ddl::defaults::serial(resolver, column, sequence, addition)?;
        Ok((sequence, transform))
    }

    pub(super) fn create_index(
        &self,
        ddl: &Ddl<'_>,
        index: CreateIndex<'_>,
        kind: ::ddl::IndexKind,
        notices: &mut Notices,
    ) -> error::Result<()> {
        let access = self.read_access()?;
        let reference = crate::TableReference {
            schema: index.schema,
            name: index.table,
        };
        let table = access.table(reference)?;
        let name = catalog::TableName {
            schema: &table.schema_name,
            table: &table.name,
        };
        let column = |name: &[u8], expression: &parser::Node| {
            table.codec().columns().iter().find(|c| {
                c.name == name && c.visibility == catalog_types::ColumnVisibility::Visible
            }).ok_or_else(|| sql_error::Diagnostic::error(
                sql_error::SqlState::UNDEFINED_COLUMN,
                format!(r#"column "{}" does not exist"#, String::from_utf8_lossy(name)),
            ).at_offset(expression.span().start))
        };
        for key in &index.keys {
            if let Some(class) = &key.class {
                let def = column(key.plain_name.ok_or_else(sql_error::unsupported)?, key.expression)?;
                let ty = def.column_type.sql_type.builtin().ok_or_else(sql_error::unsupported)?;
                super::opclass::check_index_class(access.resolver()?, class, ty)?;
            }
        }
        use parser::IndexMethod;
        let method = match index.method {
            IndexMethod::Default => catalog::IndexAccess::Btree,
            IndexMethod::Hash | IndexMethod::Gin | IndexMethod::Brin => {
                let method = match index.method {
                    IndexMethod::Hash => "hash",
                    IndexMethod::Gin => "gin",
                    _ => "brin",
                };
                if !index.include.is_empty() {
                    return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                        format!(r#"access method "{method}" does not support included columns"#)).into());
                }
                return Err(sql_error::unsupported());
            }
            IndexMethod::Gist | IndexMethod::Spgist | IndexMethod::Rtree => {
                if index.method == IndexMethod::Rtree {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        r#"substituting access method "gist" for obsolete method "rtree""#.into()));
                }
                if index.unique || table.is_partitioned() || index.keys.len() != 1 {
                    return Err(sql_error::unsupported());
                }
                let key = &index.keys[0];
                let def = column(key.plain_name.ok_or_else(sql_error::unsupported)?, key.expression)?;
                if def.column_type.sql_type.builtin() != Some(sql_types::Oid::BOX) {
                    return Err(sql_error::unsupported());
                }
                if index.method == IndexMethod::Spgist { catalog::IndexAccess::Spgist } else { catalog::IndexAccess::Gist }
            }
        };
        let exclusion = kind == ::ddl::IndexKind::Exclusion;
        if exclusion && table.is_partitioned() {
            return Err(sql_error::unsupported());
        }
        let generated;
        let index_name = if let Some(explicit) = index.name {
            explicit
        } else {
            let fields = index.keys.iter().map(|key| {
                std::str::from_utf8(key.plain_name.unwrap_or(b"expr"))
            }).chain(index.include.iter().map(|node| std::str::from_utf8(node.as_text())))
                .collect::<Result<Vec<_>, _>>()?;
            generated = ddl.choose_index_name(name, &fields, exclusion)?;
            generated.as_bytes()
        };
        let result = if method == catalog::IndexAccess::Btree && index.include.is_empty() && !index.nulls_not_distinct && !exclusion && !table.is_partitioned() && (index.keys.is_empty()
            || (index.predicate.is_none() && index.keys.len() == 1
                && index.keys[0].plain_name.is_some()
                && table.codec().index_column(&index.column).is_ok()))
        {
            ddl.create_index(name, table.version(), table.codec(), index_name, &index.column, kind)
        } else {
            let mut parts = Vec::new();
            let resolver = access.resolver()?;
            for key in &index.keys {
                if let Some(name) = key.plain_name {
                    let def = column(name, key.expression)?;
                    parts.push(catalog::IndexPart::Column(def.id));
                } else {
                    let expr = self.bind_row_expression(
                        name, resolver, table.metadata(), key.expression, ddl::ExpressionUse::Index,
                    )?;
                    parts.push(catalog::IndexPart::Expression(Box::new(expr)));
                }
            }
            for node in index.include {
                let def = column(node.as_text(), node)?;
                parts.push(catalog::IndexPart::Included(def.id));
            }
            let column = match parts.first() {
                Some(catalog::IndexPart::Column(id)) => *id,
                _ => 0,
            };
            let predicate = index.predicate.map(|node| {
                let expression = self.bind_row_expression(
                    name, resolver, table.metadata(), node, ddl::ExpressionUse::Index,
                )?;
                if expression.sql_type() != Some(sql_types::postgres::Oid::BOOL.sql_type()) {
                    return Err(error::Error::from(sql_error::Diagnostic::error(
                        sql_error::SqlState::DATATYPE_MISMATCH,
                        "argument of WHERE must be type boolean",
                    )));
                }
                Ok(Box::new(expression))
            }).transpose()?;
            if table.is_partitioned() {
                ddl.create_index_tree(name, table.version(), index_name, index.unique, index.nulls_not_distinct, parts, predicate)
            } else {
                let target = row_store::IndexTarget {
                    predicate: catalog::compile_index_predicate(
                        predicate.as_deref(), Some(crate::compile_row_expression), table.codec(),
                    )?,
                    tablet: table.leaf()?.base.tablet,
                    column,
                    unique: index.unique,
                    nulls_not_distinct: index.nulls_not_distinct,
                    encoding: row_store::IndexEncoding::Tuple,
                    parts: catalog::compile_parts(
                        &parts,
                        Some(crate::compile_row_expression),
                        table.codec(),
                    )?,
                };
                ddl.create_projected_index(
                    name,
                    table.version(),
                    index_name,
                    kind,
                    method,
                    parts,
                    predicate,
                    &target,
                    table.codec(),
                )
            }
        };
        if index.unique
            && matches!(
                result.as_ref().err().and_then(engine::transaction_failure),
                Some(TxFailure::DuplicateKey { .. })
            )
        {
            if exclusion {
                let constraint = String::from_utf8_lossy(index_name);
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::EXCLUSION_VIOLATION,
                    format!(r#"could not create exclusion constraint "{constraint}""#)).into());
            }
            return Err(crate::diagnostic::duplicate_index(&table, index_name));
        }
        match result {
            Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::IndexExists)) => {
                relation_exists(&String::from_utf8_lossy(index_name), index.if_not_exists, notices)
            }
            other => other.map(|_| ()),
        }
    }
}
