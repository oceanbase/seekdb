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

//! Resolve named composites and anonymous rows at binding time. Record values use the same
//! physical representation as stored composite columns.
use super::*;
use sql_types::postgres::Oid;

/// A ROW constructor is a non-null record, even when all fields are
/// null. Its descriptor is also needed below projections, e.g. (ROW(...)).f1.
pub(crate) fn anonymous(fields: Vec<Expr>) -> error::Result<Expr> {
    let layout = fields.iter().enumerate()
        .map(|(index, field)| (format!("f{}", index + 1), field.sql_type().unwrap_or(SqlType::NULL)))
        .collect();
    Ok(Expr::Call {
        sql: None,
        function: Function::Record,
        operands: fields.into(),
        return_type: SqlType::anonymous_record(layout).ok_or_else(sql_error::unsupported)?,
        nullable: false,
    })
}

pub(super) fn check_comparable(catalog: &dyn Builtins, a: &SqlType, b: &SqlType) -> error::Result<()> {
    if a == b {
        return Ok(());
    }
    let descriptor = |ty: &SqlType| match ty.record_fields() {
        Some(fields) => Ok(fields.to_vec()),
        None => catalog.composite_fields(ty.oid()),
    };
    let fields = descriptor(a)?;
    let other = descriptor(b)?;
    if let Some(error) = sql_function::record_mismatch(
        fields.iter().map(|(_, ty)| ty),
        other.iter().map(|(_, ty)| ty),
        &|oid| catalog.type_label(oid),
    )? {
        return Err(error.into());
    }
    Ok(())
}

fn named(oid: Oid) -> error::Result<SqlType> {
    SqlType::composite(oid).ok_or_else(sql_error::unsupported)
}

fn construct(function: Function, fields: Vec<Expr>, oid: Oid) -> error::Result<Expr> {
    Ok(Expr::Call {
        sql: None,
        function,
        operands: fields.into(),
        return_type: if oid == Oid::RECORD { oid.sql_type() } else { named(oid)? },
        nullable:false,
    })
}

pub(crate) fn whole_row(
    tables: &crate::Scope<'_>,
    name: &[u8],
    catalog: &dyn Builtins,
) -> error::Result<Option<Expr>> {
    for table in tables {
        use query::RangeTableEntry;
        if table.relation.visible_name() != name {
            continue;
        }
        let oid = match &table.relation {
            RangeTableEntry::Table(relation) if relation.id != catalog_types::Oid::INVALID => {
                let text = |bytes: &[u8]| {
                    String::from_utf8(bytes.to_vec()).map_err(|_| sql_error::unsupported())
                };
                let Some(oid) = catalog.type_oid(Some(&text(&relation.schema)?), &text(&relation.name)?)?
                else {
                    return Ok(None);
                };
                oid
            }
            RangeTableEntry::Generator { function_source: true, argument, ordinality: false, .. }
                if !table.null_extended && argument.sql_type().is_some_and(|ty| ty.base_type().is_composite()) =>
            {
                argument.sql_type().ok_or_else(sql_error::unsupported)?.oid()
            }
            // A scalar table function is also a scalar when referenced by
            // its range name, independently of the output column's name.
            RangeTableEntry::Generator { function_source: true, argument, ordinality: false, .. }
                if table.columns.len() == 1 && argument.sql_type().is_some_and(|ty| ty.oid() != Oid::RECORD) =>
            {
                return Ok(Some(Expr::Column(query::ColumnRef::Column(table.column_ref(&table.columns[0])))));
            }
            // The range row includes column aliases and optional ordinality.
            RangeTableEntry::Generator {
                argument: Expr::Call { function: Function::UnnestArrays, .. }, ..
            } if !table.null_extended => Oid::RECORD,
            // Materialized CTEs have a scan handle but no catalog row type.
            RangeTableEntry::Derived { .. }
            | RangeTableEntry::Generator {
                function_source: true,
                ..
            } => Oid::RECORD,
            RangeTableEntry::Table(_) | RangeTableEntry::CommonTable { .. } if !table.null_extended => Oid::RECORD,
            _ => continue,
        };
        let fields = table
            .columns
            .iter()
            .filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible)
            .map(|column| Expr::Column(query::ColumnRef::Column(table.column_ref(column))))
            .collect();
        let mut row = construct(Function::WholeRow(table.id, 0), fields, oid)?;
        if oid == Oid::RECORD {
            let fields = table.columns.iter().filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible)
                .map(|c| Ok((String::from_utf8(c.name.clone())?, c.column_type.sql_type.clone())))
                .collect::<error::Result<_>>()?;
            if let Expr::Call { return_type, .. } = &mut row {
                *return_type = SqlType::anonymous_record(fields).ok_or_else(sql_error::unsupported)?;
            }
        } else if let RangeTableEntry::Generator { argument, .. } = &table.relation {
            if let Expr::Call { return_type, .. } = &mut row {
                *return_type = argument.sql_type().ok_or_else(sql_error::unsupported)?;
            }
        }
        return Ok(Some(row));
    }
    Ok(None)
}

