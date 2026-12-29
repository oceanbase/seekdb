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

//! A named type has one creation or alteration target. DROP resolves a list in type_drop.
use super::{base, composite, domain, range};
use binding::declaration::table_name;
use crate::command::drop_behavior;
use crate::host::{Execution, Routines};
use crate::notices::Notices;
use crate::table::alter::{self, AttributeAction};
use crate::{Ddl, DropBehavior};
use catalog::{Oid, Resolver, TableName};
use catalog_storage::SchemaChange;
use parser::{Node, NodeKind, TableReference};

pub(crate) struct TypeCommand<'sql> {
    target: TableReference<'sql>,
    action: Action<'sql>,
}

enum Action<'a> {
    Base(&'a [Node]),
    Range(&'a [Node]),
    Enum(&'a [Node]),
    AddValue {
        label: &'a str,
        neighbor: Option<(&'a str, bool)>,
        if_absent: bool,
    },
    RenameValue(&'a str, &'a str),
    Domain(&'a Node, &'a [Node]),
    AlterDomain(&'a Node, DropBehavior),
    Composite(&'a [Node]),
    AlterComposite(Vec<AttributeAction<'a>>),
    Owner { role: &'a str, domain: bool },
    Name {
        change: NameChange<'a>,
        domain: bool,
    },
}

enum NameChange<'a> {
    Rename(&'a str),
    SetSchema(&'a str),
}

impl<'sql> TypeCommand<'sql> {
    pub(crate) fn prepare(
        node: &'sql Node,
        target: TableReference<'sql>,
        elements: &'sql [Node],
    ) -> error::Result<Self> {
        use Action::*;
        use NodeKind as K;
        let action = match (node.kind(), elements) {
            (K::CreateBaseType, _) => Base(elements),
            (K::CreateRange, _) => Range(elements),
            (K::CreateEnum, _) => Enum(elements),
            (K::AddEnumValue, [label, ..]) => {
                let (if_absent, after) = node.enum_add_options().ok_or_else(sql_error::syntax)?;
                let label = std::str::from_utf8(label.as_text())?;
                let neighbor = elements
                    .get(1)
                    .map(|n| std::str::from_utf8(n.as_text()))
                    .transpose()?
                    .map(|name| (name, after));
                AddValue {
                    label,
                    neighbor,
                    if_absent,
                }
            }
            (K::RenameEnumValue, [old, new]) => RenameValue(
                std::str::from_utf8(old.as_text())?,
                std::str::from_utf8(new.as_text())?,
            ),
            (K::CreateDomain, [base, attributes @ ..]) => Domain(base, attributes),
            (kind @ (K::TypeOwner | K::DomainOwner), [role]) => Owner {
                role: std::str::from_utf8(role.as_text())?,
                domain: kind == K::DomainOwner,
            },
            (K::AlterDomain, [action]) => AlterDomain(action, drop_behavior(action)),
            (K::CreateComposite, _) => Composite(elements),
            (K::AlterComposite, _) => AlterComposite(alter::attributes(elements)?),
            (
                kind @ (K::MoveComposite | K::MoveDomain | K::RenameType | K::RenameDomain),
                [dest],
            ) => {
                let dest = std::str::from_utf8(dest.as_text())?;
                let change = if matches!(kind, K::RenameType | K::RenameDomain) {
                    NameChange::Rename(dest)
                } else {
                    NameChange::SetSchema(dest)
                };
                Name {
                    change,
                    domain: matches!(kind, K::MoveDomain | K::RenameDomain),
                }
            }
            _ => return Err(sql_error::syntax()),
        };
        Ok(Self { target, action })
    }

    pub(crate) fn allowed_in_function(&self) -> bool {
        matches!(
            self.action,
            Action::Domain(..) | Action::Range(_) | Action::Enum(_) | Action::AlterComposite(_)
        )
    }

    pub(crate) fn allowed_in_block(&self) -> bool {
        self.allowed_in_function() || matches!(self.action, Action::Composite(_) | Action::AlterDomain(..))
    }

    pub(crate) fn creation_target(&self) -> Option<TableReference<'sql>> {
        match self.action {
            Action::Base(_)
            | Action::Range(_)
            | Action::Enum(_)
            | Action::Domain(..)
            | Action::Composite(_) => Some(self.target),
            _ => None,
        }
    }

    pub(crate) fn creates_temporary_type(&self) -> bool {
        let temporary = self.target.schema == Some(b"pg_temp");
        match self.action {
            Action::Domain(..) | Action::Enum(_) => temporary,
            Action::Range(options) => {
                temporary
                    || options.iter().any(|option| {
                        matches!(option.range_option(), Some(parser::RangeOption::Multirange(name))
                    if name.schema.is_some_and(|s| s.as_text() == b"pg_temp"))
                    })
            }
            _ => false,
        }
    }

    pub(crate) fn execute(
        self,
        ddl: &Ddl<'_, impl SchemaChange>,
        runtime: &(impl Execution + Routines),
        notices: &mut Notices,
    ) -> error::Result<&'static str> {
        use Action::*;
        let target = self.target;
        ddl.resolve(|resolver| {
            let tag = match self.action {
                Base(options) => {
                    let name = resolver.creation_target(table_name(target)?)?;
                    base::create(ddl, resolver, name, options)?;
                    "CREATE TYPE"
                }
                Range(options) => {
                    let name = resolver.creation_target(table_name(target)?)?;
                    let spec = range::bind(resolver, options)?;
                    ddl.execute(|catalog| Ok(catalog.stage_range(name, spec)?))?;
                    "CREATE TYPE"
                }
                Enum(labels) => {
                    let labels = labels
                        .iter()
                        .map(|label| std::str::from_utf8(label.as_text()))
                        .collect::<Result<Vec<_>, _>>()?;
                    let name = resolver.creation_target(table_name(target)?)?;
                    ddl.execute(|catalog| Ok(catalog.stage_enum(name, &labels)?))?;
                    "CREATE TYPE"
                }
                AddValue {
                    label,
                    neighbor,
                    if_absent,
                } => {
                    let oid = type_oid(resolver, table_name(target)?)?;
                    let added = ddl.execute(|catalog| {
                        Ok(catalog.add_enum_value(oid, label, neighbor, if_absent)?)
                    })?;
                    if added.is_none() {
                        notices.push((
                            sql_error::SqlState::SUCCESSFUL_COMPLETION,
                            format!(r#"enum label "{label}" already exists, skipping"#),
                        ));
                    }
                    "ALTER TYPE"
                }
                RenameValue(old, new) => {
                    let oid = type_oid(resolver, table_name(target)?)?;
                    ddl.execute(|catalog| Ok(catalog.rename_enum_value(oid, old, new)?))?;
                    "ALTER TYPE"
                }
                Domain(base, attributes) => {
                    domain::create_domain(runtime, ddl, resolver, target, base, attributes)?;
                    "CREATE DOMAIN"
                }
                AlterDomain(action, behavior) => {
                    domain::alter_domain(
                        runtime,
                        ddl,
                        resolver,
                        table_name(target)?,
                        action,
                        behavior,
                        notices,
                    )?;
                    "ALTER DOMAIN"
                }
                Composite(elements) => {
                    composite::create(runtime, ddl, resolver, target, elements)?;
                    "CREATE TYPE"
                }
                AlterComposite(actions) => {
                    composite::alter_composite(runtime, ddl, resolver, target, actions, notices)?;
                    "ALTER TYPE"
                }
                Owner { role, domain } => {
                    let oid = type_oid(resolver, table_name(target)?)?;
                    if let Some(range) = resolver.multirange_owner(oid)? {
                        let label = resolver.format_type(oid, None)?;
                        let parent = resolver.format_type(range, None)?;
                        let mut error = sql_error::Diagnostic::error(
                            sql_error::SqlState::WRONG_OBJECT_TYPE,
                            format!("cannot alter multirange type {label}"),
                        );
                        error.hint = Some(format!(
                            "You can alter type {parent}, which will alter the multirange type as well."
                        ));
                        return Err(error.into());
                    }
                    ddl.execute_with_role_dependencies(|catalog| {
                        Ok(catalog.change_type_owner(oid, domain, role)?)
                    })?;
                    if domain { "ALTER DOMAIN" } else { "ALTER TYPE" }
                }
                Name { change, domain } => {
                    alter_name(ddl, resolver, target, change, domain)?;
                    if domain { "ALTER DOMAIN" } else { "ALTER TYPE" }
                }
            };
            Ok(tag)
        })
    }
}

fn type_oid(resolver: Resolver<'_, '_>, name: TableName<'_>) -> error::Result<Oid> {
    resolver
        .type_oid((!name.schema.is_empty()).then_some(name.schema), name.table)?
        .ok_or_else(|| catalog::Error::TypeNotFound(name.table.into()).into())
}

fn alter_name(
    ddl: &Ddl<'_, impl SchemaChange>,
    resolver: Resolver<'_, '_>,
    target: TableReference<'_>,
    change: NameChange<'_>,
    domain: bool,
) -> error::Result<()> {
    let name = table_name(target)?;
    let oid = type_oid(resolver, name)?;
    let row = resolver
        .type_definition(oid)?
        .ok_or(catalog::Error::InvalidCatalog)?;
    if domain && row.typtype != "d" {
        return Err(catalog::Error::NotDomain(name.table.into()).into());
    }
    match change {
        NameChange::Rename(dest) => {
            if row.typelem != catalog::Oid::INVALID
                || (row.typtype == "c"
                    && !resolver
                        .relation(name)?
                        .is_some_and(|r| r.is_composite() && r.oid() == row.typrelid))
            {
                let label = resolver.format_type(oid, None)?;
                let (message, hint) = if row.typelem != catalog::Oid::INVALID {
                    let element = resolver.format_type(row.typelem, None)?;
                    (
                        format!("cannot alter array type {label}"),
                        format!(
                            "You can alter type {element}, which will alter the array type as well."
                        ),
                    )
                } else {
                    (
                        format!("{label} is a table's row type"),
                        "Use ALTER TABLE instead.".into(),
                    )
                };
                let mut error =
                    sql_error::Diagnostic::error(sql_error::SqlState::WRONG_OBJECT_TYPE, message);
                error.hint = Some(hint);
                return Err(error.into());
            }
            ddl.execute(|catalog| Ok(catalog.rename_type(oid, domain, dest)?))?;
        }
        NameChange::SetSchema(schema) => {
            let object = if row.typtype == "c" {
                catalog::SchemaObject::Composite(super::type_source(resolver, target)?)
            } else {
                catalog::SchemaObject::ScalarType { oid, domain }
            };
            ddl.transfer(object, schema)?;
        }
    }
    Ok(())
}
