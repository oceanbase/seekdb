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
use std::sync::Arc;

use fulltext_query::{SearchNode, SearchOccurrence, parse_search_query};

#[derive(Clone, Copy, Debug)]
enum Occurrence {
    Required,
    Excluded,
    Alternative,
    Optional,
}

#[derive(Debug)]
enum Boolean {
    Term(usize),
    Group(Vec<(Occurrence, Boolean)>),
}

impl Boolean {
    fn heap_bytes(&self) -> Option<usize> {
        match self {
            Self::Term(_) => Some(0),
            Self::Group(children) => {
                let entries = children.capacity().checked_mul(size_of::<(Occurrence, Self)>())?;
                children.iter().try_fold(entries, |bytes, (_, child)| {
                    bytes.checked_add(child.heap_bytes()?)
                })
            }
        }
    }

    fn matches(&self, scores: &[f64]) -> f64 {
        match self {
            Self::Term(index) => scores[*index],
            Self::Group(children) => {
                let mut score = 0.0;
                let mut alternative = false;
                let mut required_satisfied = true;
                let mut excluded = false;
                for (occurrence, child) in children {
                    let contribution = child.matches(scores);
                    let present = contribution > 0.0;
                    match occurrence {
                        Occurrence::Required => required_satisfied &= present,
                        Occurrence::Excluded => {
                            excluded |= present;
                            continue;
                        }
                        Occurrence::Alternative => alternative |= present,
                        Occurrence::Optional => {}
                    }
                    if present {
                        score += contribution;
                    }
                }
                if alternative || (required_satisfied && !excluded) {
                    score
                } else {
                    -1.0
                }
            }
        }
    }
}

#[derive(Debug)]
pub struct BooleanExpression {
    root: Boolean,
    term_count: usize,
}

impl BooleanExpression {
    pub(super) fn matches(&self, scores: &[f64]) -> f64 {
        self.root.matches(scores)
    }

    pub fn heap_bytes(&self) -> Option<usize> {
        self.root.heap_bytes()?.checked_add(size_of::<Self>() + 2 * size_of::<usize>())
    }

    pub(super) fn term_count(&self) -> usize {
        self.term_count
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum QueryError {
    Syntax,
    InvalidBoost,
    NoMemory,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ScanMode {
    Ordered,
    TopK,
    Accumulate,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ScanModeError {
    InvalidLookup,
    UnsupportedBoolean,
}

pub fn select_scan_mode(
    terms: usize,
    boolean: bool,
    repeated_boolean_terms: bool,
    scored: bool,
    pushdown_topk: bool,
    lookup: bool,
) -> Result<ScanMode, ScanModeError> {
    if lookup && (!scored || pushdown_topk) {
        Err(ScanModeError::InvalidLookup)
    } else if pushdown_topk && !repeated_boolean_terms {
        Ok(ScanMode::TopK)
    } else if terms > 256 || (!lookup && !scored) {
        if boolean {
            Err(ScanModeError::UnsupportedBoolean)
        } else {
            Ok(ScanMode::Accumulate)
        }
    } else {
        Ok(ScanMode::Ordered)
    }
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
    pub boolean: Option<Arc<BooleanExpression>>,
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
    let parsed = parse_search_query(input).ok_or(QueryError::Syntax)?;
    let mut output = Query::default();
    if !parsed.children().is_empty() {
        let (_, root) = bind_boolean(&parsed, &mut output, &mut HashMap::new())?;
        output.boolean = Some(Arc::new(BooleanExpression {
            root,
            term_count: output.terms.len(),
        }));
    }
    Ok(output)
}

fn bind_boolean<'a>(
    node: &'a SearchNode,
    output: &mut Query,
    indexes: &mut HashMap<&'a [u8], usize>,
) -> Result<(Occurrence, Boolean), QueryError> {
    let occurrence = match node.occurrence() {
        SearchOccurrence::Optional => Occurrence::Optional,
        SearchOccurrence::Required => Occurrence::Required,
        SearchOccurrence::Excluded => Occurrence::Excluded,
        SearchOccurrence::Alternative => Occurrence::Alternative,
    };

    let expression = if node.is_term() {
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
        Boolean::Term(index)
    } else {
        let mut children = Vec::new();
        children
            .try_reserve_exact(node.children().len())
            .map_err(|_| QueryError::NoMemory)?;
        for child in node.children() {
            children.push(bind_boolean(child, output, indexes)?);
        }
        Boolean::Group(children)
    };
    Ok((occurrence, expression))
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
    fn scan_mode_keeps_lookup_and_boolean_constraints() {
        assert_eq!(
            select_scan_mode(1, false, false, false, false, false),
            Ok(ScanMode::Accumulate)
        );
        assert_eq!(
            select_scan_mode(256, true, false, true, false, false),
            Ok(ScanMode::Ordered)
        );
        assert_eq!(
            select_scan_mode(257, true, false, true, false, false),
            Err(ScanModeError::UnsupportedBoolean)
        );
        assert_eq!(
            select_scan_mode(20, true, false, true, true, false),
            Ok(ScanMode::TopK)
        );
        assert_eq!(
            select_scan_mode(20, true, true, true, true, false),
            Ok(ScanMode::Ordered)
        );
        assert_eq!(
            select_scan_mode(20, false, false, true, true, true),
            Err(ScanModeError::InvalidLookup)
        );
    }

    #[test]
    fn boolean_keeps_group_and_repeat_semantics() {
        let query = compile_boolean(b"+database (-logs storage) database").unwrap();
        assert_eq!(query.bytes, b"databaselogsstorage");
        assert_eq!(query.terms.len(), 3);
        assert!(query.repeated_boolean_terms);
        let expression = query.boolean.unwrap();
        assert_eq!(expression.matches(&[1.0, 0.0, 2.0]), 4.0);
        assert_eq!(expression.matches(&[0.0, 0.0, 2.0]), 2.0);
        assert_eq!(expression.matches(&[1.0, 1.0, 2.0]), 2.0);
        assert!(matches!(
            compile_boolean(b"database*"),
            Err(QueryError::Syntax)
        ));
        assert!(compile_boolean(b"\t ").unwrap().boolean.is_none());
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
