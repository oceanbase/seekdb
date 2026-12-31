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
use serde_json::value::RawValue;

// PostgreSQL keyvalue() IDs combine the base document number with
// the byte offset in a single jsonb datum. The former can exceed usize.
const STRIDE: u64 = 10_000_000_000;

fn token<'a>(input: &mut &'a str) -> Result<&'a RawValue> {
    let mut stream = serde_json::Deserializer::from_str(input).into_iter::<&RawValue>();
    let value = stream
        .next()
        .ok_or(Error::InvalidText)?
        .map_err(|_| Error::InvalidText)?;
    *input = input[stream.byte_offset()..].trim_start();
    Ok(value)
}

impl<'d> Execution<'d> {
    // Input is normalized jsonb. Retain the original token slices and order.
    fn children<'s>(
        &self,
        raw: &'s str,
        mut visit: impl FnMut(Option<&'s str>, &'s RawValue) -> Result<bool>,
    ) -> Result<bool> {
        let mut rest = raw[1..raw.len() - 1].trim();
        while !rest.is_empty() {
            self.check()?;
            let key = if raw.starts_with('{') {
                let k = token(&mut rest)?;
                rest = rest
                    .strip_prefix(':')
                    .ok_or(Error::InvalidText)?
                    .trim_start();
                Some(k.get())
            } else {
                None
            };
            let value = token(&mut rest)?;
            if visit(key, value)? {
                return Ok(true);
            }
            if !rest.is_empty() {
                rest = rest
                    .strip_prefix(',')
                    .ok_or(Error::InvalidText)?
                    .trim_start();
            }
        }
        Ok(false)
    }

    pub(super) fn child_count(&self, item: &Item<'_>) -> Result<usize> {
        if let Content::Container(node) = item.value {
            return Ok(node.count());
        }
        let raw = item.scalar()?;
        let mut count = 0;
        self.children(raw, |_, _| {
            count += 1;
            Ok(false)
        })?;
        Ok(count)
    }

    fn each(
        &self,
        value: &Item<'d>,
        visit: &mut dyn FnMut(Option<&str>, Item<'d>) -> Result<bool>,
    ) -> Result<bool> {
        let raw = match &value.value {
            Content::Container(node) => {
                for i in 0..node.count() {
                    self.check()?;
                    if visit(None, Item::from_node(node.child(i).map_err(invalid)?)?)? {
                        return Ok(true);
                    }
                }
                return Ok(false);
            }
            Content::Text(raw) => raw,
        };
        let base = value.id / STRIDE * STRIDE;
        let mut offset = (value.id % STRIDE) as usize;
        if self.ids {
            offset += 4;
            self.children(raw, |key, _| {
                offset += match key {
                    Some(k) => 8 + decode(k)?.len(),
                    None => 4,
                };
                Ok(false)
            })?;
        }
        let mut emit = |key: Option<&str>, child: &RawValue, raw: Cow<'d, str>| {
            let mut next = Item::new(raw);
            if self.ids {
                next.id = base + offset.next_multiple_of(4) as u64;
                offset = pg::end_offset(child, offset, 0).map_err(|_| Error::InvalidText)?;
            }
            visit(key, next)
        };
        match raw {
            Cow::Borrowed(source) => {
                self.children(source, |k, v| emit(k, v, Cow::Borrowed(v.get())))
            }
            Cow::Owned(source) => {
                self.children(source, |k, v| emit(k, v, Cow::Owned(v.get().to_owned())))
            }
        }
    }

    pub(super) fn visit(
        &self,
        expr: Node<'d>,
        scope: Scope<'_, 'd>,
        emit: &mut Emit<'_, 'd>,
    ) -> Result<bool> {
        let _frame = self.enter()?;
        match expr.read().map_err(invalid)? {
            Op::Root => emit(self.root.clone()),
            Op::Current => emit(scope.current.ok_or(Error::InvalidProgram)?.clone()),
            Op::Literal(v) => emit(Item::new(v)),
            Op::Last => emit(Item::new(
                scope.last.ok_or(Error::InvalidProgram)?.to_string(),
            )),
            Op::Variable(name) => {
                if let Content::Container(vars) = self.vars.value {
                    let item = vars
                        .get(pg::Subscript::Field(name))
                        .map_err(invalid)?
                        .ok_or_else(|| {
                            fail(
                                SqlState::UNDEFINED_OBJECT,
                                format!(r#"could not find jsonpath variable "{name}""#),
                            )
                        })?;
                    return emit(Item::from_node(item)?);
                }
                let wanted = quote(name);
                let mut id = 0;
                let mut var = None;
                self.each(&self.vars, &mut |key, mut value| {
                    id += 1;
                    if key == Some(&wanted) {
                        value.id = id * STRIDE;
                        var = Some(value);
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                })?;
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
            Op::Binary("&&" | "||" | "==" | "!=" | ">" | "<" | ">=" | "<=" | "starts with", ..)
            | Op::Regex(..)
            | Op::Unary("!" | "exists" | "is unknown", _) => {
                let test = self.test(expr, scope)?;
                emit(Item::new(match test {
                    Some(true) => "true",
                    Some(false) => "false",
                    None => "null",
                }))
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
        }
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
        // Lax literal ranges can stop as soon as the upper bound is
        // reached. Only strict bounds and expressions using last need
        // the cardinality before the first result.
        let length = if !array {
            Some(1)
        } else if let Content::Container(node) = v.value {
            Some(node.count() as i64)
        } else if self.lax
            && indexes.clone().all(|pair| {
                pair.is_ok_and(|(lo, hi)| {
                    matches!(lo.read(), Ok(Op::Literal(_)))
                        && hi.is_none_or(|s| matches!(s.read(), Ok(Op::Literal(_))))
                })
            })
        {
            None
        } else {
            Some(self.child_count(&v)? as i64)
        };
        let scope = Scope {
            last: length.map(|n| n - 1),
            ..scope
        };
        for index in indexes {
            let (start, end) = index.map_err(invalid)?;
            let lo = self.subscript(start, scope)?;
            let hi = if let Some(e) = end {
                self.subscript(e, scope)?
            } else {
                lo
            };
            if !self.lax && (lo < 0 || length.is_some_and(|n| hi >= n) || lo > hi) {
                return Err(fail(
                    SqlState::INVALID_SQL_JSON_SUBSCRIPT,
                    "jsonpath array subscript is out of bounds",
                ));
            }
            if hi < 0 || length.is_some_and(|n| lo >= n) || lo > hi {
                continue;
            }
            if !array {
                if emit(v.clone())? {
                    return Ok(true);
                }
                continue;
            }
            if let Content::Container(node) = v.value {
                for i in lo.max(0)..=hi.min(node.count() as i64 - 1) {
                    self.check()?;
                    if emit(Item::from_node(node.child(i as usize).map_err(invalid)?)?)? {
                        return Ok(true);
                    }
                }
                continue;
            }
            let mut i = 0;
            let mut stop = false;
            self.each(v, &mut |_, child| {
                if i >= lo {
                    stop = emit(child)?;
                }
                i += 1;
                Ok(stop || i > hi)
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
        let leaf = !container
            || match &v.value {
                Content::Text(s) => s.len() == 2,
                Content::Container(n) => n.count() == 0,
            };
        if (level >= from || (from == u32::MAX && leaf)) && level <= to && emit(v.clone())? {
            return Ok(true);
        }
        if leaf || level >= to {
            return Ok(false);
        }
        self.each(&v, &mut |_, c| self.descend(c, from, to, level + 1, emit))
    }

    fn walk(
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
        if unwrap
            && self.lax
            && kind == "array"
            && !matches!(
                step,
                Access::Elements
                    | Access::Index(_)
                    | Access::Descend(..)
                    | Access::Method("size" | "type", _)
            )
        {
            return self.each(&v, &mut |_, c| self.walk(c, steps, scope, emit, false));
        }
        let mut next = |item| self.walk(item, tail, scope, emit, true);
        match step {
            Access::Field(key) => {
                let mut seen = false;
                let mut done = false;
                if let Content::Container(node) = v.value {
                    if let Some(child) = node.get(pg::Subscript::Field(key)).map_err(invalid)? {
                        return next(Item::from_node(child)?);
                    }
                } else if kind == "object" {
                    let wanted = quote(key);
                    self.each(&v, &mut |k, child| {
                        if k != Some(&wanted) {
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
                    let id = v.id;
                    let key = key.ok_or(Error::InvalidProgram)?;
                    let mut pair = Item::new(format!(
                        r#"{{"id": {id}, "key": {key}, "value": {}}}"#,
                        c.text()?
                    ));
                    pair.id = self.next_id.get() as u64 * STRIDE;
                    self.next_id.set(self.next_id.get() + 1);
                    next(pair)
                })
            }
            Access::Method(name, args) => next(self.method(v, name, &args)?),
        }
    }
}
