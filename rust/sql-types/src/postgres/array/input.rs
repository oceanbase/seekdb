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

//! PostgreSQL array input. The same visitor parses SQL literals, stored
//! values and protocol data without materializing an intermediate tree.
use super::{Array, ArrayDimension, Oid};
use std::{iter::Peekable, str::Chars};

#[derive(Debug)]
pub enum ArrayInputError {
    Malformed(&'static str),
    Bounds,
    Limit(&'static str),
    Element,
}

use ArrayInputError::{Bounds, Element, Limit, Malformed};
type Result<T> = std::result::Result<T, ArrayInputError>;
const SHAPE: ArrayInputError =
    Malformed("Multidimensional arrays must have sub-arrays with matching dimensions.");
const SIZE: ArrayInputError = Malformed("Specified array dimensions do not match array contents.");
const END: ArrayInputError = Malformed("Unexpected end of input.");
const QUOTE: ArrayInputError = Malformed("Incorrectly quoted array element.");
const DEPTH: ArrayInputError = Limit("number of array dimensions exceeds the maximum allowed (6)");
const TOO_LARGE: ArrayInputError = Limit("array size exceeds the maximum allowed (134217727)");

fn number(input: &mut &str, missing: ArrayInputError) -> Result<i32> {
    let digits = input.strip_prefix(['-', '+']).unwrap_or(input);
    let rest = digits.trim_start_matches(|c: char| c.is_ascii_digit());
    if digits.len() == rest.len() {
        return Err(missing);
    }
    let number = input[..input.len() - rest.len()]
        .parse()
        .map_err(|_| Limit("array bound is out of integer range"))?;
    *input = rest;
    Ok(number)
}

fn bounds(input: &mut &str) -> Result<Vec<ArrayDimension>> {
    let mut dims = Vec::new();
    while let Some(rest) = input.strip_prefix('[') {
        if dims.len() == Array::MAX_DIMENSIONS {
            return Err(DEPTH);
        }
        *input = rest;
        let first = number(
            input,
            Malformed(r#""[" must introduce explicitly-specified array dimensions."#),
        )?;
        let (lower, upper) = if let Some(rest) = input.strip_prefix(':') {
            *input = rest;
            (
                first,
                number(input, Malformed("Missing array dimension value."))?,
            )
        } else {
            (1, first)
        };
        *input = input
            .strip_prefix(']')
            .ok_or(Malformed(r#"Missing "]" after array dimensions."#))?
            .trim_start();
        if upper < lower {
            return Err(Bounds);
        }
        let end = upper
            .checked_add(1)
            .ok_or(Limit("array upper bound is too large: 2147483647"))?;
        let len = end.checked_sub(lower).ok_or(TOO_LARGE)?;
        dims.push(ArrayDimension { lower, len });
    }
    if !dims.is_empty() {
        *input = input
            .strip_prefix('=')
            .ok_or(Malformed(r#"Missing "=" after array dimensions."#))?
            .trim_start();
        if !input.starts_with('{') {
            return Err(Malformed(r#"Array contents must start with "{"."#));
        }
    } else if !input.starts_with('{') {
        return Err(Malformed(
            r#"Array value must start with "{" or dimension information."#,
        ));
    }
    Ok(dims)
}

impl Array {
    pub fn try_visit(
        input: &str,
        ty: Oid,
        mut accept: impl FnMut(Option<&str>) -> Option<()>,
    ) -> Result<Vec<ArrayDimension>> {
        ty.array_element().ok_or(Element)?;
        let mut input = input.trim();
        if matches!(ty, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
            let mut len = 0;
            for item in input.split_ascii_whitespace() {
                accept(Some(item)).ok_or(Element)?;
                len += 1;
            }
            return Ok(if len == 0 {
                Vec::new()
            } else {
                vec![ArrayDimension { lower: 0, len }]
            });
        }
        let declared = bounds(&mut input)?;
        let mut chars = input.chars().peekable();
        let mut lengths = [0; Array::MAX_DIMENSIONS];
        let depth = level(&mut chars, &mut lengths, &mut String::new(), &mut accept)?;
        if chars.next().is_some() {
            return Err(Malformed("Junk after closing right brace."));
        }
        let lengths = &lengths[..depth];
        if !declared.is_empty() {
            if !declared.iter().map(|d| d.len).eq(lengths.iter().copied()) {
                return Err(SIZE);
            }
            return Ok(declared);
        }
        if lengths.contains(&0) {
            return Ok(Vec::new());
        }
        Ok(lengths
            .iter()
            .map(|&len| ArrayDimension { len, lower: 1 })
            .collect())
    }
}

fn space(chars: &mut Peekable<Chars<'_>>) {
    while chars.next_if(|c| c.is_ascii_whitespace()).is_some() {}
}

// Compare each sibling's complete shape, including empty subarrays. Zero
// lengths cannot serve as sentinels for dimensions that have not been read.
fn level(
    chars: &mut Peekable<Chars<'_>>,
    lengths: &mut [i32],
    value: &mut String,
    accept: &mut impl FnMut(Option<&str>) -> Option<()>,
) -> Result<usize> {
    let (count, children) = lengths.split_first_mut().ok_or(DEPTH)?;
    chars.next_if_eq(&'{').ok_or(SHAPE)?;
    space(chars);
    *count = 0;
    if chars.next_if_eq(&'}').is_some() {
        return Ok(1);
    }
    let mut depth = 0;
    loop {
        space(chars);
        let mut shape = [0; Array::MAX_DIMENSIONS];
        let child_depth = match chars.peek().ok_or(END)? {
            ',' => return Err(Malformed(r#"Unexpected "," character."#)),
            '}' => return Err(Malformed(r#"Unexpected "}" character."#)),
            '{' => level(chars, &mut shape[..children.len()], value, accept)?,
            _ => {
                element(chars, value, accept)?;
                0
            }
        };
        if *count == 0 {
            depth = child_depth;
            children[..depth].copy_from_slice(&shape[..depth]);
        } else if depth != child_depth || children[..depth] != shape[..depth] {
            return Err(SHAPE);
        }
        *count = count.checked_add(1).ok_or(TOO_LARGE)?;
        space(chars);
        match chars.next().ok_or(END)? {
            '}' => break,
            ',' => (),
            '{' => return Err(Malformed(r#"Unexpected "{" character."#)),
            _ if child_depth == 0 => return Err(QUOTE),
            _ => return Err(Malformed("Unexpected array element.")),
        }
    }
    Ok(depth + 1)
}

fn element(
    chars: &mut Peekable<Chars<'_>>,
    value: &mut String,
    accept: &mut impl FnMut(Option<&str>) -> Option<()>,
) -> Result<()> {
    let quoted = chars.next_if_eq(&'"').is_some();
    let mut escaped = false;
    let mut end = 0;
    value.clear();
    loop {
        let c = *chars.peek().ok_or(END)?;
        if !quoted && matches!(c, ',' | '}') {
            break;
        }
        chars.next();
        match c {
            '\\' => {
                escaped = true;
                value.push(chars.next().ok_or(END)?);
            }
            '"' if quoted => break,
            '"' => return Err(QUOTE),
            '{' if !quoted => return Err(Malformed(r#"Unexpected "{" character."#)),
            _ => {
                value.push(c);
                if !quoted && c.is_ascii_whitespace() {
                    continue;
                }
            }
        }
        end = value.len();
    }
    value.truncate(end);
    let null = !quoted && !escaped && value.eq_ignore_ascii_case("NULL");
    accept((!null).then_some(value.as_str())).ok_or(Element)
}
