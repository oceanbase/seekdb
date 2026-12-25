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
pub use crate::index::storage::IndexBuild;
pub use crate::temporary::OnCommit;
use crate::{command::QuerySource, notices::Notices, routine, Command};
use parser::{Node, TableReference};

pub enum Outcome<T> {
    Command(&'static str),
    Index(Option<IndexBuild>),
    Query(T),
    Skipped { explain: Option<parser::query::PgExplainOptions>, planned: bool },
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
    fn nested(&mut self, command: Command<'_>, notices: &mut Notices) -> error::Result<()>;
    fn on_commit(&mut self, action: OnCommit);
    fn fire_truncate(&mut self, oid: catalog::Oid, before: bool) -> error::Result<()>;
    fn role_password(
        &self,
        password: Option<Option<&str>>,
        notices: &mut Notices,
    ) -> error::Result<Option<Option<String>>>;
}

/// Bind against the live statement snapshot, including literal and date settings.
pub trait Execution {
    type Output;
    fn call_procedure(
        &mut self,
        name: parser::TableNameSyntax<'_>,
        args: &[Node],
    ) -> error::Result<Option<Self::Output>>;
    fn with_maintenance(
        &self,
        owner: catalog::Oid,
        run: impl FnOnce(&dyn Maintenance) -> error::Result<()>,
    ) -> error::Result<()>;

    fn binding<'a>(&'a self, schema: &'a str) -> binding::BindingContext<'a>;
    fn access(&self) -> error::Result<impl StatementAccess<Output = Self::Output> + '_>;

    fn with_resolver<T>(
        &self,
        bind: impl FnOnce(catalog::Resolver<'_, '_>) -> error::Result<T>,
    ) -> error::Result<T> {
        bind(self.access()?.resolver()?)
    }
    fn validate_default(&self, value: &query::Expr, ty: &sql_types::SqlType, literal: bool) -> error::Result<()>;
    fn validate_input(&self, value: String, ty: sql_types::Oid) -> error::Result<()>;
    fn table(&self, target: TableReference<'_>) -> error::Result<catalog::Relation> {
        self.access()?.table(target)
    }
}

/// Constant predicates and stored queries must run under the same owner,
/// restricted privileges and maintenance search path.
pub trait Maintenance {
    fn predicate(&self, expr: &query::Expr) -> error::Result<bool>;
    fn populate(&self, target: catalog::Table, query: query::Query<'static>) -> error::Result<()>;
}

/// The planner owns the source snapshot, parameter values and any EXPLAIN
/// state. Bind its output before staging the target and run it at most once.
pub trait QueryPlan {
    type Output;
    fn columns(&self) -> impl ExactSizeIterator<Item = (&[u8], &sql_types::SqlType)>;
    fn execution(
        &mut self,
    ) -> error::Result<impl FnOnce(Option<Destination<'_>>) -> error::Result<Self::Output> + '_>;
}

/// No destination means EXPLAIN without ANALYZE or WITH NO DATA.
pub struct Destination<'a> {
    pub name: catalog::TableName<'a>,
    pub restricted: bool,
}

/// Reading the control file and parsing the script are separate. The script
/// is opened only after the extension has been registered successfully.
pub trait Package {
    fn version(&self) -> &str;
    fn relocatable(&self) -> bool;
    fn module(&self) -> Option<&str>;
    fn commands(&self, visit: impl FnMut(Command<'_>) -> error::Result<()>) -> error::Result<()>;
}

/// Language handlers, native validation and procedure execution.
pub trait Routines: routine::Compiler {
    fn package<'a>(&self, name: &'a str) -> error::Result<impl Package + 'a>;
    fn validate_io(&self, io: &catalog::TypeIo) -> error::Result<()>;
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
}

/// Keep name resolution, relation opening and expression evaluation on one
/// snapshot. A subsequent access may observe earlier edits in the transaction.
pub trait StatementAccess {
    type Output;
    fn analyze_view<'sql>(&self, query: QuerySource<'sql>) -> error::Result<query::Query<'sql>>;
    fn plan(
        &self,
        query: QuerySource<'_>,
        explain: Option<parser::query::PgExplainOptions>,
    ) -> error::Result<impl QueryPlan<Output = Self::Output> + '_>;

    fn resolver(&self) -> error::Result<catalog::Resolver<'_, '_>>;
    fn table(&self, target: TableReference<'_>) -> error::Result<catalog::Relation>;
    fn with_evaluator<T>(&self, run: impl FnOnce(&dyn Evaluator) -> error::Result<T>) -> error::Result<T>;
}

/// Programs can borrow the function and security context of this statement.
/// No transform can outlive the call to with_evaluator.
pub trait Evaluator {
    fn scalar(&self, value: &query::Expr) -> error::Result<values::ScalarValue>;
    fn default_assignment(
        &self,
        value: &query::Expr,
        target: sql_types::SqlType,
    ) -> error::Result<row_store::RowTransform<'_>>;
    fn row_assignment(
        &self,
        value: &query::Expr,
        columns: &[u64],
        target: sql_types::SqlType,
    ) -> error::Result<row_store::RowTransform<'_>>;
}
