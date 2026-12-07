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

use sql_parser::{
    LiteralKind, NodeKind, ParameterAction, ParameterError, ParameterMode, ParameterOptions,
    ParameterToken, ParseErrorKind, ParseMode, ScanOptions, SqlMode, StackBounds,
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

fn check_parameterization(error: ParameterError) -> Result<(), DigestError> {
    match error {
        ParameterError::None => Ok(()),
        ParameterError::InvalidArgument => Err(DigestError::Argument),
        ParameterError::Unsupported => Err(DigestError::Unsupported),
        ParameterError::InvalidOutline => Err(DigestError::InvalidOutline),
    }
}

pub(crate) fn digest_text(
    query: &[u8],
    mode: SqlMode,
    preserve_case: bool,
    no_unsigned_subtraction: bool,
    stack: StackBounds,
) -> Result<Vec<u8>, DigestError> {
    let bounds = || StackBounds { low: stack.low, high: stack.high };
    let split = sql_parser::split_sql(query, mode, false, bounds());
    if split.failed && split.error_kind == ParseErrorKind::StackLimit {
        return Err(DigestError::Stack);
    }
    let mut result = None;
    let mut start = 0;
    for end in split.ends {
        let statement = &query[start..end];
        start = end;
        let sql = &statement[..sql_parser::normalized_sql_length(statement)];
        if sql.is_empty() {
            return Err(DigestError::Empty);
        }
        let parsed = sql_parser::parse(sql, mode, ParseMode::Sql, bounds()).map_err(|error| {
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
    parsed: &sql_parser::Parsed,
    mode: SqlMode,
    preserve_case: bool,
    no_unsigned_subtraction: bool,
) -> Result<Vec<u8>, DigestError> {
    let scan = sql_parser::scan_sql(sql, ScanOptions {
        mode, parameterize: true, filter_hints: false, format: true, batch_statement: false, preserve_case,
    });
    if !scan.error.is_empty() {
        return Err(DigestError::Syntax { source: sql.to_vec(), start: scan.error_offset, end: scan.error_offset });
    }
    let mut tokens: Vec<_> = scan.literals.iter().map(|literal| {
        let source = &sql[literal.start..literal.end];
        let text = match literal.kind {
            LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Decimal | LiteralKind::Float => source,
            _ => &scan.literal_text[literal.content_start..literal.content_end],
        };
        ParameterToken {
            kind: literal.kind,
            integer: literal.value,
            start: literal.start,
            end: literal.end,
            sql_offset: literal.sql_offset,
            text,
            source,
            concatenated: literal.concatenated,
            first_part_length: literal.first_part_length,
            action: ParameterAction::Normal,
        }
    }).collect();
    let policy = sql_parser::parameterize(parsed.root(), sql, &tokens, ParameterOptions {
        mode: ParameterMode::Text, outline: true, from_pl: false, no_unsigned_subtraction,
        projection_names: false, projection_name_limit: 0, parameter_base: 0,
    });
    check_parameterization(policy.error)?;
    for (token, policy) in tokens.iter_mut().zip(&policy.tokens) {
        token.action = policy.action;
    }
    let classification = sql_parser::classify_parameter_tokens(&tokens, policy.tokens.len(), false);
    check_parameterization(classification.error)?;
    for (token, action) in tokens.iter_mut().zip(classification.actions) {
        token.action = action;
    }
    let result = sql_parser::rewrite_parameter_sql(&scan.sql, &tokens, true);
    check_parameterization(result.error)?;
    Ok(result.sql)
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
    fn validates_trailing_statements_and_placeholders() {
        assert_eq!(digest(b"select 1; # tail", false).unwrap(), b"SELECT ? ; ");
        assert!(matches!(digest(b"select ?", false), Err(DigestError::Argument)));
        assert!(matches!(digest(b"select 1; select 2", false), Err(DigestError::Argument)));
        assert!(matches!(digest(b"select 1; xyz", false), Err(DigestError::Syntax { start: 1, .. })));
        assert!(matches!(digest(b"  ", false), Err(DigestError::Empty)));
    }
}
