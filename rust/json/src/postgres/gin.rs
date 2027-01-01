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
//! Terms identify candidates. A separate bounded witness can prove a scalar
//! match. Anything it cannot prove still requires the original predicate.
use super::jsonpath::program::{Access, Node as Expr, Op, Program};
use super::{containment::normalized, jsonb::Node, unquote, Error};
use smallvec::{smallvec, SmallVec};

// Most terms are small field names or numeric tokens. Keep their bytes
// inline until the row codec appends the locator. Longer terms can spill.
type Token = SmallVec<[u8; 16]>;
type Witness = SmallVec<[u8; MAX_WITNESS]>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Ops,
    Path,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Token(Token),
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

fn token_bytes(tag: u8, text: &str, suffix: &[u8]) -> Token {
    let len = if text.len() > 125 { 4 } else { text.len() };
    let mut bytes = Token::with_capacity(1 + len + suffix.len());
    if text.len() > 125 {
        bytes.push(tag | HASHED);
        bytes.extend_from_slice(&hash(ROOT, text.as_bytes()).to_be_bytes());
    } else {
        bytes.push(tag);
        bytes.extend_from_slice(text.as_bytes());
    }
    bytes.extend_from_slice(suffix);
    bytes
}

fn token(tag: u8, text: &str) -> Key {
    Key::Token(token_bytes(tag, text, &[]))
}

// The low 16 bits are only a hint. A collision always goes through heap
// recheck. The delimiter keeps the range for 7 separate from 70.
fn member_token(value: &str, member: u16) -> Token {
    let (tag, text) = match value.as_bytes().first() {
        Some(b'n') => (NULL, ""),
        Some(b't' | b'f') => (BOOL, value),
        _ => (NUMBER, value),
    };
    let [hi, lo] = member.to_be_bytes();
    token_bytes(tag, text, &[0, hi, lo])
}

impl Class {
    fn scalar(self, path: u32, raw: &str, element: bool) -> Result<Key, Error> {
        let value = normalized(raw);
        if self == Self::Path {
            return Ok(Key::Hash(hash(path, value.as_bytes()) as i32));
        }
        // Array strings share the key namespace for existence queries.
        if value.starts_with('"') {
            return Ok(token(if element { KEY } else { STRING }, &unquote(value)?));
        }
        Ok(Key::Token(member_token(value, path as u16)))
    }

    pub fn entries(self, data: &[u8]) -> Result<Vec<Key>, Error> {
        let mut keys = Vec::new();
        self.visit(data, false, |key, _| keys.push(key))?;
        keys.sort_unstable();
        keys.dedup();
        Ok(keys)
    }

    /// Emit terms in document order. Repeated terms may have different
    /// witnesses. Keeping any one is safe since a mismatch only means recheck.
    pub fn visit(
        self,
        data: &[u8],
        cover: bool,
        emit: impl FnMut(Key, Option<&[u8]>),
    ) -> Result<(), Error> {
        self.walk(data, cover, emit).map(drop)
    }

    /// Only nonempty object subtrees can be proved by their scalar leaves.
    /// Empty objects and arrays impose constraints with no scalar witness.
    fn walk(
        self,
        data: &[u8],
        cover: bool,
        mut emit: impl FnMut(Key, Option<&[u8]>),
    ) -> Result<bool, Error> {
        let root = Node::root(data)?;
        let mut complete = cover && root.kind() == "object" && root.count() != 0;
        if let Some(raw) = root.scalar()? {
            emit(self.scalar(ROOT, raw, true)?, None);
            return Ok(false);
        }
        let mut path = Witness::new();
        let mut stack: SmallVec<[_; 3]> = smallvec![(root, 0, ROOT, cover.then_some(0))];
        while let Some((container, next, prefix, length)) = stack.last_mut() {
            if *next == container.count() {
                stack.pop();
                continue;
            }
            let index = *next;
            *next += 1;
            let mut prefix = *prefix;
            let array = container.kind() == "array";
            // Array steps, including implicit lax unwrapping, require the
            // evaluator. Never let a descendant regain a lost path prefix.
            let mut child_length = None;
            if !array {
                let name = container.key(index)?;
                match self {
                    Self::Ops => {
                        emit(token(KEY, name), None);
                        prefix = field(ROOT, name);
                    }
                    Self::Path => prefix = field(prefix, name),
                }
                if let Some(n) = *length {
                    path.truncate(n);
                    child_length = push_name(&mut path, name);
                }
            }
            let child = container.child(index)?;
            if let Some(raw) = child.scalar()? {
                let witness = child_length.and_then(|_| finish_path(&mut path, raw));
                complete &= witness.is_some();
                emit(self.scalar(prefix, raw, array)?, witness);
            } else {
                complete &= child.kind() == "object" && child.count() != 0;
                stack.push((child, 0, prefix, child_length));
            }
        }
        Ok(complete)
    }

