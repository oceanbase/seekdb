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

//! Recognize single-key queries. Verify literal tokens with the SQL scanner.

const MAX_SQL_BYTES: usize = 256;

/// A text point query with exactly one nonnegative integer literal.
#[derive(Clone, Copy)]
pub(crate) struct PointRead<'a> {
    sql: &'a [u8],
    prefix: &'a [u8],
    suffix: &'a [u8],
    value: i64,
}

impl<'a> PointRead<'a> {
    fn operand(sql: &[u8]) -> Option<&[u8]> {
        if sql.len() > MAX_SQL_BYTES {
            return None;
        }
        let mut rest = sql;
        keyword(&mut rest, b"select")?;
        identifier(&mut rest)?;
        keyword(&mut rest, b"from")?;
        identifier(&mut rest)?;
        keyword(&mut rest, b"where")?;
        identifier(&mut rest)?;
        rest = rest
            .trim_ascii_start()
            .strip_prefix(b"=")?
            .trim_ascii_start();
        Some(rest)
    }

    pub fn parameterized(sql: &[u8]) -> bool {
        Self::operand(sql).and_then(|rest| rest.strip_prefix(b"$1"))
            .is_some_and(|tail| matches!(tail.trim_ascii(), b"" | b";"))
    }

    pub fn recognize(sql: &'a [u8]) -> Option<Self> {
        let rest = Self::operand(sql)?;
        let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
        let prefix = &sql[..sql.len() - rest.len()];
        let (number, suffix) = rest.split_at(digits);
        if !matches!(suffix.trim_ascii(), b"" | b";") || (digits > 1 && number.starts_with(b"0")) {
            return None;
        }
        let value = std::str::from_utf8(number).ok()?.parse().ok()?;
        Some(Self {
            sql,
            prefix,
            suffix,
            value,
        })
    }

    pub fn sql(&self) -> &'a [u8] {
        self.sql
    }

    pub fn value(&self) -> i64 {
        self.value
    }

    /// Text on either side of the integer literal, for matching cached plans.
    pub fn shape(&self) -> (&'a [u8], &'a [u8]) {
        (self.prefix, self.suffix)
    }

    pub fn template(self) -> Option<Vec<u8>> {
        let scan = parser::scan_sql(
            self.sql,
            parser::ScanOptions {
                mode: parser::SqlMode::default(),
                parameterize: true,
                filter_hints: false,
                format: false,
                batch_statement: false,
                preserve_case: true,
            },
        );
        let [literal] = scan.literals.as_slice() else {
            return None;
        };
        if !scan.error.is_empty()
            || literal.kind != parser::LiteralKind::Integer
            || literal.start != self.prefix.len()
            || literal.end != self.sql.len() - self.suffix.len()
            || literal.value != self.value as u64
        {
            return None;
        }
        Some(scan.sql)
    }
}

fn identifier<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let text = rest.trim_ascii_start();
    let first = *text.first()?;
    if !first.is_ascii_alphabetic() && first != b'_' {
        return None;
    }
    let length = text
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
        .count();
    let (word, remaining) = text.split_at(length);
    *rest = remaining;
    Some(word)
}

fn keyword(rest: &mut &[u8], expected: &[u8]) -> Option<()> {
    identifier(rest)?
        .eq_ignore_ascii_case(expected)
        .then_some(())
}
