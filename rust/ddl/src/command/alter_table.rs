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

//! Resolve a target once. Batch changes bind against locked descriptors and publish one layout.
use super::{
    alter::{AlterTable, AlterTableCmd as Cmd},
    ColumnChange, CreateIndex, Ddl, Notices,
};
use parser::{Node, TableReference};

#[derive(Clone, Copy)]
pub enum Partition<'a> {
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

pub trait Binding {
    fn refresh(
        &mut self,
        table: TableReference<'_>,
        actions: AlterTable<'_>,
        notices: &mut Notices,
    ) -> error::Result<()>;
    fn partition(
        &mut self,
        owner: catalog::TableName<'_>,
        child: catalog::TableName<'_>,
        action: Partition<'_>,
        notices: &mut Notices,
    ) -> error::Result<()>;
    fn bind_default(
        &self,
        def: &catalog_types::column_history::ColumnDefinition,
        resolver: catalog::Resolver<'_, '_>,
        owner: catalog::TableName<'_>,
        value: Option<&Node>,
    ) -> error::Result<Option<Vec<u8>>>;
    fn plan_batch(
        &mut self,
        relation: &catalog::ResolvedRelation<'_, '_>,
        expected: catalog::RelationVersion,
        actions: AlterTable<'_>,
        notices: &mut Notices,
    ) -> error::Result<()>;
    fn exclusion(
        &self,
        index: CreateIndex<'_>,
        timing: catalog::ConstraintTiming,
        notices: &mut Notices,
    ) -> error::Result<()>;
}