pub(super) fn array(
    catalog: &dyn Builtins,
    value: Expr,
    target: SqlType,
    element: Oid,
    context: Coercion,
) -> error::Result<Expr> {
    if value.sql_type().is_some_and(|ty| ty.base_type() == &target) {
        return Ok(value);
    }
    if matches!(value, Expr::Null) {
        return super::call(Function::Cast, vec![value], target);
    }
    let domain = catalog.domain_type(element)?;
    let convert = |value: Expr, mode: Coercion| -> error::Result<Expr> {
        let Some(ty) = &domain else { return cast(catalog, value, element, mode) };
        if value.sql_type().as_ref() == Some(ty) { return Ok(value); }
        let base = ty.base_type().clone();
        if base.is_composite() {
            return cast(catalog, value, base.oid(), mode);
        }
        super::coerce_array_element(catalog, value, ty.clone(), mode)
    };
    if let Expr::Call { function: Function::ArrayConstructor, operands, .. } = value {
        let fields = operands.into_vec().into_iter()
            .map(|row| {
                if matches!(row, Expr::Call { function: Function::ArrayConstructor, .. }) {
                    array(catalog, row, target.clone(), element, context)
                } else {
                    convert(row, context)
                }
            })
            .collect::<error::Result<Vec<_>>>()?;
        return Ok(Expr::Call {
            sql: None, function: Function::ArrayConstructor, operands: fields.into(),
            return_type: target, nullable: false,
        });
    }
    let Expr::Literal(literal) = value else { return Err(sql_error::unsupported()) };
    if literal.form != LiteralForm::Text { return Err(sql_error::unsupported()); }
    let input = std::str::from_utf8(&literal.bytes)?;
    let delim = target.domain_array_storage().map_or(',', Oid::typdelim);
    let mut elements = Vec::new();
    let dimensions = sql_types::postgres::Array::visit_with(input, delim, |item| {
        elements.push(item.map(str::to_owned));
        Ok::<(), ()>(())
    })
    .map_err(|_| Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, "malformed array literal"))?;
    let lower = dimensions.first().map_or(1, |d| d.lower);
    if lower != 1 || dimensions.len() > 1 { return Err(sql_error::unsupported()); }
    let mut fields = Vec::with_capacity(elements.len());
    for text in elements {
        let expr = match text {
            None => Expr::Null,
            Some(value) => Expr::Literal(Box::new(query::Literal {
                bytes: value.into_bytes().into_boxed_slice(),
                return_type: literal.return_type.clone(),
                form: LiteralForm::Text,
            })),
        };
        fields.push(convert(expr, Coercion::Assignment)?);
    }
    Ok(Expr::Call {
        sql: None, function: Function::ArrayConstructor, operands: fields.into(),
        return_type: target, nullable: false,
    })
}

