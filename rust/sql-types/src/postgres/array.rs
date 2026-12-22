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

//! PostgreSQL arrays in row-major order. Each dimension owns its lower
//! bound and length. An empty array has no dimensions.
use super::Oid;
use std::fmt::{self, Write};

impl Oid {
    pub fn array_element(self) -> Option<Self> {
        Some(match self {
            Self::INT2_ARRAY | Self::INT2_VECTOR => Self::INT2,
            Self::INT4_ARRAY => Self::INT4,
            Self::INT8_ARRAY => Self::INT8,
            Self::NUMERIC_ARRAY => Self::NUMERIC,
            Self::INET_ARRAY => Self::INET,
            Self::CIDR_ARRAY => Self::CIDR,
            Self::FLOAT4_ARRAY => Self::FLOAT4,
            Self::FLOAT8_ARRAY => Self::FLOAT8,
            Self::OID_ARRAY | Self::OID_VECTOR => Self::OID,
            Self::REGCLASS_ARRAY => Self::REGCLASS,
            Self::POINT_ARRAY => Self::POINT,
            Self::CHAR_ARRAY => Self::CHAR,
            Self::TEXT_ARRAY => Self::TEXT,
            Self::NAME_ARRAY => Self::NAME,
            Self::ACLITEM_ARRAY => Self::ACLITEM,
            _ => return None,
        })
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct ArrayDimension {
    pub lower: i32,
    pub len: usize,
}

impl fmt::Display for ArrayDimension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}:{}]", self.lower, i64::from(self.lower) + self.len as i64 - 1)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ArrayInputError {
    Syntax,
    Shape,
    Bounds,
    Rank,
    UpperBound,
    ReversedBounds,
    TooLarge,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Array {
    pub dimensions: Vec<ArrayDimension>,
    pub elements: Vec<Option<String>>,
}

impl Array {
    pub const MAX_DIMENSIONS: usize = 6;
    pub const MAX_ITEMS: usize = ((1 << 30) - 1) / 8;

    pub fn new(dimensions: Vec<ArrayDimension>, elements: Vec<Option<String>>) -> Option<Self> {
        if dimensions.len() > Self::MAX_DIMENSIONS || elements.len() > Self::MAX_ITEMS {
            return None;
        }
        let count =
            dimensions
                .iter()
                .try_fold(usize::from(!dimensions.is_empty()), |count, dim| {
                    dim.lower.checked_add(i32::try_from(dim.len).ok()?)?;
                    count.checked_mul(dim.len)
                })?;
        if count != elements.len() {
            return None;
        }
        Some(if count == 0 {
            Self::default()
        } else {
            Self {
                dimensions,
                elements,
            }
        })
    }

    pub fn vector(lower: i32, elements: Vec<Option<String>>) -> Self {
        let dimensions = if elements.is_empty() {
            Vec::new()
        } else {
            vec![ArrayDimension {
                lower,
                len: elements.len(),
            }]
        };
        Self {
            dimensions,
            elements,
        }
    }

