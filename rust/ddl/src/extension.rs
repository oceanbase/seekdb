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

//! Extension registration, allowed installation commands and membership.
use crate::host::{Execution, Package, Routines};
use crate::notices::{Notices, report_dropped};
use crate::command::Operation;
use crate::{Ddl, DropBehavior};
use catalog::ExtensionUpdate;
use catalog_storage::SchemaChange;
use sql_error::{Diagnostic, SqlState};

pub(crate) struct Installation<'a> {
    pub schema: &'a str,
    pub oid: catalog::Oid,
    pub module: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn create(
    ddl: &Ddl<'_, impl SchemaChange>,
    runtime: &(impl Routines + Execution),
    notices: &mut Notices,
    name: &str,
    schema: Option<&str>,
    version: Option<&str>,
    if_absent: bool,
    superuser: bool,
) -> error::Result<()> {
    let (schema, exists) = ddl.resolve(|resolver| {
        let schema = match schema {
            Some(schema) => schema,
            None => resolver
                .current_schema()?
                .ok_or(catalog::Error::SchemaNotFound)?,
        };
        Ok((schema, resolver.extension_exists(name)?))
    })?;
    let installed = if exists {
        false
    } else if let Some(def) = catalog::NATIVE_EXTENSIONS.iter().find(|e| e.name == name) {
        let version = version.unwrap_or(def.version);
        if !def.has_version(version) {
            return Err(unknown_version(name, version));
        }
        ddl.execute(|catalog| Ok(catalog.install_extension(def, schema, version)?))?
    } else {
        install(ddl, runtime, notices, name, schema, version, superuser)?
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

fn install(
    ddl: &Ddl<'_, impl SchemaChange>,
    runtime: &(impl Routines + Execution),
    notices: &mut Notices,
    name: &str,
    schema: &str,
    version: Option<&str>,
    superuser: bool,
) -> error::Result<bool> {
    let package = runtime.package(name)?;
    if let Some(version) = version.filter(|&v| v != package.version()) {
        return Err(unknown_version(name, version));
    }
    let registration = ddl.execute(|catalog| {
        Ok(catalog.register_extension(name, schema, package.version(), package.relocatable())?)
    })?;
    let Some((oid, _)) = registration else {
        return Ok(false);
    };
    let installation = Installation {
        schema,
        oid,
        module: package.module(),
    };
    // Scripts share the outer savepoint. Allow only new unqualified functions
    // so a package cannot take ownership of an existing object.
    package.commands(|command| {
        let Operation::Function(functions, behavior) = command.0 else {
            return Err(sql_error::unsupported());
        };
        for syntax in functions {
            if syntax.target != parser::RoutineTarget::Function
                || syntax.name.schema.is_some()
                || syntax.body.as_ref().is_none_or(|body| body.replace)
            {
                return Err(sql_error::unsupported());
            }
            runtime.with_resolver(|resolver| {
                crate::routine::execute(
                    ddl,
                    runtime,
                    resolver,
                    syntax,
                    behavior,
                    notices,
                    Some(&installation),
                    superuser,
                )
            })?;
        }
        Ok(())
    })?;
    Ok(true)
}

pub(crate) fn update(
    ddl: &Ddl<'_, impl SchemaChange>,
    runtime: &impl Routines,
    notices: &mut Notices,
    name: &str,
    version: Option<&str>,
) -> error::Result<()> {
    let target = match (version, catalog::NATIVE_EXTENSIONS.iter().find(|e| e.name == name)) {
        (Some(version), _) => Some(version.to_owned()),
        (None, Some(def)) => Some(def.version.to_owned()),
        (None, None) => runtime.package(name).ok().map(|package| package.version().to_owned()),
    };
    let message = match ddl.execute(|catalog| Ok(catalog.update_extension(name, target.as_deref())?))? {
        ExtensionUpdate::Updated => return Ok(()),
        ExtensionUpdate::Current(version) => {
            notices.push((
                SqlState::SUCCESSFUL_COMPLETION,
                format!(r#"version "{version}" of extension "{name}" is already installed"#),
            ));
            return Ok(());
        }
        ExtensionUpdate::Missing => {
            return Err(Diagnostic::error(SqlState::UNDEFINED_OBJECT, format!(r#"extension "{name}" does not exist"#)).into());
        }
        ExtensionUpdate::NoPath(from) => match target {
            Some(to) => format!(r#"extension "{name}" has no update path from version "{from}" to version "{to}""#),
            None => format!(r#"extension "{name}" has no update path from version "{from}""#),
        },
    };
    Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, message).into())
}

fn unknown_version(name: &str, version: &str) -> error::Error {
    Diagnostic::error(
        SqlState::INVALID_PARAMETER_VALUE,
        format!(r#"extension "{name}" has no installation script nor update path for version "{version}""#),
    )
    .into()
}

pub(crate) fn drop(
    ddl: &Ddl<'_, impl SchemaChange>,
    name: &str,
    if_exists: bool,
    behavior: DropBehavior,
    notices: &mut Notices,
) -> error::Result<()> {
    let removed = ddl.execute(|catalog| {
        let Some(target) = catalog.extension_for_drop(name)? else {
            return Ok(None);
        };
        ddl.delete_with_notices(&catalog, &[target], behavior, &mut [], ddl.path)
            .map(Some)
    })?;
    if let Some(objects) = removed {
        report_dropped(objects, notices);
    } else if if_exists {
        notices.push((
            SqlState::UNDEFINED_OBJECT,
            format!(r#"extension "{name}" does not exist, skipping"#),
        ));
    } else {
        return Err(Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!(r#"extension "{name}" does not exist"#),
        )
        .into());
    }
    Ok(())
}
