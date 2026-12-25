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
use binding::declaration::{object_name, resolve_operator_class};
use catalog::{IndexMethod, Oid, RangeSpec, Resolver};
use parser::{Node, RangeOption};
use sql_error::{Diagnostic, SqlState};

pub fn bind<'a>(
    resolver: Resolver<'_, 'a>,
    options: &'a [Node],
) -> error::Result<RangeSpec<'a>> {
    let (mut base, mut class, mut collation, mut multirange) = (None, None, None, None);
    let mut diff = None;
    for node in options {
        let duplicate = match node.range_option().ok_or_else(sql_error::syntax)? {
            RangeOption::Subtype(ty) => base.replace(ty).is_some(),
            RangeOption::SubtypeDiff(name) => diff.replace(object_name(&name)?).is_some(),
            RangeOption::OperatorClass(name) => class.replace(object_name(&name)?).is_some(),
            RangeOption::Collation(name) => collation.replace(object_name(&name)?).is_some(),
            RangeOption::Multirange(name) => {
                let target = object_name(&name)?;
                // A SQL type keyword such as INT denotes pg_catalog.int4.
                if target.schema == "pg_catalog" && resolver.type_oid(Some(target.schema), target.table)?.is_some() {
                    return Err(catalog::Error::TypeExists(target.table.to_owned()).into());
                }
                multirange.replace(resolver.creation_target(target)?).is_some()
            }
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
        binding::declaration::declared_type_oid(resolver, ty)?.ok_or_else(sql_error::unsupported)?;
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
        resolver.domain_type(subtype)?.ok_or(catalog::Error::InvalidCatalog)?.base_type().oid()
    } else if row.typtype == "c" {
        Oid::RECORD
    } else {
        subtype
    };
    let opclass = resolve_operator_class(resolver, IndexMethod::Btree, input, class)?;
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
    let subdiff = match diff {
        Some(name) => bind_subdiff(resolver, name, subtype)?,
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

fn bind_subdiff(
    resolver: Resolver<'_, '_>,
    name: catalog::TableName<'_>,
    subtype: Oid,
) -> error::Result<Oid> {
    let schema = (!name.schema.is_empty()).then_some(name.schema);
    let ty = resolver.format_type(subtype, None)?;
    let qualified = schema.map_or_else(
        || name.table.to_owned(),
        |ns| format!("{ns}.{}", name.table),
    );
    let signature = format!("{qualified}({ty}, {ty})");
    let function = resolver
        .function_oid(schema, name.table, &[subtype, subtype])?
        .ok_or_else(|| {
            Diagnostic::error(
                SqlState::UNDEFINED_FUNCTION,
                format!("function {signature} does not exist"),
            )
        })?;
    let (result, volatility) = resolver.routine_result_and_volatility(function)?;
    let invalid = |reason: &str| {
        Diagnostic::error(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("range subtype diff function {signature} must {reason}"),
        )
    };
    if result != Oid::FLOAT8 {
        return Err(invalid("return type double precision").into());
    }
    if volatility != sql_types::postgres::routines::Volatility::Immutable {
        return Err(invalid("be immutable").into());
    }
    resolver.require_execute(function)?;
    Ok(function)
}
