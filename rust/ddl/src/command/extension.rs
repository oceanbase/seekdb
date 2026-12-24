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

use super::{Ddl, Notices};
use sql_error::{Diagnostic, SqlState};

pub(super) fn create(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    runtime: &impl super::execute::Definitions,
    notices: &mut Notices,
    name: &str,
    schema: Option<&str>,
    if_absent: bool,
) -> error::Result<()> {
    let snapshot = ddl.storage.view()?;
    let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
    let native = catalog::NATIVE_EXTENSIONS.iter().find(|e| e.name == name);
    let schema = match schema {
        Some(schema) => schema,
        None => resolver
            .current_schema()?
            .ok_or(catalog::Error::SchemaNotFound)?,
    };
    let installed = if resolver.extension_exists(name)? {
        false
    } else if let Some(def) = native {
        ddl.install_extension(def, schema)?
    } else {
        runtime.install_package(name, schema, notices)?
    };
    if !installed {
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
