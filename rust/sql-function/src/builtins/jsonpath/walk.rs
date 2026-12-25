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
    items: std::vec::IntoIter<Item>,
    error: Option<Error>,
}

impl Context<'_> {
    pub(super) fn keep_prefix(&self) -> bool {
        self.silent && matches!(self.mode, Mode::Query | Mode::Match)
    }

    // Only terminal lists have a limit. Strict EXISTS must visit the rest
    // of the sequence to detect errors even when it has a match.
    fn complete(&self, out: &Items) -> bool {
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
            items: roots.values.into_iter(),
            error: None,
        }];
        while let Some(branch) = branches.last_mut() {
            let Some(mut item) = branch.items.next() else {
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
                    items: next.values.into_iter(),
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
            for (_, v) in value.children(self.with_ids)? {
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
                        .children(true)?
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
                for (_, v) in value.children(self.with_ids)? {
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
                let array = if value.starts_with('[') {
                    value
                        .children(self.with_ids)?
                        .into_iter()
                        .map(|(_, v)| v)
                        .collect::<Vec<_>>()
                } else if self.lax {
                    vec![value.clone()]
                } else {
                    let prefix = if matches!(step, Step::Elements) {
                        "wildcard "
                    } else {
                        ""
                    };
                    return Err(report(
                        SqlState::SQL_JSON_ARRAY_NOT_FOUND,
                        format!("jsonpath {prefix}array accessor can only be applied to an array"),
                    ));
                };
                if let Step::Index(ranges) = step {
                    let last = array.len() as i64 - 1;
                    let scope = Scope {
                        last: Some(last),
                        ..scope
                    };
                    for (a, b) in ranges {
                        if self.complete(dest) {
                            break;
                        }
                        let lo = self.index(a, scope)?;
                        let hi = if let Some(b) = b {
                            self.index(b, scope)?
                        } else {
                            lo
                        };
                        if !self.lax && (lo < 0 || hi > last || lo > hi) {
                            return Err(report(
                                SqlState::INVALID_SQL_JSON_SUBSCRIPT,
                                "jsonpath array subscript is out of bounds",
                            ));
                        }
                        for i in lo.max(0)..=hi.min(last) {
                            self.push(dest, array[i as usize].to_owned())?;
                        }
                    }
                } else {
                    for v in array {
                        self.push(dest, v)?;
                    }
                }
            }
            Step::Descend(bounds) => {
                let (lo, hi) = bounds.unwrap_or((0, u32::MAX));
                let mut stack = vec![(value.to_owned(), 0u32)];
                while let Some((item, depth)) = stack.pop() {
                    self.poll()?;
                    let scalar = !item.starts_with(['{', '[']);
                    if depth < hi && !scalar {
                        for (_, child) in item.children(self.with_ids)?.into_iter().rev() {
                            stack.push((child, depth + 1));
                        }
                    }
                    if depth >= lo || (lo == u32::MAX && scalar) {
                        self.push(dest, item)?;
                    }
                }
            }
            Step::Method(..) => self.method(value, step, dest)?,
        }
        Ok(())
    }
}
