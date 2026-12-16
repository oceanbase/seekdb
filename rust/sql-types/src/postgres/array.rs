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

//! One-dimensional PostgreSQL arrays. Rows store canonical text. Element
//! nullability and the lower bound survive SQL evaluation and wire encoding.
use super::Builtin;
use std::fmt::{self, Write};

impl Builtin {
    pub fn array_element(self) -> Option<Self> {
        use Builtin::*;
        Some(match self {
            Int2Array | Int2Vector => Int2,
            Int4Array => Int4,
            InetArray => Inet,
            CidrArray => Cidr,
            Float4Array => Float4,
            Float8Array => Float8,
            OidArray | OidVector => Oid,
            CharArray => Char,
            TextArray => Text,
            NameArray => Name,
            AclArray => AclItem,
            _ => return None,
        })
    }
}

#[derive(Debug)]
pub struct Array {
    pub lower: i32,
    pub elements: Vec<Option<String>>,
}

impl Array {
    /// Compare one-dimensional arrays element by element. A NULL element
    /// sorts last. Dimensions and lower bounds break ties between equal prefixes.
    pub fn compare(&self, other: &Self, ty: Builtin) -> Option<std::cmp::Ordering> {
        use std::cmp::Ordering;
        let element = ty.array_element()?;
        for (a, b) in self.elements.iter().zip(&other.elements) {
            let order = match (a, b) {
                (None, None) => Ordering::Equal,
                (None, _) => Ordering::Greater,
                (_, None) => Ordering::Less,
                (Some(a), Some(b)) => match element {
                    Builtin::Int2 | Builtin::Int4 | Builtin::Oid =>
                        a.parse::<i64>().ok()?.cmp(&b.parse::<i64>().ok()?),
                    Builtin::Float4 | Builtin::Float8 => {
                        let (a, b) = (a.parse::<f64>().ok()?, b.parse::<f64>().ok()?);
                        a.partial_cmp(&b).unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
                    }
                    Builtin::Text => a.cmp(b),
                    _ => return None,
                },
            };
            if order != Ordering::Equal {
                return Some(order);
            }
        }
        Some(self.elements.len().cmp(&other.elements.len()).then(self.lower.cmp(&other.lower)))
    }

    pub fn parse(input: &str, ty: Builtin) -> Option<Self> {
        let element = ty.array_element()?;
        let mut input = input.trim();
        if matches!(ty, Builtin::Int2Vector | Builtin::OidVector) {
            let elements = input
                .split_ascii_whitespace()
                .map(|s| normalize(s, element).map(Some))
                .collect::<Option<_>>()?;
            return Some(Self { lower: 0, elements });
        }
        let bounds = if let Some(rest) = input.strip_prefix('[') {
            let (bounds, body) = rest.split_once("]=")?;
            let (lo, hi) = bounds.split_once(':')?;
            input = body;
            Some((lo.parse::<i32>().ok()?, hi.parse::<i32>().ok()?))
        } else {
            None
        };
        let mut chars = input
            .strip_prefix('{')?
            .strip_suffix('}')?
            .trim()
            .chars()
            .peekable();
        let mut elements = Vec::new();
        while chars.peek().is_some() {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            let quoted = chars.next_if_eq(&'"').is_some();
            let mut escaped = false;
            let mut value = String::new();
            let mut end = 0;
            while let Some(&c) = chars.peek() {
                if quoted && c == '"' || !quoted && c == ',' {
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
            elements.push(
                if !quoted && !escaped && value.eq_ignore_ascii_case("NULL") {
                    None
                } else {
                    Some(normalize(&value, element)?)
                },
            );
            if let Some(next) = chars.next() {
                if next != ',' || chars.peek().is_none() {
                    return None;
                }
            }
        }
        if let Some((lo, hi)) = bounds {
            if hi < lo || i64::from(hi) - i64::from(lo) + 1 != elements.len() as i64 {
                return None;
            }
        }
        Some(Self {
            lower: bounds.map_or(1, |b| b.0),
            elements,
        })
    }
}

fn normalize(s: &str, element: Builtin) -> Option<String> {
    Some(match element {
        Builtin::Inet | Builtin::Cidr => super::Network::parse(s, element == Builtin::Cidr)?.to_string(),
        Builtin::Float4 => super::FloatText(s.trim().parse::<f32>().ok()?).to_string(),
        Builtin::Float8 => super::FloatText(s.trim().parse::<f64>().ok()?).to_string(),
        Builtin::Int2 => s.trim().parse::<i16>().ok()?.to_string(),
        Builtin::Int4 => s.trim().parse::<i32>().ok()?.to_string(),
        Builtin::Oid => s.trim().parse::<u32>().ok()?.to_string(),
        Builtin::Char if s.len() > 1 => return None,
        _ => s.to_owned(),
    })
}

impl fmt::Display for Array {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.lower != 1 && !self.elements.is_empty() {
            write!(
                f,
                "[{}:{}]=",
                self.lower,
                i64::from(self.lower) + self.elements.len() as i64 - 1
            )?;
        }
        f.write_char('{')?;
        for (index, element) in self.elements.iter().enumerate() {
            if index != 0 {
                f.write_char(',')?;
            }
            let Some(s) = element else {
                f.write_str("NULL")?;
                continue;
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
        }
        f.write_char('}')
    }
}

pub fn encode_text_array(values: impl IntoIterator<Item = String>) -> String {
    Array {
        lower: 1,
        elements: values.into_iter().map(Some).collect(),
    }
    .to_string()
}

pub fn decode_text_array(text: &str) -> Option<Vec<String>> {
    Array::parse(text, Builtin::TextArray)?
        .elements
        .into_iter()
        .collect()
}
