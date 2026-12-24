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

//! Resolve keys against the new parent, and evaluate bounds exactly once
//! against the locked partition map for CREATE and ATTACH alike.
use super::{Ddl, Session};
use binding::state::Binder;
use catalog::{
    partition::{Bound, Conflict, Datum, PartitionMap, Strategy},
    Resolver, TableName,
};
use parser::{Node, PartitionBoundSyntax, PartitionDatumSyntax};
use sql_error::{Diagnostic, SqlState};

mod diagnostic;
mod options;

fn strategy(node: &Node, keys: &[Node]) -> error::Result<Strategy> {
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
            format!(
                "unrecognized partitioning strategy \"{}\"",
                String::from_utf8_lossy(other)
            ),
        )
        .at_offset(node.span().start)
        .into()),
    }
}

impl Session {
    pub(super) fn prepare_partition_key<'a>(
        &'a self,
        tx: &'a engine::Transaction,
        name: TableName<'a>,
        unlogged: bool,
        partition: Option<(&'a Node, &'a [Node])>,
    ) -> error::Result<Option<::ddl::PartitionKey<'a>>> {
        let Some((method, keys)) = partition else {
            return Ok(None);
        };
        if unlogged {
            return Err(Diagnostic::error(
                SqlState::INVALID_TABLE_DEFINITION,
                "partitioned tables cannot be unlogged",
            ).into());
        }
        let strategy = strategy(method, keys)?;
        Ok(Some(::ddl::PartitionKey {
            strategy,
            bind: Box::new(move |table| self.partition_keys(tx, name, table, strategy, keys)),
        }))
    }

    fn partition_keys(
        &self,
        tx: &engine::Transaction,
        name: TableName<'_>,
        table: &catalog_types::Table,
        strategy: Strategy,
        keys: &[Node],
    ) -> error::Result<Vec<catalog::partition::Key>> {
        // stage_parent has made the table's named row type visible in this transaction.
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
        let lookup = Binder::simple(resolver);
        let context = self
            .compile_settings()
            .binding(name.schema.as_bytes(), false);
        keys.iter()
            .enumerate()
            .map(|(i, node)| {
                let (node, collate, class) = node.partition_column().ok_or_else(sql_error::syntax)?;
                if let Some([column]) = node.column_path() {
                    let column = column.as_text();
                    let fail = |state, message| {
                        error::Error::from(
                            Diagnostic::error(state, message).at_offset(node.span().start),
                        )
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
                        format!(
                            "partition key column {} has pseudo-type {}",
                            i + 1,
                            ty.name()
                        ),
                    )
                };
                // An uncoerced string has no target type here. A row
                // constructor likewise has no named composite descriptor.
                if node.row_expression().is_some() {
                    return Err(pseudo(Oid::RECORD).into());
                }
                if node.literal().is_some_and(|v| {
                    matches!(
                        v.kind,
                        parser::LiteralKind::String | parser::LiteralKind::Null
                    )
                }) {
                    return Err(pseudo(Oid::UNKNOWN).into());
                }
                let expr = binding::bind_row_expression(
                    node,
                    table.clone(),
                    name.table.as_bytes(),
                    context,
                    &lookup,
                    query::RowExpressionKind::PartitionKey,
                )?;
                if let Some(ty) = expr
                    .sql_type()
                    .and_then(|t| t.builtin())
                    .filter(|ty| ty.pseudo())
                {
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
                        let mut report = Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION,
                            "cannot use generated column in partition key");
                        report.detail = Some(format!("Column \"{}\" is a generated column.",
                            std::str::from_utf8(&generated.name)?));
                        return Err(report.at_offset(node.span().start).into());
                    }
                }
                let mut logical = expr.sql_type().ok_or_else(sql_error::unsupported)?;
                if let Some(collate) = collate {
                    crate::ddl::resolve_collation(resolver, collate, &mut logical)?;
                }
                let ty = match logical.base_type().builtin() {
                    Some(ty) => ty,
                    None => {
                        resolver.composite_fields(logical.oid())?;
                        Oid::RECORD
                    }
                };
                let class = class.map(|name| crate::rows::table_name(crate::TableReference {
                    name: name.table.as_text(),
                    schema: name.schema.map(Node::as_text),
                })).transpose()?;
                let class = super::opclass::resolve_class(resolver, strategy.index_method(), ty, class)?;
                Ok(catalog::partition::Key { expression: expr, class, collation: logical.collation_oid() })
            })
            .collect()
    }

    pub(super) fn concurrent_detach(
        &mut self,
        parent: crate::TableReference<'_>,
        child: crate::TableReference<'_>,
    ) -> error::Result<crate::session::Reply> {
        if self.active.is_some() {
            return Err(Diagnostic::error(SqlState::ACTIVE_SQL_TRANSACTION,
                "ALTER TABLE ... DETACH CONCURRENTLY cannot run inside a transaction block").into());
        }
        // An interruption after this commit leaves a durable pending
        // link. FINALIZE re-enters exactly the same second transaction.
        let (parent_id, child_id) = self.with_statement(true, |session, access, writer, _, _| {
            let resolver = access.resolver()?;
            let name = crate::rows::table_name(parent)?;
            let parent = resolver.relation(name)?
                .ok_or_else(|| crate::diagnostic::missing_relation(name.table))?;
            if !parent.is_partitioned_table() {
                return Err(catalog::Error::UnsupportedAlter {
                    action: "DETACH PARTITION", relation: name.table.into(), kind: "tables",
                }.into());
            }
            let name = crate::rows::table_name(child)?;
            let child = resolver.relation(name)?
                .ok_or_else(|| crate::diagnostic::missing_relation(name.table))?;
            Ddl::in_transaction(session.instance.catalog()?, writer.engine.catalog_transaction(writer.tx))
                .as_role(catalog::Oid(session.execution_settings().current_role()))
                .begin_detach(parent.name(), child.name())
        })?;
        self.with_statement(true, |session, _, writer, _, _| {
            Ddl::in_transaction(session.instance.catalog()?, writer.engine.catalog_transaction(writer.tx))
                .as_role(catalog::Oid(session.execution_settings().current_role()))
                .finish_detach(parent_id, child_id)
        })?;
        Ok(crate::session::Reply::Command("ALTER TABLE", None))
    }

    pub(super) fn partition_command(
        &self,
        ddl: &Ddl<'_>,
        parent: TableName<'_>,
        target: TableName<'_>,
        action: Action<'_>,
        settings: &mut Option<Box<variables::SessionSettings>>,
        notices: &mut super::Notices,
    ) -> error::Result<()> {
        let tx = ddl.storage().transaction();
        let access = crate::rows::Access {
            memory: &self.memory,
            statement: None,
            path: self.search_path(),
            prepared: Some(&self.statements),
            cursors: Some(crate::session::cursor::View { sql: &self.activity.cursors, procedural: &self.portals }),
            commands: Some(&self.commands),
            settings: Some((self.config.as_ref(), self.execution_settings())),
            transaction_micros: Some(self.transaction_timestamp),
            statement_settings: None,
            bindings: Default::default(),
            common: &[], transition_tables: &[],
            owner: Some(tx),
            reads: None,
            instance: &self.instance,
            snapshot: self.instance.engine().catalog_snapshot(tx)?,
        };
        let resolver = access.resolver()?;
        let target = match action {
            Action::Create { .. } => resolver.creation_target(target)?,
            Action::Attach(_) | Action::Detach => target,
        };
        let attempt = super::super::AttemptSettings::from(settings.take());
        let functions = super::super::functions::Calls::new(self, &access).with_settings(&attempt);
        functions.evaluate(|eval| {
            let (node, create) = match action {
                Action::Create {
                    bound,
                    unlogged,
                    options,
                    storage,
                    partition,
                } => (bound, Some((unlogged, options, partition, storage))),
                Action::Attach(node) => (node, None),
                Action::Detach => return ddl.alter_partition(parent, target, |_| Ok(None)),
            };
            let bind = |map: &PartitionMap| {
                let lookup = Binder::simple(resolver);
                let context = self
                    .compile_settings()
                    .binding(parent.schema.as_bytes(), false);
                let eval_datum = |item: &Node, i: usize| {
                    let ty = map.key_type(i);
                    let value = binding::bind_scalar_expression(item, context, &lookup, binding::ScalarUse::PartitionBound)?;
                    if matches!(value, query::Expr::Null) {
                        return Ok(Datum::Null);
                    }
                    let assigned = binding::assignment_expression(&lookup, value, ty)
                        .map_err(|error| diagnostic::cast(error, map, i, item))?;
                    let program = codegen::row_expression(&assigned, &[])
                        .map_err(|_| sql_error::unsupported())?;
                    let result = program.evaluate_with_context(&[], eval)?;
                    Ok(Datum::from_value(&result)?)
                };
                bind_bound(node, map, target.table, eval_datum)
            };
            let result = if let Some((unlogged, options, partition, storage)) = create {
                ddl.create_partition(target, parent, unlogged, storage, bind, |schema, parent| {
                    let mut options = self.partition_options(target, resolver, schema, parent, options)?;
                    options.partition = self.prepare_partition_key(tx, target, unlogged, partition)?;
                    Ok(options)
                })
                .and_then(|merged| {
                    super::merged_constraints(notices, merged);
                    let keys = options.iter().filter_map(Node::foreign_key)
                        .map(|key| crate::ddl::definition::ForeignKey { inline: None, key }).collect();
                    self.add_foreign_keys(ddl, target, keys)
                })
            } else {
                ddl.alter_partition(parent, target, |map| bind(map).map(Some))
            };
            result.map_err(|error| diagnostic::partition(error, resolver, target.table, node))
        })?;
        *settings = attempt.take();
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Action<'a> {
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

fn bind_bound(
    node: &Node,
    map: &PartitionMap,
    child: &str,
    evaluate: impl Fn(&Node, usize) -> error::Result<Datum>,
) -> error::Result<Bound> {
    use PartitionBoundSyntax::*;
    let invalid = |message: &str| {
        error::Error::from(Diagnostic::error(
            SqlState::INVALID_TABLE_DEFINITION,
            message,
        ))
    };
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
            return Err(invalid(
                "a hash-partitioned table may not have a default partition",
            ))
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
                        return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                            format!("every bound following {label} must also be {label}"))
                            .at_offset(item.span().start).into());
                    }
                }
            }
            if !map.compare(&lower, &upper)?.is_lt() {
                return Err(diagnostic::empty_range(
                    child,
                    map,
                    &lower,
                    &upper,
                    lo[0].span().start,
                ));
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
            return Err(invalid(
                "modulus for hash partition must be an integer value greater than zero",
            ))
        }
        (Strategy::Hash, Hash(m, r)) if r >= m => {
            return Err(invalid(
                "remainder for hash partition must be less than modulus",
            ))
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
