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

//! Walk one branch to completion before requesting its next sibling. The
//! consumer returns true when it has enough results (lax existence).
use super::*;

// PostgreSQL keyvalue() IDs combine the base document number with
// the byte offset in a single jsonb datum. The former can exceed usize.
const STRIDE: u64 = 10_000_000_000;

// The complete visitor enters the chain, its root and the final emit
// in addition to one frame per step.
pub(super) const MAX_DIRECT_STEPS: usize = MAX_EXECUTION_DEPTH - 3;

pub(super) enum Projection<'a, 'p> {
    Single(Document<'a>),
    Elements(Document<'a>),
    Filter(Document<'a>, Steps<'p>),
}

#[inline]
pub(super) fn project_root<'a, 'p>(
    root: Document<'a>,
    expr: Node<'p>,
) -> Result<Option<Projection<'a, 'p>>> {
    match expr.read().map_err(invalid)? {
        Op::Root => Ok(Some(Projection::Single(root))),
        Op::Chain(base, steps) if matches!(base.read().map_err(invalid)?, Op::Root) => {
            project(root, Some(steps), 0)
        }
        _ => Ok(None),
    }
}

// A successful object lookup has identical strict and lax semantics.
// Leave missing members, implicit array unwrapping and other steps to
// the interpreter. Its depth limit must still apply to long chains.
#[inline]
pub(super) fn project<'a, 'p>(
    mut node: Document<'a>,
    steps: Option<Steps<'p>>,
    mut depth: usize,
) -> Result<Option<Projection<'a, 'p>>> {
    let Some(mut steps) = steps else {
        return Ok(Some(Projection::Single(node)));
    };
    while let Some((step, tail)) = steps.split_first().map_err(invalid)? {
        depth += 1;
        if depth > MAX_DIRECT_STEPS {
            return Ok(None);
        }
        match step {
            Access::Field(key) => {
                let Some(child) = node.get(pg::Subscript::Field(key)).map_err(invalid)? else {
                    return Ok(None);
                };
                node = child;
            }
            Access::Index(mut ranges) if node.kind() == "array" => {
                // Only one in-bounds singleton is mode independent. A
                // negative JSONPath index never counts from the end.
                let Some((start, None)) = ranges.next().transpose().map_err(invalid)? else {
                    return Ok(None);
                };
                if ranges.next().is_some() || node.count() == 0 {
                    return Ok(None);
                }
                let index = match start.read().map_err(invalid)? {
                    Op::Last => node.count() - 1,
                    Op::Literal(raw) => match raw.parse::<i32>() {
                        Ok(i) if i >= 0 && (i as usize) < node.count() => i as usize,
                        _ => return Ok(None),
                    },
                    _ => return Ok(None),
                };
                node = node.child(index).map_err(invalid)?;
            }
            Access::Elements if node.kind() == "array" => {
                return Ok(match tail.split_first().map_err(invalid)? {
                    None => Some(Projection::Elements(node)),
                    // Leave room for the comparison and implicit array expansion.
                    Some((Access::Filter(_), _)) if depth <= MAX_DIRECT_STEPS / 2 => {
                        Some(Projection::Filter(node, tail))
                    }
                    _ => None,
                });
            }
            _ => return Ok(None),
        }
        steps = tail;
    }
    Ok(Some(Projection::Single(node)))
}

// A predicate always produces exactly one item. Keep its three-valued
// result until the caller needs a JSON item for a sequence.
enum Outcome {
    Predicate(Option<bool>),
    Sequence(bool),
}

impl<'d> Execution<'d> {
    pub(super) fn child_count(&self, item: &Item<'_>) -> Result<usize> {
        match &item.value {
            Content::Container(node) => Ok(node.count()),
            Content::Pair(_) => Ok(3),
            _ => Err(Error::InvalidProgram),
        }
    }

    fn each(
        &self,
        value: &Item<'d>,
        visit: &mut dyn FnMut(Option<&'d str>, Item<'d>) -> Result<bool>,
    ) -> Result<bool> {
        let node = match &value.value {
            Content::Container(node) => *node,
            Content::Pair(p) => {
                let id = p.id.to_string();
                let offset = pg::jsonb::pair_value_offset(&id, p.key);
                if visit(Some("id"), Item::new(id))? || visit(Some("key"), Item::new(quote(p.key)))?
                {
                    return Ok(true);
                }
                let mut child = p.value.clone();
                child.id = value.id + offset as u64;
                return visit(Some("value"), child);
            }
            _ => return Err(Error::InvalidProgram),
        };
        let mut offset = if self.ids {
            node.pg_values_start((value.id % STRIDE) as usize)
                .map_err(invalid)?
        } else {
            0
        };
        for i in 0..node.count() {
            self.check()?;
            let child = node.child(i).map_err(invalid)?;
            let mut item = Item::from_node(child)?;
            let key = if self.ids && node.kind() == "object" {
                Some(node.key(i).map_err(invalid)?)
            } else {
                None
            };
            if self.ids {
                item.id = value.id / STRIDE * STRIDE + offset.next_multiple_of(4) as u64;
            }
            if visit(key, item)? {
                return Ok(true);
            }
            if self.ids && i + 1 < node.count() {
                offset = child.pg_end(offset).map_err(invalid)?;
            }
        }
        Ok(false)
    }

    pub(super) fn visit(
        &self,
        expr: Node<'d>,
        scope: Scope<'_, 'd>,
        emit: &mut Emit<'_, 'd>,
    ) -> Result<bool> {
        let _frame = self.enter()?;
        match self.evaluate(expr, scope, emit)? {
            Outcome::Predicate(test) => emit(Item::new(match test {
                Some(true) => "true",
                Some(false) => "false",
                None => "null",
            })),
            Outcome::Sequence(stopped) => Ok(stopped),
        }
    }

    pub(super) fn match_result(&self, expr: Node<'d>, silent: bool) -> Result<ScalarValue> {
        let _frame = self.enter()?;
        // A value path can also yield a boolean. Visit the entire sequence
        // to check cardinality and surface errors after the first item.
        let mut seen = false;
        let mut single = None;
        let outcome = self.evaluate(expr, Scope::default(), &mut |item| {
            single = match (seen, item.scalar().ok()) {
                (false, Some("true")) => Some(ScalarValue::boolean(true)),
                (false, Some("false")) => Some(ScalarValue::boolean(false)),
                (false, Some("null")) => Some(ScalarValue::NULL),
                _ => None,
            };
            seen = true;
            Ok(false)
        });
        self.context.control.check()?;
        match outcome {
            Ok(Outcome::Predicate(value)) => {
                return Ok(value.map_or(ScalarValue::NULL, ScalarValue::boolean));
            }
            Err(e) if !silent || !soft(&e) => return Err(e),
            _ => {}
        }
        match single {
            Some(value) => Ok(value),
            None if silent => Ok(ScalarValue::NULL),
            None => Err(fail(
                SqlState::SINGLETON_SQL_JSON_ITEM_REQUIRED,
                "single boolean result is expected",
            )),
        }
    }

    fn evaluate(
        &self,
        expr: Node<'d>,
        scope: Scope<'_, 'd>,
        emit: &mut Emit<'_, 'd>,
    ) -> Result<Outcome> {
        let stopped = match expr.read().map_err(invalid)? {
            Op::Root => emit(Item::from_node(self.root)?),
            Op::Current => emit(scope.current.ok_or(Error::InvalidProgram)?.clone()),
            Op::Literal(v) => emit(Item::new(v)),
            Op::Last => emit(Item::new(
                scope.last.ok_or(Error::InvalidProgram)?.to_string(),
            )),
            Op::Variable(name) => {
                if let Some((index, (_, arg))) = self
                    .passing
                    .iter()
                    .enumerate()
                    .find(|(_, (key, _))| key == name)
                {
                    let mut item = arg.item()?;
                    item.id = (index as u64 + 1) * STRIDE;
                    return emit(item).map(Outcome::Sequence);
                }
                let mut var = None;
                if let Some(vars) = self.vars {
                    if self.ids {
                        // PostgreSQL assigns one base ID to the entire vars object.
                        let mut root = Item::from_node(vars)?;
                        root.id = STRIDE;
                        self.each(&root, &mut |key, child| {
                            if key == Some(name) {
                                var = Some(child);
                                return Ok(true);
                            }
                            Ok(false)
                        })?;
                    } else {
                        var = vars
                            .get(pg::Subscript::Field(name))
                            .map_err(invalid)?
                            .map(Item::from_node)
                            .transpose()?;
                    }
                }
                emit(var.ok_or_else(|| {
                    fail(
                        SqlState::UNDEFINED_OBJECT,
                        format!(r#"could not find jsonpath variable "{name}""#),
                    )
                })?)
            }
            Op::Chain(base, steps) => self.visit(base, scope, &mut |item| {
                self.walk(item, steps, scope, emit, true)
            }),
            op @ (Op::Binary(
                "&&" | "||" | "==" | "!=" | ">" | "<" | ">=" | "<=" | "starts with",
                ..,
            )
            | Op::Regex(..)
            | Op::Unary("!" | "exists" | "is unknown", _)) => {
                return self.test_op(op, scope).map(Outcome::Predicate);
            }
            Op::Unary(op, arg) => self.values(arg, scope, &mut |item| {
                let n = item.number().ok_or_else(|| {
                    fail(
                        SqlState::SQL_JSON_NUMBER_NOT_FOUND,
                        format!("operand of unary jsonpath operator {op} is not a numeric value"),
                    )
                })?;
                emit(Item::new(
                    if op == "-" { n.negated() } else { n }.to_sql_text(),
                ))
            }),
            Op::Binary(op, a, b) => {
                let operand = |e: Node<'d>, side: &str| {
                    self.singleton(e, scope, true)?.ok_or_else(|| {
                        fail(SqlState::SINGLETON_SQL_JSON_ITEM_REQUIRED,
                            format!("{side} operand of jsonpath operator {op} is not a single numeric value"))
                    })
                };
                let n = methods::calculate(op, &operand(a, "left")?, &operand(b, "right")?)?;
                emit(Item::new(n.to_sql_text()))
            }
        };
        stopped.map(Outcome::Sequence)
    }

    pub(super) fn values(
        &self,
        expr: Node<'d>,
        scope: Scope<'_, 'd>,
        emit: &mut Emit<'_, 'd>,
    ) -> Result<bool> {
        self.visit(expr, scope, &mut |v| {
            if self.lax && v.kind() == "array" {
                self.each(&v, &mut |_, item| emit(item))
            } else {
                emit(v)
            }
        })
    }

    fn singleton(
        &self,
        e: Node<'d>,
        scope: Scope<'_, 'd>,
        unwrap: bool,
    ) -> Result<Option<Decimal>> {
        let mut number = None;
        let mut count = 0;
        let mut accept = |item: Item<'d>| {
            count += 1;
            number = item.number();
            Ok(false)
        };
        if unwrap {
            self.values(e, scope, &mut accept)?;
        } else {
            self.visit(e, scope, &mut accept)?;
        }
        Ok(number.filter(|_| count == 1))
    }

    fn subscript(&self, e: Node<'d>, scope: Scope<'_, 'd>) -> Result<i64> {
        let n = self.singleton(e, scope, false)?.ok_or_else(|| {
            fail(
                SqlState::INVALID_SQL_JSON_SUBSCRIPT,
                "jsonpath array subscript is not a single numeric value",
            )
        })?;
        let n = n
            .truncated_coefficient_i64(0)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| {
                fail(
                    SqlState::INVALID_SQL_JSON_SUBSCRIPT,
                    "jsonpath array subscript is out of integer range",
                )
            })?;
        Ok(i64::from(n))
    }

