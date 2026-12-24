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

//! A positive row equality ANY cannot be true on a null-extended row
//! when at least one component is a plain Var from the nullable input.
//! If both the test and the correlation depend only on that input, evaluate
//! the subplan there and use an inner join for the surviving tuples.
use super::*;
use physical_plan::{InnerReuse, JoinCondition, JoinMethod, JoinOutput, PhysicalPlan};
use crate::SubqueryTest;
use query::{ColumnRef, Expr, JoinKind, Predicate};

pub(super) struct Required {
    key: [u64; 2],
    covered: bool,
}

fn scan(n: &LogicalPlan<'_>, side: usize) -> bool {
    matches!(n,LogicalPlan::Scan{lock:None,table,relation} if relation.0==side && table.index_hints.is_none() && table.sampling.is_none())
}

fn local(e: &Expr, child: bool) -> bool {
    match e {
        Expr::Column(ColumnRef::Column(v)) => v.relation.0 == if child { 0 } else { 1 },
        Expr::OuterColumn {
            value: ColumnRef::Column(v),
            levels: 1,
        } => child && v.relation.0 == 1,
        Expr::OuterColumn { .. } | Expr::Column(_) | Expr::Subquery { .. } => false,
        _ => !e.any_child(|c| !local(c, child)),
    }
}

pub(super) fn request(
    outer: &LogicalPlan<'_>,
    inner: &LogicalPlan<'_>,
    predicates: &[Predicate],
    test: &SubqueryTest,
    spec: &ProjectionSpec<'_>,
) -> Option<Required> {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
    } = outer
    else {
        return None;
    };
    let [on] = conditions.as_slice() else {
        return None;
    };
    if !on_probes.is_empty()
        || !scan(left, 0)
        || !scan(right, 1)
        || !scan(inner, 0)
        || !spec.filter.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec.order.is_empty()
    {
        return None;
    }
    let (a, b) = access::join_equality(on, query::RelationIndex(1))?;
    if !a.column_type.sql_type.is_signed_integer() {
        return None;
    }
    let key = [a.catalog_id()?.0, b];
    let SubqueryTest::Quantified {
        left: Expr::Row(fields),
        right: Expr::Row(outputs),
        operator,
        any: true,
    } = test
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq)
        || !fields
            .iter()
            .any(|e| matches!(e, Expr::Column(ColumnRef::Column(_))))
        || !fields.iter().all(|e| local(e, false))
        || !outputs.iter().all(|e| local(e, true))
        || predicates.iter().any(|p| p.any_child(|e| !local(e, true)))
    {
        return None;
    }
    let covered=spec.projection.iter().all(|p|matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==1 || v.catalog_id().is_some_and(|id|id.0==key[0])));
    Some(Required { key, covered })
}

impl Required {
    pub(super) fn build<'s, C: PlanCatalog>(
        self,
        outer: LogicalPlan<'s>,
        inner: LogicalPlan<'s>,
        predicates: &[Predicate],
        test: &SubqueryTest,
        spec: ProjectionSpec<'s>,
        limit: crate::RowLimit,
        catalog: &mut C,
    ) -> Result<PlannedQuery<'s, C::Table, C::Index>, C::Error> {
        let LogicalPlan::Join { left, right, .. } = outer else {
            return Err(Unsupported.into());
        };
        let mut params = Default::default();
        let mut a = input(*left, &[], &[], &[], catalog, &mut params)?;
        let b = input(*right, &[], &[], &[], catalog, &mut params)?;
        let sub = input(inner, &[], &[], &[], catalog, &mut params)?;
        let slot = |slots: &[u64], id| {
            slots
                .iter()
                .position(|k| *k == id)
                .map(InputSlot)
                .ok_or(Unsupported)
        };
        let keys = (slot(&a.slots, self.key[0])?, slot(&b.slots, self.key[1])?);
        if self.covered {
            reduce::cover_key(catalog, &mut a.source, &a.slots, &a.columns, keys.0)?;
        }
        let mut cols = vec![];
        b.append_columns(&mut cols)?;
        // Retain the range numbers of the original query without adding
        // any slots for the relation outside the subplan's scope.
        let mut bindings = PhysicalExprBuilder::join(vec![&[], &b.slots]);
        let (predicates, test) = bindings.subquery(&sub.slots, predicates, test)?;
        params.extend(bindings.parameter_types());
        let filtered = PhysicalNode::SubqueryFilter {
            outer: Box::new(outer_node(b.source)),
            inner: sub.source,
            predicates: scalar::ExpressionGroup::predicates(predicates),
            test,
        };
        let root = PhysicalNode::Join {
            outer: Box::new(outer_node(a.source)),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: filtered,
                output: sql_types::RowLayout::new(cols),
            })),
            method: JoinMethod::HashPairs {
                keys: vec![keys],
                build_left: true,
                widths: (a.slots.len(), b.slots.len()),
            },
            condition: JoinCondition {
                predicates: Default::default(),
                output: JoinOutput::Matches,
                reuse: InnerReuse::Scan,
                lateral: false,
                on_probes: vec![],
                left_nulls: None,
                parent_width: 0,
            },
        };
        let mut plan =
            builder::project_query(spec, PhysicalExprBuilder::join(vec![&a.slots, &b.slots]), root, limit)?;
        plan.parameter_types.extend(params);
        Ok((plan, ColumnOrigins::Relations(vec![a.origin, b.origin])))
    }
}
