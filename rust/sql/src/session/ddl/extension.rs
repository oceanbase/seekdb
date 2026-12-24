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

//! Install native extensions and server-managed packages in the same catalog.
use super::{Ddl, DdlStatement, Notices, Session};
use crate::extensions::Control;
use sql_error::{Diagnostic, SqlState};

pub(super) struct Installation<'a> {
    pub schema: &'a str,
    pub oid: catalog::Oid,
    pub module: Option<&'a str>,
}

impl Session {
    pub(super) fn install_package(&self, ddl: &Ddl<'_>, name: &str, schema: &str, notices: &mut Notices) -> error::Result<bool> {
        self.require_extension_admin()?;
        let control = Control::load(name).map_err(|error| {
            if !Diagnostic::from_error(&error)
                .is_some_and(|d| d.state == SqlState::UNDEFINED_OBJECT)
            {
                return error;
            }
            let mut report = Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!(r#"extension "{name}" is not available"#),
            );
            report.hint = Some(
                "The extension must first be installed on the system where PostgreSQL is running."
                    .into(),
            );
            report.into()
        })?;
        if let Some(oid) =
            ddl.register_extension(name, schema, &control.version, control.relocatable)?
        {
            let install = Installation {
                oid,
                schema,
                module: control.module.as_deref(),
            };
            self.install_script(ddl, &control.script(name)?, &install, notices)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(super) fn require_extension_admin(&self) -> error::Result<()> {
        if !self.execution_settings().superuser() {
            return Err(Diagnostic::error(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "extension installation and WASM binding require superuser",
            )
            .into());
        }
        Ok(())
    }

    fn install_script(
        &self,
        ddl: &Ddl<'_>,
        script: &[u8],
        install: &Installation<'_>,
        notices: &mut Notices,
    ) -> error::Result<()> {
        let tx = ddl.storage().transaction();
        // Use the ordinary statement parser and the enclosing DDL savepoint.
        // Do not let scripts take transaction control or replace existing objects.
        let settings = self.compile_settings();
        let bounds = || parser::StackBounds {
            low: 0,
            high: usize::MAX,
        };
        let splits = parser::split_sql(
            script,
            crate::statement::postgres_mode(settings),
            false,
            bounds(),
        );
        if splits.failed {
            return Err(sql_error::syntax());
        }
        let mut start = 0;
        for end in splits.ends {
            let parsed = crate::statement::parse_postgres(
                &script[start..end],
                crate::statement::StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
                settings,
            )
            .map_err(|_| sql_error::syntax())?;
            start = end;
            let crate::Statement::Ddl(DdlStatement::Function(functions, behavior)) =
                parsed.classify()?
            else {
                return Err(sql_error::unsupported());
            };
            for syntax in functions {
                if syntax.target != parser::RoutineTarget::Function
                    || syntax.name.schema.is_some()
                    || syntax.body.as_ref().is_none_or(|body| body.replace)
                {
                    return Err(sql_error::unsupported());
                }
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self
                    .instance
                    .catalog()?
                    .resolver(&snapshot)
                    .with_search_path(self.search_path());
                let compiler = super::routine::Compiler { session: self, ddl, installation: Some(install) };
                ::ddl::command::routine::execute(
                    ddl, &compiler, resolver, syntax, behavior, notices,
                    Some((install.schema, install.oid)), self.execution_settings().superuser(),
                )?;
            }
        }
        Ok(())
    }
}
