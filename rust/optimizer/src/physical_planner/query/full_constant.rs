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

//! If COALESCE(l, r) is constrained to a single non-null value and
//! l = r is the only FULL JOIN condition, both inputs can be restricted
//! independently. This relies on each key becoming NULL when its entire
//! input is absent. In particular COALESCE inside a key is unsafe unless
//! it represents an already merged column.
use physical_plan::OperatorKind;
use super::{access, Input, LogicalPlan, PhysicalExprBuilder, PlanCatalog};
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
};
use query::{ColumnRef, Comparison, Expr, Function, JoinKind, Predicate};
use sql_types::RowLayout;

pub(super) struct Step {
    left: Option<Predicate>,
    right: Predicate,
    full: bool,
    pub(super) gate: Option<Predicate>,
}

fn strict(e: &Expr) -> bool {
    match e {
        Expr::Column(_) => true,
        Expr::Call {
            function, operands, ..
        } => match function {
            Function::Procedure(p)
                if p.null_behavior == sql_types::postgres::routines::NullBehavior::Strict =>
            {
                operands.iter().any(strict)
            }
            Function::ArraySubscript(_)
            | Function::ArrayElement
            | Function::Cast
            | Function::Field(_) => operands.first().is_some_and(strict),
            _ => false,
        },
        _ => false,
    }
}

fn same(a: &Expr, b: &Expr) -> bool {
    fn clear(e: &mut Expr) {
        match e {
            Expr::Column(ColumnRef::Column(v)) => v.column_type.nullable = false,
            Expr::Call { nullable, .. } | Expr::Coalesce { nullable, .. } => *nullable = false,
            _ => {}
        }
        e.for_each_child_mut(clear);
    }
    if a == b {
        return true;
    }
    let (mut a, mut b) = (a.clone(), b.clone());
    clear(&mut a);
    clear(&mut b);
    a == b
}

fn local(e: &Expr, range: usize, right: bool) -> bool {
    match e {
        Expr::Column(ColumnRef::Column(v)) => {
            if right {
                v.relation.0 == range
            } else {
                v.relation.0 < range
            }
        }
        Expr::Column(_)
        | Expr::Subquery { .. }
        | Expr::Call {
            function: Function::WholeRow(..),
            ..
        } => false,
        _ => !e.any_child(|c| !local(c, range, right)),
    }
}

fn leaf(n: &LogicalPlan<'_>) -> bool {
    matches!(
        n,
        LogicalPlan::Scan { lock: None, .. }
            | LogicalPlan::Inline { lateral: false, .. }
            | LogicalPlan::Values { .. }
    )
}

pub(super) fn request(node: &LogicalPlan<'_>, filters: &[Predicate]) -> Option<Vec<Option<Step>>> {
    let [filter @ Predicate::Compare {
        left: expr,
        right: value,
        operator,
        ..
    }] = filters
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq)
        || !matches!(expr, Expr::Coalesce { .. })
        || !matches!(value, Expr::SignedInteger { .. })
        || !expr.sql_type()?.is_signed_integer()
    {
        return None;
    }
    let mut inputs = Vec::new();
    let mut first = node;
    while let LogicalPlan::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
    } = first
    {
        if !leaf(right) {
            return None;
        }
        inputs.push((*kind, conditions, on_probes.as_slice()));
        first = left;
    }
    if !leaf(first) || inputs.first()?.0 != JoinKind::Full {
        return None;
    }
    let restriction = |key: &Expr| {
        let mut p = filter.clone();
        if let Predicate::Compare { left, .. } = &mut p {
            *left = key.clone();
        }
        p
    };
    let mut steps = Vec::new();
    let mut key = expr;
    let mut done = false;
    for (i, (kind, conditions, probes)) in inputs.iter().enumerate() {
        if done {
            steps.push(None);
            continue;
        }
        let range = inputs.len() - i;
        let (p, gate) = match (conditions.as_slice(), *probes) {
            ([p], []) => (p, None),
            ([a, b], [(id, crate::ScalarProbe::Rows(probe))])
                if *kind == JoinKind::Inner
                    && range == 1
                    && probe.independent
                    && matches!(probe.input, LogicalPlan::OneRow) =>
            {
                // l = scalar and l = constant imply scalar = constant. Put
                // the guard on this inner join only, below null extension.
                let guard = |p: &Predicate| {
                    let Predicate::Compare {
                        left,
                        right,
                        operator,
                        ..
                    } = p
                    else {
                        return None;
                    };
                    if access::key_comparison(*operator) != Some(Comparison::Eq) {
                        return None;
                    }
                    let (col, scalar) = if matches!(right, Expr::Subquery { .. }) {
                        (left, right)
                    } else {
                        (right, left)
                    };
                    if !same(key, col)
                        || !matches!(scalar,Expr::Subquery{index,width:1,kind:query::SubqueryKind::Scalar,..} if index==id)
                        || scalar.sql_type()? != key.sql_type()?
                    {
                        return None;
                    }
                    Some(restriction(scalar))
                };
                if let Some(g) = guard(a) {
                    (b, Some(g))
                } else {
                    (a, Some(guard(b)?))
                }
            }
            _ => return None,
        };
        let p @ Predicate::Compare {
            left: a,
            right: b,
            operator,
            ..
        } = p
        else {
            return None;
        };
        if !p.is_immutable()
            || p.any_child(Expr::references_outer)
            || access::key_comparison(*operator) != Some(Comparison::Eq)
            || a.sql_type()? != expr.sql_type()?
            || b.sql_type()? != expr.sql_type()?
        {
            return None;
        }
        let (l, r) = if local(a, range, true) {
            (b, a)
        } else {
            (a, b)
        };
        if !local(l, range, false) || !local(r, range, true) || !strict(r) {
            return None;
        }
        let full = *kind == JoinKind::Full;
        if full {
            let Expr::Coalesce { operands, .. } = key else {
                return None;
            };
            let [x, y] = operands.as_ref() else {
                return None;
            };
            if !(same(x, l) && same(y, r) || same(y, l) && same(x, r)) {
                return None;
            }
        } else if *kind != JoinKind::Inner || !same(key, l) && !same(key, r) {
            return None;
        }
        let descend = matches!(inputs.get(i + 1), Some((JoinKind::Inner, ..)))
            || matches!(l, Expr::Coalesce { .. })
                && matches!(inputs.get(i + 1), Some((JoinKind::Full, ..)));
        if !strict(l)
            && !(descend
                && matches!(l, Expr::Coalesce { .. })
                && matches!(inputs.get(i + 1), Some((JoinKind::Full, ..))))
        {
            return None;
        }
        steps.push(Some(Step {
            left: (!descend).then(|| restriction(l)),
            right: restriction(r),
            full,
            gate,
        }));
        key = l;
        done = !descend;
    }
    done.then_some(steps)
}

