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

mod sources;

impl Session {
    pub(super) fn create_table<'sql>(
        &self,
        ddl: &Ddl<'_>,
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
        let (mut parents, mut copies) = sources::expand(ddl, resolver, &table, notices)?;
        let mut columns = crate::ddl::definition::TableElements::bind_expanded(
            table.target.name, table.elements, std::mem::take(&mut parents.columns), copies.iter_mut().map(|c| std::mem::take(&mut c.columns)),
        )?;
        let mut merged = Vec::new();
        for check in &columns.checks {
            if let Some(raw) = check.name {
                let key = std::str::from_utf8(raw)?;
                if let Some(inherited) = parents.copies.iter().flat_map(|c| &c.checks).find(|c| c.name == key) {
                    if check.no_inherit || (inherited.enforced && !check.enforced) {
                        return Err(catalog::Error::CheckConflict {
                            name: key.to_owned(),
                            kind: if check.no_inherit { "inherited" } else { "NOT ENFORCED" },
                            table: name.table.into(),
                        }.into());
                    }
                }
                if parents.merge_local_check(key) {
                    merged.push(key.to_owned());
                }
            }
        }
        for copy in &mut copies {
            if table.partition.is_none() {
                if let Some(key) = copy.primary.take() {
                    if columns.indexes.iter().any(|i| i.primary)
                        || columns.columns.iter().any(|c| c.key_position != 0)
                    {
                        return Err(sql_error::Diagnostic::error(
                            sql_error::SqlState::INVALID_TABLE_DEFINITION,
                            format!(r#"multiple primary keys for table "{}" are not allowed"#, name.table),
                        ).into());
                    }
                    columns.indexes.push(key);
                }
            }
            for check in &copy.checks {
                if parents.merge_local_check(&check.name) {
                    merged.push(check.name.clone());
                }
            }
            for mut copied in copy.not_null.drain(..) {
                if let Some(local) = columns.not_null.iter_mut().find(|n| n.column == copied.column) {
                    crate::ddl::definition::merge_not_null_name(&mut copied, std::mem::take(&mut local.constraint))?;
                    *local = copied;
                } else {
                    columns.not_null.push(copied);
                }
            }
        }
        // A local primary key also owns its NOT NULL requirements, even
        // when those columns are already required by an inherited key.
        for column in columns.columns.iter().filter(|c| c.key_position != 0).map(|c| &c.name)
            .chain(columns.indexes.iter().filter(|i| i.primary).flat_map(|i| &i.columns))
        {
            if !columns.not_null.iter().any(|n| &n.column == column) {
                columns.not_null.push(catalog_types::change::NotNullName {
                    column: column.clone(), constraint: String::new(), no_inherit: false, validated: true,
                });
            }
        }
        parents.merge_requirements(&mut columns.not_null);
        for col in &columns.columns {
            crate::ddl::check_column_name(&col.name)?;
            if col.key_position != 0 && col.storage.virtual_only {
                return Err(catalog::Error::VirtualPrimary.into());
            }
        }
        table.resolve_types(resolver, &mut columns, self.compile_settings().binding(name.schema.as_bytes(), false))?;
        // A partitioned parent owns a logical index tree. Each child resolves
        // its physical key when the leaf schema is created.
        if let Some(key) = columns.columns.iter_mut().find(|c| table.partition.is_some() && c.key_position != 0) {
            key.key_position = 0;
            columns.indexes.push(crate::ddl::definition::primary(
                table.target.name, vec![key.name.clone()], Vec::new(), columns.primary_name.take().as_deref().map(str::as_bytes),
            ));
        }
        if table.foreign_server.is_some() && (!columns.serials.is_empty() || !columns.foreign_keys.is_empty()
            || !columns.exclusions.is_empty() || !columns.indexes.is_empty()
            || columns.columns.iter().any(|c| c.key_position != 0 || c.identity.is_some()))
        {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "foreign tables do not support indexes, identity or referential constraints").into());
        }
        if columns.columns.iter().all(|c| c.key_position == 0) {
            columns
                .columns
                .insert(0, catalog_types::native_table::row_id());
        }
        let mut schema = VersionedColumns::initial(columns.columns);
        let mut primary_include = Vec::new();
        if table.partition.is_none() {
            if let Some(key) = catalog::take_clustered_primary(&mut schema, &mut columns.indexes)? {
                if !key.generated {
                    columns.primary_name = Some(String::from_utf8(key.name).map_err(|_| sql_error::unsupported())?);
                }
                primary_include = key.include;
            }
        }
        RowCodec::validate_columns(&schema)?;
        let partition = self.prepare_partition_key(tx, name, table.unlogged, table.partition)?;
        let create = || {
            let mut owners = Vec::new();
            if !columns.serials.is_empty() {
                let attributes = schema.columns.iter_mut().filter(|c| c.definition.visible);
                for (slot, attribute) in attributes.enumerate() {
                    if columns.serials.binary_search(&slot).is_ok() {
                        let (sequence, _) = self.serial_column(
                            ddl, name, table.unlogged, &mut attribute.definition, None,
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
                primary_include: &primary_include,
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
                foreign_server: table.foreign_server,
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
                let timing = super::foreign_key::timing(index.timing);
                self.create_index(ddl, index, ::ddl::IndexKind::Exclusion(timing), notices)?;
            }
            if let Some(references) = references {
                references.extend(columns.foreign_keys);
                Ok(())
            } else {
                self.add_foreign_keys(ddl, name, columns.foreign_keys)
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
        let tx = ddl.storage().transaction();
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot);
        let transform = crate::ddl::defaults::serial(resolver, column, sequence, addition)?;
        Ok((sequence, transform))
    }

    pub(super) fn simplify_predicate(
        &self, access: &crate::rows::Access<'_>, predicate: &mut Option<Box<query::Expr>>,
    ) -> error::Result<()> {
        let Some(expr) = predicate.as_deref() else { return Ok(()) };
        if expr.depends_on_row() || expr.uses_parameter()
            || expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable) {
            return Ok(());
        }
        // A constant predicate may invoke a procedural routine. Evaluate it in
        // the maintenance session before compiling the per-row index program.
        let program = codegen::session_expression(expr, &[]).map_err(|_| sql_error::unsupported())?;
        let calls = super::super::functions::Calls::new(self, access);
        calls.restrict_search_path();
        let value = calls.evaluate(|eval| Ok(program.evaluate_with_context(&[], eval)?))?;
        *predicate = (value.as_i64().map_err(scalar::Error::from)? != Some(1))
            .then(|| Box::new(query::Expr::Boolean(false)));
        Ok(())
    }

    pub(super) fn create_index(
        &self,
        ddl: &Ddl<'_>,
        index: CreateIndex<'_>,
        kind: ::ddl::IndexKind,
        notices: &mut Notices,
    ) -> error::Result<Option<catalog::Oid>> {
        let access = self.access_for(Some(ddl.storage().transaction()), None)?;
        let reference = crate::TableReference {
            schema: index.schema,
            name: index.table,
        };
        let table = access.table(reference)?;
        if matches!(kind, ::ddl::IndexKind::Exclusion(timing) if timing != catalog::ConstraintTiming::Immediate)
            && (table.is_partitioned() || index.method == IndexMethod::Gist)
        {
            return Err(sql_error::unsupported());
        }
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
        if index.concurrently && table.is_partitioned() {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                format!(r#"cannot create index on partitioned table "{}" concurrently"#, name.table),
            ).into());
        }
        let mut gin = None;
        let mut options = Vec::with_capacity(index.keys.len());
        for key in &index.keys {
            let mut option = catalog::ColumnKey {
                order: row_store::KeyOrder { descending: key.descending, nulls_first: key.nulls_first },
                ..Default::default()
            };
            // Class and collation belong to the index key, not the
            // expression tree used for predicate and arbiter matching.
            let expression_type = if key.plain_name.is_none() && (key.class.is_some() || key.collation.is_some() || index.method == IndexMethod::Gin) {
                self.bind_row_expression(
                    name, access.resolver()?, table.metadata(), key.expression, ddl::ExpressionUse::Index,
                )?.sql_type()
            } else { None };
            if index.method == IndexMethod::Gin && key.class.is_none()
                && expression_type.as_ref().and_then(|ty| ty.builtin()) == Some(sql_types::Oid::JSONB)
            {
                gin = Some(catalog::IndexAccess::GinJsonb);
            }
            if let Some(clause) = key.collation {
                if index.method != IndexMethod::Default {
                    return Err(sql_error::unsupported());
                }
                let mut ty = if let Some(name) = key.plain_name {
                    column(name, key.expression)?.column_type.sql_type.clone()
                } else {
                    expression_type.clone().ok_or_else(sql_error::unsupported)?
                };
                let original = ty.collation_oid();
                crate::ddl::resolve_collation(access.resolver()?, clause, &mut ty)?;
                if ty.collation_oid() != original {
                    option.collation = Some(ty.collation_oid());
                }
            }
            if let Some(class) = &key.class {
                let ty = if let Some(column_name) = key.plain_name {
                    let ty = &column(column_name, key.expression)?.column_type.sql_type;
                    if ty.is_composite() { Some(sql_types::Oid::RECORD) } else { ty.builtin() }
                } else {
                    expression_type.and_then(|ty| ty.builtin())
                }.ok_or_else(sql_error::unsupported)?;
                if index.method == IndexMethod::Gin {
                    gin = Some(super::opclass::gin_class(access.resolver()?, class, ty)?);
                } else if index.method == IndexMethod::Hash {
                    let method = catalog::IndexMethod::Hash;
                    let resolver = access.resolver()?;
                    let opclass = super::opclass::object_name(class)?;
                    if super::opclass::resolve_class(resolver, method, ty, Some(opclass))?
                        != super::opclass::resolve_class(resolver, method, ty, None)?
                    {
                        return Err(sql_error::unsupported());
                    }
                } else {
                    option.opclass = super::opclass::btree_class(access.resolver()?, class, ty)?;
                }
            }
            options.push(option);
        }
        use parser::IndexMethod;
        let simple_type = match index.keys.as_slice() {
            [key] if !index.unique && !index.nulls_not_distinct && index.include.is_empty()
                && key.class.is_none() && !key.explicit_direction && kind == ::ddl::IndexKind::Ordinary => {
                key.plain_name.map(|name| column(name, key.expression)).transpose()?
                    .and_then(|def| def.column_type.sql_type.builtin())
            }
            _ => None,
        };
        let method = match index.method {
            IndexMethod::Gin if simple_type == Some(sql_types::Oid::JSONB) => catalog::IndexAccess::GinJsonb,
            IndexMethod::Gin if simple_type == Some(sql_types::Oid::INT4_ARRAY) => catalog::IndexAccess::GinIntArray,
            IndexMethod::Brin if simple_type == Some(sql_types::Oid::TEXT) => catalog::IndexAccess::BrinText,
            IndexMethod::Spgist if simple_type == Some(sql_types::Oid::TEXT) => catalog::IndexAccess::SpgistText,
            IndexMethod::Default => catalog::IndexAccess::Btree,
            IndexMethod::Brin if index.include.is_empty() && !index.unique && !table.is_partitioned()
                && index.keys.len() == 1 && index.predicate.is_none()
                && table.codec().columns()[table.codec().primary_slot()].visibility == catalog_types::ColumnVisibility::Hidden
                => catalog::IndexAccess::Brin,
            IndexMethod::Hash | IndexMethod::Gin if index.include.is_empty() => {
                let [key] = index.keys.as_slice() else {
                    return Err(sql_error::unsupported());
                };
                let access = match (index.method, gin) {
                    (IndexMethod::Gin, Some(access)) => access,
                    (IndexMethod::Gin, None) if key.class.is_none() => catalog::IndexAccess::GinRecordArray,
                    (IndexMethod::Hash, None) => match key.plain_name {
                        Some(name) => {
                            let ty = &column(name, key.expression)?.column_type.sql_type;
                            let input = if ty.is_named_enum() { catalog::Oid::ANYENUM } else { ty.oid() };
                            catalog::IndexAccess::scalar_hash(input).ok_or_else(sql_error::unsupported)?
                        }
                        None if key.class.is_none() => catalog::IndexAccess::HashRecord,
                        _ => return Err(sql_error::unsupported()),
                    },
                    _ => return Err(sql_error::unsupported()),
                };
                if key.descending || key.nulls_first || index.unique
                    || table.is_partitioned() || matches!(kind, ::ddl::IndexKind::Exclusion(_)) || index.nulls_not_distinct
                {
                    return Err(sql_error::unsupported());
                }
                access
            }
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
            IndexMethod::Gist if matches!(kind, ::ddl::IndexKind::Exclusion(_)) && index.include.is_empty() => {
                use sql_types::postgres::{ExclusionOps, ExclusionOperator};
                let mut operators = Vec::new();
                for key in &index.keys {
                    let ty = if let Some(field) = key.plain_name {
                        column(field, key.expression)?.column_type.sql_type.builtin()
                    } else {
                        self.bind_row_expression(
                            name, access.resolver()?, table.metadata(), key.expression, ddl::ExpressionUse::Index,
                        )?.sql_type().and_then(|t| t.builtin())
                    };
                    operators.push(match (ty, key.exclusion_operator) {
                        (Some(sql_types::Oid::INT4_RANGE), b"=") => ExclusionOperator::Equal,
                        (Some(sql_types::Oid::INT4_RANGE), b"&&") => ExclusionOperator::Overlaps,
                        (Some(sql_types::Oid::INT4_RANGE), b"-|-") => ExclusionOperator::Adjacent,
                        (Some(sql_types::Oid::BOX), b"&&") => ExclusionOperator::BoxOverlap,
                        (Some(sql_types::Oid::CIRCLE), b"&&") => ExclusionOperator::CircleOverlap,
                        _ => return Err(sql_error::unsupported()),
                    });
                }
                catalog::IndexAccess::GistExclusion(ExclusionOps::new(&operators).ok_or_else(sql_error::unsupported)?)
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
        let exclusion = matches!(kind, ::ddl::IndexKind::Exclusion(_));
        if exclusion && table.is_partitioned() && !matches!(method, catalog::IndexAccess::GistExclusion(_)) {
            return Err(sql_error::unsupported());
        }
        let generated;
        let index_name = if let Some(explicit) = index.name {
            explicit
        } else {
            let fields = index.keys.iter().map(|key| {
                match key.plain_name {
                    Some(name) => std::str::from_utf8(name),
                    None => {
                        let mut expr = key.expression;
                        while let Some((arg, _)) = expr.cast_parts() { expr = arg; }
                        if let Some(last) = expr.column_path().and_then(|parts| parts.last()) {
                            std::str::from_utf8(last.as_text())
                        } else {
                            Ok(expr.function_call().map_or("expr", |(_, name, _)| name))
                        }
                    }
                }
            }).chain(index.include.iter().map(|node| std::str::from_utf8(node.as_text())))
                .collect::<Result<Vec<_>, _>>()?;
            generated = ddl.choose_index_name(name, &fields, exclusion)?;
            generated.as_bytes()
        };
        let result = if method == catalog::IndexAccess::Btree && index.include.is_empty() && !index.nulls_not_distinct && !exclusion && !table.is_partitioned() && (index.keys.is_empty()
            || (index.predicate.is_none() && index.keys.len() == 1
                && options[0] == catalog::ColumnKey::default()
                && index.keys[0].plain_name.is_some()
                && table.codec().index_column(&index.column).is_ok()))
        {
            ddl.create_index(name, table.version(), table.codec(), index_name, &index.column, kind, index.concurrently).map(|_| None)
        } else {
            let mut parts = Vec::new();
            let resolver = access.resolver()?;
            for (key, option) in index.keys.iter().zip(options) {
                if let Some(name) = key.plain_name {
                    let def = column(name, key.expression)?;
                    if method == catalog::IndexAccess::Brin && !matches!(def.column_type.sql_type.builtin(),
                        Some(sql_types::Oid::INT2 | sql_types::Oid::INT4 | sql_types::Oid::INT8)) {
                        return Err(sql_error::unsupported());
                    }
                    parts.push(catalog::IndexPart::Column(def.id, option));
                } else {
                    let expr = self.bind_row_expression(
                        name, resolver, table.metadata(), key.expression, ddl::ExpressionUse::Index,
                    )?;
                    if method == catalog::IndexAccess::Brin && !matches!(expr.sql_type().and_then(|ty| ty.builtin()),
                        Some(sql_types::Oid::INT2 | sql_types::Oid::INT4 | sql_types::Oid::INT8)) {
                        return Err(sql_error::unsupported());
                    }
                    if expr.sql_type().is_some_and(|ty| ty.record_fields().is_some() || ty.builtin() == Some(sql_types::Oid::RECORD)) {
                        let field = key.expression.function_call().map_or("row", |(_, name, _)| name);
                        return Err(sql_error::Diagnostic::error(
                            sql_error::SqlState::INVALID_TABLE_DEFINITION,
                            format!(r#"column "{field}" has pseudo-type record"#),
                        ).into());
                    }
                    parts.push(resolver.index_expression(table.oid(), expr, option)?);
                }
            }
            if matches!(method, catalog::IndexAccess::HashRecord | catalog::IndexAccess::GinRecordArray)
                && !matches!(parts.as_slice(), [catalog::IndexPart::Expression(expr, _)]
                    if expr.supports_access(method))
            {
                return Err(sql_error::unsupported());
            }
            for node in index.include {
                let def = column(node.as_text(), node)?;
                parts.push(catalog::IndexPart::Included(def.id));
            }
            let column = match parts.first() {
                Some(catalog::IndexPart::Column(id, _)) => *id,
                _ => 0,
            };
            let predicate = index.predicate.map(|node| {
                let expression = self.bind_row_expression(
                    name, resolver, table.metadata(), node, ddl::ExpressionUse::IndexPredicate,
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
                ddl.create_index_tree(name, table.version(), index_name, method, index.only, index.unique, index.nulls_not_distinct, parts, predicate).map(|_| None)
            } else {
                let owner = resolver.index_owner(table.oid())?;
                let mut physical_predicate = predicate.clone();
                if physical_predicate.as_deref().is_some_and(|expr| !expr.depends_on_row()) {
                    let tx = ddl.storage().transaction();
                    self.with_execution_role(tx, resolver.role_id(&owner)?, || self.restricted_operation(|| {
                        let restricted = self.access_for(Some(tx), None)?;
                        self.simplify_predicate(&restricted, &mut physical_predicate)
                    }))?;
                }
                let target = row_store::IndexTarget {
                    predicate: catalog::compile_index_predicate(
                        physical_predicate.as_deref(), Some(crate::compile_row_expression), table.codec(), Some(&owner), table.virtual_columns(),
                    )?,
                    tablet: table.leaf()?.base.tablet,
                    column,
                    unique: index.unique,
                    nulls_not_distinct: index.nulls_not_distinct,
                    encoding: method.projected_encoding().unwrap_or(row_store::IndexEncoding::Tuple),
                    parts: catalog::compile_parts(
                        &parts,
                        Some(crate::compile_row_expression),
                        table.codec(), Some(&owner),
                        table.virtual_columns(),
                    )?,
                };
                ddl.create_projected_index(
                    name,
                    table.version(),
                    index_name,
                    kind,
                    index.concurrently,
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
            Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::IndexBuildConflict { .. })) => {
                // Backfill has the duplicate key, but only the resolved relation has the schema.
                let mut report = crate::into_diagnostic(e)?;
                report.schema = Some(table.schema_name.to_string());
                report.table = Some(table.name.to_string());
                Err(report.into())
            }
            Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::IndexExists)) => {
                relation_exists(&String::from_utf8_lossy(index_name), index.if_not_exists, notices).map(|_| None)
            }
            other => other,
        }
    }
}
