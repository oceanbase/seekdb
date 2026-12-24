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
        env: &crate::session::environment::Environment<'_>,
    ) -> error::Result<()> {
        let access = env.access()?;
        let resolver = access.resolver()?;

        let mut binding = Binding { session: self, ddl, access: &access, env };
        ::ddl::command::alter_table::execute(ddl, &mut binding, resolver, table, actions, notices)
    }
}

struct Binding<'a, 'db> {
    session: &'a Session,
    ddl: &'a Ddl<'db>,
    access: &'a crate::rows::Access<'a>,
    env: &'a crate::session::environment::Environment<'db>,
}

impl ::ddl::command::alter_table::Binding for Binding<'_, '_> {
    fn refresh(
        &mut self,
        table: TableReference<'_>,
        actions: AlterTable<'_>,
        notices: &mut super::Notices,
    ) -> error::Result<()> {
        self.session.alter_table(self.ddl, table, actions, notices, self.env)
    }
    fn partition(
        &mut self,
        owner: catalog::TableName<'_>,
        child: catalog::TableName<'_>,
        action: super::partition::Action<'_>,
        notices: &mut super::Notices,
    ) -> error::Result<()> {
        self.session.partition_command(self.ddl, owner, child, action, self.env, notices)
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
        )
    }
    fn exclusion(
        &self,
        index: ::ddl::command::CreateIndex<'_>,
        timing: catalog::ConstraintTiming,
        notices: &mut super::Notices,
    ) -> error::Result<()> {
        self.session.create_index(self.ddl, index, ::ddl::IndexKind::Exclusion(timing), notices, self.env).map(drop)
    }
}