    /// Each witness binds its full path, including every ancestor key. In a
    /// JSONB object keys are unique, so proving all leaves on the same row
    /// also proves the corresponding hierarchy of nonempty objects.
    pub fn containment_proofs(self, data: &[u8], limit: usize) -> Option<Vec<Proof>> {
        let mut proofs = Vec::new();
        let mut overflow = false;
        let complete = self
            .walk(data, true, |key, witness| {
                if let Some(bytes) = witness {
                    if proofs.len() < limit {
                        proofs.push(Proof {
                            key,
                            witness: bytes.into(),
                        });
                    } else {
                        overflow = true;
                    }
                }
            })
            .ok()?;
        // Start with a leaf which may carry the root fields too.
        if let Some(index) = proofs.iter().position(|p| nested(&p.witness)) {
            proofs.swap(0, index);
        }
        (complete && !overflow).then_some(proofs)
    }
}

pub struct Proof {
    pub key: Key,
    pub witness: Box<[u8]>,
}

// A short exact path followed by a typed JSON scalar. JSONB keys exclude
// NUL and scalars use JSON escapes, so component boundaries are unambiguous.
// This limit is a storage policy, independent of the term hashing threshold.
const MAX_WITNESS: usize = 64;

// Raw JSON and decoded keys are UTF-8, so this separator cannot occur
// inside a witness. The extra bytes are budgeted across the whole row.
const SEPARATOR: u8 = 0xff;
const EXTRA: usize = 32;

fn nested(witness: &[u8]) -> bool {
    witness.iter().filter(|&&b| b == 0).nth(1).is_some()
}

/// Collect short root attributes once, then share them with nested leaves
/// in document order. Never amplify a wide object across all of its leaves.
#[derive(Default)]
pub struct RootFields {
    bytes: [u8; EXTRA],
    len: usize,
    used: usize,
}

impl RootFields {
    pub fn record(&mut self, witness: &[u8]) {
        let end = self.len + 1 + witness.len();
        if end <= EXTRA && !nested(witness) {
            self.bytes[self.len] = SEPARATOR;
            self.bytes[self.len + 1..end].copy_from_slice(witness);
            self.len = end;
        }
    }

    pub fn attach(&mut self, payload: &mut Vec<u8>) {
        if self.len == 0
            || self.used + self.len > EXTRA
            || payload.len() + self.len > MAX_WITNESS
            || !nested(payload)
        {
            return;
        }
        payload.extend_from_slice(&self.bytes[..self.len]);
        self.used += self.len;
    }
}

/// Match complete fields only. Hash equality and byte prefixes are insufficient.
pub fn proves(payload: &[u8], witness: &[u8]) -> bool {
    payload == witness
        || (payload.len() > witness.len()
            && payload
                .split(|&b| b == SEPARATOR)
                .any(|part| part == witness))
}

/// In an object-only containment query, a different scalar on the
/// *same complete path* rules out a match. Missing evidence says nothing:
/// a field may have been omitted to stay within the payload budget.
pub fn contains_field(payload: &[u8], witness: &[u8]) -> Option<bool> {
    let boundary = |field: &[u8]| field.iter().rposition(|&b| b == 0);
    let end = boundary(witness)?;
    for field in payload.split(|&b| b == SEPARATOR) {
        if field == witness {
            return Some(true);
        }
        if field.starts_with(&witness[..=end]) && boundary(field) == Some(end) {
            return Some(false);
        }
    }
    None
}

fn push_name(path: &mut Witness, name: &str) -> Option<usize> {
    if path.len() + name.len() + 1 >= MAX_WITNESS || name.as_bytes().contains(&0) {
        return None;
    }
    path.extend_from_slice(name.as_bytes());
    path.push(0);
    Some(path.len())
}

fn finish_path<'a>(path: &'a mut Witness, raw: &str) -> Option<&'a [u8]> {
    let value = normalized(raw);
    if path.is_empty() || path.len() + value.len() > MAX_WITNESS {
        return None;
    }
    path.extend_from_slice(value.as_bytes());
    Some(path)
}

