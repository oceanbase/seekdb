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

mod projection;

use super::*;
#[derive(Clone)]
pub(crate) enum Datum {
    Null,
    Scalar(Oid, ScalarValue),
    Named(Oid, Vec<Datum>, Vec<sql_spi::Slot>),
    Container(Oid, ScalarValue, sql_spi::RecordLayouts),
    // An anonymous row can still have NULL fields whose named types
    // are gone. Keep their descriptors for a later whole-row parameter.
    Row(sql_spi::RecordLayouts, Vec<Field>),
}

#[derive(Clone)]
pub(crate) struct Field {
    pub name: String,
    pub ty: SqlType,
    pub value: Datum,
}

fn version_mismatch(error: &error::Error) -> bool {
    error.find::<Diagnostic>().is_some_and(|e| e.state == SqlState::DATUM_VERSION_MISMATCH)
}

fn with_layouts(
    row: ScalarValue,
    mut nested: Vec<record::FieldDescriptor>,
) -> error::Result<ScalarValue> {
    if nested.is_empty() {
        return Ok(row);
    }
    nested.extend_from_slice(row.nested_records());
    row.with_nested_records(nested.into_boxed_slice()).map_err(|_| sql_error::invalid_row())
}

// A dropped domain can still be the declared element type of a NULL
// field. Reading an actual element reports the missing type later.
pub(crate) fn layouts_of<'a>(
    resolver: Resolver<'_>,
    types: impl IntoIterator<Item = &'a SqlType>,
    slots: impl FnMut(Oid) -> error::Result<Vec<sql_spi::Slot>>,
) -> error::Result<sql_spi::RecordLayouts> {
    sql_spi::RecordLayouts::capture_with_domains(types, slots, |oid| {
        Ok(resolver.domain_type(oid).unwrap_or_default())
    })
}

fn capture_layouts(
    resolver: Resolver<'_>,
    ty: &SqlType,
    prior: &sql_spi::RecordLayouts,
    value: &ScalarValue,
) -> error::Result<sql_spi::RecordLayouts> {
    layouts_of(resolver, [ty], |oid| {
        if let Some(slots) = prior.slots(oid) {
            return Ok(slots.to_vec());
        }
        // A dropped type may still occur in the descriptor of a NULL
        // field. Preserve its old shape without overriding live siblings.
        resolver.composite_slots(oid).or_else(|error| {
            value.nested_records().iter()
                .find(|field| field.descriptor.oid == oid)
                .map(|field| field.descriptor.slots.to_vec())
                .ok_or(error)
        })
    })
}

