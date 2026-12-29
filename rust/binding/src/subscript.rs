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

//! Binding for a subscripted target in an INSERT or UPDATE.
use crate::{
    AssignmentValue, BindingCatalog, BindingContext, ColumnScope, Namespace, OperandInput,
};
use parser::{Node, NodeKind};
use query::{Expr, LiteralForm};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::{AssignmentStep, Oid, PartialAssignment};

#[derive(Clone, Copy)]
pub(crate) struct Subscript<'sql> {
    column: &'sql Node,
    fields: &'sql [Node],
    tail: &'sql [Node],
}

impl<'sql> Subscript<'sql> {
    pub(crate) fn split(node: &'sql Node, postgres: bool) -> (&'sql Node, Option<Self>) {
        let (column, tail) = node.array_assignment_target().unwrap_or((node, &[]));
        let fields = if postgres {
            column.column_path().and_then(|p| p.get(1..)).unwrap_or_default()
        } else {
            &[]
        };
        let partial = !fields.is_empty() || !tail.is_empty();
        (column, partial.then_some(Self { column, fields, tail }))
    }

    pub(crate) fn bind(
        self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        catalog: &dyn BindingCatalog,
        declaration: &sql_types::SqlType,
        value: AssignmentValue,
        value_offset: usize,
    ) -> error::Result<AssignmentValue> {
        let offset = self.column.span().start;
        let builtins = catalog.builtins().ok_or_else(sql_error::unsupported)?;
        let mut target = declaration.clone();
        let mut path = Vec::new();
        let mut parts = self.fields.iter().chain(self.tail).peekable();
        while let Some(part) = parts.next() {
            let base = target.base_type();
            if part.kind() == NodeKind::Ident {
                if !base.is_composite() {
                    return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                        format!("cannot assign to field \"{}\" of column \"{}\" because its type {} is not a composite type",
                            String::from_utf8_lossy(part.as_text()),
                            String::from_utf8_lossy(self.column.column_path().unwrap()[0].as_text()),
                            builtins.type_label(base.oid())?)).at_offset(offset).into());
                }
                let fields = builtins.composite_fields(base.oid())?;
                let slot = fields.iter().position(|(name, _)| name.as_bytes() == part.as_text())
                    .ok_or_else(|| Diagnostic::error(SqlState::UNDEFINED_COLUMN, "unknown composite field")
                        .at_offset(part.span().start))?;
                target = fields[slot].1.clone();
                path.push(AssignmentStep::Field { slot, fields: fields.into_iter().map(|(_, ty)| ty).collect() });
                continue;
            }
            if base.oid() == Oid::JSONB {
                let mut bounds = Vec::new();
                let mut axis = Some(part);
                while let Some(node) = axis {
                    reject_json_slice(node)?;
                    let key = OperandInput::read(node, context).ok_or_else(sql_error::unsupported)?
                        .bind(scope, context, ColumnScope::FieldList, catalog)?
                        .ok_or_else(sql_error::unsupported)?;
                    bounds.push(json_key(builtins, key, node.span().start)?);
                    axis = parts.next_if(|n| n.kind() != NodeKind::Ident);
                }
                path.push(AssignmentStep::Jsonb { bounds });
                target = Oid::JSONB.sql_type();
                continue;
            }
            let (array, element) = if let Some(oid) = base.record_element() {
                let ty = builtins.declaration(oid)?;
                let storage = ty.base_type().builtin().and_then(Oid::array_type).unwrap_or(Oid::TEXT_ARRAY);
                (storage, ty)
            } else if let Some(element) = base.oid().subscript_element() {
                if matches!(base.oid(), Oid::INT2_VECTOR | Oid::OID_VECTOR) {
                    return Err(sql_error::unsupported());
                }
                (base.oid(), element.sql_type())
            } else {
                let label = builtins.type_label(target.oid())?;
                return Err(Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    format!("cannot subscript type {label} because it does not support subscripting"),
                ).at_offset(offset).into());
            };
            let mut nodes = vec![part];
            while let Some(next) = parts.next_if(|n| n.kind() != NodeKind::Ident) {
                nodes.push(next);
            }
            let spec = axis_layout(nodes.iter().copied())?;
            let mut indices = Vec::new();
            for key in nodes.into_iter().flat_map(axis_bounds) {
                let index = OperandInput::read(key, context)
                    .ok_or_else(sql_error::unsupported)?
                    .bind(scope, context, ColumnScope::FieldList, catalog)?
                    .ok_or_else(sql_error::unsupported)?;
                indices.push(coerce_index(builtins, index, key.span().start)?);
            }
            if array != Oid::POINT && !spec.is_slice() && indices.len() == 1 {
                path.push(AssignmentStep::Element { array, index: indices.remove(0) });
            } else {
                path.push(AssignmentStep::Subscripts { array, spec, bounds: indices });
            }
            if !spec.is_slice() { target = element; }
        }
        let AssignmentValue::Scalar(value) = value else {
            let message = match path.last() {
                Some(AssignmentStep::Field { .. }) => "cannot set a subfield to DEFAULT",
                _ => "cannot set an array element to DEFAULT",
            };
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, message).at_offset(offset).into());
        };
        let value = if let (Some(AssignmentStep::Element { .. } | AssignmentStep::Subscripts { .. }), Some(element)) = (path.last(), target.builtin()) {
            let input = value.sql_type().and_then(|t| t.builtin());
            coerce(builtins, value, element, value_offset).map_err(|e| {
                let Some(from) = input.filter(|_| e.downcast_ref::<Diagnostic>()
                    .is_some_and(|d| d.state == SqlState::DATATYPE_MISMATCH)) else { return e };
                let Some(name) = self.column.column_path().and_then(|path| path.last()) else {return e};
                let mut report = Diagnostic::error(SqlState::DATATYPE_MISMATCH, format!(
                    r#"subscripted assignment to "{}" requires type {} but expression is of type {}"#,
                    String::from_utf8_lossy(name.as_text()), element.display_name(), from.display_name()));
                report.hint = Some("You will need to rewrite or cast the expression.".into());
                report.at_offset(offset).into()
            })?
        } else {
            let from = value.sql_type();
            match crate::type_rules::assignment_expression(builtins, value, target.clone()) {
                Ok(expr) => expr,
                Err(error) => {
                    if let (Some(AssignmentStep::Field { .. }), Some(input), Some(field)) = (
                        path.last(),
                        from,
                        self.tail.last().or_else(|| self.fields.last()),
                    ) {
                        if Diagnostic::from_error(&error).is_some_and(|d| {
                            matches!(
                                d.state,
                                SqlState::CANNOT_COERCE | SqlState::DATATYPE_MISMATCH
                            )
                        }) {
                            return Err(crate::diagnostic::assignment_type(
                                "subfield",
                                field.as_text(),
                                &builtins.type_label(target.oid())?,
                                &builtins.type_label(input.oid())?,
                                offset,
                            ));
                        }
                    }
                    return Err(error);
                }
            }
        };
        Ok(AssignmentValue::Partial(vec![PartialAssignment { path, target, value }]))
    }
}

