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
use super::{missing_object, report_drop, report_dropped, Ddl, Notices};
use catalog::{Resolver, TableName};
use sql_error::{Diagnostic, SqlState};

impl super::Session {
    pub(super) fn drop_type<'a>(
        &self,
        ddl: &Ddl<'_>,
        resolver: Resolver<'_, 'a>,
        name: TableName<'a>,
        behavior: ddl::DropBehavior,
        domain: bool,
        if_exists: bool,
        notices: &mut Notices,
    ) -> error::Result<()> {
        let schema = (!name.schema.is_empty()).then_some(name.schema);
        let oid = match resolver.type_oid(schema, name.table) {
            Err(catalog::Error::SchemaNotFound) if schema.is_some() => {
                return missing_object(
                    "schema",
                    name.schema,
                    SqlState::INVALID_SCHEMA_NAME,
                    if_exists,
                    notices,
                );
            }
            Ok(None) => {
                let label = schema.map_or_else(
                    || name.table.to_owned(),
                    |ns| format!("{ns}.{}", name.table),
                );
                return missing_object(
                    "type",
                    &label,
                    SqlState::UNDEFINED_OBJECT,
                    if_exists,
                    notices,
                );
            }
            Ok(Some(oid)) => oid,
            Err(error) => return Err(error.into()),
        };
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
            let dropped = ddl.drop_composite(relation.name(), behavior, self.search_path())?;
            report_dropped(dropped, notices);
            return Ok(());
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
        let dependents = resolver.type_dependents(oid)?;
        report_drop(
            ddl.drop_scalar_type(oid, behavior, domain),
            behavior,
            format!("type {label}"),
            dependents,
            notices,
        )
    }
}

fn required_by(label: &str, kind: &str, owner: &str) -> error::Error {
    let mut error = Diagnostic::error(
        SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
        format!("cannot drop type {label} because {kind} {owner} requires it"),
    );
    error.hint = Some(format!("You can drop {kind} {owner} instead."));
    error.into()
}
