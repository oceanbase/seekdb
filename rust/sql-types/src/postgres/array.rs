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

//! PostgreSQL arrays in row-major order. Rows store canonical text. Element
//! nullability and the lower bound survive SQL evaluation and wire encoding.
mod input;
pub use input::{ArrayInputError, VisitError};
use super::Oid;
use std::fmt::{self, Write};

fn is_space(c: char) -> bool {
    c.is_ascii_whitespace() || c == '\x0b'
}

impl Oid {
    pub const fn typdelim(self) -> char {
        if matches!(self, Self::BOX | Self::BOX_ARRAY) { ';' } else { ',' }
    }

    /// Fixed-width types such as point support subscripting without being
    /// arrays for polymorphic type resolution or storage.
    pub fn subscript_element(self) -> Option<Self> {
        match self {
            Self::POINT => Some(Self::FLOAT8),
            _ => self.array_element(),
        }
    }

    pub fn is_true_array(self) -> bool {
        self.array_element().is_some() && !matches!(self, Self::INT2_VECTOR | Self::OID_VECTOR)
    }

    /// pg_proc.provariadic holds an element type, even when the
    /// declared array belongs to a polymorphic family.
    pub fn variadic_element(self) -> Option<Self> {
        match self {
            Self::ANYARRAY => Some(Self::ANYELEMENT),
            Self::ANYCOMPATIBLEARRAY => Some(Self::ANYCOMPATIBLE),
            Self::ANY => Some(Self::ANY),
            _ => self.array_element(),
        }
    }

