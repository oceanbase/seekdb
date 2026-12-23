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

//! PostgreSQL EUI-48 and EUI-64 address input and display.
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacError {
    Syntax,
    Octet,
    CannotShorten,
}

pub struct MacAddress<'a>(pub &'a [u8]);

impl fmt::Display for MacAddress<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, octet) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(":")?;
            }
            write!(f, "{octet:02x}")?;
        }
        Ok(())
    }
}

pub fn resize(bytes: &[u8], extended: bool) -> Result<Vec<u8>, MacError> {
    match (bytes, extended) {
        ([a, b, c, d, e, f], true) => Ok(vec![*a, *b, *c, 0xff, 0xfe, *d, *e, *f]),
        ([a, b, c, 0xff, 0xfe, d, e, f], false) => Ok(vec![*a, *b, *c, *d, *e, *f]),
        ([_, _, _, _, _, _, _, _], false) => Err(MacError::CannotShorten),
        _ if bytes.len() == (if extended { 8 } else { 6 }) => Ok(bytes.to_vec()),
        _ => Err(MacError::Syntax),
    }
}

pub fn parse(raw: &str, extended: bool) -> Result<Vec<u8>, MacError> {
    let s = raw.trim_ascii();
    if !s.is_ascii() {
        return Err(MacError::Syntax);
    }
    if !extended {
        // Separated octets have variable width. Grouped octets consume at most
        // two characters each, including a sign or hexadecimal prefix.
        return [
            (1, ':'),
            (1, '-'),
            (3, ':'),
            (3, '-'),
            (2, '.'),
            (2, '-'),
            (6, ' '),
        ]
        .into_iter()
        .find_map(|(width, sep)| parse_six(s, width, sep))
        .unwrap_or(Err(MacError::Syntax));
    }
    let mut bytes = Vec::with_capacity(8);
    let separator = s.bytes().find(|b| matches!(b, b':' | b'-' | b'.'));
    // EUI-64 accepts a consistent separator at any byte boundary.
    let mut rest = s;
    while rest.len() >= 2 {
        if bytes.len() == 8 || !rest[..2].bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(MacError::Syntax);
        }
        bytes.push(u8::from_str_radix(&rest[..2], 16).map_err(|_| MacError::Syntax)?);
        rest = &rest[2..];
        if let Some(sep) = separator {
            rest = rest.strip_prefix(char::from(sep)).unwrap_or(rest);
        }
    }
    resize(&bytes, true)
}

fn parse_six(mut rest: &str, width: usize, sep: char) -> Option<Result<Vec<u8>, MacError>> {
    let mut bytes = [0; 6];
    let mut overflow = false;
    for (i, byte) in bytes.iter_mut().enumerate() {
        if i > 0 && i % width == 0 {
            rest = rest.strip_prefix(sep)?;
        }
        rest = rest.trim_ascii_start();
        let field = if width == 1 {
            rest
        } else {
            &rest[..rest.len().min(2)]
        };
        let unsigned = field.strip_prefix(['+', '-']).unwrap_or(field);
        let digits = unsigned
            .strip_prefix("0x")
            .or_else(|| unsigned.strip_prefix("0X"))
            .unwrap_or(unsigned);
        let len = digits.bytes().take_while(u8::is_ascii_hexdigit).count();
        if len == 0 && digits == unsigned {
            return None;
        }
        rest = &rest[field.len() - digits.len() + len..];
        if len > 0 {
            let value = u8::from_str_radix(&digits[..len], 16);
            overflow |= value.is_err() || (field.starts_with('-') && value != Ok(0));
            *byte = value.unwrap_or(0);
        }
    }
    // A range error only applies if the entire input matches the format.
    rest.is_empty().then(|| {
        if overflow {
            Err(MacError::Octet)
        } else {
            Ok(bytes.to_vec())
        }
    })
}
