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

use std::sync::OnceLock;

// All built-in words are sorted as UTF-8 and group into contiguous child ranges.
#[derive(Default)]
struct Node {
    first: u32,
    end: u32,
    word: bool,
}

struct Edge {
    character: char,
    node: u32,
}

pub(super) struct Trie {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
}

impl Trie {
    pub(super) const ROOT: u32 = 0;

    fn new(data: &str) -> Self {
        let mut words: Vec<_> = data.lines().collect();
        words.sort_unstable();
        let mut trie = Self {
            nodes: vec![Node::default()],
            edges: Vec::new(),
        };
        trie.build(Self::ROOT, words.as_mut_slice());
        trie
    }

    fn build(&mut self, node: u32, mut words: &mut [&str]) {
        let word = words.first().is_some_and(|word| word.is_empty());
        if word {
            words = &mut words[1..];
        }

        let first = self.edges.len();
        let mut remaining = &*words;
        while let Some(next) = remaining.first() {
            let character = next.chars().next().unwrap();
            let end = remaining.partition_point(|word| word.starts_with(character));
            let child = self.nodes.len() as u32;
            self.nodes.push(Node::default());
            self.edges.push(Edge {
                character,
                node: child,
            });
            remaining = &remaining[end..];
        }
        let end = self.edges.len();
        self.nodes[node as usize] = Node {
            first: first as u32,
            end: end as u32,
            word,
        };

        for i in first..end {
            let edge = &self.edges[i];
            let (character, child) = (edge.character, edge.node);
            let width = character.len_utf8();
            let count = words.partition_point(|word| word.starts_with(character));
            let (branch, remaining) = words.split_at_mut(count);
            for word in &mut *branch {
                *word = &word[width..];
            }
            self.build(child, branch);
            words = remaining;
        }
    }

    pub(super) fn advance(&self, index: u32, character: char) -> Option<u32> {
        let node = &self.nodes[index as usize];
        let edges = &self.edges[node.first as usize..node.end as usize];
        edges
            .binary_search_by_key(&character, |edge| edge.character)
            .ok()
            .map(|i| edges[i].node)
    }

    pub(super) fn is_word(&self, index: u32) -> bool {
        self.nodes[index as usize].word
    }
}

pub(super) struct Dictionaries {
    pub(super) main: Trie,
    pub(super) quantifiers: Trie,
}

pub(super) fn built_in() -> &'static Dictionaries {
    static DICTIONARIES: OnceLock<Dictionaries> = OnceLock::new();
    DICTIONARIES.get_or_init(|| Dictionaries {
        main: Trie::new(include_str!("../data/ik-main.txt")),
        quantifiers: Trie::new(include_str!("../data/ik-quantifiers.txt")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_word_is_reachable() {
        for (data, trie) in [
            (include_str!("../data/ik-main.txt"), &built_in().main),
            (
                include_str!("../data/ik-quantifiers.txt"),
                &built_in().quantifiers,
            ),
        ] {
            for word in data.lines() {
                let node = word
                    .chars()
                    .try_fold(Trie::ROOT, |node, ch| trie.advance(node, ch));
                assert!(node.is_some_and(|node| trie.is_word(node)), "{word}");
            }
        }
    }
}
