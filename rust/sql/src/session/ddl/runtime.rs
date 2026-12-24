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
use ::ddl::host::*;
use parser::Node;

pub(super) struct Runtime<'a, 'db> {
    pub env: &'a crate::session::environment::Environment<'db>,
    pub ddl: &'a Ddl<'db>,
    pub pending: &'a mut crate::rows::DeferredChecks,
}

impl Effects for Runtime<'_, '_> {
    fn nested(&mut self, command: crate::DdlStatement<'_>, notices: &mut Notices) -> error::Result<()> {
        self.env.session.stage_utility(
            self.env.tx,
            command,
            notices,
            self.env.attempt,
            self.pending,
            self.env.transitions,
        )?;
        Ok(())
    }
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

impl Execution for Runtime<'_, '_> {
    type Output = super::super::Reply;
    fn with_maintenance(
        &self,
        owner: catalog::Oid,
        run: impl FnOnce(&dyn Maintenance) -> error::Result<()>,
    ) -> error::Result<()> {
        let session = self.env.session;
        let tx = self.env.tx;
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

    fn binding<'a>(&self, schema: &'a str) -> binding::BindingContext<'a> {
        Session::compile_settings_for(self.env.settings()).binding(schema.as_bytes(), false)
    }

    fn access(&self) -> error::Result<impl StatementAccess<Output = Self::Output> + '_> {
        Ok(super::access::Binding { env: self.env, access: self.env.access()? })
    }
    fn validate_default(&self, value: &query::Expr, ty: &sql_types::SqlType, literal: bool) -> error::Result<()> {
        let program = codegen::default_assignment(value, ty.clone()).map_err(|_| sql_error::unsupported())?;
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
    fn validate_io(&self, io: &catalog::TypeIo) -> error::Result<()> {
        self.env.session.type_io(Some(self.env.tx), io, None).map(drop)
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
            self.env.session.run_inline(self.env.tx, language, source, notices, self.env.attempt, self.pending);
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
    fn compiler(&self) -> impl ::ddl::routine::Compiler + '_ {
        super::routine::Compiler { env: self.env, installation: None }
    }
    fn install_package(&self, name: &str, schema: &str, notices: &mut Notices) -> error::Result<bool> {
        self.env.install_package(self.ddl, name, schema, notices)
    }
}