    // A range is normalized once, before the consumer sees its first
    // item. Both the visitor and the resumable scan use half-open bounds.
    pub(super) fn selection(
        &self,
        start: Node<'d>,
        end: Option<Node<'d>>,
        length: usize,
        scope: Scope<'_, 'd>,
    ) -> Result<std::ops::Range<usize>> {
        let length = length as i64;
        let scope = Scope {
            last: Some(length - 1),
            ..scope
        };
        let lo = self.subscript(start, scope)?;
        let hi = end
            .map(|e| self.subscript(e, scope))
            .transpose()?
            .unwrap_or(lo);
        if !self.lax && (lo < 0 || hi >= length || lo > hi) {
            return Err(fail(
                SqlState::INVALID_SQL_JSON_SUBSCRIPT,
                "jsonpath array subscript is out of bounds",
            ));
        }
        Ok(lo.max(0) as usize..(hi + 1).clamp(0, length) as usize)
    }

    fn select(
        &self,
        v: &Item<'d>,
        indexes: Ranges<'d>,
        scope: Scope<'_, 'd>,
        emit: &mut Emit<'_, 'd>,
    ) -> Result<bool> {
        let array = v.kind() == "array";
        if !array && !self.lax {
            return Err(fail(
                SqlState::SQL_JSON_ARRAY_NOT_FOUND,
                "jsonpath array accessor can only be applied to an array",
            ));
        }
        let length = if array { self.child_count(v)? } else { 1 };
        for index in indexes {
            let (start, end) = index.map_err(invalid)?;
            let range = self.selection(start, end, length, scope)?;
            if range.is_empty() {
                continue;
            }
            if !array {
                if emit(v.clone())? {
                    return Ok(true);
                }
                continue;
            }
            if !self.ids {
                let Content::Container(node) = v.value else {
                    return Err(Error::InvalidProgram);
                };
                for i in range {
                    self.check()?;
                    if emit(Item::from_node(node.child(i).map_err(invalid)?)?)? {
                        return Ok(true);
                    }
                }
                continue;
            }
            let mut i = 0;
            let mut stop = false;
            self.each(v, &mut |_, child| {
                if i >= range.start {
                    stop = emit(child)?;
                }
                i += 1;
                Ok(stop || i == range.end)
            })?;
            if stop {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn descend(
        &self,
        v: Item<'d>,
        from: u32,
        to: u32,
        level: u32,
        emit: &mut Emit<'_, 'd>,
    ) -> Result<bool> {
        let _frame = self.enter()?;
        let container = matches!(v.kind(), "object" | "array");
        let leaf = !container || self.child_count(&v)? == 0;
        if (level >= from || (from == u32::MAX && leaf)) && level <= to && emit(v.clone())? {
            return Ok(true);
        }
        if leaf || level >= to {
            return Ok(false);
        }
        self.each(&v, &mut |_, c| self.descend(c, from, to, level + 1, emit))
    }

    pub(super) fn unwrap_step(&self, kind: &str, step: &Access<'_>, unwrap: bool) -> bool {
        unwrap
            && self.lax
            && kind == "array"
            && !matches!(
                step,
                Access::Elements
                    | Access::Index(_)
                    | Access::Descend(..)
                    | Access::Method("size" | "type", _)
            )
    }

    pub(super) fn walk(
        &self,
        v: Item<'d>,
        steps: Steps<'d>,
        scope: Scope<'_, 'd>,
        emit: &mut Emit<'_, 'd>,
        unwrap: bool,
    ) -> Result<bool> {
        let _frame = self.enter()?;
        let Some((step, tail)) = steps.split_first().map_err(invalid)? else {
            return emit(v);
        };
        let kind = v.kind();
        if self.unwrap_step(kind, &step, unwrap) {
            return self.each(&v, &mut |_, c| self.walk(c, steps, scope, emit, false));
        }
        let mut next = |item| self.walk(item, tail, scope, emit, true);
        match step {
            Access::Field(key) => {
                let mut seen = false;
                let mut done = false;
                if !self.ids && kind == "object" {
                    let Content::Container(node) = v.value else {
                        return Err(Error::InvalidProgram);
                    };
                    if let Some(child) = node.get(pg::Subscript::Field(key)).map_err(invalid)? {
                        return next(Item::from_node(child)?);
                    }
                } else if kind == "object" {
                    self.each(&v, &mut |k, child| {
                        if k != Some(key) {
                            return Ok(false);
                        }
                        seen = true;
                        done = next(child)?;
                        Ok(true)
                    })?;
                }
                if !self.lax && kind != "object" {
                    return Err(fail(
                        SqlState::SQL_JSON_MEMBER_NOT_FOUND,
                        "jsonpath member accessor can only be applied to an object",
                    ));
                }
                if !seen && !self.lax {
                    return Err(fail(
                        SqlState::SQL_JSON_MEMBER_NOT_FOUND,
                        format!(r#"JSON object does not contain key "{key}""#),
                    ));
                }
                Ok(done)
            }
            Access::Fields if kind == "object" => self.each(&v, &mut |_, c| next(c)),
            Access::Fields if self.lax => Ok(false),
            Access::Fields => Err(fail(
                SqlState::SQL_JSON_OBJECT_NOT_FOUND,
                "jsonpath wildcard member accessor can only be applied to an object",
            )),
            Access::Elements if kind == "array" => self.each(&v, &mut |_, c| next(c)),
            Access::Elements if self.lax => next(v),
            Access::Elements => Err(fail(
                SqlState::SQL_JSON_ARRAY_NOT_FOUND,
                "jsonpath wildcard array accessor can only be applied to an array",
            )),
            Access::Index(indices) => self.select(&v, indices, scope, &mut next),
            Access::Descend(from, to) => self.descend(v, from, to, 0, &mut next),
            Access::Filter(p) => {
                if self.test(
                    p,
                    Scope {
                        current: Some(&v),
                        ..scope
                    },
                )? == Some(true)
                {
                    next(v)
                } else {
                    Ok(false)
                }
            }
            Access::Method("keyvalue", _) => {
                if kind != "object" {
                    return Err(fail(
                        SqlState::SQL_JSON_OBJECT_NOT_FOUND,
                        "jsonpath item method .keyvalue() can only be applied to an object",
                    ));
                }
                self.each(&v, &mut |key, c| {
                    let pair = Item {
                        value: Content::Pair(std::rc::Rc::new(Pair {
                            id: v.id,
                            key: key.ok_or(Error::InvalidProgram)?,
                            value: c,
                        })),
                        id: self.next_id.get() as u64 * STRIDE,
                        date: None,
                    };
                    self.next_id.set(self.next_id.get() + 1);
                    next(pair)
                })
            }
            Access::Method(name, args) => next(self.method(v, name, args.as_slice())?),
        }
    }
}
