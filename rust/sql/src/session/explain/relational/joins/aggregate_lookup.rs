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

//! Expand aggregate arguments in the key order of a covering index.
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use query::Predicate;
use std::collections::BTreeMap;

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 3],
    checks: Vec<String>,
    keys: BTreeMap<String, String>,
}
fn source(entry: &RangeTableEntry<'_>) -> Option<Range> {
    let RangeTableEntry::Derived {
        query,
        lateral: false,
        ..
    } = entry
    else {
        return None;
    };
    let [table] = query.relations.as_slice() else {
        return None;
    };
    let [target] = query.projection.as_slice() else {
        return None;
    };
    target
        .expression
        .contains_aggregate()
        .then(|| Range::new(table))
        .flatten()
}
fn aggregate(access: &Access<'_>, range: &Range, node: &Node) -> Option<Vec<String>> {
    let Node::Aggregate { keys, input, .. } = project(node) else {
        return None;
    };
    if !keys.is_empty() {
        return None;
    }
    Some(scope::wrap(
        "Aggregate",
        vec![range.path(access, project(input), false)?],
    ))
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [t, a, b] = q.relations.as_slice() else {
            return None;
        };
        if !q.order.is_empty() || q.filter.len() < 3 || q.grouping.is_some() {
            return None;
        }
        let ranges = [Range::new(t)?, source(a)?, source(b)?];
        let mut checks = vec![];
        let mut keys = BTreeMap::new();
        let term = |e: &Expr| r.expanded_plan_term(q, e, true).ok();
        let relation = |e: &Expr| match e {
            Expr::Column(ColumnRef::Column(v)) => Some(v.relation.0),
            _ => None,
        };
        for test in &q.filter {
            let Predicate::Compare {
                left,
                operator,
                right,
                ..
            } = test
            else {
                return None;
            };
            if codegen::key_comparison(*operator)? != query::Comparison::Eq {
                return None;
            }
            let (key, value) = match (relation(left), relation(right)) {
                (Some(0), _) => (left, right),
                (_, Some(0)) => (right, left),
                (Some(1), Some(2)) => {
                    checks.push(format!("({} = {})", term(right)?, term(left)?));
                    continue;
                }
                (Some(2), Some(1)) => {
                    checks.push(format!("({} = {})", term(left)?, term(right)?));
                    continue;
                }
                _ => return None,
            };
            keys.insert(r.plan_term(None, q, key, false).ok()?, term(value)?);
        }
        (keys.len() >= 2 && !checks.is_empty()).then_some(Self {
            ranges,
            checks,
            keys,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let [table, a, b] = self.ranges;
        let (first, inner, caller) = singleton::nested(node)?;
        let (driver, index, search) = singleton::nested(inner)?;
        if !caller.lateral
            || !search.lateral
            || !caller.predicates.is_empty()
            || search.predicates.len() != self.checks.len()
        {
            return None;
        }
        let Node::BindOuter { input: second } = project(driver) else {
            return None;
        };
        let Node::Scan {
            access:
                ScanAccess::Secondary {
                    index: oid,
                    key:
                        IndexSearch::OuterTuple {
                            slots,
                            covered: true,
                        },
                },
            ..
        } = index
        else {
            return None;
        };
        if slots.len() != self.keys.len() {
            return None;
        }
        let r = access.resolver().ok()?;
        let mut terms = vec![];
        for i in 1..=slots.len() {
            let key = r.index_definition(*oid, i as i64, true).ok()??;
            terms.push(format!("({key} = {})", self.keys.get(&key)?));
        }
        let seek = vec![
            table.scan_path(access, index, false, true)?,
            format!("  Index Cond: {}", conjunction(&terms)),
        ];
        let lookup = scope::join(
            "Nested Loop",
            Some(format!("  Join Filter: {}", conjunction(&self.checks))),
            aggregate(access, &b, second)?,
            seek,
        );
        Some(scope::join(
            "Nested Loop",
            None,
            aggregate(access, &a, first)?,
            lookup,
        ))
    }
}
