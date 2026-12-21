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

//! Describe independent semi joins using their actual group, index
//! parameters and scan aliases after pulling up their input scopes.
use super::*;
use plan::{IndexSearch, ScanAccess};
use sql_types::postgres::identifier::quote;

struct Arm {
    candidate: Range,
    witness: Range,
    extra: Range,
}

pub(in crate::session::explain) struct Labels {
    driver: Range,
    key: String,
    arms: [Arm; 2],
    fallback: Option<Box<super::Labels>>,
}

fn field(access: &Access<'_>, r: &Range, node: &Node) -> Option<String> {
    Some(format!(
        "{}.{}",
        quote(r.alias.clone()),
        ordered::input_name(access, node, 0)?
    ))
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [base, a, b] = q.relations.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Inner,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [query::Predicate::Compare { left, right, .. }] = conditions.as_slice() else {
            return None;
        };
        let driver = Range::new(base)?;
        let term = [left, right]
            .into_iter()
            .find(|e| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0))?;
        let mut used = std::collections::HashSet::from([driver.alias.clone()]);
        let mut range = |entry: &RangeTableEntry<'_>| {
            let mut item = Range::new(entry)?;
            let base = item.alias.clone();
            let mut i = 0;
            while !used.insert(item.alias.clone()) {
                i += 1;
                item.alias = format!("{base}_{i}");
            }
            Some(item)
        };
        let mut arm = |e: &RangeTableEntry<'_>| {
            let RangeTableEntry::Derived {
                query: sub,
                lateral: false,
                ..
            } = e
            else {
                return None;
            };
            let [candidate] = sub.relations.as_slice() else {
                return None;
            };
            let [probe] = sub.subqueries.as_slice() else {
                return None;
            };
            let [witness, extra] = probe.relations.as_slice() else {
                return None;
            };
            if !matches!(
                sub.filter.as_slice(),
                [query::Predicate::Exists { negated: false, .. }]
            ) {
                return None;
            }
            Some(Arm {
                candidate: range(candidate)?,
                witness: range(witness)?,
                extra: range(extra)?,
            })
        };
        Some(Self {
            driver,
            key: r.plan_term(None, q, term, true).ok()?,
            arms: [arm(a)?, arm(b)?],
            fallback: super::Labels::capture(r, q).map(Box::new),
        })
    }

    fn plan(&self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let [a, b] = &self.arms;
        let (both, driver, last) = singleton::nested(project(root))?;
        let (checked, first, recheck) = singleton::nested(both)?;
        let (matched, guard, semi) = singleton::nested(checked)?;
        let (pairs, items) = singleton::items(matched)?;
        let [_, _, ProjectionItem::Constant(prefix)] = items else {
            return None;
        };
        let (groups, second, probe) = singleton::nested(pairs)?;
        let Node::Aggregate {
            hashed: true,
            input,
            keys,
            expressions,
            sets,
            ..
        } = groups
        else {
            return None;
        };
        let (extra, bitmap, product) = singleton::nested(input)?;
        if keys.len() != 1
            || !sets.is_empty()
            || !matches!(expressions.as_slice(), [plan::AggregateExpr::GroupKey(_)])
            || product.reuse != InnerReuse::Materialize
            || !probe.lateral
            || !semi.lateral
            || semi.output != JoinOutput::Semi
            || !recheck.lateral
            || last.predicates.len() != 1
            || recheck.predicates.len() != 1
        {
            return None;
        }
        let Node::Scan {
            table,
            access:
                ScanAccess::Secondary {
                    index,
                    key: IndexSearch::Tuple(search),
                },
        } = project(bitmap)
        else {
            return None;
        };
        let [value] = search.bound.as_slice() else {
            return None;
        };
        if !search.bitmap {
            return None;
        }
        let group = field(access, &a.witness, bitmap)?;
        let heap = movable::bitmap(
            access,
            &a.witness,
            table,
            *index,
            value.as_i64().ok()??.to_string(),
            true,
        )?;
        let cross = scope::join(
            "Nested Loop",
            None,
            vec![a.extra.path(access, project(extra), false)?],
            scope::wrap("Materialize", heap),
        );
        let grouped = scope::join(
            "Nested Loop",
            None,
            {
                let mut lines = vec!["HashAggregate".into(), format!("  Group Key: {group}")];
                child(&mut lines, cross);
                lines
            },
            lookup_order::lookup(access, &b.candidate, project(second), &group)?,
        );
        let Node::Join {
            outer,
            inner: Inner::Table(extra),
            method: JoinMethod::NestedLoop { probe: None },
            ..
        } = project(guard)
        else {
            return None;
        };
        let Node::Scan {
            access:
                ScanAccess::Secondary {
                    index,
                    key:
                        IndexSearch::OuterTuple {
                            slots,
                            covered: true,
                        },
                },
            ..
        } = &**outer
        else {
            return None;
        };
        if slots.len() != 2 {
            return None;
        }
        let resolver = access.resolver().ok()?;
        let fixed = resolver.index_definition(*index, 1, true).ok()??;
        let correlated = resolver.index_definition(*index, 2, true).ok()??;
        let value = prefix.as_i64().ok()??;
        let index = vec![
            b.witness.path(access, outer, false)?,
            format!("  Index Cond: (({fixed} = {value}) AND ({correlated} = {group}))"),
        ];
        let right = scope::join(
            "Nested Loop",
            None,
            index,
            vec![b.extra.scan(access, extra, false)?],
        );
        let filtered = scope::join("Nested Loop Semi Join", None, grouped, right);
        let parameter = field(access, &b.candidate, second)?;
        let residual = field(access, &a.candidate, first)?;
        let join = scope::join(
            "Nested Loop",
            Some(format!("  Join Filter: ({residual} = {group})")),
            filtered,
            lookup_order::lookup(access, &a.candidate, project(first), &parameter)?,
        );
        Some(scope::join(
            "Nested Loop",
            Some(format!("  Join Filter: ({group} = {})", self.key)),
            join,
            vec![self.driver.path(access, driver, false)?],
        ))
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        self.plan(access, node)
            .or_else(|| self.fallback?.render(access, node))
    }
}
