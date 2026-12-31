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

//! Prove when a join feeding a membership test cannot emit NULL for
//! the projected key. Only reason about direct, strict equalities.
use physical_plan::OperatorKind;
use super::*;
use physical_plan::{InnerReuse, JoinMethod, JoinOutput, Operator as Node};
use query::{Expr, JoinKind, Predicate};

pub(super) fn prefer_merge<C: PlanCatalog>(
    catalog: &C,
    mut node: &LogicalPlan<'_>,
) -> Result<bool, C::Error> {
    if !catalog.join_methods().merge || !catalog.sort_enabled() {
        return Ok(false);
    }
    loop {
        match node {
            LogicalPlan::Inline {
                input,
                lateral: false,
                ..
            }
            | LogicalPlan::Project { input, .. }
            | LogicalPlan::Filter { input, .. } => node = input,
            LogicalPlan::Join {
                left,
                right,
                kind,
                conditions,
                on_probes,
                lock: None,
            } if on_probes.is_empty() && matches!(kind, JoinKind::Inner | JoinKind::Left) => {
                if *kind == JoinKind::Left
                    && matches!(
                        conditions.as_slice(),
                        [] | [Predicate::Truth(Expr::Boolean(true))]
                    )
                {
                    node = left;
                    continue;
                }
                let (
                    LogicalPlan::Scan { table: l, .. },
                    LogicalPlan::Scan { table: r, .. },
                    [predicate],
                ) = (&**left, &**right, conditions.as_slice())
                else {
                    return Ok(false);
                };
                let Some((var, id)) = access::join_equality(predicate, RelationIndex(1)) else {
                    return Ok(false);
                };
                let Some(key) = var.catalog_id() else {
                    return Ok(false);
                };
                if !var.column_type.sql_type.is_signed_integer() {
                    return Ok(false);
                }
                return reduce::prefer_merge(catalog, l, key.0, r, id);
            }
            _ => return Ok(false),
        }
    }
}

#[derive(Default)]
pub(super) struct Proof {
    pub required: bool,
    pub ordered: bool,
}

/// The physical comparison addresses both inputs, while a merge key
/// is local to its own input. Recover the global right-hand slot from
/// the validated equality, including any hidden system columns.
fn merge_keys<T, I>(node: &mut Node<T, I>) -> Option<(InputSlot, InputSlot)> {
    let Node { kind: OperatorKind::Join {
        method,
        condition,
        inner: Inner::Table(_),
        ..
    }, .. } = node
    else {
        return None;
    };
    if !matches!(
        condition.output,
        JoinOutput::Matches | JoinOutput::PreserveLeft { .. }
    ) || condition.lateral
        || !condition.on_probes.is_empty()
        || condition.left_nulls.is_some()
        || condition.parent_width != 0
    {
        return None;
    }
    let [equality] = condition.predicates.as_slice() else {
        return None;
    };
    let (left, right) = match method {
        JoinMethod::Hash { outer, inner } if outer.len() == 1 => (outer[0], *inner),
        JoinMethod::Merge { keys } if keys.len() == 1 => keys[0],
        _ => return None,
    };
    let mut inputs = Vec::new();
    equality.visit_inputs(&mut |s| inputs.push(s));
    inputs.sort_by_key(|s| s.0);
    let [a, b] = inputs.as_slice() else {
        return None;
    };
    if *a != left || b.0 <= a.0 || b.0 < right.0 {
        return None;
    }
    *method = JoinMethod::Merge {
        keys: vec![(left, right)],
    };
    Some((left, *b))
}

