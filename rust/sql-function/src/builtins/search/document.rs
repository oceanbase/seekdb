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

//! Read original JSON tokens in document order, retaining duplicate names
//! and number spellings. JSONB is already in canonical order at this point.
use super::{failure, Diagnostic, Error, SqlState};
use json::postgres::{array_elements, object_entries, quoted, ObjectOutput};

#[derive(Clone, Copy)]
pub(super) struct Flags(u8);

impl Flags {
    pub const STRINGS: Self = Self(1);
    const NUMBER: u8 = 2;
    const BOOLEAN: u8 = 4;
    const KEY: u8 = 8;

    pub fn parse(input: &str) -> Result<Self, Error> {
        let invalid = |message: String| {
            let mut d = Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, message);
            d.hint = Some(
                r#"Possible values are: "string", "numeric", "boolean", "key", and "all"."#.into(),
            );
            Error::Function(Box::new(d))
        };
        let values = match input.trim().as_bytes().first() {
            Some(b'{') => {
                return Err(failure(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "wrong flag type, only arrays and scalars are allowed",
                ))
            }
            Some(b'[') => array_elements(input).map_err(|_| Error::InvalidText)?,
            _ => vec![input],
        };
        let mut bits = 0;
        for token in values {
            let name: String = serde_json::from_str(token)
                .map_err(|_| invalid("flag array element is not a string".into()))?;
            bits |= match name.to_ascii_lowercase().as_str() {
                "all" => 15,
                "numeric" => Self::NUMBER,
                "boolean" => Self::BOOLEAN,
                "string" => Self::STRINGS.0,
                "key" => Self::KEY,
                _ => return Err(invalid(format!(r#"wrong flag in flag array: "{name}""#))),
            };
        }
        Ok(Self(bits))
    }
}

pub(super) fn visit(raw: &str, flags: Flags, visit: &mut impl FnMut(&str)) -> Result<(), Error> {
    walk(
        raw,
        0,
        &mut |kind, token, _| {
            if flags.0 & kind != 0 {
                visit(token);
            }
            Ok(())
        },
        &mut String::new(),
        false,
    )
}

pub(super) fn transform(raw: &str, replace: &impl Fn(&str) -> String) -> Result<String, Error> {
    let mut out = String::new();
    walk(
        raw,
        0,
        &mut |kind, token, out| {
            if kind == Flags::STRINGS.0 {
                quoted(&replace(token), out).map_err(|_| Error::InvalidText)?;
            } else if kind == Flags::KEY {
                quoted(token, out).map_err(|_| Error::InvalidText)?;
            } else {
                out.push_str(token);
            }
            Ok(())
        },
        &mut out,
        true,
    )?;
    Ok(out)
}

fn walk(
    raw: &str,
    depth: usize,
    scalar: &mut impl FnMut(u8, &str, &mut String) -> Result<(), Error>,
    out: &mut String,
    emit: bool,
) -> Result<(), Error> {
    if depth > 128 {
        return Err(failure(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "stack depth limit exceeded",
        ));
    }
    let raw = raw.trim();
    match raw.as_bytes().first() {
        Some(b'{') => {
            if emit {
                out.push('{');
            }
            let fields =
                object_entries(raw, ObjectOutput::Jsonb).map_err(|_| Error::InvalidText)?;
            for (i, (name, value)) in fields.into_iter().enumerate() {
                if emit && i > 0 {
                    out.push(',');
                }
                scalar(Flags::KEY, &name, out)?;
                if emit {
                    out.push(':');
                }
                walk(
                    &value.ok_or(Error::InvalidText)?,
                    depth + 1,
                    scalar,
                    out,
                    emit,
                )?;
            }
            if emit {
                out.push('}');
            }
        }
        Some(b'[') => {
            if emit {
                out.push('[');
            }
            for (i, item) in array_elements(raw)
                .map_err(|_| Error::InvalidText)?
                .into_iter()
                .enumerate()
            {
                if emit && i > 0 {
                    out.push(',');
                }
                walk(item, depth + 1, scalar, out, emit)?;
            }
            if emit {
                out.push(']');
            }
        }
        Some(b'"') => {
            let s: String = serde_json::from_str(raw).map_err(|_| Error::InvalidText)?;
            scalar(Flags::STRINGS.0, &s, out)?;
        }
        Some(b'n') => scalar(0, raw, out)?,
        Some(b't' | b'f') => scalar(Flags::BOOLEAN, raw, out)?,
        Some(_) => scalar(Flags::NUMBER, raw, out)?,
        None => return Err(Error::InvalidText),
    }
    Ok(())
}
