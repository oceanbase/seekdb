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

use super::super::compile::{ArrayIndex, AssignmentPath, Foreach};
use super::{
    annotate, Datum, Diagnostic, Execution, Expression, IntoTarget, Oid, Resolver, Scope, SqlState,
    SqlType, Statement,
};
use crate::datum::layouts_of;
use sql_spi::RecordLayouts;
use sql_types::postgres::Array;
use std::ops::ControlFlow;
use values::ScalarValue;

enum ArrayItems {
    Slices(Oid, Box<dyn Iterator<Item = Array>>, RecordLayouts),
    Elements(SqlType, std::vec::IntoIter<Option<String>>, RecordLayouts),
}

impl ArrayItems {
    fn next(&mut self, resolver: Resolver<'_>) -> Option<error::Result<Datum>> {
        match self {
            Self::Slices(oid, slices, layouts) => slices.next().map(|slice| {
                let slice = crate::text(slice.to_string());
                Ok(if layouts.is_empty() {
                    Datum::Scalar(*oid, slice)
                } else {
                    Datum::Container(*oid, slice, layouts.clone())
                })
            }),
            Self::Elements(ty, values, layouts) => values.next().map(|text| match text {
                None => Ok(Datum::Null),
                Some(text) => Datum::decode_with(resolver, ty.clone(), text, 0, layouts),
            }),
        }
    }
}

fn element_type(resolver: Resolver<'_>, oid: Oid) -> error::Result<Option<SqlType>> {
    if oid.as_builtin().is_some() {
        return Ok(oid.array_element().map(Oid::sql_type));
    }
    Ok(resolver
        .array_type(oid)?
        .and_then(|ty| ty.record_element())
        .and_then(SqlType::composite))
}

impl Execution<'_> {
    fn array_items(
        &mut self,
        spec: &Foreach,
        scope: Scope,
        resolver: Resolver<'_>,
    ) -> error::Result<ArrayItems> {
        let array = self.evaluate(&spec.array, scope)?;
        let ty = match &array {
            Datum::Null => {
                return Err(Diagnostic::error(
                    SqlState::NULL_VALUE_NOT_ALLOWED,
                    "FOREACH expression must not be null",
                )
                .into())
            }
            Datum::Scalar(oid, _) | Datum::Named(oid, ..) | Datum::Container(oid, ..) => *oid,
            Datum::Row(..) => Oid::RECORD,
        };
        let Some(element) = element_type(resolver, ty)? else {
            let name = resolver.format_type(ty, None)?;
            return Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                format!("FOREACH expression must yield an array, not type {name}"),
            )
            .into());
        };
        let codec = if element.is_composite() {
            Oid::TEXT_ARRAY
        } else {
            ty
        };
        // The loop body can change the element type again. Bring the rows up
        // to date once and remember the layout they have from here on.
        let layouts = layouts_of(resolver, [&element], |oid| resolver.composite_slots(oid))?;
        let value = array.return_value(resolver, ty)?;
        let bytes = value
            .as_bytes()
            .map_err(|_| sql_error::invalid_row())?
            .ok_or_else(sql_error::invalid_row)?;
        let values =
            Array::parse(std::str::from_utf8(bytes)?, codec).ok_or_else(sql_error::invalid_row)?;
        let dims = values.dimensions.len();
        let slice = spec.slice;
        if slice > dims {
            return Err(Diagnostic::error(
                SqlState::ARRAY_SUBSCRIPT_ERROR,
                format!("slice dimension ({slice}) is out of the valid range 0..{dims}"),
            )
            .into());
        }
        let array_target = match spec.target.slots.as_slice() {
            [slot] => element_type(resolver, self.frame.program.namespace.types[slot.slot])?.is_some(),
            _ => false,
        };
        if slice > 0 {
            if !array_target {
                return Err(Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    "FOREACH ... SLICE loop variable must be of an array type",
                )
                .into());
            }
            let slices = values
                .into_slices(slice)
                .ok_or_else(sql_error::invalid_row)?;
            Ok(ArrayItems::Slices(ty, Box::new(slices), layouts))
        } else if array_target {
            Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                "FOREACH loop variable must not be of an array type",
            )
            .into())
        } else {
            Ok(ArrayItems::Elements(element, values.elements.into_iter(), layouts))
        }
    }

    fn assign_item(
        &mut self,
        target: &IntoTarget,
        value: Datum,
        resolver: Resolver<'_>,
    ) -> error::Result<()> {
        if let [slot] = target.slots.as_slice() {
            let ty = self.frame.program.namespace.types[slot.slot];
            if matches!(value, Datum::Scalar(..))
                && (ty == Oid::RECORD
                    || (ty.as_builtin().is_none() && element_type(resolver, ty)?.is_none()))
            {
                return Err(Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    "cannot assign non-composite value to a record variable",
                )
                .into());
            }
            return self.assign(slot.slot, value);
        }
        let fields = match value {
            Datum::Null => Vec::new(),
            Datum::Scalar(..) | Datum::Container(..) => {
                return Err(Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    "cannot assign non-composite value to a row variable",
                )
                .into())
            }
            Datum::Row(..) => return self.assign_row(target, value, true),
            Datum::Named(..) => value
                .fields(resolver)?
                .into_iter()
                .map(|(name, ty, v)| super::super::Field {
                    name,
                    ty,
                    value: v.clone(),
                })
                .collect(),
        };
        self.assign_row(target, Datum::Row(Default::default(), fields), true)
    }

    pub(super) fn foreach<T>(
        &mut self,
        spec: &Foreach,
        stmt: &Statement,

        mut iteration: impl FnMut(&mut Self) -> error::Result<ControlFlow<T>>,
    ) -> error::Result<Option<T>> {
        let resolver = self.host.types();
        let mut items = self
            .array_items(spec, stmt.scope, resolver)
            .map_err(|error| self.context(error, stmt, stmt.action.label()))?;
        let mut found = false;
        let mut result = None;
        while let Some(item) = items.next(resolver) {
            self.host.check()?;
            found = true;
            item.and_then(|value| self.assign_item(&spec.target, value, resolver))
                .map_err(|error| self.context(error, stmt, stmt.action.label()))?;
            if let ControlFlow::Break(flow) = iteration(self)? {
                result = Some(flow);
                break;
            }
        }
        self.frame.set_found(found);
        Ok(result)
    }
}

