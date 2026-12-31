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

//! Parameterize the preserved scan of an inner join below a LEFT JOIN.
//! Conditions on the completed pair must run inside the right branch:
//! an empty branch still gives the outer tuple its null extension.
use physical_plan::OperatorKind;
use super::{access, LogicalPlan, PhysicalExprBuilder, PlanCatalog};
use physical_plan::{
    IndexSearch, Inner, InnerReuse, JoinMethod, JoinOutput, Operator as Node, ScanAccess,
};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, RelationIndex};
use physical_expr::InputSlot;

pub(super) struct Request {
    parent: u64,
    member: u64,
    inner_key: Predicate,
}

pub(super) fn request(node: &LogicalPlan<'_>, filters: &[Predicate]) -> Option<Request> {
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(v)),
        operator,
        right: Expr::SignedInteger { .. },
        ..
    }] = filters
    else {
        return None;
    };
    if v.relation.0 != 0 || access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return None;
    };
    if !on_probes.is_empty() || conditions.iter().any(|p| !p.is_immutable()) {
        return None;
    }
    let LogicalPlan::Join {
        left: middle,
        right: last,
        kind: JoinKind::Inner,
        conditions: keys,
        on_probes,
        lock: None,
    } = &**right
    else {
        return None;
    };
    if !on_probes.is_empty()
        || ![left, middle, last].into_iter().all(|n| super::shape::logical_scan(n).is_some())
    {
        return None;
    }
    let [eq] = keys.as_slice() else { return None };
    if access::join_equality(eq, RelationIndex(2))?.0.relation.0 != 1 {
        return None;
    }
    let (a, key) = conditions
        .iter()
        .find_map(|p| access::join_equality(p, RelationIndex(1)))?;
    if !a.column_type.sql_type.is_signed_integer() {
        return None;
    }
    Some(Request {
        parent: a.catalog_id()?.0,
        member: key,
        inner_key: eq.clone(),
    })
}

impl Request {
    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
    ) -> Result<(), C::Error> {
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(plan),
            condition,
            method,
        }, .. } = root
        else {
            return Ok(());
        };
        if condition.lateral
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || !condition.on_probes.is_empty()
            || slots.len() != 3
        {
            return Ok(());
        }
        let Node { kind: OperatorKind::Filter { input, .. }, .. } = outer.as_ref() else {
            return Ok(());
        };
        if !matches!(
            **input,
            Node { kind: OperatorKind::Scan {
                access: ScanAccess::Secondary {
                    key: IndexSearch::Point(_),
                    ..
                },
                ..
            }, .. }
        ) {
            return Ok(());
        }
        let Node { kind: OperatorKind::IndexNestedLoopJoin(join), .. } = &mut plan.root else {
            return Ok(());
        };
        let Node { kind: OperatorKind::Scan { table, access }, .. } = join.outer.as_mut() else {
            return Ok(());
        };
        if join.condition.output != JoinOutput::Matches
            || join.condition.lateral
            || !join.condition.on_probes.is_empty()
            || join.condition.left_nulls.is_some()
        {
            return Ok(());
        }
        let Some(slot) = slots[0].iter().position(|id| *id == self.parent) else {
            return Ok(());
        };
        let Some(index) = catalog.bitmap_key(table, self.member, false)? else {
            return Ok(());
        };
        let key =
            PhysicalExprBuilder::join(slots.iter().map(Vec::as_slice).collect()).predicate(&self.inner_key)?;
        *access = ScanAccess::Secondary {
            index,
            key: IndexSearch::OuterBitmap(InputSlot(slot)),
        };
        // qualify() prefixes the pair with the parameter row. Rebind the
        // old inner equality in that larger layout before moving the ON
        // predicates, which already refer to all three ranges.
        join.condition.parent_width = slots[0].len();
        join.condition.predicates = physical_expr::ExpressionGroup::predicates(vec![key]);
        join.condition.predicates.append_predicates(&mut condition.predicates);
        *method = JoinMethod::NestedLoop { probe: None };
        condition.reuse = InnerReuse::Scan;
        condition.lateral = true;
        Ok(())
    }
}
