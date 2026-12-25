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

use super::*;
#[derive(Clone)]
pub(crate) enum Datum {
    Null,
    Scalar(Oid, ScalarValue),
    Named(Oid, Vec<Datum>, Vec<sql_spi::Slot>),
    Container(Oid, ScalarValue, sql_spi::RecordLayouts),
    Row(Oid, Vec<Field>),
}

#[derive(Clone)]
pub(crate) struct Field {
    pub name: String,
    pub ty: SqlType,
    pub value: Datum,
}

impl Datum {
    pub(crate) fn query_row(
        resolver: Resolver<'_>,
        columns: &[sql_spi::Column],
        values: Option<Vec<ScalarValue>>,
    ) -> error::Result<Self> {
        Self::cursor_row(resolver, columns, values, &Default::default())
    }

    pub(crate) fn cursor_row(
        resolver: Resolver<'_>,
        columns: &[sql_spi::Column],
        values: Option<Vec<ScalarValue>>,
        layouts: &sql_spi::RecordLayouts,
    ) -> error::Result<Self> {
        let mut values = values.into_iter().flatten();
        let mut fields = Vec::with_capacity(columns.len());
        for column in columns {
            let value = values.next().unwrap_or(ScalarValue::NULL);
            // Keep the selected layout on the field too. It becomes part
            // of the enclosing descriptor for RETURN ROW(record_expr, ...).
            let ty = if column.1.oid() == Oid::RECORD {
                match value.record_type() {
                    Some(actual) => actual.clone(),
                    None if value.is_null() && column.1.record_fields().is_none() => {
                        SqlType::anonymous_record(Vec::new()).ok_or_else(sql_error::invalid_row)?
                    }
                    None => column.1.clone(),
                }
            } else {
                column.1.clone()
            };
            // A projection (including a cursor, INTO or ROW constructor)
            // may just forward a nested record or use a sibling column.
            // Expand it only when the record itself becomes an expression.
            let datum = if !value.is_null() && layouts.slots(ty.oid()).is_some() {
                let text = resolver.output(&value, Oid::TEXT)?;
                Self::decode_record(resolver, ty.clone(), text, 0, layouts)?
            } else if ty.oid() == Oid::RECORD && !value.is_null() && value.named_record().is_none() {
                Self::Scalar(Oid::RECORD, value)
            } else {
                Self::read(resolver, ty.clone(), value)?
            };
            fields.push(Field { name: column.0.clone(), ty, value: datum });
        }
        Ok(Self::Row(Oid::RECORD, fields))
    }

    pub(crate) fn expression(self, resolver: Resolver<'_>, ty: SqlType) -> error::Result<Self> {
        match self {
            Self::Scalar(Oid::RECORD, value) => Self::read(resolver, ty, value),
            other => Ok(other),
        }
    }

    pub(crate) fn read(
        resolver: Resolver<'_>,
        ty: SqlType,
        value: ScalarValue,
    ) -> error::Result<Self> {
        if value.is_null() {
            return Ok(Self::Null);
        }
        let ty = ty.base_type();
        let ty = if ty.oid() == Oid::RECORD { value.record_type().unwrap_or(ty) } else { ty }.clone();
        if ty.is_composite() || ty.record_element().is_some() || ty.oid() == Oid::RECORD {
            if let Some(bytes) = value.as_bytes().map_err(|_| sql_error::invalid_row())? {
                values::record::LayoutChange::check(bytes).map_err(|_| sql_error::datum_version_mismatch())?;
            }
        }
        if ty.oid() == Oid::RECORD {
            if let Some(desc) = value.named_record() {
                let named = SqlType::composite(desc.oid).ok_or_else(sql_error::invalid_row)?;
                let mut layouts = sql_spi::RecordLayouts::default();
                layouts.remember(desc.oid, &desc.slots);
                let text = resolver.output(&value, Oid::TEXT)?;
                return Self::decode_record(resolver, named, text, 0, &layouts);
            }
        }
        if let Some(ty) = ty.builtin() {
            return Ok(Self::Scalar(ty, value));
        }
        if ty.record_element().is_some() {
            let layouts =
                sql_spi::RecordLayouts::capture([&ty], |oid| resolver.composite_slots(oid))?;
            return Ok(Self::Container(ty.oid(), value, layouts));
        }
        if ty.is_named_enum() || ty.range_subtype().is_some() {
            return Ok(Self::Scalar(ty.oid(), value));
        }
        let text = resolver.output(&value, Oid::TEXT)?;
        Self::decode(resolver, ty, text, 0)
    }

