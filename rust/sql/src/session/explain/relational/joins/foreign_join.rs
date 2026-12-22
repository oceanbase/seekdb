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

//! Show physical hash keys and both restrictions of a constant equivalence
//! class. The remaining join can be a third index probe or another hash.
use super::super::{joined_membership::column, quote};
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 3],
    filters: [String; 2],
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, c] = q.relations.as_slice() else {
            return None;
        };
        let [p @ Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            right: Expr::SignedInteger { .. },
            operator,
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if v.relation.0 != 0 || codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let Source::Join {
            left,
            kind: JoinKind::Inner,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let Source::Join {
            conditions,
            kind: JoinKind::Inner,
            ..
        } = q.sources.get(*left)?
        else {
            return None;
        };
        let other = conditions.iter().find_map(|p| {
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(x)),
                right: Expr::Column(ColumnRef::Column(y)),
                operator,
                ..
            } = p
            else {
                return None;
            };
            if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
                return None;
            }
            if x == v && y.relation.0 == 1 {
                Some(y)
            } else if y == v && x.relation.0 == 1 {
                Some(x)
            } else {
                None
            }
        })?;
        let mut test = Expr::Predicate(Box::new(p.clone()));
        let first = r.local_plan_term(q, 0, &test).ok()?;
        test.substitute_columns(&mut |_, _| Some(Expr::Column(ColumnRef::Column(other.clone()))));
        let second = r.local_plan_term(q, 1, &test).ok()?;
        Some(Self {
            ranges: [Range::new(a)?, Range::new(b)?, Range::new(c)?],
            filters: [first, second],
        })
    }

    fn scan(&self, access: &Access<'_>, node: &Node, i: usize) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        Some(vec![
            self.ranges[i].path(access, input, false)?,
            format!("  Filter: {}", self.filters[i]),
        ])
    }

    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let [a, b, c] = &self.ranges;
        let (join, last) = match root {
            Node::IndexNestedLoopJoin(j) => (&*j.outer, Some(j)),
            _ => (root, None),
        };
        let Node::Join {
            outer,
            inner: Inner::Query(plan),
            method:
                JoinMethod::HashPairs {
                    keys,
                    build_left: true,
                    ..
                },
            ..
        } = join
        else {
            return None;
        };
        let table = filtered_table(outer)?;
        let build = scope::wrap("Hash", self.scan(access, outer, 0)?);
        let (probe, rows) = match &plan.root {
            Node::Join {
                outer: child,
                inner: Inner::Table(third),
                method:
                    JoinMethod::HashPairs {
                        keys,
                        build_left: true,
                        ..
                    },
                ..
            } if last.is_none() => {
                let [(x, y)] = keys.as_slice() else {
                    return None;
                };
                let rhs = filtered_table(child)?;
                let left = column(c, access, third, y.0)?;
                let right = column(b, access, rhs, x.0)?;
                let hash = scope::wrap("Hash", self.scan(access, child, 1)?);
                let rows = scope::join(
                    "Hash Join",
                    Some(format!("  Hash Cond: ({left} = {right})")),
                    vec![c.scan(access, third, false)?],
                    hash,
                );
                (rhs, rows)
            }
            filter @ Node::Filter { .. } if last.is_some() => {
                (filtered_table(filter)?, self.scan(access, filter, 1)?)
            }
            _ => return None,
        };
        let conditions = keys
            .iter()
            .map(|(x, y)| {
                let left = column(b, access, probe, y.0)?;
                let right = column(a, access, table, x.0)?;
                Some(format!("({left} = {right})"))
            })
            .collect::<Option<Vec<_>>>()?;
        let join = scope::join(
            "Hash Join",
            Some(format!("  Hash Cond: {}", conjunction(&conditions))),
            rows,
            build,
        );
        let Some(j) = last else { return Some(join) };
        let index = j.inner.index;
        let binding = access.binding(&j.inner.table).ok()?;
        let (_, leaf) = binding.leaves().next()?;
        let idx = leaf.logical_indexes().find(|i| i.oid == index)?;
        let name = quote(String::from_utf8(idx.name.to_vec()).ok()?);
        let relation = c.relation(access, &j.inner.table, false)?;
        let key = access
            .resolver()
            .ok()?
            .index_definition(index, 1, true)
            .ok()??;
        let value = column(a, access, table, j.outer_slot.0)?;
        let lookup = vec![
            format!("Index Scan using {name} on {relation}"),
            format!("  Index Cond: ({key} = {value})"),
        ];
        Some(scope::join("Nested Loop", None, join, lookup))
    }
}

fn filtered_table(node: &Node) -> Option<&super::super::BindingId> {
    let Node::Filter { input, .. } = node else { return None };
    super::super::base(input)
}