    pub const fn array_element(self) -> Option<Self> {
        Some(match self {
            Self::BIT_ARRAY => Self::BIT,
            Self::VARBIT_ARRAY => Self::VARBIT,
            Self::BOOL_ARRAY => Self::BOOL,
            Self::BYTEA_ARRAY => Self::BYTEA,
            Self::RECORD_ARRAY => Self::RECORD,
            Self::JSON_ARRAY => Self::JSON,
            Self::JSONB_ARRAY => Self::JSONB,
            Self::JSONPATH_ARRAY => Self::JSONPATH,
            Self::NUMERIC_ARRAY => Self::NUMERIC,
            Self::INT2_VECTOR_ARRAY => Self::INT2_VECTOR,
            Self::XID_ARRAY => Self::XID,
            Self::OID_VECTOR_ARRAY => Self::OID_VECTOR,
            Self::INTERVAL_ARRAY => Self::INTERVAL,
            Self::TIMESTAMPTZ_ARRAY => Self::TIMESTAMPTZ,
            Self::TIMESTAMP_ARRAY => Self::TIMESTAMP,
            Self::DATE_ARRAY => Self::DATE,
            Self::TIME_ARRAY => Self::TIME,
            Self::INT2_ARRAY | Self::INT2_VECTOR => Self::INT2,
            Self::INT4_ARRAY => Self::INT4,
            Self::INT4_RANGE_ARRAY => Self::INT4_RANGE,
            Self::INT4_MULTIRANGE_ARRAY => Self::INT4_MULTIRANGE,
            Self::NUM_RANGE_ARRAY => Self::NUM_RANGE,
            Self::NUM_MULTIRANGE_ARRAY => Self::NUM_MULTIRANGE,
            Self::TS_RANGE_ARRAY => Self::TS_RANGE,
            Self::TS_MULTIRANGE_ARRAY => Self::TS_MULTIRANGE,
            Self::TSTZ_RANGE_ARRAY => Self::TSTZ_RANGE,
            Self::TSTZ_MULTIRANGE_ARRAY => Self::TSTZ_MULTIRANGE,
            Self::DATE_RANGE_ARRAY => Self::DATE_RANGE,
            Self::DATE_MULTIRANGE_ARRAY => Self::DATE_MULTIRANGE,
            Self::INT8_RANGE_ARRAY => Self::INT8_RANGE,
            Self::INT8_MULTIRANGE_ARRAY => Self::INT8_MULTIRANGE,
            Self::INT8_ARRAY => Self::INT8,
            Self::TID_ARRAY => Self::TID,
            Self::UUID_ARRAY => Self::UUID,
            Self::INET_ARRAY => Self::INET,
            Self::CIDR_ARRAY => Self::CIDR,
            Self::FLOAT4_ARRAY => Self::FLOAT4,
            Self::FLOAT8_ARRAY => Self::FLOAT8,
            Self::OID_ARRAY | Self::OID_VECTOR => Self::OID,
            Self::REGCLASS_ARRAY => Self::REGCLASS,
            Self::REGPROC_ARRAY => Self::REGPROC,
            Self::REGPROCEDURE_ARRAY => Self::REGPROCEDURE,
            Self::REGOPER_ARRAY => Self::REGOPER,
            Self::REGOPERATOR_ARRAY => Self::REGOPERATOR,
            Self::REGNAMESPACE_ARRAY => Self::REGNAMESPACE,
            Self::REGROLE_ARRAY => Self::REGROLE,
            Self::REGCONFIG_ARRAY => Self::REGCONFIG,
            Self::REGDICTIONARY_ARRAY => Self::REGDICTIONARY,
            Self::REGCOLLATION_ARRAY => Self::REGCOLLATION,
            Self::REGDATABASE_ARRAY => Self::REGDATABASE,
            Self::TIMETZ_ARRAY => Self::TIME_WITH_TIME_ZONE,
            Self::REGTYPE_ARRAY => Self::REGTYPE,
            Self::POINT_ARRAY => Self::POINT,
            Self::BOX_ARRAY => Self::BOX,
            Self::CHAR_ARRAY => Self::CHAR,
            Self::TEXT_ARRAY => Self::TEXT,
            Self::BPCHAR_ARRAY => Self::BPCHAR,
            Self::VARCHAR_ARRAY => Self::VARCHAR,
            Self::NAME_ARRAY => Self::NAME,
            Self::ACLITEM_ARRAY => Self::ACLITEM,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArrayDimension {
    pub lower: i32,
    pub len: i32,
}

#[derive(Debug)]
pub struct Array {
    pub dimensions: Vec<ArrayDimension>,
    pub elements: Vec<Option<String>>,
}

impl Array {
    pub const MAX_DIMENSIONS: usize = 6;

    pub fn vector(lower: i32, elements: Vec<Option<String>>) -> Self {
        let mut dimensions = Vec::new();
        if !elements.is_empty() {
            dimensions.push(ArrayDimension { lower, len: elements.len() as i32 });
        }
        Self { dimensions, elements }
    }

    pub fn lower(&self) -> i32 {
        self.dimensions.first().map_or(1, |d| d.lower)
    }

    pub fn supports_order(ty: Oid) -> bool {
        matches!(ty, Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY | Oid::OID_ARRAY
            | Oid::FLOAT4_ARRAY | Oid::FLOAT8_ARRAY | Oid::TEXT_ARRAY | Oid::BYTEA_ARRAY | Oid::UUID_ARRAY | Oid::TID_ARRAY
            | Oid::BIT_ARRAY | Oid::VARBIT_ARRAY | Oid::BOOL_ARRAY
            | Oid::REGCLASS_ARRAY | Oid::REGTYPE_ARRAY | Oid::BPCHAR_ARRAY
            | Oid::VARCHAR_ARRAY | Oid::CHAR_ARRAY | Oid::NAME_ARRAY | Oid::INTERVAL_ARRAY)
    }

    /// Compare arrays element by element. A NULL element
    /// sorts last. Dimensions and lower bounds break ties between equal prefixes.
    pub fn compare(&self, other: &Self, ty: Oid) -> Option<std::cmp::Ordering> {
        let element = ty.array_element()?;
        self.compare_by(other, |a, b| Some(match element {
            Oid::BOOL => super::parse_boolean(a)?.cmp(&super::parse_boolean(b)?),
            Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::OID | Oid::REGCLASS | Oid::REGTYPE =>
                a.parse::<i64>().ok()?.cmp(&b.parse::<i64>().ok()?),
            Oid::FLOAT4 | Oid::FLOAT8 => {
                let (a, b) = (a.parse::<f64>().ok()?, b.parse::<f64>().ok()?);
                a.partial_cmp(&b).unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
            }
            Oid::TID => super::TupleId::parse(a)?.packed().cmp(&super::TupleId::parse(b)?.packed()),
            Oid::INTERVAL => super::interval::Interval::from_storage(a)?.key()
                .cmp(&super::interval::Interval::from_storage(b)?.key()),
            Oid::BPCHAR => a.trim_end_matches(' ').cmp(b.trim_end_matches(' ')),
            Oid::TEXT | Oid::BYTEA | Oid::UUID | Oid::BIT | Oid::VARBIT
            | Oid::VARCHAR | Oid::CHAR | Oid::NAME => a.cmp(b),
            _ => return None,
        }))
    }

    pub fn compare_by(
        &self,
        other: &Self,
        mut compare: impl FnMut(&str, &str) -> Option<std::cmp::Ordering>,
    ) -> Option<std::cmp::Ordering> {
        use std::cmp::Ordering;
        for (a, b) in self.elements.iter().zip(&other.elements) {
            let order = match (a, b) {
                (None, None) => Ordering::Equal,
                (None, _) => Ordering::Greater,
                (_, None) => Ordering::Less,
                (Some(a), Some(b)) => compare(a, b)?,
            };
            if order != Ordering::Equal {
                return Some(order);
            }
        }
        Some(self.elements.len().cmp(&other.elements.len())
            .then(self.dimensions.len().cmp(&other.dimensions.len()))
            .then_with(|| self.dimensions.iter().map(|d| d.len).cmp(other.dimensions.iter().map(|d| d.len)))
            .then_with(|| self.dimensions.iter().map(|d| d.lower).cmp(other.dimensions.iter().map(|d| d.lower))))
    }

    pub fn element_key(element: Oid, value: &str) -> &str {
        match element {
            Oid::NUMERIC if value.contains('.') => {
                value.trim_end_matches('0').trim_end_matches('.')
            }
            Oid::FLOAT4 | Oid::FLOAT8 if value == "-0" => "0",
            _ => value,
        }
    }

    pub fn offset(&self, indices: &[i32]) -> Option<usize> {
        if indices.is_empty() || indices.len() != self.dimensions.len() {
            return None;
        }
        self.dimensions
            .iter()
            .zip(indices)
            .try_fold(0usize, |offset, (d, index)| {
                let n = usize::try_from(index.checked_sub(d.lower)?).ok()?;
                let len = usize::try_from(d.len).ok()?;
                if n >= len { return None; }
                offset.checked_mul(len)?.checked_add(n)
            })
    }

    pub fn into_slices(self, rank: usize) -> Option<impl Iterator<Item = Self>> {
        if rank == 0 || rank > self.dimensions.len() {
            return None;
        }
        let dimensions = self.dimensions[self.dimensions.len() - rank..].to_vec();
        let width = dimensions.iter().try_fold(1usize, |n, d| n.checked_mul(usize::try_from(d.len).ok()?))?;
        let mut elements = self.elements.into_iter();
        Some((0..elements.len().checked_div(width)?).map(move |_| Self {
            dimensions: dimensions.clone(),
            elements: elements.by_ref().take(width).collect(),
        }))
    }

    pub fn parse(input: &str, ty: Oid) -> Option<Self> {
        Self::try_parse(input, ty).ok()
    }

    pub fn try_parse(input:&str, ty:Oid) -> Result<Self, ArrayInputError> {
        let element = ty.array_element().ok_or(ArrayInputError::Element)?;
        let mut elements = Vec::new();
        let dimensions = Self::try_visit(input, ty, |item| {
            elements.push(match item {
                Some(value) => Some(normalize(value, element)?),
                None => None,
            });
            Some(())
        })?;
        Ok(Self { dimensions, elements })
    }

    /// Visit unescaped elements with a single scratch buffer. The caller
    /// converts each non-null value to the declared element type. Discard
    /// partial output if the syntax, dimensions or visitor are invalid.
    pub fn visit(
        input: &str,
        ty: Oid,
        accept: impl FnMut(Option<&str>) -> Option<()>,
    ) -> Option<Vec<ArrayDimension>> {
        Self::try_visit(input, ty, accept).ok()
    }

    /// Write one element using the same quoting rules as the stored array.
    pub fn write_element(f: &mut impl Write, value: Option<&str>) -> fmt::Result {
        Self::write_delimited_element(f, value, ',')
    }

    fn write_delimited_element(f: &mut impl Write, value: Option<&str>, delimiter: char) -> fmt::Result {
        let Some(s) = value else {
            f.write_str("NULL")?;
            return Ok(());
        };
        if s.is_empty()
            || s.eq_ignore_ascii_case("NULL")
            || s.contains([delimiter, '{', '}', '"', '\\'])
            || s.contains(is_space)
        {
            f.write_char('"')?;
            for c in s.chars() {
                if matches!(c, '"' | '\\') {
                    f.write_char('\\')?;
                }
                f.write_char(c)?;
            }
            f.write_char('"')?;
        } else {
            f.write_str(s)?;
        }
        Ok(())
    }
}

fn normalize(s: &str, element: Oid) -> Option<String> {
    Some(match element {
        Oid::INT2_VECTOR | Oid::OID_VECTOR => super::integer::vector(s, element.array_element()?).ok()?,
        Oid::INET | Oid::CIDR => super::Network::parse(s, element == Oid::CIDR)?.to_string(),
        Oid::FLOAT4 => super::FloatText(s.trim().parse::<f32>().ok()?).to_string(),
        Oid::FLOAT8 => super::FloatText(s.trim().parse::<f64>().ok()?).to_string(),
        Oid::BIT | Oid::VARBIT if !s.bytes().all(|b| matches!(b, b'0' | b'1')) => return None,
        Oid::BOOL => super::boolean_output(super::parse_boolean(s)?).to_owned(),
        Oid::INT2 => i16::try_from(super::integer::signed(s).ok()?).ok()?.to_string(),
        Oid::INT4 => i32::try_from(super::integer::signed(s).ok()?).ok()?.to_string(),
        Oid::INT8 => i64::try_from(super::integer::signed(s).ok()?).ok()?.to_string(),
        Oid::TID => super::TupleId::parse(s)?.to_string(),
        Oid::UUID => super::parse_uuid(s.as_bytes())?.to_string(),
        Oid::OID | Oid::REGCLASS | Oid::REGTYPE => super::integer::oid(s).ok()?.to_string(),
        Oid::NAME => s[..s.floor_char_boundary(63)].to_owned(),
        Oid::POINT => super::Point::parse(s).ok()?.to_string(),
        Oid::BOX => super::Geometry::parse(s, Oid::BOX).ok()?.to_string(),
        Oid::CHAR => {
            let mut text = String::new();
            super::write_char(&mut text, super::parse_char(s.as_bytes())).ok()?;
            text
        }
        _ => s.to_owned(),
    })
}

impl fmt::Display for Array {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_with(',', f)
    }
}

impl Array {
    pub fn write_with(&self, delimiter: char, f: &mut impl Write) -> fmt::Result {
        if self.dimensions.iter().any(|dim| dim.lower != 1) {
            for dim in &self.dimensions {
                write!(f, "[{}:{}]", dim.lower, i64::from(dim.lower) + i64::from(dim.len) - 1)?;
            }
            f.write_char('=')?;
        }
        fn level(f: &mut impl Write, delimiter: char, dims: &[ArrayDimension], items: &mut std::slice::Iter<'_, Option<String>>) -> fmt::Result {
            f.write_char('{')?;
            if let Some((dim, rest)) = dims.split_first() {
                for i in 0..dim.len {
                    if i != 0 { f.write_char(delimiter)?; }
                    if rest.is_empty() {
                        Array::write_delimited_element(f, items.next().ok_or(fmt::Error)?.as_deref(), delimiter)?;
                    } else {
                        level(f, delimiter, rest, items)?;
                    }
                }
            }
            f.write_char('}')
        }
        level(f, delimiter, &self.dimensions, &mut self.elements.iter())
    }
}

pub fn encode_text_array(values: impl IntoIterator<Item = String>) -> String {
    Array::vector(1, values.into_iter().map(Some).collect()).to_string()
}

pub fn decode_text_array(text: &str) -> Option<Vec<String>> {
    Array::parse(text, Oid::TEXT_ARRAY)?.elements.into_iter().collect()
}