    pub(crate) fn decode(
        resolver: Resolver<'_>,
        ty: SqlType,
        text: String,
        depth: usize,
    ) -> error::Result<Self> {
        Self::decode_record(resolver, ty, text, depth, &Default::default())
    }

    fn decode_record(
        resolver: Resolver<'_>,
        ty: SqlType,
        text: String,
        depth: usize,
        layouts: &sql_spi::RecordLayouts,
    ) -> error::Result<Self> {
        let ty = ty.base_type();
        if let Some(oid) = ty.builtin() {
            // Bare literals carry text even when the declared field type is UNKNOWN.
            let input = if oid == Oid::UNKNOWN { Oid::TEXT } else { oid };
            return Ok(Self::Scalar(input, resolver.input(text, input, -1)?));
        }
        if depth >= 64 {
            return Err(sql_error::unsupported());
        }
        if ty.record_element().is_some() || ty.range_subtype().is_some() || ty.is_named_enum() {
            return Self::read(resolver, ty.clone(), crate::text(text));
        }
        let layout = if let Some(fields) = ty.record_fields() {
            fields.iter().cloned().map(Some).collect()
        } else if let Some(layout) = layouts.slots(ty.oid()) {
            layout.to_vec()
        } else {
            resolver.composite_slots(ty.oid())?
        };
        let values = if layout.iter().all(Option::is_none) && text == "()" {
            Vec::new()
        } else {
            record::parse(text.as_bytes()).map_err(|error| match error {
            values::Error::DatumVersionMismatch => sql_error::datum_version_mismatch(),
            _ => sql_error::invalid_row(),
        })?
        };
        let mut values = values.into_iter();
        let mut fields = Vec::with_capacity(layout.len());
        for slot in &layout {
            fields.push(match slot {
                None => Self::Null,
                Some((_, field)) => match values.next().ok_or_else(sql_error::invalid_row)? {
                    None => Self::Null,
                    Some(bytes) => Self::decode_record(
                        resolver,
                        field.clone(),
                        std::str::from_utf8(&bytes)?.into(),
                        depth + 1,
                        layouts,
                    )?,
                },
            });
        }
        if values.next().is_some() {
            return Err(sql_error::invalid_row());
        }
        if ty.record_fields().is_some() {
            let fields = layout
                .into_iter()
                .flatten()
                .zip(fields)
                .map(|((name, ty), value)| Field { name, ty, value })
                .collect();
            Ok(Self::Row(Oid::RECORD, fields))
        } else {
            Ok(Self::Named(ty.oid(), fields, layout))
        }
    }

    pub(crate) fn fields(
        &self,
        resolver: Resolver<'_>,
    ) -> error::Result<Vec<(String, SqlType, &Self)>> {
        match self {
            Self::Row(_, fields) => Ok(fields
                .iter()
                .map(|f| (f.name.clone(), f.ty.clone(), &f.value))
                .collect()),
            Self::Named(oid, fields, prior) => {
                let layout = resolver.composite_slots(*oid)?;
                sql_spi::RecordLayouts::check(prior, &layout)?;
                let mut result = Vec::new();
                for (index, slot) in layout.into_iter().enumerate() {
                    let Some((name, ty)) = slot else { continue };
                    let value = fields.get(index).unwrap_or(&Self::Null);
                    result.push((name, ty, value));
                }
                Ok(result)
            }
            _ => Err(sql_error::unsupported()),
        }
    }

    pub(crate) fn display(&self, resolver: Resolver<'_>) -> error::Result<String> {
        self.render(resolver, None)
    }

    pub(crate) fn materialize(
        &self,
        resolver: Resolver<'_>,
        layouts: &mut sql_spi::RecordLayouts,
    ) -> error::Result<ScalarValue> {
        match self {
            Self::Named(..) | Self::Row(..) => {
                Ok(crate::text(self.render(resolver, Some(layouts))?))
            }
            Self::Container(_, value, saved) => {
                layouts.extend(saved);
                Ok(value.clone())
            }
            _ => self.scalar(),
        }
    }

