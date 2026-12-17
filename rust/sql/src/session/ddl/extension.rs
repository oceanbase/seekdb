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

//! Dispatch CREATE EXTENSION to the native modules available in this build.
use super::{Ddl, Notices};
use catalog::Resolver;
use sql_error::{Diagnostic, SqlState};

pub(super) fn create(
    ddl: &Ddl<'_>,
    resolver: Resolver<'_, '_>,
    notices: &mut Notices,
    name: &str,
    schema: Option<&str>,
    if_absent: bool,
) -> error::Result<()> {
    let Some(def) = catalog::NATIVE_EXTENSIONS.iter().find(|e| e.name == name) else {
        let mut report = Diagnostic::error(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!(r#"extension "{name}" is not available"#),
        );
        report.hint = Some(
            "The extension must first be installed on the system where PostgreSQL is running."
                .into(),
        );
        return Err(report.into());
    };
    let schema = match schema {
        Some(schema) => schema,
        None => resolver
            .current_schema()?
            .ok_or(catalog::Error::SchemaNotFound)?,
    };
    if !ddl.install_extension(def, schema)? {
        if !if_absent {
            return Err(Diagnostic::error(
                SqlState::DUPLICATE_OBJECT,
                format!(r#"extension "{name}" already exists"#),
            )
            .into());
        }
        notices.push((
            SqlState::DUPLICATE_OBJECT,
            format!(r#"extension "{name}" already exists, skipping"#),
        ));
    }
    Ok(())
}