// Anonymous records have no catalog descriptor to look up at execution.
// Expand JSON value arguments while their output labels are still in scope.
pub(crate) fn bind_json_rows(
    tables: &crate::Scope<'_>,
    expr: &mut Expr,
) -> error::Result<()> {
    use sql_types::postgres::builtins::procedure;
    use sql_types::postgres::routines::SessionFunction;
    let mut direct = false;
    let (values, keys): (&mut [Expr], bool) = match expr {
        Expr::Call { function: Function::SqlJson(options), operands, .. } => match options.op {
            sql_types::postgres::sql_json::Operation::Array => (operands, false),
            sql_types::postgres::sql_json::Operation::Object => (operands, true),
            _ => return Ok(()),
        },
        Expr::Call { function, operands, .. } => match function.implementation() {
            Some(Implementation::Session(SessionFunction::ToJson(_))) => {
                direct = true;
                (operands, false)
            }
            Some(Implementation::Session(SessionFunction::ToJsonb(_) | SessionFunction::JsonBuild { object: false, .. })) => (operands, false),
            Some(Implementation::Session(SessionFunction::JsonBuild { object: true, .. })) => (operands, true),
            _ => return Ok(()),
        },
        Expr::Aggregate(agg) => {
            let Some(kind) = agg.function.and_then(|f| procedure::json_aggregate(f.oid)) else { return Ok(()) };
            (&mut agg.arguments, kind.object)
        }
        Expr::Window(window) => {
            let Some(kind) = procedure::json_aggregate(window.function.oid) else { return Ok(()) };
            (&mut window.arguments, kind.object)
        }
        _ => return Ok(()),
    };
    for (i, value) in values.iter_mut().enumerate() {
        if keys && i % 2 == 0 {
            continue;
        }
        bind_json_value(tables, value)?;
    }
    if direct && matches!(values.first(), Some(Expr::Call { function: Function::JsonRecord { .. }, .. })) {
        let mut record = std::mem::replace(&mut values[0], Expr::Null);
        if let [_, flag] = values {
            let Expr::Call { function, operands, nullable, .. } = &mut record else { unreachable!() };
            *function = Function::JsonRecord { pretty: true };
            *nullable = flag.nullable();
            let mut args = std::mem::take(operands).into_vec();
            args.insert(1, std::mem::replace(flag, Expr::Null));
            *operands = args.into();
        }
        *expr = record;
    }
    Ok(())
}

// Record arrays lose their anonymous field names once reduced to array
// text. Serialize their elements while the input descriptor is available.
// Preserve the original argument for DISTINCT, which compares SQL rows.
fn bind_json_value(tables: &crate::Scope<'_>, value: &mut Expr) -> error::Result<()> {
    use sql_types::postgres::builtins::procedure::ARRAY_AGG;
    match value {
        Expr::Aggregate(agg) if !agg.distinct && agg.function.is_some_and(|f| f.oid == ARRAY_AGG)
            && matches!(agg.return_type.as_ref().map(SqlType::oid), Some(Oid::RECORD_ARRAY)) => {
            let [element] = agg.arguments.as_mut_slice() else { return Err(sql_error::invalid_row()) };
            bind_json_value(tables, element)?;
            if matches!(element, Expr::Call { function: Function::JsonRecord { .. }, .. }) {
                agg.return_type = Some(Oid::JSON_ARRAY.sql_type());
            }
            return Ok(());
        }
        Expr::Call { function: Function::ArrayConstructor, operands, return_type, .. }
            if return_type.oid() == Oid::RECORD_ARRAY => {
            for field in operands.iter_mut() { bind_json_value(tables, field)?; }
            if operands.iter().all(|v| matches!(v, Expr::Null | Expr::Call { function: Function::JsonRecord { .. }, .. })) {
                *return_type = Oid::JSON_ARRAY.sql_type();
            } else {
                return Err(sql_error::unsupported());
            }
            return Ok(());
        }
        _ => {}
    }
    let Expr::Call { function, return_type, operands, .. } = value else { return Ok(()) };
    let labels = match function {
        Function::WholeRow(id, 0) if return_type.oid() == Oid::RECORD => {
            let table = tables.iter().find(|t| t.id == *id).ok_or_else(sql_error::unsupported)?;
            table.columns.iter().filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible)
                .map(|c| c.name.clone()).collect::<Vec<_>>()
        }
        Function::Record | Function::RecordLiteral if return_type.is_composite() => return Ok(()),
        Function::Record | Function::RecordLiteral => return_type.record_fields()
            .map(|fields| fields.iter().map(|(name, _)| name.as_bytes().to_vec()).collect())
            .unwrap_or_else(|| (1..=operands.len()).map(|i| format!("f{i}").into_bytes()).collect()),
        _ => return Ok(()),
    };
    if labels.len() != operands.len() { return Err(sql_error::unsupported()); }
    for field in operands.iter_mut() {
        bind_json_value(tables, field)?;
    }
    let mut args = Vec::with_capacity(1 + labels.len());
    args.push(std::mem::replace(value, Expr::Null));
    for label in labels {
        args.push(crate::scalar::text_literal(std::borrow::Cow::Owned(label),
            Oid::TEXT.sql_type().text_collation().ok_or_else(sql_error::invalid_row)?,
            LiteralForm::Text).ok_or_else(sql_error::unsupported)?);
    }
    *value = Expr::Call { function: Function::JsonRecord { pretty: false }, operands: args.into(), return_type: Oid::JSON.sql_type(),
        nullable: false, sql: None };
    Ok(())
}

