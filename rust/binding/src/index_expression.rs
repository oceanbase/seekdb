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

//! Classifies generated index expressions in their stored spelling.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexExpressionKind {
    Ordinary,
    CastArray,
    JsonQueryScalar,
    JsonQueryArray,
}

impl IndexExpressionKind {
    pub fn is_multivalue(self) -> bool {
        self != Self::Ordinary
    }
}

fn trim_index_expression(text: &[u8]) -> &[u8] {
    let non_space = |byte: &u8| !byte.is_ascii_whitespace() && *byte != b'\x0b';
    let start = text.iter().position(non_space).unwrap_or(text.len());
    let text = &text[start..];
    let length = text.iter().rposition(non_space).map_or(0, |end| end + 1);
    &text[..length]
}

fn index_function_arguments<'a>(expression: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let (prefix, suffix) = expression.split_at_checked(name.len())?;
    if !prefix.eq_ignore_ascii_case(name) {
        return None;
    }
    trim_index_expression(suffix)
        .strip_prefix(b"(")?
        .strip_suffix(b")")
}

fn contains_ascii_keyword(text: &[u8], keyword: &[u8]) -> bool {
    text.windows(keyword.len())
        .any(|part| part.eq_ignore_ascii_case(keyword))
}

fn ends_with_ascii_keyword(text: &[u8], keyword: &[u8]) -> bool {
    let text = trim_index_expression(text);
    text.len()
        .checked_sub(keyword.len())
        .is_some_and(|start| text[start..].eq_ignore_ascii_case(keyword))
}

/// Classifies index key spelling and stored generated column definitions with
/// the same byte-oriented rules. Stored definitions have no syntax node.
pub fn classify_index_expression(expression: &[u8], max_bytes: usize) -> IndexExpressionKind {
    use IndexExpressionKind::*;
    if expression.len() > max_bytes {
        return Ordinary;
    }
    let expression = trim_index_expression(expression);
    if index_function_arguments(expression, b"cast").is_some_and(|arguments| {
        contains_ascii_keyword(arguments, b"as") && ends_with_ascii_keyword(arguments, b"array")
    }) {
        CastArray
    } else if let Some(arguments) = index_function_arguments(expression, b"json_query")
        .filter(|arguments| contains_ascii_keyword(arguments, b"asis"))
    {
        if ends_with_ascii_keyword(arguments, b"multivalue") {
            JsonQueryArray
        } else {
            JsonQueryScalar
        }
    } else {
        Ordinary
    }
}

/// Builds the companion of a printed scalar expression within the generated
/// column definition's byte limit, which excludes the C string terminator.
fn multivalue_array_parts(scalar: &[u8], max_bytes: usize) -> Option<(&[u8], &[u8])> {
    let (_, prefix) = scalar.split_last()?;
    let suffix = b" multivalue)";
    let suffix_bytes = max_bytes.checked_sub(prefix.len())?.min(suffix.len());
    if let Some(terminator) = prefix.iter().position(|&byte| byte == 0) {
        return Some((&prefix[..terminator], &[]));
    }
    Some((prefix, &suffix[..suffix_bytes]))
}

pub fn multivalue_array_definition(scalar: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    let (prefix, suffix) = multivalue_array_parts(scalar, max_bytes)?;
    Some([prefix, suffix].concat())
}

pub fn matches_multivalue_array_definition(scalar: &[u8], array: &[u8], max_bytes: usize) -> bool {
    multivalue_array_parts(scalar, max_bytes)
        .is_some_and(|(prefix, suffix)| array.strip_prefix(prefix) == Some(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_multivalue_column_roles_use_the_stored_spelling() {
        let scalar = b"json_query(j, '$.tags' RETURNING UNSIGNED ASIS)";
        let array = b" \x0bJSON_QUERY(j, '$.tags' RETURNING UNSIGNED ASIS MULTIVALUE )\r\n";

        assert_eq!(
            classify_index_expression(scalar, scalar.len()),
            IndexExpressionKind::JsonQueryScalar
        );
        assert_eq!(
            classify_index_expression(array, array.len()),
            IndexExpressionKind::JsonQueryArray
        );
        assert_eq!(
            classify_index_expression(array, array.len() - 1),
            IndexExpressionKind::Ordinary
        );
        assert_eq!(
            classify_index_expression(b"json_query(j, '$.tags')", 100),
            IndexExpressionKind::Ordinary
        );
    }

    #[test]
    fn generated_array_companion_uses_the_scalar_definition_and_byte_limit() {
        let scalar = b"json_query(j,'$.tags' ASIS)";
        let expected: &[u8] = b"json_query(j,'$.tags' ASIS multivalue)";
        assert_eq!(
            multivalue_array_definition(scalar, 128).as_deref(),
            Some(expected)
        );
        assert_eq!(
            multivalue_array_definition(scalar, expected.len() - 1).as_deref(),
            Some(&expected[..expected.len() - 1])
        );
        assert_eq!(multivalue_array_definition(scalar, scalar.len() - 2), None);
        assert!(matches_multivalue_array_definition(scalar, expected, 128));
        assert!(!matches_multivalue_array_definition(
            scalar,
            b"json_query(j,'$.keys' ASIS multivalue)",
            128
        ));
    }
}
