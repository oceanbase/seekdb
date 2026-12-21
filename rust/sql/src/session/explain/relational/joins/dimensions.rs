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

//! Explain independent products and filtered dimensions using the actual
//! hash build, input filters, and the slot restoration projection.
use super::*;
use query::{Comparison, Predicate};

pub(in crate::session::explain) struct Labels {
    ranges: Vec<Range>,
    filters: Vec<Option<String>>,
    keys: Vec<Option<String>>,
    residual: Option<String>,
    probes: Vec<Option<String>>,
    bitmap: Option<(String, String)>,
}

fn orient(p: &mut Predicate) {
    match p {
        Predicate::Compare {
            left: lhs,
            right: rhs,
            operator,
            ..
        } if operator.operation() == Some(Comparison::Eq)
            && matches!(&*lhs,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0) =>
        {
            std::mem::swap(lhs, rhs)
        }
        Predicate::Logical { operands, .. } => {
            for operand in operands {
                if let Expr::Predicate(p) = operand {
                    orient(p);
                }
            }
        }
        _ => {}
    }
}

impl Labels {
    pub(in super::super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let n = q.relations.len();
        if !(3..=4).contains(&n)
            || q.sources.roots.len() < 2
            || !q.order.is_empty()
            || q.grouping.is_some()
        {
            return None;
        }
        let ranges = q
            .relations
            .iter()
            .map(Range::new)
            .collect::<Option<Vec<_>>>()?;
        let mut tests = q.filter.clone();
        for (_, source) in &q.sources.nodes {
            if let Source::Join {
                kind, conditions, ..
            } = source
            {
                if *kind != JoinKind::Inner {
                    return None;
                }
                tests.extend_from_slice(conditions);
            }
        }
        let mut filters = vec![None; n];
        let mut keys = vec![None; n];
        let mut residual = None;
        let mut probes = vec![None; n];
        let mut bitmap = None;
        let local = |p: &Predicate| {
            resolver
                .local_plan_term(q, 0, &Expr::Predicate(Box::new(p.clone())))
                .ok()
        };
        for mut p in tests {
            let mut refs = Vec::new();
            p.substitute_columns(&mut |v, _| {
                refs.push(v.relation.0);
                None
            });
            refs.sort_unstable();
            refs.dedup();
            let target = match refs.as_slice() {
                [side] => filters.get_mut(*side)?,
                [0, side] if matches!(&p,Predicate::Compare{operator,..} if operator.operation()==Some(Comparison::Eq)) =>
                {
                    if let Predicate::Compare { left, right, .. } = &mut p {
                        if matches!(&*right, Expr::Column(ColumnRef::Column(v)) if v.relation.0==0)
                        {
                            std::mem::swap(left, right);
                        }
                    }
                    probes[*side] = local(&p);
                    keys.get_mut(*side)?
                }
                [0, 2, 3] => {
                    let search = || {
                        let test = local(&p)?;
                        let index = if let Predicate::Logical {
                            operator: query::LogicalOperator::Or,
                            operands,
                        } = &p
                        {
                            let mut column = None;
                            let mut parameters = Vec::new();
                            for expr in operands.iter() {
                                let Expr::Predicate(child) = expr else {
                                    return None;
                                };
                                let Predicate::Compare { left, right, .. } = &**child else {
                                    return None;
                                };
                                let (key, value) = if matches!(left,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0)
                                {
                                    (left, right)
                                } else {
                                    (right, left)
                                };
                                column = Some(resolver.local_plan_term(q, 0, key).ok()?);
                                parameters.push(resolver.plan_term(None, q, value, true).ok()?);
                            }
                            format!("({} = ANY (ARRAY[{}]))", column?, parameters.join(", "))
                        } else {
                            test.clone()
                        };
                        Some((test, index))
                    };
                    bitmap = search();
                    orient(&mut p);
                    &mut residual
                }
                _ => return None,
            };
            if target
                .replace(
                    resolver
                        .plan_term(None, q, &Expr::Predicate(Box::new(p)), refs.len() > 1)
                        .ok()?,
                )
                .is_some()
            {
                return None;
            }
        }
        if keys[1].is_none() || filters[0].is_some() {
            return None;
        }
        if n == 3 {
            if keys[2].is_none() || filters[1..].iter().any(Option::is_none) {
                return None;
            }
        } else if residual.is_none()
            || filters.iter().any(Option::is_some)
            || keys[2..].iter().any(Option::is_some)
        {
            return None;
        }
        Some(Self {
            ranges,
            filters,
            keys,
            residual,
            probes,
            bitmap,
        })
    }

