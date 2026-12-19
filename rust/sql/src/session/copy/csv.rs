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

use super::Options;
use sql_error::{Diagnostic, SqlState};
use std::io::{BufRead, Write};

pub(super) fn complete_record(
    options: &Options, source: &mut impl BufRead, record: &mut Vec<u8>,
) -> error::Result<()> {
    let mut pos = 0;
    let mut quoted = false;
    loop {
        while let Some(&byte) = record.get(pos) {
            pos += 1;
            if quoted && byte == options.escape && record.get(pos)
                .is_some_and(|b| *b == options.quote || *b == options.escape)
            {
                pos += 1;
            } else if byte == options.quote {
                quoted = !quoted;
            }
        }
        if !quoted { return Ok(()); }
        if source.read_until(b'\n', record)? == 0 {
            return Err(Diagnostic::error(SqlState::BAD_COPY_FILE_FORMAT, "unterminated CSV quoted field").into());
        }
    }
}

pub(super) fn field(options: &Options, input: &[u8]) -> (usize, Option<Vec<u8>>) {
    let mut quoted = false;
    let mut saw_quote = false;
    let mut pos = 0;
    let mut bytes = Vec::new();
    while let Some(&byte) = input.get(pos) {
        if !quoted && byte == options.delimiter { break; }
        if quoted && byte == options.escape && input.get(pos + 1)
            .is_some_and(|b| *b == options.quote || *b == options.escape)
        {
            pos += 1;
            bytes.push(input[pos]);
        } else if byte == options.quote {
            quoted = !quoted;
            saw_quote = true;
        } else {
            bytes.push(byte);
        }
        pos += 1;
    }
    (pos, (saw_quote || input[..pos] != options.null).then_some(bytes))
}

pub(super) fn write_field(
    options: &Options, bytes: &[u8], force: bool, output: &mut impl Write,
) -> std::io::Result<()> {
    if !force && bytes != options.null && !bytes.iter().any(|&b| {
        b == options.delimiter || b == options.quote || matches!(b, b'\r' | b'\n')
    }) {
        return output.write_all(bytes);
    }
    output.write_all(&[options.quote])?;
    for &byte in bytes {
        if byte == options.quote || byte == options.escape {
            output.write_all(&[options.escape])?;
        }
        output.write_all(&[byte])?;
    }
    output.write_all(&[options.quote])
}
