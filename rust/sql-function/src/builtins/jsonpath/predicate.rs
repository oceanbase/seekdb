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

use super::super::regexp::Pattern;
use super::*;
use std::cmp::Ordering;

fn pattern(source: &str, flags: &str) -> Result<Pattern> {
    let mut options = String::new();
    if flags.contains('i') {
        options.push('i')
    }
    if flags.contains('q') {
        options.push('q')
    } else {
        options.push(match (flags.contains('s'), flags.contains('m')) {
            (false, false) => 'p',
            (false, true) => 'n',
            (true, true) => 'w',
            (true, false) => 's',
        });
    }
    Pattern::compile(source, &options).map_err(|d| Error::Function(Box::new(d)))
}

pub(super) fn validate(e: Node<'_>) -> Result<()> {
    match e.read().map_err(invalid)? {
        Op::Regex(arg, source, flags) => {
            pattern(source, flags)?;
            validate(arg)?;
        }
        Op::Unary(_, arg) => validate(arg)?,
        Op::Binary(_, l, r) => {
            validate(l)?;
            validate(r)?;
        }
        Op::Chain(base, mut steps) => {
            validate(base)?;
            while let Some((step, tail)) = steps.split_first().map_err(invalid)? {
                match step {
                    Access::Filter(p) => validate(p)?,
                    Access::Index(list) => {
                        for pair in list {
                            let (lo, hi) = pair.map_err(invalid)?;
                            validate(lo)?;
                            if let Some(hi) = hi {
                                validate(hi)?
                            }
                        }
                    }
                    _ => {}
                }
                steps = tail;
            }
        }
        _ => {}
    }
    Ok(())
}

#[inline]
fn compare(cx: &Execution<'_>, op: &str, a: &Item<'_>, b: &Item<'_>) -> Result<Option<bool>> {
    let (left, right) = (a.kind(), b.kind());
    if op == "starts with" {
        return if left == "string" && right == "string" {
            Ok(Some(
                decode(a.scalar()?)?.starts_with(&decode(b.scalar()?)?),
            ))
        } else {
            Ok(None)
        };
    }
    let order = if left == "null" || right == "null" {
        if left != right && !matches!(op, "==" | "!=") {
            return Ok(Some(false));
        }
        Some(left.cmp(right))
    } else if left != right || matches!(left, "object" | "array") {
        None
    } else {
        match (a.date, b.date) {
            (Some(l), Some(r)) => l.compare(r, cx)?,
            (None, None) => return compare_scalars(op, a.scalar()?, b.scalar()?).map(Some),
            _ => None,
        }
    };
    Ok(order.map(|ord| matches_order(op, ord)))
}

// Both operands have the same JSON scalar type. The resumable scan also
// uses this comparison for adjacent scalar siblings.
pub(super) fn compare_scalars(op: &str, left: &str, right: &str) -> Result<bool> {
    let order = pg::compare(left, right).map_err(invalid)?;
    Ok(matches_order(op, order))
}

#[inline]
pub(super) fn matches_order(op: &str, ord: Ordering) -> bool {
    match op {
        "==" => ord == Ordering::Equal,
        "!=" => ord != Ordering::Equal,
        "<" => ord.is_lt(),
        ">" => ord.is_gt(),
        "<=" => ord.is_le(),
        ">=" => ord.is_ge(),
        _ => false,
    }
}

impl<'d> Execution<'d> {
    pub(super) fn exists(&self, expr: Node<'d>, scope: Scope<'_, 'd>) -> Result<bool> {
        // In lax mode unary +/- can satisfy an existence test with any
        // numeric operand, even if earlier items were not numbers.
        if let Op::Unary("+" | "-", arg) = expr.read().map_err(invalid)? {
            if self.lax {
                return self.values(arg, scope, &mut |item| Ok(item.kind() == "number"));
            }
        }
        let mut found = false;
        self.visit(expr, scope, &mut |_| {
            found = true;
            Ok(self.lax)
        })?;
        Ok(found)
    }

    pub(super) fn test(&self, e: Node<'d>, scope: Scope<'_, 'd>) -> Result<Option<bool>> {
        self.test_op(e.read().map_err(invalid)?, scope)
    }

