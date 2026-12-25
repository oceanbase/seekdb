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
    partition::Strategy,
    Resolver, TableName,
};
use parser::{Node, PartitionAction};
use sql_error::{Diagnostic, SqlState};

mod bound;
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
            let class = class.map(|name| binding::declaration::table_name(name.into())).transpose()?;
            let class = binding::declaration::resolve_operator_class(resolver, strategy.index_method(), ty, class)?;
            Ok(catalog::partition::Key { expression: expr, class, collation: logical.collation_oid() })
        })
        .collect()
}

pub(crate) const DETACH_IN_TRANSACTION: &str =
    "ALTER TABLE ... DETACH CONCURRENTLY cannot run inside a transaction block";

pub struct ConcurrentDetach<'sql> {
    pub(crate) parent: TableReference<'sql>,
    pub(crate) child: TableReference<'sql>,
}

/// The first transaction fixes both identities before the session releases locks.
pub struct PendingDetach {
    parent: catalog::Oid,
    child: catalog::Oid,
}

impl ConcurrentDetach<'_> {
    pub fn begin(
        &self,
        ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
        resolver: Resolver<'_, '_>,
    ) -> error::Result<PendingDetach> {
        let parent = crate::table::relation::require(resolver, self.parent)?;
        if !parent.is_partitioned_table() {
            return Err(catalog::Error::UnsupportedAlter {
                action: "DETACH PARTITION",
                relation: parent.name().table.into(),
                kind: "tables",
            }
            .into());
        }
        let child = crate::table::relation::require(resolver, self.child)?;
        ddl.execute(|catalog| {
            let (parent, child) = catalog.begin_detach(parent.name(), child.name())?;
            Ok(PendingDetach { parent, child })
        })
    }
}

impl PendingDetach {
    /// A statement retry in the second transaction reuses the original OIDs.
    pub fn finish(&self, ddl: &Ddl<'_, impl catalog_storage::SchemaChange>) -> error::Result<()> {
        ddl.execute(|catalog| {
            for leaf in catalog.finish_detach(self.parent, self.child)?.into_tables() {
                let table = leaf.table();
                ddl.storage.stage_revision(table.tablet, table.revision)?;
            }
            Ok(())
        })
    }
}

pub(crate) struct CreatePartition<'sql> {
    pub(crate) target: TableReference<'sql>,
    pub(crate) on_commit: parser::OnCommit,
    parent: TableReference<'sql>,
    bound: &'sql Node,
    unlogged: bool,
    storage: Vec<catalog::RelationOption<'sql>>,
    options: &'sql [Node],
    partition: Option<(&'sql Node, &'sql [Node])>,
}

impl<'sql> CreatePartition<'sql> {
    pub(crate) fn parse(node: &'sql Node) -> error::Result<Self> {
        use crate::table::create;
        let (child, parent, bound, unlogged, temporary, options) = node.create_partition().ok_or_else(sql_error::syntax)?;
        create::check_column_overrides(options, "partitions")?;
        let on_commit = node.on_commit();
        create::check_on_commit(&child, temporary, on_commit)?;
        let partition = node.partition_by();
        Ok(Self {
            on_commit,
            storage: crate::table::options::bind(node.partition_storage(), false, partition.is_some())?,
            partition,
            options,
            unlogged,
            target: create::table_target(child, temporary, unlogged)?,
            parent: parent.into(),
            bound,
        })
    }

    pub(crate) fn execute(
        &self,
        ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
        runtime: &impl Execution,
        notices: &mut Notices,
    ) -> error::Result<catalog::Oid> {
        let parent = ddl.lookup_name(self.parent)?;
        let access = runtime.access()?;
        let resolver = access.resolver()?;
        let target = resolver.creation_target(binding::declaration::table_name(self.target)?)?;
        let bind = |map: &catalog::partition::PartitionMap| {
            bound::bind(self.bound, map, target.table, &access, resolver, runtime.binding(parent.schema))
        };
        ddl.create_partition(target, parent, self.unlogged, &self.storage, bind, |schema, inherited| {
            let mut options = options::bind(runtime, resolver, target, schema, inherited, self.options)?;
            options.partition = prepare_key(runtime, target, self.unlogged, self.partition)?;
            Ok(options)
        })
        .and_then(|(oid, merged)| {
            crate::notices::merged_constraints(notices, merged);
            let keys = self.options.iter().filter_map(Node::foreign_key)
                .map(|key| crate::table::definition::ForeignKey { inline: None, key }).collect();
            ddl.add_foreign_keys(target, keys)?;
            Ok(oid)
        })
        .map_err(|error| diagnostic::partition(error, resolver, target.table, self.bound))
    }
}

pub(crate) fn alter(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    runtime: &impl Execution,
    access: &impl StatementAccess,
    relation: &catalog::ResolvedRelation<'_, '_>,
    child: TableReference<'_>,
    action: PartitionAction<'_>,
) -> error::Result<()> {
    let owner = relation.name();
    if !relation.is_partitioned_table() {
        if relation.is_partitioned_index() && matches!(action, PartitionAction::Attach(_)) {
            return Err(catalog::Error::WrongRelationKind(owner.table.into(), "partitioned table").into());
        }
        return Err(catalog::Error::UnsupportedAlter {
            action: match action {
                PartitionAction::Attach(_) => "ATTACH PARTITION",
                PartitionAction::Finalize => "DETACH PARTITION ... FINALIZE",
                _ => "DETACH PARTITION",
            },
            relation: owner.table.into(),
            kind: if relation.is_partitioned_index() {
                "partitioned indexes"
            } else if relation.is_index() {
                "indexes"
            } else {
                "tables"
            },
        }
        .into());
    }
    let resolver = access.resolver()?;
    let child = crate::table::relation::require(resolver, child)?;
    match action {
        PartitionAction::Attach(node) => {
            let target = child.name();
            ddl.alter_partition(owner, target, |map| {
                bound::bind(node, map, target.table, access, resolver, runtime.binding(owner.schema)).map(Some)
            }).map_err(|error| diagnostic::partition(error, resolver, target.table, node))
        }
        PartitionAction::Detach => ddl.alter_partition(owner, child.name(), |_| Ok(None)),
        PartitionAction::Finalize => PendingDetach { parent: relation.oid(), child: child.oid() }.finish(ddl),
        PartitionAction::Concurrent => Err(Diagnostic::error(SqlState::ACTIVE_SQL_TRANSACTION, DETACH_IN_TRANSACTION).into()),
    }
}
