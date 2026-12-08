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

use parser::{
    LiteralContext, LiteralContextError, LiteralKind, NodeKind, ParseErrorKind, ParseMode,
    ScanOptions, ScanResult, SqlMode, StackBounds,
};

#[derive(Debug)]
pub(crate) enum DigestError {
    Empty,
    Argument,
    Stack,
    Unsupported,
    InvalidOutline,
    Syntax { source: Vec<u8>, start: usize, end: usize },
}

pub(crate) fn digest_text(
    query: &[u8],
    mode: SqlMode,
    preserve_case: bool,
    no_unsigned_subtraction: bool,
    stack: StackBounds,
) -> Result<Vec<u8>, DigestError> {
    let bounds = || StackBounds { low: stack.low, high: stack.high };
    let split = parser::split_sql(query, mode, false, bounds());
    if split.failed && split.error_kind == ParseErrorKind::StackLimit {
        return Err(DigestError::Stack);
    }
    let mut result = None;
    let mut start = 0;
    for end in split.ends {
        let statement = &query[start..end];
        start = end;
        let sql = &statement[..parser::normalized_sql_length(statement)];
        if sql.is_empty() {
            return Err(DigestError::Empty);
        }
        let parsed = parser::parse(sql, mode, ParseMode::Sql, bounds()).map_err(|error| {
            if error.kind == ParseErrorKind::StackLimit {
                return DigestError::Stack;
            }
            DigestError::Syntax {
                source: if error.expanded_sql.is_empty() { sql.to_vec() } else { error.expanded_sql },
                start: error.diagnostic.span.start,
                end: error.diagnostic.span.end,
            }
        })?;
        let kind = parsed.root().kind();
        if result.is_some() {
            if kind != NodeKind::EmptyQuery {
                return Err(DigestError::Argument);
            }
            continue;
        }
        if kind == NodeKind::EmptyQuery {
            return Err(DigestError::Argument);
        }
        result = Some(match kind {
            NodeKind::Select | NodeKind::Insert | NodeKind::Delete | NodeKind::Update | NodeKind::Explain => {
                if parsed.parameters() > 0 {
                    return Err(DigestError::Argument);
                }
                format_dml(sql, &parsed, mode, preserve_case, no_unsigned_subtraction)?
            }
            _ => statement.to_vec(),
        });
    }
    result.ok_or(DigestError::Empty)
}

fn format_dml(
    sql: &[u8],
    parsed: &parser::Parsed,
    mode: SqlMode,
    preserve_case: bool,
    no_unsigned_subtraction: bool,
) -> Result<Vec<u8>, DigestError> {
    let scan = parser::scan_sql(sql, ScanOptions {
        mode, parameterize: true, filter_hints: false, format: true, batch_statement: false, preserve_case,
    });
    if !scan.error.is_empty() {
        return Err(DigestError::Syntax { source: sql.to_vec(), start: scan.error_offset, end: scan.error_offset });
    }
    let contexts = parser::literal_contexts(parsed, &scan.literals, sql.len()).map_err(|error| {
        match error {
            LiteralContextError::Unsupported => DigestError::Unsupported,
            LiteralContextError::ExcludedPlaceholder => DigestError::InvalidOutline,
        }
    })?;
    rewrite_parameter_sql(sql, &scan, contexts, no_unsigned_subtraction)
}

fn rewrite_parameter_sql(
    source: &[u8],
    scan: &ScanResult,
    contexts: Vec<LiteralContext>,
    no_unsigned_subtraction: bool,
) -> Result<Vec<u8>, DigestError> {
    let sql = &scan.sql;
    let mut result = Vec::with_capacity(sql.len());
    let mut position = 0;
    for (token, context) in scan.literals.iter().zip(contexts) {
        let context = match context {
            LiteralContext::Subtraction { unsigned } if unsigned || no_unsigned_subtraction => {
                LiteralContext::Excluded
            }
            LiteralContext::UnaryMinus if token.kind == LiteralKind::String => LiteralContext::Ordinary,
            context => context,
        };
        if matches!(context, LiteralContext::Ordinary) {
            continue;
        }
        if token.sql_offset < position || sql.get(token.sql_offset) != Some(&b'?') {
            return Err(DigestError::Unsupported);
        }
        result.extend_from_slice(&sql[position..token.sql_offset]);
        match context {
            LiteralContext::Excluded => {
                result.extend_from_slice(&source[token.start..token.end]);
            }
            LiteralContext::UnaryMinus => result.push(b'?'),
            LiteralContext::Subtraction { .. } => {
                let text = match token.kind {
                    LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Decimal | LiteralKind::Float => {
                        &source[token.start..token.end]
                    }
                    _ => &scan.literal_text[token.content_start..token.content_end],
                };
                let mut text = text.iter().copied().skip_while(u8::is_ascii_whitespace);
                if text.next() != Some(b'-') {
                    return Err(DigestError::Unsupported);
                }
                result.push(b'-');
                let spaces = text.take_while(u8::is_ascii_whitespace).count();
                result.resize(result.len() + spaces, b' ');
                result.push(b'?');
            }
            LiteralContext::Ordinary => unreachable!(),
        }
        position = token.sql_offset + 1;
    }
    result.extend_from_slice(&sql[position..]);
    Ok(fold_parameter_in_lists(&result))
}

