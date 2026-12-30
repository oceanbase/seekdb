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

//! Reuse an integer membership input for one LATERAL invocation when
//! it reads only the enclosing row or literals.
use physical_plan::OperatorKind;
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
    ProbeKind, Projection, ProjectionItem, ScalarProbe, SubqueryTest,
};
use query::{Expr, Predicate};
use physical_expr::{InputSlot, PhysicalExprKind};
use sql_types::{postgres::builtins::procedure, ColumnDesc, RowLayout};

fn fixed<T, I>(node: &Node<T, I>, prefix: usize) -> bool {
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = node
    else {
        return false;
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_ref() else {
        return false;
    };
    matches!(input.as_ref(), Node { kind: OperatorKind::OneRow, .. })
        && match items.as_slice() {
            [ProjectionItem::Forward(slot)] => slot.0 < prefix,
            [ProjectionItem::Constant(..)] => true,
            _ => false,
        }
}

pub(super) enum Membership<T, I> {
    Values(Inner<T, I>, SubqueryTest),
    Indexed(Inner<T, I>, JoinCondition<T, I>),
}

impl<T, I> Membership<T, I> {
    pub(super) fn apply(self, outer: Node<T, I>) -> Node<T, I> {
        let outer = Box::new(outer);
        match self {
            Self::Values(inner, test) => Node::draft(OperatorKind::SubqueryFilter {
                outer,
                inner,
                test,
                predicates: Default::default(),
            }),
            Self::Indexed(inner, condition) => Node::draft(OperatorKind::Join {
                outer,
                inner,
                condition,
                method: JoinMethod::NestedLoop { probe: None },
            }),
        }
    }
}

pub(super) fn take<T, I>(
    filters: &[Predicate],
    probes: &mut Vec<ScalarProbe<T, I>>,
    prefix: usize,
    width: usize,
    methods: super::JoinMethods,
) -> Option<Membership<T, I>> {
    let [Predicate::Truth(Expr::Subquery { .. })] = filters else {
        return None;
    };
    let [probe] = probes.as_mut_slice() else {
        return None;
    };
    let ProbeKind::RowTest {
        comparison,
        any: true,
        ..
    } = &probe.kind
    else {
        return None;
    };
    let PhysicalExprKind::Call {
        function,
        arguments,
        ..
    } = comparison.kind()
    else {
        return None;
    };
    if !matches!(
        function.oid(),
        procedure::INT2EQ | procedure::INT4EQ | procedure::INT8EQ
    ) {
        return None;
    }
    let [subject, value] = arguments.as_ref() else {
        return None;
    };
    let slot = subject.input_slot()?;
    if !(prefix..prefix + width).contains(&slot.0) || value.input_slot()?.0 != prefix + width {
        return None;
    }
    let output = RowLayout::new(vec![ColumnDesc::new(value.result_type().clone(), true)]);
    if methods.nested_loop && indexed(&mut probe.input, prefix, width).is_some() {
        let condition = JoinCondition {
            reuse: InnerReuse::Materialize,
            lateral: false,
            parent_width: 0,
            on_probes: Vec::new(),
            predicates: physical_expr::ExpressionGroup::predicates(vec![comparison.clone()]),
            output: JoinOutput::Semi,
            left_nulls: None,
        };
        let root = probes.pop()?.input;
        return Some(Membership::Indexed(
            Inner::Query(Box::new(PhysicalPlan { root, output })),
            condition,
        ));
    }
    let Node { kind: OperatorKind::ValueRows { children }, .. } = &probe.input else {
        return None;
    };
    if !methods.hash || !children.iter().all(|node| fixed(node, prefix)) {
        return None;
    }
    let test = SubqueryTest::Quantified {
        comparison: comparison.clone(),
        any: true,
        text: None,
        floating: None,
        pair: None,
        membership: Some((slot, InputSlot(0))),
    };
    let root = probes.pop()?.input;
    Some(Membership::Values(
        Inner::Query(Box::new(PhysicalPlan { root, output })),
        test,
    ))
}

/// A hash membership test with a constant subject and an invocation-local
/// array is constant across the scan. Both equal integer keys can use it
/// directly, without building a second copy of the subplan.
pub(super) fn constrain_equal_keys<T, I>(filters: &mut [Predicate], probes: &[ScalarProbe<T, I>]) {
    let [ScalarProbe {
        kind: ProbeKind::Array { .. },
        scope: physical_plan::ProbeScope::Statement | physical_plan::ProbeScope::Scan,
        ..
    }] = probes
    else {
        return;
    };
    fn fixed(expr: &Expr) -> bool {
        match expr {
            Expr::Call {
                function: query::Function::ArrayMember,
                operands,
                ..
            } => matches!(
                operands.as_ref(),
                [Expr::Subquery { .. }, Expr::SignedInteger { .. }]
            ),
            Expr::Call {
                function: query::Function::Procedure(p),
                operands,
                ..
            } if p.oid == procedure::INT4_FROM_BOOL && operands.len() == 1 => fixed(&operands[0]),
            Expr::Call {
                function: query::Function::Cast | query::Function::CatalogCast { .. },
                return_type,
                operands,
                ..
            } if operands.len() == 1
                && return_type.oid() == sql_types::Oid::INT4
                && operands[0]
                    .sql_type()
                    .is_some_and(|ty| ty.oid() == sql_types::Oid::BOOL) =>
            {
                fixed(&operands[0])
            }
            Expr::Predicate(p) => matches!(&**p,Predicate::Truth(e) if fixed(e)),
            _ => false,
        }
    }
    let [Predicate::Compare {
        left: a,
        right: b,
        operator,
        ..
    }, restriction @ Predicate::Compare { .. }] = filters
    else {
        return;
    };
    if crate::access::key_comparison(*operator) != Some(query::Comparison::Eq)
        || !matches!((&*a, &*b), (Expr::Column(_), Expr::Column(_)))
        || !a.sql_type().is_some_and(|ty| ty.is_signed_integer())
        || a.sql_type() != b.sql_type()
    {
        return;
    }
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = &*restriction
    else {
        return;
    };
    if crate::access::key_comparison(*operator) != Some(query::Comparison::Eq) || !fixed(right) {
        return;
    }
    let peer = if left == a {
        b.clone()
    } else if left == b {
        a.clone()
    } else {
        return;
    };
    let mut implied = restriction.clone();
    if let Predicate::Compare { left, .. } = &mut implied {
        *left = peer;
    }
    filters[0] = std::mem::replace(&mut filters[1], implied);
}

/// The projected membership key may read ancestors of the candidate,
/// but must not depend on the candidate itself. Removing that scope
/// reduces every reference to an ancestor by exactly one level.
pub(super) fn right_keys<C: super::PlanCatalog>(
    plan: &super::LogicalPlan<'_>,
    spec: &super::ProjectionSpec<'_>,
    catalog: &C,
) -> Option<(u64, Expr)> {
    use super::LogicalPlan;
    use query::ColumnRef;
    let LogicalPlan::SubqueryFilter {
        outer,
        inner,
        predicates,
        test,
        negated: false,
    } = plan
    else {
        return None;
    };
    if !catalog.join_methods().hash
        || !predicates.is_empty()
        || ![outer, inner]
            .iter()
            .all(|p| matches!(p.as_ref(), LogicalPlan::Scan { lock: None, .. }))
        || spec.filter.is_empty()
        || spec
            .filter
            .iter()
            .any(|p| !p.is_immutable() || p.any_child(Expr::references_outer))
    {
        return None;
    }
    let crate::SubqueryTest::Quantified {
        left: Expr::Column(ColumnRef::Column(subject)),
        operator,
        right,
        any: true,
    } = test.as_ref()
    else {
        return None;
    };
    if super::access::key_comparison(*operator) != Some(query::Comparison::Eq)
        || !subject.column_type.sql_type.is_signed_integer()
        || !right.sql_type()?.is_signed_integer()
        || !right.is_immutable()
    {
        return None;
    }
    let mut independent = true;
    let mut key = right.clone();
    key.substitute_columns(&mut |v, levels| match levels {
        0 => None,
        1 => {
            independent = false;
            None
        }
        _ => Some(Expr::OuterColumn {
            levels: levels - 1,
            value: ColumnRef::Column(v),
        }),
    });
    independent.then_some((subject.catalog_id()?.0, key))
}

pub(super) fn build_right<C: super::PlanCatalog>(
    node: super::LogicalPlan<'_>,
    (subject, key): (u64, Expr),
    parents: &[&[Vec<u64>]],
    filters: &mut Vec<Predicate>,
    catalog: &mut C,
    parameters: &mut std::collections::BTreeMap<usize, sql_types::SqlType>,
) -> Result<
    (
        Node<C::Table, C::Index>,
        Vec<Vec<u64>>,
        Vec<super::ColumnOrigin>,
    ),
    C::Error,
> {
    use super::{input, outer_node, PhysicalExprBuilder, Unsupported};
    use physical_plan::{InnerReuse, JoinCondition, JoinMethod, JoinOutput};
    let super::LogicalPlan::SubqueryFilter { outer, inner, .. } = node else {
        return Err(Unsupported.into());
    };
    let candidates = input(*outer, &[], &[], &[], catalog, parameters)?;
    let probe = input(*inner, &[], &[], &[], catalog, parameters)?;
    let slot = candidates
        .slots
        .iter()
        .position(|id| *id == subject)
        .ok_or(Unsupported)?;
    let width = candidates.slots.len();
    let mut columns = Vec::new();
    candidates.append_columns(&mut columns)?;
    let slots = vec![candidates.slots];
    let mut bindings = PhysicalExprBuilder::join(vec![&slots[0]]);
    let predicates = filters
        .drain(..)
        .map(|p| bindings.predicate(&p))
        .collect::<Result<_, _>>()?;
    parameters.extend(bindings.parameter_types());
    let root = Node::draft(OperatorKind::Filter {
        input: Box::new(outer_node(candidates.source)),
        predicates: physical_expr::ExpressionGroup::predicates(predicates),
    });
    let probe_slots = [probe.slots];
    let mut bindings = PhysicalExprBuilder::correlated(parents, &probe_slots);
    let computed = bindings.expression(&key)?;
    parameters.extend(bindings.parameter_types());
    let expressions = Projection::from_items(
        vec![ProjectionItem::Compute {
            result_type: computed.result_type().clone(),
            expr: computed,
        }],
        0,
    );
    let bound = Node::draft(OperatorKind::BindOuter {
        input: Box::new(outer_node(probe.source)),
    });
    let projected = Node::draft(OperatorKind::Projection {
        input: Box::new(bound),
        expressions,
    });
    let result = Node::draft(OperatorKind::Join {
        outer: Box::new(projected),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root,
            output: RowLayout::new(columns),
        })),
        method: JoinMethod::HashRightSemi {
            keys: vec![(InputSlot(0), InputSlot(slot))],
            widths: (1, width),
        },
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            on_probes: Vec::new(),
            lateral: false,
            parent_width: 0,
            predicates: Default::default(),
            output: JoinOutput::Semi,
            left_nulls: None,
        },
    });
    Ok((result, slots, vec![candidates.origin]))
}