// An untyped integer string is type input, even when no row qualifies.
// Keep its source position until the target type has been resolved.
fn coerce(
    catalog: &dyn crate::catalog::Builtins,
    mut value: Expr,
    target: Oid,
    offset: usize,
) -> error::Result<Expr> {
    if let Expr::Literal(literal) = &value {
        if literal.form != LiteralForm::Text || !matches!(target, Oid::INT2 | Oid::INT4) {
            return crate::type_rules::assignment_expression(catalog, value, target.sql_type());
        }
        let raw = std::str::from_utf8(&literal.bytes).map_err(|_| sql_error::invalid_row())?;
        let ty = target.display_name();
        let width = target
            .sql_type()
            .integer_width()
            .ok_or_else(sql_error::invalid_row)?;
        let (min, max) = width.bounds();
        let out_of_range = || {
            Diagnostic::error(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                format!(r#"value "{raw}" is out of range for type {ty}"#),
            )
            .at_offset(offset)
        };
        let parsed = raw
            .trim_ascii()
            .parse::<i128>()
            .map_err(|err| match err.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                    out_of_range()
                }
                _ => Diagnostic::error(
                    SqlState::INVALID_TEXT_REPRESENTATION,
                    format!(r#"invalid input syntax for type {ty}: "{raw}""#),
                )
                .at_offset(offset),
            })?;
        if !(min..=max).contains(&parsed) {
            return Err(out_of_range().into());
        }
        value = Expr::SignedInteger {
            value: parsed as i64,
            length: 10,
            precision: 10,
        };
    }
    crate::type_rules::assignment_expression(catalog, value, target.sql_type())
}

fn axis_layout<'a>(axes: impl Iterator<Item = &'a Node>) -> error::Result<sql_types::postgres::ArraySubscripts> {
    use sql_types::postgres::{ArrayAxis, ArraySubscripts, Array};
    let shape = axes.map(|axis| match axis.slice_bounds() {
        Some((lo,hi)) => ArrayAxis::Slice {lower:lo.is_some(),upper:hi.is_some()},
        None => ArrayAxis::Index,
    }).collect::<Vec<_>>();
    ArraySubscripts::new(&shape).ok_or_else(|| Diagnostic::error(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!("number of array dimensions ({}) exceeds the maximum allowed ({})", shape.len(), Array::MAX_DIMENSIONS),
    ).into())
}

