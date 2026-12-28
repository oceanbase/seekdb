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

//! Build a physical or partitioned index from its SQL definition.
pub(crate) mod storage;
pub(crate) mod backfill;

use crate::host::{Execution, StatementAccess};
use crate::notices::relation_exists;
use parser::{IndexMethod, Node, TableReference};
use crate::Ddl;
use crate::notices::Notices;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexKind {
    Ordinary,
    Unique,
    UniqueNullsNotDistinct,
    Exclusion(catalog::ConstraintTiming),
}

pub(crate) struct CreateIndex<'a> {
    pub(crate) kind: IndexKind,
    pub(crate) only: bool,
    pub(crate) concurrently: bool,
    pub(crate) method: IndexMethod,
    pub(crate) include: &'a [Node],
    pub(crate) predicate: Option<&'a Node>,
    pub(crate) keys: Vec<parser::IndexColumnSyntax<'a>>,
    pub(crate) target: TableReference<'a>,
    pub(crate) name: Option<&'a [u8]>,
    pub(crate) if_not_exists: bool,
}

pub(crate) fn attach(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    parent: TableReference<'_>,
    child: TableReference<'_>,
    if_exists: bool,
    notices: &mut Notices,
) -> error::Result<()> {
    ddl.resolve(|resolver| {
        let name = binding::declaration::table_name(parent)?;
        let Some(parent) = resolver.relation(name)? else {
            if if_exists {
                crate::notices::missing_relation(notices, parent.name);
                return Ok(());
            }
            return Err(sql_error::missing_relation(name.table));
        };
        let child = crate::table::relation::require(resolver, child)?;
        ddl.attach_index(parent.name(), child.name())
    })
}

pub(crate) fn reindex(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    target: TableReference<'_>,
    table: bool,
    concurrently: bool,
) -> error::Result<()> {
    let name = ddl.resolve(|resolver| Ok(crate::table::relation::require(resolver, target)?.name()))?;
    if table {
        ddl.reindex_table(name, concurrently)
    } else {
        ddl.reindex(name, concurrently)
    }
}

pub(crate) fn prepare(node: &Node) -> Option<CreateIndex<'_>> {
    let index = node.create_index()?;
    let keys: Vec<_> = index.columns().collect();
    if keys.is_empty()
        || index.name.as_ref().is_some_and(|name| name.schema.is_some())
        || keys.iter().any(|k| k.explicit_direction && index.method != parser::IndexMethod::Default)
    {
        return None;
    }
    Some(CreateIndex {
        kind: match (index.kind, index.nulls_not_distinct) {
            (parser::IndexKind::Unique, true) => IndexKind::UniqueNullsNotDistinct,
            (parser::IndexKind::Unique, false) => IndexKind::Unique,
            _ => IndexKind::Ordinary,
        },
        only: index.only,
        concurrently: index.concurrently,
        method: index.method,
        include: index.include,
        predicate: index.predicate,
        target: index.table.into(),
        name: index.name.map(|n| n.table.as_text()),
        keys,
        if_not_exists: index.if_not_exists,
    })
}

/// Only an immutable predicate independent of the input row can be
/// removed from the physical index. The catalog keeps its original tree.
pub(crate) fn simplify_predicate(
    maintenance: &dyn crate::host::Maintenance,
    predicate: &mut Option<Box<query::Expr>>,
) -> error::Result<()> {
    let Some(expr) = predicate.as_deref() else { return Ok(()) };
    if expr.depends_on_row() || expr.uses_parameter()
        || expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable)
    {
        return Ok(());
    }
    *predicate = (!maintenance.predicate(expr)?).then(|| Box::new(query::Expr::Boolean(false)));
    Ok(())
}