impl Execution<'_> {
    pub(super) fn field_target<'a>(
        &self,
        slot: usize,
        name: &str,
        result: &'a mut Datum,
    ) -> error::Result<(&'a mut Datum, SqlType)> {
        let namespace = &self.frame.program.namespace;
        let variable = namespace
            .parameter_name(slot)
            .ok_or_else(sql_error::invalid_row)?;
        let missing = || {
            Diagnostic::error(
                SqlState::UNDEFINED_COLUMN,
                format!(r#"record "{variable}" has no field "{name}""#),
            )
        };
        if matches!(result, Datum::Null) {
            let ty = namespace.types[slot];
            if ty == Oid::RECORD || self.frame.images.as_ref()
                .and_then(|images| images.get(slot)).is_some_and(|image| !image.assigned)
            {
                return Err(super::unassigned_record(variable));
            }
            let layout = self.host.types().composite_slots(ty)?;
            *result = Datum::Named(ty, vec![Datum::Null; layout.len()], layout);
        }
        Ok(match result {
            Datum::Named(_, fields, layout) => {
                let (index, ty) = layout
                    .iter()
                    .cloned()
                    .enumerate()
                    .find_map(|(index, field)| {
                        let (field, ty) = field?;
                        (field == name).then_some((index, ty))
                    })
                    .ok_or_else(missing)?;
                (
                    fields.get_mut(index).ok_or_else(sql_error::invalid_row)?,
                    ty,
                )
            }
            Datum::Row(_, fields) => {
                let field = fields
                    .iter_mut()
                    .find(|field| field.name == name)
                    .ok_or_else(missing)?;
                (&mut field.value, field.ty.clone())
            }
            _ => return Err(missing().into()),
        })
    }

    fn index_value(&mut self, index: &ArrayIndex, scope: Scope) -> error::Result<ScalarValue> {
        let value = if index.unknown_literal {
            self.evaluate(&index.expr, scope)?
        } else if let Some((slot, field)) = &index.expr.variable {
            let value = self.evaluate(&index.expr, scope)?;
            let ty = match (field, &value) {
                (None, _) => self.frame.program.namespace.types[*slot],
                (_, Datum::Scalar(ty, _)) => *ty,
                (_, Datum::Null) => return Ok(ScalarValue::NULL),
                _ => Oid::RECORD,
            };
            if ty != Oid::INT4 {
                super::super::read::check_subscript(self.host.types(), ty)?;
            }
            value
        } else {
            let row = self
                .block_query(
                    &index.expr.sql,
                    super::Destination::Subscript,
                    super::Bindings::Locals(&self.frame, scope),
                )?
                .row;
            let Datum::Row(_, fields) = row else {
                return Err(sql_error::invalid_row());
            };
            let [field] = <[_; 1]>::try_from(fields).map_err(|_| sql_error::unsupported())?;
            field.value
        };
        value.assignment(self.host, Oid::INT4)?.scalar()
    }

    pub(super) fn assign_part(
        &mut self,
        slot: usize,
        key: &AssignmentPath,
        value: &Expression,
        scope: Scope,
    ) -> error::Result<Datum> {
        const MAX_DIMENSIONS: usize = Array::MAX_DIMENSIONS;
        let mut result = self.frame.slots[slot].clone();
        let query = || {
            let lhs = value.assignment.as_deref().unwrap_or_default();
            let rhs = String::from_utf8_lossy(&value.sql["SELECT ".len()..]);
            (format!("{lhs}{rhs}"), lhs.chars().count() + 1)
        };
        let (array, ty) = if let Some(name) = &key.field {
            let (field, target) = self
                .field_target(slot, name, &mut result)
                .map_err(|error| {
                    annotate(self.host, error, |report| {
                        super::add_context(
                            report,
                            format!(r#"PL/pgSQL assignment "{}""#, query().0),
                        )
                    })
                })?;
            if key.indices.is_empty() {
                let input = self.evaluate(value, scope)?;
                *field = self.assign_field(input, &target)?;
                return Ok(result);
            }
            (field, target.oid())
        } else {
            (&mut result, self.frame.program.namespace.types[slot])
        };
        let Some(element) = ty.array_element() else {
            let name = self.host.types().format_type(ty, None)?;
            let mut report = Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                format!("cannot subscript type {name} because it does not support subscripting"),
            );
            report.internal_query = Some(Box::new(sql_error::InternalQuery { sql: query().0, position: 1 }));
            return Err(report.into());
        };
        let dims = key.indices.len();
        let context = |error| {
            annotate(self.host, error, |report| {
                super::add_context(report, format!(r#"PL/pgSQL assignment "{}""#, query().0));
            })
        };
        if dims > MAX_DIMENSIONS {
            let message = format!(
                "number of array dimensions ({dims}) exceeds the maximum allowed ({MAX_DIMENSIONS})"
            );
            return Err(context(
                Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED, message).into(),
            ));
        }
        let mut indices = Vec::with_capacity(dims);
        for index in &key.indices {
            let input = self.index_value(index, scope).map_err(|error| {
                annotate(self.host, error, |report| {
                    if report.internal_query.is_none()
                        && matches!(
                            report.state,
                            SqlState::DATATYPE_MISMATCH | SqlState::INVALID_TEXT_REPRESENTATION
                        )
                    {
                        let (text, _) = query();
                        let position = text[..index.offset].chars().count() + 1;
                        report.internal_query = Some(Box::new(sql_error::InternalQuery { sql: text, position }));
                    } else if report.context.is_none() && report.internal_query.is_none() {
                        super::add_context(
                            report,
                            format!(r#"PL/pgSQL assignment "{}""#, query().0),
                        );
                    }
                })
            })?;
            indices.push(input);
        }
        let input = self.evaluate(value, scope)?;
        let replacement = input
            .assignment(self.host, element)
            .and_then(|v| v.scalar())
            .map_err(|error| {
                if key.unknown_literal {
                    annotate(self.host, error, |report| {
                        let (sql, position) = query();
                        report.internal_query = Some(Box::new(sql_error::InternalQuery { sql, position }));
                    })
                } else if value.variable.is_none() || key.subquery {
                    context(error)
                } else {
                    error
                }
            })?;
        let updated = self
            .host
            .assign_element(&array.scalar()?, ty, indices, replacement)
            .map_err(|error| if key.subquery { context(error) } else { error })?;
        *array = Datum::Scalar(ty, updated);
        Ok(result)
    }
}
