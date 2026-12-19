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

//! JSON can keep unpaired UTF-16 code units as source text. Converting
//! strings to database text must also validate pairs and reject U+0000.
use super::Error;

#[derive(Debug, Clone, Copy)]
pub enum EscapeError {
    HexDigits,
    HighSurrogate,
    LowSurrogate,
    Null,
}

pub(super) fn check(input: &str, decode: bool) -> Result<(), Error> {
    if !input.as_bytes().contains(&b'\\') {
        return Ok(());
    }
    let mut chars = input.char_indices();
    let mut in_string = false;
    let mut high = false;
    let invalid = |kind, end| Error::Escape { kind, end };
    while let Some((index, ch)) = chars.next() {
        if high && ch != '\\' {
            return Err(invalid(EscapeError::LowSurrogate, index + ch.len_utf8()));
        }
        match ch {
            '"' => in_string = !in_string,
            '\\' if in_string => {
                let Some((pos, escaped)) = chars.next() else {
                    return Err(Error::Syntax);
                };
                if escaped != 'u' {
                    if high {
                        return Err(invalid(EscapeError::LowSurrogate, pos + escaped.len_utf8()));
                    }
                    continue;
                }
                let mut unit = 0;
                for _ in 0..4 {
                    let Some((pos, c)) = chars.next() else {
                        return Err(invalid(EscapeError::HexDigits, input.len()));
                    };
                    let digit = c
                        .to_digit(16)
                        .ok_or_else(|| invalid(EscapeError::HexDigits, pos + c.len_utf8()))?;
                    unit = unit * 16 + digit;
                }
                if decode {
                    let end = pos + 5;
                    match unit {
                        0xd800..=0xdbff if high => {
                            return Err(invalid(EscapeError::HighSurrogate, end));
                        }
                        0xd800..=0xdbff => high = true,
                        0xdc00..=0xdfff if high => high = false,
                        0xdc00..=0xdfff => return Err(invalid(EscapeError::LowSurrogate, end)),
                        _ if high => return Err(invalid(EscapeError::LowSurrogate, end)),
                        0 => return Err(invalid(EscapeError::Null, end)),
                        _ => (),
                    }
                }
            }
            _ => (),
        }
    }
    Ok(())
}
