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

//! Follow each result through the remaining path before asking for a
//! sibling. Keep continuations off the Rust call stack for long paths.
use super::*;
use array::{Children, Selection};
use items::Stack;

struct Branch<'s, 'd> {
    step: usize,
    items: Pending<'s, 'd>,
    error: Option<Error>,
}

enum Pending<'s, 'd> {
    Values {
        iter: std::vec::IntoIter<Item<'d>>,
        _charge: Charge,
    },
    Array(Selection<'s, 'd>),
    Unwrap(Children<'d>),
}

impl<'s, 'd> Branch<'s, 'd> {
    fn values(step: usize, list: Items<'d>, error: Option<Error>) -> Self {
        Self {
            step,
            items: Pending::Values {
                iter: list.values.into_iter(),
                _charge: list.charge,
            },
            error,
        }
    }

    fn next(&mut self, cx: &Context<'d>, scope: Scope<'_, 'd>) -> Result<Option<Item<'d>>> {
        let item = match &mut self.items {
            Pending::Values { iter: values, .. } => values.next(),
            Pending::Array(items) => items.next(cx, scope)?,
            Pending::Unwrap(items) => items.next(cx)?.map(|(_, item)| item),
        };
        if item.is_none() {
            if let Some(error) = self.error.take() {
                return Err(error);
            }
        }
        Ok(item)
    }

    fn done(&self) -> bool {
        self.error.is_none()
            && match &self.items {
                Pending::Values { iter: values, .. } => values.len() == 0,
                Pending::Array(items) => items.done(),
                Pending::Unwrap(items) => items.done(),
            }
    }
}

fn unwraps(step: &Step) -> bool {
    match step {
        Step::Key(_) | Step::Members | Step::Filter(_) => true,
        Step::Method(name, _) => !matches!(name.as_str(), "type" | "size"),
        _ => false,
    }
}

impl<'d> Context<'d> {
    pub(super) fn keep_prefix(&self) -> bool {
        self.silent && matches!(self.mode, Mode::Query | Mode::Match)
    }

    pub(super) fn complete(&self, out: &Items) -> bool {
        out.full()
            && match out.limit {
                Some(1) => self.lax,    // EXISTS (including a nested predicate)
                Some(2) => self.silent, // MATCH
                _ => false,
            }
    }

    pub(super) fn exists(&self, expr: &Expr, scope: Scope<'_, 'd>) -> Result<bool> {
        let Expr::Access(base, steps) = expr else {
            return Ok(!self.values(expr, scope, false)?.is_empty());
        };
        let mut out = Items {
            limit: Some(1),
            ..Items::default()
        };
        self.visit(self.values(base, scope, false)?, steps, scope, &mut out)?;
        Ok(!out.is_empty())
    }

    pub(super) fn walk(
        &self,
        roots: Items<'d>,
        steps: &[Step],
        scope: Scope<'_, 'd>,
        terminal: bool,
    ) -> Result<Items<'d>> {
        let limit = match (terminal, self.mode) {
            (true, Mode::Exists) => Some(1),
            (true, Mode::Match) => Some(2),
            _ => None,
        };
        let mut out = Items {
            limit,
            materialize: terminal && self.mode != Mode::Exists,
            ..Items::default()
        };
        match self.visit(roots, steps, scope, &mut out) {
            Err(e) if terminal && self.keep_prefix() && soft(&e) => Ok(out),
            other => other.map(|()| out),
        }
    }

