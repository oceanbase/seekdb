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
use super::{Notices, Session};
use ::ddl::host::*;
use parser::Node;

pub(super) struct Runtime<'a, 'db> {
    pub env: &'a crate::session::environment::Environment<'db>,
    pub input: crate::temporal::Input,
    pub pending: &'a mut crate::rows::DeferredChecks,
}

impl Effects for Runtime<'_, '_> {
    fn nested(&mut self, command: crate::DdlStatement<'_>, notices: &mut Notices) -> error::Result<()> {
        self.env.session.stage_utility(
            self.env.transaction(),
            command,
            notices,
            self.env.attempt,
            self.pending,
            self.env.transitions,
        )?;
        Ok(())
    }
    fn on_commit(&mut self, action: OnCommit) {
        self.pending.on_commit.push(action);
    }
    fn fire_truncate(&mut self, oid: catalog::Oid, before: bool) -> error::Result<()> {
        self.env.session.fire_truncate(self.env.transaction(), self.env.attempt, oid, before, self.pending)
    }
    fn role_password(
        &self,
        password: Option<Option<&str>>,
        notices: &mut Notices,
    ) -> error::Result<Option<Option<String>>> {
        self.env.session.role_password(password, notices)
    }
}

impl Execution for Runtime<'_, '_> {
    type Output = super::super::Reply;

    fn call_procedure(
        &mut self,
        name: parser::TableNameSyntax<'_>,
        args: &[Node],
    ) -> error::Result<Option<Self::Output>> {
        let access = self.env.access()?;
        let checks = std::cell::RefCell::default();
        let output = self.env.session.call_procedure(
            &access,
            &name,
            args,
            (binding::state::Parameters::Simple, &[]),
            &checks,
        )?;
        self.pending.append(checks.into_inner());
        Ok(output.map(super::super::Reply::Plan))
    }
    fn with_row_calls<T>(
        &mut self,
        run: impl FnOnce(&row_store::RowCall<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let access = self.env.access()?;
        let checks = std::cell::RefCell::default();
        let calls = crate::session::functions::Calls::new(self.env.session, &access).with_checks(&checks);
        let result = run(&|function, args| calls.invoke(function, args))?;
        self.pending.append(checks.into_inner());
        Ok(result)
    }

    fn with_maintenance(
        &self,
        owner: catalog::Oid,
        run: impl FnOnce(&dyn Maintenance) -> error::Result<()>,
    ) -> error::Result<()> {
        let session = self.env.session;
        let tx = self.env.transaction();
        session.with_execution_role(tx, owner, || {
            session.restricted_operation(|| {
                let mut settings = session.execution_settings().clone();
                let path = variables::Value::Text(sql_types::postgres::MAINTENANCE_SEARCH_PATH.into());
                settings.assign(variables::Key::SearchPath, Some(path), true, true);
                let access = crate::rows::Access {
                    path: session.path_for(&settings),
                    settings: Some((session.config.as_ref(), &settings)),
                    ..session.access_for(Some(tx), None)?
                };
                run(&super::access::Restricted { session, access })
            })
        })
    }

    fn binding<'a>(&'a self, schema: &'a str) -> binding::BindingContext<'a> {
        self.input.binding(Session::compile_settings_for(self.env.settings()), schema.as_bytes())
    }

    fn access(&self) -> error::Result<impl StatementAccess<Output = Self::Output> + '_> {
        Ok(super::access::Binding {
            env: self.env,
            access: self.env.access()?,
            argument_settings: Default::default(),
        })
    }
    fn validate_default(&self, value: &query::Expr, ty: &sql_types::SqlType, literal: bool) -> error::Result<()> {
        let program = plan_builder::build_default_assignment(value, ty.clone()).map_err(|_| sql_error::unsupported())?;
        if literal {
            program.evaluate(&[])?;
        }
        Ok(())
    }
    fn validate_input(&self, value: String, ty: sql_types::Oid) -> error::Result<()> {
        crate::postgres_input(value, ty, -1).map(drop)
    }
}

impl crate::session::environment::Environment<'_> {
    pub(super) fn ddl_query<'sql>(&self, query: ::ddl::command::QuerySource<'sql>) -> crate::QuerySource<'sql> {
        crate::QuerySource {
            node: query.node,
            source: query.source,
            settings: Session::compile_settings_for(self.settings()),
        }
    }
}

impl Routines for Runtime<'_, '_> {
    fn validate_trigger(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        language: &[u8],
        source: &[u8],
    ) -> error::Result<()> {
        self.env
            .session
            .instance
            .languages
            .resolve(resolver, language)?
            .validate(sql_spi::Validation::Trigger(source))
    }
    fn run_inline(
        &mut self,
        language: Option<&[u8]>,
        source: &[u8],
        span: parser::Span,
        notices: &mut Notices,
    ) -> error::Result<()> {
        let result =
            self.env.session.run_inline(self.env.transaction(), language, source, notices, self.env.attempt, self.pending);
        result.map_err(|e| super::super::spi::locate_body(e, source, span))
    }
    fn package<'a>(&self, name: &'a str) -> error::Result<impl Package + 'a> {
        self.env.package(name)
    }
}
