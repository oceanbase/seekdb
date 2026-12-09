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

use std::collections::hash_map::Entry;
use std::collections::HashMap;

#[cfg(feature = "cxx")]
mod bridge;

#[derive(Clone, Copy, Debug)]
pub enum SearchOccurrence {
    Optional,
    Required,
    Excluded,
    Alternative,
}

const MAX_DEPTH: usize = 128;

#[derive(Debug)]
enum SearchValue {
    Term(String),
    List(Vec<SearchNode>),
}

#[derive(Debug)]
pub struct SearchNode {
    value: SearchValue,
    occurrence: SearchOccurrence,
}

impl SearchNode {
    fn list(children: Vec<Self>) -> Self {
        Self {
            value: SearchValue::List(children),
            occurrence: SearchOccurrence::Optional,
        }
    }

    fn term(text: &str) -> Self {
        Self {
            value: SearchValue::Term(text.into()),
            occurrence: SearchOccurrence::Optional,
        }
    }

    fn group(children: Vec<Self>) -> Self {
        let inner = Self::list(children).with_occurrence(SearchOccurrence::Alternative);
        Self::list(vec![inner]).with_occurrence(SearchOccurrence::Alternative)
    }

    fn with_occurrence(mut self, occurrence: SearchOccurrence) -> Self {
        self.occurrence = occurrence;
        self
    }
    pub fn is_term(&self) -> bool {
        matches!(self.value, SearchValue::Term(_))
    }

    pub fn text(&self) -> &str {
        match &self.value {
            SearchValue::Term(text) => text,
            SearchValue::List(_) => "",
        }
    }

    pub fn children(&self) -> &[Self] {
        match &self.value {
            SearchValue::List(children) => children,
            SearchValue::Term(_) => &[],
        }
    }

    pub fn occurrence(&self) -> SearchOccurrence {
        self.occurrence
    }

}

peg::parser! {
    grammar search() for str {
        // Tabs inside a token remain part of it, matching the existing search tokenizer.
        rule separator() = ([' '|'\n'] / "\t"+ [' '|'\n']) [' '|'\t'|'\n']*
            / "\t"+ &(['"'|'*'|'('|')'|'+'|'-'|'<'|'>'|'~'|'@'] / ![_])
            / "\""
        rule _() = separator()*
        rule depth(level: usize) = {? if level < MAX_DEPTH { Ok(()) } else { Err("search expression depth below 128 levels") } }
        rule terms(level: usize) -> Vec<SearchNode> = values:(value:expression(level) _ { value })* {
            values.into_iter().flatten().collect()
        }
        rule expression(level: usize) -> Option<SearchNode> = depth(level)
            prefix:("+" { SearchOccurrence::Required } / "-" { SearchOccurrence::Excluded })? _
            value:("(" _ values:terms(level+1) ")" {
                if values.is_empty() { None }
                else { Some(SearchNode::group(values)) }
            } / text:$([^'"'|' '|'\n'|'*'|'('|')'|'+'|'-'|'<'|'>'|'~'|'@']+) {
                Some(SearchNode::term(text))
            }) {
                value.map(|value| match prefix {
                    Some(occurrence) => value.with_occurrence(occurrence),
                    None => value,
                })
            }
        pub rule query() -> Vec<SearchNode> = _ values:terms(0) { values }
    }
}

pub fn parse_search_query(input: &[u8]) -> Option<SearchNode> {
    let text = std::str::from_utf8(input).ok()?;
    search::query(text).ok().map(SearchNode::list)
}

enum Instruction {
    Read {
        slot: usize,
        occurrence: SearchOccurrence,
    },
    Reduce {
        count: usize,
        occurrence: SearchOccurrence,
    },
}

#[derive(Default)]
pub struct ScoreProgram {
    instructions: Vec<Instruction>,
}