    fn render(
        &self,
        resolver: Resolver<'_>,
        mut saved: Option<&mut sql_spi::RecordLayouts>,
    ) -> error::Result<String> {
        match self {
            Self::Null => Ok("<NULL>".into()),
            Self::Container(_, value, layouts) => {
                if let Some(saved) = saved {
                    saved.extend(layouts);
                } else {
                    layouts.validate(|oid| resolver.composite_slots(oid))?;
                }
                resolver.output(value, Oid::TEXT)
            }
            Self::Scalar(Oid::BOOL, value) => Ok(resolver.diagnostic_value(value, Oid::BOOL)?),
            Self::Scalar(ty, value) if ty.as_builtin().is_none() => {
                Ok(resolver.output(value, Oid::TEXT)?)
            }
            Self::Scalar(ty, value) => Ok(resolver.output(value, *ty)?),
            _ => {
                let mut out = vec![b'('];
                let values = match (self, saved.as_deref_mut()) {
                    (Self::Named(oid, fields, prior), Some(layouts)) => {
                        layouts.remember(*oid, prior);
                        fields
                            .iter()
                            .zip(prior)
                            .filter_map(|(value, slot)| slot.as_ref().map(|_| value))
                            .collect::<Vec<_>>()
                    }
                    _ => self
                        .fields(resolver)?
                        .into_iter()
                        .map(|(_, _, v)| v)
                        .collect(),
                };
                for (i, value) in values.into_iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    if !matches!(value, Self::Null) {
                        record::append(
                            &mut out,
                            value.render(resolver, saved.as_deref_mut())?.as_bytes(),
                        );
                    }
                }
                out.push(b')');
                Ok(std::str::from_utf8(&out)?.into())
            }
        }
    }
}

impl Datum {
    pub(crate) fn into_domain(self, host: &dyn Host, domain: &SqlType) -> error::Result<Self> {
        let base = domain.base_type();
        let value = self
            .assignment(host, base.oid())?
            .apply_typmod(host.types(), base)?;
        let scalar = value.clone().return_value(host.types(), base.oid())?;
        host.check_domain(domain.oid(), &scalar)?;
        Ok(value)
    }

    pub(crate) fn assignment(self, host: &dyn Host, target: Oid) -> error::Result<Self> {
        let resolver = host.types();
        if let Self::Row(Oid::RECORD, fields) = &self {
            if !target.is_builtin() && resolver.is_composite(target)? {
                let layout = resolver.composite_slots(target)?;
                let mut source = fields.iter();
                let mut values = Vec::with_capacity(layout.len());
                for slot in &layout {
                    let value = match slot {
                        None => Self::Null,
                        Some((_, ty)) => source
                            .next()
                            .map_or(Self::Null, |f| f.value.clone())
                            .assignment(host, ty.oid())?
                            .apply_typmod(resolver, ty)?,
                    };
                    values.push(value);
                }
                return Ok(Self::Named(target, values, layout));
            }
        }
        let Self::Scalar(source, ref value) = self else {
            return self.cast(resolver, target);
        };
        if source == target
            || !source.is_builtin()
            || !target.as_builtin().is_some_and(|ty| !ty.pseudo())
        {
            return self.cast(resolver, target);
        }
        let Some(result) = host.assign(source, target, value)? else {
            if source == Oid::BOOL {
                let text = resolver.diagnostic_value(value, source)?;
                return Ok(Self::Scalar(target, resolver.input(text, target, -1)?));
            }
            return self.cast(resolver, target);
        };
        Self::read(host.types(), target.sql_type(), result)
    }

