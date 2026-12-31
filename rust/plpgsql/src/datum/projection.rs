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

use super::{record, Oid, Resolver, SqlType};
use sql_spi::RecordLayouts;
use values::ScalarValue;

// A field-specific descriptor overrides the source row layout only
// within that field. The normal case has no overrides or path allocation.
#[derive(Clone)]
pub(super) struct Layout<'a> {
    original: &'a RecordLayouts,
    fields: &'a [record::FieldDescriptor],
    path: Vec<usize>,
}

impl<'a> Layout<'a> {
    pub(super) fn new(original: &'a RecordLayouts, fields: &'a [record::FieldDescriptor]) -> Self {
        Self {
            original,
            fields,
            path: Vec::new(),
        }
    }

    pub(super) fn field(&self, index: usize) -> Self {
        let mut child = self.clone();
        if !self.fields.is_empty() || !self.original.is_empty() {
            child.path.push(index);
        }
        child
    }

    pub(super) fn array_types(&self) -> Option<&[SqlType]> {
        record::FieldDescriptor::array_at(self.fields, &self.path)
    }

    pub(super) fn nested(&self) -> Vec<record::FieldDescriptor> {
        record::FieldDescriptor::select(self.fields, &self.path)
    }

    pub(super) fn slots(&self, oid: Oid) -> Option<&[sql_spi::Slot]> {
        self.fields
            .iter()
            .filter(|field| self.path.starts_with(&field.path))
            .filter_map(|field| Some((field.path.len(), field.row()?)))
            .filter(|(_, row)| row.oid == oid)
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, row)| row.slots.as_ref())
            .or_else(|| self.original.slots(oid))
    }
}

pub(super) fn project(
    resolver: Resolver<'_>,
    oid: Oid,
    layouts: &RecordLayouts,
    value: &ScalarValue,
    forward: bool,
) -> error::Result<ScalarValue> {
    // Array element declarations remain valid across projection. Only
    // versioned rows can require rechecking an otherwise current layout.
    if value.nested_records().iter().all(|field| field.row().is_none())
        && layouts.is_current(|oid| resolver.composite_slots(oid))
    {
        return Ok(value.clone());
    }
    let ty = match value.record_type() {
        Some(ty) => ty.clone(),
        None => resolver.array_type(oid)?.ok_or_else(sql_error::invalid_row)?,
    };
    let text = resolver.output(value, Oid::TEXT)?;
    let fields = value.record_layouts();
    let layout = Layout::new(layouts, &fields);
    let mut nested = fields.iter()
        .filter(|field| field.array().is_some()).cloned().collect::<Vec<_>>();
    // A parameter can compare unequal before it reaches a stale sibling.
    if forward {
        nested.extend(layouts.descriptors(false, |oid| resolver.composite_slots(oid).is_err()));
    }
    let bytes = project_field(resolver, &layout, &ty, text.into_bytes(), 0, forward.then_some(&mut nested))?;
    let projected = if ty.record_fields().is_some() {
        ScalarValue::record(bytes.into(), ty)
    } else {
        ScalarValue::binary(bytes.into())
    };
    super::with_layouts(projected, nested)
}

