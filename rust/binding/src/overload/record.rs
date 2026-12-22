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

//! Resolve the named composite at binding time. Record values use the same
//! physical representation as stored composite columns.
use super::*;
use sql_types::postgres::Oid;

fn named(oid: Oid) -> SqlType {
    SqlType::composite(oid).expect("catalog composite type")
}

fn construct(function: Function, fields: Vec<Expr>, oid: Oid) -> error::Result<Expr> {
    Ok(Expr::Call {
        sql: None,
        function,
        operands: fields.into(),
        return_type:named(oid),
        nullable:false,
    })
}

pub(crate) fn whole_row(
    tables: &crate::Scope<'_>,
    name: &[u8],
    catalog: &dyn Builtins,
) -> error::Result<Option<Expr>> {
    for table in tables {
        let query::RangeTableEntry::Table(relation) = &table.relation else {
            continue;
        };
        if relation.alias.as_deref().unwrap_or(&relation.name) != name {
            continue;
        }
        let text =
            |bytes: &[u8]| String::from_utf8(bytes.to_vec()).map_err(|_| sql_error::unsupported());
        let Some(oid) = catalog.type_oid(Some(&text(&relation.schema)?), &text(&relation.name)?)?
        else {
            return Ok(None);
        };
        let fields = table
            .columns
            .iter()
            .filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible)
            .map(|column| Expr::Column(query::ColumnRef::Column(table.column_ref(column))))
            .collect();
        return construct(Function::WholeRow(table.id), fields, oid).map(Some);
    }
    Ok(None)
}

pub(super) fn array(
    catalog: &dyn Builtins,
    value: Expr,
    target: SqlType,
    element: Oid,
) -> error::Result<Expr> {
    if value.sql_type().as_ref() == Some(&target) {
        return Ok(value);
    }
    if matches!(value, Expr::Null) {
        return super::call(Function::Cast, vec![value], target);
    }
    if let Expr::Call { function: Function::ArrayConstructor, operands, .. } = value {
        let fields = operands.into_vec().into_iter().map(|item| {
            if matches!(item, Expr::Call { function: Function::ArrayConstructor, .. }) {
                array(catalog, item, target.clone(), element)
            } else {
                cast(catalog, item, element, Coercion::Explicit)
            }
        }).collect::<error::Result<_>>()?;
        return Ok(Expr::Call {
            sql: None, function: Function::ArrayConstructor, operands: fields,
            return_type: target, nullable: false,
        });
    }
    let Expr::Literal(literal) = value else { return Err(sql_error::unsupported()) };
    if literal.form != LiteralForm::Text { return Err(sql_error::unsupported()); }
    let input = std::str::from_utf8(&literal.bytes)?;
    let array = sql_types::postgres::Array::parse(input, Oid::TEXT_ARRAY)
        .ok_or_else(|| Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, "malformed array literal"))?;
    if array.dimensions.len() > 1 || array.dimensions.first().is_some_and(|d| d.lower != 1) { return Err(sql_error::unsupported()); }
    let mut fields = Vec::with_capacity(array.elements.len());
    for text in array.elements {
        let expr = match text {
            None => Expr::Null,
            Some(value) => Expr::Literal(Box::new(query::Literal {
                bytes: value.into_bytes().into_boxed_slice(),
                return_type: literal.return_type.clone(),
                form: LiteralForm::Text,
            })),
        };
        fields.push(cast(catalog, expr, element, Coercion::Explicit)?);
    }
    Ok(Expr::Call {
        sql: None, function: Function::ArrayConstructor, operands: fields.into(),
        return_type: target, nullable: false,
    })
}

pub(super) fn cast(catalog: &dyn Builtins, value: Expr, oid: Oid, context: Coercion) -> error::Result<Expr> {
    let fields = catalog.composite_fields(oid)?;
    if value.sql_type() == Some(named(oid)) {
        return Ok(value);
    }
    match value {
        Expr::Null => super::call(Function::Cast, vec![Expr::Null], named(oid)),
        Expr::Call {
            function: Function::Record | Function::RecordLiteral,
            operands,
            ..
        } => {
            if operands.len() != fields.len() {
                return Err(Diagnostic::error(
                    SqlState::CANNOT_COERCE,
                    "record has wrong number of columns",
                )
                .into());
            }
            let values = operands
                .into_vec()
                .into_iter()
                .zip(fields)
                .map(|(v, (_, ty))| coerce(catalog, v, ty, Coercion::Explicit))
                .collect::<error::Result<_>>()?;
            construct(Function::Record, values, oid)
        }
        Expr::Literal(ref lit) if lit.form == LiteralForm::Text => {
            let invalid = || {
                Diagnostic::error(
                    SqlState::INVALID_TEXT_REPRESENTATION,
                    "malformed record literal",
                )
            };
            let values = if fields.is_empty() && lit.bytes.as_ref() == b"()" {
                Vec::new()
            } else {
                sql_types::postgres::record::parse(&lit.bytes).map_err(|_| invalid())?
            };
            if values.len() != fields.len() {
                return Err(invalid().into());
            }
            let operands = values
                .into_iter()
                .zip(fields)
                .map(|(value, (_, ty))| {
                    let expr = match value {
                        None => Expr::Null,
                        Some(data) => Expr::Literal(Box::new(query::Literal {
                            bytes: data.into_boxed_slice(),
                            return_type:lit.return_type.clone(),
                            form: LiteralForm::Text,
                        })),
                    };
                    coerce(catalog, expr, ty, Coercion::Explicit)
                })
                .collect::<error::Result<_>>()?;
            construct(Function::RecordLiteral, operands, oid)
        }
        value if context == Coercion::Explicit && matches!(value.sql_type().and_then(|t| t.builtin()),
            Some(Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR)) => {
            super::call(Function::RecordInput(oid), vec![value], named(oid))
        }
        value if input(&value).is_some() => {
            let state = if context == Coercion::Assignment {
                SqlState::DATATYPE_MISMATCH
            } else {
                SqlState::CANNOT_COERCE
            };
            let source = catalog.type_label(input(&value).unwrap())?;
            let target = catalog.type_label(oid)?;
            Err(Diagnostic::error(state, format!("cannot cast type {source} to {target}")).into())
        }
        _ => Err(sql_error::unsupported()),
    }
}
