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

pub(crate) fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

pub(crate) fn identifier(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | 0x80..=0xff)
}

pub(crate) fn reserved(word: &str, postgres: bool) -> bool {
    if postgres && word.eq_ignore_ascii_case("key") {
        return false;
    }
    // These type names are ordinary identifiers in PostgreSQL.
    if !postgres && ["int2", "int4", "int8", "float4", "float8"]
        .iter().any(|keyword| word.eq_ignore_ascii_case(keyword))
    {
        return true;
    }
    [
        "select",
        "distinct",
        "distinctrow",
        "all",
        "as",
        "from",
        "to",
        "where",
        "group",
        "by",
        "having",
        "order",
        "limit",
        "asc",
        "desc",
        "join",
        "natural",
        "straight_join",
        "inner",
        "left",
        "right",
        "outer",
        "cross",
        "on",
        "using",
        "force",
        "ignore",
        "use",
        "index",
        "or",
        "xor",
        "and",
        "not",
        "between",
        "in",
        "interval",
        "like",
        "regexp",
        "rlike",
        "is",
        "null",
        "true",
        "false",
        "exists",
        "div",
        "mod",
        "union",
        "insert",
        "replace",
        "update",
        "delete",
        "set",
        "into",
        "values",
        "default",
        "create",
        "drop",
        "table",
        "database",
        "schema",
        "primary",
        "key",
        "unique",
        "constraint",
        "foreign",
        "references",
        "case",
        "when",
        "then",
        "else",
        "for",
        "lock",
        "convert",
        "partition",
        "range",
        "with",
        "check",
        "accessible", "add", "alter", "analyze", "asensitive", "before",
        "bigint", "binary", "blob", "both", "call", "cascade",
        "change", "char", "character", "collate", "column", "condition",
        "continue", "current_date", "current_time", "current_timestamp", "current_user", "cursor",
        "databases", "day_hour", "day_microsecond", "day_minute", "day_second", "decimal",
        "declare", "describe", "deterministic", "double", "dual", "each",
        "elseif", "enclosed", "escaped", "exit", "explain", "fetch",
        "float", "fulltext", "generated", "get",
        "grant", "high_priority", "hour_microsecond", "hour_minute", "hour_second", "if",
        "infile", "inout", "insensitive", "int", "int1", "int3",
        "integer", "io_after_gtids", "io_before_gtids",
        "iterate", "keys", "kill", "leading", "leave", "linear",
        "lines", "load", "localtime", "localtimestamp", "long", "longblob",
        "longtext", "loop", "low_priority", "master_bind", "master_ssl_verify_server_cert", "match",
        "maxvalue", "mediumblob", "mediumint", "mediumtext", "middleint", "minute_microsecond",
        "minute_second", "modifies", "no_write_to_binlog", "numeric", "optimize", "option",
        "optionally", "out", "outfile", "precision", "procedure", "purge",
        "read", "read_write", "reads", "real", "release", "rename",
        "repeat", "require", "resignal", "restrict", "return", "revoke",
        "schemas", "second_microsecond", "sensitive", "separator", "show", "signal",
        "skip", "smallint", "spatial", "specific", "sql", "sql_big_result",
        "sql_calc_found_rows", "sql_small_result", "sqlexception", "sqlstate", "sqlwarning", "ssl",
        "starting", "stored", "terminated", "tinyblob", "tinyint", "tinytext",
        "trailing", "trigger", "undo", "unlock", "unsigned", "usage",
        "utc_date", "utc_time", "utc_timestamp", "varbinary", "varchar", "varcharacter",
        "varying", "virtual", "while", "write", "year_month", "zerofill",
    ]
    .iter()
    .any(|keyword| word.eq_ignore_ascii_case(keyword))
}

/// PostgreSQL display names must round-trip through unquoted identifier
/// matching. SQL value functions and special function syntax need quoting too.
pub fn postgres_identifier_requires_quotes(input: &[u8]) -> bool {
    !input.first().is_some_and(|byte| byte.is_ascii_lowercase() || *byte == b'_')
        || !input.iter().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
        || std::str::from_utf8(input).is_ok_and(|word| {
            reserved(word, true) || matches!(word, "current_schema" | "substring" | "trim" | "position")
        })
}

