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
    pub env: &'a crate::session::environment::Environment<'db>,
    pub ddl: &'a Ddl<'db>,
    pub pending: &'a mut crate::rows::DeferredChecks,
}

impl Effects for Runtime<'_, '_> {
    fn on_commit(&mut self, oid: catalog::Oid, action: parser::OnCommit) {
        self.pending.on_commit.push((oid, action));
    }
    fn fire_truncate(&mut self, oid: catalog::Oid, before: bool) -> error::Result<()> {
        self.env.session.fire_truncate(self.env.tx, oid, before, self.pending)
    }
    fn role_password(
        &self,
        password: Option<Option<&str>>,
        notices: &mut Notices,
    ) -> error::Result<Option<Option<String>>> {
        self.env.session.role_password(password, notices)
    }
}

impl Expressions for Runtime<'_, '_> {
    fn with_resolver<T>(
        &self,
        bind: impl FnOnce(catalog::Resolver<'_, '_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let access = self.env.access()?;
        bind(access.resolver()?)
    }
    fn write_target<'a>(&self, action: &'a Node) -> error::Result<(TableReference<'a>, catalog::TriggerEvent)> {
        let target = binding::write_target(action).ok_or_else(sql_error::unsupported)?;
        let event = match target.kind {
            crate::WriteKind::Insert => catalog::TriggerEvent::Insert,
            crate::WriteKind::Update => catalog::TriggerEvent::Update,
            crate::WriteKind::Delete => catalog::TriggerEvent::Delete,
        };
        Ok(((&target.source).into(), event))
    }
    fn rule_key(&self, relation: &catalog::Relation, id: u64, insert: bool) -> bool {
        if insert {
            (crate::write::PrimaryKeyLookup { column: id, value: 0 }).index(relation).is_some()
        } else {
            crate::write::unique_rule_key(relation, id)
        }
    }
    fn stored_domain_predicate(
        &self,
        name: catalog::TableName<'_>,
        resolver: catalog::Resolver<'_, '_>,
        ty: &sql_types::SqlType,
        sql: &str,
    ) -> error::Result<query::Expr> {
        let syntax = crate::statement::parse_stored_expression(sql, Session::compile_settings_for(self.env.settings()))?;
        self.env.session.bind_domain_predicate(name, resolver, ty, syntax.root())
    }
    fn validate_default(&self, value: &query::Expr, ty: &sql_types::SqlType, literal: bool) -> error::Result<()> {
        let program = codegen::default_assignment(value, ty.clone()).map_err(|_| sql_error::unsupported())?;
        if literal {
            program.evaluate(&[])?;
        }
        Ok(())
    }
    fn bind_domain_predicate(
        &self,
        name: catalog::TableName<'_>,
        resolver: catalog::Resolver<'_, '_>,
        ty: &sql_types::SqlType,
        expression: &Node,
    ) -> error::Result<query::Expr> {
        self.env.session.bind_domain_predicate(name, resolver, ty, expression)
    }
    fn validate_input(&self, value: String, ty: sql_types::Oid) -> error::Result<()> {
        crate::postgres_input(value, ty, -1).map(drop)
    }
    fn table(&self, target: TableReference<'_>) -> error::Result<catalog::Relation> {
        self.env.access()?.table(target)
    }
    fn view_metadata(&self, relation: &catalog::ResolvedRelation<'_, '_>) -> error::Result<catalog_types::Table> {
        crate::rows::view_metadata(relation)
    }
    fn bind_row_expression(
        &self,
        name: catalog::TableName<'_>,
        resolver: catalog::Resolver<'_, '_>,
        table: catalog_types::Table,
        node: &Node,
        usage: ::ddl::ExpressionUse,
    ) -> error::Result<query::Expr> {
        self.env.session.bind_row_expression(name, resolver, table, node, usage)
    }
    fn resolve_types(
        &self,
        table: &CreateTable<'_>,
        resolver: catalog::Resolver<'_, '_>,
        bound: &mut definition::TableElements<'_>,
        schema: &str,
    ) -> error::Result<()> {
        crate::column_defaults::resolve_types(
            table,
            resolver,
            bound,
            Session::compile_settings_for(self.env.settings()).binding(schema.as_bytes(), false),
        )
    }
}

impl<'sql> Queries<'sql, crate::QuerySource<'sql>> for Runtime<'_, '_> {
    type Output = super::super::Reply;
    fn analyze_view(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        query: crate::QuerySource<'sql>,
    ) -> error::Result<query::Query<'sql>> {
        let access = self.env.access()?;
        Ok(crate::select::analyze_select(resolver, b"", query, crate::select::SelectPurpose::View, || {
            Ok(&access)
        })?
        .query)
    }
    fn query_source(&self, node: &'sql Node, source: &'sql [u8]) -> crate::QuerySource<'sql> {
        crate::QuerySource { node, source, settings: Session::compile_settings_for(self.env.settings()) }
    }
    fn nested(&mut self, command: crate::DdlStatement<'sql>, notices: &mut Notices) -> error::Result<()> {
        self.env.session.stage_utility(self.env.tx, command, notices, self.env.attempt, self.pending, self.env.transitions)?;
        Ok(())
    }
    fn policy_query<'a>(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        node: &'a Node,
        source: &'a [u8],
    ) -> error::Result<query::Query<'a>> {
        let input = crate::QuerySource { node, source, settings: Session::compile_settings_for(self.env.settings()) };
        let access = self.env.access()?;
        Ok(crate::select::analyze_select(resolver, b"", input, crate::select::SelectPurpose::View, || {
            Ok(&access)
        })?
        .query)
    }
    fn refresh_materialized_view(
        &self,
        name: catalog::TableName<'_>,
        data: bool,
        concurrently: bool,
    ) -> error::Result<()> {
        self.env.session.refresh_materialized_view(self.ddl, name, data, concurrently)
    }
    fn create_as(
        &mut self,
        target: TableReference<'_>,
        query: crate::QuerySource<'sql>,
        aliases: &[Node],
        data: bool,
        materialized: bool,
        if_not_exists: bool,
        unlogged: bool,
        storage: &[catalog::RelationOption<'_>],
        explain: Option<parser::query::PgExplainOptions>,
        notices: &mut Notices,
    ) -> error::Result<Self::Output> {
        let mut output = explain.map(|options| (super::super::explain::plan_columns(options), Vec::new()));
        let rows = self.env.session.create_as(
            self.ddl,
            target,
            query,
            aliases,
            data,
            materialized,
            if_not_exists,
            unlogged,
            storage,
            notices,
            self.env,
            explain.zip(output.as_mut()),
        )?;
        Ok(output.map(super::super::Reply::Plan).unwrap_or(super::super::Reply::Command("SELECT", Some(rows))))
    }
}

