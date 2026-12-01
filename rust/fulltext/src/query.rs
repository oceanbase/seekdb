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

//! Compiles the special full-text query syntaxes after charset normalization.

use std::collections::HashMap;
use std::ops::Range;

use sql_parser::{parse_search_query, SearchNode, SearchOccurrence};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Occurrence {
    Optional,
    Required,
    Excluded,
    Alternative,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Node {
    Term {
        index: usize,
        occurrence: Occurrence,
    },
    Group {
        children: usize,
        occurrence: Occurrence,
    },
}

#[derive(Debug, Eq, PartialEq)]
pub enum QueryError {
    Syntax,
    InvalidBoost,
    NoMemory,
}

#[derive(Debug, PartialEq)]
pub struct Term {
    pub bytes: Range<usize>,
    pub boost: f64,
}

#[derive(Debug, Default)]
pub struct Query {
    /// Encoded term bytes in query order.
    pub bytes: Vec<u8>,
    pub terms: Vec<Term>,
    /// Boolean expression in preorder. Empty for a boosted or empty query.
    pub boolean: Vec<Node>,
    pub repeated_boolean_terms: bool,
}

impl Query {
    fn push_term(&mut self, bytes: &[u8], boost: f64) -> Result<usize, QueryError> {
        self.bytes
            .try_reserve(bytes.len())
            .map_err(|_| QueryError::NoMemory)?;
        self.terms
            .try_reserve(1)
            .map_err(|_| QueryError::NoMemory)?;
        let start = self.bytes.len();
        let index = self.terms.len();
        self.bytes.extend_from_slice(bytes);
        self.terms.push(Term {
            bytes: start..self.bytes.len(),
            boost,
        });
        Ok(index)
    }
}

/// The input is SQL-collation-lowercased UTF-8. The caller transcodes the
/// compiled terms back into the index encoding before opening posting scans.
pub fn compile_boolean(input: &[u8]) -> Result<Query, QueryError> {
    let parsed = parse_search_query(input);
    if !parsed.error().is_empty() {
        return Err(QueryError::Syntax);
    }
    let mut output = Query::default();
    if !parsed.root().children().is_empty() {
        bind_boolean(parsed.root(), &mut output, &mut HashMap::new())?;
    }
    Ok(output)
}

fn bind_boolean<'a>(
    node: &'a SearchNode,
    output: &mut Query,
    indexes: &mut HashMap<&'a [u8], usize>,
) -> Result<(), QueryError> {
    let occurrence = match node.occurrence() {
        SearchOccurrence::Optional => Occurrence::Optional,
        SearchOccurrence::Required => Occurrence::Required,
        SearchOccurrence::Excluded => Occurrence::Excluded,
        SearchOccurrence::Alternative => Occurrence::Alternative,
        _ => return Err(QueryError::Syntax),
    };

    output
        .boolean
        .try_reserve(1)
        .map_err(|_| QueryError::NoMemory)?;
    if node.is_term() {
        let bytes = node.text().as_bytes();
        let index = match indexes.get(bytes) {
            Some(&index) => {
                output.repeated_boolean_terms = true;
                index
            }
            None => {
                indexes.try_reserve(1).map_err(|_| QueryError::NoMemory)?;
                let index = output.push_term(bytes, 1.0)?;
                indexes.insert(bytes, index);
                index
            }
        };
        output.boolean.push(Node::Term { index, occurrence });
    } else {
        output.boolean.push(Node::Group {
            children: node.children().len(),
            occurrence,
        });
        for child in node.children() {
            bind_boolean(child, output, indexes)?;
        }
    }
    Ok(())
}

fn trim(input: &[u8]) -> &[u8] {
    let is_space = |byte: u8| matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r');
    let Some(start) = input.iter().position(|&byte| !is_space(byte)) else {
        return &[];
    };
    let end = input
        .iter()
        .rposition(|&byte| !is_space(byte))
        .unwrap_or(start);
    &input[start..=end]
}

/// A field query is a list of space-delimited terms with optional positive
/// weights. The SQL planner requests compaction when occurrences need not be
/// counted individually.
pub fn compile_boosted(mut input: &[u8], compact: bool) -> Result<Query, QueryError> {
    let mut output = Query::default();
    let mut indexes = HashMap::<&[u8], usize>::new();
    input = trim(input);
    while !input.is_empty() {
        let separator = input.iter().position(|&byte| byte == b' ');
        let (token, tail) = match separator {
            Some(at) => (&input[..at], trim(&input[at + 1..])),
            None => (input, &input[input.len()..]),
        };
        input = tail;
        let delimiter = token.iter().position(|&byte| byte == b'^');
        let (word, boost) = match delimiter {
            Some(0) => (&token[1..], 1.0),
            Some(at) => {
                let number = trim(&token[at + 1..]);
                let weight = std::str::from_utf8(number)
                    .ok()
                    .and_then(|value| value.parse::<f64>().ok())
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .ok_or(QueryError::InvalidBoost)?;
                (&token[..at], weight)
            }
            None => (token, 1.0),
        };
        if let Some(&index) = indexes.get(word) {
            let next = output.terms[index].boost + boost;
            if !next.is_finite() {
                return Err(QueryError::InvalidBoost);
            }
            output.terms[index].boost = next;
        } else {
            let index = output.push_term(word, boost)?;
            if compact {
                indexes.try_reserve(1).map_err(|_| QueryError::NoMemory)?;
                indexes.insert(word, index);
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_keeps_group_and_repeat_semantics() {
        let query = compile_boolean(b"+database (-logs storage) database").unwrap();
        assert_eq!(query.bytes, b"databaselogsstorage");
        assert_eq!(query.terms.len(), 3);
        assert!(query.repeated_boolean_terms);
        assert_eq!(
            query.boolean[0],
            Node::Group {
                children: 3,
                occurrence: Occurrence::Optional
            }
        );
        assert!(query.boolean.contains(&Node::Term {
            index: 0,
            occurrence: Occurrence::Required
        }));
        assert!(query.boolean.contains(&Node::Term {
            index: 1,
            occurrence: Occurrence::Excluded
        }));
        assert!(matches!(
            compile_boolean(b"database*"),
            Err(QueryError::Syntax)
        ));
        assert!(compile_boolean(b"\t ").unwrap().boolean.is_empty());
    }

    #[test]
    fn boosted_terms_compact_only_when_requested() {
        let text = b"  database^2.5   retention database^0.5";
        let compact = compile_boosted(text, true).unwrap();
        assert_eq!(compact.bytes, b"databaseretention");
        assert_eq!(
            compact
                .terms
                .iter()
                .map(|term| term.boost)
                .collect::<Vec<_>>(),
            [3.0, 1.0]
        );
        let individual = compile_boosted(text, false).unwrap();
        assert_eq!(individual.bytes, b"databaseretentiondatabase");
        assert_eq!(
            individual
                .terms
                .iter()
                .map(|term| term.boost)
                .collect::<Vec<_>>(),
            [2.5, 1.0, 0.5]
        );
        for invalid in [
            b"word^0".as_slice(),
            b"word^1tail",
            b"word^nan",
            b"word^inf",
        ] {
            assert!(matches!(
                compile_boosted(invalid, false),
                Err(QueryError::InvalidBoost)
            ));
        }
    }
}
