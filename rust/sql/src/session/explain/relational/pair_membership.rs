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

//! Row membership across a product. Resolve aliases against the actual
//! scan order, including the projection that restores the logical order.
use super::*;
use plan::{JoinMethod, JoinOutput, Projection, ProjectionItem};

pub(in crate::session::explain) struct Labels {
    single: Range,
    product: [Range; 2],
    keys: [String; 2],
    outer_product: bool,
    any: bool,
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let [child] = q.subqueries.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left: Expr::Row(items),
            operator,
            right: Expr::Quantified { any, .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        let [x, y] = items.as_slice() else {
            return None;
        };
        if verbose
            || !child.filter.is_empty()
            || child.projection.len() != 2
            || codegen::key_comparison(*operator)
                != Some(if *any {
                    query::Comparison::Eq
                } else {
                    query::Comparison::Ne
                })
        {
            return None;
        }
        let (single, a, b, outer_product) =
            match (q.relations.as_slice(), child.relations.as_slice()) {
                ([a, b], [one]) => (one, a, b, true),
                ([one], [a, b]) => (one, a, b, false),
                _ => return None,
            };
        let key = |expr| resolver.plan_term(None, q, expr, outer_product).ok();
        Some(Self {
            single: Range::new(single)?,
            product: [Range::new(a)?, Range::new(b)?],
            keys: [key(x)?, key(y)?],
            outer_product,
            any: *any,
        })
    }

    fn scans(&self, access: &Access<'_>, node: &Node) -> Option<[String; 2]> {
        let [mut a, mut b] = [&self.product[0], &self.product[1]];
        let node = if let Node::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        } = node
        {
            let ProjectionItem::Forward(first) = items.first()? else {
                return None;
            };
            if first.0 == 0
                || !items
                    .iter()
                    .any(|i| matches!(i,ProjectionItem::Forward(slot) if slot.0==0))
            {
                return None;
            }
            std::mem::swap(&mut a, &mut b);
            &**input
        } else {
            node
        };
        let Node::Join {
            outer,
            inner: Inner::Table(rhs),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = node
        else {
            return None;
        };
        if !condition.predicates.is_empty()
            || !condition.on_probes.is_empty()
            || condition.lateral
            || condition.output != JoinOutput::Matches
            || condition.reuse != InnerReuse::Materialize
        {
            return None;
        }
        Some([
            a.scan(access, base(outer)?, false)?,
            b.scan(access, rhs, false)?,
        ])
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::SubqueryFilter {
            outer,
            inner,
            predicates,
            test: SubqueryTest::Quantified { pair, any, .. },
        } = node
        else {
            return None;
        };
        if !predicates.is_empty() || *any != self.any {
            return None;
        }
        let hash = if pair.is_some() { "hashed " } else { "" };
        let [x, y] = &self.keys;
        let test = format!(
            "(ANY (({x} = ({hash}SubPlan any_1).col1) AND ({y} = ({hash}SubPlan any_1).col2)))"
        );
        let filter = if *any { test } else { format!("(NOT {test})") };
        if self.outer_product {
            let Inner::Table(table) = inner else {
                return None;
            };
            let [lhs, rhs] = self.scans(access, outer)?;
            Some(vec![
                "Nested Loop".into(),
                format!("  Join Filter: {filter}"),
                format!("  ->  {lhs}"),
                "  ->  Materialize".into(),
                format!("        ->  {rhs}"),
                "  SubPlan any_1".into(),
                format!("    ->  {}", self.single.scan(access, table, false)?),
            ])
        } else {
            let Inner::Query(plan) = inner else {
                return None;
            };
            let Node::Projection { input, .. } = &plan.root else {
                return None;
            };
            let [lhs, rhs] = self.scans(access, input)?;
            Some(vec![
                self.single.scan(access, base(outer)?, false)?,
                format!("  Filter: {filter}"),
                "  SubPlan any_1".into(),
                "    ->  Materialize".into(),
                "          ->  Nested Loop".into(),
                format!("                ->  {lhs}"),
                "                ->  Materialize".into(),
                format!("                      ->  {rhs}"),
            ])
        }
    }
}
