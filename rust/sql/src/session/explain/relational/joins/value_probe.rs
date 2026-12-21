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

//! Count through a folded singleton VALUES key or an index probe
//! parameterized by each row of the lateral VALUES scan.
use super::super::quote;
use super::*;
use executor::plan::{IndexSearch, ProjectionItem as Item, ScanAccess};

pub(in crate::session::explain) struct Labels {
    first: Range,
    second: Range,
}

impl Labels {
    pub(in super::super) fn capture(_: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, RangeTableEntry::Derived {
            lateral: true,
            query,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if !q.filter.is_empty()
            || !q.having.is_empty()
            || !q.order.is_empty()
            || !q
                .projection
                .iter()
                .any(|p| p.expression.contains_aggregate())
            || !query.options.values_list
            || query.projection.len() != 1
        {
            return None;
        }
        Some(Self {
            first: Range::new(a)?,
            second: Range::new(b)?,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Aggregate {
            input, keys, sets, ..
        } = node
        else {
            return None;
        };
        if !keys.is_empty() || !sets.is_empty() {
            return None;
        }
        let Node::Projection {
            input,
            expressions: Projection::Prefix(0),
        } = input.as_ref()
        else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Query(plan),
            method,
            condition,
        } = input.as_ref()
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::Matches) || !condition.predicates.is_empty() {
            return None;
        }
        let (lookup, [Item::Forward(slot)]) = singleton::items(&plan.root)? else {
            return None;
        };
        let rows = match method {
            JoinMethod::Merge { keys } if !condition.lateral => {
                let [(key, inner)] = keys.as_slice() else {
                    return None;
                };
                if inner.0 != 0 {
                    return None;
                }
                let a = ordered::input_name(access, outer, key.0)?;
                let b = ordered::input_name(access, lookup, slot.0)?;
                let cond = format!(
                    "  Merge Cond: ({}.{} = {}.{})",
                    quote(self.first.alias.clone()),
                    a,
                    quote(self.second.alias.clone()),
                    b
                );
                scope::join(
                    "Merge Join",
                    Some(cond),
                    vec![self.first.path(access, outer, false)?],
                    vec![self.second.path(access, lookup, false)?],
                )
            }
            JoinMethod::NestedLoop { probe: None } if condition.lateral => {
                let (driver, Node::ValueRows { .. }, c) = singleton::nested(outer)? else {
                    return None;
                };
                if !c.lateral
                    || !matches!(c.output, JoinOutput::Matches)
                    || !c.predicates.is_empty()
                {
                    return None;
                }
                let Node::Scan {
                    access:
                        ScanAccess::Secondary {
                            key: IndexSearch::Outer { slot: key, .. },
                            ..
                        },
                    ..
                } = lookup
                else {
                    return None;
                };
                let prefix = scope::join(
                    "Nested Loop",
                    None,
                    vec![self.first.path(access, driver, false)?],
                    vec![r#"Values Scan on "*VALUES*""#.into()],
                );
                let param = r#""*VALUES*".column1"#;
                let probe = lookup_order::lookup(access, &self.second, lookup, param)?;
                let inner = match condition.reuse {
                    InnerReuse::Scan => probe,
                    InnerReuse::Memoize { slot, .. } if slot == *key => {
                        let mut lines = vec![
                            "Memoize".into(),
                            format!("  Cache Key: {param}"),
                            "  Cache Mode: logical".into(),
                        ];
                        child(&mut lines, probe);
                        lines
                    }
                    _ => return None,
                };
                scope::join("Nested Loop", None, prefix, inner)
            }
            _ => return None,
        };
        Some(scope::wrap("Aggregate", rows))
    }
}
