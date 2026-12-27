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

//! DROP TYPE and DROP DOMAIN share type lookup, including how IF EXISTS
//! treats a missing schema. Never suppress an authorization failure.
use crate::notices::missing_object;
use crate::notices::Notices;
use catalog::{Oid, Resolver, TableName};
use sql_error::{Diagnostic, SqlState};

pub fn signature_exists(
    resolver: Resolver<'_, '_>, mut node: &parser::Node, notices: &mut Notices,
) -> error::Result<bool> {
    while let Some(parser::CollectionChildren::Array(element)) = node.collection_children() {
        node = element;
    }
    let Some((schema, table)) = parser::expression::declared_type_name(node) else { return Ok(true) };
    let name = TableName { schema: schema.unwrap_or_default(), table };
    Ok(lookup(resolver, name, true, notices)?.is_some())
}

/// IF EXISTS uses the parsed type spelling, including system schema
/// qualification introduced by SQL aliases, before lookup normalizes it.
pub fn signature_label(
    resolver: Resolver<'_, '_>, mut node: &parser::Node, oid: Oid,
) -> Result<String, catalog::Error> {
    let mut suffix = String::new();
    while let Some(parser::CollectionChildren::Array(element)) = node.collection_children() {
        node = element;
        suffix.push_str("[]");
    }
    let Some((schema, name)) = parser::expression::declared_type_name(node) else {
        return resolver.format_type(oid, None);
    };
    Ok(match (schema, node.as_text()) {
        (None, _) | (Some("pg_catalog"), b"text" | b"bool" | b"date") => format!("{name}{suffix}"),
        (Some(ns), _) => format!("{ns}.{name}{suffix}"),
    })
}

pub fn lookup(
    resolver: Resolver<'_, '_>,
    name: TableName<'_>,
    if_exists: bool,
    notices: &mut Notices,
) -> error::Result<Option<Oid>> {
    let schema = (!name.schema.is_empty()).then_some(name.schema);
    let oid = match resolver.type_oid(schema, name.table) {
        Err(catalog::Error::SchemaNotFound) if schema.is_some() => {
            missing_object(
                "schema",
                name.schema,
                SqlState::INVALID_SCHEMA_NAME,
                if_exists,
                notices,
            )?;
            return Ok(None);
        }
        Ok(None) => {
            let label = schema.map_or_else(
                || name.table.to_owned(),
                |ns| format!("{ns}.{}", name.table),
            );
            missing_object(
                "type",
                &label,
                SqlState::UNDEFINED_OBJECT,
                if_exists,
                notices,
            )?;
            return Ok(None);
        }
        Ok(Some(oid)) => oid,
        Err(error) => return Err(error.into()),
    };
    Ok(Some(oid))
}

pub fn resolve<'a>(
    resolver: Resolver<'_, 'a>,
    name: TableName<'a>,
    domain: bool,
    if_exists: bool,
    notices: &mut Notices,
) -> error::Result<Option<Oid>> {
    let Some(oid) = lookup(resolver, name, if_exists, notices)? else { return Ok(None) };
    let row = resolver
        .type_definition(oid)?
        .ok_or(catalog::Error::InvalidCatalog)?;
    if domain && row.typtype != "d" {
        return Err(catalog::Error::NotDomain(name.table.into()).into());
    }
    let label = resolver.format_type(oid, None)?;
    if oid.is_builtin() {
        return Err(Diagnostic::error(
            SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
            format!("cannot drop type {label} because it is required by the database system"),
        )
        .into());
    }
    if row.typtype == "c" {
        let relation = resolver
            .relation(name)?
            .filter(|r| r.oid() == row.typrelid)
            .ok_or(catalog::Error::TableNotFound)?;
        if !relation.is_composite() {
            let kind = if relation.is_view() {
                "view"
            } else if relation.is_sequence() {
                "sequence"
            } else {
                "table"
            };
            return Err(required_by(&label, kind, &label));
        }
        return Ok(Some(oid));
    }
    let owner = if row.typelem != catalog::Oid::INVALID {
        Some(row.typelem)
    } else if row.typtype == "m" {
        resolver.multirange_owner(oid)?
    } else {
        None
    };
    if let Some(parent) = owner {
        return Err(required_by(
            &label,
            "type",
            &resolver.format_type(parent, None)?,
        ));
    }
    Ok(Some(oid))
}

fn required_by(label: &str, kind: &str, owner: &str) -> error::Error {
    let mut error = Diagnostic::error(
        SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
        format!("cannot drop type {label} because {kind} {owner} requires it"),
    );
    error.hint = Some(format!("You can drop {kind} {owner} instead."));
    error.into()
}

pub(crate) fn execute(
    ddl: &crate::Ddl<'_, impl catalog_storage::SchemaChange>,
    targets: Vec<parser::TableReference<'_>>,
    behavior: crate::DropBehavior,
    domain: bool,
    if_exists: bool,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    let dropped = ddl.resolve(|resolver| {
        let mut oids = Vec::with_capacity(targets.len());
        for target in targets {
            let name = binding::declaration::table_name(target)?;
            if let Some(oid) = resolve(resolver, name, domain, if_exists, notices)? {
                oids.push(oid);
            }
        }
        // Lock in canonical order. A dependency between two explicit
        // targets is satisfied by the same DROP, even under RESTRICT.
        oids.sort_unstable();
        oids.dedup();
        ddl.execute(|catalog| {
            let targets = oids.into_iter()
                .map(|oid| catalog.lock_owned_type(oid, domain))
                .collect::<Result<Vec<_>, _>>()?;
            ddl.delete_with_notices(&catalog, &targets, behavior, &mut [], ddl.path)
        })
    })?;
    crate::notices::report_dropped(dropped, notices);
    Ok(if domain { "DROP DOMAIN" } else { "DROP TYPE" })
}
