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

//! SQL/JSON predicates have three truth values. A structural error in
//! an operand yields unknown, but interrupts and resource errors propagate.
use super::super::regexp::Pattern;
use super::*;

// XQuery and PostgreSQL use different defaults for dots and line anchors.
pub(super) fn regex_flags(flags: &str) -> String {
    let mode = match (flags.contains('s'), flags.contains('m')) {
        (false, false) => 'p',
        (false, true) => 'n',
        (true, false) => 's',
        (true, true) => 'w',
    };
    flags
        .chars()
        .filter(|f| matches!(f, 'i' | 'q'))
        .chain([mode])
        .collect()
}

fn pair(cx: &Context<'_>, op: &str, a: &Item, b: &Item) -> Result<Option<bool>> {
    let (left, right) = (&**a, &**b);
    if op == "starts with" && (!left.starts_with('"') || !right.starts_with('"')) {
        return Ok(None);
    }
    // A JSON null sorts equal to another JSON null. Only mixed-type
    // comparisons against null bypass the ordinary comparison operators.
    if (left == "null") != (right == "null") {
        return Ok(Some(op == "!="));
    }
    if kind(left) != kind(right) || matches!(kind(left), "object" | "array") {
        return Ok(None);
    }
    if left.starts_with('"')
        && (op == "starts with" || (a.datetime.is_none() && b.datetime.is_none()))
    {
        let mut l = pg::container::StringCursor::new(left).map_err(|_| Error::InvalidText)?;
        let mut r = pg::container::StringCursor::new(right).map_err(|_| Error::InvalidText)?;
        let order = loop {
            let right = cx.character(&mut r)?;
            if op == "starts with" && right.is_none() {
                return Ok(Some(true));
            }
            let left = cx.character(&mut l)?;
            if left != right || left.is_none() {
                break left.cmp(&right);
            }
        };
        return Ok(Some(if op == "starts with" {
            false
        } else {
            matches_order(op, order)?
        }));
    }
    let cmp = match (a.datetime, b.datetime) {
        (Some(l), Some(r)) => {
            let Some(c) = l.compare(r, cx)? else {
                return Ok(None);
            };
            c
        }
        (None, None) => pg::compare(left, right).map_err(|_| Error::InvalidText)?,
        _ => return Ok(None),
    };
    Ok(Some(matches_order(op, cmp)?))
}

fn matches_order(op: &str, cmp: std::cmp::Ordering) -> Result<bool> {
    Ok(match op {
        "==" => cmp.is_eq(),
        "!=" => !cmp.is_eq(),
        "<" => cmp.is_lt(),
        "<=" => cmp.is_le(),
        ">" => cmp.is_gt(),
        ">=" => cmp.is_ge(),
        _ => return Err(Error::InvalidProgram),
    })
}

impl<'d> Context<'d> {
    pub(super) fn test(&self, expr: &Expr, scope: Scope<'_, 'd>) -> Result<Option<bool>> {
        match self.predicate(expr, scope) {
            Err(e) if soft(&e) => Ok(None),
            v => v,
        }
    }

    fn predicate(&self, expr: &Expr, scope: Scope<'_, 'd>) -> Result<Option<bool>> {
        self.poll()?;
        match expr {
            Expr::Unary("exists", arg) => self.exists(arg, scope).map(Some),
            Expr::Unary("!", arg) => Ok(self.test(arg, scope)?.map(|v| !v)),
            Expr::Unary("is unknown", arg) => Ok(Some(self.test(arg, scope)?.is_none())),
            Expr::Binary(op @ ("&&" | "||"), l, r) => {
                let stop = *op == "||";
                let a = self.test(l, scope)?;
                if a == Some(stop) {
                    return Ok(a);
                }
                let b = self.test(r, scope)?;
                Ok(if b == Some(stop) || a.is_some() {
                    b
                } else {
                    None
                })
            }
            Expr::Binary(op, l, r) => {
                let left = self.values(l, scope, true)?;
                let right = self.values(r, scope, *op != "starts with")?;
                let (mut found, mut unknown) = (false, false);
                for a in &left.values {
                    for b in &right.values {
                        self.poll()?;
                        match pair(self, op, a, b)? {
                            Some(true) if self.lax => return Ok(Some(true)),
                            Some(true) => found = true,
                            Some(false) => {}
                            None if !self.lax => return Ok(None),
                            None => unknown = true,
                        }
                    }
                }
                Ok((!unknown).then_some(found))
            }
            Expr::Regex(arg, pattern, flags) => {
                let regex = Pattern::compile(pattern, &regex_flags(flags))
                    .map_err(|d| Error::Function(Box::new(d)))?;
                let mut found = Some(false);
                for v in self.values(arg, scope, true)?.values {
                    if !v.starts_with('"') {
                        if !self.lax {
                            return Ok(None);
                        }
                        found = None;
                    } else if {
                        let _temporary = self.reserve(v.len())?;
                        regex
                            .is_match(&self.decode_text(&v)?)
                            .map_err(|d| Error::Function(Box::new(d)))?
                    } {
                        if self.lax {
                            return Ok(Some(true));
                        }
                        found = Some(true);
                    }
                }
                Ok(found)
            }
            _ => Err(Error::InvalidProgram),
        }
    }
}
