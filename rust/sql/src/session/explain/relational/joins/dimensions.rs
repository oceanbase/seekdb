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
                    keys.get_mut(*side)?
                }
                [0, 2, 3] => {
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