impl Step {
    pub(super) fn build<C: PlanCatalog>(
        self,
        catalog: &C,
        mut outer: Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        inner: Input<C::Table, C::Index>,
        gate: Option<Gate<C::Table, C::Index>>,
        mut prefix: Vec<sql_types::ColumnDesc>,
        repeated_key: bool,
    ) -> Result<(Node<C::Table, C::Index>, Vec<u64>, super::ColumnOrigin), C::Error> {
        let mut columns = Vec::new();
        inner.append_columns(&mut columns)?;
        if let Some(p) = self.left {
            if slots.len() == 1 && catalog.index_scans_enabled() {
                super::point_join::seek(catalog, &mut outer, std::slice::from_ref(&p), false)?;
            }
            let mut bindings = PhysicalExprBuilder::join(slots.iter().map(Vec::as_slice).collect());
            outer = Node::draft(OperatorKind::Filter {
                input: Box::new(outer),
                predicates: physical_expr::ExpressionGroup::predicates(vec![bindings.predicate(&p)?]),
            });
        }
        let mut layout = vec![&[][..]; slots.len()];
        layout.push(&inner.slots);
        let mut bindings = PhysicalExprBuilder::join(layout);
        let mut scan = super::outer_node(inner.source);
        if catalog.index_scans_enabled() {
            super::point_join::seek(catalog, &mut scan, std::slice::from_ref(&self.right), false)?;
        }
        let right = Node::draft(OperatorKind::Filter {
            input: Box::new(scan),
            predicates: physical_expr::ExpressionGroup::predicates(vec![bindings.predicate(&self.right)?]),
        });
        if gate.is_some() {
            prefix.extend_from_slice(&columns);
        }
        let root = Node::draft(OperatorKind::Join {
            outer: Box::new(outer),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: right,
                output: RowLayout::new(columns),
            })),
            condition: JoinCondition {
                // For an inner pair many occurrences of the selected key
                // would otherwise reopen its restricted right scan.
                reuse: if !self.full && repeated_key {
                    InnerReuse::Materialize
                } else {
                    InnerReuse::Scan
                },
                on_probes: vec![],
                predicates: Default::default(),
                parent_width: 0,
                lateral: false,
                output: if self.full {
                    JoinOutput::PreserveLeft {
                        null_width: inner.slots.len(),
                    }
                } else {
                    JoinOutput::Matches
                },
                left_nulls: self.full.then(|| slots.iter().map(Vec::len).sum()),
            },
            method: if self.full {
                JoinMethod::ConstantFull { matches: true }
            } else {
                JoinMethod::NestedLoop { probe: None }
            },
        });
        let root = if let Some(gate) = gate {
            gate.wrap(root, RowLayout::new(prefix))
        } else {
            root
        };
        Ok((root, inner.slots, inner.origin))
    }
}

pub(super) struct Gate<T, I> {
    pub(super) probes: Vec<physical_plan::ScalarProbe<T, I>>,
    pub(super) predicate: std::sync::Arc<physical_expr::PhysicalExpr>,
}

impl<T, I> Gate<T, I> {
    fn wrap(self, input: Node<T, I>, output: RowLayout) -> Node<T, I> {
        // The driving side produces a single zero-width row on success,
        // or no rows at all. Only success opens the guarded input.
        let values = Node::draft(OperatorKind::ScalarApply {
            outer: Box::new(Node::draft(OperatorKind::OneRow)),
            probes: self.probes,
        });
        let test = Node::draft(OperatorKind::Filter {
            input: Box::new(values),
            predicates: physical_expr::ExpressionGroup::predicates(vec![self.predicate]),
        });
        let driver = Node::draft(OperatorKind::Projection {
            input: Box::new(test),
            expressions: physical_plan::Projection::Prefix(0),
        });
        Node::draft(OperatorKind::Join {
            outer: Box::new(driver),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: input,
                output,
            })),
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: vec![],
                predicates: Default::default(),
                parent_width: 0,
                lateral: false,
                output: JoinOutput::Matches,
                left_nulls: None,
            },
            method: JoinMethod::NestedLoop { probe: None },
        })
    }
}