    /// Scalar output preserves numeric scale and the sign of floating zero.
    /// Ignore those differences only when matching canonical array elements.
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
            .try_fold(0, |offset, (d, index)| {
                let n = usize::try_from(index.checked_sub(d.lower)?).ok()?;
                (n < d.len).then(|| offset * d.len + n)
            })
    }

    pub fn into_slices(self, rank: usize) -> Option<impl Iterator<Item = Self>> {
        if rank == 0 || rank > self.dimensions.len() {
            return None;
        }
        let dimensions = self.dimensions[self.dimensions.len() - rank..].to_vec();
        let width = dimensions.iter().map(|d| d.len).product::<usize>();
        let mut elements = self.elements.into_iter();
        Some((0..elements.len() / width).map(move |_| Self {
            dimensions: dimensions.clone(),
            elements: elements.by_ref().take(width).collect(),
        }))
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
                    Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::OID | Oid::REGCLASS => {
                        a.parse::<i64>().ok()?.cmp(&b.parse::<i64>().ok()?)
                    }
                    Oid::FLOAT4 | Oid::FLOAT8 => {
                        let (a, b) = (a.parse::<f64>().ok()?, b.parse::<f64>().ok()?);
                        a.partial_cmp(&b)
                            .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
                    }
                    Oid::TEXT => a.cmp(b),
                    _ => return None,
                },
            };
            if order != Ordering::Equal {
                return Some(order);
            }
        }
        Some(
            self.elements
                .len()
                .cmp(&other.elements.len())
                .then_with(|| self.dimensions.len().cmp(&other.dimensions.len()))
                .then_with(|| {
                    self.dimensions
                        .iter()
                        .map(|d| d.len)
                        .cmp(other.dimensions.iter().map(|d| d.len))
                })
                .then_with(|| {
                    self.dimensions
                        .iter()
                        .map(|d| d.lower)
                        .cmp(other.dimensions.iter().map(|d| d.lower))
                }),
        )
    }

    pub fn parse(input: &str, ty: Oid) -> Option<Self> {
        Self::parse_input(input, ty).ok()
    }

    pub fn parse_input(input: &str, ty: Oid) -> Result<Self, ArrayInputError> {
        use ArrayInputError::*;
        let element = ty.array_element().ok_or(Syntax)?;
        let mut input = input.trim();
        if matches!(ty, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
            let elements = input
                .split_ascii_whitespace()
                .map(|s| normalize(s, element).map(Some))
                .collect::<Option<_>>()
                .ok_or(Syntax)?;
            return Ok(Self::vector(0, elements));
        }
        let mut bounds = Vec::new();
        while let Some(rest) = input.strip_prefix('[') {
            if bounds.len() == Self::MAX_DIMENSIONS {
                return Err(Rank);
            }
            let (spec, body) = rest.split_once(']').ok_or(Syntax)?;
            let (lower, upper) = spec.split_once(':').unwrap_or(("1", spec));
            let lower: i32 = lower.parse().map_err(|_| Syntax)?;
            let upper: i32 = upper.parse().map_err(|_| Syntax)?;
            if upper < lower {
                return Err(ReversedBounds);
            }
            if upper == i32::MAX {
                return Err(UpperBound);
            }
            let len = upper
                .checked_sub(lower)
                .and_then(|n| n.checked_add(1))
                .ok_or(TooLarge)? as usize;
            bounds.push(ArrayDimension { lower, len });
            input = body.trim_start();
        }
        if !bounds.is_empty() {
            input = input.strip_prefix('=').ok_or(Syntax)?.trim_start();
        }
        let mut chars = input.chars().peekable();
        let mut elements = Vec::new();
        let dimensions = parse_level(&mut chars, element, 0, &mut elements)?;
        if chars.next().is_some() {
            return Err(Syntax);
        }
        if bounds.is_empty() {
            bounds = dimensions;
        } else if !bounds
            .iter()
            .map(|d| d.len)
            .eq(dimensions.iter().map(|d| d.len))
        {
            return Err(Bounds);
        }
        Self::new(bounds, elements).ok_or(TooLarge)
    }
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

fn skip_space(chars: &mut Chars<'_>) {
    while chars.next_if(|c| c.is_whitespace()).is_some() {}
}

fn parse_level(
    chars: &mut Chars<'_>,
    element: Oid,
    depth: usize,
    elements: &mut Vec<Option<String>>,
) -> Result<Vec<ArrayDimension>, ArrayInputError> {
    use ArrayInputError::*;
    if depth >= Array::MAX_DIMENSIONS {
        return Err(Rank);
    }
    chars.next_if_eq(&'{').ok_or(Syntax)?;
    skip_space(chars);
    if depth == 0 && chars.next_if_eq(&'}').is_some() {
        return Ok(Vec::new());
    }
    let nested = chars.peek() == Some(&'{');
    let mut dimensions = Vec::new();
    let mut len = 0;
    loop {
        if nested {
            let child = parse_level(chars, element, depth + 1, elements)?;
            if len == 0 {
                dimensions = child;
            } else if dimensions != child {
                return Err(Shape);
            }
        } else {
            elements.push(parse_element(chars, element).ok_or(Syntax)?);
        }
        len += 1;
        skip_space(chars);
        match chars.next().ok_or(Syntax)? {
            '}' => break,
            ',' => skip_space(chars),
            _ => return Err(Syntax),
        }
    }
    dimensions.insert(0, ArrayDimension { lower: 1, len });
    Ok(dimensions)
}

fn parse_element(chars: &mut Chars<'_>, element: Oid) -> Option<Option<String>> {
    let quoted = chars.next_if_eq(&'"').is_some();
    let mut escaped = false;
    let mut value = String::new();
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
    Some(
        if !quoted && !escaped && value.eq_ignore_ascii_case("NULL") {
            None
        } else {
            Some(normalize(&value, element)?)
        },
    )
}

