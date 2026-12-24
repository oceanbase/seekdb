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

//! SQL services borrowed during a command. No host method owns a transaction.
use crate::{notices::Notices, routine, table::batch, Command};
use parser::{Node, TableReference};

pub enum Outcome<T> {
    Command(&'static str),
    Index(Option<catalog::Oid>),
    Query(T),
}

/// Immutable settings needed by object-specific checks. The actor and search
/// path live on Ddl and come from the same effective session settings.
pub struct StatementOptions<'a> {
    pub superuser: bool,
    pub current_user: &'a str,
    pub session_user: &'a str,
    pub session_role: catalog::Oid,
    pub self_grant: Option<&'a str>,
    pub statistics_target: Option<i64>,
}

impl StatementOptions<'_> {
    pub(crate) fn role_name<'a>(&'a self, role: parser::RoleSpec<'a>) -> &'a str {
        match role {
            parser::RoleSpec::Named(name) => name,
            parser::RoleSpec::Current => self.current_user,
            parser::RoleSpec::Session => self.session_user,
        }
    }
}

/// Effects accumulated by the current attempt and hooks into its transaction.
pub trait Effects {
    fn on_commit(&mut self, oid: catalog::Oid, action: parser::OnCommit);
    fn fire_truncate(&mut self, oid: catalog::Oid, before: bool) -> error::Result<()>;
    fn role_password(
        &self,
        password: Option<Option<&str>>,
        notices: &mut Notices,
    ) -> error::Result<Option<Option<String>>>;
}

/// Bind against the live statement snapshot, including literal and date settings.
pub trait Expressions {
    fn access(&self) -> error::Result<impl StatementAccess + '_>;

    fn with_resolver<T>(
        &self,
        bind: impl FnOnce(catalog::Resolver<'_, '_>) -> error::Result<T>,
    ) -> error::Result<T> {
        bind(self.access()?.resolver()?)
    }
    fn write_target<'a>(
        &self,
        action: &'a Node,
    ) -> error::Result<(TableReference<'a>, catalog::TriggerEvent)>;
    fn rule_key(&self, relation: &catalog::Relation, id: u64, insert: bool) -> bool;
    fn stored_domain_predicate(
        &self,
        name: catalog::TableName<'_>,
        resolver: catalog::Resolver<'_, '_>,
        ty: &sql_types::SqlType,
        sql: &str,
    ) -> error::Result<query::Expr>;
    fn validate_default(
        &self,
        value: &query::Expr,
        ty: &sql_types::SqlType,
        literal: bool,
    ) -> error::Result<()>;
    fn bind_domain_predicate(
        &self,
        name: catalog::TableName<'_>,
        resolver: catalog::Resolver<'_, '_>,
        ty: &sql_types::SqlType,
        expression: &Node,
    ) -> error::Result<query::Expr>;
    fn validate_input(&self, value: String, ty: sql_types::Oid) -> error::Result<()>;
    fn table(&self, target: TableReference<'_>) -> error::Result<catalog::Relation> {
        self.access()?.table(target)
    }
    fn view_metadata(
        &self,
        relation: &catalog::ResolvedRelation<'_, '_>,
    ) -> error::Result<catalog_types::Table>;
    fn bind_row_expression(
        &self,
        name: catalog::TableName<'_>,
        resolver: catalog::Resolver<'_, '_>,
        table: catalog_types::Table,
        node: &Node,
        usage: crate::ExpressionUse,
    ) -> error::Result<query::Expr>;
    fn serial_default(
        &self,
        column: &mut catalog_types::column_history::ColumnDefinition,
        sequence: catalog::Oid,
    ) -> error::Result<()>;
    fn column_default(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        schema: &str,
        column: &catalog_types::column_history::ColumnDefinition,
        value: Option<&Node>,
    ) -> error::Result<Option<Vec<u8>>>;
}

/// SQL owns query sources, executable plans and result streams.
pub trait Queries<'sql, Q> {
    type Output;
    fn analyze_view(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        query: Q,
    ) -> error::Result<query::Query<'sql>>;
    fn query_source(&self, node: &'sql Node, source: &'sql [u8]) -> Q;
    fn nested(&mut self, command: Command<'sql, Q>, notices: &mut Notices) -> error::Result<()>;
    fn policy_query<'a>(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        node: &'a Node,
        source: &'a [u8],
    ) -> error::Result<query::Query<'a>>;
    fn refresh_materialized_view(
        &self,
        name: catalog::TableName<'_>,
        data: bool,
        concurrently: bool,
    ) -> error::Result<()>;
    fn create_as(
        &mut self,
        target: TableReference<'_>,
        query: Q,
        aliases: &[Node],
        data: bool,
        materialized: bool,
        if_not_exists: bool,
        unlogged: bool,
        storage: &[catalog::RelationOption<'_>],
        explain: Option<parser::query::PgExplainOptions>,
        notices: &mut Notices,
    ) -> error::Result<Self::Output>;
}

/// Language handlers, native validation and procedure execution.
pub trait Routines {
    fn install_package(&self, name: &str, schema: &str, notices: &mut Notices) -> error::Result<bool>;
    fn validate_io(&self, io: &catalog::TypeIo) -> error::Result<()>;
    fn bind_trigger_condition(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        schema: &str,
        expr: &Node,
        input: Option<(catalog_types::Table, &[u8])>,
    ) -> error::Result<query::Expr>;
    fn validate_native_trigger(&self, library: &str, symbol: &str) -> error::Result<()>;
    fn validate_trigger(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        language: &[u8],
        source: &[u8],
    ) -> error::Result<()>;
    fn run_inline(
        &mut self,
        language: Option<&[u8]>,
        source: &[u8],
        span: parser::Span,
        notices: &mut Notices,
    ) -> error::Result<()>;
    fn call_procedure(
        &self,
        name: parser::TableNameSyntax<'_>,
        args: &[Node],
        notices: &mut Notices,
    ) -> error::Result<()>;
    fn compiler(&self) -> impl routine::Compiler + '_;
}

/// Keep name resolution, relation opening and expression evaluation on one
/// snapshot. A subsequent access may observe earlier edits in the transaction.
pub trait StatementAccess {
    fn resolver(&self) -> error::Result<catalog::Resolver<'_, '_>>;
    fn table(&self, target: TableReference<'_>) -> error::Result<catalog::Relation>;
    fn with_columns<T>(
        &self,
        owner: catalog::TableName<'_>,
        bind: impl FnOnce(&dyn batch::Binding) -> error::Result<T>,
    ) -> error::Result<T>;
    fn partition_bound(
        &self,
        schema: &str,
        map: &catalog::partition::PartitionMap,
        node: &Node,
        slot: usize,
    ) -> error::Result<catalog::partition::Datum>;
}
