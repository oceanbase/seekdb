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

//! Keep the binding snapshot stable across settings changes in a nested utility.
use super::{column_changes::bind_default, Ddl, Session};
use crate::TableReference;
use ::ddl::command::alter::AlterTable;

impl Session {
    pub(super) fn alter_table(
        &self,
        ddl: &Ddl<'_>,
        table: TableReference<'_>,
        actions: AlterTable<'_>,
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
            settings: Some((self.config.as_ref(), effective)),
            statement_settings: None,
            bindings: Default::default(),
            common: &[],
            transition_tables: &[],
            owner: Some(tx),
            reads: None,
            instance: &self.instance,
            snapshot: self.instance.engine().catalog_snapshot(tx)?,
        };
        let resolver = access.resolver()?;

        let mut binding = Binding { session: self, ddl, access: &access, settings };
        ::ddl::command::alter_table::execute(ddl, &mut binding, resolver, table, actions, notices)
    }
}

struct Binding<'a, 'db> {
    session: &'a Session,
    ddl: &'a Ddl<'db>,
    access: &'a crate::rows::Access<'a>,
    settings: &'a mut Option<Box<variables::SessionSettings>>,
}

impl ::ddl::command::alter_table::Binding for Binding<'_, '_> {
    fn refresh(
        &mut self,
        table: TableReference<'_>,
        actions: AlterTable<'_>,
        notices: &mut super::Notices,
    ) -> error::Result<()> {
        self.session.alter_table(self.ddl, table, actions, notices, self.settings)
    }
    fn partition(
        &mut self,
        owner: catalog::TableName<'_>,
        child: catalog::TableName<'_>,
        action: super::partition::Action<'_>,
        notices: &mut super::Notices,
    ) -> error::Result<()> {
        self.session.partition_command(self.ddl, owner, child, action, self.settings, notices)
    }
    fn bind_default(
        &self,
        def: &catalog_types::column_history::ColumnDefinition,
        resolver: catalog::Resolver<'_, '_>,
        owner: catalog::TableName<'_>,
        value: Option<&parser::Node>,
    ) -> error::Result<Option<Vec<u8>>> {
        let context = self.session.compile_settings().binding(owner.schema.as_bytes(), false);
        bind_default(def, resolver, context, owner.table, value)
    }
    fn plan_batch(
        &mut self,
        relation: &catalog::ResolvedRelation<'_, '_>,
        expected: catalog::RelationVersion,
        actions: AlterTable<'_>,
        notices: &mut super::Notices,
    ) -> error::Result<()> {
        self.session.plan_alter_commands(
            self.ddl,
            self.access,
            relation,
            expected,
            actions,
            notices,
            self.settings,
        )
    }
    fn exclusion(
        &self,
        index: ::ddl::command::CreateIndex<'_>,
        timing: catalog::ConstraintTiming,
        notices: &mut super::Notices,
    ) -> error::Result<()> {
        self.session.create_index(self.ddl, index, ::ddl::IndexKind::Exclusion(timing), notices).map(drop)
    }
}
