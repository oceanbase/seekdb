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

fn unwrap_arrays(nodes: Vec<Node<'_>>) -> Vec<Node<'_>> {
    let mut output = Vec::new();
    for node in nodes {
        match node {
            Node::Doc(Item::Array(items)) => output.extend(items.iter().map(Node::Doc)),
            _ => output.push(node),
        }
    }
    output
}

fn descendants<'a>(node: Node<'a>, out: &mut Vec<Node<'a>>) {
    out.push(node.clone());
    match node {
        Node::Doc(Item::Array(values)) => {
            for item in values {
                descendants(Node::Doc(item), out);
            }
        }
        Node::Doc(Item::Object(fields)) => {
            for item in fields.values() {
                descendants(Node::Doc(item), out);
            }
        }
        _ => {}
    }
}

fn select<'a>(
    node: Node<'a>,
    selectors: &[ArraySelector],
    lax: bool,
    out: &mut Vec<Node<'a>>,
) -> Option<()> {
    let array = match node {
        Node::Doc(Item::Array(items)) => Some(items),
        _ if lax => None,
        _ => return None,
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
        let (lo, hi) = match *selector {
            ArraySelector::Cell(index) => (resolve(index), resolve(index)),
            ArraySelector::Range(start, end) => (resolve(start), resolve(end)),
        };
        if !lax && (lo < 0 || hi >= length || lo > hi) {
            return None;
        }
        for i in lo.max(0)..=hi.min(length - 1) {
            out.push(match array {
                Some(items) => Node::Doc(&items[i as usize]),
                None => node.clone(),
            });
        }
    }
    Some(())
}

struct Context<'a> {
    root: Node<'a>,
    lax: bool,
}

impl<'a> Context<'a> {
    fn walk(&self, path: &SqlPath, current: &Node<'a>) -> Option<Vec<Node<'a>>> {
        let mut sequence = vec![match path.root() {
            PathRoot::Root => self.root.clone(),
            PathRoot::Current => current.clone(),
        }];
        for step in path.steps() {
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
                sequence = unwrap_arrays(sequence);
            }
            let mut out = Vec::new();
            for node in sequence {
                match (step, &node) {
                    (Step::Member(key), Node::Doc(Item::Object(fields))) => {
                        if let Some(value) = fields.get(key) {
                            out.push(Node::Doc(value));
                        } else if !self.lax {
                            return None;
                        }
                    }
                    (Step::MemberWildcard, Node::Doc(Item::Object(fields))) => {
                        out.extend(fields.values().map(Node::Doc))
                    }
                    (Step::ArrayWildcard, Node::Doc(Item::Array(items))) => {
                        out.extend(items.iter().map(Node::Doc))
                    }
                    (Step::ArrayWildcard, _) if self.lax => out.push(node),
                    (Step::Array(selectors), _) => select(node, selectors, self.lax, &mut out)?,
                    (Step::Descendant, _) => descendants(node, &mut out),
                    (Step::Method(method), _) => out.push(node.apply(*method, self.lax)?),
                    (Step::Filter(test), _) => {
                        if self.test(test, &node) == Some(true) {
                            out.push(node);
                        }
                    }
                    _ if !self.lax => return None,
                    _ => {}
                }
            }
            sequence = out;
        }
        Some(sequence)
    }

    fn operand(&self, op: &Operand, current: &Node<'a>) -> Option<Vec<Node<'a>>> {
        let nodes = match op {
            Operand::Path(path) => self.walk(path, current)?,
            Operand::Literal(value) => vec![Node::Scalar(literal(value).ok()?)],
            Operand::Method(value, method) => {
                vec![Node::Scalar(literal(value).ok()?).apply(*method, self.lax)?]
            }
            Operand::Variable(_) => return None,
        };
        Some(if self.lax {
            unwrap_arrays(nodes)
        } else {
            nodes
        })
    }

    fn test(&self, test: &Predicate, current: &Node<'a>) -> Option<bool> {
        match test {
            Predicate::Or(a, b) | Predicate::And(a, b) => {
                let stop = matches!(test, Predicate::Or(..));
                let left = self.test(a, current);
                if left == Some(stop) {
                    return left;
                }
                let right = self.test(b, current);
                if right == Some(stop) {
                    right
                } else {
                    left.and(right)
                }
            }
            Predicate::Not(p) => Some(!self.test(p, current)?),
            Predicate::Exists(path, negated) => {
                Some(self.walk(path, current)?.is_empty() == *negated)
            }
            Predicate::Compare(op, left, right) => {
                let lhs = self.operand(left, current)?;
                let rhs = self.operand(right, current)?;
                let mut result = Some(false);
                for a in &lhs {
                    for b in &rhs {
                        match compare(*op, a, b) {
                            Some(true) if self.lax => return Some(true),
                            Some(true) => result = Some(true),
                            None if !self.lax => return None,
                            None => result = None,
                            _ => {}
                        }
                    }
                }
                result
            }
        }
    }
}

pub fn evaluate(document: &str, path: &str, exists: bool) -> Result<Option<bool>, Error> {
    let (lax, expr) = parse_postgres(path.as_bytes()).map_err(|_| Error::Syntax)?;
    let root = Item::parse(serde_json::from_str(document)?, 0)?;
    let context = Context {
        root: Node::Doc(&root),
        lax,
    };
    Ok(match expr {
        Expression::Predicate(_) if exists => Some(true),
        Expression::Predicate(test) => context.test(&test, &context.root),
        Expression::Path(path) => context.walk(&path, &context.root).and_then(|nodes| {
            if exists {
                return Some(!nodes.is_empty());
            }
            if nodes.len() != 1 {
                return None;
            }
            match nodes[0].raw()? {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            }
        }),
    })
}
