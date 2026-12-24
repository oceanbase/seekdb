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

//! Partition definition, validation and edit ordering inside one statement.
pub(crate) mod storage;

use crate::host::{Execution, StatementAccess};
use crate::Ddl;
use crate::notices::Notices;
use parser::TableReference;
use catalog::{
    partition::{Bound, Conflict, Datum, PartitionMap, Strategy},
    Resolver, TableName,
};
use parser::{Node, PartitionBoundSyntax, PartitionDatumSyntax};
use sql_error::{Diagnostic, SqlState};

mod diagnostic;
mod options;

pub(crate) fn prepare_key<'a>(
    runtime: &'a impl Execution,
    name: TableName<'a>,
    unlogged: bool,
    partition: Option<(&'a Node, &'a [Node])>,
) -> error::Result<Option<crate::PartitionKey<'a>>> {
    let Some((method, items)) = partition else { return Ok(None) };
    let strategy = strategy(method, items, unlogged)?;
    Ok(Some(crate::PartitionKey {
        strategy,
        bind: Box::new(move |table| {
            // The parent's named row type is now visible in this transaction.
            let access = runtime.access()?;
            let resolver = access.resolver()?;
            keys(resolver, name, table, strategy, items, |node| {
                crate::expressions::bind_row(runtime, name, resolver, table.clone(), node, query::RowExpressionKind::PartitionKey)
            })
        }),
    }))
}

fn strategy(node: &Node, keys: &[Node], unlogged: bool) -> error::Result<Strategy> {
    if unlogged {
        return Err(Diagnostic::error(
            SqlState::INVALID_TABLE_DEFINITION,
            "partitioned tables cannot be unlogged",
        )
        .into());
    }
    match node.as_text() {
        b"range" => Ok(Strategy::Range),
        b"hash" => Ok(Strategy::Hash),
        b"list" if keys.len() == 1 => Ok(Strategy::List),
        b"list" => Err(Diagnostic::error(
            SqlState::INVALID_OBJECT_DEFINITION,
            "cannot use \"list\" partition strategy with more than one column",
        )
        .into()),
        other => Err(Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("unrecognized partitioning strategy \"{}\"", String::from_utf8_lossy(other)),
        )
        .at_offset(node.span().start)
        .into()),
    }
}

fn keys(
    resolver: Resolver<'_, '_>,
    name: TableName<'_>,
    table: &catalog_types::Table,
    strategy: Strategy,
    keys: &[Node],
    bind: impl Fn(&Node) -> error::Result<query::Expr>,
) -> error::Result<Vec<catalog::partition::Key>> {
    keys.iter()
        .enumerate()
        .map(|(i, node)| {
            let (node, collate, class) = node.partition_column().ok_or_else(sql_error::syntax)?;
            if let Some([column]) = node.column_path() {
                let column = column.as_text();
                let fail = |state, message| {
                    error::Error::from(Diagnostic::error(state, message).at_offset(node.span().start))
                };
                if catalog::is_system_column(column) {
                    return Err(fail(
                        SqlState::INVALID_OBJECT_DEFINITION,
                        format!(
                            "cannot use system column \"{}\" in partition key",
                            String::from_utf8_lossy(column)
                        ),
                    ));
                }
                if column != name.table.as_bytes() && !table.columns.iter().any(|c| c.name == column) {
                    return Err(fail(
                        SqlState::UNDEFINED_COLUMN,
                        format!(
                            "column \"{}\" named in partition key does not exist",
                            String::from_utf8_lossy(column)
                        ),
                    ));
                }
            }
            use sql_types::postgres::Oid;
            let pseudo = |ty: Oid| {
                Diagnostic::error(
                    SqlState::INVALID_TABLE_DEFINITION,
                    format!("partition key column {} has pseudo-type {}", i + 1, ty.name()),
                )
            };
            // An uncoerced string has no target type here. A row
            // constructor likewise has no named composite descriptor.
            if node.row_expression().is_some() {
                return Err(pseudo(Oid::RECORD).into());
            }
            if node
                .literal()
                .is_some_and(|v| matches!(v.kind, parser::LiteralKind::String | parser::LiteralKind::Null))
            {
                return Err(pseudo(Oid::UNKNOWN).into());
            }
            let expr = bind(node)?;
            if let Some(ty) = expr.sql_type().and_then(|t| t.builtin()).filter(|ty| ty.pseudo()) {
                return Err(pseudo(ty).into());
            }
            if !expr.depends_on_row() {
                return Err(Diagnostic::error(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    "cannot use constant expression as partition key",
                )
                .into());
            }
            for generated in table.columns.iter().filter(|column| column.generated) {
                if expr.references_column(query::CatalogColumnId(generated.id)) {
                    let mut report = Diagnostic::error(
                        SqlState::INVALID_OBJECT_DEFINITION,
                        "cannot use generated column in partition key",
                    );
                    report.detail = Some(format!(
                        "Column \"{}\" is a generated column.",
                        std::str::from_utf8(&generated.name)?
                    ));
                    return Err(report.at_offset(node.span().start).into());
                }
            }
            let mut logical = expr.sql_type().ok_or_else(sql_error::unsupported)?;
            if let Some(collate) = collate {
                binding::declaration::resolve_collation(resolver, collate, &mut logical)?;
            }
            let ty = match logical.base_type().builtin() {
                Some(ty) => ty,
                None => {
                    resolver.composite_fields(logical.oid())?;
                    Oid::RECORD
                }
            };
            let class = class
                .map(|name| {
                    binding::declaration::table_name(TableReference {
                        name: name.table.as_text(),
                        schema: name.schema.map(Node::as_text),
                    })
                })
                .transpose()?;
            let class = binding::declaration::resolve_operator_class(resolver, strategy.index_method(), ty, class)?;
            Ok(catalog::partition::Key { expression: expr, class, collation: logical.collation_oid() })
        })
        .collect()
}

