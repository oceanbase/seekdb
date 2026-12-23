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

pub(crate) mod postgres;

pub(crate) fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

pub(crate) fn identifier(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | 0x80..=0xff)
}

pub(crate) fn reserved(word: &str, postgres: bool) -> bool {
    if postgres && (word.eq_ignore_ascii_case("key") || word.eq_ignore_ascii_case("sql")) {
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

/// PostgreSQL escape strings use octal or hexadecimal bytes, independent
/// of the session's ordinary string literal mode.
pub(crate) fn decode_pg_escape(text: &[u8], start: usize) -> Result<Vec<u8>, (crate::Span, &'static str)> {
    let mut result = Vec::with_capacity(text.len() - 2);
    let mut bytes = text[1..text.len() - 1].iter().copied().peekable();
    let mut high = None;
    while let Some(c) = bytes.next() {
        let pos = start + text.len() - 2 - bytes.len();
        if high.is_some() && (c != b'\\' || !matches!(bytes.peek(), Some(b'u' | b'U'))) {
            return Err((crate::Span { start: pos, end: pos + 1 }, "invalid Unicode surrogate pair"));
        }
        if c == b'\'' {
            bytes.next(); // doubled quote
            result.push(c);
        } else if c == b'\\' {
            let Some(code) = bytes.next() else { break };
            let byte = match code {
                b'u' | b'U' => {
                    let width = if code == b'u' { 4 } else { 8 };
                    let mut scalar = 0u32;
                    for _ in 0..width {
                        let digit = bytes.next().and_then(|b| (b as char).to_digit(16))
                            .ok_or((crate::Span { start: pos, end: pos + 2 }, "invalid Unicode escape in E string"))?;
                        scalar = (scalar << 4) | digit;
                    }
                    let span = crate::Span { start: pos, end: pos + width + 2 };
                    if scalar == 0 || scalar > 0x10ffff {
                        return Err((span, "invalid Unicode escape value"));
                    }
                    if let Some(lead) = high.take() {
                        if !(0xdc00..=0xdfff).contains(&scalar) {
                            return Err((span, "invalid Unicode surrogate pair"));
                        }
                        scalar = 0x10000u32 + ((lead - 0xd800) << 10) + (scalar - 0xdc00);
                    } else if (0xd800..=0xdbff).contains(&scalar) {
                        high = Some(scalar);
                        continue;
                    }
                    let ch = char::from_u32(scalar).ok_or((span, "invalid Unicode surrogate pair"))?;
                    result.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                    continue;
                }
                b'b' => 8,
                b'f' => 12,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'0'..=b'7' => {
                    let mut value = code - b'0';
                    for _ in 0..2 {
                        let Some(d) = bytes.next_if(|b| matches!(b, b'0'..=b'7')) else { break };
                        value = (value << 3) | (d - b'0');
                    }
                    value
                }
                b'x' if bytes.peek().is_some_and(u8::is_ascii_hexdigit) => {
                    let mut value = 0;
                    for _ in 0..2 {
                        let Some(d) = bytes.next_if(u8::is_ascii_hexdigit) else { break };
                        value = (value << 4) | (d as char).to_digit(16).unwrap() as u8;
                    }
                    value
                }
                byte => byte,
            };
            result.push(byte);
        } else {
            result.push(c);
        }
    }
    if high.is_some() {
        let pos = start + text.len() - 1;
        return Err((crate::Span { start: pos, end: pos + 1 }, "invalid Unicode surrogate pair"));
    }
    Ok(result)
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
