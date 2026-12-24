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

//! SQL host for command execution. All work shares the current attempt's transaction.
use super::{Ddl, Notices, Session};
use ::ddl::command::{alter, definition, execute::*, CreateIndex, CreateTable};
use ::ddl::DropBehavior;
use parser::{Node, TableReference};

pub(super) struct Runtime<'a, 'db> {
    pub session: &'a Session,
    pub ddl: &'a Ddl<'db>,
    pub settings: &'a mut Option<Box<variables::SessionSettings>>,
    pub pending: &'a mut crate::rows::DeferredChecks,
    pub relations: &'a [crate::rows::CommonRows],
}

impl Effects for Runtime<'_, '_> {
    fn on_commit(&mut self, oid: catalog::Oid, action: parser::OnCommit) {
        self.pending.on_commit.push((oid, action));
    }
    fn fire_truncate(&mut self, oid: catalog::Oid, before: bool) -> error::Result<()> {
        self.session.fire_truncate(self.ddl.storage().transaction(), oid, before, self.pending)
    }
    fn role_password(&self, password: Option<Option<&str>>, notices: &mut Notices) -> error::Result<Option<Option<String>>> {
        self.session.role_password(password, notices)
    }
}

impl Expressions for Runtime<'_, '_> {
    fn validate_input(&self, value: String, ty: sql_types::Oid) -> error::Result<()> {
        crate::postgres_input(value, ty, -1).map(drop)
    }
    fn table(&self, target: TableReference<'_>) -> error::Result<catalog::Relation> {
        self.session.access_for(Some(self.ddl.storage().transaction()), None)?.table(target)
    }
    fn view_metadata(&self, relation: &catalog::ResolvedRelation<'_, '_>) -> error::Result<catalog_types::Table> {
        crate::rows::view_metadata(relation)
    }
    fn bind_row_expression(&self, name: catalog::TableName<'_>, resolver: catalog::Resolver<'_, '_>, table: catalog_types::Table, node: &Node, usage: ::ddl::ExpressionUse) -> error::Result<query::Expr> {
        self.session.bind_row_expression(name, resolver, table, node, usage)
    }
    fn resolve_types(&self, table: &CreateTable<'_>, resolver: catalog::Resolver<'_, '_>, bound: &mut definition::TableElements<'_>, schema: &str) -> error::Result<()> {
        crate::column_defaults::resolve_types(table, resolver, bound, self.session.compile_settings().binding(schema.as_bytes(), false))
    }
}