    #[inline]
    pub(super) fn test_op(&self, op: Op<'d>, scope: Scope<'_, 'd>) -> Result<Option<bool>> {
        let _frame = self.enter()?;
        match self.predicate(op, scope) {
            Err(err) if soft(&err) => Ok(None),
            other => other,
        }
    }

    fn predicate(&self, op: Op<'d>, scope: Scope<'_, 'd>) -> Result<Option<bool>> {
        match op {
            Op::Unary("!", p) => Ok(self.test(p, scope)?.map(|v| !v)),
            Op::Unary("is unknown", p) => Ok(Some(self.test(p, scope)?.is_none())),
            Op::Unary("exists", p) => self.exists(p, scope).map(Some),
            Op::Binary(op @ ("||" | "&&"), a, b) => {
                let decisive = op == "||";
                let l = self.test(a, scope)?;
                if l == Some(decisive) {
                    return Ok(l);
                }
                let r = self.test(b, scope)?;
                Ok(if r == Some(decisive) { r } else { l.and(r) })
            }
            Op::Regex(arg, source, flags) => {
                let re = pattern(source, flags)?;
                self.any(arg, scope, &mut |v| {
                    if v.kind() != "string" {
                        return Ok(None);
                    }
                    re.is_match(&decode(v.scalar()?)?)
                        .map(Some)
                        .map_err(|d| Error::Function(Box::new(d)))
                })
            }
            Op::Binary(op, left, right) => {
                // A literal is exactly one scalar. Keep it borrowed from
                // the program instead of buffering a one-element sequence.
                if let Op::Literal(raw) = right.read().map_err(invalid)? {
                    let rhs = Item::new(raw);
                    match left.read().map_err(invalid)? {
                        Op::Current => {
                            let current = scope.current.ok_or(Error::InvalidProgram)?;
                            if !self.lax || current.kind() != "array" {
                                return compare(self, op, current, &rhs);
                            }
                        }
                        Op::Chain(base, steps) if !self.ids => {
                            // A field chain ending at a scalar yields one pair.
                            // Arrays may need lax expansion before comparison.
                            if let Some(raw) = self.projected_operand(base, steps, scope)? {
                                return compare(self, op, &Item::new(raw), &rhs);
                            }
                        }
                        _ => {}
                    }
                    return self.any(left, scope, &mut |item| compare(self, op, item, &rhs));
                }
                let mut held = self.reserve(0)?;
                let mut rhs = Vec::new();
                let mut save = |v: Item<'d>| {
                    held.add(size_of::<Item>() + v.retained())?;
                    rhs.push(v);
                    Ok(false)
                };
                if op == "starts with" {
                    self.visit(right, scope, &mut save)?;
                } else {
                    self.values(right, scope, &mut save)?;
                }
                self.any(left, scope, &mut |a| {
                    let mut result = Some(false);
                    for b in &rhs {
                        self.check()?;
                        let item = compare(self, op, a, b)?;
                        if self.combine(&mut result, item) {
                            break;
                        }
                    }
                    Ok(result)
                })
            }
            _ => Err(Error::InvalidProgram),
        }
    }

    fn projected_operand(
        &self,
        base: Node<'d>,
        steps: Steps<'d>,
        scope: Scope<'_, 'd>,
    ) -> Result<Option<&'d str>> {
        let node = match base.read().map_err(invalid)? {
            Op::Root => self.root,
            Op::Current => match scope.current.map(|item| &item.value) {
                Some(Content::Container(node)) => *node,
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        match walk::project(node, Some(steps), self.depth.get())? {
            Some(walk::Projection::Single(value)) => value.scalar().map_err(invalid),
            _ => Ok(None),
        }
    }

    fn any(
        &self,
        arg: Node<'d>,
        scope: Scope<'_, 'd>,
        apply: &mut dyn FnMut(&Item<'d>) -> Result<Option<bool>>,
    ) -> Result<Option<bool>> {
        let mut result = Some(false);
        self.values(arg, scope, &mut |v| {
            Ok(self.combine(&mut result, apply(&v)?))
        })?;
        Ok(result)
    }
    // An unknown pair dominates strict comparisons. A true pair dominates lax ones.
    fn combine(&self, result: &mut Option<bool>, item: Option<bool>) -> bool {
        if item != Some(false) {
            *result = item;
        }
        if self.lax {
            item == Some(true)
        } else {
            item.is_none()
        }
    }
}