impl ScoreProgram {
    fn emit(
        &mut self,
        node: SearchNode,
        slots: &mut HashMap<String, usize>,
        terms: &mut Vec<String>,
        duplicates: &mut bool,
    ) {
        let occurrence = node.occurrence;
        match node.value {
            SearchValue::Term(text) => {
                let slot = match slots.entry(text) {
                    Entry::Occupied(existing) => {
                        *duplicates = true;
                        *existing.get()
                    }
                    Entry::Vacant(vacant) => {
                        let slot = terms.len();
                        terms.push(vacant.key().clone());
                        vacant.insert(slot);
                        slot
                    }
                };
                self.instructions
                    .push(Instruction::Read { slot, occurrence });
            }
            SearchValue::List(children) => {
                let count = children.len();
                for child in children {
                    self.emit(child, slots, terms, duplicates);
                }
                self.instructions
                    .push(Instruction::Reduce { count, occurrence });
            }
        }
    }

    fn bind_slots(&mut self, slot_by_term: &[usize]) -> bool {
        for instruction in &mut self.instructions {
            if let Instruction::Read { slot, .. } = instruction {
                let Some(&bound) = slot_by_term.get(*slot) else {
                    return false;
                };
                *slot = bound;
            }
        }
        true
    }

    fn evaluate(&self, relevance: &[f64], result: &mut f64) -> bool {
        let mut values = Vec::new();
        for op in &self.instructions {
            match *op {
                Instruction::Read { slot, occurrence } => {
                    let Some(&value) = relevance.get(slot) else {
                        return false;
                    };
                    values.push((occurrence, value));
                }
                Instruction::Reduce { count, occurrence } => {
                    let start = values.len() - count;
                    let mut sum = 0.;
                    let mut required_missing = false;
                    let mut excluded = false;
                    let mut alternative = false;
                    for (flag, value) in values.drain(start..) {
                        match flag {
                            SearchOccurrence::Required => {
                                required_missing |= value <= 0. || value.is_nan()
                            }
                            SearchOccurrence::Excluded => {
                                excluded |= value > 0.;
                                continue;
                            }
                            SearchOccurrence::Alternative => {
                                alternative |= value > 0. || value.is_nan()
                            }
                            SearchOccurrence::Optional => (),
                        }
                        if value > 0. || value.is_nan() {
                            sum += value;
                        }
                    }
                    let value = if !alternative && (excluded || required_missing) {
                        -1.
                    } else {
                        sum
                    };
                    values.push((occurrence, value));
                }
            }
        }
        if let [(_, value)] = values.as_slice() {
            *result = *value;
            true
        } else {
            false
        }
    }
}

pub struct CompiledQuery {
    pub terms: Vec<String>,
    pub program: ScoreProgram,
    pub duplicates: bool,
    pub valid: bool,
}

pub fn compile_query(input: &[u8]) -> CompiledQuery {
    let mut result = CompiledQuery {
        terms: Vec::new(),
        program: ScoreProgram::default(),
        duplicates: false,
        valid: false,
    };
    if let Some(root) = parse_search_query(input) {
        result.valid = true;
        result.program.emit(
            root,
            &mut HashMap::new(),
            &mut result.terms,
            &mut result.duplicates,
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_scores_follow_groups_and_collation_slots() {
        let mut query = compile_query(b"+bird -cat bird");
        assert!(query.valid && query.duplicates);
        assert_eq!(query.terms, ["bird", "cat"]);
        assert!(query.program.bind_slots(&[1, 0]));
        let mut value = 0.;
        for (scores, expected) in [([0., 2.], 4.), ([1., 2.], -1.), ([0., 0.], -1.)] {
            assert!(query.program.evaluate(&scores, &mut value));
            assert_eq!(value, expected);
        }
        assert!(!query.program.evaluate(&[0.], &mut value));
        let nested = compile_query(b"(a b) -c");
        assert!(nested.program.evaluate(&[2., 3., 1.], &mut value));
        assert_eq!(value, 5.);
        assert!(!compile_query(b"(a").valid);
        assert!(compile_query(b"()").terms.is_empty());
    }
}
