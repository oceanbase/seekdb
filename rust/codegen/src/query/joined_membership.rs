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
use super::*;
use executor::plan::{InnerReuse, JoinMethod, JoinOutput, PhysicalNode as Node};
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
    let Node::Join {
        method,
        condition,
        inner: Inner::Table(_),
        ..
    } = node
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
    if matches!(&**node,Node::Join{outer,condition,method:JoinMethod::NestedLoop{probe:None},inner:Inner::Table(_)}
        if matches!(&**outer,Node::Join{..}) && !condition.lateral && matches!(condition.output,JoinOutput::PreserveLeft{..})
            && condition.on_probes.is_empty() && condition.left_nulls.is_none())
    {
        let Node::Join {
            outer, condition, ..
        } = &mut **node
        else {
            unreachable!()
        };
        condition.reuse = InnerReuse::Materialize;
        expanded = true;
        node = outer;
    }
    let mut rejected = false;
    let join = match &mut **node {
        Node::Filter { input, predicates } => {
            let [predicate] = predicates.as_slice() else {
                return Ok(Proof::default());
            };
            let scalar::PhysicalExprKind::IsNotNull(value) = predicate.kind() else {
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
    let Node::Join {
        outer, condition, ..
    } = &mut **join
    else {
        unreachable!()
    };
    let Node::Scan { table, .. } = &**outer else {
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
            || (selected == lhs && catalog.required_input(table, lhs.0)?)
    };
    if rejected {
        let Node::Filter { input, predicates } = std::mem::replace(&mut **node, Node::OneRow)
        else {
            unreachable!()
        };
        **node = *input;
        if selected == lhs {
            let Node::Join { outer, .. } = &mut **node else {
                unreachable!()
            };
            let scan = std::mem::replace(outer, Box::new(Node::OneRow));
            *outer = Box::new(Node::Filter {
                input: scan,
                predicates,
            });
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
    logical: &optimizer::SubqueryTest,
) -> Result<Node<C::Table, C::Index>, C::Error> {
    use executor::plan::{JoinCondition, SubqueryTest};
    use scalar::{PhysicalExpr, PhysicalExprKind as Kind};
    let [first, _] = slots else { return Ok(root) };
    let Node::SubqueryFilter {
        outer,
        inner: Inner::Table(table),
        test:
            SubqueryTest::Quantified {
                membership: Some((left, right)),
                any: false,
                ..
            },
        ..
    } = &mut root
    else {
        return Ok(root);
    };
    if merge_keys(outer).is_none() || !catalog.join_methods().hash || left.0 >= first.len() {
        return Ok(root);
    }
    let Node::Join {
        outer: scan,
        condition,
        ..
    } = &**outer
    else {
        unreachable!()
    };
    let Node::Scan { table: base, .. } = &**scan else {
        return Ok(root);
    };
    if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || !catalog.required_input(base, left.0)?
        || !catalog.required_input(table, right.0)?
    {
        return Ok(root);
    }
    let optimizer::SubqueryTest::Quantified {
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
            scalar::Comparison::Eq,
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
    let Node::SubqueryFilter {
        mut outer, inner, ..
    } = root
    else {
        unreachable!()
    };
    let Node::Join { outer: scan, .. } = &mut *outer else {
        unreachable!()
    };
    let source = std::mem::replace(scan, Box::new(Node::OneRow));
    **scan = Node::Join {
        outer: source,
        inner,
        method,
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            on_probes: vec![],
            lateral: false,
            parent_width: 0,
            predicates: vec![equality],
            output: JoinOutput::Anti,
            left_nulls: None,
        },
    };
    Ok(*outer)
}