pub(crate) fn create(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    binding: &impl Execution,
    index: CreateIndex<'_>,
    notices: &mut Notices,
) -> error::Result<Option<storage::IndexBuild>> {
    let access = binding.access()?;
    let table = &access.table(index.target)?;
    let kind = index.kind;
    let unique = kind != IndexKind::Ordinary;
    let nulls_not_distinct = kind == IndexKind::UniqueNullsNotDistinct;
    let resolver = access.resolver()?;
    if matches!(kind, IndexKind::Exclusion(timing) if timing != catalog::ConstraintTiming::Immediate)
        && (table.is_partitioned() || index.method == IndexMethod::Gist)
    {
        return Err(sql_error::unsupported());
    }
    let name = catalog::TableName { schema: &table.schema_name, table: &table.name };
    let column = |name: &[u8], expression: &parser::Node| {
        table
            .codec()
            .columns()
            .iter()
            .find(|c| c.name == name && c.visibility == catalog_types::ColumnVisibility::Visible)
            .ok_or_else(|| {
                sql_error::Diagnostic::error(
                    sql_error::SqlState::UNDEFINED_COLUMN,
                    format!(r#"column "{}" does not exist"#, String::from_utf8_lossy(name)),
                )
                .at_offset(expression.span().start)
            })
    };
    if index.concurrently && table.is_partitioned() {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            format!(r#"cannot create index on partitioned table "{}" concurrently"#, name.table),
        )
        .into());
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
        let expression_type = if key.plain_name.is_none()
            && (key.class.is_some() || key.collation.is_some() || index.method == IndexMethod::Gin)
        {
            crate::expressions::bind_row(binding, name, resolver, table.metadata(), key.expression, crate::ExpressionUse::Index)?.sql_type()
        } else {
            None
        };
        if index.method == IndexMethod::Gin
            && key.class.is_none()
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
            binding::declaration::resolve_collation(resolver, clause, &mut ty)?;
            if ty.collation_oid() != original {
                option.collation = Some(ty.collation_oid());
            }
        }
        if let Some(class) = &key.class {
            let ty = if let Some(column_name) = key.plain_name {
                let ty = &column(column_name, key.expression)?.column_type.sql_type;
                if ty.is_composite() {
                    Some(sql_types::Oid::RECORD)
                } else {
                    ty.builtin()
                }
            } else {
                expression_type.and_then(|ty| ty.builtin())
            }
            .ok_or_else(sql_error::unsupported)?;
            if index.method == IndexMethod::Gin {
                gin = Some(crate::opclass::gin_class(resolver, class, ty)?);
            } else if index.method == IndexMethod::Hash {
                let method = catalog::IndexMethod::Hash;

                let opclass = binding::declaration::object_name(class)?;
                if binding::declaration::resolve_operator_class(resolver, method, ty, Some(opclass))?
                    != binding::declaration::resolve_operator_class(resolver, method, ty, None)?
                {
                    return Err(sql_error::unsupported());
                }
            } else {
                option.opclass = crate::opclass::btree_class(resolver, class, ty)?;
            }
        }
        options.push(option);
    }
    let simple_type = match index.keys.as_slice() {
        [key]
            if index.include.is_empty()
                && key.class.is_none()
                && !key.explicit_direction
                && kind == IndexKind::Ordinary =>
        {
            key.plain_name
                .map(|name| column(name, key.expression))
                .transpose()?
                .and_then(|def| def.column_type.sql_type.builtin())
        }
        _ => None,
    };
    let method = match index.method {
        IndexMethod::Gin if simple_type == Some(sql_types::Oid::JSONB) => catalog::IndexAccess::GinJsonb,
        IndexMethod::Gin if simple_type == Some(sql_types::Oid::INT4_ARRAY) => catalog::IndexAccess::GinIntArray,
        IndexMethod::Spgist if simple_type == Some(sql_types::Oid::TEXT) => catalog::IndexAccess::SpgistText,
        IndexMethod::Default => catalog::IndexAccess::Btree,
        IndexMethod::Hash | IndexMethod::Gin if index.include.is_empty() => {
            let [key] = index.keys.as_slice() else {
                return Err(sql_error::unsupported());
            };
            let access = match (index.method, gin) {
                (IndexMethod::Gin, Some(access)) => access,
                (IndexMethod::Hash, None) => match key.plain_name {
                    Some(name) => {
                        let ty = &column(name, key.expression)?.column_type.sql_type;
                        let input = if ty.is_named_enum() { catalog::Oid::ANYENUM } else { ty.oid() };
                        catalog::IndexAccess::scalar_hash(input).ok_or_else(sql_error::unsupported)?
                    }
                    _ => return Err(sql_error::unsupported()),
                },
                _ => return Err(sql_error::unsupported()),
            };
            if key.descending
                || key.nulls_first
                || unique
                || table.is_partitioned()
            {
                return Err(sql_error::unsupported());
            }
            access
        }
        IndexMethod::Hash | IndexMethod::Gin => {
            let method = match index.method {
                IndexMethod::Hash => "hash",
                _ => "gin",
            };
            if !index.include.is_empty() {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    format!(r#"access method "{method}" does not support included columns"#),
                )
                .into());
            }
            return Err(sql_error::unsupported());
        }
        IndexMethod::Gist if matches!(kind, IndexKind::Exclusion(_)) && index.include.is_empty() => {
            use sql_types::postgres::{ExclusionOperator, ExclusionOps};
            let mut operators = Vec::new();
            for key in &index.keys {
                let ty = if let Some(field) = key.plain_name {
                    column(field, key.expression)?.column_type.sql_type.builtin()
                } else {
                    crate::expressions::bind_row(binding, name, resolver, table.metadata(), key.expression, crate::ExpressionUse::Index)?
                        .sql_type()
                        .and_then(|t| t.builtin())
                };
                operators.push(match (ty, key.exclusion_operator) {
                    (Some(sql_types::Oid::INT4_RANGE), b"=") => ExclusionOperator::Equal,
                    (Some(sql_types::Oid::INT4_RANGE), b"&&") => ExclusionOperator::Overlaps,
                    (Some(sql_types::Oid::INT4_RANGE), b"-|-") => ExclusionOperator::Adjacent,
                    (Some(sql_types::Oid::TS_RANGE), b"&&") => ExclusionOperator::TimestampOverlap,
                    (Some(sql_types::Oid::BOX), b"&&") => ExclusionOperator::BoxOverlap,
                    (Some(sql_types::Oid::CIRCLE), b"&&") => ExclusionOperator::CircleOverlap,
                    _ => return Err(sql_error::unsupported()),
                });
            }
            catalog::IndexAccess::GistExclusion(ExclusionOps::new(&operators).ok_or_else(sql_error::unsupported)?)
        }
        IndexMethod::Gist | IndexMethod::Spgist if kind == IndexKind::Ordinary => {
            let [key] = index.keys.as_slice() else { return Err(sql_error::unsupported()) };
            if !index.include.is_empty()
                || table.is_partitioned() || index.predicate.is_some() || key.class.is_some()
                || key.explicit_direction || key.descending || key.nulls_first
            {
                return Err(sql_error::unsupported());
            }
            // class_vector validates both column and expression result types.
            if index.method == IndexMethod::Spgist {
                catalog::IndexAccess::SpgistRange
            } else {
                catalog::IndexAccess::GistRange
            }
        }
        IndexMethod::Gist | IndexMethod::Spgist | IndexMethod::Rtree | IndexMethod::Brin => {
            return Err(sql_error::unsupported());
        }
    };
    let exclusion = matches!(kind, IndexKind::Exclusion(_));
    if exclusion && table.is_partitioned() && !matches!(method, catalog::IndexAccess::GistExclusion(_)) {
        return Err(sql_error::unsupported());
    }
    let generated;
    let index_name = if let Some(explicit) = index.name {
        explicit
    } else {
        let fields = index
            .keys
            .iter()
            .map(|key| match key.plain_name {
                Some(name) => std::str::from_utf8(name),
                None => {
                    let mut expr = key.expression;
                    while let Some((arg, _)) = expr.cast_parts() {
                        expr = arg;
                    }
                    if let Some(last) = expr.column_path().and_then(|parts| parts.last()) {
                        std::str::from_utf8(last.as_text())
                    } else {
                        Ok(expr.function_call().map_or("expr", |(_, name, _)| name))
                    }
                }
            })
            .chain(index.include.iter().map(|node| std::str::from_utf8(node.as_text())))
            .collect::<Result<Vec<_>, _>>()?;
        generated = ddl.choose_index_name(name, &fields, exclusion)?;
        generated.as_bytes()
    };
    let simple_column = match index.keys.as_slice() {
        [key] if method == catalog::IndexAccess::Btree
            && index.include.is_empty()
            && !nulls_not_distinct
            && !exclusion
            && !table.is_partitioned()
            && index.predicate.is_none()
            && options[0] == catalog::ColumnKey::default() =>
        {
            key.plain_name.and_then(|name| table.codec().index_column(name).ok())
        }
        _ => None,
    };
    let result = if let Some(column) = simple_column {
        ddl.create_index(name, table.version(), table.codec(), index_name, column, kind, index.concurrently)
    } else {
        let mut parts = Vec::new();

        for (key, option) in index.keys.iter().zip(options) {
            if let Some(name) = key.plain_name {
                let def = column(name, key.expression)?;
                parts.push(catalog::IndexPart::Column(def.id, option));
            } else {
                let expr =
                    crate::expressions::bind_row(binding, name, resolver, table.metadata(), key.expression, crate::ExpressionUse::Index)?;
                if expr
                    .sql_type()
                    .is_some_and(|ty| ty.record_fields().is_some() || ty.builtin() == Some(sql_types::Oid::RECORD))
                {
                    let field = key.expression.function_call().map_or("row", |(_, name, _)| name);
                    return Err(sql_error::Diagnostic::error(
                        sql_error::SqlState::INVALID_TABLE_DEFINITION,
                        format!(r#"column "{field}" has pseudo-type record"#),
                    )
                    .into());
                }
                parts.push(resolver.index_expression(table.oid(), expr, option)?);
            }
        }
        for node in index.include {
            let def = column(node.as_text(), node)?;
            parts.push(catalog::IndexPart::Included(def.id));
        }
        let column = match parts.first() {
            Some(catalog::IndexPart::Column(id, _)) => *id,
            _ => 0,
        };
        let predicate = index
            .predicate
            .map(|node| {
                let expression =
                    crate::expressions::bind_row(binding, name, resolver, table.metadata(), node, crate::ExpressionUse::IndexPredicate)?;
                if expression.sql_type() != Some(sql_types::postgres::Oid::BOOL.sql_type()) {
                    return Err(error::Error::from(sql_error::Diagnostic::error(
                        sql_error::SqlState::DATATYPE_MISMATCH,
                        "argument of WHERE must be type boolean",
                    )));
                }
                Ok(Box::new(expression))
            })
            .transpose()?;
        if table.is_partitioned() {
            ddl.create_index_tree(
                name,
                table.version(),
                index_name,
                method,
                index.only,
                unique,
                nulls_not_distinct,
                parts,
                predicate,
            )
            .map(|_| None)
        } else {
            let owner = resolver.index_owner(table.oid())?;
            let mut physical_predicate = predicate.clone();
            if physical_predicate.as_deref().is_some_and(|expr| !expr.depends_on_row()) {
                binding.with_maintenance(resolver.role_id(&owner)?, |maintenance| {
                    simplify_predicate(maintenance, &mut physical_predicate)
                })?;
            }
            let compiler = resolver.index_compiler(table, &owner);
            let target = row_store::IndexTarget {
                predicate: compiler.predicate(physical_predicate.as_deref())?,
                tablet: table.leaf()?.base.tablet,
                column,
                unique,
                nulls_not_distinct,
                encoding: method.projected_encoding().unwrap_or(row_store::IndexEncoding::Tuple),
                parts: compiler.parts(&parts)?,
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
    let Err(error) = result else { return result };
    let conflict = |name, key| catalog::Error::IndexBuildConflict {
        name, key, schema: table.schema_name.to_string(), table: table.name.to_string(),
    };
    if unique && ddl.storage.is_duplicate_key(&error) {
        let constraint = String::from_utf8_lossy(index_name);
        if exclusion {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::EXCLUSION_VIOLATION,
                format!(r#"could not create exclusion constraint "{constraint}""#),
            ).into());
        }
        return Err(conflict(constraint.into_owned(), None).into());
    }
    match error.downcast::<catalog::Error>()? {
        // Backfill has the duplicate key. Only the resolved relation has its schema.
        catalog::Error::IndexBuildConflict { name, key, .. } => Err(conflict(name, key).into()),
        catalog::Error::IndexExists => {
            relation_exists(&String::from_utf8_lossy(index_name), index.if_not_exists, notices).map(|_| None)
        }
        other => Err(other.into()),
    }
}
