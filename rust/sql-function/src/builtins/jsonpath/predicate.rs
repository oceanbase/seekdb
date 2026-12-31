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

pub(super) fn validate(e: &Expr) -> Result<()> {
    match e {
        Expr::Regex(arg, source, flags) => {
            pattern(source, flags)?;
            validate(arg)?;
        }
        Expr::Unary(_, arg) => validate(arg)?,
        Expr::Binary(_, l, r) => {
            validate(l)?;
            validate(r)?;
        }
        Expr::Chain(base, steps) => {
            validate(base)?;
            for step in steps {
                match step {
                    Step::Filter(p) => validate(p)?,
                    Step::Index(list) => {
                        for (lo, hi) in list {
                            validate(lo)?;
                            if let Some(hi) = hi {
                                validate(hi)?
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn compare(cx: &Execution<'_>, op: &str, a: &Item<'_>, b: &Item<'_>) -> Result<Option<bool>> {
    if op == "starts with" {
        return if a.kind() == "string" && b.kind() == "string" {
            Ok(Some(
                decode(a.scalar()?)?.starts_with(&decode(b.scalar()?)?),
            ))
        } else {
            Ok(None)
        };
    }
    let order = if a.kind() == "null" || b.kind() == "null" {
        if a.kind() != b.kind() && !matches!(op, "==" | "!=") {
            return Ok(Some(false));
        }
        Some(a.kind().cmp(b.kind()))
    } else if a.kind() != b.kind() || matches!(a.kind(), "object" | "array") {
        None
    } else {
        match (a.date, b.date) {
            (Some(l), Some(r)) => l.compare(r, cx)?,
            (None, None) => {
                Some(pg::compare(a.scalar()?, b.scalar()?).map_err(|_| Error::InvalidText)?)
            }
            _ => None,
        }
    };
    Ok(order.map(|ord| match op {
        "==" => ord == Ordering::Equal,
        "!=" => ord != Ordering::Equal,
        "<" => ord.is_lt(),
        ">" => ord.is_gt(),
        "<=" => ord.is_le(),
        ">=" => ord.is_ge(),
        _ => false,
    }))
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
        let _frame = self.enter()?;
        match self.predicate(e, scope) {
            Err(err) if soft(&err) => Ok(None),
            other => other,
        }
    }
    fn predicate(&self, e: Node<'d>, scope: Scope<'_, 'd>) -> Result<Option<bool>> {
        match e.read().map_err(invalid)? {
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
                let mut held = self.reserve(0)?;
                let mut rhs = Vec::new();
                let mut save = |v: Item<'d>| {
                    held.add(
                        size_of::<Item>()
                            + if let Content::Text(Cow::Owned(ref s)) = v.value {
                                s.len()
                            } else {
                                0
                            },
                    )?;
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