impl<'sql> Queries<crate::QuerySource<'sql>> for Runtime<'_, '_> {
    type Output = super::super::Reply;
    fn policy_query<'a>(&self, resolver: catalog::Resolver<'_, '_>, node: &'a Node, source: &'a [u8]) -> error::Result<query::Query<'a>> {
        let input = crate::QuerySource { node, source, settings: self.session.compile_settings() };
        let access = self.session.access_for(Some(self.ddl.storage().transaction()), None)?;
        Ok(crate::select::analyze_select(resolver, b"", input, crate::select::SelectPurpose::View, || Ok(&access))?.query)
    }
    fn create_view(&self, target: TableReference<'_>, columns: &[Node], query: crate::QuerySource<'sql>, replace: bool, options: &[catalog::RelationOption<'_>], notices: &mut Notices) -> error::Result<()> {
        self.session.create_view(self.ddl, target, columns, query, replace, options, notices)
    }
    fn refresh_materialized_view(&self, name: catalog::TableName<'_>, data: bool, concurrently: bool) -> error::Result<()> {
        self.session.refresh_materialized_view(self.ddl, name, data, concurrently)
    }
    fn create_as(&mut self, target: TableReference<'_>, query: crate::QuerySource<'sql>, aliases: &[Node], data: bool, materialized: bool, if_not_exists: bool, unlogged: bool, storage: &[catalog::RelationOption<'_>], explain: Option<parser::query::PgExplainOptions>, notices: &mut Notices) -> error::Result<Self::Output> {
        let mut output = explain.map(|options| (super::super::explain::plan_columns(options), Vec::new()));
        let rows = self.session.create_as(self.ddl, target, query, aliases, data, materialized, if_not_exists,
            unlogged, storage, notices, self.settings, self.relations, explain.zip(output.as_mut()))?;
        Ok(output.map(super::super::Reply::Plan).unwrap_or(super::super::Reply::Command("SELECT", Some(rows))))
    }
}

impl Routines for Runtime<'_, '_> {
    fn run_inline(&mut self, language: Option<&[u8]>, source: &[u8], span: parser::Span, notices: &mut Notices) -> error::Result<()> {
        let attempt = super::super::AttemptSettings::from(self.settings.take());
        let result = self.session.run_inline(self.ddl, language, source, notices, &attempt, self.pending);
        *self.settings = attempt.into_inner();
        result.map_err(|e| super::super::spi::locate_body(e, source, span))
    }
    fn call_procedure(&self, name: parser::TableNameSyntax<'_>, args: &[Node], notices: &mut Notices) -> error::Result<()> {
        self.session.call_procedure(name, args, notices)
    }
    fn trigger(&self, resolver: catalog::Resolver<'_, '_>, syntax: parser::StatementTrigger<'_>, notices: &mut Notices) -> error::Result<&'static str> {
        super::trigger::execute(self.session, self.ddl, resolver, syntax, notices)
    }
    fn function_ddl(&self, resolver: catalog::Resolver<'_, '_>, syntax: parser::FunctionSyntax<'_>, behavior: DropBehavior, notices: &mut Notices) -> error::Result<&'static str> {
        self.session.function_ddl(self.ddl, resolver, syntax, behavior, notices, None)
    }
    fn complete_fixed_type(&self, resolver: catalog::Resolver<'_, '_>, name: catalog::TableName<'_>, options: &[Node]) -> error::Result<()> {
        self.session.complete_fixed_type(self.ddl, resolver, name, options)
    }
}

impl Definitions for Runtime<'_, '_> {
    fn statistics(&self, command: parser::StatisticsCommand<'_>, notices: &mut Notices) -> error::Result<&'static str> {
        self.session.statistics(self.ddl, command, notices)
    }
    fn create_statement_rule(&self, rule: parser::StatementRuleSyntax<'_>) -> error::Result<()> {
        self.session.create_statement_rule(self.ddl, rule)
    }
    fn create_view_rule(&self, rule: parser::ViewRuleSyntax<'_>) -> error::Result<()> {
        self.session.create_view_rule(self.ddl, rule)
    }
    fn create_schema(&mut self, name: &str, if_absent: bool, elements: &[Node], source: &[u8], notices: &mut Notices) -> error::Result<()> {
        self.session.create_schema(self.ddl, name, if_absent, elements, source, notices, self.pending)
    }
    fn create_domain(&self, resolver: catalog::Resolver<'_, '_>, target: TableReference<'_>, base: &Node, attributes: &[Node]) -> error::Result<()> {
        self.session.create_domain(self.ddl, resolver, target, base, attributes)
    }
    fn alter_domain(&self, resolver: catalog::Resolver<'_, '_>, name: catalog::TableName<'_>, action: &Node, behavior: DropBehavior, notices: &mut Notices) -> error::Result<()> {
        self.session.alter_domain(self.ddl, resolver, name, action, behavior, notices)
    }
    fn alter_composite(&self, target: TableReference<'_>, actions: Vec<alter::AttributeAction<'_>>, notices: &mut Notices) -> error::Result<()> {
        self.session.alter_composite(self.ddl, target, actions, notices)
    }
    fn create_extension(&self, name: &str, schema: Option<&str>, if_absent: bool, notices: &mut Notices) -> error::Result<()> {
        let access = self.session.access_for(Some(self.ddl.storage().transaction()), None)?;
        super::extension::create(self.session, self.ddl, access.resolver()?, notices, name, schema, if_absent)
    }
    fn create_table(&self, table: CreateTable<'_>, notices: &mut Notices) -> error::Result<()> {
        self.session.create_table(self.ddl, self.ddl.storage().transaction(), table, notices, None)
    }
    fn alter_table(&mut self, target: TableReference<'_>, actions: alter::AlterTable<'_>, notices: &mut Notices) -> error::Result<()> {
        self.session.alter_table(self.ddl, target, actions, notices, self.settings)
    }
    fn create_partition(&mut self, parent: catalog::TableName<'_>, target: catalog::TableName<'_>, bound: &Node, unlogged: bool, options: &[Node], partition: Option<(&Node, &[Node])>, storage: &[catalog::RelationOption<'_>], notices: &mut Notices) -> error::Result<()> {
        self.session.partition_command(self.ddl, parent, target, super::partition::Action::Create {
            bound, unlogged, options, partition, storage
        }, self.settings, notices)
    }
    fn create_index(&self, index: CreateIndex<'_>, kind: ::ddl::IndexKind, notices: &mut Notices) -> error::Result<Option<catalog::Oid>> {
        self.session.create_index(self.ddl, index, kind, notices)
    }
}