fn equality(expr: Expr<'_>) -> Option<(Expr<'_>, &str)> {
    let Op::Binary("==", a, b) = expr.read().ok()? else {
        return None;
    };
    match (a.read().ok()?, b.read().ok()?) {
        (Op::Literal(raw), _) => Some((b, raw)),
        (_, Op::Literal(raw)) => Some((a, raw)),
        _ => None,
    }
}

impl Class {
    /// Require the entire expression to follow from one object-only path.
    /// In particular, a bare predicate under @? tests for a boolean item,
    /// even when its value is false.
    pub fn path_proof(self, program: &[u8], exists: bool) -> Option<Proof> {
        let expr = Program::read(program).ok()?.expr;
        let (chain, mut literal) = if exists {
            (expr, None)
        } else {
            let (chain, value) = equality(expr)?;
            (chain, Some(value))
        };
        let Op::Chain(base, mut steps) = chain.read().ok()? else {
            return None;
        };
        if !matches!(base.read().ok()?, Op::Root) {
            return None;
        }
        let mut path = Witness::new();
        let mut prefix = ROOT;
        while let Some((step, tail)) = steps.split_first().ok()? {
            match step {
                Access::Field(name) => {
                    prefix = field(if self == Self::Path { prefix } else { ROOT }, name);
                    push_name(&mut path, name)?;
                }
                Access::Filter(test) if exists && tail.split_first().ok()?.is_none() => {
                    let (item, value) = equality(test)?;
                    if !matches!(item.read().ok()?, Op::Current) {
                        return None;
                    }
                    literal = Some(value);
                }
                _ => return None,
            }
            steps = tail;
        }
        let raw = literal?;
        // Ops needs a union of key and value tokens for lax array strings.
        if self == Self::Ops && raw.starts_with('"') {
            return None;
        }
        finish_path(&mut path, raw)?;
        Some(Proof {
            key: self.scalar(prefix, raw, false).ok()?,
            witness: path.into_boxed_slice(),
        })
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub enum Query {
    Term(Key),
    // A wildcard can bind any member, including the root array.
    Range(Token, Token),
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
    fn predicate<'a>(
        self,
        expr: Expr<'a>,
        prefix: &[Option<&'a str>],
        depth: usize,
    ) -> Option<Query> {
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
            Op::Binary("==", ..) => {
                let (chain, value) = equality(expr)?;
                self.chain(chain, prefix, Some(value), depth + 1)
            }
            _ => None,
        }
    }

    // @? and exists() test for an item, even if the item is false. Only a
    // filter on the chain can make its predicate necessary for existence.
    fn chain<'a>(
        self,
        expr: Expr<'a>,
        prefix: &[Option<&'a str>],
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
                Access::Field(name) => names.push(Some(name)),
                Access::Elements | Access::Index(_) => {}
                Access::Fields | Access::Descend(..) if self == Self::Ops => names.push(None),
                Access::Filter(test) => terms.extend(self.predicate(test, &names, depth + 1)),
                // A method can synthesize a new value. Only earlier filters
                // still constrain the original document.
                _ => return Query::group(terms, true),
            }
            steps = Some(tail);
        }
        if let Some(raw) = literal {
            if self == Self::Path {
                let mut path = ROOT;
                for name in names {
                    path = field(path, name?);
                }
                terms.push(Query::Term(self.scalar(path, raw, false).ok()?));
                return Query::group(terms, true);
            }
            if raw.starts_with('"') {
                // Lax unwrapping can reach either a field or an array element.
                terms.push(Query::Any(vec![
                    Query::Term(self.scalar(ROOT, raw, false).ok()?),
                    Query::Term(self.scalar(ROOT, raw, true).ok()?),
                ]));
            } else {
                // Only the nearest enclosing field participates. Array steps
                // preserve that field. A wildcard loses it until the next
                // explicit field, including inside a nested filter on @.
                let value = normalized(raw);
                let term = match names.pop() {
                    Some(None) => {
                        Query::Range(member_token(value, 0), member_token(value, u16::MAX))
                    }
                    name => {
                        let member = name.flatten().map_or(ROOT, |name| field(ROOT, name));
                        Query::Term(Key::Token(member_token(value, member as u16)))
                    }
                };
                terms.push(term);
            }
            terms.extend(
                names
                    .into_iter()
                    .flatten()
                    .map(|name| Query::Term(token(KEY, name))),
            );
        }
        Query::group(terms, true)
    }
}
