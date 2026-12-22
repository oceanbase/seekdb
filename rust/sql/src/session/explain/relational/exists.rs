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

//! An integer equality under EXISTS can probe a hash set or stay
//! correlated when a nontrivial LIMIT must precede the existence test.
use super::*;

pub(in crate::session::explain) struct Labels {
    outer: Range,
    inner: Range,
    hash: String,
    restricted: Option<(String, String, String)>,
    local: String,
    negated: bool,
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        child: &Query<'_>,
        negated: bool,
    ) -> Option<Self> {
        let [left] = q.relations.as_slice() else {
            return None;
        };
        let [right] = child.relations.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left: a,
            operator,
            right: b,
            ..
        }] = child.filter.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq)
            || !a.sql_type()?.is_signed_integer()
            || !b.sql_type()?.is_signed_integer()
        {
            return None;
        }
        let (value, inner, reverse) = match (a, b) {
            (Expr::OuterColumn { levels: 1, value }, e @ Expr::Column(_)) => (value, e, false),
            (e @ Expr::Column(_), Expr::OuterColumn { levels: 1, value }) => (value, e, true),
            _ => return None,
        };
        let key = resolver
            .plan_term(None, q, &Expr::Column(value.clone()), true)
            .ok()?;
        let field = resolver.plan_term(None, child, inner, false).ok()?;
        let rhs = resolver.plan_term(None, child, inner, true).ok()?;
        let outer = Range::new(left)?;
        let mut inner = Range::new(right)?;
        if inner.alias == outer.alias {
            inner.alias.push_str("_1");
        }
        let local = if reverse {
            format!("({field} = {key})")
        } else {
            format!("({key} = {field})")
        };
        Some(Self {
            outer,
            inner,
            hash: format!("({key} = {rhs})"),
            restricted: q
                .filter
                .iter()
                .find(|p| matches!(p, Predicate::Compare { .. }))
                .and_then(|p| {
                    let cond = resolver
                        .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), false)
                        .ok()?;
                    Some((format!("({rhs} = {key})"), key, cond))
                }),
            local,
            negated,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        if let Node::Gather {
            input,
            splits,
            keys,
            ..
        } = node
        {
            let Node::Join {
                outer,
                inner: Inner::Table(build),
                method: plan::JoinMethod::Hash { .. },
                condition,
            } = input.as_ref()
            else {
                return None;
            };
            if !keys.is_empty() || condition.output != plan::JoinOutput::Semi {
                return None;
            }
            let Node::Projection { input, .. } = outer.as_ref() else {
                return None;
            };
            let Node::Filter { input, .. } = input.as_ref() else {
                return None;
            };
            let table = super::base(input)?;
            let (_, _, filter) = self.restricted?;
            return Some(vec![
                "Gather".into(),
                format!("  Workers Planned: {}", splits.len() + 1),
                "  ->  Parallel Hash Semi Join".into(),
                format!("        Hash Cond: {}", self.hash),
                format!(
                    "        ->  Parallel {}",
                    self.outer.scan(access, table, false)?
                ),
                format!("              Filter: {filter}"),
                "        ->  Parallel Hash".into(),
                format!(
                    "              ->  Parallel {}",
                    self.inner.scan(access, build, false)?
                ),
            ]);
        }
        if let Node::Join {
            outer,
            inner: Inner::Query(candidates),
            method: plan::JoinMethod::MergeRightAnti { .. },
            ..
        } = node
        {
            let (join, key, filter) = self.restricted?;
            let Node::Sort { input, .. } = &candidates.root else {
                return None;
            };
            let Node::Filter { input, .. } = input.as_ref() else {
                return None;
            };
            let Node::Scan {
                table,
                access:
                    ScanAccess::Secondary {
                        index,
                        key: plan::IndexSearch::Tuple(search),
                    },
            } = input.as_ref()
            else {
                return None;
            };
            if !search.bitmap || search.heap.is_none() {
                return None;
            }
            let binding = access.binding(table).ok()?;
            let (_, leaf) = binding.leaves().next()?;
            let storage = leaf.logical_indexes().find(|i| i.oid == *index)?;
            let name = quote(String::from_utf8(storage.name.to_vec()).ok()?);
            let relation = self.outer.relation(access, table, false)?;
            let probe = self.inner.path(access, outer, false)?;
            return Some(vec![
                "Merge Right Anti Join".into(),
                format!("  Merge Cond: {join}"),
                format!("  ->  {probe}"),
                "  ->  Sort".into(),
                format!("        Sort Key: {key}"),
                format!("        ->  Bitmap Heap Scan on {relation}"),
                format!("              Recheck Cond: {filter}"),
                format!("              ->  Bitmap Index Scan on {name}"),
                format!("                    Index Cond: {filter}"),
            ]);
        }
        if let Node::SubqueryFilter {
            outer,
            inner,
            test:
                SubqueryTest::Exists {
                    negated,
                    membership: Some(_),
                    ..
                },
            ..
        } = node
        {
            let rhs = match inner {
                Inner::Table(table) => self.inner.scan(access, table, false)?,
                Inner::Query(plan) => self.inner.path(access, &plan.root, false)?,
            };
            let kind = if *negated { "Anti" } else { "Semi" };
            return Some(vec![
                format!("Hash {kind} Join"),
                format!("  Hash Cond: {}", self.hash),
                format!("  ->  {}", self.outer.scan(access, base(outer)?, false)?),
                "  ->  Hash".into(),
                format!("        ->  {rhs}"),
            ]);
        }
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let Node::ScalarApply { outer, probes } = &**input else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        if !matches!(probe.kind, plan::ProbeKind::Exists) || probe.independent {
            return None;
        }
        let Node::Limit { input, .. } = &probe.input else {
            return None;
        };
        let Node::Projection { input, .. } = &**input else {
            return None;
        };
        let Node::Filter { input, predicates } = &**input else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let Node::BindOuter { input } = &**input else {
            return None;
        };
        let test = "EXISTS(SubPlan exists_1)";
        let filter = if self.negated {
            format!("(NOT {test})")
        } else {
            test.to_owned()
        };
        Some(vec![
            self.outer.scan(access, base(outer)?, false)?,
            format!("  Filter: {filter}"),
            "  SubPlan exists_1".into(),
            "    ->  Limit".into(),
            format!(
                "          ->  {}",
                self.inner.scan(access, base(input)?, false)?
            ),
            format!("                Filter: {}", self.local),
        ])
    }
}