fn axis_bounds(axis: &Node) -> impl Iterator<Item = &Node> {
    let (lower, upper) = axis.slice_bounds().unwrap_or((None, Some(axis)));
    lower.into_iter().chain(upper)
}

fn reject_json_slice(axis: &Node) -> error::Result<()> {
    if let Some((lower, upper)) = axis.slice_bounds() {
        let d = Diagnostic::error(SqlState::DATATYPE_MISMATCH, "jsonb subscript does not support slices");
        return Err(match upper.or(lower) {
            Some(bound) => d.at_offset(bound.span().start).into(),
            None => d.into(),
        });
    }
    Ok(())
}

fn json_key(catalog: &dyn crate::catalog::Builtins, value: Expr, offset: usize) -> error::Result<Expr> {
    use sql_types::postgres::routines::Coercion;
    let oid = value.sql_type().map(|ty| ty.base_type().oid()).unwrap_or(Oid::UNKNOWN);
    let target = if oid == Oid::UNKNOWN || matches!(value, Expr::Null)
        || matches!(&value, Expr::Literal(lit) if lit.form == LiteralForm::Text)
    {
        Oid::TEXT
    } else {
        let integer = crate::overload::allowed(catalog, oid, Oid::INT4, Coercion::Implicit)?;
        let text = crate::overload::allowed(catalog, oid, Oid::TEXT, Coercion::Implicit)?;
        if integer == text {
            let mut d = Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                format!("subscript type {} is not supported",catalog.type_label(oid)?));
            d.hint = Some("jsonb subscript must be coercible to either integer or text.".into());
            return Err(d.at_offset(offset).into());
        }
        if integer { Oid::INT4 } else { Oid::TEXT }
    };
    crate::overload::coerce(catalog, value, target.sql_type(), Coercion::Implicit)
}

fn coerce_index(catalog: &dyn crate::catalog::Builtins, value: Expr, position: usize) -> error::Result<Expr> {
    coerce(catalog, value, Oid::INT4, position).map_err(|e| {
        if e.downcast_ref::<Diagnostic>().is_some_and(|d| d.state == SqlState::DATATYPE_MISMATCH) {
            Diagnostic::error(SqlState::DATATYPE_MISMATCH, "array subscript must have type integer")
                .at_offset(position).into()
        } else {
            e
        }
    })
}

pub(super) fn read(
    catalog: &dyn crate::catalog::Builtins,
    base: &Node,
    axes: &[Node],
    values: Vec<Expr>,
) -> error::Result<Expr> {
    let mut values = values.into_iter();
    let source = values.next().ok_or_else(sql_error::unsupported)?;
    let declaration = source.sql_type().ok_or_else(sql_error::unsupported)?;
    let array = declaration.base_type();
    let source = if declaration.is_domain() && catalog.is_array(array.oid())? {
        crate::overload::call(query::Function::Cast, vec![source], array.clone())?
    } else { source };
    if array.oid() == Oid::JSONB {
        let mut current = source;
        for axis in axes {
            reject_json_slice(axis)?;
            let index = values.next().ok_or_else(sql_error::invalid_row)?;
            let key = json_key(catalog, index, axis.span().start)?;
            // A chain traverses separate containers. SQL array dimensions
            // impose no bound on the number of nested JSON values.
            current = crate::overload::call(query::Function::ArraySubscript(axis_layout([axis].into_iter())?),
                vec![current, key], Oid::JSONB.sql_type())?;
        }
        return Ok(current);
    }
    let spec = axis_layout(axes.iter())?;
    let mut arguments = vec![source];
    for (value,node) in values.zip(axes.iter().flat_map(axis_bounds)) {
        arguments.push(coerce_index(catalog,value,node.span().start)?);
    }
    if array.oid() == Oid::NAME && !spec.is_slice() {
        return crate::overload::call(query::Function::ArraySubscript(spec), arguments, Oid::CHAR.sql_type());
    }
    if !array.oid().is_builtin() && catalog.is_array(array.oid())? {
        let result = if spec.is_slice() {
            array.clone()
        } else {
            catalog.element_type(array)?.ok_or_else(sql_error::unsupported)?
        };
        let function = if array.enum_element().is_none() {
            query::Function::ArraySubscript(spec)
        } else if !spec.is_slice() && axes.len() == 1 {
            query::Function::ArrayElement
        } else {
            return Err(sql_error::unsupported());
        };
        return crate::overload::call(function, arguments, result);
    }
    let Some(element) = array.oid().subscript_element() else {
        let label = catalog.type_label(array.oid())?;
        return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
            format!("cannot subscript type {label} because it does not support subscripting")).at_offset(crate::boolean::offset(base)).into());
    };
    let result = if spec.is_slice() {array.clone()} else {element.sql_type()};
    crate::overload::call(query::Function::ArraySubscript(spec), arguments, result)
}