fn normalize(s: &str, element: Oid) -> Option<String> {
    Some(match element {
        Oid::INET | Oid::CIDR => super::Network::parse(s, element == Oid::CIDR)?.to_string(),
        Oid::FLOAT4 => super::FloatText(s.trim().parse::<f32>().ok()?).to_string(),
        Oid::FLOAT8 => super::FloatText(s.trim().parse::<f64>().ok()?).to_string(),
        Oid::INT2 => s.trim().parse::<i16>().ok()?.to_string(),
        Oid::INT4 => s.trim().parse::<i32>().ok()?.to_string(),
        Oid::INT8 => s.trim().parse::<i64>().ok()?.to_string(),
        Oid::OID | Oid::REGCLASS => s.trim().parse::<u32>().ok()?.to_string(),
        Oid::POINT => super::Point::parse(s).ok()?.to_string(),
        Oid::CHAR if s.len() > 1 => return None,
        _ => s.to_owned(),
    })
}

impl fmt::Display for Array {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.dimensions.iter().any(|d| d.lower != 1) {
            for d in &self.dimensions {
                write!(f, "{d}")?;
            }
            f.write_char('=')?;
        }
        write_level(f, &self.dimensions, &self.elements)
    }
}

fn write_level(
    f: &mut fmt::Formatter<'_>,
    dimensions: &[ArrayDimension],
    elements: &[Option<String>],
) -> fmt::Result {
    f.write_char('{')?;
    if let Some((dim, inner)) = dimensions.split_first() {
        let width = elements.len() / dim.len;
        for (i, group) in elements.chunks_exact(width).enumerate() {
            if i > 0 {
                f.write_char(',')?;
            }
            if inner.is_empty() {
                write_element(f, &group[0])?;
            } else {
                write_level(f, inner, group)?;
            }
        }
    }
    f.write_char('}')
}

fn write_element(f: &mut fmt::Formatter<'_>, element: &Option<String>) -> fmt::Result {
    let Some(s) = element else {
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

pub fn encode_text_array(values: impl IntoIterator<Item = String>) -> String {
    Array::vector(1, values.into_iter().map(Some).collect()).to_string()
}

pub fn decode_text_array(text: &str) -> Option<Vec<String>> {
    let array = Array::parse(text, Oid::TEXT_ARRAY)?;
    (array.dimensions.len() <= 1).then_some(())?;
    array.elements.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multidimensional_round_trip_slices_and_bounds() {
        let text = r#"[-2:-1][2:3]={{"a,b",NULL},{"NULL","{"}}"#;
        let array = Array::parse(text, Oid::TEXT_ARRAY).unwrap();
        assert_eq!(array.to_string(), text);
        assert_eq!(array.offset(&[-1, 2]), Some(2));
        assert_eq!(array.offset(&[-1]), None);
        assert_eq!(array.offset(&[-1, 4]), None);
        let slices: Vec<_> = array
            .into_slices(1)
            .unwrap()
            .map(|a| a.to_string())
            .collect();
        assert_eq!(slices, [r#"[2:3]={"a,b",NULL}"#, r#"[2:3]={"NULL","{"}"#]);
    }

    #[test]
    fn rejects_inconsistent_shapes_and_bounds() {
        for text in [
            "{{1},{2,3}}",
            "{1,{2}}",
            "{{1},2}",
            "[1:3]={1,2}",
            "[2147483647:2147483647]={1}",
            "{{{{{{{1}}}}}}}",
            "{{}}",
            "{1,}",
        ] {
            assert!(Array::parse(text, Oid::TEXT_ARRAY).is_none(), "{text}");
        }
        for (text, error) in [
            ("{{1},{2,3}}", ArrayInputError::Shape),
            ("[1:3]={1,2}", ArrayInputError::Bounds),
            ("[2:1]={}", ArrayInputError::ReversedBounds),
            ("[2147483647:2147483647]={1}", ArrayInputError::UpperBound),
            ("{{{{{{{1}}}}}}}", ArrayInputError::Rank),
        ] {
            assert_eq!(Array::parse_input(text, Oid::INT4_ARRAY), Err(error));
        }
        assert!(Array::parse("{}", Oid::INT4_ARRAY)
            .unwrap()
            .dimensions
            .is_empty());
    }
}
