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

use super::{Ddl, DdlStatement, Notices, Session};
use crate::extensions::Control;
use sql_error::{Diagnostic, SqlState};

pub(super) struct Installation<'a> {
    pub oid: catalog::Oid,
    pub module: Option<&'a str>,
}

impl Session {
    pub(super) fn require_extension_admin(
        &self,
        resolver: catalog::Resolver<'_, '_>,
    ) -> error::Result<()> {
        if !resolver.role_identity(self.settings.current_user())?.1 {
            return Err(Diagnostic::error(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "extension installation and WASM binding require superuser",
            )
            .into());
        }
        Ok(())
    }

    pub(super) fn install_extension(
        &self,
        ddl: &Ddl<'_>,
        name: &str,
        if_not_exists: bool,
        notices: &mut Notices,
    ) -> error::Result<()> {
        let tx = ddl.storage().transaction();
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self
            .instance
            .catalog()?
            .resolver(&snapshot)
            .with_search_path(self.search_path());
        self.require_extension_admin(resolver)?;
        if resolver.extension_oid(name)?.is_some() {
            if if_not_exists {
                notices.push((
                    SqlState::DUPLICATE_OBJECT,
                    format!("extension \"{name}\" already exists, skipping"),
                ));
                return Ok(());
            }
            return Err(Diagnostic::error(
                SqlState::DUPLICATE_OBJECT,
                format!("extension \"{name}\" already exists"),
            )
            .into());
        }
        let control = Control::load(name)?;
        let script = control.script(name)?;
        let schema = resolver
            .current_schema()?
            .ok_or(catalog::Error::SchemaNotFound)?;
        let oid = ddl.create_extension(name, schema, &control.version, control.relocatable)?;
        let install = Installation {
            oid,
            module: control.module.as_deref(),
        };
        // Use the ordinary statement parser and the enclosing DDL savepoint.
        // Do not let scripts take transaction control or replace existing objects.
        let settings = self.compile_settings();
        let bounds = || parser::StackBounds {
            low: 0,
            high: usize::MAX,
        };
        let splits = parser::split_sql(
            &script,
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
                if syntax.name.schema.is_some()
                    || syntax
                        .body
                        .as_ref()
                        .is_none_or(|body| body.replace || body.plpgsql)
                {
                    return Err(sql_error::unsupported());
                }
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self
                    .instance
                    .catalog()?
                    .resolver(&snapshot)
                    .with_search_path(self.search_path());
                self.function_ddl(ddl, resolver, syntax, behavior, notices, Some(&install))?;
            }
        }
        Ok(())
    }
}
