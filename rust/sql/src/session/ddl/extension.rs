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

//! Load managed extension files and parse them with the session's SQL settings.
use super::Session;
use crate::extensions::Control;
use sql_error::{Diagnostic, SqlState};

pub(super) struct Package<'a> {
    name: &'a str,
    control: Control,
    settings: crate::CompileSettings,
}

impl crate::session::environment::Environment<'_> {
    pub(super) fn package<'a>(&self, name: &'a str) -> error::Result<Package<'a>> {
        self.session.require_extension_admin()?;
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
        Ok(Package {
            name,
            control,
            settings: Session::compile_settings_for(self.settings()),
        })
    }
}

impl ::ddl::host::Package for Package<'_> {
    fn version(&self) -> &str {
        &self.control.version
    }

    fn relocatable(&self) -> bool {
        self.control.relocatable
    }

    fn module(&self) -> Option<&str> {
        self.control.module.as_deref()
    }

    fn commands(
        &self,
        mut visit: impl FnMut(::ddl::Command<'_>) -> error::Result<()>,
    ) -> error::Result<()> {
        let script = self.control.script(self.name)?;
        let settings = self.settings;
        let bounds = crate::statement::stack_bounds;
        let splits = parser::split_sql(
            &script,
            crate::statement::postgres_mode(settings),
            false,
            bounds(),
        );
        if splits.error_kind == parser::ParseErrorKind::StackLimit {
            return Err(Diagnostic::error(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "parser stack limit exceeded",
            )
            .into());
        }
        if splits.failed {
            return Err(sql_error::syntax());
        }
        let mut start = 0;
        for end in splits.ends {
            let parsed = crate::statement::parse_postgres(
                &script[start..end],
                bounds(),
                settings,
            )
            .map_err(|_| sql_error::syntax())?;
            start = end;
            let crate::Statement::Ddl(command) = parsed.classify()? else {
                return Err(sql_error::unsupported());
            };
            visit(command)?;
        }
        Ok(())
    }
}

impl Session {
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
}