pub(super) fn required<C: PlanCatalog>(
    catalog: &C,
    input: &mut Box<Node<C::Table, C::Index>>,
    selected: InputSlot,
) -> Result<Proof, C::Error> {
    let mut node = input;
    let mut expanded = false;
    if matches!(&**node,Node { kind: OperatorKind::Join{outer,condition,method:JoinMethod::NestedLoop{probe:None},inner:Inner::Table(_)}, .. }
        if matches!(&**outer,Node { kind: OperatorKind::Join{..}, .. }) && !condition.lateral && matches!(condition.output,JoinOutput::PreserveLeft{..})
            && condition.on_probes.is_empty() && condition.left_nulls.is_none())
    {
        let Node { kind: OperatorKind::Join {
            outer, condition, ..
        }, .. } = &mut **node
        else {
            unreachable!()
        };
        condition.reuse = InnerReuse::Materialize;
        expanded = true;
        node = outer;
    }
    let mut rejected = false;
    let join = match &mut **node {
        Node { kind: OperatorKind::Filter { input, predicates }, .. } => {
            let [predicate] = predicates.as_slice() else {
                return Ok(Proof::default());
            };
            let physical_expr::PhysicalExprKind::IsNotNull(value) = predicate.kind() else {
                return Ok(Proof::default());
            };
            if value.input_slot() != Some(selected) {
                return Ok(Proof::default());
            }
            rejected = true;
            input
        }
        _ => &mut *node,
    };
    let Some((lhs, rhs)) = merge_keys(join) else {
        return Ok(Proof::default());
    };
    if selected != lhs && selected != rhs {
        return Ok(Proof::default());
    }
    let Node { kind: OperatorKind::Join {
        outer, condition, ..
    }, .. } = &mut **join
    else {
        unreachable!()
    };
    // A restriction on the preserved input can already have moved
    // below the join. It proves only that side's selected slot non-null,
    // never the opposite key, which may still be null-extended.
    let (scan, filtered) = match &**outer {
        Node { kind: OperatorKind::Filter { input, predicates }, .. } => {
            let filtered = predicates.iter().any(|test| matches!(test.kind(),
                physical_expr::PhysicalExprKind::IsNotNull(value) if value.input_slot() == Some(lhs)));
            (&**input, filtered)
        }
        other => (other, false),
    };
    let Node { kind: OperatorKind::Scan { table, .. }, .. } = scan else {
        return Ok(Proof::default());
    };
    let required = if rejected {
        if selected == rhs {
            // The equality already rejects NULLs; the upper filter also
            // removes the rows produced by null extension.
            condition.output = JoinOutput::Matches;
        }
        true
    } else {
        condition.output == JoinOutput::Matches
            || (selected == lhs && (filtered || catalog.required_input(table, lhs.0)?))
    };
    if rejected {
        let Node { kind: OperatorKind::Filter { input, predicates }, .. } = std::mem::replace(&mut **node, Node::draft(OperatorKind::OneRow))
        else {
            unreachable!()
        };
        **node = *input;
        if selected == lhs {
            let Node { kind: OperatorKind::Join { outer, .. }, .. } = &mut **node else {
                unreachable!()
            };
            let scan = std::mem::replace(outer, Box::new(Node::draft(OperatorKind::OneRow)));
            *outer = Box::new(Node::draft(OperatorKind::Filter {
                input: scan,
                predicates,
            }));
        }
    }
    Ok(Proof {
        required,
        ordered: expanded && selected == lhs,
    })
}

/// A WHERE probe on the preserved input can run before a left join.
/// A key from the other input must see the null-extended rows, even
/// when both underlying columns have NOT NULL constraints.
pub(super) fn restrict_preserved<C: PlanCatalog>(
    catalog: &C,
    mut root: Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    logical: &crate::SubqueryTest,
) -> Result<Node<C::Table, C::Index>, C::Error> {
    use physical_plan::{JoinCondition, SubqueryTest};
    use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
    let [first, _] = slots else { return Ok(root) };
    let Node { kind: OperatorKind::SubqueryFilter {
        outer,
        inner: Inner::Table(table),
        test:
            SubqueryTest::Quantified {
                membership: Some((left, right)),
                any: false,
                ..
            },
        ..
    }, .. } = &mut root
    else {
        return Ok(root);
    };
    if merge_keys(outer).is_none() || !catalog.join_methods().hash || left.0 >= first.len() {
        return Ok(root);
    }
    let Node { kind: OperatorKind::Join {
        outer: scan,
        condition,
        ..
    }, .. } = &**outer
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Scan { table: base, .. }, .. } = &**scan else {
        return Ok(root);
    };
    if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || !catalog.required_input(base, left.0)?
        || !catalog.required_input(table, right.0)?
    {
        return Ok(root);
    }
    let crate::SubqueryTest::Quantified {
        left: l, right: r, ..
    } = logical
    else {
        return Ok(root);
    };
    let (Some(lhs), Some(rhs)) = (l.sql_type(), r.sql_type()) else {
        return Ok(root);
    };
    let equality = PhysicalExpr::try_new(
        Kind::NativeCompare(
            sql_types::postgres::Comparison::Eq,
            None,
            PhysicalExpr::input(*left, lhs),
            PhysicalExpr::input(InputSlot(first.len() + right.0), rhs),
        ),
        sql_types::Oid::BOOL.sql_type(),
    )
    .map_err(|_| Unsupported)?;
    let method = JoinMethod::Hash {
        outer: vec![*left],
        inner: *right,
    };
    let Node { kind: OperatorKind::SubqueryFilter {
        mut outer, inner, ..
    }, .. } = root
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join { outer: scan, .. }, .. } = &mut *outer else {
        unreachable!()
    };
    let source = std::mem::replace(scan, Box::new(Node::draft(OperatorKind::OneRow)));
    **scan = Node::draft(OperatorKind::Join {
        outer: source,
        inner,
        method,
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            on_probes: vec![],
            lateral: false,
            parent_width: 0,
            predicates: physical_expr::ExpressionGroup::predicates(vec![equality]),
            output: JoinOutput::Anti,
            left_nulls: None,
        },
    });
    Ok(*outer)
}

