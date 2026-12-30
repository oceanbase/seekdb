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

//! NOT IN is a two-valued anti join only if every component is known
//! non-null. Use validated read metadata, not the write-side restriction
//! (NOT VALID permits pre-existing nulls).
use physical_plan::OperatorKind;
use super::{access, Input, InputSlot, JoinMethods};
use catalog_types::Column;
use physical_plan::{Inner, JoinMethod};
use crate::SubqueryTest;
use query::{ColumnRef, Comparison, ComparisonOperator, Expr, Predicate};

fn fields(expr: &Expr) -> &[Expr] {
    match expr {
        Expr::Row(items) => items,
        other => std::slice::from_ref(other),
    }
}

fn key(
    expr: &Expr,
    columns: &[Column],
    slots: &[u64],
    predicates: &[Predicate],
) -> Option<InputSlot> {
    let Expr::Column(ColumnRef::Column(v)) = expr else {
        return None;
    };
    let id = v.catalog_id()?.0;
    let column = columns.iter().find(|c| c.id == id)?;
    if v.relation.0 != 0 || !column.column_type.sql_type.is_signed_integer() {
        return None;
    }
    if !column.not_null_for_read
        && !predicates
            .iter()
            .any(|p| matches!(p,Predicate::NullTest{ row_width: None,operand,negated:true} if operand==expr))
    {
        return None;
    }
    slots.iter().position(|n| *n == id).map(InputSlot)
}

