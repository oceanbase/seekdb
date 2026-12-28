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

//! A subscript is evaluated only when its predecessor and all downstream
//! steps have finished. This is PG's executeNextItem order, including LAST.
use super::*;
type Subscript = (Expr, Option<Expr>);

pub(super) struct Selection<'s, 'd> {
    source: Children<'d>,
    remaining: &'s [Subscript],
    position: i64,
    lo: i64,
    hi: i64,
    last: Option<i64>,
}

fn invalid() -> Error {
    report(
        SqlState::INVALID_SQL_JSON_SUBSCRIPT,
        "jsonpath array subscript is out of bounds",
    )
}

impl<'s, 'd> Selection<'s, 'd> {
    pub(super) fn new(
        cx: &Context<'d>,
        value: Item<'d>,
        indices: Option<&'s [Subscript]>,
    ) -> Result<Self> {
        let scalar = !value.starts_with('[');
        if scalar && !cx.lax {
            let prefix = if indices.is_none() { "wildcard " } else { "" };
            return Err(report(
                SqlState::SQL_JSON_ARRAY_NOT_FOUND,
                format!("jsonpath {prefix}array accessor can only be applied to an array"),
            ));
        }
        let source = Children::new(cx, value)?;
        let last = if scalar {
            Some(0)
        } else {
            source.known_array_len().map(|len| len as i64 - 1)
        };
        // An unrestricted wildcard consumes the input directly.
        let hi = if indices.is_some() { -1 } else { i64::MAX };
        Ok(Self {
            source,
            remaining: indices.unwrap_or_default(),
            position: 0,
            lo: 0,
            hi,
            last,
        })
    }

    pub(super) fn done(&self) -> bool {
        self.remaining.is_empty()
            && (self.position > self.hi
                || self.source.done()
                || !self.source.parent.starts_with('['))
    }

    fn bounds(&mut self, cx: &Context<'d>, scope: Scope<'_, 'd>, range: &Subscript) -> Result<()> {
        let (a, b) = range;
        // Numeric lax bounds can stop at EOF. A strict slice must validate
        // both endpoints before emitting even its first item.
        if self.last.is_none()
            && (!matches!(a, Expr::Number(_))
                || b.as_ref()
                    .is_some_and(|v| !cx.lax || !matches!(v, Expr::Number(_))))
        {
            self.last = Some(cx.array_len(&self.source.parent)? as i64 - 1);
        }
        let scope = Scope {
            last: self.last,
            ..scope
        };
        let lo = cx.index(a, scope)?;
        let hi = match b {
            Some(end) => cx.index(end, scope)?,
            None => lo,
        };
        if !cx.lax && (lo < 0 || lo > hi || self.last.is_some_and(|last| hi > last)) {
            return Err(invalid());
        }
        self.lo = lo.max(0);
        self.hi = hi.min(self.last.unwrap_or(i64::MAX));
        if self.position > self.lo {
            self.position = 0;
            self.source.rewind();
        }
        Ok(())
    }

    pub(super) fn next(
        &mut self,
        cx: &Context<'d>,
        scope: Scope<'_, 'd>,
    ) -> Result<Option<Item<'d>>> {
        loop {
            while self.position <= self.hi && self.lo <= self.hi {
                if !self.source.parent.starts_with('[') {
                    self.position = 1;
                    self.hi = 0;
                    return Ok(Some(self.source.parent.clone()));
                }
                let Some((_, child)) = self.source.next(cx)? else {
                    if !cx.lax && self.hi != i64::MAX {
                        return Err(invalid());
                    }
                    break;
                };
                self.position += 1;
                if self.position > self.lo {
                    return Ok(Some(child));
                }
            }
            let Some((range, tail)) = self.remaining.split_first() else {
                return Ok(None);
            };
            self.remaining = tail;
            self.bounds(cx, scope, range)?;
        }
    }
}
