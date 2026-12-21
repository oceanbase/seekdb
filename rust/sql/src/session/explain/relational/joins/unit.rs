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

//! The null-producing side of a singleton join still contributes
//! columns to a record. Resolve them at their original projection level.
use super::super::{base, Tree as PlanTree};
use super::*;
use scalar::PhysicalExprKind as Kind;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    peer: Range,
    output: Vec<String>,
    driver_fields: Vec<String>,
    peer_fields: Vec<String>,
    row: String,
    constant: Vec<String>,
    driver_filter: Vec<String>,
    row_filter: Vec<String>,
    inner: usize,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [driver, second, third] = q.relations.as_slice() else {
            return None;
        };
        if q.order.is_empty() || q.grouping.is_some() || q.options.distinct {
            return None;
        }
        let (inner, peer, entry) = if matches!(second, RangeTableEntry::Derived { .. }) {
            (1, third, second)
        } else {
            (2, second, third)
        };
        let RangeTableEntry::Derived {
            query: sub,
            lateral: true,
            ..
        } = entry
        else {
            return None;
        };
        let [RangeTableEntry::Derived {
            joined: true,
            query: pair,
            ..
        }] = sub.relations.as_slice()
        else {
            return None;
        };
        let [RangeTableEntry::Derived { query: left, .. }, RangeTableEntry::Derived { query: right, .. }] =
            pair.relations.as_slice()
        else {
            return None;
        };
        if !left.relations.is_empty() || !right.relations.is_empty() {
            return None;
        }
        let [item] = sub.projection.as_slice() else {
            return None;
        };
        let fields = |leaf: &Query<'_>| {
            leaf.projection
                .iter()
                .map(|p| {
                    // A joined alias wraps a source tree without adding
                    // a new scope to the leaf's original SQL reference.
                    match &p.expression {
                        Expr::OuterColumn { value, .. } => r
                            .plan_term(None, q, &Expr::Column(value.clone()), true)
                            .ok(),
                        e => r.plan_term(None, leaf, e, true).ok(),
                    }
                })
                .collect::<Option<Vec<_>>>()
        };
        let mut inputs = fields(left)?;
        let constant = fields(right)?;
        inputs.extend(constant.iter().map(|v| format!("({v})")));
        let inputs = [inputs];
        let row = r.row_plan_term(sub, &inputs, &item.expression).ok()?;
        let row_filter = sub
            .filter
            .iter()
            .map(|p| {
                r.row_plan_term(sub, &inputs, &Expr::Predicate(Box::new(p.clone())))
                    .ok()
            })
            .collect::<Option<_>>()?;
        let driver_filter = q
            .filter
            .iter()
            .map(|p| {
                r.plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
                    .ok()
            })
            .collect::<Option<_>>()?;
        let mut labels = [vec![], vec![], vec![]];
        labels[inner].push(format!("({row})"));
        let mut driver_fields = vec![];
        let mut peer_fields = vec![];
        let mut output = vec![];
        for t in &q.projection {
            let Expr::Column(ColumnRef::Column(v)) = &t.expression else {
                return None;
            };
            let name = r.input_plan_term(q, &labels, &t.expression).ok()?;
            if v.relation.0 == 0 {
                driver_fields.push(name.clone())
            } else if v.relation.0 != inner {
                peer_fields.push(name.clone())
            }
            output.push(name);
        }
        Some(Self {
            driver: Range::new(driver)?,
            peer: Range::new(peer)?,
            driver_fields,
            peer_fields,
            output,
            row,
            constant,
            driver_filter,
            row_filter,
            inner,
        })
    }

    fn singleton(&self, t: &mut PlanTree, unit: &Node) -> Option<()> {
        let (mut bound, _) = singleton::items(unit)?;
        if let Node::Filter { input, predicates } = bound {
            if predicates.len() != self.row_filter.len() {
                return None;
            }
            bound = input;
        } else if !self.row_filter.is_empty() {
            return None;
        }
        let Node::BindOuter { input } = bound else {
            return None;
        };
        let Node::BindOuter { input } = project(input) else {
            return None;
        };
        let (l, r, c) = singleton::nested(input)?;
        if c.reuse != InnerReuse::Empty
            || !matches!(c.output, JoinOutput::PreserveLeft { .. })
            || !matches!(project(l),Node::BindOuter{input} if matches!(**input,Node::OneRow))
        {
            return None;
        }
        let (b, items) = singleton::items(r)?;
        if items.len() != self.constant.len()
            || !items
                .iter()
                .all(|i| matches!(i, ProjectionItem::Constant(_)))
            || !matches!(b,Node::BindOuter{input} if matches!(**input,Node::OneRow))
        {
            return None;
        }
        let [p] = c.predicates.as_slice() else {
            return None;
        };
        let test = match p.kind() {
            Kind::Truth(x) => x,
            _ => p,
        };
        if !matches!(test.kind(),Kind::Constant(v) if v.as_i64().ok()==Some(Some(0))) {
            return None;
        }
        t.node("Nested Loop Left Join", std::slice::from_ref(&self.row));
        t.attr("Join Filter", "false");
        t.filter("Filter", &self.row_filter);
        let depth = t.pad.len();
        t.node("Result", &[]);
        t.pad.truncate(depth);
        t.node("Result", &self.constant);
        t.attr("One-Time Filter", "false");
        Some(())
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Sort { input, keys, .. } = node else {
            return None;
        };
        let mut t = PlanTree {
            lines: vec![],
            pad: String::new(),
            verbose: true,
        };
        t.node("Sort", &self.output);
        let order = keys
            .iter()
            .map(|k| {
                if !k.descending && !k.nulls_first {
                    self.output.get(k.slot.0).cloned()
                } else {
                    None
                }
            })
            .collect::<Option<Vec<_>>>()?;
        t.attr("Sort Key", &order.join(", "));
        let joined = project(input);
        let param = format!("({})", self.row);
        if self.inner == 1 {
            let Node::Join {
                outer,
                inner: Inner::Table(table),
                method,
                condition,
            } = joined
            else {
                return None;
            };
            if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
                || condition.predicates.len() != 1
            {
                return None;
            }
            let (driver, unit, c) = singleton::nested(outer)?;
            if !c.lateral || c.output != JoinOutput::Matches {
                return None;
            }
            let (probe, build) = match method {
                JoinMethod::Hash { outer, inner } => {
                    let [key] = outer.as_slice() else { return None };
                    (key, inner)
                }
                JoinMethod::HashPairs {
                    keys,
                    build_left: false,
                    ..
                } => {
                    let [(a, b)] = keys.as_slice() else {
                        return None;
                    };
                    (a, b)
                }
                _ => return None,
            };
            let (_, outputs) = singleton::items(input)?;
            if !outputs.iter().zip(&self.output).any(|(item, label)| {
                matches!(item,ProjectionItem::Forward(slot) if slot==probe) && label == &param
            }) {
                return None;
            }
            let binding = access.binding(table).ok()?;
            let name = &binding.table.codec().columns().get(build.0)?.name;
            let field = format!(
                "{}.{}",
                super::super::quote(self.peer.alias.clone()),
                super::super::quote(String::from_utf8(name.clone()).ok()?)
            );
            let mut build_output = self.peer_fields.clone();
            if !build_output.contains(&field) {
                build_output.push(field.clone());
            }
            t.node("Hash Left Join", &self.output);
            t.attr("Hash Cond", &format!("({param} = {field})"));
            let hash = t.pad.len();
            let mut out = self.driver_fields.clone();
            out.push(param);
            t.node("Nested Loop", &out);
            let depth = t.pad.len();
            t.node(
                &self.driver.path(access, driver, true)?,
                &self.driver_fields,
            );
            t.pad.truncate(depth);
            self.singleton(&mut t, unit)?;
            t.pad.truncate(hash);
            t.node("Hash", &build_output);
            t.node(&self.peer.scan(access, table, true)?, &build_output);
        } else {
            let (Node::Filter { input, predicates }, side, c) = singleton::nested(joined)? else {
                return None;
            };
            if !c.lateral
                || c.output != JoinOutput::Matches
                || predicates.len() != self.driver_filter.len()
            {
                return None;
            }
            let (peer, unit, c) = singleton::nested(side)?;
            if c.lateral
                || c.reuse != InnerReuse::Materialize
                || !matches!(c.output, JoinOutput::PreserveLeft { .. })
            {
                return None;
            }
            t.node("Nested Loop", &self.output);
            let depth = t.pad.len();
            t.node(&self.driver.path(access, input, true)?, &self.driver_fields);
            t.filter("Filter", &self.driver_filter);
            t.pad.truncate(depth);
            let mut out = self.peer_fields.clone();
            out.push(param.clone());
            t.node("Nested Loop Left Join", &out);
            let depth = t.pad.len();
            t.node(
                &self.peer.path(access, peer, true)?,
                &[parameterized::scan_fields(&self.peer, access, base(peer)?)?],
            );
            t.pad.truncate(depth);
            t.node("Materialize", &[param]);
            self.singleton(&mut t, unit)?;
        }
        Some(t.lines)
    }
}