pub(super) fn method<T, I>(
    enabled: JoinMethods,
    columns: &[Column],
    slots: &[Vec<u64>],
    inner: &Input<T, I>,
    predicates: &[Predicate],
    test: &mut SubqueryTest,
    negated: bool,
) -> Option<JoinMethod> {
    let SubqueryTest::Quantified {
        left,
        right,
        operator,
        any,
    } = test
    else {
        return None;
    };
    let [layout] = slots else {
        return None;
    };
    let op = access::key_comparison(*operator)?;
    let ordered = negated
        && *any
        && matches!(
            op,
            Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge
        );
    if !(ordered || (!negated && !*any && op == Comparison::Ne))
        || !matches!(inner.source,Inner::Table(_)) || fields(left).len()!=fields(right).len()
        || predicates.iter().any(|p| !matches!(p,Predicate::NullTest{ row_width: None,operand,negated:true} if fields(right).contains(operand)))
    {return None;}
    let keys = fields(left)
        .iter()
        .zip(fields(right))
        .map(|(l, r)| {
            Some((
                key(l, columns, layout, &[])?,
                key(r, &inner.columns, &inner.slots, predicates)?,
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    if ordered {
        return Some(JoinMethod::NestedLoop { probe: None });
    }
    let &(outer, inner) = keys.first()?;
    let method = if enabled.merge && (keys.len() > 1 || !enabled.hash) {
        JoinMethod::Merge { keys }
    } else if enabled.hash {
        JoinMethod::Hash {
            outer: vec![outer],
            inner,
        }
    } else {
        return None;
    };
    // Recheck equality on the complete tuple, including secondary keys
    // when only a single integer is used as the hash probe.
    *operator = ComparisonOperator::Native(Comparison::Eq);
    *any = true;
    Some(method)
}

/// A right-only ON predicate can be applied before materializing the
/// nullable input. Prove non-nullability there, before null extension.
/// A left-side reference, even in the subquery, prevents this move.
pub(super) fn restrict_right<C: super::PlanCatalog>(
    mut input: Input<C::Table, C::Index>,
    relation: query::RelationIndex,
    conditions: &mut Vec<Predicate>,
    probes: &mut Vec<(usize, crate::ScalarProbe<'_>)>,
    catalog: &mut C,
    parameters: &mut std::collections::BTreeMap<usize, sql_types::SqlType>,
) -> Result<(Input<C::Table, C::Index>, bool), C::Error> {
    use physical_plan::{
        InnerReuse, JoinCondition, JoinOutput, Operator as Node, PhysicalPlan,
    };
    use crate::{LogicalPlan, ScalarProbe, Unsupported};
    let [Predicate::Not(Expr::Call {
        function: query::Function::ArrayMember,
        operands,
        ..
    })] = conditions.as_slice()
    else {
        return Ok((input, false));
    };
    let [Expr::Subquery { index, .. }, Expr::Column(ColumnRef::Column(subject))] =
        operands.as_ref()
    else {
        return Ok((input, false));
    };
    let [(id, ScalarProbe::Rows(probe))] = probes.as_slice() else {
        return Ok((input, false));
    };
    if index != id
        || subject.relation != relation
        || !matches!(input.source, Inner::Table(_))
        || !subject.column_type.sql_type.is_signed_integer()
        || !probe.independent
        || !probe.children.is_empty()
        || !probe.predicates.is_empty()
        || probe.limit.count.is_some()
        || probe.limit.offset != 0
        || !probe.order.is_empty()
        || probe.distinct
        || !matches!(probe.input, LogicalPlan::Scan { lock: None, .. })
        || !matches!(&probe.target.expression,Expr::Column(ColumnRef::Column(v))
            if v.column_type.sql_type.is_signed_integer())
    {
        return Ok((input, false));
    }
    let mut subject = subject.clone();
    subject.relation = query::RelationIndex(0);
    let Some((_, ScalarProbe::Rows(probe))) = probes.pop() else {
        return Err(Unsupported.into());
    };
    let rhs = super::input(probe.input, &[], &[], &[], catalog, parameters)?;
    let mut test = SubqueryTest::Quantified {
        left: Expr::Column(ColumnRef::Column(subject)),
        operator: ComparisonOperator::Native(Comparison::Ne),
        right: probe.target.expression,
        any: false,
    };
    let anti = method(
        catalog.join_methods(),
        &input.columns,
        std::slice::from_ref(&input.slots),
        &rhs,
        &[],
        &mut test,
        false,
    );
    let mut bindings = super::PhysicalExprBuilder::join(vec![&input.slots]);
    let (_, test) = bindings.subquery(&rhs.slots, &[], &test)?;
    parameters.extend(bindings.parameter_types());
    let mut columns = Vec::new();
    input.append_columns(&mut columns)?;
    let outer = Box::new(super::outer_node(input.source));
    let root = if let Some(method) = anti {
        let physical_plan::SubqueryTest::Quantified { comparison, .. } = test else {
            return Err(Unsupported.into());
        };
        Node::draft(OperatorKind::Join {
            outer,
            inner: rhs.source,
            method,
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: Vec::new(),
                lateral: false,
                parent_width: 0,
                predicates: physical_expr::ExpressionGroup::predicates(vec![comparison]),
                output: JoinOutput::Anti,
                left_nulls: None,
            },
        })
    } else {
        Node::draft(OperatorKind::SubqueryFilter {
            outer,
            inner: rhs.source,
            predicates: Default::default(),
            test,
        })
    };
    input.source = Inner::Query(Box::new(PhysicalPlan {
        root,
        output: sql_types::RowLayout::new(columns),
    }));
    conditions.clear();
    Ok((input, true))
}

fn coalesced(expr: &physical_expr::PhysicalExpr) -> bool {
    use physical_expr::PhysicalExprKind as Kind;
    let Kind::FirstNonNull { inputs, .. } = expr.kind() else {
        return false;
    };
    expr.result_type().is_signed_integer()
        && inputs
            .iter()
            .all(|v| matches!(v.kind(), Kind::Input(_) | Kind::Constant(_)))
        && inputs
            .iter()
            .any(|v| matches!(v.kind(),Kind::Constant(c) if !c.is_null()))
}

/// A simple grouping key keeps its input nullability. Grouping sets,
/// expressions and outer joins need separate proofs. Membership has no
/// use for the ordering of a single grouping column.
fn grouped_key<C: super::PlanCatalog>(
    catalog: &C,
    root: &mut physical_plan::Operator<C::Table, C::Index>,
) -> Result<bool, C::Error> {
    use physical_plan::{AggregateExpr, Operator as Node, Projection, ProjectionItem};
    let Node { kind: OperatorKind::Aggregate {
        hashed,
        input,
        input_layout,
        keys,
        sets,
        expressions,
    }, .. } = root
    else {
        return Ok(false);
    };
    let [AggregateExpr::GroupKey(output)] = expressions.as_slice() else {
        return Ok(false);
    };
    let [group] = keys.as_slice() else {
        return Ok(false);
    };
    if !sets.is_empty()
        || group.slot != *output
        || !input_layout
            .column(output.0)
            .is_some_and(|ty| ty.sql_type.is_signed_integer())
    {
        return Ok(false);
    }
    let Node { kind: OperatorKind::Sort { input: source, .. }, .. } = &mut **input else {
        return Ok(false);
    };
    let Node { kind: OperatorKind::Projection {
        input: scan,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &**source
    else {
        return Ok(false);
    };
    let Some(ProjectionItem::Forward(slot)) = items.get(output.0) else {
        return Ok(false);
    };
    let Node { kind: OperatorKind::Scan { table, .. }, .. } = &**scan else {
        return Ok(false);
    };
    if !catalog.hash_aggregation_enabled() {
        return Ok(false);
    }
    let required = catalog.required_input(table, slot.0)?;
    *hashed = true;
    *input = std::mem::replace(source, Box::new(Node::draft(OperatorKind::OneRow)));
    Ok(required)
}

/// When a nullable column has a non-null COALESCE fallback, hash the
/// computed key, retaining all original slots for the outer projection.
pub(super) fn projected<C: super::PlanCatalog>(
    catalog: &C,
    columns: &[Column],
    slots: &[Vec<u64>],
    outer: &mut physical_plan::Operator<C::Table, C::Index>,
    inner: &mut Input<C::Table, C::Index>,
    test: &SubqueryTest,
    bindings: &mut super::PhysicalExprBuilder<'_>,
    merge: bool,
) -> Result<Option<(JoinMethod, std::sync::Arc<physical_expr::PhysicalExpr>)>, C::Error> {
    use physical_plan::{Operator as Node, Projection, ProjectionItem};
    use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
    let SubqueryTest::Quantified {
        left,
        operator,
        right,
        any: false,
    } = test
    else {
        return Ok(None);
    };
    let [layout] = slots else { return Ok(None) };
    if !catalog.join_methods().hash
        || access::key_comparison(*operator) != Some(Comparison::Ne)
        || columns.is_empty()
        || !matches!(outer, Node { kind: OperatorKind::Scan { .. }, .. })
    {
        return Ok(None);
    }
    let (Some(lty), Some(rty)) = (left.sql_type(), right.sql_type()) else {
        return Ok(None);
    };
    if !lty.is_signed_integer() || !rty.is_signed_integer() {
        return Ok(None);
    }
    let mut ordered = false;
    let rhs = match &mut inner.source {
        Inner::Table(_) => {
            let Some(slot) = key(right, &inner.columns, &inner.slots, &[]) else {
                return Ok(None);
            };
            slot
        }
        Inner::Query(plan) if plan.output.len() == 1 => {
            let required = match &mut plan.root {
                Node { kind: OperatorKind::Projection {
                    expressions: Projection::Expressions { items, .. }, input,
                }, .. } => match items.as_slice() {
                    [ProjectionItem::Compute { expr, .. }] => coalesced(expr),
                    [ProjectionItem::Forward(slot)] if merge => {
                        let proof = super::joined_membership::required(catalog, input, *slot)?;
                        ordered = proof.ordered;
                        proof.required
                    }
                    _ => false,
                },
                root => grouped_key(catalog, root)?,
            };
            if !required
                || !matches!(right,Expr::Column(ColumnRef::Column(v)) if v.identity==query::ColumnIdentity::Output(query::OutputOrdinal(0)))
            {
                return Ok(None);
            }
            InputSlot(0)
        }
        _ => return Ok(None),
    };
    let mut width = layout.len();
    let lhs = if let Some(slot) = key(left, columns, layout, &[]) {
        slot
    } else if matches!(left, Expr::Coalesce { .. }) {
        let expr = bindings.expression(left)?;
        if !coalesced(&expr) {
            return Ok(None);
        }
        let mut items = (0..width)
            .map(|i| ProjectionItem::Forward(InputSlot(i)))
            .collect::<Vec<_>>();
        items.push(ProjectionItem::Compute {
            expr,
            result_type: lty.clone(),
        });
        *outer = Node::draft(OperatorKind::Projection {
            input: Box::new(std::mem::replace(outer, Node::draft(OperatorKind::OneRow))),
            expressions: Projection::from_items(items, 0),
        });
        width += 1;
        InputSlot(width - 1)
    } else {
        return Ok(None);
    };
    let comparison = PhysicalExpr::try_new(
        Kind::NativeCompare(
            Comparison::Eq,
            None,
            PhysicalExpr::input(lhs, lty),
            PhysicalExpr::input(InputSlot(width + rhs.0), rty),
        ),
        sql_types::Oid::BOOL.sql_type(),
    )
    .map_err(|_| crate::Unsupported)?;
    Ok(Some((
        if ordered {
            JoinMethod::Merge { keys: vec![(lhs, rhs)] }
        } else {
            JoinMethod::Hash { outer: vec![lhs], inner: rhs }
        },
        comparison,
    )))
}

/// A small set of candidates can check absence without building the
/// complete exclusion set. Only use equality after the NOT IN null proof.
pub(super) fn prefer_points<C: super::PlanCatalog>(
    catalog: &C,
    outer: &super::LogicalPlan<'_>,
    inner: &super::LogicalPlan<'_>,
    test: &SubqueryTest,
) -> Result<bool, C::Error> {
    use super::LogicalPlan::Scan;
    if !catalog.join_methods().nested_loop
        || !catalog.index_scans_enabled()
        || !matches!(
            test,
            SubqueryTest::Exists { negated: true } | SubqueryTest::Quantified { any: false, .. }
        )
    {
        return Ok(false);
    }
    let (
        Scan {
            table: left,
            lock: None,
            ..
        },
        Scan {
            table: right,
            lock: None,
            ..
        },
    ) = (outer, inner)
    else {
        return Ok(false);
    };
    Ok(
        matches!((catalog.estimated_rows(left)?,catalog.estimated_rows(right)?),
        (Some(n),Some(m)) if n*3.0<m),
    )
}

pub(super) fn point<C: super::PlanCatalog>(
    catalog: &C,
    source: &mut Inner<C::Table, C::Index>,
    slots: &[u64],
    columns: &[Column],
    physical: &physical_plan::SubqueryTest,
    method: Option<&JoinMethod>,
    logical: &SubqueryTest,
) -> Result<bool, C::Error> {
    use physical_plan::{IndexSearch, SubqueryTest as Physical};
    let Inner::Table(table) = &*source else {
        return Ok(false);
    };
    let (slot, field) = match (physical, method, logical) {
        (
            Physical::Exists {
                negated: true,
                membership: Some(keys),
                ..
            },
            _,
            _,
        ) => *keys,
        (
            Physical::Quantified { .. },
            Some(JoinMethod::Hash { outer, inner }),
            SubqueryTest::Quantified {
                left: Expr::Column(_),
                right: Expr::Column(_),
                any: true,
                ..
            },
        ) if outer.len() == 1 => (outer[0], *inner),
        _ => return Ok(false),
    };
    let Some(&key) = slots.get(field.0) else {
        return Ok(false);
    };
    let Some(path) = catalog
        .strict_point_index(table, key)?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(false);
    };
    let key = IndexSearch::Outer {
        slot,
        position: 0,
        covered: true,
    };
    let access = physical_plan::ScanAccess::Secondary {
        index: path.storage,
        key,
    };
    super::reduce::install_scan::<C>(source, slots, columns, access)
}