    fn scan(
        &self,
        access: &Access<'_>,
        i: usize,
        input: &Inner<super::super::BindingId, sql_types::Oid>,
    ) -> Option<Vec<String>> {
        match (input, self.filters[i].as_ref()) {
            (Inner::Table(t), None) => Some(vec![self.ranges[i].scan(access, t, false)?]),
            (Inner::Query(q), Some(label)) => {
                let Node::Filter { input, predicates } = &q.root else {
                    return None;
                };
                if predicates.len() != 1 {
                    return None;
                }
                Some(vec![
                    self.ranges[i].path(access, input, false)?,
                    format!("  Filter: {label}"),
                ])
            }
            _ => None,
        }
    }

    fn hash(&self, access: &Access<'_>, node: &Node, build: usize) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner,
            method: JoinMethod::Hash { .. },
            condition,
        } = node
        else {
            return None;
        };
        if condition.predicates.len() != 1 {
            return None;
        }
        let mut lines = vec![
            "Hash Join".to_owned(),
            format!("  Hash Cond: {}", self.keys[build].as_ref()?),
        ];
        child(&mut lines, vec![self.ranges[0].path(access, outer, false)?]);
        let mut rhs = vec!["Hash".to_owned()];
        child(&mut rhs, self.scan(access, build, inner)?);
        child(&mut lines, rhs);
        Some(lines)
    }

    pub(in super::super) fn render(
        self,
        access: &Access<'_>,
        mut node: &Node,
    ) -> Option<Vec<String>> {
        let mut slots = None;
        while let Node::Projection { input, expressions } = node {
            slots = Some(expressions);
            node = input;
        }
        let Projection::Expressions { items, .. } = slots? else {
            return None;
        };
        if let Some(lines) = self.indexed(access, node, items) {
            return Some(lines);
        }
        let Node::Join {
            outer,
            inner,
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        } = node
        else {
            return None;
        };
        if condition.predicates.len() != 1 || condition.reuse != InnerReuse::Scan {
            return None;
        }
        let mut rows = vec!["Nested Loop".to_owned()];
        if let Some(label) = &self.residual {
            let Node::Join {
                outer: left,
                inner: right,
                condition: c,
                method: JoinMethod::NestedLoop { probe: None },
            } = &**outer
            else {
                return None;
            };
            let Inner::Query(hash) = inner else {
                return None;
            };
            if !c.predicates.is_empty() || c.reuse != InnerReuse::Scan {
                return None;
            }
            rows.push(format!("  Join Filter: {label}"));
            let mut product = vec!["Nested Loop".to_owned()];
            child(
                &mut product,
                vec![self.ranges[2].path(access, left, false)?],
            );
            child(&mut product, self.scan(access, 3, right)?);
            child(&mut rows, product);
            child(&mut rows, self.hash(access, &hash.root, 1)?);
        } else {
            let mut build = 1;
            for (i, item) in items.iter().enumerate() {
                let ProjectionItem::Forward(slot) = item else {
                    return None;
                };
                if slot.0 != i {
                    build = 2;
                    break;
                }
            }
            rows.push(format!("  Join Filter: {}", self.keys[3 - build].as_ref()?));
            child(&mut rows, self.hash(access, outer, build)?);
            child(&mut rows, self.scan(access, 3 - build, inner)?);
        }
        Some(rows)
    }
}

