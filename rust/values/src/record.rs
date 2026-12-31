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

//! Split a PostgreSQL record without losing quoted empty strings or escapes.
use super::{text_output::OutputError, Error, ScalarValue};
use sql_types::{postgres::DateStyle, Oid, SqlType};
use std::borrow::Cow;

/// Record fields contain labels, whereas stored enums and enum arrays
/// contain member identities. Convert once, before applying record quoting.
pub fn field_text<'a>(value: &'a ScalarValue, ty: &'a SqlType) -> Result<Cow<'a, str>, OutputError> {
    let ty = ty.base_type();
    if ty.is_named_enum() {
        return Ok(Cow::Borrowed(value.view(ty)?.named_enum_label()?));
    }
    if ty.enum_element().is_some() {
        let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
        let raw = std::str::from_utf8(bytes).map_err(|_| OutputError::InvalidText)?;
        return ty.enum_array_text(raw).map(Cow::Owned).ok_or(OutputError::InvalidText);
    }
    crate::text_output::type_output(value, ty.builtin().unwrap_or(Oid::TEXT)).map(Cow::Owned)
}

/// Reverse the label conversion when extracting a field for SQL evaluation.
pub fn enum_field(ty: &SqlType, text: &str) -> Result<Option<ScalarValue>, Error> {
    let ty = ty.base_type();
    if let Some(members) = ty.enum_members() {
        return ScalarValue::named_enum(ty, members.oid(text).ok_or(Error::InvalidRow)?).map(Some);
    }
    let Some(members) = ty.enum_array_members() else { return Ok(None) };
    let mut array = sql_types::postgres::Array::parse(text, Oid::TEXT_ARRAY).ok_or(Error::InvalidRow)?;
    for item in array.elements.iter_mut().flatten() {
        *item = members.oid(item).ok_or(Error::InvalidRow)?.0.to_string();
    }
    Ok(Some(ScalarValue::binary(array.to_string().into_bytes().into())))
}

/// Render canonical record fields only when session formatting can affect
/// the result. SQL casts, variadic output and the wire share this path.
pub fn output<'a>(
    text: &'a str, types: &[Oid], array: bool, style: DateStyle, zone: Option<&dyn crate::TimestampTimeZone>,
) -> Result<std::borrow::Cow<'a, str>, Error> {
    if !types.iter().any(|t| matches!(*t, Oid::TIMESTAMPTZ | Oid::TIMESTAMPTZ_ARRAY) ||
        (!matches!(style, DateStyle::Iso) && matches!(*t, Oid::DATE | Oid::TIMESTAMP | Oid::DATE_ARRAY | Oid::TIMESTAMP_ARRAY))) {
        return Ok(text.into());
    }
    if array {
        // Decode array quoting before applying the record's field escaping.
        let mut array = sql_types::postgres::Array::parse(text, Oid::TEXT_ARRAY)
            .ok_or(Error::InvalidRow)?;
        for row in array.elements.iter_mut().flatten() {
            *row = format_record(row, types, style, zone)?;
        }
        return Ok(array.to_string().into());
    }
    Ok(format_record(text, types, style, zone)?.into())
}

fn format_record(
    text: &str, types: &[Oid], style: sql_types::postgres::DateStyle,
    zone: Option<&dyn crate::TimestampTimeZone>,
) -> Result<String, Error> {
    let fields = parse(text.as_bytes())?;
    if fields.len() != types.len() { return Err(Error::InvalidRow); }
    let mut out = vec![b'('];
    for (i, (field, &oid)) in fields.into_iter().zip(types).enumerate() {
        if i > 0 { out.push(b','); }
        let Some(field) = field else { continue };
        let formatted = match oid {
            oid if oid.is_calendar_array() => {
                crate::array::calendar_text(std::str::from_utf8(&field).map_err(|_| Error::InvalidRow)?, oid, style,
                    |s| crate::text_output::zone_at(zone?, s)).ok_or(Error::InvalidRow)?
            }
            Oid::DATE => {
                crate::array::date_value(std::str::from_utf8(&field).map_err(|_| Error::InvalidRow)?)
                    .ok_or(Error::InvalidRow)?.text(style)
            }
            Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
                let micros = crate::array::timestamp_micros(std::str::from_utf8(&field).map_err(|_| Error::InvalidRow)?).ok_or(Error::InvalidRow)?;
                crate::text_output::timestamp_output(micros, oid == Oid::TIMESTAMPTZ, style,
                    |s| crate::text_output::zone_at(zone?, s)).ok_or(Error::InvalidRow)?
            }
            _ => {
                append(&mut out, &field);
                continue;
            }
        };
        append(&mut out, formatted.as_bytes());
    }
    out.push(b')');
    String::from_utf8(out).map_err(|_| Error::InvalidRow)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Descriptor {
    pub oid: sql_types::Oid,
    pub slots: std::sync::Arc<[Option<(String, sql_types::SqlType)>]>,
}

/// Named rows have catalog slots. Anonymous record arrays instead carry
/// a concrete declaration for each element, which can differ within an array.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldLayout {
    Row(Descriptor),
    Array(std::sync::Arc<[SqlType]>),
}

/// Original descriptor under ROW fields or row-major array elements.
/// Two fields can refer to different versions of the same named row type.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldDescriptor {
    pub path: Vec<usize>,
    pub layout: FieldLayout,
    /// A non-NULL child failed its version check. The record may still
    /// be forwarded or tested for NULL until a consumer requests output.
    pub version_mismatch: bool,
}

impl FieldDescriptor {
    pub fn row(&self) -> Option<&Descriptor> {
        match &self.layout {
            FieldLayout::Row(row) => Some(row),
            FieldLayout::Array(_) => None,
        }
    }

