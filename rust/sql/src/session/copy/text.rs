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

use super::{TableCopy, csv};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::Oid;
use std::io::{BufRead, Write};
use values::ScalarValue;

pub(super) fn read_rows(
    copy: &TableCopy,
    resolver: catalog::Resolver<'_, '_>,
    source: &mut impl BufRead,
    mut insert: impl FnMut(&[ScalarValue]) -> error::Result<()>,
) -> error::Result<u64> {
    let mut line = Vec::new();
    let mut values = Vec::with_capacity(copy.fields.len());
    let mut count = 0;
    let mut header = copy.header;
    loop {
        line.clear();
        if source.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if copy.csv {
            csv::complete_record(source, &mut line)?;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line == br"\." {
            break;
        }
        if copy.encoding != sql_types::postgres::Encoding::Utf8 {
            let decoded = sql_function::conversion::decode_bytes(copy.encoding, &line).map_err(|error| {
                match error {
                    sql_function::FunctionError::Function(mut report) => {
                        let number = count + 1 + u64::from(copy.header && !header);
                        report.context = Some(format!("COPY {}, line {number}", copy.table.target().name()));
                        error::Error::from(*report)
                    }
                    other => error::Error::from(scalar::Error::from(other)),
                }
            })?;
            line = decoded.into_bytes();
        }
        if std::mem::take(&mut header) { continue; }
        count += 1;
        values.clear();
        if let Err(error) = parse(copy, resolver, &line, &mut values) {
            let mut diagnostic = error.downcast::<Diagnostic>()?;
            let location = format!("COPY {}, line {}", copy.table.target().name(), count + u64::from(copy.header));
            let context = diagnostic
                .context
                .take()
                .unwrap_or_else(|| format!(": \"{}\"", String::from_utf8_lossy(&line)));
            diagnostic.context = Some(format!("{location}{context}"));
            return Err(diagnostic.into());
        }
        if let Err(error) = insert(&values) {
            // Preserve non-SQL failures for transaction retry and recovery.
            let mut diagnostic = error.downcast::<Diagnostic>()?;
            let number = count + u64::from(copy.header);
            let text = String::from_utf8_lossy(&line);
            let end = text.floor_char_boundary(100);
            let suffix = if end < text.len() { "..." } else { "" };
            let location = format!(r#"COPY {}, line {number}: "{}{suffix}""#, copy.table.target().name(), &text[..end]);
            diagnostic.context = Some(match diagnostic.context {
                Some(inner) => format!("{inner}\n{location}"),
                None => location,
            });
            return Err(diagnostic.into());
        }
    }
    Ok(count)
}

fn parse(
    copy: &TableCopy,
    resolver: catalog::Resolver<'_, '_>,
    line: &[u8],
    values: &mut Vec<ScalarValue>,
) -> error::Result<()> {
    let mut rest = Some(line);
    if copy.fields.is_empty() && line.is_empty() {
        return Ok(());
    }
    for field in &copy.fields {
        let name = || String::from_utf8_lossy(&copy.table.target().columns()[field.slot].name);
        let input = rest.take().ok_or_else(|| {
            Diagnostic::error(
                SqlState::BAD_COPY_FILE_FORMAT,
                format!("missing data for column \"{}\"", name()),
            )
        })?;
        let (end, data) = if copy.csv {
            csv::field(input)
        } else {
            let mut end = 0;
            while end < input.len() && input[end] != b'\t' {
                if input[end] == b'\\' && end + 1 < input.len() {
                    end += 1;
                }
                end += 1;
            }
            let raw = &input[..end];
            (end, (raw != br"\N").then(|| unescape(raw)))
        };
        rest = input.get(end + 1..);
        let raw = &input[..end];
        if let Some(data) = data {
            let text = String::from_utf8(data)
                .ok()
                .filter(|s| !s.contains('\0'))
                .ok_or_else(|| {
                    Diagnostic::error(
                        SqlState::INVALID_TEXT_REPRESENTATION,
                        "invalid input encoding",
                    )
                })?;
            let ty = field.ty.display_name();
            let annotate = |mut diagnostic: Diagnostic| {
                diagnostic.context = Some(format!(
                    ", column {}: \"{}\"",
                    name(),
                    String::from_utf8_lossy(raw)
                ));
                diagnostic
            };
            if field.logical.is_named_enum() {
                let member = match binding::catalog::enum_input(resolver, &field.logical, &text) {
                    Ok(member) => member,
                    Err(error) => return Err(annotate(error.downcast::<Diagnostic>()?).into()),
                };
                values.push(ScalarValue::named_enum(&field.logical, member).map_err(scalar::Error::from)?);
                continue;
            }
            let value = scalar::postgres_input(text, field.ty, field.logical.typmod()).map_err(|error| {
                annotate(match error {
                    scalar::Error::Function(report) => *report,
                    _ => Diagnostic::error(
                        SqlState::INVALID_TEXT_REPRESENTATION,
                        format!("invalid input syntax for type {ty}: \"{}\"", String::from_utf8_lossy(raw)),
                    ),
                })
            })?;
            values.push(value);
        } else {
            values.push(ScalarValue::NULL);
        }
    }
    if rest.is_some() {
        return Err(Diagnostic::error(
            SqlState::BAD_COPY_FILE_FORMAT,
            "extra data after last expected column",
        ).into());
    }
    Ok(())
}

fn unescape(raw: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(raw.len());
    let mut bytes = raw.iter().copied().peekable();
    while let Some(c) = bytes.next() {
        if c != b'\\' {
            result.push(c);
            continue;
        }
        let Some(code) = bytes.next() else { break };
        result.push(match code {
            b'b' => 8,
            b'f' => 12,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 11,
            b'0'..=b'7' | b'x' => {
                let hex = code == b'x';
                let radix = if hex { 16 } else { 8 };
                let mut n = if hex { 0 } else { code - b'0' };
                if hex && !bytes.peek().is_some_and(u8::is_ascii_hexdigit) {
                    result.push(code);
                    continue;
                }
                for _ in 0..2 {
                    let Some(digit) = bytes.peek().and_then(|&v| char::from(v).to_digit(radix))
                    else {
                        break;
                    };
                    bytes.next();
                    n = n.wrapping_mul(radix as u8).wrapping_add(digit as u8);
                }
                n
            }
            other => other,
        });
    }
    result
}

pub(super) fn write_row(fields: &[super::Field], csv: bool, row: &[ScalarValue], output: &mut impl Write) -> error::Result<()> {
    for (i, field) in fields.iter().enumerate() {
        if i != 0 {
            output.write_all(if csv { b"," } else { b"\t" })?;
        }
        match &row[field.slot] {
            v if v.is_null() && csv => {}
            v if v.is_null() => output.write_all(br"\N")?,
            v if field.ty == Oid::BOOL => {
                let text = if v.as_i64().map_err(scalar::Error::from)? == Some(0) { b"f" } else { b"t" };
                if csv {
                    csv::write_field(text, field.force_quote, output)?;
                } else {
                    output.write_all(text)?;
                }
            }
            value => {
                let text = if field.logical.is_named_enum() {
                    value.view(&field.logical).and_then(|v| v.named_enum_label())
                        .map_err(scalar::Error::from)?.to_owned()
                } else {
                    scalar::postgres_text(value, field.ty)?
                };
                if csv {
                    csv::write_field(text.as_bytes(), field.force_quote, output)?;
                    continue;
                }
                for byte in text.bytes() {
                    output.write_all(match byte {
                        b'\n' => br"\n",
                        b'\t' => br"\t",
                        b'\r' => br"\r",
                        b'\\' => br"\\",
                        8 => br"\b",
                        12 => br"\f",
                        11 => br"\v",
                        _ => std::slice::from_ref(&byte),
                    })?;
                }
            }
        }
    }
    output.write_all(b"\n")?;
    Ok(())
}
