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

//! Evaluate steps over sequences. SQL/JSON unknown, an empty sequence and a
//! JSON null item have different meanings for the two PostgreSQL operators.
use super::*;
use std::cell::Cell;
use std::cmp::Ordering;

#[derive(Clone)]
enum Node<'a> {
    Doc(&'a Item<'a>),
    Scalar(String),
}

impl<'a> Node<'a> {
    fn raw(&self) -> Option<&str> {
        match self {
            Self::Doc(Item::Scalar(text)) => Some(text),
            Self::Scalar(text) => Some(text),
            _ => None,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Doc(Item::Array(_)) => "array",
            Self::Doc(Item::Object(_)) => "object",
            _ => match self.raw().unwrap_or("").as_bytes().first() {
                Some(b'n') => "null",
                Some(b't' | b'f') => "boolean",
                Some(b'"') => "string",
                _ => "number",
            },
        }
    }

    fn apply(&self, method: ItemMethod, lax: bool) -> Option<Self> {
        let result = match method {
            ItemMethod::Type => format!("\"{}\"", self.kind()),
            ItemMethod::Size => match self {
                Self::Doc(Item::Array(items)) => items.len().to_string(),
                _ if lax => "1".into(),
                _ => return None,
            },
            ItemMethod::Double => {
                let number = if self.kind() == "string" {
                    serde_json::from_str::<String>(self.raw()?).ok()?
                } else {
                    self.raw()?.to_owned()
                };
                let f = number.parse::<f64>().ok()?;
                if !f.is_finite() {
                    return None;
                }
                f.to_string()
            }
            ItemMethod::Abs if self.kind() == "number" => {
                self.raw()?.trim_start_matches('-').into()
            }
            ItemMethod::Floor | ItemMethod::Ceiling if self.kind() == "number" => {
                let n = self.raw()?;
                let (whole, fraction) = n.split_once('.').unwrap_or((n, ""));
                if fraction.bytes().any(|b| b != b'0')
                    && (n.starts_with('-') == (method == ItemMethod::Floor))
                {
                    let mut digits = whole.trim_start_matches('-').as_bytes().to_vec();
                    let mut carry = true;
                    for digit in digits.iter_mut().rev() {
                        if *digit == b'9' {
                            *digit = b'0';
                        } else {
                            *digit += 1;
                            carry = false;
                            break;
                        }
                    }
                    if carry {
                        digits.insert(0, b'1');
                    }
                    if n.starts_with('-') {
                        digits.insert(0, b'-');
                    }
                    String::from_utf8(digits).ok()?
                } else {
                    super::super::normalize(whole).ok()?
                }
            }
            _ => return None,
        };
        Some(Self::Scalar(result))
    }
}

fn compare(op: Comparison, left: &Node<'_>, right: &Node<'_>) -> Option<bool> {
    if left.kind() != right.kind() {
        return (left.kind() == "null" || right.kind() == "null")
            .then_some(op == Comparison::NotEqual);
    }
    let (a, b) = (left.raw()?, right.raw()?);
    if op == Comparison::StartsWith && left.kind() == "string" {
        return Some(
            serde_json::from_str::<String>(a)
                .ok()?
                .starts_with(&serde_json::from_str::<String>(b).ok()?),
        );
    }
    let ord = super::super::compare(a, b).ok()?;
    Some(match op {
        Comparison::Equal => ord == Ordering::Equal,
        Comparison::NotEqual => ord != Ordering::Equal,
        Comparison::Less => ord.is_lt(),
        Comparison::LessEqual => ord.is_le(),
        Comparison::Greater => ord.is_gt(),
        Comparison::GreaterEqual => ord.is_ge(),
        _ => return None,
    })
}

/// Structural path errors may yield SQL unknown. Statement limits and
/// cancellation must escape even if they occur inside a predicate.
#[derive(Debug)]
pub enum EvaluationError<E> {
    InvalidPath,
    Input(Error),
    MemoryLimit,
    Interrupted(E),
}

type Outcome<T, E> = Result<T, EvaluationError<E>>;

struct Context<'a, 'c, E> {
    root: Node<'a>,
    lax: bool,
    deduplicate: bool,
    variables: Option<&'a Item<'a>>,
    available: Cell<usize>,
    iterations: Cell<usize>,
    check: &'c dyn Fn() -> Result<(), E>,
}

// The two Boolean operators observe emptiness, singleton values and whether
// there was more than one result. No supported step observes a sequence
// position (array subscripts address an individual JSON array). A run of the
// same item can therefore flow through subsequent steps just once.
struct Entry<'a> {
    node: Node<'a>,
    repeated: bool,
}