    pub fn array(&self) -> Option<&[SqlType]> {
        match &self.layout {
            FieldLayout::Array(types) => Some(types),
            FieldLayout::Row(_) => None,
        }
    }

    pub fn array_at<'a>(fields: &'a [Self], path: &[usize]) -> Option<&'a [SqlType]> {
        fields.iter().filter(|field| field.path == path).find_map(Self::array)
    }

    pub fn under(&self, slot: usize) -> Self {
        let path = std::iter::once(slot).chain(self.path.iter().copied()).collect();
        Self { path, layout: self.layout.clone(), version_mismatch: self.version_mismatch }
    }

    // A saved catalog layout applies to its whole subtree. Array element
    // declarations belong only to the array at the exact path.
    pub fn select(fields: &[Self], prefix: &[usize]) -> Vec<Self> {
        fields.iter().filter_map(|field| {
            let path = match field.path.strip_prefix(prefix) {
                Some(tail) => tail.to_vec(),
                None if field.row().is_some() && prefix.starts_with(&field.path) => Vec::new(),
                None => return None,
            };
            Some(Self { path, layout: field.layout.clone(), version_mismatch: field.version_mismatch })
        }).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutChange {
    pub record: sql_types::Oid,
    pub attribute: u32,
    pub prior: sql_types::Oid,
    pub current: sql_types::Oid,
}

impl LayoutChange {
    const TAG: &'static [u8] = b"!R1:";

    pub fn store(self, payload: &[u8]) -> super::ScalarValue {
        let mut bytes = Vec::with_capacity(Self::TAG.len() + 32 + payload.len());
        bytes.extend_from_slice(Self::TAG);
        for word in [self.record.0, self.attribute, self.prior.0, self.current.0] {
            bytes.extend_from_slice(format!("{word:08x}").as_bytes());
        }
        bytes.extend_from_slice(payload);
        super::ScalarValue::binary(bytes.into())
    }

    pub fn check(bytes: &[u8]) -> Result<(), Error> {
        if bytes.starts_with(Self::TAG) {
            return Err(Error::DatumVersionMismatch);
        }
        Ok(())
    }

    pub fn read(bytes: &[u8]) -> Option<Self> {
        use sql_types::Oid;
        let bytes = bytes.strip_prefix(Self::TAG)?;
        let mut words = bytes.get(..32)?.as_chunks::<8>().0.iter();
        let mut word = || u32::from_str_radix(std::str::from_utf8(words.next()?).ok()?, 16).ok();
        Some(Self {
            record: Oid(word()?),
            attribute: word()?,
            prior: Oid(word()?),
            current: Oid(word()?),
        })
    }
}

pub fn parse(input: &[u8]) -> Result<Vec<Option<Vec<u8>>>, Error> {
    LayoutChange::check(input)?;
    sql_types::postgres::record::parse(input).map_err(|_| Error::InvalidRow)
}

/// The persisted fields are in live attribute order. The projection maps
/// new fields back to old positions by attnum. Added fields are NULL.
pub fn project(bytes: &[u8], width: usize, projection: &[Option<usize>]) -> Result<Vec<u8>, Error> {
    let fields = if width == 0 && bytes == b"()" {
        Vec::new()
    } else {
        parse(bytes)?
    };
    if fields.len() != width {
        return Err(Error::InvalidRow);
    }
    let mut out = vec![b'('];
    for (i, slot) in projection.iter().enumerate() {
        if i != 0 {
            out.push(b',');
        }
        let Some(slot) = slot else { continue };
        if let Some(data) = fields.get(*slot).ok_or(Error::InvalidRow)? {
            append(&mut out, data);
        }
    }
    out.push(b')');
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    Field(usize),
    EachElement,
}

/// For each column type, paths from the outer record to fields of the
/// changed type. An empty path means the column itself needs projection.
pub type RecordPaths =
    std::collections::BTreeMap<sql_types::postgres::Oid, std::collections::BTreeSet<Vec<Step>>>;

pub fn project_nested(
    bytes: &[u8],
    path: &[Step],
    width: usize,
    projection: &[Option<usize>],
) -> Result<Vec<u8>, Error> {
    LayoutChange::check(bytes)?;
    let Some((&step, rest)) = path.split_first() else {
        return project(bytes, width, projection);
    };
    let Step::Field(slot) = step else {
        let input = std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)?;
        let mut array = sql_types::postgres::Array::parse(input, sql_types::Oid::TEXT_ARRAY)
            .ok_or(Error::InvalidRow)?;
        for item in array.elements.iter_mut().flatten() {
            let projected = project_nested(item.as_bytes(), rest, width, projection)?;
            *item = String::from_utf8(projected).map_err(|_| Error::InvalidRow)?;
        }
        return Ok(array.to_string().into_bytes());
    };
    let mut fields = parse(bytes)?;
    let Some(field) = fields.get_mut(slot).ok_or(Error::InvalidRow)? else {
        return Ok(bytes.to_vec());
    };
    *field = project_nested(field, rest, width, projection)?;
    let mut out = vec![b'('];
    for (i, item) in fields.into_iter().enumerate() {
        if i != 0 {
            out.push(b',');
        }
        if let Some(data) = item {
            append(&mut out, &data);
        }
    }
    out.push(b')');
    Ok(out)
}

pub fn append(out: &mut Vec<u8>, data: &[u8]) {
    if data.is_empty()
        || data
            .iter()
            .any(|b| b.is_ascii_whitespace() || matches!(*b, b',' | b'(' | b')' | b'"' | b'\\'))
    {
        out.push(b'"');
        for b in data {
            if matches!(*b, b'"' | b'\\') {
                out.push(*b)
            }
            out.push(*b);
        }
        out.push(b'"');
    } else {
        out.extend_from_slice(data)
    }
}