pub fn begin_detach(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: Resolver<'_, '_>,
    parent: TableReference<'_>,
    child: TableReference<'_>,
) -> error::Result<(catalog::Oid, catalog::Oid)> {
    let name = binding::declaration::table_name(parent)?;
    let parent = resolver.relation(name)?.ok_or_else(|| sql_error::missing_relation(name.table))?;
    if !parent.is_partitioned_table() {
        return Err(catalog::Error::UnsupportedAlter {
            action: "DETACH PARTITION",
            relation: name.table.into(),
            kind: "tables",
        }
        .into());
    }
    let name = binding::declaration::table_name(child)?;
    let child = resolver.relation(name)?.ok_or_else(|| sql_error::missing_relation(name.table))?;
    ddl.begin_detach(parent.name(), child.name())
}

#[derive(Clone, Copy)]
pub(crate) enum Action<'a> {
    Create {
        bound: &'a Node,
        unlogged: bool,
        storage: &'a [catalog::RelationOption<'a>],
        options: &'a [Node],
        partition: Option<(&'a Node, &'a [Node])>,
    },
    Attach(&'a Node),
    Detach,
}

pub(crate) fn execute(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    runtime: &impl Execution,
    parent: TableName<'_>,
    target: TableName<'_>,
    action: Action<'_>,
    notices: &mut Notices,
) -> error::Result<Option<catalog::Oid>> {
    let access = runtime.access()?;
    let resolver = access.resolver()?;
    let target = match action {
        Action::Create { .. } => resolver.creation_target(target)?,
        Action::Attach(_) | Action::Detach => target,
    };
    let (node, create) = match action {
        Action::Create { bound, unlogged, options, storage, partition } => {
            (bound, Some((unlogged, options, partition, storage)))
        }
        Action::Attach(node) => (node, None),
        Action::Detach => return ddl.alter_partition(parent, target, |_| Ok(None)).map(|_| None),
    };
    let bind = |map: &PartitionMap| {
        bind_bound(node, map, target.table, |item, i| {
            let lookup = binding::state::Binder::simple(resolver);
            let context = runtime.binding(parent.schema);
            let value = binding::bind_scalar_expression(item, context, &lookup, binding::ScalarUse::PartitionBound)?;
            if matches!(value, query::Expr::Null) {
                return Ok(Datum::Null);
            }
            let assigned = binding::assignment_expression(&lookup, value, map.key_type(i))
                .map_err(|error| diagnostic::cast(error, map, i, item))?;
            access.with_evaluator(|evaluator| Ok(Datum::from_value(&evaluator.scalar(&assigned)?)?))
        })
    };
    let result = if let Some((unlogged, options, partition, storage)) = create {
        ddl.create_partition(target, parent, unlogged, storage, bind, |schema, parent| {
            let mut bound = options::options(
                target, schema, parent, options,
                |check| crate::table::checks::prepare_check(runtime, target, resolver, check),
                |column, value| crate::table::defaults::current(runtime, resolver, target.schema, column, Some(value)),
                |generated| crate::table::checks::prepare_generation(runtime, target, resolver, generated),
            )?;
            bound.partition = prepare_key(runtime, target, unlogged, partition)?;
            Ok(bound)
        })
        .and_then(|(oid, merged)| {
            crate::notices::merged_constraints(notices, merged);
            let keys = options
                .iter()
                .filter_map(Node::foreign_key)
                .map(|key| crate::table::definition::ForeignKey { inline: None, key })
                .collect();
            ddl.add_foreign_keys(target, keys)?;
            Ok(Some(oid))
        })
    } else {
        ddl.alter_partition(parent, target, |map| bind(map).map(Some)).map(|_| None)
    };
    result.map_err(|error| diagnostic::partition(error, resolver, target.table, node))
}

