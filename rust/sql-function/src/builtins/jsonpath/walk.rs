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

//! Visit each match through the rest of its path before taking a sibling.
//! Keep continuations off the Rust call stack for long accessor chains.
use super::*;

struct Branch {
    step: usize,
    items: Pending,
    error: Option<Error>,
}

enum Pending {
    Values(std::vec::IntoIter<Item>),
    Array(pg::ArrayCursor<String>),
}

impl Pending {
    fn next(&mut self, cx: &Context<'_>) -> Result<Option<Item>> {
        match self {
            Self::Values(values) => Ok(values.next()),
            Self::Array(cursor) => {
                cx.poll()?;
                array::read(cursor)?
                    .map(|(raw, id)| cx.array_item(raw, id, 0))
                    .transpose()
            }
        }
    }
}

impl Context<'_> {
    pub(super) fn keep_prefix(&self) -> bool {
        self.silent && matches!(self.mode, Mode::Query | Mode::Match)
    }

    // Only terminal lists have a limit. Strict EXISTS must visit the rest
    // of the sequence to detect errors even when it has a match.
    pub(super) fn complete(&self, out: &Items) -> bool {
        out.full()
            && match self.mode {
                Mode::Exists => self.lax,
                Mode::Match => self.silent,
                Mode::Query | Mode::Table => false,
            }
    }

    pub(super) fn walk(
        &self,
        roots: Items,
        steps: &[Step],
        scope: Scope<'_>,
        terminal: bool,
    ) -> Result<Items> {
        let limit = match (terminal, self.mode) {
            (true, Mode::Exists) => Some(1),
            (true, Mode::Match) => Some(2),
            _ => None,
        };
        let mut out = Items {
            limit,
            ..Items::default()
        };
        let result = self.visit(roots, steps, scope, &mut out);
        match result {
            Err(e) if terminal && self.keep_prefix() && soft(&e) => Ok(out),
            other => other.map(|()| out),
        }
    }

    fn visit(&self, roots: Items, steps: &[Step], scope: Scope<'_>, out: &mut Items) -> Result<()> {
        let mut branches = vec![Branch {
            step: 0,
            items: Pending::Values(roots.values.into_iter()),
            error: None,
        }];
        while let Some(branch) = branches.last_mut() {
            let Some(mut item) = branch.items.next(self)? else {
                if let Some(error) = branch.error.take() {
                    return Err(error);
                }
                branches.pop();
                continue;
            };
            let pos = branch.step;
            // A keyvalue() result becomes a base object when visited, so
            // descendants receive IDs before the next sibling object.
            if pos > 0 && matches!(&steps[pos - 1], Step::Method(name, _) if name == "keyvalue") {
                item.id = self.generated.get() * OBJECT_ID_STRIDE;
                self.generated.set(self.generated.get() + 1);
            }
            if pos + 1 == steps.len() {
                self.apply(&steps[pos], &item, scope, out)?;
                if self.complete(out) {
                    break;
                }
            } else if matches!(steps[pos], Step::Elements) && item.starts_with('[') {
                branches.push(Branch {
                    step: pos + 1,
                    items: Pending::Array(self.cursor(item.raw, item.id)?),
                    error: None,
                });
            } else {
                let mut next = Items::default();
                // A step can yield several items before failing. Complete
                // their descendants before propagating the pending error.
                let error = match self.apply(&steps[pos], &item, scope, &mut next) {
                    Ok(()) => None,
                    Err(e) if soft(&e) => Some(e),
                    Err(e) => return Err(e),
                };
                branches.push(Branch {
                    step: pos + 1,
                    items: Pending::Values(next.values.into_iter()),
                    error,
                });
            }
        }
        Ok(())
    }

    fn apply(&self, step: &Step, value: &Item, scope: Scope<'_>, dest: &mut Items) -> Result<()> {
        self.poll()?;
        let unwrap = match step {
            Step::Key(_) | Step::Members | Step::Filter(_) => true,
            Step::Method(name, _) => !matches!(name.as_str(), "type" | "size"),
            _ => false,
        };
        if self.lax && unwrap && value.starts_with('[') {
            let mut cursor = self.cursor(value.raw.as_str(), value.id)?;
            while let Some((raw, id)) = array::read(&mut cursor)? {
                self.poll()?;
                let v = self.array_item(raw, id, 0)?;
                self.one(step, &v, scope, dest)?;
                if self.complete(dest) {
                    break;
                }
            }
            Ok(())
        } else {
            self.one(step, value, scope, dest)
        }
    }

    fn one(&self, step: &Step, value: &Item, scope: Scope<'_>, dest: &mut Items) -> Result<()> {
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
                let field = if self.with_ids {
                    value
                        .members(true)?
                        .into_iter()
                        .find(|(k, _)| k.as_ref() == Some(key))
                        .map(|(_, v)| v)
                } else {
                    member(value, key)?.map(Item::from)
                };
                if let Some(v) = field {
                    self.push(dest, v)?;
                } else if !self.lax {
                    return Err(report(
                        SqlState::SQL_JSON_MEMBER_NOT_FOUND,
                        format!(r#"JSON object does not contain key "{key}""#),
                    ));
                }
            }
            Step::Members => {
                for (_, v) in value.members(self.with_ids)? {
                    self.push(dest, v)?;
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
                    self.push(dest, value.to_owned())?;
                }
            }
            Step::Elements | Step::Index(_) => {
                let scalar = !value.starts_with('[');
                if scalar && !self.lax {
                    let prefix = if matches!(step, Step::Elements) {
                        "wildcard "
                    } else {
                        ""
                    };
                    return Err(report(
                        SqlState::SQL_JSON_ARRAY_NOT_FOUND,
                        format!("jsonpath {prefix}array accessor can only be applied to an array"),
                    ));
                }
                if let Step::Index(ranges) = step {
                    self.subscripts(value, ranges, scope, dest)?;
                } else if scalar {
                    self.push(dest, value.clone())?;
                } else {
                    self.elements(value, dest)?;
                }
            }
            Step::Descend(bounds) => {
                let (lo, hi) = bounds.unwrap_or((0, u32::MAX));
                let mut stack = vec![Pending::Values(vec![value.clone()].into_iter())];
                while !stack.is_empty() && !self.complete(dest) {
                    self.poll()?;
                    let depth = (stack.len() - 1) as u32;
                    let Some(item) = stack.last_mut().ok_or(Error::InvalidProgram)?.next(self)?
                    else {
                        stack.pop();
                        continue;
                    };
                    let scalar = !item.starts_with(['{', '[']);
                    if depth >= lo || (lo == u32::MAX && scalar) {
                        self.push(dest, item.clone())?;
                    }
                    if depth < hi && !scalar && !self.complete(dest) {
                        stack.push(if item.starts_with('[') {
                            Pending::Array(self.cursor(item.raw, item.id)?)
                        } else {
                            let fields = item.members(self.with_ids)?;
                            Pending::Values(
                                fields
                                    .into_iter()
                                    .map(|(_, v)| v)
                                    .collect::<Vec<_>>()
                                    .into_iter(),
                            )
                        });
                    }
                }
            }
            Step::Method(..) => self.method(value, step, dest)?,
        }
        Ok(())
    }
}
