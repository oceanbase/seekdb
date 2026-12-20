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

//! Positive IN used as a filter only needs TRUE matches. Grouping the
//! correlation columns with the selected key removes multiplicity before
//! joining, without changing NULL semantics of projected or negated IN.
use super::{access, outer_node, Input, InputSlot, PlanCatalog, Unsupported};
use executor::plan::{
    AggregateExpr, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, PhysicalNode as Node,
    PhysicalPlan, Projection, SortKey,
};
use optimizer::{LogicalPlan, ScalarProbe, SubqueryTest};
use query::{ColumnRef, Comparison, Expr, Predicate, RelationIndex, Var};
use scalar::{PhysicalExpr, PhysicalExprKind};
use sql_types::{Oid, RowLayout};
use std::collections::BTreeMap;

pub(super) struct Keys(Vec<(u64, u64)>);

fn key(var: &Var, relation: RelationIndex) -> Option<u64> {
    if var.relation != relation || var.column_type.sql_type.builtin() != Some(Oid::INT4) {
        return None;
    }
    Some(var.catalog_id()?.0)
}

impl Keys {
    fn new(
        subject: &Expr,
        target: &Expr,
        filters: &[Predicate],
        relation: RelationIndex,
    ) -> Option<Self> {
        if filters.is_empty() {
            return None;
        }
        let mut pairs = Vec::new();
        for filter in filters {
            let Predicate::Compare {
                left,
                right,
                operator,
                ..
            } = filter
            else {
                return None;
            };
            if access::key_comparison(*operator) != Some(Comparison::Eq) {
                return None;
            }
            let (outer, inner) = match (left, right) {
                (
                    Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(a),
                    },
                    Expr::Column(ColumnRef::Column(b)),
                )
                | (
                    Expr::Column(ColumnRef::Column(b)),
                    Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(a),
                    },
                ) => (a, b),
                _ => return None,
            };
            pairs.push((key(outer, relation)?, key(inner, RelationIndex(0))?));
        }
        let (Expr::Column(ColumnRef::Column(a)), Expr::Column(ColumnRef::Column(b))) =
            (subject, target)
        else {
            return None;
        };
        pairs.push((key(a, relation)?, key(b, RelationIndex(0))?));
        Some(Self(pairs))
    }

    pub(super) fn filter(test: &SubqueryTest, filters: &[Predicate]) -> Option<Self> {
        let SubqueryTest::Quantified {
            left,
            right,
            operator,
            any: true,
        } = test
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(Comparison::Eq) {
            return None;
        }
        Self::new(left, right, filters, RelationIndex(0))
    }

    pub(super) fn join<T, I>(
        self,
        outer: Node<T, I>,
        slots: &[u64],
        inner: Input<T, I>,
    ) -> Result<Node<T, I>, Unsupported> {
        let mut layout = Vec::new();
        inner.append_columns(&mut layout)?;
        let mut output = Vec::new();
        let mut group = Vec::new();
        let mut expressions = Vec::new();
        let mut keys = Vec::new();
        let mut predicates = Vec::new();
        for (a, b) in self.0 {
            let l = InputSlot(slots.iter().position(|id| *id == a).ok_or(Unsupported)?);
            let i = InputSlot(
                inner
                    .slots
                    .iter()
                    .position(|id| *id == b)
                    .ok_or(Unsupported)?,
            );
            let r = InputSlot(output.len());
            output.push(layout.get(i.0).ok_or(Unsupported)?.clone());
            group.push(SortKey {
                slot: i,
                descending: false,
                nulls_first: false,
                comparison: Default::default(),
            });
            expressions.push(AggregateExpr::GroupKey(i));
            keys.push((l, r));
            // Bucket hashes can collide. Recheck every equality on the
            // compact aggregate tuple, not the original heap offsets.
            let input = |slot| PhysicalExpr::input(slot, Oid::INT4.sql_type());
            predicates.push(
                PhysicalExpr::try_new(
                    PhysicalExprKind::NativeCompare(
                        Comparison::Eq,
                        None,
                        input(l),
                        input(InputSlot(slots.len() + r.0)),
                    ),
                    Oid::BOOL.sql_type(),
                )
                .map_err(|_| Unsupported)?,
            );
        }
        let width = output.len();
        let root = Node::Aggregate {
            hashed: true,
            input: Box::new(outer_node(inner.source)),
            input_layout: RowLayout::new(layout).into(),
            keys: group,
            sets: Vec::new(),
            expressions,
        };
        let join = Node::Join {
            outer: Box::new(outer),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root,
                output: RowLayout::new(output),
            })),
            method: JoinMethod::HashPairs {
                keys,
                build_left: false,
                widths: (slots.len(), width),
            },
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: Vec::new(),
                lateral: false,
                parent_width: 0,
                predicates,
                output: JoinOutput::Matches,
                left_nulls: None,
            },
        };
        Ok(Node::Projection {
            input: Box::new(join),
            expressions: Projection::Prefix(slots.len()),
        })
    }
}

/// For LEFT JOIN, only the null-extended input may be restricted this way.
/// Keys::new checks both the tested column and every correlated reference.
pub(super) fn restrict_right<C: PlanCatalog>(
    mut input: Input<C::Table, C::Index>,
    relation: RelationIndex,
    conditions: &mut Vec<Predicate>,
    probes: &mut Vec<(usize, ScalarProbe<'_>)>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, sql_types::SqlType>,
) -> Result<(Input<C::Table, C::Index>, bool), C::Error> {
    let candidate = || {
        let [Predicate::Truth(Expr::Call {
            function: query::Function::ArrayMember,
            operands,
            ..
        })] = conditions.as_slice()
        else {
            return None;
        };
        let [Expr::Subquery { index, .. }, subject] = operands.as_ref() else {
            return None;
        };
        let [(id, ScalarProbe::Rows(probe))] = probes.as_slice() else {
            return None;
        };
        if id != index
            || !matches!(input.source, Inner::Table(_))
            || !probe.children.is_empty()
            || probe.limit.count.is_some()
            || probe.limit.offset != 0
            || !probe.order.is_empty()
            || probe.distinct
            || !matches!(probe.input, LogicalPlan::Scan { lock: None, .. })
        {
            return None;
        }
        Keys::new(
            subject,
            &probe.target.expression,
            &probe.predicates,
            relation,
        )
    };
    let Some(keys) = candidate() else {
        return Ok((input, false));
    };
    let Some((_, ScalarProbe::Rows(probe))) = probes.pop() else {
        return Err(Unsupported.into());
    };
    let inner = super::input(probe.input, &[], &[], &[], catalog, parameters)?;
    let mut columns = Vec::new();
    input.append_columns(&mut columns)?;
    let root = keys.join(outer_node(input.source), &input.slots, inner)?;
    input.source = Inner::Query(Box::new(PhysicalPlan {
        root,
        output: RowLayout::new(columns),
    }));
    conditions.clear();
    Ok((input, true))
}