struct Sequence<'a, 'c, E> {
    context: &'c Context<'a, 'c, E>,
    entries: Vec<Entry<'a>>,
    terminal: bool,
    reserved: usize,
}

impl<E> Drop for Sequence<'_, '_, E> {
    fn drop(&mut self) {
        let available = &self.context.available;
        available.set(available.get() + self.reserved);
    }
}

impl<'a, E> Sequence<'a, '_, E> {
    fn push(&mut self, node: Node<'a>, repeated: bool) -> Outcome<(), E> {
        self.context.poll()?;
        if let Some(last) = self
            .entries
            .last_mut()
            .filter(|_| self.context.deduplicate)
        {
            // At the final step only the first value and cardinality matter.
            // Keep visiting later inputs for strict-mode errors.
            if self.terminal
                || match (&last.node, &node) {
                    (Node::Doc(a), Node::Doc(b)) => std::ptr::eq(*a, *b),
                    (Node::Scalar(a), Node::Scalar(b)) => a == b,
                    _ => false,
                }
            {
                last.repeated = true;
                return Ok(());
            }
        }

        // Charge both live sides of a step, nested filters, and both sides
        // of a comparison against the same budget. Reserve before growing.
        let payload = match &node {
            Node::Doc(_) => 0,
            Node::Scalar(s) => s.capacity(),
        };
        let available = self
            .context
            .available
            .get()
            .checked_sub(payload)
            .ok_or(EvaluationError::MemoryLimit)?;
        let capacity = self.entries.capacity();
        if self.entries.len() == capacity {
            let grow = capacity.max(1).min(available / size_of::<Entry<'a>>());
            if grow == 0 {
                return Err(EvaluationError::MemoryLimit);
            }
            self.entries
                .try_reserve_exact(grow)
                .map_err(|_| EvaluationError::MemoryLimit)?;
        }
        let bytes = (self.entries.capacity() - capacity) * size_of::<Entry<'a>>();
        self.context.available.set(
            available
                .checked_sub(bytes)
                .ok_or(EvaluationError::MemoryLimit)?,
        );
        self.reserved += bytes + payload;
        self.entries.push(Entry { node, repeated });
        Ok(())
    }

    fn unwrap_arrays(self) -> Outcome<Self, E> {
        if !self
            .entries
            .iter()
            .any(|e| matches!(e.node, Node::Doc(Item::Array(_))))
        {
            return Ok(self);
        }
        let mut out = self.context.sequence(false);
        for entry in &self.entries {
            self.context.poll()?;
            match &entry.node {
                Node::Doc(Item::Array(items)) => {
                    for item in items {
                        out.push(Node::Doc(item), entry.repeated)?;
                    }
                }
                node => out.push(node.clone(), entry.repeated)?,
            }
        }
        Ok(out)
    }

    fn descendants(&mut self, node: Node<'a>, repeated: bool) -> Outcome<(), E> {
        self.push(node.clone(), repeated)?;
        match node {
            Node::Doc(Item::Array(values)) => {
                for item in values {
                    self.descendants(Node::Doc(item), repeated)?;
                }
            }
            Node::Doc(Item::Object(fields)) => {
                for item in fields.values() {
                    self.descendants(Node::Doc(item), repeated)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn select(&mut self, entry: &Entry<'a>, selectors: &[ArraySelector]) -> Outcome<bool, E> {
        let array = match &entry.node {
            Node::Doc(Item::Array(items)) => Some(items),
            _ if self.context.lax => None,
            _ => return Ok(false),
        };
        let length = array.map_or(1, Vec::len) as i128;
        let resolve = |index: ArrayIndex| {
            if index.from_end {
                length - 1 - i128::from(index.value)
            } else {
                i128::from(index.value)
            }
        };
        for selector in selectors {
            self.context.poll()?;
            let (lo, hi) = match *selector {
                ArraySelector::Cell(index) => (resolve(index), resolve(index)),
                ArraySelector::Range(start, end) => (resolve(start), resolve(end)),
            };
            if !self.context.lax && (lo < 0 || hi >= length || lo > hi) {
                return Ok(false);
            }
            for i in lo.max(0)..=hi.min(length - 1) {
                let item = match array {
                    Some(items) => Node::Doc(&items[i as usize]),
                    None => entry.node.clone(),
                };
                self.push(item, entry.repeated)?;
            }
        }
        Ok(true)
    }
}

impl<'a, E> Context<'a, '_, E> {
    fn poll(&self) -> Outcome<(), E> {
        let i = self.iterations.get();
        self.iterations.set(i.wrapping_add(1));
        if i.is_multiple_of(64) {
            (self.check)().map_err(EvaluationError::Interrupted)?;
        }
        Ok(())
    }

    fn sequence(&self, terminal: bool) -> Sequence<'a, '_, E> {
        Sequence {
            context: self,
            entries: Vec::new(),
            terminal,
            reserved: 0,
        }
    }

    fn walk(
        &self,
        path: &SqlPath,
        current: &Node<'a>,
        terminal: bool,
    ) -> Outcome<Option<Sequence<'a, '_, E>>, E> {
        let mut sequence = self.sequence(false);
        let start = match path.root() {
            PathRoot::Root => &self.root,
            PathRoot::Current => current,
        };
        sequence.push(start.clone(), false)?;
        for (index, step) in path.steps().iter().enumerate() {
            if self.lax
                && matches!(
                    step,
                    Step::Member(_)
                        | Step::MemberWildcard
                        | Step::Filter(_)
                        | Step::Method(
                            ItemMethod::Abs
                                | ItemMethod::Ceiling
                                | ItemMethod::Floor
                                | ItemMethod::Double
                        )
                )
            {
                sequence = sequence.unwrap_arrays()?;
            }
            let mut out = self.sequence(terminal && index + 1 == path.steps().len());
            for entry in &sequence.entries {
                self.poll()?;
                let repeated = entry.repeated;
                let node = &entry.node;
                match (step, node) {
                    (Step::Member(key), Node::Doc(Item::Object(fields))) => {
                        if let Some(value) = fields.get(key) {
                            out.push(Node::Doc(value), repeated)?;
                        } else if !self.lax {
                            return Ok(None);
                        }
                    }
                    (Step::MemberWildcard, Node::Doc(Item::Object(fields))) => {
                        for value in fields.values() {
                            out.push(Node::Doc(value), repeated)?;
                        }
                    }
                    (Step::ArrayWildcard, Node::Doc(Item::Array(items))) => {
                        for item in items {
                            out.push(Node::Doc(item), repeated)?;
                        }
                    }
                    (Step::ArrayWildcard, _) if self.lax => out.push(node.clone(), repeated)?,
                    (Step::Array(selectors), _) => {
                        if !out.select(entry, selectors)? {
                            return Ok(None);
                        }
                    }
                    (Step::Descendant, _) => out.descendants(node.clone(), repeated)?,
                    (Step::Method(method), _) => {
                        let Some(result) = node.apply(*method, self.lax) else {
                            return Ok(None);
                        };
                        out.push(result, repeated)?;
                    }
                    (Step::Filter(test), _) => {
                        if self.test(test, node)? == Some(true) {
                            out.push(node.clone(), repeated)?;
                        }
                    }
                    _ if !self.lax => return Ok(None),
                    _ => {}
                }
            }
            sequence = out;
        }
        Ok(Some(sequence))
    }

    fn operand(&self, op: &Operand, current: &Node<'a>) -> Outcome<Option<Sequence<'a, '_, E>>, E> {
        let nodes = match op {
            Operand::Path(path) => {
                let Some(nodes) = self.walk(path, current, false)? else {
                    return Ok(None);
                };
                nodes
            }
            Operand::Literal(value) | Operand::Method(value, _) => {
                let mut node = Node::Scalar(literal(value).map_err(EvaluationError::Input)?);
                if let Operand::Method(_, method) = op {
                    let Some(result) = node.apply(*method, self.lax) else {
                        return Ok(None);
                    };
                    node = result;
                }
                let mut nodes = self.sequence(false);
                nodes.push(node, false)?;
                nodes
            }
            Operand::Variable(name) => {
                let Some(Item::Object(vars)) = self.variables else {
                    return Ok(None);
                };
                let value = vars.get(name).ok_or(EvaluationError::InvalidPath)?;
                let mut nodes = self.sequence(false);
                nodes.push(Node::Doc(value), false)?;
                nodes
            }
        };
        Ok(Some(if self.lax {
            nodes.unwrap_arrays()?
        } else {
            nodes
        }))
    }

    fn test(&self, test: &Predicate, current: &Node<'a>) -> Outcome<Option<bool>, E> {
        Ok(match test {
            Predicate::Or(a, b) | Predicate::And(a, b) => {
                let stop = matches!(test, Predicate::Or(..));
                let left = self.test(a, current)?;
                if left == Some(stop) {
                    return Ok(left);
                }
                let right = self.test(b, current)?;
                if right == Some(stop) {
                    right
                } else {
                    left.and(right)
                }
            }
            Predicate::Not(p) => self.test(p, current)?.map(|v| !v),
            Predicate::Exists(path, negated) => self
                .walk(path, current, true)?
                .map(|s| s.entries.is_empty() == *negated),
            Predicate::Compare(op, left, right) => {
                let Some(lhs) = self.operand(left, current)? else {
                    return Ok(None);
                };
                let Some(rhs) = self.operand(right, current)? else {
                    return Ok(None);
                };
                let mut result = Some(false);
                for a in &lhs.entries {
                    for b in &rhs.entries {
                        self.poll()?;
                        match compare(*op, &a.node, &b.node) {
                            Some(true) if self.lax => return Ok(Some(true)),
                            Some(true) => result = Some(true),
                            None if !self.lax => return Ok(None),
                            None => result = None,
                            _ => {}
                        }
                    }
                }
                result
            }
        })
    }
}

pub fn query_array<E>(
    document: &str,
    path: &str,
    variables: &str,
    silent: bool,
    memory_budget_bytes: usize,
    check: impl Fn() -> Result<(), E>,
) -> Outcome<String, E> {
    check().map_err(EvaluationError::Interrupted)?;
    let (lax, expr) = parse_postgres(path.as_bytes()).map_err(|_| EvaluationError::InvalidPath)?;
    fn parse(input: &str) -> Result<Item<'_>, Error> {
        Item::parse_value(serde_json::from_str(input)?, 0, true)
    }
    let root = parse(document).map_err(EvaluationError::Input)?;
    let vars = parse(variables).map_err(EvaluationError::Input)?;
    if !matches!(vars, Item::Object(_)) {
        return Err(EvaluationError::InvalidPath);
    }
    let context = Context {
        root: Node::Doc(&root),
        deduplicate: false,
        variables: Some(&vars),
        lax,
        available: Cell::new(memory_budget_bytes),
        iterations: Cell::new(0),
        check: &check,
    };
    let mut output = String::from("[");
    match expr {
        Expression::Predicate(test) => {
            output.push_str(match context.test(&test, &context.root)? {
                Some(true) => "true",
                Some(false) => "false",
                None => "null",
            })
        }
        Expression::Path(path) => {
            let Some(nodes) = context.walk(&path, &context.root, false)? else {
                return if silent {
                    Ok("[]".into())
                } else {
                    Err(EvaluationError::InvalidPath)
                };
            };
            for (index, entry) in nodes.entries.iter().enumerate() {
                context.poll()?;
                if index != 0 {
                    output.push_str(", ");
                }
                match &entry.node {
                    Node::Scalar(value) => output.push_str(value),
                    Node::Doc(item) => item
                        .write_json(&mut output)
                        .map_err(EvaluationError::Input)?,
                }
                if output.len() >= context.available.get() {
                    return Err(EvaluationError::MemoryLimit);
                }
            }
        }
    }
    output.push(']');
    Ok(output)
}

pub fn evaluate<E>(
    document: &str,
    path: &str,
    exists: bool,
    memory_budget_bytes: usize,
    check: impl Fn() -> Result<(), E>,
) -> Outcome<Option<bool>, E> {
    check().map_err(EvaluationError::Interrupted)?;
    let (lax, expr) = parse_postgres(path.as_bytes()).map_err(|_| EvaluationError::InvalidPath)?;
    let raw = serde_json::from_str(document).map_err(|_| EvaluationError::Input(Error::Syntax))?;
    let root = Item::parse(raw, 0).map_err(EvaluationError::Input)?;
    let context = Context {
        root: Node::Doc(&root),
        deduplicate: true,
        variables: None,
        lax,
        available: Cell::new(memory_budget_bytes),
        iterations: Cell::new(0),
        check: &check,
    };
    match expr {
        Expression::Predicate(_) if exists => Ok(Some(true)),
        Expression::Predicate(test) => context.test(&test, &context.root),
        Expression::Path(path) => {
            let Some(nodes) = context.walk(&path, &context.root, true)? else {
                return Ok(None);
            };
            if exists {
                return Ok(Some(!nodes.entries.is_empty()));
            }
            Ok(match nodes.entries.as_slice() {
                [Entry {
                    node,
                    repeated: false,
                }] => match node.raw() {
                    Some("true") => Some(true),
                    Some("false") => Some(false),
                    _ => None,
                },
                _ => None,
            })
        }
    }
}
