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

use super::{Options, TableCopy, csv};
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
    let options = &copy.options;
    let mut number = 0u64;
    loop {
        line.clear();
        if source.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if options.csv {
            csv::complete_record(options, source, &mut line)?;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        number += 1;
        if !options.csv {
            if line == br"\." { break; }
            let mut at = 0;
            while at < line.len() {
                if line[at] == b'\\' {
                    if line.get(at + 1) == Some(&b'.') {
                        let mut report = Diagnostic::error(SqlState::BAD_COPY_FILE_FORMAT,
                            "end-of-copy marker is not alone on its line");
                        report.context = Some(format!("COPY {}, line {number}", copy.table.target().name()));
                        return Err(report.into());
                    }
                    at += 1;
                }
                at += 1;
            }
        }
        if options.encoding != sql_types::postgres::Encoding::Utf8 {
            let decoded = sql_function::conversion::decode_bytes(options.encoding, &line).map_err(|error| {
                match error {
                    sql_function::FunctionError::Function(mut report) => {
                        report.context = Some(format!("COPY {}, line {number}", copy.table.target().name()));
                        error::Error::from(*report)
                    }
                    other => error::Error::from(scalar::Error::from(other)),
                }
            })?;
            line = decoded.into_bytes();
        }
        if number <= options.header {
            if options.match_header { check_header(copy, &line)?; }
            continue;
        }
        count += 1;
        values.clear();
        if let Err(error) = parse(copy, resolver, &line, &mut values) {
            let mut diagnostic = error.downcast::<Diagnostic>()?;
            let location = format!("COPY {}, line {}", copy.table.target().name(), number);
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

fn read_field(options: &Options, input: &[u8]) -> (usize, Option<Vec<u8>>) {
    if options.csv { return csv::field(options, input); }
    let mut end = 0;
    while end < input.len() && input[end] != options.delimiter {
        if input[end] == b'\\' && end + 1 < input.len() { end += 1; }
        end += 1;
    }
    let raw = &input[..end];
    (end, (raw != options.null).then(|| unescape(raw)))
}

fn check_header(copy: &TableCopy, line: &[u8]) -> error::Result<()> {
    let table = copy.table.target();
    let failure = |message: String| {
        let mut error = Diagnostic::error(SqlState::BAD_COPY_FILE_FORMAT, message);
        error.context = Some(format!(r#"COPY {}, line 1: "{}""#, table.name(), String::from_utf8_lossy(line)));
        error::Error::from(error)
    };
    let mut names = Vec::new();
    let mut rest = Some(line);
    while let Some(input) = rest {
        let (end, name) = read_field(&copy.options, input);
        names.push(name);
        rest = input.get(end + 1..);
    }
    if names.len() != copy.fields.len() {
        return Err(failure(format!("wrong number of fields in header line: got {}, expected {}",
            names.len(), copy.fields.len())));
    }
    for (index, (name, field)) in names.iter().zip(&copy.fields).enumerate() {
        let expected = &table.columns()[field.slot].name;
        if name.as_ref() != Some(expected) {
            let got = match name {
                Some(bytes) => format!(r#""{}""#, String::from_utf8_lossy(bytes)),
                None => format!(r#"null value ("{}")"#, String::from_utf8_lossy(&copy.options.null)),
            };
            return Err(failure(format!(r#"column name mismatch in header line field {}: got {}, expected "{}""#,
                index + 1, got, String::from_utf8_lossy(expected))));
        }
    }
    Ok(())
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
        let (end, mut data) = read_field(&copy.options, input);
        if copy.options.csv {
            if data.is_none() && field.force_not_null {
                data = Some(copy.options.null.clone());
            } else if field.force_null && data.as_ref() == Some(&copy.options.null) {
                data = None;
            }
        }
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

fn write_value(options: &Options, text: &[u8], force: bool, output: &mut impl Write) -> std::io::Result<()> {
    if options.csv { return csv::write_field(options, text, force, output); }
    for &byte in text {
        let escaped: &[u8] = match byte {
            b'\n' => br"\n",
            b'\t' => br"\t",
            b'\r' => br"\r",
            b'\\' => br"\\",
            8 => br"\b",
            12 => br"\f",
            11 => br"\v",
            other => {
                if other == options.delimiter { output.write_all(b"\\")?; }
                std::slice::from_ref(&byte)
            }
        };
        output.write_all(escaped)?;
    }
    Ok(())
}

pub(super) fn write_header<'a>(
    options: &Options, names: impl Iterator<Item = &'a [u8]>, output: &mut impl Write,
) -> std::io::Result<()> {
    for (i, name) in names.enumerate() {
        if i != 0 { output.write_all(&[options.delimiter])?; }
        write_value(options, name, false, output)?;
    }
    output.write_all(b"\n")
}

pub(super) fn write_row(
    fields: &[super::Field], options: &Options, row: &[ScalarValue], output: &mut impl Write,
) -> error::Result<()> {
    for (i, field) in fields.iter().enumerate() {
        if i != 0 { output.write_all(&[options.delimiter])?; }
        let value = &row[field.slot];
        if value.is_null() {
            output.write_all(&options.null)?;
            continue;
        }
        let text = if field.ty == Oid::BOOL {
            if value.as_i64().map_err(scalar::Error::from)? == Some(0) { "f".into() } else { "t".into() }
        } else if field.logical.is_named_enum() {
            value.view(&field.logical).and_then(|v| v.named_enum_label())
                .map_err(scalar::Error::from)?.to_owned()
        } else {
            scalar::postgres_text(value, field.ty)?
        };
        let force = field.force_quote || (fields.len() == 1 && text == r"\.");
        write_value(options, text.as_bytes(), force, output)?;
    }
    output.write_all(b"\n")?;
    Ok(())
}
