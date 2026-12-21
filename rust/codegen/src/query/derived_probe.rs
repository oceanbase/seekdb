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

//! Probe an unmodified key projected by the preserved input of a left
//! join. Keep the projected expressions above that join so they observe
//! NULL extension before any filter on the derived result.
use super::{access, LogicalPlan, PlanCatalog, ProjectionSpec};
use executor::plan::{
    IndexSearch, Inner, InnerReuse, JoinMethod, PhysicalNode as Node, ScanAccess,
};
use query::{ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, Predicate};
use scalar::InputSlot;

#[derive(Clone, Copy)]
pub(super) struct Request {
    outer: u64,
    inner: u64,
}

fn scan(node: &LogicalPlan<'_>) -> bool {
    matches!(node,LogicalPlan::Scan {table,lock:None,..} if table.sampling.is_none() && table.index_hints.is_none())
}

pub(super) fn request(spec: &ProjectionSpec<'_>, node: &LogicalPlan<'_>) -> Option<Request> {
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
    if !scan(left) || !on_probes.is_empty() || !spec.filter.iter().any(|p|matches!(p,Predicate::Compare{left:Expr::Column(ColumnRef::Column(v)),operator,right,..} if v.relation.0==0 && !right.depends_on_row() && access::key_comparison(*operator)==Some(Comparison::Eq))) {return None}
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(a)),
        right: Expr::Column(ColumnRef::Column(b)),
        operator,
        ..
    }] = conditions.as_slice()
    else {
        return None;
    };
    let (outer, inner) = if a.relation.0 == 0 { (a, b) } else { (b, a) };
    if access::key_comparison(*operator) != Some(Comparison::Eq)
        || outer.relation.0 != 0
        || inner.relation.0 != 1
        || !outer.column_type.sql_type.is_signed_integer()
        || outer.column_type.sql_type != inner.column_type.sql_type
    {
        return None;
    }
    let ColumnIdentity::Output(field) = inner.identity else {
        return None;
    };
    let LogicalPlan::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = &**right
    else {
        return None;
    };
    let LogicalPlan::Project { input, columns, .. } = &**input else {
        return None;
    };
    let Expr::Column(ColumnRef::Column(key)) = &columns.get(field.0)?.expression else {
        return None;
    };
    if key.relation.0 != 0 || columns.iter().any(|p| !p.expression.is_immutable()) {
        return None;
    }
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left,
        on_probes,
        conditions,
        lock: None,
    } = &**input
    else {
        return None;
    };
    if !scan(left) || !on_probes.is_empty() || conditions.iter().any(|p| !p.is_immutable()) {
        return None;
    }
    let LogicalPlan::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = &**right
    else {
        return None;
    };
    let LogicalPlan::Project { input, columns, .. } = &**input else {
        return None;
    };
    if !matches!(**input, LogicalPlan::OneRow)
        || columns.iter().any(|p| !p.expression.is_immutable())
    {
        return None;
    }
    Some(Request {
        outer: outer.catalog_id()?.0,
        inner: key.catalog_id()?.0,
    })
}

impl Request {
    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[u64],
    ) -> Result<(), C::Error> {
        let Node::Join {
            outer,
            inner: Inner::Query(plan),
            condition,
            method,
        } = root
        else {
            return Ok(());
        };
        let Node::Filter { input, .. } = outer.as_ref() else {
            return Ok(());
        };
        if !matches!(
            **input,
            Node::Scan {
                access: ScanAccess::Secondary {
                    key: IndexSearch::Point(_),
                    ..
                },
                ..
            }
        ) || condition.lateral
        {
            return Ok(());
        }
        let Node::Projection { input, .. } = &mut plan.root else {
            return Ok(());
        };
        let Node::Join { outer, .. } = input.as_mut() else {
            return Ok(());
        };
        let Node::Scan { table, access } = outer.as_mut() else {
            return Ok(());
        };
        let Some(slot) = slots.iter().position(|&id| id == self.outer) else {
            return Ok(());
        };
        let Some(index) = catalog
            .covering_index(table, &[self.inner], &[self.inner])?
            .filter(|i| i.positions == [0])
        else {
            return Ok(());
        };
        *access = ScanAccess::Secondary {
            index: index.storage,
            key: IndexSearch::Outer {
                slot: InputSlot(slot),
                position: 0,
                covered: false,
            },
        };
        condition.lateral = true;
        condition.reuse = InnerReuse::Scan;
        *method = JoinMethod::NestedLoop { probe: None };
        Ok(())
    }
}

/// A strict equality between a projected column and a projected constant
/// rejects NULL extension. The filtered derived rows can then drive the
/// loop, even though the original join preserved the other input.
#[derive(Clone, Copy)]
pub(super) struct Reverse {
    lookup: u64,
    probe: usize,
}