pub(super) fn cast(catalog: &dyn Builtins, value: Expr, oid: Oid, context: Coercion) -> error::Result<Expr> {
    // INSERT SELECT parameters can carry a domain over this row type.
    // The representation is already the base record. Keep the expression
    // intact so that source domain checks still run.
    let target = named(oid)?;
    if value.sql_type().is_some_and(|ty| ty.base_type() == &target) {
        return Ok(value);
    }
    let value = if let Expr::Row(fields) = value {
        anonymous(fields)?
    } else {
        value
    };
    let fields = catalog.composite_fields(oid)?;
    if let Some(source) = value.sql_type().filter(|ty| ty.is_composite()) {
        if catalog.inherits_row_type(source.oid(), oid)? {
            if matches!(&value, Expr::Call { function: Function::Cast, operands, .. }
                if matches!(operands.as_ref(), [Expr::Null])) {
                return super::call(Function::Cast, vec![Expr::Null], target);
            }
            // Parent fields need not be a prefix in multiple inheritance.
            // Only project constructors whose fields can safely be reordered.
            if let Expr::Call { function: Function::Record | Function::RecordLiteral | Function::WholeRow(..),
                operands, nullable: false, .. } = &value {
                let source_fields = catalog.composite_fields(source.oid())?;
                let mut projected = Vec::with_capacity(fields.len());
                if operands.len() != source_fields.len() {
                    return Err(sql_error::unsupported());
                }
                if operands.iter().any(Expr::is_volatile) {
                    return super::call(Function::Cast, vec![value], target);
                }
                for field in &fields {
                    let i = source_fields.iter().position(|f| f == field).ok_or_else(sql_error::invalid_row)?;
                    projected.push(operands[i].clone());
                }
                return construct(Function::Record, projected, oid);
            }
            // Evaluate arbitrary child expressions once. Rebuilding a ROW from
            // individual field reads would also lose a NULL composite.
            return super::call(Function::Cast, vec![value], target);
        }
        return Err(Diagnostic::error(
            SqlState::CANNOT_COERCE,
            format!(
                "cannot cast type {} to {}",
                catalog.type_label(source.oid())?,
                catalog.type_label(oid)?
            ),
        )
        .into());
    }
    let field_value = |value: Expr, ty: SqlType| {
        if ty.is_domain() && value.sql_type().as_ref() != Some(&ty) {
            let base = coerce(catalog, value, ty.base_type().clone(), Coercion::Explicit)?;
            super::call(Function::DomainCast(ty.oid(), None), vec![base], ty)
        } else {
            coerce(catalog, value, ty, Coercion::Explicit)
        }
    };
    match value {
        Expr::Null => super::call(Function::Cast, vec![Expr::Null], target),
        Expr::Call {
            function: Function::Record | Function::RecordLiteral | Function::WholeRow(..),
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
                .map(|(v, (_, ty))| field_value(v, ty))
                .collect::<error::Result<_>>()?;
            construct(Function::Record, values, oid)
        }
        Expr::Literal(ref lit) if lit.form == LiteralForm::Text => {
            let values = sql_types::postgres::record::parse_typed(&lit.bytes, fields.len())
                .map_err(|detail| {
                    let mut error = Diagnostic::error(
                        SqlState::INVALID_TEXT_REPRESENTATION,
                        format!(
                            r#"malformed record literal: "{}""#,
                            String::from_utf8_lossy(&lit.bytes)
                        ),
                    );
                    error.detail = Some(detail.into());
                    error
                })?;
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
                    field_value(expr, ty)
                })
                .collect::<error::Result<_>>()?;
            construct(Function::RecordLiteral, operands, oid)
        }
        value if context == Coercion::Explicit && matches!(value.sql_type().and_then(|t| t.builtin()),
            Some(Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR)) => {
            super::call(Function::RecordInput(oid), vec![value], target)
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
