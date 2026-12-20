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
use super::{access, Input, InputSlot, JoinMethods};
use catalog_types::Column;
use executor::plan::{Inner, JoinMethod};
use optimizer::SubqueryTest;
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
            .any(|p| matches!(p,Predicate::NullTest{operand,negated:true} if operand==expr))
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
        || predicates.iter().any(|p| !matches!(p,Predicate::NullTest{operand,negated:true} if fields(right).contains(operand)))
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
    probes: &mut Vec<(usize, optimizer::ScalarProbe<'_>)>,
    catalog: &mut C,
    parameters: &mut std::collections::BTreeMap<usize, sql_types::SqlType>,
) -> Result<(Input<C::Table, C::Index>, bool), C::Error> {
    use executor::plan::{
        InnerReuse, JoinCondition, JoinOutput, PhysicalNode as Node, PhysicalPlan,
    };
    use optimizer::{LogicalPlan, ScalarProbe, Unsupported};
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
    let mut lowering = super::Lowering::join(vec![&input.slots]);
    let (_, test) = lowering.subquery(&rhs.slots, &[], &test)?;
    parameters.extend(lowering.parameter_types());
    let mut columns = Vec::new();
    input.append_columns(&mut columns)?;
    let outer = Box::new(super::outer_node(input.source));
    let root = if let Some(method) = anti {
        let executor::plan::SubqueryTest::Quantified { comparison, .. } = test else {
            return Err(Unsupported.into());
        };
        Node::Join {
            outer,
            inner: rhs.source,
            method,
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: Vec::new(),
                lateral: false,
                parent_width: 0,
                predicates: vec![comparison],
                output: JoinOutput::Anti,
                left_nulls: None,
            },
        }
    } else {
        Node::SubqueryFilter {
            outer,
            inner: rhs.source,
            predicates: Vec::new(),
            test,
        }
    };
    input.source = Inner::Query(Box::new(PhysicalPlan {
        root,
        output: sql_types::RowLayout::new(columns),
    }));
    conditions.clear();
    Ok((input, true))
}