impl Reverse {
    pub(super) fn request(spec: &ProjectionSpec<'_>, node: &LogicalPlan<'_>) -> Option<Self> {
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
        if !scan(left)
            || !on_probes.is_empty()
            || spec.filter.len() != 2
            || spec.lock.is_some()
            || !spec.filter.iter().all(Predicate::is_immutable)
        {
            return None;
        }
        let LogicalPlan::Inline {
            input,
            lateral: false,
            row_presence: false,
            ..
        } = &**right
        else {
            return None;
        };
        let LogicalPlan::Project { input, columns, .. } = &**input else {
            return None;
        };
        if !scan(input)
            || !columns.iter().all(|p| {
                matches!(
                    p.expression,
                    Expr::Column(ColumnRef::Column(_)) | Expr::SignedInteger { .. }
                )
            })
        {
            return None;
        }
        let [Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(a)),
            right: Expr::Column(ColumnRef::Column(b)),
            operator,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        let (a, b) = if a.relation.0 == 0 { (a, b) } else { (b, a) };
        let ColumnIdentity::Output(probe) = b.identity else {
            return None;
        };
        if a.relation.0 != 0
            || b.relation.0 != 1
            || !a.column_type.sql_type.is_signed_integer()
            || a.column_type.sql_type != b.column_type.sql_type
            || access::key_comparison(*operator) != Some(Comparison::Eq)
            || !matches!(columns.get(probe.0)?.expression, Expr::Column(_))
        {
            return None;
        }
        let field = |v: &query::Var| {
            let ColumnIdentity::Output(i) = v.identity else {
                return None;
            };
            if v.relation.0 != 1 {
                return None;
            }
            Some(&columns.get(i.0)?.expression)
        };
        let selective = spec.filter.iter().any(|p| {
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(x)),
                right: Expr::Column(ColumnRef::Column(y)),
                operator,
                ..
            } = p
            else {
                return false;
            };
            access::key_comparison(*operator) == Some(Comparison::Eq)
                && matches!(
                    (field(x), field(y)),
                    (Some(Expr::Column(_)), Some(Expr::SignedInteger { .. }))
                        | (Some(Expr::SignedInteger { .. }), Some(Expr::Column(_)))
                )
        });
        selective.then_some(Self {
            lookup: a.catalog_id()?.0,
            probe: probe.0,
        })
    }

    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        columns: Vec<sql_types::ColumnDesc>,
        filters: &mut Vec<Predicate>,
    ) -> Result<(), C::Error> {
        use executor::plan::{
            JoinCondition, JoinOutput, PhysicalPlan, Projection, ProjectionItem as Item,
        };
        let [test] = filters.as_slice() else {
            return Ok(());
        };
        let Node::Join {
            outer,
            inner: Inner::Query(q),
            condition,
            ..
        } = root
        else {
            return Ok(());
        };
        if condition.lateral
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || !condition.on_probes.is_empty()
            || condition.predicates.len() != 1
            || condition.parent_width != 0
            || condition.left_nulls.is_some()
        {
            return Ok(());
        }
        let Node::Filter { input, .. } = outer.as_mut() else {
            return Ok(());
        };
        if !super::retained_group::full_scan(input) {
            return Ok(());
        }
        let Node::Scan { table, access } = input.as_mut() else {
            return Ok(());
        };
        let Node::Projection { input: driver, .. } = &q.root else {
            return Ok(());
        };
        if !super::retained_group::full_scan(driver) {
            return Ok(());
        }
        let Some(index) = catalog
            .strict_point_index(table, self.lookup)?
            .filter(|p| p.positions == [0])
        else {
            return Ok(());
        };
        let test = super::Lowering::join(vec![&[], &slots[1]]).predicate(test)?;
        *access = ScanAccess::Secondary {
            index: index.storage,
            key: IndexSearch::Outer {
                slot: InputSlot(self.probe),
                position: 0,
                covered: false,
            },
        };
        let left = std::mem::replace(outer, Box::new(Node::OneRow));
        let right = std::mem::replace(&mut q.root, Node::OneRow);
        let inner = Inner::Query(Box::new(PhysicalPlan {
            root: *left,
            output: sql_types::RowLayout::new(columns),
        }));
        let outer = Box::new(Node::Filter {
            input: Box::new(right),
            predicates: vec![test],
        });
        let join = Node::Join {
            outer,
            inner,
            method: JoinMethod::NestedLoop { probe: None },
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                lateral: true,
                parent_width: 0,
                on_probes: vec![],
                predicates: vec![],
                output: JoinOutput::Matches,
                left_nulls: None,
            },
        };
        // Restore the original range order for all consumers.
        let n = slots[1].len();
        let items = (n..n + slots[0].len())
            .chain(0..n)
            .map(|i| Item::Forward(InputSlot(i)))
            .collect();
        *root = Node::Projection {
            input: Box::new(join),
            expressions: Projection::Expressions {
                items,
                memo_slots: 0,
            },
        };
        filters.clear();
        Ok(())
    }
}
