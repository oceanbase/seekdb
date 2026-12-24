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

use super::{Options, TableCopy, csv, options::OnError};
use super::super::{Session, Notice};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::Oid;
use std::io::{BufRead, Write};
use values::ScalarValue;

pub(super) fn read_rows(
    copy: &TableCopy,
    access: &crate::rows::Access<'_>,
    source: &mut impl BufRead,
    session: &Session,
    progress: &super::CopyActivity,
    eval: executor::expression::EvalContext<'_>,
    mut insert: impl FnMut(&[ScalarValue], &[usize]) -> error::Result<()>,
) -> error::Result<u64> {
    let resolver = access.resolver()?;
    let io = |routine: &catalog::TypeIo, datum: &[u8]| {
        session.type_io(access.owner, routine, Some(datum))
    };
    let mut line = Vec::new();
    let mut values = Vec::with_capacity(copy.fields.len());
    let mut markers = Vec::new();
    let mut count = 0;
    let mut errors = 0u64;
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
        progress.advance(line.len(), 0, 0, 0);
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
                    other => error::Error::from(executor::expression::Error::from(other)),
                }
            })?;
            line = decoded.into_bytes();
        }
        if number <= options.header {
            if options.match_header { check_header(copy, &line)?; }
            continue;
        }
        values.clear();
        markers.clear();
        let mut failed = false;
        let mut soft_error = |name: &str, raw: Option<&[u8]>| {
            failed = true;
            if options.verbose {
                let action = if options.on_error == OnError::Ignore { "skipping row" } else { "setting to null" };
                let mut notice = Notice::new("NOTICE", SqlState::SUCCESSFUL_COMPLETION, format!(
                    r#"{action} due to data type incompatibility at line {number} for column "{name}": {}"#,
                    input_description(raw)));
                notice.context = Some(format!("COPY {}", copy.table.target().name()));
                session.notices.borrow_mut().push(notice);
            }
        };
        if let Err(error) = parse(copy, resolver, &io, eval, &line, &mut values, &mut markers, &mut soft_error) {
            let mut diagnostic = error.downcast::<Diagnostic>()?;
            let location = format!("COPY {}, line {}", copy.table.target().name(), number);
            let context = diagnostic
                .context
                .take()
                .unwrap_or_else(|| format!(": \"{}\"", String::from_utf8_lossy(&line)));
            diagnostic.context = Some(format!("{location}{context}"));
            return Err(diagnostic.into());
        }
        if failed {
            errors += 1;
            if options.on_error == OnError::Ignore {
                progress.advance(0, 0, 0, 1);
                if let Some(limit) = options.reject_limit.filter(|limit| errors > *limit) {
                    let mut report = Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
                        format!("skipped more than REJECT_LIMIT ({limit}) rows due to data type incompatibility"));
                    report.context = Some(format!(r#"COPY {}, line {number}: """#, copy.table.target().name()));
                    return Err(report.into());
                }
                continue;
            }
        }
        count += 1;
        if let Err(error) = insert(&values, &markers) {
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
    if errors > 0 && !options.silent {
        let message = if options.on_error == OnError::Ignore {
            let rows = if errors == 1 { "row was" } else { "rows were" };
            format!("{errors} {rows} skipped due to data type incompatibility")
        } else {
            let rows = if errors == 1 { "row" } else { "rows" };
            format!("in {errors} {rows}, columns were set to null due to data type incompatibility")
        };
        session.function_notice(message);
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

fn input_description(raw: Option<&[u8]>) -> String {
    raw.map_or_else(|| "null input".into(), |v| format!(r#""{}""#, String::from_utf8_lossy(v)))
}

pub(super) fn check_input(field: &super::Field, value: &ScalarValue, eval: executor::expression::EvalContext<'_>) -> error::Result<()> {
    let calls = |function, args: &[ScalarValue]| {
        Ok(eval.functions.services.call(function, args).map_err(executor::expression::Error::from)?)
    };
    for check in &field.checks {
        if let Err(err) = check.verify_with_calls("", std::slice::from_ref(value), None, &calls) {
            if matches!(err.downcast_ref::<catalog::Error>(), Some(catalog::Error::DomainNull { .. }
                | catalog::Error::DomainCheckViolation { .. })) {
                return Err(crate::diagnostic::into_diagnostic(err)?.into());
            }
            return Err(err);
        }
    }
    Ok(())
}

pub(super) fn input_value(
    field: &super::Field, resolver: catalog::Resolver<'_, '_>, data: Option<Vec<u8>>,
) -> error::Result<ScalarValue> {
    let Some(data) = data else { return Ok(ScalarValue::NULL) };
    let text = String::from_utf8(data).ok().filter(|s| !s.contains('\0'))
        .ok_or_else(|| Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input encoding"))?;
    let base = field.logical.base_type();
    if base.is_named_enum() {
        let member = binding::catalog::enum_input(resolver, base, &text)?;
        return Ok(ScalarValue::named_enum(base, member).map_err(executor::expression::Error::from)?);
    }
    let ty = field.ty.display_name();
    executor::expression::postgres_input(text.clone(), field.ty, base.typmod()).map_err(|error| match error {
        executor::expression::Error::Function(report) => error::Error::from(*report),
        _ => Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
            format!(r#"invalid input syntax for type {ty}: "{text}""#)).into(),
    })
}

fn parse(
    copy: &TableCopy,
    resolver: catalog::Resolver<'_, '_>,
    io: &impl Fn(&catalog::TypeIo, &[u8]) -> error::Result<Vec<u8>>,
    eval: executor::expression::EvalContext<'_>,
    line: &[u8],
    values: &mut Vec<ScalarValue>,
    markers: &mut Vec<usize>,
    soft_error: &mut impl FnMut(&str, Option<&[u8]>),
) -> error::Result<()> {
    let mut rest = Some(line);
    if copy.fields.is_empty() && line.is_empty() {
        return Ok(());
    }
    // Extra fields are detected by tokenization. A missing field only
    // matters if conversion reaches it before an earlier input error.
    let mut decoded = Vec::with_capacity(copy.fields.len());
    for _ in &copy.fields {
        let Some(input) = rest.take() else { break };
        let (end, data) = read_field(&copy.options, input);
        decoded.push((&input[..end], data));
        rest = input.get(end + 1..);
    }
    if rest.is_some() {
        return Err(Diagnostic::error(SqlState::BAD_COPY_FILE_FORMAT,
            "extra data after last expected column").into());
    }
    let mut decoded = decoded.into_iter();
    for field in &copy.fields {
        let name = || String::from_utf8_lossy(&copy.table.target().columns()[field.slot].name);
        let (raw, mut data) = decoded.next().ok_or_else(|| Diagnostic::error(
            SqlState::BAD_COPY_FILE_FORMAT, format!(r#"missing data for column "{}""#, name())))?;
        if copy.options.default.as_deref() == Some(raw) {
            let index = values.len();
            if copy.insert.as_ref().is_none_or(|plan| plan.defaults[index].is_none()) {
                let mut report = Diagnostic::error(SqlState::BAD_COPY_FILE_FORMAT,
                    "unexpected default marker in COPY data");
                report.detail = Some(format!(r#"Column "{}" has no default value."#, name()));
                return Err(report.into());
            }
            markers.push(index);
            values.push(ScalarValue::NULL);
            continue;
        }
        if copy.options.csv {
            if data.is_none() && field.force_not_null {
                data = Some(copy.options.null.clone());
            } else if field.force_null && data.as_ref() == Some(&copy.options.null) {
                data = None;
            }
        }
        let raw = data.as_ref().map(|_| raw);
        let annotate = |mut diagnostic: Diagnostic| {
            diagnostic.context = Some(format!(", column {}: {}", name(), input_description(raw)));
            diagnostic
        };
        // V1 C input functions report hard errors through ereport. These
        // cannot be recovered through the soft-error context of ON_ERROR.
        if let (Some(routine), Some(bytes)) = (&field.io, &data) {
            match io(routine, bytes) {
                Ok(value) => values.push(ScalarValue::binary(value.into())),
                Err(error) => return Err(annotate(error.downcast::<Diagnostic>()?).into()),
            }
            continue;
        }
        let converted = input_value(field, resolver, data).and_then(|value| {
            check_input(field, &value, eval)?;
            Ok(value)
        });
        let value = match converted {
            Ok(value) => value,
            Err(error) => {
                let report = error.downcast::<Diagnostic>()?;
                let recoverable = report.state.code().starts_with("22")
                    || matches!(report.state, SqlState::NOT_NULL_VIOLATION | SqlState::CHECK_VIOLATION);
                if copy.options.on_error == OnError::Stop || !recoverable {
                    return Err(annotate(report).into());
                }
                if copy.options.on_error == OnError::SetNull {
                    if let Err(err) = check_input(field, &ScalarValue::NULL, eval) {
                        let mut report = err.downcast::<Diagnostic>()?;
                        if let Some(domain) = &report.datatype {
                            report.detail = Some(format!(
                                r#"ON_ERROR SET_NULL cannot be applied because column "{}" (domain {domain}) does not accept null values."#, name()));
                        }
                        return Err(annotate(report).into());
                    }
                }
                soft_error(&name(), raw);
                if copy.options.on_error == OnError::Ignore { return Ok(()); }
                ScalarValue::NULL
            }
        };
        values.push(value);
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
    io: impl Fn(&catalog::TypeIo, &[u8]) -> error::Result<Vec<u8>>,
) -> error::Result<()> {
    for (i, field) in fields.iter().enumerate() {
        if i != 0 { output.write_all(&[options.delimiter])?; }
        let value = &row[field.slot];
        if value.is_null() {
            output.write_all(&options.null)?;
            continue;
        }
        let text = if let Some(routine) = &field.io {
            let bytes = value.as_bytes().map_err(executor::expression::Error::from)?.ok_or_else(sql_error::invalid_row)?;
            String::from_utf8(io(routine, bytes)?).map_err(|_| sql_error::invalid_row())?
        } else if field.ty == Oid::BYTEA {
            let bytes = value.as_bytes().map_err(executor::expression::Error::from)?.ok_or_else(sql_error::invalid_row)?;
            sql_function::bytea_output(bytes, options.bytea_escape)
        } else if field.ty == Oid::BOOL {
            if value.as_i64().map_err(executor::expression::Error::from)? == Some(0) { "f".into() } else { "t".into() }
        } else if field.logical.base_type().is_named_enum() {
            value.view(field.logical.base_type()).and_then(|v| v.named_enum_label())
                .map_err(executor::expression::Error::from)?.to_owned()
        } else {
            executor::expression::postgres_text(value, field.ty)?
        };
        let force = field.force_quote || (fields.len() == 1 && text == r"\.");
        write_value(options, text.as_bytes(), force, output)?;
    }
    output.write_all(b"\n")?;
    Ok(())
}
