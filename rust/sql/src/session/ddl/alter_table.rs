// Copyright (c) 2025 OceanBase.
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

//! Resolve the target once and dispatch standalone operations. The batch
//! path binds against locked descriptors and publishes a single layout.
use super::{column_changes::bind_default, Ddl, Session};
use crate::ddl::alter::{AlterTable, AlterTableCmd as Cmd};
use crate::{ColumnChange, TableReference};

impl Session {
    pub(super) fn alter_table(
        &self,
        ddl: &Ddl<'_>,
        table: TableReference<'_>,
        mut actions: AlterTable<'_>,
        notices: &mut super::Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
    ) -> error::Result<()> {
        // Trigger utilities can run with the transaction owned by the
        // enclosing statement rather than the session's active slot.
        let tx = ddl.storage().transaction();
        // A nested utility can follow set_config in the same PL statement.
        // Keep its binding snapshot stable if the ALTER changes settings.
        let current = settings.clone();
        let effective = current.as_deref().unwrap_or_else(|| self.execution_settings());
        let access = crate::rows::Access {
            memory: &self.memory,
            statement: None,
            path: self.path_for(effective),
            prepared: Some(&self.statements),
            cursors: Some(crate::session::cursor::View { sql: &self.activity.cursors, procedural: &self.portals }),
            commands: Some(&self.commands),
            settings: Some((self.config.as_ref(), effective)),
            statement_settings: None,
            bindings: Default::default(),
            common: &[], transition_tables: &[],
            owner: Some(tx),
            reads: None,
            instance: &self.instance,
            snapshot: self.instance.engine().catalog_snapshot(tx)?,
        };
        let resolver = access.resolver()?;
        let Some(relation) = resolver.relation(crate::rows::table_name(table)?)? else {
            if actions.if_exists {
                super::missing_relation(notices, table.name);
                return Ok(());
            }
            return Err(crate::diagnostic::missing_relation(std::str::from_utf8(table.name)?));
        };

        if actions.origin == crate::ddl::alter::AlterOrigin::View && !relation.is_view() {
            return Err(catalog::Error::WrongObjectType.into());
        }
        if relation.is_system() {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::INSUFFICIENT_PRIVILEGE,
                format!(r#"permission denied: "{}" is a system catalog"#, relation.name().table)).into());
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
                }.into());
            }
        }
        let expected = catalog::RelationVersion {
            oid: relation.oid(),
            revision: relation.revision()?,
        };
        let owner = relation.name();
        // Renames and namespace moves preserve pending events by OID.
        if !matches!(actions.commands.as_slice(),
            [Cmd::Rename { .. } | Cmd::RenameConstraint { .. } | Cmd::SetSchema(_)
                | Cmd::Column(ColumnChange::Rename(..))])
        {
            ddl.check_relation_use(expected.oid, owner.table, "ALTER TABLE")?;
        }
        // Trigger switches belong to the final ALTER pass. Apply each
        // against a fresh catalog snapshot under the same transaction.
        let mut switches = Vec::new();
        actions.commands.retain(|cmd| match cmd {
            Cmd::TriggerMode(change) => { switches.push(*change); false },
            _ => true,
        });
        if !switches.is_empty() {
            if !actions.commands.is_empty() {
                self.alter_table(ddl, table, actions, notices, settings)?;
            }
            for change in switches {
                ddl.alter_trigger_mode(owner, change)?;
            }
            return Ok(());
        }
        if actions.origin != crate::ddl::alter::AlterOrigin::Composite && relation.of_type().is_some() {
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
        if actions.commands.len() > 1 && actions.commands.iter().all(|c|
            matches!(c, Cmd::Inheritance { .. } | Cmd::NotNullInheritance(..))) {
            // Refresh the catalog snapshot after each membership change.
            // The enclosing ALTER statement owns the transaction.
            for command in std::mem::take(&mut actions.commands) {
                self.alter_table(ddl, table, AlterTable {
                    origin: actions.origin, only: actions.only, if_exists: actions.if_exists,
                    commands: vec![command],
                }, notices, settings)?;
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
                return ddl.rename_table(owner, catalog::TableName { schema: owner.schema, table: target })
                    .map_err(|error| match error.downcast_ref() {
                        Some(catalog::Error::TableExists) => catalog::Error::DuplicateRelation(target.into()).into(),
                        _ => error,
                    });
            }
            [Cmd::RenameConstraint { from, to, only }] => {
                return ddl.rename_constraint(owner, expected, text(from)?, text(to)?, *only);
            }
            [Cmd::SetSchema(schema)] => return ddl.transfer(catalog::SchemaObject::Table(owner, expected), schema),
            [Cmd::OfType(ty)] => {
                let source = ty.map(|ty| super::composite::type_source(resolver, ty)).transpose()?;
                return ddl.set_typed_table(owner, expected, source);
            }
            [Cmd::Owner(name)] => return ddl.change_owner(owner, expected, text(name)?),
            [Cmd::ReplicaIdentity(identity)] => return ddl.set_replica_identity(owner, expected, *identity),
            [Cmd::Cluster(index)] => return ddl.set_cluster_index(owner, expected, *index),
            [Cmd::SetPersistence(unlogged)] => return ddl.set_persistence(owner, *unlogged),
            [Cmd::Options(..)] if relation.is_partitioned_table() => {
                return Err(crate::ddl::partition_options_error());
            }
            [Cmd::Options(reset, nodes)] => {
                let changes = crate::ddl::bind_alter_options(nodes, *reset, relation.is_view())?;
                return if relation.is_view() {
                    ddl.alter_view_options(owner, &changes)
                } else {
                    ddl.alter_options(owner, &changes)
                };
            }
            [Cmd::Inheritance { parent, detach }] => {
                return ddl.alter_inheritance(owner, expected, self.lookup_name(tx, *parent)?, *detach);
            }
            [Cmd::Partition { child, action }] => {
                use parser::PartitionAction;
                use super::partition::Action;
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
                        kind: if relation.is_partitioned_index() { "partitioned indexes" }
                            else if relation.is_index() { "indexes" } else { "tables" },
                    }.into());
                }
                let name = crate::rows::table_name(*child)?;
                let child = resolver.relation(name)?.ok_or_else(|| crate::diagnostic::missing_relation(name.table))?;
                return self.partition_command(
                    ddl,
                    owner,
                    child.name(),
                    match action {
                        PartitionAction::Attach(bound) => Action::Attach(bound),
                        PartitionAction::Detach => Action::Detach,
                        PartitionAction::Finalize => return ddl.finish_detach(relation.oid(), child.oid()),
                        PartitionAction::Concurrent => return Err(sql_error::Diagnostic::error(
                            sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                            "ALTER TABLE ... DETACH CONCURRENTLY cannot run inside a transaction block",
                        ).into()),
                    },
                    settings,
                    notices,
                );
            }
            [Cmd::Column(ColumnChange::Rename(from, to))] => {
                crate::ddl::check_column_name(to)?;
                return ddl.rename_column(owner, expected, text(from)?, text(to)?, actions.only);
            }
            [Cmd::Column(ColumnChange::Default(column, value))] => {
                let context = self
                    .compile_settings()
                    .binding(owner.schema.as_bytes(), false);
                return ddl.alter_default(owner, expected, text(column)?, |def| {
                    bind_default(def, resolver, context, owner.table, *value)
                });
            }
            _ => {}
        }
        let mut attributes = Vec::new();
        let mut exclusions = Vec::new();
        actions.commands = actions.commands.into_iter().filter_map(|command| match command {
            Cmd::Attribute(change) => { attributes.push(change); None }
            Cmd::Exclude(index) => { exclusions.push(index); None }
            other => Some(other),
        }).collect();
        if !actions.commands.is_empty() {
            self.plan_alter_commands(
                ddl, &access, &relation, expected, actions, notices, settings,
            ).map_err(|error| {
                if matches!(error.downcast_ref(), Some(catalog::Error::MultiplePrimaryKeys)) {
                    return sql_error::Diagnostic::error(
                        sql_error::SqlState::INVALID_TABLE_DEFINITION,
                        format!(r#"multiple primary keys for table "{}" are not allowed"#, owner.table),
                    ).into();
                }
                error
            })?;
        }
        // Index expressions must bind against the final ALTER TYPE layout.
        for mut index in exclusions {
            index.schema = Some(owner.schema.as_bytes());
            let timing = super::foreign_key::timing(index.timing);
            self.create_index(ddl, index, ::ddl::IndexKind::Exclusion(timing), notices)?;
        }
        if !attributes.is_empty() {
            ddl.alter_attribute_settings(owner, expected.oid, &attributes)?;
            for _ in attributes.iter().filter(|item|
                matches!(item.setting, catalog::AttributeSetting::Statistics(n) if n > 10000)) {
                notices.warning(sql_error::SqlState::INVALID_PARAMETER_VALUE,
                    "lowering statistics target to 10000".into());
            }
        }
        Ok(())
    }
}