/// Estimate a grouped scan with ProjectSet and an equality between
/// two projected columns. A nested loop can return its first match before
/// consuming the inner, so prefer it when total costs agree within 1%.
pub(super) fn hash_expansion<C: PlanCatalog>(
    catalog: &C,
    outer: &LogicalPlan<'_>,
    inner: &LogicalPlan<'_>,
) -> Result<bool, C::Error> {
    if !catalog.join_methods().hash {
        return Ok(false);
    }
    if !catalog.join_methods().nested_loop {
        return Ok(true);
    }
    let LogicalPlan::Scan { table: left, .. } = outer else {
        return Ok(false);
    };
    let LogicalPlan::Inline { input, .. } = inner else {
        return Ok(false);
    };
    let LogicalPlan::Aggregate { input, columns, .. } = &**input else {
        return Ok(false);
    };
    let LogicalPlan::Scan { table: right, .. } = &**input else {
        return Ok(false);
    };
    fn expansion(e: &Expr) -> Option<u64> {
        if e.returns_set() {
            return product::series_size(e);
        }
        let Expr::Call { operands, .. } = e else {
            return None;
        };
        operands.iter().filter_map(expansion).max()
    }
    let Some(factor) = columns
        .iter()
        .filter_map(|c| expansion(&c.expression))
        .max()
    else {
        return Ok(false);
    };
    let (Some(n), Some(m)) = (
        catalog.estimated_rows(left)?,
        catalog.estimated_rows(right)?,
    ) else {
        return Ok(false);
    };
    let (outer, groups) = (f64::from(n).max(1.), f64::from(m).max(1.));
    let expanded = groups * factor.max(1) as f64;
    let inner = (expanded * 0.005).round().max(1.);
    // Two scans, grouping, series evaluation, result projection and filter.
    let tuple = 0.01;
    let op = 0.0025;
    let scan = 1.0 + groups * (2. * tuple + 3. * op) + expanded * (2. * tuple + 5. * op);
    let common = 1.0 + outer * tuple + scan;
    let replay = if catalog.join_methods().materialize {
        inner * 2. * op + (outer - 1.) * inner * op
    } else {
        (outer - 1.) * scan
    };
    let nested = common + replay + outer * inner * (tuple + op);
    let hash = common + inner * (tuple + op) + outer * op + tuple;
    Ok(nested > hash * 1.01 && outer > 1.)
}

/// In a positive semijoin (x,x) = (a,b) can only succeed when a=b.
/// Restrict the fully projected inner rows before materialization. In
/// particular a set-returning expression must run before this restriction.
pub(super) fn repeated_key<T, I>(
    source: &mut Inner<T, I>,
    test: &mut physical_plan::SubqueryTest,
    hash: bool,
) -> Result<Option<physical_plan::JoinCondition<T, I>>, Unsupported> {
    use physical_plan::SubqueryTest;
    use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
    let SubqueryTest::Quantified {
        comparison,
        any: true,
        pair: Some([(x, a), (y, b)]),
        ..
    } = test
    else {
        return Ok(None);
    };
    if x != y || a == b {
        return Ok(None);
    }
    let Inner::Query(plan) = source else {
        return Ok(None);
    };
    let Kind::And(terms) = comparison.kind() else {
        return Ok(None);
    };
    let [join, _] = terms.as_slice() else {
        return Ok(None);
    };
    let key = |slot: physical_expr::InputSlot| {
        let ty = plan
            .output
            .column(slot.0)
            .ok_or(Unsupported)?
            .sql_type
            .clone();
        Ok::<_, Unsupported>(PhysicalExpr::input(slot, ty))
    };
    let equality = PhysicalExpr::try_new(
        Kind::NativeCompare(query::Comparison::Eq, None, key(*a)?, key(*b)?),
        sql_types::Oid::BOOL.sql_type(),
    )
    .map_err(|_| Unsupported)?;
    let input = Box::new(std::mem::replace(&mut plan.root, Node::draft(OperatorKind::OneRow)));
    plan.root = Node::draft(OperatorKind::Filter {
        input,
        predicates: physical_expr::ExpressionGroup::predicates(vec![equality]),
    });
    if hash {
        *test = SubqueryTest::Quantified {
            comparison: join.clone(),
            any: true,
            text: None,
            numeric_probe: None,
            pair: None,
            membership: Some((*x, *a)),
        };
        return Ok(None);
    }
    Ok(Some(physical_plan::JoinCondition {
        reuse: InnerReuse::Materialize,
        on_probes: Vec::new(),
        lateral: false,
        parent_width: 0,
        predicates: physical_expr::ExpressionGroup::predicates(vec![join.clone()]),
        output: JoinOutput::Semi,
        left_nulls: None,
    }))
}

/// A positive equality test against a unique base key cannot multiply
/// outer rows. Keep the comparison recheck and hide the extra columns.
pub(super) fn unique_member<C: PlanCatalog>(
    catalog: &C,
    inner: &LogicalPlan<'_>,
    test: &crate::SubqueryTest,
) -> Result<bool, C::Error> {
    let Some((_, table)) = super::shape::logical_scan(inner) else { return Ok(false) };
    let crate::SubqueryTest::Quantified {
        operator, right: Expr::Column(query::ColumnRef::Column(v)), any: true, ..
    } = test else { return Ok(false) };
    let Some(id) = v.catalog_id() else { return Ok(false) };
    Ok(access::key_comparison(*operator) == Some(query::Comparison::Eq)
        && v.column_type.sql_type.is_signed_integer()
        && catalog.grouping_key(table, &[id.0])?.is_some())
}