pub fn identifier_requires_quotes(input: &[u8]) -> bool {
    const SHOW_CREATE_KEYWORDS: &[&[u8]] = &[
        b"binlog",
        b"cache",
        b"checksum",
        b"commit",
        b"do",
        b"errors",
        b"flush",
        b"function",
        b"logs",
        b"master",
        b"privileges",
        b"query",
        b"reset",
        b"slave",
        b"start",
        b"stop",
        b"tables",
        b"truncate",
        b"view",
        b"warnings",
        b"prepare",
        b"execute",
        b"deallocate",
        b"temporary",
        b"savepoint",
        b"rollback",
    ];
    input.first() == Some(&b'$')
        || input.iter().all(u8::is_ascii_digit)
        || input
            .iter()
            .any(|&byte| !byte.is_ascii() || !identifier(byte))
        || std::str::from_utf8(input).is_ok_and(|word| reserved(word, false))
        || SHOW_CREATE_KEYWORDS
            .iter()
            .any(|keyword| input.eq_ignore_ascii_case(keyword))
}

pub fn normalize_numeric_sign(
    kind: crate::ast::LiteralKind,
    integer: u64,
    text: &[u8],
    mode: crate::ast::NumericSignMode,
) -> crate::ast::NumericSignResult {
    use crate::ast::{LiteralKind, NumericSignMode, NumericSignResult};
    let mut result = NumericSignResult {
        valid: true,
        integer,
        text_offset: 0,
        compact_text: Vec::new(),
    };
    match mode {
        NumericSignMode::Source => {}
        NumericSignMode::PositiveOperand => {
            let sign = text
                .iter()
                .position(|&byte| !space(byte))
                .unwrap_or(text.len());
            if text.get(sign) != Some(&b'-') {
                result.valid = false;
            } else {
                result.text_offset = sign + 1;
                while text
                    .get(result.text_offset)
                    .is_some_and(|&byte| space(byte))
                {
                    result.text_offset += 1;
                }
                if kind != LiteralKind::Decimal && (integer as i64) < 0 {
                    result.integer = integer.wrapping_neg();
                }
            }
        }
        NumericSignMode::CompactNegative => {
            if text.first() == Some(&b'-') {
                let mut offset = 1;
                while text.get(offset).is_some_and(|&byte| space(byte)) {
                    offset += 1;
                }
                if offset > 1 {
                    result.compact_text.reserve(text.len() - offset + 1);
                    result.compact_text.push(b'-');
                    result.compact_text.extend_from_slice(&text[offset..]);
                }
            }
        }
    }
    result
}

pub fn integer_literal_is_nonnegative(value: i64, text: &[u8]) -> bool {
    value > 0 || (value == 0 && text.first() != Some(&b'-'))
}

pub(crate) fn quoted_end(input: &[u8], start: usize, backslash_escapes: bool) -> Option<usize> {
    let quote = input[start];
    let mut pos = start + 1;
    while let Some(&byte) = input.get(pos) {
        pos += 1;
        if byte == quote {
            if input.get(pos) == Some(&quote) {
                pos += 1;
            } else {
                return Some(pos);
            }
        } else if byte == b'\\' && backslash_escapes {
            pos += 1;
        }
    }
    None
}

pub(crate) fn decode_string(text: &[u8], no_backslash_escapes: bool) -> Vec<u8> {
    let mut result = Vec::with_capacity(text.len() - 2);
    decode_string_into(text, no_backslash_escapes, &mut result);
    result
}

pub(crate) fn decode_string_into(text: &[u8], no_backslash_escapes: bool, result: &mut Vec<u8>) {
    let quote = text[0];
    let bytes = &text[1..text.len() - 1];
    let mut pos = 0;
    while pos < bytes.len() {
        let byte = bytes[pos];
        pos += 1;
        if byte == quote {
            pos += 1;
            result.push(byte);
        } else if byte == b'\\' && !no_backslash_escapes {
            let escaped = bytes[pos];
            pos += 1;
            let decoded = match escaped {
                b'0' => 0,
                b'b' => 8,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'Z' => 26,
                b'%' | b'_' => {
                    result.push(b'\\');
                    escaped
                }
                byte => byte,
            };
            result.push(decoded);
        } else {
            result.push(byte);
        }
    }
}

pub(crate) fn postgres_utf8_error_offset(bytes: &[u8]) -> Option<usize> {
    if let Some(nul) = bytes.iter().position(|&b| b == 0) {
        return Some(nul);
    }
    std::str::from_utf8(bytes).err().map(|err| err.valid_up_to())
}

pub(crate) fn validate_postgres_utf8(bytes: &[u8]) -> Result<(), crate::ParseErrorKind> {
    if postgres_utf8_error_offset(bytes).is_some() {
        Err(crate::ParseErrorKind::InvalidEncoding)
    } else {
        Ok(())
    }
}