impl Datum {
    fn anonymous_row(
        resolver: Resolver<'_>,
        fields: Vec<Field>,
        layouts: &projection::Layout<'_>,
    ) -> error::Result<Self> {
        // A top-level NULL has no Datum of its own to remember a type
        // that may disappear before the whole row is forwarded.
        let mut nulls = sql_spi::RecordLayouts::default();
        for (index, field) in fields.iter().enumerate() {
            if !matches!(field.value, Self::Null) || field.ty.base_type().builtin().is_some() {
                continue;
            }
            let source = layouts.field(index);
            let saved = layouts_of(resolver, [&field.ty], |oid| match source.slots(oid) {
                Some(slots) => Ok(slots.to_vec()),
                None => resolver.composite_slots(oid),
            })?;
            nulls.extend(&saved);
        }
        Ok(Self::Row(nulls, fields))
    }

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
            let datum = if value.is_null() {
                Self::Null
            } else if layouts.slots(ty.oid()).is_some() {
                let text = resolver.output(&value, Oid::TEXT)?;
                Self::decode_record(resolver, ty.clone(), text, 0, &projection::Layout::new(layouts, &[]))?
            } else if ty.oid() == Oid::RECORD && value.named_record().is_none() {
                // A projection can forward a record without consuming it.
                // Keep the original named layouts, but leave the values opaque.
                let saved = capture_layouts(resolver, &ty, layouts, &value)?;
                if saved.is_empty() {
                    Self::Scalar(Oid::RECORD, value)
                } else {
                    let value = value.with_record_type(&ty).map_err(|_| sql_error::invalid_row())?;
                    Self::Container(Oid::RECORD, value, saved)
                }
            } else {
                Self::read_with(resolver, ty.clone(), value, layouts)?
            };
            fields.push(Field { name: column.0.clone(), ty, value: datum });
        }
        Self::anonymous_row(resolver, fields, &projection::Layout::new(layouts, &[]))
    }

    pub(crate) fn expression(self, resolver: Resolver<'_>, ty: SqlType) -> error::Result<Self> {
        match self {
            Self::Scalar(Oid::RECORD, value) => Self::read(resolver, ty, value),
            Self::Container(Oid::RECORD, ..) => {
                // Assignment exposes individual fields. As for a parameter,
                // project compatible children and leave changes to unrelated
                // fields for their eventual consumers to validate.
                let value = self.parameter_value(resolver, Oid::RECORD)?;
                let original = sql_spi::RecordLayouts::default();
                let layouts = projection::Layout::new(&original, value.nested_records());
                let ty = value.record_type().unwrap_or(&ty).clone();
                let text = resolver.output(&value, Oid::TEXT)?;
                Self::decode_record(resolver, ty, text, 0, &layouts)
            }
            other => Ok(other),
        }
    }

    pub(crate) fn read(
        resolver: Resolver<'_>,
        ty: SqlType,
        value: ScalarValue,
    ) -> error::Result<Self> {
        Self::read_with(resolver, ty, value, &Default::default())
    }

    // The type can change between reading a query's rows. Its values keep
    // the layouts recorded when the query started.
    fn read_with(
        resolver: Resolver<'_>,
        ty: SqlType,
        value: ScalarValue,
        prior: &sql_spi::RecordLayouts,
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
                return Self::decode_record(resolver, named, text, 0, &projection::Layout::new(&layouts, &[]));
            }
        }
        if let Some(ty) = ty.builtin() {
            return Ok(Self::Scalar(ty, value));
        }
        if ty.record_element().is_some() {
            let layouts = capture_layouts(resolver, &ty, prior, &value)?;
            return Ok(Self::Container(ty.oid(), value, layouts));
        }
        if ty.is_named_enum() || ty.range_subtype().is_some() {
            return Ok(Self::Scalar(ty.oid(), value));
        }
        let text = resolver.output(&value, Oid::TEXT)?;
        Self::decode_record(resolver, ty, text, 0, &projection::Layout::new(prior, &[]))
    }

    pub(crate) fn decode(
        resolver: Resolver<'_>,
        ty: SqlType,
        text: String,
        depth: usize,
    ) -> error::Result<Self> {
        Self::decode_with(resolver, ty, text, depth, &Default::default())
    }

    pub(crate) fn decode_with(
        resolver: Resolver<'_>,
        ty: SqlType,
        text: String,
        depth: usize,
        prior: &sql_spi::RecordLayouts,
    ) -> error::Result<Self> {
        Self::decode_record(resolver, ty, text, depth, &projection::Layout::new(prior, &[]))
    }

    fn decode_record(
        resolver: Resolver<'_>,
        ty: SqlType,
        text: String,
        depth: usize,
        layouts: &projection::Layout<'_>,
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
        if ty.record_element().is_some() {
            let value = crate::text(text);
            let saved = layouts_of(resolver, [ty], |oid| match layouts.slots(oid) {
                Some(slots) => Ok(slots.to_vec()),
                None => resolver.composite_slots(oid),
            })?;
            return Ok(Self::Container(ty.oid(), value, saved));
        }
        if ty.range_subtype().is_some() || ty.is_named_enum() {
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
        for (index, slot) in layout.iter().enumerate() {
            fields.push(match slot {
                None => Self::Null,
                Some((_, field)) => match values.next().ok_or_else(sql_error::invalid_row)? {
                    None => Self::Null,
                    Some(bytes) => Self::decode_record(
                        resolver,
                        field.clone(),
                        std::str::from_utf8(&bytes)?.into(),
                        depth + 1,
                        &layouts.field(index),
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
            Self::anonymous_row(resolver, fields, layouts)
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

    // A changed descriptor can refer to a NULL field or array element.
    // Inspect the actual rows before reporting a mismatch or projecting
    // added and dropped slots.
    fn projected(&self, resolver: Resolver<'_>) -> error::Result<Option<ScalarValue>> {
        let Self::Container(oid, value, layouts) = self else {
            return Ok(None);
        };
        if value.nested_records().is_empty() && layouts.is_current(|oid| resolver.composite_slots(oid)) {
            return Ok(None);
        }
        projection::project(resolver, *oid, layouts, value, None).map(Some)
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
                } else if let Some(current) = self.projected(resolver)? {
                    return resolver.output(&current, Oid::TEXT);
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
        if let Self::Container(Oid::RECORD, value, _) = &self {
            if !target.is_builtin() && resolver.is_composite(target)? {
                let ty = value.record_type().ok_or_else(sql_error::invalid_row)?.clone();
                return self.expression(resolver, ty)?.assignment(host, target);
            }
        }
        if let Self::Row(_, fields) = &self {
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
            Self::Row(..) if target == Oid::RECORD => Ok(self),
            Self::Named(oid, ..) if target == oid || target == Oid::RECORD => Ok(self),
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
            Self::Named(..) | Self::Row(..) | Self::Container(Oid::RECORD, ..)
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

    pub(super) fn composite_parameter(&self, resolver: Resolver<'_>) -> error::Result<ScalarValue> {
        let mut names = Vec::new();
        let mut types = Vec::new();
        let mut values = Vec::new();
        for (name, ty, value) in self.fields(resolver)? {
            // Domain values are kept in their base representation.
            let target = ty.base_type().oid();
            let parameter = match value {
                Self::Row(..) => value.composite_parameter(resolver)?,
                _ => value.parameter_value(resolver, target).or_else(|error| {
                    // A direct assignment expanded this field, or it is an
                    // array of rows. Re-encode its original slots if it
                    // cannot be projected yet.
                    let retained = match value {
                        Self::Named(..) => matches!(self, Self::Row(..)),
                        _ => matches!(value, Self::Container(..)),
                    };
                    if !retained || !version_mismatch(&error) {
                        return Err(error);
                    }
                    let mut saved = sql_spi::RecordLayouts::default();
                    let row = value.materialize(resolver, &mut saved)?;
                    with_layouts(row, saved.descriptors(true, |_| true))
                })?,
            };
            // A nested anonymous row can have a different shape from
            // the one declared for its field when the row was built.
            types.push(match parameter.record_type() {
                Some(actual) if target == Oid::RECORD => actual.clone(),
                _ => ty,
            });
            names.push(name);
            values.push(parameter);
        }
        let row = resolver.record(values, &types)?;
        let Self::Row(nulls, _) = self else {
            return Ok(row);
        };
        // The catalog cannot describe an anonymous row, and a polymorphic
        // function only receives the RECORD type number. Its field names
        // and types have to travel with the value.
        let mut nested = nulls.descriptors(false, |oid| resolver.composite_slots(oid).is_err());
        nested.extend_from_slice(row.nested_records());
        let bytes = row.into_bytes().map_err(|_| sql_error::invalid_row())?;
        let row = match SqlType::anonymous_record(names.into_iter().zip(types).collect()) {
            Some(ty) => ScalarValue::record(bytes, ty),
            None => ScalarValue::binary(bytes),
        };
        with_layouts(row, nested)
    }

    // A parameter, either a single field or part of a whole-row parameter,
    // can be forwarded without reading the nested row.
    pub(crate) fn parameter_value(
        &self,
        resolver: Resolver<'_>,
        target: Oid,
    ) -> error::Result<ScalarValue> {
        if target == Oid::RECORD && matches!(self, Self::Row(..)) {
            return self.composite_parameter(resolver);
        }
        let (Oid::RECORD, Self::Container(Oid::RECORD, scalar, layouts)) = (target, self) else {
            return self.clone().return_value(resolver, target);
        };
        if scalar.nested_records().is_empty() && layouts.is_current(|oid| resolver.composite_slots(oid)) {
            return Ok(scalar.clone());
        }

        // Project compatible values now. A comparison can stop
        // before reaching a stale sibling, even of the same type.
        let mut nested = layouts.descriptors(false, |oid| resolver.composite_slots(oid).is_err());
        let row = projection::project(resolver, target, layouts, scalar, Some(&mut nested))?;
        with_layouts(row, nested)
    }

    pub(crate) fn return_value(
        self,
        resolver: Resolver<'_>,
        target: Oid,
    ) -> error::Result<ScalarValue> {
        if matches!(&self, Self::Container(oid, ..) if *oid == target) {
            if let Some(value) = self.projected(resolver)? {
                return Ok(value);
            }
        }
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