fn bind_bound(
    node: &Node,
    map: &PartitionMap,
    child: &str,
    evaluate: impl Fn(&Node, usize) -> error::Result<Datum>,
) -> error::Result<Bound> {
    use PartitionBoundSyntax::*;
    let invalid =
        |message: &str| error::Error::from(Diagnostic::error(SqlState::INVALID_TABLE_DEFINITION, message));
    let tuple = |items: &[Node]| -> error::Result<Vec<Datum>> {
        items
            .iter()
            .enumerate()
            .map(|(i, item)| match item.partition_datum() {
                Some(PartitionDatumSyntax::Min) => Ok(Datum::Min),
                Some(PartitionDatumSyntax::Max) => Ok(Datum::Max),
                None => match evaluate(item, i)? {
                    Datum::Null => Err(Diagnostic::error(
                        SqlState::INVALID_OBJECT_DEFINITION,
                        "cannot specify NULL in range bound",
                    )
                    .into()),
                    value => Ok(value),
                },
            })
            .collect()
    };
    let syntax = node.partition_bound().ok_or_else(sql_error::syntax)?;
    Ok(match (map.strategy(), syntax) {
        (Strategy::Hash, Default) => {
            return Err(invalid("a hash-partitioned table may not have a default partition"))
        }
        (_, Default) => Bound::Default,
        (Strategy::Range, Range(lo, hi)) => {
            for (label, tuple) in [("FROM", lo), ("TO", hi)] {
                if tuple.len() != map.types().len() {
                    return Err(invalid(&format!(
                        "{label} must specify exactly one value per partitioning column"
                    )));
                }
            }
            let lower = tuple(lo)?;
            let upper = tuple(hi)?;
            for (values, items) in [(&lower, lo), (&upper, hi)] {
                for (pair, item) in values.windows(2).zip(&items[1..]) {
                    let label = match pair[0] {
                        Datum::Min => "MINVALUE",
                        Datum::Max => "MAXVALUE",
                        _ => continue,
                    };
                    if pair[0] != pair[1] {
                        return Err(Diagnostic::error(
                            SqlState::DATATYPE_MISMATCH,
                            format!("every bound following {label} must also be {label}"),
                        )
                        .at_offset(item.span().start)
                        .into());
                    }
                }
            }
            if !map.compare(&lower, &upper)?.is_lt() {
                return Err(diagnostic::empty_range(child, map, &lower, &upper, lo[0].span().start));
            }
            Bound::Range(lower, upper)
        }
        (Strategy::List, List(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                if item.partition_datum().is_some() {
                    return Err(Diagnostic::error(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "cannot use column reference in partition bound expression",
                    )
                    .at_offset(item.span().start)
                    .into());
                }
                let value = evaluate(item, 0)?;
                // The stored bound retains distinct representations (e.g.
                // numeric scales). Overlap with other partitions uses SQL order.
                if !values.contains(&value) {
                    values.push(value);
                }
            }
            Bound::List(values)
        }
        (Strategy::Hash, Hash(0, _)) => {
            return Err(invalid("modulus for hash partition must be an integer value greater than zero"))
        }
        (Strategy::Hash, Hash(m, r)) if r >= m => {
            return Err(invalid("remainder for hash partition must be less than modulus"))
        }
        (Strategy::Hash, Hash(m, r)) => Bound::Hash {
            modulus: m.try_into().map_err(|_| catalog::Error::InvalidPartition)?,
            remainder: r.try_into().map_err(|_| catalog::Error::InvalidPartition)?,
        },
        (strategy, _) => {
            let method = match strategy {
                Strategy::Range => "range",
                Strategy::List => "list",
                Strategy::Hash => "hash",
            };
            return Err(Diagnostic::error(
                SqlState::INVALID_TABLE_DEFINITION,
                format!("invalid bound specification for a {method} partition"),
            )
            .at_offset(node.span().start)
            .into());
        }
    })
}
