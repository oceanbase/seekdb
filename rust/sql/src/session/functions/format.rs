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

use super::quote_value;
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::{
    identifier,
    integer::{self, IntegerError},
};
use std::{borrow::Cow, iter::Peekable, str::Chars};

fn invalid(message: impl Into<String>) -> Diagnostic {
    Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, message.into())
}

fn bad_specifier(kind: Option<char>) -> Diagnostic {
    let mut error = invalid(match kind {
        Some(c) => format!("unrecognized format() type specifier \"{c}\""),
        None => "unterminated format() type specifier".to_owned(),
    });
    error.hint = Some("For a single \"%\" use \"%%\".".into());
    error
}

fn overflow() -> Diagnostic {
    Diagnostic::error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "number is out of range")
}

fn number(chars: &mut Peekable<Chars<'_>>) -> Result<Option<i32>, Diagnostic> {
    let mut value = None;
    while let Some(c) = chars.next_if(char::is_ascii_digit) {
        let n = value.unwrap_or(0i32);
        value = Some(
            n.checked_mul(10)
                .and_then(|n| n.checked_add(c as i32 - '0' as i32))
                .ok_or_else(overflow)?,
        );
    }
    if chars.peek().is_none() {
        return Err(bad_specifier(None));
    }
    Ok(value)
}

fn position(n: i32) -> Result<usize, Diagnostic> {
    if n == 0 {
        Err(invalid(
            "format specifies argument 0, but arguments are numbered from 1",
        ))
    } else {
        Ok(n as usize - 1)
    }
}

fn width_arg(value: Option<&str>) -> Result<i32, Diagnostic> {
    let Some(raw) = value else { return Ok(0) };
    integer::signed(raw)
        .and_then(|n| i32::try_from(n).map_err(|_| IntegerError::Range))
        .map_err(|reason| match reason {
            IntegerError::Syntax => Diagnostic::error(
                SqlState::INVALID_TEXT_REPRESENTATION,
                format!("invalid input syntax for type integer: \"{raw}\""),
            ),
            IntegerError::Range => Diagnostic::error(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                format!("value \"{raw}\" is out of range for type integer"),
            ),
        })
}

enum Width {
    Fixed(i32),
    Argument(Option<usize>),
}

struct Field {
    position: Option<usize>,
    left: bool,
    width: Width,
    kind: char,
}

impl Field {
    fn parse(chars: &mut Peekable<Chars<'_>>) -> Result<Self, Diagnostic> {
        let mut index = None;
        let mut left = false;
        let mut fixed = number(chars)?;
        if let Some(n) = fixed {
            if chars.next_if_eq(&'$').is_some() {
                index = Some(position(n)?);
                fixed = None;
            }
        }
        let width = if let Some(n) = fixed {
            Width::Fixed(n)
        } else {
            while chars.next_if_eq(&'-').is_some() {
                left = true;
            }
            if chars.next_if_eq(&'*').is_some() {
                let n = number(chars)?;
                if n.is_some() && chars.next_if_eq(&'$').is_none() {
                    return Err(invalid("width argument position must be ended by \"$\""));
                }
                Width::Argument(n.map(position).transpose()?)
            } else {
                Width::Fixed(number(chars)?.unwrap_or(0))
            }
        };
        let kind = match chars.next() {
            Some(c @ ('s' | 'I' | 'L')) => c,
            other => return Err(bad_specifier(other)),
        };
        Ok(Self {
            position: index,
            left,
            width,
            kind,
        })
    }

    fn append<'a>(
        &self,
        out: &mut String,
        mut argument: impl FnMut(Option<usize>) -> Result<Option<&'a str>, Diagnostic>,
    ) -> error::Result<()> {
        let width = match self.width {
            Width::Fixed(n) => n,
            Width::Argument(index) => width_arg(argument(index)?)?,
        };
        let value = argument(self.position)?;
        let rendered = match (self.kind, value) {
            ('I', None) => {
                return Err(Diagnostic::error(
                    SqlState::NULL_VALUE_NOT_ALLOWED,
                    "null values cannot be formatted as an SQL identifier",
                )
                .into())
            }
            ('I', Some(s)) => Cow::Owned(identifier::quote(s.to_owned())),
            ('L', Some(s)) => Cow::Owned(quote_value(s)),
            ('L', None) => Cow::Borrowed("NULL"),
            _ => Cow::Borrowed(value.unwrap_or_default()),
        };
        let left = self.left || width < 0;
        let width = width.checked_abs().ok_or_else(overflow)? as usize;
        let pad = if width == 0 {
            0
        } else {
            width.saturating_sub(rendered.chars().count())
        };
        let size = rendered.len() + pad;
        let limit = || Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED, "string is too long");
        if size + out.len() >= 1 << 30 {
            return Err(limit().into());
        }
        out.try_reserve(size).map_err(|_| limit())?;
        if !left {
            out.extend(std::iter::repeat_n(' ', pad));
        }
        out.push_str(&rendered);
        if left {
            out.extend(std::iter::repeat_n(' ', pad));
        }
        Ok(())
    }
}

pub(super) fn format_sql(pattern: &str, args: &[Option<&str>]) -> error::Result<String> {
    let mut chars = pattern.chars().peekable();
    let mut out = String::new();
    let mut next = 0;
    while let Some(c) = chars.next() {
        if c != '%' || chars.next_if_eq(&'%').is_some() {
            out.push(c);
            continue;
        }
        // Positional width and value references both advance the same argument cursor.
        Field::parse(&mut chars)?.append(&mut out, |pos| {
            let index = pos.unwrap_or(next);
            next = index + 1;
            args.get(index)
                .copied()
                .ok_or_else(|| invalid("too few arguments for format()"))
        })?;
    }
    Ok(out)
}