impl Routines for Runtime<'_, '_> {
    fn validate_io(&self, io: &catalog::TypeIo) -> error::Result<()> {
        self.env.session.type_io(Some(self.env.tx), io, None).map(drop)
    }
    fn bind_trigger_condition(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        schema: &str,
        expr: &Node,
        input: Option<(catalog_types::Table, &[u8])>,
    ) -> error::Result<query::Expr> {
        let lookup = binding::state::Binder::simple(resolver);
        let context = Session::compile_settings_for(self.env.settings()).binding(schema.as_bytes(), false);
        binding::bind_trigger_condition(expr, input, context, &lookup)
    }
    fn validate_native_trigger(&self, library: &str, symbol: &str) -> error::Result<()> {
        self.env.session.validate_native_trigger(self.env.tx, library, symbol)
    }
    fn validate_trigger(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        language: &[u8],
        source: &[u8],
    ) -> error::Result<()> {
        self.env.session.instance.languages.resolve(resolver, language)?.validate(sql_spi::Validation::Trigger(source))
    }
    fn run_inline(
        &mut self,
        language: Option<&[u8]>,
        source: &[u8],
        span: parser::Span,
        notices: &mut Notices,
    ) -> error::Result<()> {
        let result = self.env.session.run_inline(self.env.tx, language, source, notices, self.env.attempt, self.pending);
        result.map_err(|e| super::super::spi::locate_body(e, source, span))
    }
    fn call_procedure(
        &self,
        name: parser::TableNameSyntax<'_>,
        args: &[Node],
        notices: &mut Notices,
    ) -> error::Result<()> {
        self.env.session.call_procedure(name, args, notices)
    }
    fn function_ddl(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        syntax: parser::FunctionSyntax<'_>,
        behavior: DropBehavior,
        notices: &mut Notices,
    ) -> error::Result<&'static str> {
        self.env.session.function_ddl(self.ddl, resolver, syntax, behavior, notices, None)
    }
}

impl Definitions for Runtime<'_, '_> {
    fn install_package(&self, name: &str, schema: &str, notices: &mut Notices) -> error::Result<bool> {
        self.env.session.install_package(self.ddl, name, schema, notices)
    }
    fn alter_typed_table(
        &self,
        target: TableReference<'_>,
        changes: alter::AlterTable<'_>,
        notices: &mut Notices,
    ) -> error::Result<()> {
        self.env.session.alter_table(self.ddl, target, changes, notices, self.env)
    }
    fn table_expressions<'a>(
        &'a self,
        owner: catalog::TableName<'a>,
        resolver: catalog::Resolver<'a, 'a>,
        generated: Vec<(&'a [u8], &'a Node)>,
        checks: Vec<parser::CheckConstraintSyntax<'a>>,
    ) -> error::Result<::ddl::TableExpressions<'a>> {
        self.env.session.table_expressions(owner, resolver, generated, checks)
    }
    fn serial_column(
        &self,
        name: catalog::TableName<'_>,
        unlogged: bool,
        column: &mut catalog_types::column_history::ColumnDefinition,
    ) -> error::Result<catalog::Oid> {
        self.env.session.serial_column(self.ddl, name, unlogged, column, None).map(|(oid, _)| oid)
    }
    fn prepare_partition_key<'a>(
        &'a self,
        name: catalog::TableName<'a>,
        unlogged: bool,
        partition: Option<(&'a Node, &'a [Node])>,
    ) -> error::Result<Option<::ddl::PartitionKey<'a>>> {
        self.env.session.prepare_partition_key(self.env.tx, name, unlogged, partition)
    }
    fn alter_table(
        &mut self,
        target: TableReference<'_>,
        actions: alter::AlterTable<'_>,
        notices: &mut Notices,
    ) -> error::Result<()> {
        self.env.session.alter_table(self.ddl, target, actions, notices, self.env)
    }
    fn create_partition(
        &mut self,
        parent: catalog::TableName<'_>,
        target: catalog::TableName<'_>,
        bound: &Node,
        unlogged: bool,
        options: &[Node],
        partition: Option<(&Node, &[Node])>,
        storage: &[catalog::RelationOption<'_>],
        notices: &mut Notices,
    ) -> error::Result<()> {
        self.env.session.partition_command(
            self.ddl,
            parent,
            target,
            super::partition::Action::Create { bound, unlogged, options, partition, storage },
            self.env,
            notices,
        )
    }
    fn create_index(
        &self,
        index: CreateIndex<'_>,
        kind: ::ddl::IndexKind,
        notices: &mut Notices,
    ) -> error::Result<Option<catalog::Oid>> {
        self.env.session.create_index(self.ddl, index, kind, notices, self.env)
    }
}
