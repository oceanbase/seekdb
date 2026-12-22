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

//! Resolve subtype names, collation and ordering independently of column
//! storage. Only the selected catalog OIDs go into the type definition.
use super::opclass::{object_name, resolve_class};
use catalog::{IndexMethod, Oid, RangeSpec, Resolver, TableName};
use parser::{Node, RangeOption};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::{identifier, routines::Volatility};

fn subtype_diff(
    resolver: Resolver<'_, '_>,
    name: TableName<'_>,
    subtype: Oid,
) -> error::Result<Oid> {
    let schema = (!name.schema.is_empty()).then_some(name.schema);
    let signature = || -> error::Result<String> {
        let ty = resolver.format_type(subtype, None)?;
        let prefix =
            schema.map_or_else(String::new, |s| format!("{}.", identifier::quote(s.into())));
        Ok(format!(
            "{prefix}{}({ty}, {ty})",
            identifier::quote(name.table.into())
        ))
    };
    let Some(oid) = resolver.function_oid(schema, name.table, &[subtype, subtype])? else {
        return Err(Diagnostic::error(
            SqlState::UNDEFINED_FUNCTION,
            format!("function {} does not exist", signature()?),
        )
        .into());
    };
    let (result, volatility) = resolver.function_properties(oid)?;
    let invalid = if result != Oid::FLOAT8 {
        Some("must return type double precision")
    } else if volatility != Volatility::Immutable {
        Some("must be immutable")
    } else {
        None
    };
    if let Some(reason) = invalid {
        return Err(Diagnostic::error(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("range subtype diff function {} {reason}", signature()?),
        )
        .into());
    }
    resolver.require_execute(oid)?;
    Ok(oid)
}

pub(super) fn bind<'a>(
    resolver: Resolver<'_, 'a>,
    options: &'a [Node],
) -> error::Result<RangeSpec<'a>> {
    let (mut base, mut class, mut collation, mut multirange) = (None, None, None, None);
    let mut difference = None;
    for node in options {
        let duplicate = match node.range_option().ok_or_else(sql_error::syntax)? {
            RangeOption::SubtypeDiff(name) => difference.replace(object_name(&name)?).is_some(),
            RangeOption::Subtype(ty) => base.replace(ty).is_some(),
            RangeOption::OperatorClass(name) => class.replace(object_name(&name)?).is_some(),
            RangeOption::Collation(name) => collation.replace(object_name(&name)?).is_some(),
            RangeOption::Multirange(name) => multirange
                .replace(resolver.creation_target(object_name(&name)?)?)
                .is_some(),
        };
        if duplicate {
            return Err(Diagnostic::error(
                SqlState::SYNTAX_ERROR,
                "conflicting or redundant options",
            )
            .at_offset(node.span().start)
            .into());
        }
    }
    let ty = base.ok_or_else(|| {
        Diagnostic::error(
            SqlState::SYNTAX_ERROR,
            r#"type attribute "subtype" is required"#,
        )
    })?;
    let subtype =
        crate::ddl::declared_type_oid(resolver, ty)?.ok_or_else(sql_error::unsupported)?;
    let row = resolver
        .type_definition(subtype)?
        .ok_or(catalog::Error::InvalidCatalog)?;
    if row.typtype == "p" {
        return Err(Diagnostic::error(
            SqlState::DATATYPE_MISMATCH,
            format!("range subtype cannot be {}", row.typname),
        )
        .into());
    }
    let input = if row.typtype == "d" {
        row.typbasetype
    } else {
        subtype
    };
    let opclass = resolve_class(resolver, IndexMethod::Btree, input, class)?;
    let collation = if let Some(name) = collation {
        if row.typcollation == Oid::INVALID {
            return Err(Diagnostic::error(
                SqlState::WRONG_OBJECT_TYPE,
                "range collation specified but subtype does not support collation",
            )
            .into());
        }
        resolver
            .collation_oid((!name.schema.is_empty()).then_some(name.schema), name.table)?
            .ok_or_else(|| {
                Diagnostic::error(
                    SqlState::UNDEFINED_OBJECT,
                    format!(
                        r#"collation "{}" for encoding "UTF8" does not exist"#,
                        name.table
                    ),
                )
            })?
    } else {
        row.typcollation
    };
    let subdiff = match difference {
        Some(name) => subtype_diff(resolver, name, subtype)?,
        None => Oid::INVALID,
    };
    Ok(RangeSpec {
        subtype,
        subdiff,
        opclass,
        collation,
        multirange,
    })
}
