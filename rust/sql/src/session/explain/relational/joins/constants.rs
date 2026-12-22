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

//! Bind pulled-up constants to scans without discarding the names of
//! tables that still determine the multiplicity of the input.
use super::*;
use optimizer::constant_join::Input;
use query::{Comparison, Predicate};

struct Scan {
    range: Range,
    terms: Vec<(u64, String, String)>,
}
pub(in crate::session::explain) struct Labels {
    scans: Vec<Scan>,
    predicate: String,
}

fn driver<'a, 's>(q: &'a Query<'s>, i: usize) -> Option<&'a Query<'s>> {
    match q.relations.get(i)? {
        RangeTableEntry::Derived { query, .. } => Some(query),
        _ => None,
    }
}

impl Labels {
    pub(in super::super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let path = optimizer::constant_join::prove(q)?;
        let pair = driver(q, path.hub)?;
        let mut predicate = None;
        let mut scans = Vec::new();
        for input in path.order {
            let mut terms = Vec::new();
            let range = match input {
                Input::Driver(i) => {
                    let mut range = Range::new(driver(pair, i)?.relations.first()?)?;
                    for prev in 0..i {
                        if let Some(e) = driver(pair, prev)?.relations.first() {
                            if Range::new(e)?.alias == range.alias {
                                range.alias.push_str("_1");
                            }
                        }
                    }
                    range
                }
                Input::Table(i) => {
                    for p in &path.tests {
                        let Predicate::Compare {
                            left,
                            right,
                            operator,
                            ..
                        } = p
                        else {
                            return None;
                        };
                        let Expr::Column(ColumnRef::Column(v)) = left else {
                            return None;
                        };
                        if v.relation.0 != i {
                            continue;
                        }
                        let join = right.depends_on_row();
                        let term = resolver
                            .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), join)
                            .ok()?;
                        if join {
                            predicate = Some(term);
                            continue;
                        }
                        let key = v.catalog_id()?.0;
                        if operator.operation() == Some(Comparison::Eq) {
                            let l = resolver.plan_term(None, q, left, false).ok()?;
                            let r = resolver.plan_term(None, q, right, false).ok()?;
                            terms.insert(0, (key, term, format!("({l} = ({r}))")));
                        } else {
                            terms.push((key, term.clone(), term));
                        }
                    }
                    Range::new(q.relations.get(i)?)?
                }
            };
            scans.push(Scan { range, terms });
        }
        Some(Self {
            scans,
            predicate: predicate?,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let mut scans = self.scans.into_iter();
        let mut predicate = Some(self.predicate);
        let lines = tree(node, access, &mut scans, &mut predicate)?;
        (scans.next().is_none() && predicate.is_none()).then_some(lines)
    }
}

fn tree(
    node: &Node,
    access: &Access<'_>,
    scans: &mut impl Iterator<Item = Scan>,
    predicate: &mut Option<String>,
) -> Option<Vec<String>> {
    if let Node::Join {
        outer,
        inner,
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    } = node
    {
        if condition.output != JoinOutput::Matches
            || condition.reuse != InnerReuse::Scan
            || condition.lateral
            || condition.left_nulls.is_some()
        {
            return None;
        }
        let mut rows = vec!["Nested Loop".to_owned()];
        match condition.predicates.len() {
            0 => {}
            1 => rows.push(format!("  Join Filter: {}", predicate.take()?)),
            _ => return None,
        }
        child(&mut rows, tree(outer, access, scans, predicate)?);
        let Inner::Query(q) = inner else { return None };
        child(&mut rows, tree(&q.root, access, scans, predicate)?);
        return Some(rows);
    }
    let Scan { range, terms } = scans.next()?;
    let node = match node {
        Node::Filter { input, predicates } if predicates.len() == terms.len() => input.as_ref(),
        _ if terms.is_empty() => node,
        _ => return None,
    };
    let mut rows = vec![range.path(access, node, false)?];
    let key = match node {
        Node::Scan {
            table,
            access:
                plan::ScanAccess::Secondary {
                    index,
                    key: plan::IndexSearch::Point(_),
                },
        } => Some(
            access
                .binding(table)
                .ok()?
                .table
                .logical_indexes()
                .find(|i| i.oid == *index)?
                .column,
        ),
        Node::Scan {
            access: plan::ScanAccess::Table(_),
            ..
        } => None,
        _ => return None,
    };
    let mut index = Vec::new();
    let mut filters = Vec::new();
    for (id, plain, bound) in terms {
        if Some(id) == key {
            index.push(bound)
        } else {
            filters.push(plain)
        }
    }
    if !index.is_empty() {
        rows.push(format!("  Index Cond: {}", conjunction(&index)));
    }
    if !filters.is_empty() {
        rows.push(format!("  Filter: {}", conjunction(&filters)));
    }
    Some(rows)
}
