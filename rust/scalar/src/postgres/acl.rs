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

//! Text input and canonical output for PostgreSQL access control entries.
use super::Error;
use sql_error::{Diagnostic, SqlState};

fn invalid(message: &str) -> Error {
    Error::Function(Box::new(Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, message)))
}

fn name(input: &mut &str) -> Result<String, Error> {
    let mut text = String::new();
    let mut quoted = false;
    *input = input.trim_start();
    while let Some(c) = input.chars().next() {
        if c == '"' {
            *input = &input[1..];
            if quoted && input.starts_with('"') {
                text.push('"');
                *input = &input[1..];
            } else {
                quoted = !quoted;
            }
        } else if quoted || !c.is_ascii() || c.is_ascii_alphanumeric() || c == '_' {
            text.push(c);
            *input = &input[c.len_utf8()..];
        } else {
            break;
        }
        if text.len() > 63 {
            return Err(invalid("identifier too long"));
        }
    }
    if quoted {
        return Err(invalid("unterminated quoted identifier"));
    }
    *input = input.trim_start();
    if text.bytes().any(|b| !b.is_ascii_alphanumeric() && b != b'_') {
        Ok(format!("\"{}\"", text.replace('"', "\"\"")))
    } else {
        Ok(text)
    }
}

pub(super) fn parse(mut input: &str) -> Result<String, Error> {
    const RIGHTS: &str = "arwdDxtXUCTcsAm";
    let mut grantee = name(&mut input)?;
    if !input.starts_with('=') && matches!(grantee.as_str(), "group" | "user") {
        grantee = name(&mut input)?;
        if grantee.is_empty() {
            return Err(invalid("missing name"));
        }
    }
    input = input.strip_prefix('=').ok_or_else(|| invalid("missing \"=\" sign"))?;
    let mut rights = [false; RIGHTS.len()];
    let mut grant = rights;
    let mut previous: Option<usize> = None;
    while let Some(&c) = input.as_bytes().first() {
        if c == b'*' {
            if let Some(slot) = previous {
                grant[slot] = true;
            }
        } else if let Some(slot) = RIGHTS.as_bytes().iter().position(|&v| v == c) {
            rights[slot] = true;
            previous = Some(slot);
        } else if c.is_ascii_alphabetic() {
            return Err(invalid(&format!(r#"invalid mode character: must be one of "{RIGHTS}""#)));
        } else {
            break;
        }
        input = &input[1..];
    }
    let grantor = if let Some(rest) = input.strip_prefix('/') {
        input = rest;
        let role = name(&mut input)?;
        if role.is_empty() {
            return Err(invalid(r#"a name must follow the "/" sign"#));
        }
        role
    } else {
        "root".into()
    };
    if !input.trim().is_empty() {
        return Err(invalid("extra garbage at the end of the ACL specification"));
    }
    let mut output = grantee;
    output.push('=');
    for (slot, c) in RIGHTS.chars().enumerate() {
        if rights[slot] {
            output.push(c);
            if grant[slot] {
                output.push('*');
            }
        }
    }
    output.push('/');
    output.push_str(&grantor);
    Ok(output)
}