pub fn execute(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    binding: &mut impl Binding,
    resolver: catalog::Resolver<'_, '_>,
    table: TableReference<'_>,
    mut actions: AlterTable<'_>,
    notices: &mut Notices,
) -> error::Result<()> {
    let Some(relation) = resolver.relation(super::table_name(table)?)? else {
        if actions.if_exists {
            super::missing_relation(notices, table.name);
            return Ok(());
        }
        return Err(sql_error::missing_relation(std::str::from_utf8(table.name)?));
    };

    if actions.origin == super::alter::AlterOrigin::View && !relation.is_view() {
        return Err(catalog::Error::WrongObjectType.into());
    }
    if relation.is_system() {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::INSUFFICIENT_PRIVILEGE,
            format!(r#"permission denied: "{}" is a system catalog"#, relation.name().table),
        )
        .into());
    }
    if relation.is_view() {
        for cmd in &actions.commands {
            let action = match cmd {
                Cmd::TriggerMode(change) => {
                    use sql_types::postgres::TriggerMode::*;
                    match (change.mode, change.name, change.user_only) {
                        (Always, ..) => "ENABLE ALWAYS TRIGGER",
                        (Replica, ..) => "ENABLE REPLICA TRIGGER",
                        (Origin, Some(_), _) => "ENABLE TRIGGER",
                        (Origin, None, true) => "ENABLE TRIGGER USER",
                        (Origin, None, false) => "ENABLE TRIGGER ALL",
                        (Disabled, Some(_), _) => "DISABLE TRIGGER",
                        (Disabled, None, true) => "DISABLE TRIGGER USER",
                        (Disabled, None, false) => "DISABLE TRIGGER ALL",
                    }
                }
                Cmd::Column(ColumnChange::NotNull(_, true)) => "ALTER COLUMN ... SET NOT NULL",
                Cmd::Column(ColumnChange::NotNull(_, false)) => "ALTER COLUMN ... DROP NOT NULL",
                Cmd::Column(ColumnChange::Drop { .. }) => "DROP COLUMN",
                _ => continue,
            };
            return Err(catalog::Error::UnsupportedAlter {
                action,
                relation: relation.name().table.into(),
                kind: "views",
            }
            .into());
        }
    }
    let expected = catalog::RelationVersion { oid: relation.oid(), revision: relation.revision()? };
    let owner = relation.name();
    // Renames and namespace moves preserve pending events by OID.
    if !matches!(
        actions.commands.as_slice(),
        [Cmd::Rename { .. }
            | Cmd::RenameConstraint { .. }
            | Cmd::SetSchema(_)
            | Cmd::Column(ColumnChange::Rename(..))]
    ) {
        ddl.check_relation_use(expected.oid, owner.table, "ALTER TABLE")?;
    }
    // Trigger switches belong to the final ALTER pass. Apply each
    // against a fresh catalog snapshot under the same transaction.
    let mut switches = Vec::new();
    actions.commands.retain(|cmd| match cmd {
        Cmd::TriggerMode(change) => {
            switches.push(*change);
            false
        }
        _ => true,
    });
    if !switches.is_empty() {
        if !actions.commands.is_empty() {
            binding.refresh(table, actions, notices)?;
        }
        for change in switches {
            ddl.alter_trigger_mode(owner, change)?;
        }
        return Ok(());
    }
    if actions.origin != super::alter::AlterOrigin::Composite && relation.of_type().is_some() {
        for cmd in &actions.commands {
            let message = match cmd {
                Cmd::Column(ColumnChange::Add { .. }) => "cannot add column to typed table",
                Cmd::Column(ColumnChange::Drop { .. }) => "cannot drop column from typed table",
                Cmd::Column(ColumnChange::Rename(..)) => "cannot rename column of typed table",
                Cmd::Column(ColumnChange::Type { .. }) => "cannot alter column type of typed table",
                _ => continue,
            };
            return Err(catalog::Error::TypedTable(message.to_owned()).into());
        }
    }
    let text = |s| std::str::from_utf8(s).map_err(|_| sql_error::syntax());
    // Single-command operations have their own lock and publication
    // protocols. Mixed statements always bind against the new layout.
    if actions.commands.len() > 1
        && actions.commands.iter().all(|c| matches!(c, Cmd::Inheritance { .. } | Cmd::NotNullInheritance(..)))
    {
        // Refresh the catalog snapshot after each membership change.
        // The enclosing ALTER statement owns the transaction.
        for command in std::mem::take(&mut actions.commands) {
            binding.refresh(
                table,
                AlterTable {
                    origin: actions.origin,
                    only: actions.only,
                    if_exists: actions.if_exists,
                    commands: vec![command],
                },
                notices,
            )?;
        }
        return Ok(());
    }
    match actions.commands.as_slice() {
        [Cmd::Rename { to, index }] => {
            let target = text(to)?;
            if relation.is_view() {
                return ddl.alter_view(owner, catalog::ViewChange::Rename(target));
            }
            if relation.is_index() {
                return ddl.rename_index(owner, expected, target, *index);
            }
            return ddl.rename_table(owner, catalog::TableName { schema: owner.schema, table: target }).map_err(
                |error| match error.downcast_ref() {
                    Some(catalog::Error::TableExists) => catalog::Error::DuplicateRelation(target.into()).into(),
                    _ => error,
                },
            );
        }
        [Cmd::RenameConstraint { from, to, only }] => {
            return ddl.rename_constraint(owner, expected, text(from)?, text(to)?, *only);
        }
        [Cmd::SetSchema(schema)] => return ddl.transfer(catalog::SchemaObject::Table(owner, expected), schema),
        [Cmd::OfType(ty)] => {
            let source = ty.map(|ty| super::execute::type_source(resolver, ty)).transpose()?;
            return ddl.set_typed_table(owner, expected, source);
        }
        [Cmd::Owner(name)] => return ddl.change_owner(owner, expected, text(name)?),
        [Cmd::Cluster(index)] => return ddl.set_cluster_index(owner, expected, *index),
        [Cmd::SetPersistence(unlogged)] => return ddl.set_persistence(owner, *unlogged),
        [Cmd::Options(..)] if relation.is_partitioned_table() => {
            return Err(super::partition_options_error());
        }
        [Cmd::Options(reset, nodes)] => {
            let changes = super::bind_alter_options(nodes, *reset, relation.is_view())?;
            return if relation.is_view() {
                ddl.alter_view_options(owner, &changes)
            } else {
                ddl.alter_options(owner, &changes)
            };
        }
        [Cmd::Inheritance { parent, detach }] => {
            return ddl.alter_inheritance(owner, expected, ddl.lookup_name(*parent)?, *detach);
        }
        [Cmd::Partition { child, action }] => {
            use parser::PartitionAction;
            use Partition as Action;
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
            let name = super::table_name(*child)?;
            let child = resolver.relation(name)?.ok_or_else(|| sql_error::missing_relation(name.table))?;
            return binding.partition(
                owner,
                child.name(),
                match action {
                    PartitionAction::Attach(bound) => Action::Attach(bound),
                    PartitionAction::Detach => Action::Detach,
                    PartitionAction::Finalize => return ddl.finish_detach(relation.oid(), child.oid()),
                    PartitionAction::Concurrent => {
                        return Err(sql_error::Diagnostic::error(
                            sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                            "ALTER TABLE ... DETACH CONCURRENTLY cannot run inside a transaction block",
                        )
                        .into())
                    }
                },
                notices,
            );
        }
        [Cmd::Column(ColumnChange::Rename(from, to))] => {
            super::check_column_name(to)?;
            return ddl.rename_column(owner, expected, text(from)?, text(to)?, actions.only);
        }
        [Cmd::Column(ColumnChange::Default(column, value))] => {
            return ddl.alter_default(owner, expected, text(column)?, |def| {
                binding.bind_default(def, resolver, owner, *value)
            });
        }
        _ => {}
    }
    let mut attributes = Vec::new();
    let mut exclusions = Vec::new();
    actions.commands = actions
        .commands
        .into_iter()
        .filter_map(|command| match command {
            Cmd::Attribute(change) => {
                attributes.push(change);
                None
            }
            Cmd::Exclude(index) => {
                exclusions.push(index);
                None
            }
            other => Some(other),
        })
        .collect();
    if !actions.commands.is_empty() {
        binding.plan_batch(&relation, expected, actions, notices).map_err(|error| {
            if matches!(error.downcast_ref(), Some(catalog::Error::MultiplePrimaryKeys)) {
                return sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_TABLE_DEFINITION,
                    format!(r#"multiple primary keys for table "{}" are not allowed"#, owner.table),
                )
                .into();
            }
            error
        })?;
    }
    // Index expressions must bind against the final ALTER TYPE layout.
    for mut index in exclusions {
        index.schema = Some(owner.schema.as_bytes());
        let timing = super::foreign_key::timing(index.timing);
        binding.exclusion(index, timing, notices)?;
    }
    if !attributes.is_empty() {
        ddl.alter_attribute_settings(owner, expected.oid, &attributes)?;
        for _ in attributes
            .iter()
            .filter(|item| matches!(item.setting, catalog::AttributeSetting::Statistics(n) if n > 10000))
        {
            notices.warning(
                sql_error::SqlState::INVALID_PARAMETER_VALUE,
                "lowering statistics target to 10000".into(),
            );
        }
    }
    Ok(())
}
