// Copyright (c) 2025 OceanBase.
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

use super::CopyRequest;
use sql_error::{Diagnostic, SqlState};
use std::io::{BufRead, Write};

/// A newline ends the record only outside a quoted field. Doubled quotes
/// inside a field toggle twice and leave the quoting state unchanged.
pub(super) fn complete_record(
    source: &mut impl BufRead,
    record: &mut Vec<u8>,
) -> error::Result<()> {
    let mut start = 0;
    let mut quoted = false;
    loop {
        for &byte in &record[start..] {
            if byte == b'"' {
                quoted = !quoted;
            }
        }
        if !quoted {
            return Ok(());
        }
        start = record.len();
        if source.read_until(b'\n', record)? == 0 {
            return Err(Diagnostic::error(
                SqlState::BAD_COPY_FILE_FORMAT,
                "unterminated CSV quoted field",
            )
            .into());
        }
    }
}

/// Return the input width and decoded field. Only an unquoted empty field is NULL.
pub(super) fn field(input: &[u8]) -> (usize, Option<Vec<u8>>) {
    let mut quoted = false;
    let mut pos = 0;
    let mut bytes = Vec::new();
    while let Some(&byte) = input.get(pos) {
        match byte {
            b',' if !quoted => break,
            b'"' if quoted && input.get(pos + 1) == Some(&b'"') => {
                pos += 1;
                bytes.push(b'"');
            }
            b'"' => quoted = !quoted,
            _ => bytes.push(byte),
        }
        pos += 1;
    }
    (pos, (pos != 0).then_some(bytes))
}

pub(super) fn write_header(copy: &CopyRequest, output: &mut impl Write) -> std::io::Result<()> {
    for (i, field) in copy.fields.iter().enumerate() {
        if i != 0 {
            output.write_all(b",")?;
        }
        write_field(&copy.table.target().columns()[field.slot].name, output)?;
    }
    output.write_all(b"\n")
}

pub(super) fn write_field(bytes: &[u8], output: &mut impl Write) -> std::io::Result<()> {
    if !bytes.is_empty()
        && bytes != br"\."
        && !bytes
            .iter()
            .any(|b| matches!(b, b',' | b'"' | b'\r' | b'\n'))
    {
        return output.write_all(bytes);
    }
    output.write_all(b"\"")?;
    for part in bytes.split_inclusive(|&b| b == b'"') {
        output.write_all(part)?;
        if part.ends_with(b"\"") {
            output.write_all(b"\"")?;
        }
    }
    output.write_all(b"\"")
}
