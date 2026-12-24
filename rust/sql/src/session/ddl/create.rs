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

use super::{Ddl, Notices, Session, TxFailure};
use ::ddl::command::CreateIndex;

impl Session {
    pub(super) fn serial_column<'a>(
        &self,
        ddl: &Ddl<'_>,
        name: catalog::TableName<'_>,
        unlogged: bool,
        column: &mut catalog_types::column_history::ColumnDefinition,
        addition: Option<scalar::EvalContext<'a>>,
    ) -> error::Result<(catalog::Oid, Option<row_store::RowTransform<'a>>)> {
        let options = ::ddl::command::columns::bind_sequence(std::iter::empty(), column.data_type)
            .map_err(::ddl::command::column_error)?;
        let ty = column.sql_type.clone().ok_or_else(sql_error::unsupported)?;
        let column_name = std::str::from_utf8(&column.name).map_err(|_| sql_error::syntax())?;
        let sequence = ddl.create_serial_sequence(name, column_name, ty.oid(), options, unlogged)?;
        // Bind the default against the sequence just staged in this transaction.
        let tx = ddl.storage().transaction();
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot);
        let transform = crate::column_defaults::serial(resolver, column, sequence, addition)?;
        Ok((sequence, transform))
    }

    pub(super) fn simplify_predicate(
        &self,
        access: &crate::rows::Access<'_>,
        predicate: &mut Option<Box<query::Expr>>,
    ) -> error::Result<()> {
        let Some(expr) = predicate.as_deref() else { return Ok(()) };
        if expr.depends_on_row()
            || expr.uses_parameter()
            || expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable)
        {
            return Ok(());
        }
        // A constant predicate may invoke a procedural routine. Evaluate it in
        // the maintenance session before compiling the per-row index program.
        let program = codegen::session_expression(expr, &[]).map_err(|_| sql_error::unsupported())?;
        let calls = super::super::functions::Calls::new(self, access);
        calls.restrict_search_path();
        let value = calls.evaluate(|eval| Ok(program.evaluate_with_context(&[], eval)?))?;
        *predicate = (value.as_i64().map_err(scalar::Error::from)? != Some(1))
            .then(|| Box::new(query::Expr::Boolean(false)));
        Ok(())
    }

    pub(super) fn create_index(
        &self,
        ddl: &Ddl<'_>,
        index: CreateIndex<'_>,
        kind: ::ddl::IndexKind,
        notices: &mut Notices,
        env: &crate::session::environment::Environment<'_>,
    ) -> error::Result<Option<catalog::Oid>> {
        let access = env.access()?;
        let reference = crate::TableReference { schema: index.schema, name: index.table };
        let table = access.table(reference)?;
        let binding = IndexBinding { session: self, tx: ddl.storage().transaction() };
        ::ddl::command::index::create(ddl, &binding, access.resolver()?, &table, index, kind, notices)
    }
}

struct IndexBinding<'a> {
    session: &'a Session,
    tx: &'a engine::Transaction,
}

impl ::ddl::command::index::Binding for IndexBinding<'_> {
    fn compile(&self) -> catalog::RowExpressionCompiler {
        crate::compile_row_expression
    }

    fn bind(
        &self,
        name: catalog::TableName<'_>,
        resolver: catalog::Resolver<'_, '_>,
        table: catalog_types::Table,
        node: &parser::Node,
        usage: ::ddl::ExpressionUse,
    ) -> error::Result<query::Expr> {
        self.session.bind_row_expression(name, resolver, table, node, usage)
    }

    fn simplify(&self, actor: catalog::Oid, predicate: &mut Option<Box<query::Expr>>) -> error::Result<()> {
        self.session.with_execution_role(self.tx, actor, || {
            self.session.restricted_operation(|| {
                let restricted = self.session.access_for(Some(self.tx), None)?;
                self.session.simplify_predicate(&restricted, predicate)
            })
        })
    }

    fn duplicate_key(&self, error: &error::Error) -> bool {
        matches!(engine::transaction_failure(error), Some(TxFailure::DuplicateKey { .. }))
    }

    fn duplicate_index(&self, table: &catalog::Relation, name: &[u8]) -> error::Error {
        crate::diagnostic::duplicate_index(table, name)
    }

    fn diagnostic(&self, error: error::Error) -> error::Result<sql_error::Diagnostic> {
        Ok(crate::into_diagnostic(error)?)
    }
}
