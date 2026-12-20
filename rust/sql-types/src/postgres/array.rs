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
use super::Oid;
use std::fmt::{self, Write};

impl Oid {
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

    pub fn array_element(self) -> Option<Self> {
        Some(match self {
            Self::BOOL_ARRAY => Self::BOOL,
            Self::NUMERIC_ARRAY => Self::NUMERIC,
            Self::INT2_VECTOR_ARRAY => Self::INT2_VECTOR,
            Self::XID_ARRAY => Self::XID,
            Self::OID_VECTOR_ARRAY => Self::OID_VECTOR,
            Self::TIMESTAMP_ARRAY => Self::TIMESTAMP,
            Self::INT2_ARRAY | Self::INT2_VECTOR => Self::INT2,
            Self::INT4_ARRAY => Self::INT4,
            Self::INT4_RANGE_ARRAY => Self::INT4_RANGE,
            Self::INT4_MULTIRANGE_ARRAY => Self::INT4_MULTIRANGE,
            Self::INT8_ARRAY => Self::INT8,
            Self::TID_ARRAY => Self::TID,
            Self::UUID_ARRAY => Self::UUID,
            Self::INET_ARRAY => Self::INET,
            Self::CIDR_ARRAY => Self::CIDR,
            Self::FLOAT4_ARRAY => Self::FLOAT4,
            Self::FLOAT8_ARRAY => Self::FLOAT8,
            Self::OID_ARRAY | Self::OID_VECTOR => Self::OID,
            Self::REGCLASS_ARRAY => Self::REGCLASS,
            Self::REGTYPE_ARRAY => Self::REGTYPE,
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
            | Oid::FLOAT4_ARRAY | Oid::FLOAT8_ARRAY | Oid::TEXT_ARRAY | Oid::UUID_ARRAY | Oid::TID_ARRAY)
    }

    /// Compare arrays element by element. A NULL element
    /// sorts last. Dimensions and lower bounds break ties between equal prefixes.
    pub fn compare(&self, other: &Self, ty: Oid) -> Option<std::cmp::Ordering> {
        use std::cmp::Ordering;
        let element = ty.array_element()?;
        for (a, b) in self.elements.iter().zip(&other.elements) {
            let order = match (a, b) {
                (None, None) => Ordering::Equal,
                (None, _) => Ordering::Greater,
                (_, None) => Ordering::Less,
                (Some(a), Some(b)) => match element {
                    Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::OID | Oid::REGCLASS | Oid::REGTYPE =>
                        a.parse::<i64>().ok()?.cmp(&b.parse::<i64>().ok()?),
                    Oid::FLOAT4 | Oid::FLOAT8 => {
                        let (a, b) = (a.parse::<f64>().ok()?, b.parse::<f64>().ok()?);
                        a.partial_cmp(&b).unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
                    }
                    Oid::TID => super::TupleId::parse(a)?.packed().cmp(&super::TupleId::parse(b)?.packed()),
                    Oid::TEXT | Oid::UUID => a.cmp(b),
                    _ => return None,
                },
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

    pub fn parse(input: &str, ty: Oid) -> Option<Self> {
        let element = ty.array_element()?;
        let mut elements = Vec::new();
        let dimensions = Self::visit(input, ty, |item| {
            elements.push(match item {
                Some(value) => Some(normalize(value, element)?),
                None => None,
            });
            Some(())
        })?;
        Some(Self { dimensions, elements })
    }

    /// Visit unescaped elements with a single scratch buffer. The caller
    /// converts each non-null value to the declared element type. Discard
    /// partial output if the syntax, dimensions or visitor are invalid.
    pub fn visit(
        input: &str,
        ty: Oid,
        mut accept: impl FnMut(Option<&str>) -> Option<()>,
    ) -> Option<Vec<ArrayDimension>> {
        ty.array_element()?;
        let mut input = input.trim();
        if matches!(ty, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
            let mut len = 0;
            for item in input.split_ascii_whitespace() {
                accept(Some(item))?;
                len += 1;
            }
            return Some(if len == 0 { Vec::new() } else { vec![ArrayDimension { lower: 0, len }] });
        }
        let mut bounds = Vec::new();
        while let Some(rest) = input.strip_prefix('[') {
            if bounds.len() == Self::MAX_DIMENSIONS { return None; }
            let (range, body) = rest.split_once(']')?;
            let (lo, hi) = range.split_once(':')?;
            let lower = lo.parse::<i32>().ok()?;
            let len = hi.parse::<i32>().ok()?.checked_add(1)?.checked_sub(lower)?;
            if len <= 0 { return None; }
            bounds.push(ArrayDimension { lower, len });
            input = body;
        }
        if !bounds.is_empty() {
            input = input.strip_prefix('=')?;
        }
        let mut chars = input.chars().peekable();
        let mut dimensions = Vec::new();
        Self::read_level(&mut chars, 0, &mut dimensions, &mut String::new(), &mut accept)?;
        if chars.next().is_some() { return None; }
        if bounds.is_empty() { return Some(dimensions); }
        bounds.iter().map(|d| d.len).eq(dimensions.iter().map(|d| d.len)).then_some(bounds)
    }

    fn read_level(
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
        depth: usize,
        dimensions: &mut Vec<ArrayDimension>,
        value: &mut String,
        accept: &mut impl FnMut(Option<&str>) -> Option<()>,
    ) -> Option<()> {
        if depth >= Self::MAX_DIMENSIONS { return None; }
        chars.next_if_eq(&'{')?;
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if depth == 0 && chars.next_if_eq(&'}').is_some() { return Some(()); }
        let nested = chars.peek() == Some(&'{');
        if depth == dimensions.len() {
            dimensions.push(ArrayDimension { lower: 1, len: 0 });
        } else if nested != (depth + 1 < dimensions.len()) {
            return None;
        }
        let mut count: i32 = 0;
        loop {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            if nested {
                Self::read_level(chars, depth + 1, dimensions, value, accept)?;
            } else {
                Self::read_element(chars, value, accept)?;
            }
            count = count.checked_add(1)?;
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            match chars.next()? {
                '}' => break,
                ',' => (),
                _ => return None,
            }
        }
        let len = &mut dimensions[depth].len;
        if *len != 0 && *len != count { return None; }
        *len = count;
        Some(())
    }

    fn read_element(
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
        value: &mut String,
        accept: &mut impl FnMut(Option<&str>) -> Option<()>,
    ) -> Option<()> {
        let quoted = chars.next_if_eq(&'"').is_some();
        let mut escaped = false;
        value.clear();
        let mut end = 0;
        while let Some(&c) = chars.peek() {
            if quoted && c == '"' || !quoted && matches!(c, ',' | '}') {
                break;
            }
            chars.next();
            if c == '\\' {
                escaped = true;
                value.push(chars.next()?);
            } else {
                if !quoted && matches!(c, '"' | '{' | '}') {
                    return None;
                }
                value.push(c);
                if !quoted && c.is_whitespace() {
                    continue;
                }
            }
            end = value.len();
        }
        if quoted {
            chars.next_if_eq(&'"')?;
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
        } else {
            value.truncate(end);
            if value.is_empty() {
                return None;
            }
        }
        if !quoted && !escaped && value.eq_ignore_ascii_case("NULL") {
            accept(None)?;
        } else {
            accept(Some(value))?;
        }
        Some(())
    }

    /// Write one element using the same quoting rules as the stored array.
    pub fn write_element(f: &mut impl Write, value: Option<&str>) -> fmt::Result {
        let Some(s) = value else {
            f.write_str("NULL")?;
            return Ok(());
        };
        if s.is_empty()
            || s.eq_ignore_ascii_case("NULL")
            || s.contains([',', '{', '}', '"', '\\'])
            || s.contains(char::is_whitespace)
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
        Oid::BOOL => if super::parse_boolean(s)? { "t" } else { "f" }.to_owned(),
        Oid::INT2 => i16::try_from(super::integer::signed(s).ok()?).ok()?.to_string(),
        Oid::INT4 => i32::try_from(super::integer::signed(s).ok()?).ok()?.to_string(),
        Oid::INT8 => i64::try_from(super::integer::signed(s).ok()?).ok()?.to_string(),
        Oid::TID => super::TupleId::parse(s)?.to_string(),
        Oid::UUID => super::parse_uuid(s.as_bytes())?.to_string(),
        Oid::OID | Oid::REGCLASS | Oid::REGTYPE => super::integer::oid(s).ok()?.to_string(),
        Oid::NAME => s[..s.floor_char_boundary(63)].to_owned(),
        Oid::CHAR if s.len() > 1 => return None,
        _ => s.to_owned(),
    })
}

impl fmt::Display for Array {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.dimensions.iter().any(|dim| dim.lower != 1) {
            for dim in &self.dimensions {
                write!(f, "[{}:{}]", dim.lower, i64::from(dim.lower) + i64::from(dim.len) - 1)?;
            }
            f.write_char('=')?;
        }
        fn level(f: &mut fmt::Formatter<'_>, dims: &[ArrayDimension], items: &mut std::slice::Iter<'_, Option<String>>) -> fmt::Result {
            f.write_char('{')?;
            if let Some((dim, rest)) = dims.split_first() {
                for i in 0..dim.len {
                    if i != 0 { f.write_char(',')?; }
                    if rest.is_empty() {
                        Array::write_element(f, items.next().ok_or(fmt::Error)?.as_deref())?;
                    } else {
                        level(f, rest, items)?;
                    }
                }
            }
            f.write_char('}')
        }
        level(f, &self.dimensions, &mut self.elements.iter())
    }
}

pub fn encode_text_array(values: impl IntoIterator<Item = String>) -> String {
    Array::vector(1, values.into_iter().map(Some).collect()).to_string()
}

pub fn decode_text_array(text: &str) -> Option<Vec<String>> {
    Array::parse(text, Oid::TEXT_ARRAY)?.elements.into_iter().collect()
}
