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

//! A catalog snapshot and the SQL services that must use that same snapshot.
use crate::session::environment::Environment;
use ddl::host::StatementAccess;

pub(super) struct Binding<'a> {
    pub env: &'a Environment<'a>,
    pub access: crate::rows::Access<'a>,
    pub checks: &'a std::cell::RefCell<crate::rows::DeferredChecks>,
    pub argument_settings: std::cell::OnceCell<Box<variables::SessionSettings>>,
}

impl StatementAccess for Binding<'_> {
    type Output = super::super::Reply;

    fn analyze_view<'sql>(&self, query: ddl::command::QuerySource<'sql>) -> error::Result<query::Query<'sql>> {
        Ok(crate::select::analyze_select(
            self.resolver()?,
            b"",
            self.env.ddl_query(query),
            crate::select::SelectPurpose::View,
            || Ok(&self.access),
        )?
        .query)
    }

    fn plan(
        &self,
        query: ddl::command::QuerySource<'_>,
        explain: Option<parser::query::PgExplainOptions>,
    ) -> error::Result<impl ddl::host::QueryPlan<Output = Self::Output> + '_> {
        super::create_as::plan(self, self.env.ddl_query(query), explain)
    }

    fn resolver(&self) -> error::Result<catalog::Resolver<'_, '_>> {
        self.access.resolver()
    }

    fn table(&self, target: parser::TableReference<'_>) -> error::Result<catalog::Relation> {
        self.access.table(target)
    }

    fn with_evaluator<T>(
        &self,
        run: impl FnOnce(&dyn ddl::host::Evaluator) -> error::Result<T>,
    ) -> error::Result<T> {
        let functions = crate::session::functions::Calls::new(self.env.session, &self.access).with_checks(self.checks);
        functions.evaluate(|context| run(&Evaluation {
            context,
            calls: &|function, args| functions.invoke(function, args),
        }))
    }
}

struct Evaluation<'a> {
    context: physical_expr::EvalContext<'a>,
    calls: &'a row_store::RowCall<'a>,
}

impl ddl::host::Evaluator for Evaluation<'_> {
    fn row_calls(&self) -> &row_store::RowCall<'_> {
        self.calls
    }

    fn scalar(&self, value: &query::Expr) -> error::Result<values::ScalarValue> {
        let program = plan_builder::build_row_expression(value, &[]).map_err(|_| sql_error::unsupported())?;
        Ok(program.evaluate_with_context(&[], self.context)?)
    }

    fn default_assignment(
        &self,
        value: &query::Expr,
        target: sql_types::SqlType,
    ) -> error::Result<row_store::RowTransform<'_>> {
        let program = plan_builder::build_default_assignment(value, target).map_err(|_| sql_error::unsupported())?;
        Ok(crate::row_transform(program, self.context))
    }

    fn row_assignment(
        &self,
        value: &query::Expr,
        columns: &[u64],
        target: sql_types::SqlType,
    ) -> error::Result<row_store::RowTransform<'_>> {
        let program = plan_builder::build_row_assignment(value, columns, target).map_err(|_| sql_error::unsupported())?;
        Ok(crate::row_transform(program, self.context))
    }
}

pub(super) struct Restricted<'a> {
    pub session: &'a super::Session,
    pub access: crate::rows::Access<'a>,
}

impl ddl::host::Maintenance for Restricted<'_> {
    fn predicate(&self, expr: &query::Expr) -> error::Result<bool> {
        let program = plan_builder::build_session_expression(expr, &[]).map_err(|_| sql_error::unsupported())?;
        let calls = super::super::functions::Calls::new(self.session, &self.access);
        calls.restrict_search_path();
        let value = calls.evaluate(|eval| Ok(program.evaluate_with_context(&[], eval)?))?;
        Ok(value.as_i64().map_err(physical_expr::Error::from)? == Some(1))
    }
}
