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

//! JSONB GIN terms shared by index maintenance and query extraction.
//! All terms are necessary conditions. Structure and hash collisions are
//! resolved by rechecking the original predicate against the heap row.
use super::jsonpath::program::{Access, Node as Expr, Op, Program};
use super::{containment::normalized, jsonb::Node, unquote, Error};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Ops,
    Path,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Token(Vec<u8>),
    Hash(i32),
}

// Sort ordinary scalar terms before field names. A name commonly occurs
// in every row, whereas a value can narrow subsequent probes to a few IDs.
const STRING: u8 = 1;
const NUMBER: u8 = 2;
const BOOL: u8 = 3;
const NULL: u8 = 4;
const KEY: u8 = 5;
const HASHED: u8 = 0x80;
const ROOT: u32 = 2166136261;

fn hash(state: u32, bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .fold(state, |h, b| (h ^ u32::from(*b)).wrapping_mul(16777619))
}

// Object names cannot contain NUL. Array subscripts do not participate in
// containment, so descending into an array leaves the path unchanged.
fn field(path: u32, name: &str) -> u32 {
    hash(hash(path, name.as_bytes()), &[0])
}

fn token(tag: u8, text: &str) -> Key {
    if text.len() > 125 {
        let mut bytes = vec![tag | HASHED];
        bytes.extend_from_slice(&hash(ROOT, text.as_bytes()).to_be_bytes());
        return Key::Token(bytes);
    }
    let mut bytes = Vec::with_capacity(1 + text.len());
    bytes.push(tag);
    bytes.extend_from_slice(text.as_bytes());
    Key::Token(bytes)
}

impl Class {
    fn scalar(self, path: u32, raw: &str, element: bool) -> Result<Key, Error> {
        let value = normalized(raw);
        if self == Self::Path {
            return Ok(Key::Hash(hash(path, value.as_bytes()) as i32));
        }
        Ok(match value.as_bytes().first() {
            Some(b'"') => token(if element { KEY } else { STRING }, &unquote(value)?),
            Some(b'n') => token(NULL, ""),
            Some(b't' | b'f') => token(BOOL, value),
            _ => token(NUMBER, value),
        })
    }

    pub fn entries(self, data: &[u8]) -> Result<Vec<Key>, Error> {
        let root = Node::root(data)?;
        // A top-level scalar behaves like an element of a virtual array.
        if let Some(raw) = root.scalar()? {
            return Ok(vec![self.scalar(ROOT, raw, true)?]);
        }
        let mut keys = Vec::new();
        let mut stack = vec![(root, 0, ROOT)];
        while let Some((container, next, path)) = stack.last_mut() {
            if *next == container.count() {
                stack.pop();
                continue;
            }
            let index = *next;
            *next += 1;
            let mut prefix = *path;
            let array = container.kind() == "array";
            if !array {
                let name = container.key(index)?;
                match self {
                    Self::Ops => keys.push(token(KEY, name)),
                    Self::Path => prefix = field(prefix, name),
                }
            }
            let child = container.child(index)?;
            if let Some(raw) = child.scalar()? {
                keys.push(self.scalar(prefix, raw, array)?);
            } else {
                stack.push((child, 0, prefix));
            }
        }
        keys.sort_unstable();
        keys.dedup();
        Ok(keys)
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub enum Query {
    Term(Key),
    All(Vec<Self>),
    Any(Vec<Self>),
}

impl Query {
    fn group(mut terms: Vec<Self>, all: bool) -> Option<Self> {
        terms.sort_unstable();
        terms.dedup();
        if terms.len() < 2 {
            return terms.pop();
        }
        Some(if all {
            Self::All(terms)
        } else {
            Self::Any(terms)
        })
    }
}

impl Class {
    pub fn containment(self, data: &[u8]) -> Option<Query> {
        let mut terms = self
            .entries(data)
            .ok()?
            .into_iter()
            .map(Query::Term)
            .collect::<Vec<_>>();
        match terms.len() {
            0 | 1 => terms.pop(),
            _ => Some(Query::All(terms)),
        }
    }

    pub fn existence<'a>(self, keys: impl Iterator<Item = &'a str>, all: bool) -> Option<Query> {
        if self != Self::Ops {
            return None;
        }
        Query::group(
            keys.map(|name| Query::Term(token(KEY, name))).collect(),
            all,
        )
    }

    pub fn path(self, program: &[u8], exists: bool) -> Option<Query> {
        let root = Program::read(program).ok()?.expr;
        if exists {
            self.chain(root, &[], None, 0)
        } else {
            self.predicate(root, &[], 0)
        }
    }

    // An unknown conjunct can be left for recheck. An unknown disjunct could
    // match a row with no posting at all, so the whole disjunction is unsafe.
    fn predicate<'a>(self, expr: Expr<'a>, prefix: &[&'a str], depth: usize) -> Option<Query> {
        if depth >= 96 {
            return None;
        }
        let child = |node| self.predicate(node, prefix, depth + 1);
        match expr.read().ok()? {
            Op::Binary("&&", a, b) => {
                Query::group([child(a), child(b)].into_iter().flatten().collect(), true)
            }
            Op::Binary("||", a, b) => Query::group(vec![child(a)?, child(b)?], false),
            Op::Unary("exists", path) => self.chain(path, prefix, None, depth + 1),
            Op::Binary("==", a, b) => match (a.read().ok()?, b.read().ok()?) {
                (Op::Literal(value), _) => self.chain(b, prefix, Some(value), depth + 1),
                (_, Op::Literal(value)) => self.chain(a, prefix, Some(value), depth + 1),
                _ => None,
            },
            _ => None,
        }
    }

    // @? and exists() test for an item, even if the item is false. Only a
    // filter on the chain can make its predicate necessary for existence.
    fn chain<'a>(
        self,
        expr: Expr<'a>,
        prefix: &[&'a str],
        literal: Option<&str>,
        depth: usize,
    ) -> Option<Query> {
        let (base, mut steps) = match expr.read().ok()? {
            Op::Chain(base, steps) => (base, Some(steps)),
            _ => (expr, None),
        };
        let mut names = match base.read().ok()? {
            Op::Current => prefix.to_vec(),
            Op::Root => Vec::new(),
            _ => return None,
        };
        let mut terms = Vec::new();
        while let Some(list) = steps {
            let Some((step, tail)) = list.split_first().ok()? else {
                break;
            };
            match step {
                Access::Field(name) => names.push(name),
                Access::Elements | Access::Index(_) => {}
                Access::Fields | Access::Descend(..) if self == Self::Ops => {}
                Access::Filter(test) => terms.extend(self.predicate(test, &names, depth + 1)),
                // A method can synthesize a new value. Only earlier filters
                // still constrain the original document.
                _ => return Query::group(terms, true),
            }
            steps = Some(tail);
        }
        if let Some(raw) = literal {
            let mut path = ROOT;
            for name in names {
                match self {
                    Self::Ops => terms.push(Query::Term(token(KEY, name))),
                    Self::Path => path = field(path, name),
                }
            }
            let value = Query::Term(self.scalar(path, raw, false).ok()?);
            if self == Self::Ops && raw.starts_with('"') {
                // Lax unwrapping can reach either a field or an array element.
                terms.push(Query::Any(vec![
                    value,
                    Query::Term(self.scalar(path, raw, true).ok()?),
                ]));
            } else {
                terms.push(value);
            }
        }
        Query::group(terms, true)
    }
}