impl Labels {
    fn indexed(
        &self,
        access: &Access<'_>,
        node: &Node,
        items: &[ProjectionItem],
    ) -> Option<Vec<String>> {
        use plan::{IndexSearch, ScanAccess};
        use singleton::nested;
        if let Node::Join {
            outer,
            inner,
            method: JoinMethod::Hash { .. },
            ..
        } = node
        {
            let (driving, scan, probe) = nested(project(outer))?;
            let Node::Scan {
                table,
                access:
                    ScanAccess::Secondary {
                        index,
                        key: IndexSearch::OuterBitmapKeys(_) | IndexSearch::OuterBitmap(_),
                    },
            } = scan
            else {
                return None;
            };
            if !probe.lateral {
                return None;
            }
            let Node::Join {
                outer: left,
                inner: right,
                method: JoinMethod::NestedLoop { probe: None },
                ..
            } = project(driving)
            else {
                return None;
            };
            let mut product = vec!["Nested Loop".into()];
            child(
                &mut product,
                vec![self.ranges[2].path(access, left, false)?],
            );
            child(&mut product, self.scan(access, 3, right)?);
            let (recheck, test) = self.bitmap.as_ref()?;
            let mut heap = vec![
                format!(
                    "Bitmap Heap Scan on {}",
                    self.ranges[0].relation(access, table, false)?
                ),
                format!("  Recheck Cond: {recheck}"),
            ];
            child(
                &mut heap,
                vec![
                    format!(
                        "Bitmap Index Scan on {}",
                        movable::index(access, table, *index)?.0
                    ),
                    format!("  Index Cond: {test}"),
                ],
            );
            let mut probe = vec!["Nested Loop".into()];
            child(&mut probe, product);
            child(&mut probe, heap);
            let mut hash = vec!["Hash".into()];
            child(&mut hash, self.scan(access, 1, inner)?);
            let mut lines = vec![
                "Hash Join".into(),
                format!("  Hash Cond: {}", self.keys[1].as_ref()?),
            ];
            child(&mut lines, probe);
            child(&mut lines, hash);
            return Some(lines);
        }
        let (driver, child_plan, first) = nested(node)?;
        let (second, scan, probe) = nested(child_plan)?;
        let Node::Scan {
            access:
                ScanAccess::Secondary {
                    key: IndexSearch::OuterTuple { slots, .. },
                    ..
                },
            ..
        } = scan
        else {
            return None;
        };
        let [a, b] = slots.as_slice() else {
            return None;
        };
        if !first.lateral || !probe.lateral || self.ranges.len() != 3 {
            return None;
        }
        // The projection restores logical columns from (driver, second, fact).
        // The first slot past the fact columns belongs to range one.
        let ProjectionItem::Forward(start) = items.first()? else {
            return None;
        };
        let ProjectionItem::Forward(one) = items.get(items.len().checked_sub(start.0)?)? else {
            return None;
        };
        let i = if one.0 == 0 { 1 } else { 2 };
        let j = 3 - i;
        let (x, y) = if a.0 < b.0 { (i, j) } else { (j, i) };
        let filtered = |n: usize, node: &Node| {
            let Node::Filter { input, .. } = node else {
                return None;
            };
            Some(vec![
                self.ranges[n].path(access, input, false)?,
                format!("  Filter: {}", self.filters[n].as_ref()?),
            ])
        };
        let mut right = vec!["Nested Loop".into()];
        child(&mut right, filtered(j, second)?);
        child(
            &mut right,
            vec![
                self.ranges[0].path(access, scan, false)?,
                format!(
                    "  Index Cond: ({} AND {})",
                    self.probes[x].as_ref()?,
                    self.probes[y].as_ref()?
                ),
            ],
        );
        let mut root = vec!["Nested Loop".into()];
        child(&mut root, filtered(i, driver)?);
        child(&mut root, right);
        Some(root)
    }
}