    pub(crate) fn cast(self, resolver: Resolver<'_>, target: Oid) -> error::Result<Self> {
        match self {
            Self::Null => Ok(Self::Null),
            Self::Row(oid, _) | Self::Named(oid, ..) if target == oid || target == Oid::RECORD => {
                Ok(self)
            }
            Self::Scalar(oid, _) | Self::Container(oid, ..) if target == oid => Ok(self),
            Self::Scalar(oid, value)
                if !target.is_builtin() && resolver.is_composite(target)? =>
            {
                let text = resolver.output(&value, oid)?;
                Self::decode(
                    resolver,
                    SqlType::composite(target).ok_or_else(sql_error::invalid_row)?,
                    text,
                    0,
                )
            }
            Self::Scalar(Oid::RECORD_ARRAY | Oid::TEXT_ARRAY, value)
                if !target.is_builtin() && resolver.array_type(target)?.is_some() =>
            {
                let ty = resolver.resolve_type(target, -1, Oid::INVALID)?;
                let Some(element) = ty.record_element() else {
                    return Self::read(resolver, ty, value);
                };
                if !resolver.is_composite(element)? {
                    return Self::read(resolver, ty, value);
                }
                let element = resolver.resolve_type(element, -1, Oid::INVALID)?;
                let raw = resolver.output(&value, Oid::TEXT)?;
                let mut array = sql_types::postgres::Array::parse(&raw, Oid::TEXT_ARRAY)
                    .ok_or_else(sql_error::invalid_row)?;
                for field in array.elements.iter_mut().flatten() {
                    let row = Self::decode(resolver, element.clone(), std::mem::take(field), 0)?;
                    *field = row.display(resolver)?;
                }
                Self::read(resolver, ty, crate::text(array.to_string()))
            }
            Self::Named(..) | Self::Row(..)
                if target.as_builtin().is_some_and(|ty| !ty.pseudo()) =>
            {
                Ok(Self::Scalar(
                    target,
                    resolver.input(self.display(resolver)?, target, -1)?,
                ))
            }
            Self::Scalar(oid, value) if target.as_builtin().is_some_and(|ty| !ty.pseudo()) => {
                let text = resolver.output(&value, oid)?;
                if target == Oid::BOOL {
                    let boolean = sql_types::postgres::parse_boolean(&text).ok_or_else(|| {
                        Diagnostic::error(
                            SqlState::INVALID_TEXT_REPRESENTATION,
                            format!(r#"invalid input syntax for type boolean: "{text}""#),
                        )
                    })?;
                    return Ok(Self::Scalar(target, ScalarValue::boolean(boolean)));
                }
                Ok(Self::Scalar(target, resolver.input(text, target, -1)?))
            }
            _ => Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                "record assignment has incompatible type",
            )
            .into()),
        }
    }

    pub(crate) fn return_value(
        self,
        resolver: Resolver<'_>,
        target: Oid,
    ) -> error::Result<ScalarValue> {
        if !matches!(self, Self::Row(..) | Self::Named(..)) {
            return self.cast(resolver, target)?.scalar();
        }
        if target != Oid::RECORD && target.as_builtin().is_some() {
            let text = self.display(resolver)?;
            return Ok(resolver.input(text, target, -1)?);
        }
        if let Self::Row(_, fields) = &self {
            if target != Oid::RECORD {
                let layout = resolver.composite_fields(target)?;
                let mut mismatch = Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    "returned record type does not match expected record type",
                );
                for (i, (field, (name, ty))) in fields.iter().zip(&layout).enumerate() {
                    if field.ty.oid() != ty.oid() {
                        mismatch.detail = Some(format!(
                            r#"Returned type {} does not match expected type {} in column "{name}" (position {})."#,
                            resolver.format_type(field.ty.oid(), None)?,
                            resolver.format_type(ty.oid(), None)?,
                            i + 1
                        ));
                        return Err(mismatch.into());
                    }
                }
                if fields.len() != layout.len() {
                    mismatch.detail = Some(format!("Number of returned columns ({}) does not match expected column count ({}).",fields.len(),layout.len()));
                    return Err(mismatch.into());
                }
            }
        }
        let bytes = self.display(resolver)?.into_bytes().into();
        if let (Oid::RECORD, Self::Row(_, fields)) = (target, self) {
            let layout = fields.into_iter().map(|f| (f.name, f.ty)).collect();
            // Some record producers still expose only a pseudo-type. A
            // missing descriptor must not invalidate the rendered result.
            if let Some(ty) = SqlType::anonymous_record(layout) {
                return Ok(ScalarValue::record(bytes, ty));
            }
        }
        Ok(ScalarValue::binary(bytes))
    }

    pub(crate) fn scalar(&self) -> error::Result<ScalarValue> {
        match self {
            Self::Null => Ok(ScalarValue::NULL),
            Self::Scalar(_, value) | Self::Container(_, value, _) => Ok(value.clone()),
            _ => Err(sql_error::unsupported()),
        }
    }
}