/// An indexed ANY lookup that depends only on a more distant ancestor can
/// be materialized once per lateral invocation. The semi join still tests
/// each local row, and duplicate candidates cannot duplicate that row.
fn indexed<T, I>(input: &mut Node<T, I>, prefix: usize, width: usize) -> Option<()> {
    use physical_plan::{IndexSearch, ScanAccess};
    let base = prefix + width;
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    }, .. } = input
    else {
        return None;
    };
    let [ProjectionItem::Forward(result)] = items.as_mut_slice() else {
        return None;
    };
    if result.0 < base {
        return None;
    }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = input.as_mut() else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_ref() else {
        return None;
    };
    let Node { kind: OperatorKind::Scan {
        access:
            ScanAccess::Secondary {
                key: IndexSearch::Outer { slot, .. },
                ..
            },
        ..
    }, .. } = input.as_ref()
    else {
        return None;
    };
    if slot.0 >= prefix {
        return None;
    }
    let [test] = predicates.as_slice() else {
        return None;
    };
    let PhysicalExprKind::Call {
        function,
        arguments,
        ..
    } = test.kind()
    else {
        return None;
    };
    if !matches!(
        function.oid(),
        procedure::INT2EQ | procedure::INT4EQ | procedure::INT8EQ
    ) || !arguments.iter().all(|arg| arg.input_slot().is_some())
    {
        return None;
    }
    let rebound = super::lateral_join::remap(test, &|i| {
        if i < prefix {
            Some(i)
        } else if i >= base {
            Some(i - width)
        } else {
            None
        }
    })?;
    *predicates = physical_expr::ExpressionGroup::predicates(vec![rebound]);
    result.0 -= width;
    Some(())
}