    fn visit(
        &self,
        roots: Items<'d>,
        steps: &[Step],
        scope: Scope<'_, 'd>,
        out: &mut Items<'d>,
    ) -> Result<()> {
        let mut branches = Stack::default();
        branches.push(self, Branch::values(0, roots, None))?;
        while let Some(branch) = branches.values.last_mut() {
            if self.complete(out) {
                break;
            }
            self.poll()?;
            let Some(mut item) = branch.next(self, scope)? else {
                branches.values.pop();
                continue;
            };
            let pos = branch.step;
            let unwrapped = matches!(branch.items, Pending::Unwrap(_));
            // Tail positions need no continuation, even for deep arrays.
            if branch.done() {
                branches.values.pop();
            }
            let Some(step) = steps.get(pos) else {
                self.push(out, item)?;
                continue;
            };
            if !unwrapped
                && pos > 0
                && matches!(&steps[pos-1],Step::Method(name,_) if name=="keyvalue")
            {
                item.id = self.generated.get() * OBJECT_ID_STRIDE;
                self.generated.set(self.generated.get() + 1);
            }
            let next = match step {
                Step::Elements | Step::Index(_) => {
                    let ranges = match step {
                        Step::Index(r) => Some(r.as_slice()),
                        _ => None,
                    };
                    Branch {
                        step: pos + 1,
                        items: Pending::Array(Selection::new(self, item, ranges)?),
                        error: None,
                    }
                }
                _ if !unwrapped && self.lax && unwraps(step) && item.starts_with('[') => Branch {
                    step: pos,
                    items: Pending::Unwrap(Children::new(self, item)?),
                    error: None,
                },
                _ if pos + 1 == steps.len() => {
                    self.one(step, &item, scope, out)?;
                    continue;
                }
                _ => {
                    let mut values = Items::default();
                    // Complete successful descendants before propagating a
                    // structural error from a later sibling in silent mode.
                    let error = match self.one(step, &item, scope, &mut values) {
                        Ok(()) => None,
                        Err(e) if soft(&e) => Some(e),
                        Err(e) => return Err(e),
                    };
                    Branch::values(pos + 1, values, error)
                }
            };
            branches.push(self, next)?;
        }
        Ok(())
    }

    pub(super) fn field(&self, value: &Item<'d>, name: &str) -> Result<Option<Item<'d>>> {
        let mut fields = Children::new(self, value.clone())?;
        while let Some((key, item)) = fields.next(self)? {
            if key.as_deref() == Some(name) {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    fn one(
        &self,
        step: &Step,
        value: &Item<'d>,
        scope: Scope<'_, 'd>,
        dest: &mut Items<'d>,
    ) -> Result<()> {
        match step {
            Step::Key(_) | Step::Members if !value.starts_with('{') => {
                if !self.lax {
                    let (code, prefix) = if matches!(step, Step::Members) {
                        (SqlState::SQL_JSON_OBJECT_NOT_FOUND, "wildcard ")
                    } else {
                        (SqlState::SQL_JSON_MEMBER_NOT_FOUND, "")
                    };
                    return Err(report(
                        code,
                        format!(
                            "jsonpath {prefix}member accessor can only be applied to an object"
                        ),
                    ));
                }
            }
            Step::Key(key) => {
                if let Some(field) = self.field(value, key)? {
                    self.push(dest, field)?;
                } else if !self.lax {
                    return Err(report(
                        SqlState::SQL_JSON_MEMBER_NOT_FOUND,
                        format!(r#"JSON object does not contain key "{key}""#),
                    ));
                }
            }
            Step::Members => {
                let mut fields = Children::new(self, value.clone())?;
                while !self.complete(dest) {
                    let Some((_, field)) = fields.next(self)? else {
                        break;
                    };
                    self.push(dest, field)?;
                }
            }
            Step::Filter(expr) => {
                if self.test(
                    expr,
                    Scope {
                        current: Some(value),
                        ..scope
                    },
                )? == Some(true)
                {
                    self.push(dest, value.clone())?;
                }
            }
            Step::Elements | Step::Index(_) => return Err(Error::InvalidProgram),
            Step::Descend(bounds) => {
                let (lo, hi) = bounds.unwrap_or((0, u32::MAX));
                let mut stack = Stack::<Children>::default();
                let mut item = value.clone();
                loop {
                    self.poll()?;
                    let depth = stack.values.len() as u32;
                    let scalar = !item.starts_with(['{', '[']);
                    if depth >= lo || (lo == u32::MAX && scalar) {
                        self.push(dest, item.clone())?;
                    }
                    if self.complete(dest) {
                        break;
                    }
                    if depth < hi && !scalar {
                        stack.push(self, Children::new(self, item)?)?;
                    }
                    loop {
                        let Some(parent) = stack.values.last_mut() else {
                            return Ok(());
                        };
                        if let Some((_, child)) = parent.next(self)? {
                            item = child;
                            break;
                        }
                        stack.values.pop();
                    }
                }
            }
            Step::Method(..) => self.method(value, step, dest)?,
        }
        Ok(())
    }
}