fn fold_parameter_in_lists(sql: &[u8]) -> Vec<u8> {
    fn prefix(byte: u8) -> bool {
        matches!(byte, b' ' | b'\n' | b'\r' | b'\t')
    }
    fn vector(sql: &[u8], start: usize) -> Option<(usize, usize)> {
        let mut level = 0;
        let mut questions = 1;
        for (i, &byte) in sql.iter().enumerate().skip(start) {
            match byte {
                b' ' => {}
                b'(' => {
                    level += 1;
                    if level == 2 {
                        questions = 0;
                    }
                }
                _ if level == 0 || level > 2 => return None,
                b')' => {
                    level -= 1;
                    if level == 0 {
                        return Some((i + 1, questions));
                    }
                }
                b'?' => {
                    if level == 2 {
                        questions += 1;
                    }
                }
                b',' => {}
                _ => return None,
            }
        }
        None
    }
    let mut result = Vec::with_capacity(sql.len());
    let mut copied = 0;
    let mut search = 0;
    while search + 3 < sql.len() {
        let found = (search..sql.len().saturating_sub(3)).find(|&i| {
            prefix(sql[i])
                && sql[i + 1].eq_ignore_ascii_case(&b'i')
                && sql[i + 2].eq_ignore_ascii_case(&b'n')
                && (prefix(sql[i + 3]) || sql[i + 3] == b'(')
        });
        let Some(found) = found else {
            break;
        };
        let start = found + if sql[found + 3] == b'(' { 3 } else { 4 };
        if let Some((end, questions)) = vector(sql, start) {
            result.extend_from_slice(&sql[copied..start]);
            result.extend_from_slice(if questions > 1 { b"((...))" } else { b"(...)" });
            copied = end;
            search = end;
        } else {
            search = start;
        }
    }
    result.extend_from_slice(&sql[copied..]);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(sql: &[u8], preserve_case: bool) -> Result<Vec<u8>, DigestError> {
        digest_text(sql, SqlMode::default(), preserve_case, false, StackBounds { low: 0, high: usize::MAX })
    }

    #[test]
    fn formats_dml_and_preserves_binary_identifier_case() {
        let sql = b"select a from t where a in (1,2) order by 1";
        assert_eq!(digest(sql, false).unwrap(), b"SELECT A FROM T WHERE A IN (...) ORDER BY 1 ");
        assert_eq!(digest(sql, true).unwrap(), b"select a from t where a in (...) order by 1 ");
        assert_eq!(digest(b"show create table t", false).unwrap(), b"show create table t");
    }

    #[test]
    fn preserves_alias_and_subtraction_context() {
        assert_eq!(
            digest(b"select 'hi' as 'example', null, true, false", false).unwrap(),
            b"SELECT ? AS 'example' , ? , ? , ? ",
        );

        let sql = b"select 6-2, 6 - 2, 6-2*3, 6-2/3, 6-18446744073709551615";
        assert_eq!(
            digest(sql, false).unwrap(),
            b"SELECT ? -? , ? - ? , ? -? * ? , ? -? / ? , ? -18446744073709551615 ",
        );
        assert_eq!(
            digest_text(
                sql, SqlMode::default(), false, true, StackBounds { low: 0, high: usize::MAX },
            ).unwrap(),
            b"SELECT ? -2 , ? - 2 , ? -2 * ? , ? -2 / ? , ? -18446744073709551615 ",
        );
    }

    #[test]
    fn validates_trailing_statements_and_placeholders() {
        assert_eq!(digest(b"select 1; # tail", false).unwrap(), b"SELECT ? ; ");
        assert!(matches!(digest(b"select ?", false), Err(DigestError::Argument)));
        assert!(matches!(digest(b"select 1; select 2", false), Err(DigestError::Argument)));
        assert!(matches!(digest(b"select 1; xyz", false), Err(DigestError::Syntax { start: 1, .. })));
        assert!(matches!(digest(b"  ", false), Err(DigestError::Empty)));
    }
}
