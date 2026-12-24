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
use parser::{IndexKind, IndexMethod, Node};
use crate::Ddl;
use crate::notices::Notices;

pub struct CreateIndex<'a> {
    pub(crate) timing: parser::ConstraintTiming,
    pub(crate) only: bool,
    pub(crate) concurrently: bool,
    pub(crate) method: IndexMethod,
    pub(crate) include: &'a [Node],
    pub(crate) predicate: Option<&'a Node>,
    pub(crate) keys: Vec<parser::IndexColumnSyntax<'a>>,
    pub(crate) schema: Option<&'a [u8]>,
    pub(crate) table: &'a [u8],
    pub(crate) name: Option<&'a [u8]>,
    pub(crate) column: Vec<u8>,
    pub(crate) unique: bool,
    pub(crate) nulls_not_distinct: bool,
    pub(crate) if_not_exists: bool,
}

pub(crate) fn prepare(node: &Node) -> Option<CreateIndex<'_>> {
    let index = node.create_index()?;
    let keys: Vec<_> = index.columns().collect();
    let key_name = keys.first()?.plain_name.unwrap_or_default();
    if index.name.as_ref().is_some_and(|name| name.schema.is_some())
        || keys.iter().any(|k| k.explicit_direction && index.method != parser::IndexMethod::Default)
    {
        return None;
    }
    Some(CreateIndex {
        timing: Default::default(),
        only: index.only,
        concurrently: index.concurrently,
        method: index.method,
        include: index.include,
        predicate: index.predicate,
        schema: index.table.schema.map(Node::as_text),
        table: index.table.table.as_text(),
        name: index.name.map(|n| n.table.as_text()),
        column: key_name.to_vec(),
        keys,
        nulls_not_distinct: index.nulls_not_distinct,
        unique: index.kind == IndexKind::Unique,
        if_not_exists: index.if_not_exists,
    })
}

pub trait Binding: Execution {
    fn compile(&self) -> catalog::RowExpressionCompiler;
    fn duplicate_key(&self, error: &error::Error) -> bool;
    fn duplicate_index(&self, table: &catalog::Relation, name: &[u8]) -> error::Error;
    fn diagnostic(&self, error: error::Error) -> error::Result<sql_error::Diagnostic>;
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
    binding: &impl Binding,
    index: CreateIndex<'_>,
    kind: crate::IndexKind,
    notices: &mut Notices,
) -> error::Result<Option<catalog::Oid>> {
    let access = binding.access()?;
    let table = &access.table(parser::TableReference { schema: index.schema, name: index.table })?;
    let resolver = access.resolver()?;
    if matches!(kind, crate::IndexKind::Exclusion(timing) if timing != catalog::ConstraintTiming::Immediate)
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
            crate::types::resolve_collation(resolver, clause, &mut ty)?;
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

                let opclass = crate::opclass::object_name(class)?;
                if crate::opclass::resolve_class(resolver, method, ty, Some(opclass))?
                    != crate::opclass::resolve_class(resolver, method, ty, None)?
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
            if !index.unique
                && !index.nulls_not_distinct
                && index.include.is_empty()
                && key.class.is_none()
                && !key.explicit_direction
                && kind == crate::IndexKind::Ordinary =>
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
                || index.unique
                || table.is_partitioned()
                || matches!(kind, crate::IndexKind::Exclusion(_))
                || index.nulls_not_distinct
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
        IndexMethod::Gist if matches!(kind, crate::IndexKind::Exclusion(_)) && index.include.is_empty() => {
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
                    (Some(sql_types::Oid::BOX), b"&&") => ExclusionOperator::BoxOverlap,
                    (Some(sql_types::Oid::CIRCLE), b"&&") => ExclusionOperator::CircleOverlap,
                    _ => return Err(sql_error::unsupported()),
                });
            }
            catalog::IndexAccess::GistExclusion(ExclusionOps::new(&operators).ok_or_else(sql_error::unsupported)?)
        }
        IndexMethod::Gist | IndexMethod::Spgist | IndexMethod::Rtree | IndexMethod::Brin => {
            return Err(sql_error::unsupported());
        }
    };
    let exclusion = matches!(kind, crate::IndexKind::Exclusion(_));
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
    let result = if method == catalog::IndexAccess::Btree
        && index.include.is_empty()
        && !index.nulls_not_distinct
        && !exclusion
        && !table.is_partitioned()
        && (index.keys.is_empty()
            || (index.predicate.is_none()
                && index.keys.len() == 1
                && options[0] == catalog::ColumnKey::default()
                && index.keys[0].plain_name.is_some()
                && table.codec().index_column(&index.column).is_ok()))
    {
        ddl.create_index(name, table.version(), table.codec(), index_name, &index.column, kind, index.concurrently)
            .map(|_| None)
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
                index.unique,
                index.nulls_not_distinct,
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
            let target = row_store::IndexTarget {
                predicate: catalog::compile_index_predicate(
                    physical_predicate.as_deref(),
                    Some(binding.compile()),
                    table.codec(),
                    Some(&owner),
                    table.virtual_columns(),
                )?,
                tablet: table.leaf()?.base.tablet,
                column,
                unique: index.unique,
                nulls_not_distinct: index.nulls_not_distinct,
                encoding: method.projected_encoding().unwrap_or(row_store::IndexEncoding::Tuple),
                parts: catalog::compile_parts(
                    &parts,
                    Some(binding.compile()),
                    table.codec(),
                    Some(&owner),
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
    if index.unique && result.as_ref().is_err_and(|error| binding.duplicate_key(error)) {
        if exclusion {
            let constraint = String::from_utf8_lossy(index_name);
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::EXCLUSION_VIOLATION,
                format!(r#"could not create exclusion constraint "{constraint}""#),
            )
            .into());
        }
        return Err(binding.duplicate_index(table, index_name));
    }
    match result {
        Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::IndexBuildConflict { .. })) => {
            // Backfill has the duplicate key, but only the resolved relation has the schema.
            let mut report = binding.diagnostic(e)?;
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