// The original row text is already encoded. During a layout change only
// visit containers and named rows. Rebinding scalar fields here could
// reinterpret unrelated enum labels or an opaque, run-time row shape.
fn project_field(
    resolver: Resolver<'_>,
    layouts: &Layout<'_>,
    ty: &SqlType,
    bytes: Vec<u8>,
    depth: usize,
    mut deferred: Option<&mut Vec<record::FieldDescriptor>>,
) -> error::Result<Vec<u8>> {
    let ty = ty.base_type();
    if depth >= 64 {
        return Err(sql_error::unsupported());
    }
    if ty.domain_array_storage().is_some() {
        return Ok(bytes);
    }
    let elements = if ty.oid() == Oid::RECORD_ARRAY { layouts.array_types() } else { None };
    if ty.record_element().is_some() || elements.is_some() {
        let mut array =
            sql_types::postgres::Array::parse(std::str::from_utf8(&bytes)?, Oid::TEXT_ARRAY)
                .ok_or_else(sql_error::invalid_row)?;
        if elements.is_some_and(|types| types.len() != array.elements.len()) {
            return Err(sql_error::invalid_row());
        }
        let element = if let Some(oid) = ty.record_element() {
            // Even an empty, non-NULL array needs its named element type.
            if array.elements.iter().all(Option::is_none) {
                if layouts.slots(oid).is_some() {
                    resolver.composite_slots(oid)?;
                }
                return Ok(bytes);
            }
            Some(SqlType::composite(oid).ok_or_else(sql_error::invalid_row)?)
        } else {
            None
        };
        for (i, item) in array.elements.iter_mut().enumerate() {
            let Some(item) = item else { continue };
            let ty = element.as_ref().or_else(|| elements?.get(i)).ok_or_else(sql_error::invalid_row)?;
            let raw = std::mem::take(item).into_bytes();
            let child = if elements.is_some() { &layouts.field(i) } else { layouts };
            let projected = project_field(resolver, child, ty, raw, depth + 1, deferred.as_deref_mut())?;
            *item = String::from_utf8(projected).map_err(|_| sql_error::invalid_row())?;
        }
        return Ok(array.to_string().into_bytes());
    }

    let anonymous;
    let catalog;
    let (prior, current) = if let Some(fields) = ty.record_fields() {
        if fields.is_empty() {
            return Ok(bytes);
        }
        anonymous = fields.iter().cloned().map(Some).collect::<Vec<_>>();
        (anonymous.as_slice(), anonymous.as_slice())
    } else if let Some(prior) = layouts.slots(ty.oid()) {
        catalog = resolver.composite_slots(ty.oid())?;
        if let Err(error) = RecordLayouts::check(prior, &catalog) {
            // A parameter may forward stale values without consuming
            // them. Scope each mismatch to its actual non-NULL field,
            // and keep projecting the other fields independently.
            let Some(deferred) = deferred.filter(|_| super::version_mismatch(&error)) else {
                return Err(error);
            };
            if !deferred.iter().any(|field| {
                field.path == layouts.path && field.row().is_some_and(|row| row.oid == ty.oid())
            }) {
                deferred.push(record::FieldDescriptor {
                    path: layouts.path.clone(),
                    layout: record::FieldLayout::Row(record::Descriptor { oid: ty.oid(), slots: prior.into() }),
                    version_mismatch: true,
                });
            }
            return Ok(bytes);
        }
        (prior, catalog.as_slice())
    } else {
        return Ok(bytes);
    };

    // The text contains live fields in attribute order. Advance the input
    // for dropped columns too, and emit a NULL for newly added columns.
    let mut values = if prior.iter().all(Option::is_none) && bytes == b"()" {
        Vec::new()
    } else {
        record::parse(&bytes).map_err(|e| match e {
            values::Error::DatumVersionMismatch => sql_error::datum_version_mismatch(),
            _ => sql_error::invalid_row(),
        })?
    }
    .into_iter();
    let mut out = vec![b'('];
    let mut first = true;
    for (index, slot) in current.iter().enumerate() {
        let value = if prior.get(index).is_some_and(Option::is_some) {
            values.next().ok_or_else(sql_error::invalid_row)?
        } else {
            None
        };
        let Some((_, field)) = slot else { continue };
        if !first {
            out.push(b',');
        }
        first = false;
        if let Some(value) = value {
            let projected = project_field(
                resolver,
                &layouts.field(index),
                field,
                value,
                depth + 1,
                deferred.as_deref_mut(),
            )?;
            record::append(&mut out, &projected);
        }
    }
    if values.next().is_some() {
        return Err(sql_error::invalid_row());
    }
    out.push(b')');
    Ok(out)
}