pub(crate) fn block_comment_end(sql: &[u8], start: usize, nested: bool) -> Option<usize> {
    if sql.get(start..start + 2) != Some(b"/*") {
        return None;
    }
    let mut depth = 1usize;
    let mut pos = start + 2;
    while pos + 1 < sql.len() {
        match (sql[pos], sql[pos + 1]) {
            (b'/', b'*') if nested => {
                depth += 1;
                pos += 2;
            }
            (b'*', b'/') => {
                depth -= 1;
                pos += 2;
                if depth == 0 {
                    return Some(pos);
                }
            }
            _ => pos += 1,
        }
    }
    None
}

pub(crate) fn dollar_quote_delimiter(sql: &[u8], start: usize) -> Option<&[u8]> {
    if sql.get(start) != Some(&b'$') {
        return None;
    }
    match sql.get(start + 1).copied()? {
        b'$' => Some(&sql[start..start + 2]),
        first if first.is_ascii_alphabetic() || first == b'_' || first >= 0x80 => {
            let mut end = start + 2;
            while let Some(&c) = sql.get(end) {
                if c == b'$' {
                    let delim = &sql[start..=end];
                    return std::str::from_utf8(delim).ok().map(|_| delim);
                }
                if !(c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80) {
                    return None;
                }
                end += 1;
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn dollar_quoted_body(
    sql: &[u8],
    start: usize,
) -> Option<Result<(&[u8], usize), crate::ParseErrorKind>> {
    let delim = dollar_quote_delimiter(sql, start)?;
    let rest = &sql[start + delim.len()..];
    let Some(rel) = rest.windows(delim.len()).position(|w| w == delim) else {
        return Some(Err(crate::ParseErrorKind::Syntax));
    };
    let body = &rest[..rel];
    if let Err(err) = validate_postgres_utf8(body) {
        return Some(Err(err));
    }
    Some(Ok((body, start + delim.len() + rel + delim.len())))
}

/// PostgreSQL E strings can form one UTF-8 character from several byte
/// escapes, including across newline-continued segments, while UTF-16
/// surrogate pairs must complete within the same quote segment.
pub(crate) fn decode_escape_strings(parts: &[&[u8]]) -> Result<Vec<u8>, crate::ParseErrorKind> {
    use crate::ParseErrorKind::{InvalidEscape, Syntax};
    let capacity = parts.iter().map(|p| p.len().saturating_sub(2)).sum();
    let mut out = Vec::with_capacity(capacity);
    for text in parts {
        let mut bytes = text[1..text.len() - 1].iter().copied().peekable();
        while let Some(byte) = bytes.next() {
            if byte != b'\\' {
                if byte == b'\'' {
                    bytes.next();
                }
                out.push(byte);
                continue;
            }
            let escaped = bytes.next().ok_or(InvalidEscape)?;
            match escaped {
                b'u' | b'U' => {
                    let mut code = unicode_digits(&mut bytes, escaped)?;
                    if (0xd800..=0xdbff).contains(&code) {
                        if bytes.next() != Some(b'\\') {
                            return Err(Syntax);
                        }
                        let marker = bytes.next().ok_or(Syntax)?;
                        if !matches!(marker, b'u' | b'U') {
                            return Err(Syntax);
                        }
                        let low = unicode_digits(&mut bytes, marker)?;
                        if !(0xdc00..=0xdfff).contains(&low) {
                            return Err(Syntax);
                        }
                        code = 0x10000 + ((code - 0xd800) << 10) + low - 0xdc00;
                    }
                    let ch = char::from_u32(code).filter(|&c| c != '\0').ok_or(Syntax)?;
                    out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                }
                b'0'..=b'7' | b'x' => {
                    let (radix, mut value) = if escaped == b'x' {
                        if !bytes.peek().is_some_and(u8::is_ascii_hexdigit) {
                            out.push(escaped);
                            continue;
                        }
                        (16, 0)
                    } else {
                        (8, escaped - b'0')
                    };
                    for _ in 0..2 {
                        let Some(digit) = bytes.peek().and_then(|&v| char::from(v).to_digit(radix)) else { break };
                        bytes.next();
                        value = value.wrapping_mul(radix as u8).wrapping_add(digit as u8);
                    }
                    out.push(value);
                }
                other => out.push(match other {
                    b'b' => 8,
                    b'f' => 12,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 11,
                    value => value,
                }),
            }
        }
    }
    validate_postgres_utf8(&out)?;
    Ok(out)
}

/// PostgreSQL U&'...' strings concatenate newline-continued segments before
/// de-escaping \XXXX and \+XXXXXX sequences with the selected UESCAPE char.
pub(crate) fn decode_unicode_escape_strings(
    parts: &[&[u8]],
    uescape: Option<&[u8]>,
) -> Result<Vec<u8>, crate::ParseErrorKind> {
    use crate::ParseErrorKind::Syntax;
    let capacity = parts.iter().map(|p| p.len().saturating_sub(2)).sum();
    let mut raw = Vec::with_capacity(capacity);
    for part in parts {
        decode_string_into(part, true, &mut raw);
    }
    validate_postgres_utf8(&raw)?;
    let esc = match uescape {
        None => b'\\',
        Some(&[b])
            if b.is_ascii()
                && !b.is_ascii_hexdigit()
                && !matches!(b, b'+' | b'\'' | b'"' | b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) =>
        {
            b
        }
        Some(_) => return Err(Syntax),
    };
    let mut out = Vec::with_capacity(raw.len());
    let mut bytes = raw.into_iter();
    let mut pending_high: Option<u32> = None;
    while let Some(byte) = bytes.next() {
        if byte != esc {
            if pending_high.is_some() {
                return Err(Syntax);
            }
            out.push(byte);
            continue;
        }
        let next = bytes.next().ok_or(Syntax)?;
        if next == esc {
            if pending_high.is_some() {
                return Err(Syntax);
            }
            out.push(esc);
            continue;
        }
        let code = if next == b'+' {
            let mut code = 0u32;
            for _ in 0..6 {
                let digit = bytes.next().and_then(|b| char::from(b).to_digit(16)).ok_or(Syntax)?;
                code = code * 16 + digit;
            }
            code
        } else {
            let mut code = char::from(next).to_digit(16).ok_or(Syntax)?;
            for _ in 0..3 {
                let digit = bytes.next().and_then(|b| char::from(b).to_digit(16)).ok_or(Syntax)?;
                code = code * 16 + digit;
            }
            code
        };
        if code == 0 || code > 0x10ffff {
            return Err(Syntax);
        }
        if let Some(high) = pending_high.take() {
            if !(0xdc00..=0xdfff).contains(&code) {
                return Err(Syntax);
            }
            let full = 0x10000 + ((high - 0xd800) << 10) + (code - 0xdc00);
            let ch = char::from_u32(full).ok_or(Syntax)?;
            out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
        } else if (0xd800..=0xdbff).contains(&code) {
            pending_high = Some(code);
        } else if (0xdc00..=0xdfff).contains(&code) {
            return Err(Syntax);
        } else {
            let ch = char::from_u32(code).ok_or(Syntax)?;
            out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
    if pending_high.is_some() {
        return Err(Syntax);
    }
    Ok(out)
}

fn unicode_digits(bytes: &mut impl Iterator<Item = u8>, marker: u8) -> Result<u32, crate::ParseErrorKind> {
    use crate::ParseErrorKind::InvalidEscape;
    let width = match marker {
        b'u' => 4,
        b'U' => 8,
        _ => return Err(InvalidEscape),
    };
    let mut code = 0;
    for _ in 0..width {
        let digit = bytes.next().and_then(|b| char::from(b).to_digit(16)).ok_or(InvalidEscape)?;
        code = code * 16 + digit;
    }
    Ok(code)
}

pub fn decode_binary_literal(
    text: &[u8],
    notation: crate::ast::BinaryNotation,
) -> Vec<u8> {
    let mut result = Vec::new();
    decode_binary_into(text, notation, &mut result);
    result
}

pub(crate) fn decode_binary_into(
    text: &[u8],
    notation: crate::ast::BinaryNotation,
    result: &mut Vec<u8>,
) {
    use crate::ast::BinaryNotation;
    let bits = match notation {
        BinaryNotation::Hex => 4,
        BinaryNotation::Bit => 1,
        _ => unreachable!(),
    };
    let start = result.len();
    let length = (text.len() * bits).div_ceil(8);
    result.resize(start + length, 0);
    let bytes = &mut result[start..];
    let padding = length * 8 - text.len() * bits;
    for (i, byte) in text.iter().copied().enumerate() {
        let value = if byte.is_ascii_digit() {
            byte - b'0'
        } else {
            byte.to_ascii_lowercase() - b'a' + 10
        };
        let offset = padding + i * bits;
        bytes[offset / 8] |= value << (8 - bits - offset % 8);
    }
}
