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
use array::Selection;
use items::Stack;
use pg::container::ContainerCursor;

struct Branch<'s, 'd> {
    step: usize,
    items: Pending<'s, 'd>,
}

enum Pending<'s, 'd> {
    Values {
        iter: std::vec::IntoIter<Item<'d>>,
        _charge: Charge,
    },
    Array(Selection<'s, 'd>),
    Unwrap(Children<'d>),
    Members(Children<'d>),
    KeyValue(Item<'d>, ContainerCursor),
    Descend(Descendants<'d>),
}

impl<'s, 'd> Branch<'s, 'd> {
    fn values(step: usize, list: Items<'d>) -> Self {
        Self {
            step,
            items: Pending::Values {
                iter: list.values.into_iter(),
                _charge: list.charge,
            },
        }
    }

    fn next(&mut self, cx: &Context<'d>, scope: Scope<'_, 'd>) -> Result<Option<Item<'d>>> {
        match &mut self.items {
            Pending::Values { iter, .. } => Ok(iter.next()),
            Pending::Array(items) => items.next(cx, scope),
            Pending::Unwrap(items) | Pending::Members(items) => {
                Ok(items.next(cx)?.map(|(_, item)| item))
            }
            Pending::KeyValue(value, cursor) => cx.key_value(value, cursor),
            Pending::Descend(scan) => scan.next(cx),
        }
    }

    fn done(&self) -> bool {
        match &self.items {
            Pending::Values { iter, .. } => iter.len() == 0,
            Pending::Array(items) => items.done(),
            Pending::Unwrap(items) | Pending::Members(items) => items.done(),
            Pending::KeyValue(value, cursor) => cursor.done(value),
            Pending::Descend(_) => false,
        }
    }
}

// Resume depth-first descent only after the downstream path consumes
// this match. The same cursor handles object and array descendants.
struct Descendants<'d> {
    root: Option<Item<'d>>,
    levels: Stack<Children<'d>>,
    bounds: (u32, u32),
}

impl<'d> Descendants<'d> {
    fn next(&mut self, cx: &Context<'d>) -> Result<Option<Item<'d>>> {
        let (lo, hi) = self.bounds;
        loop {
            cx.poll()?;
            let item = if let Some(root) = self.root.take() {
                root
            } else if let Some(parent) = self.levels.values.last_mut() {
                let Some((_, child)) = parent.next(cx)? else {
                    self.levels.values.pop();
                    continue;
                };
                child
            } else {
                return Ok(None);
            };
            let depth = self.levels.values.len() as u32;
            let scalar = !item.starts_with(['{', '[']);
            if depth < hi && !scalar {
                self.levels.push(cx, Children::new(cx, item.clone())?)?;
            }
            if depth >= lo || (lo == u32::MAX && scalar) {
                return Ok(Some(item));
            }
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
        branches.push(self, Branch::values(0, roots))?;
        while let Some(branch) = branches.values.last_mut() {
            if self.complete(out) {
                break;
            }
            self.poll()?;
            let Some(item) = branch.next(self, scope)? else {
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
            let next = match step {
                _ if !unwrapped && self.lax && unwraps(step) && item.starts_with('[') => {
                    branches.push(
                        self,
                        Branch {
                            step: pos,
                            items: Pending::Unwrap(Children::new(self, item)?),
                        },
                    )?;
                    continue;
                }
                Step::Elements => Pending::Array(Selection::new(self, item, None)?),
                Step::Index(indices) => Pending::Array(Selection::new(self, item, Some(indices))?),
                Step::Members if item.starts_with('{') => {
                    Pending::Members(Children::new(self, item)?)
                }
                Step::Method(name, _) if name == "keyvalue" && item.starts_with('{') => {
                    // In lax EXISTS there is no result object to construct.
                    if pos + 1 == steps.len() && out.limit == Some(1) && self.lax {
                        if &*item != "{}" {
                            self.push(out, item)?;
                        }
                        continue;
                    }
                    Pending::KeyValue(item, ContainerCursor::default())
                }
                Step::Descend(bounds) => Pending::Descend(Descendants {
                    root: Some(item),
                    levels: Stack::default(),
                    bounds: bounds.unwrap_or((0, u32::MAX)),
                }),
                _ if pos + 1 == steps.len() => {
                    self.one(step, &item, scope, out)?;
                    continue;
                }
                _ => {
                    let mut values = Items::default();
                    self.one(step, &item, scope, &mut values)?;
                    if !values.is_empty() {
                        branches.push(self, Branch::values(pos + 1, values))?;
                    }
                    continue;
                }
            };
            branches.push(
                self,
                Branch {
                    step: pos + 1,
                    items: next,
                },
            )?;
        }
        Ok(())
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
            Step::Members | Step::Elements | Step::Index(_) | Step::Descend(_) => {
                return Err(Error::InvalidProgram)
            }
            Step::Method(..) => self.method(value, step, dest)?,
        }
        Ok(())
    }
}
