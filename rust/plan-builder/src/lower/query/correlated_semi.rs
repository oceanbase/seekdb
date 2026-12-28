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
use super::{Input, InputSlot, PlanCatalog, Unsupported, access, outer_node};
use optimizer::{ScalarProbe, SubqueryTest};
use physical_expr::{PhysicalExpr, PhysicalExprKind};
use physical_plan::{
    AggregateExpr, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, Projection, SortKey,
};
use query::{ColumnRef, Comparison, Expr, Predicate, RelationIndex};
use sql_types::{Oid, RowLayout};
use std::collections::BTreeMap;

use optimizer::physical_planner::subquery::semi::{Restriction, SemiJoin, Split};

pub(super) fn bind<T, I>(
    plan: SemiJoin,
    mut outer: Node<T, I>,
    slots: &[u64],
    inner: Input<T, I>,
) -> Result<Node<T, I>, Unsupported> {
    if let Some([a, b]) = plan.equal {
        let input =
            |id| Ok::<_, Unsupported>(PhysicalExpr::input(slot(slots, id)?, Oid::INT4.sql_type()));
        let predicate = PhysicalExpr::try_new(
            PhysicalExprKind::NativeCompare(Comparison::Eq, None, input(a)?, input(b)?),
            Oid::BOOL.sql_type(),
        )
        .map_err(|_| Unsupported)?;
        outer = Node::Filter {
            input: Box::new(outer),
            predicates: physical_expr::ExpressionGroup::predicates(vec![predicate]),
        };
    }
    Keys(plan.keys.0).join(outer, slots, inner)
}

struct Keys(Vec<(u64, u64)>);
impl Keys {
    pub(super) fn join<T, I>(
        self,
        outer: Node<T, I>,
        slots: &[u64],
        inner: Input<T, I>,
    ) -> Result<Node<T, I>, Unsupported> {
        let inner = distinct(inner, self.0.iter().map(|k| k.1))?;
        let keys = self
            .0
            .iter()
            .enumerate()
            .map(|(i, (a, _))| Ok((slot(slots, *a)?, InputSlot(i))))
            .collect::<Result<Vec<_>, Unsupported>>()?;
        let join = hash(outer, inner, keys, (slots.len(), self.0.len()), false)?;
        Ok(Node::Projection {
            input: Box::new(join),
            expressions: Projection::Prefix(slots.len()),
        })
    }
}

fn slot(slots: &[u64], id: u64) -> Result<InputSlot, Unsupported> {
    Ok(InputSlot(
        slots.iter().position(|s| *s == id).ok_or(Unsupported)?,
    ))
}

fn distinct<T, I>(
    inner: Input<T, I>,
    ids: impl Iterator<Item = u64>,
) -> Result<Inner<T, I>, Unsupported> {
    let mut layout = Vec::new();
    inner.append_columns(&mut layout)?;
    let mut output = Vec::new();
    let mut group = Vec::new();
    let mut expressions = Vec::new();
    for id in ids {
        let i = slot(&inner.slots, id)?;
        output.push(layout.get(i.0).ok_or(Unsupported)?.clone());
        group.push(SortKey {
            slot: i,
            descending: false,
            nulls_first: false,
            comparison: Default::default(),
        });
        expressions.push(AggregateExpr::GroupKey(i));
    }
    let root = Node::Aggregate {
        hashed: true,
        input: Box::new(outer_node(inner.source)),
        input_layout: RowLayout::new(layout).into(),
        keys: group,
        sets: Vec::new(),
        expressions,
    };
    Ok(Inner::Query(Box::new(PhysicalPlan {
        root,
        output: RowLayout::new(output),
    })))
}

fn hash<T, I>(
    outer: Node<T, I>,
    inner: Inner<T, I>,
    keys: Vec<(InputSlot, InputSlot)>,
    widths: (usize, usize),
    build_left: bool,
) -> Result<Node<T, I>, Unsupported> {
    // Bucket hashes can collide. Recheck every equality on the compact
    // aggregate tuple, not the original heap offsets.
    let input = |slot| PhysicalExpr::input(slot, Oid::INT4.sql_type());
    let predicates = keys
        .iter()
        .map(|&(l, r)| {
            PhysicalExpr::try_new(
                PhysicalExprKind::NativeCompare(
                    Comparison::Eq,
                    None,
                    input(l),
                    input(InputSlot(widths.0 + r.0)),
                ),
                Oid::BOOL.sql_type(),
            )
            .map_err(|_| Unsupported)
        })
        .collect::<Result<_, _>>()?;
    Ok(Node::Join {
        outer: Box::new(outer),
        inner,
        method: JoinMethod::HashPairs {
            keys,
            build_left,
            widths,
        },
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            on_probes: Vec::new(),
            lateral: false,
            parent_width: 0,
            predicates: physical_expr::ExpressionGroup::predicates(predicates),
            output: JoinOutput::Matches,
            left_nulls: None,
        },
    })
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
    if !matches!(input.source, Inner::Table(_)) {
        return Ok((input, false));
    }
    let [(_, ScalarProbe::Rows(probe))] = probes.as_mut_slice() else {
        return Ok((input, false));
    };
    let Some(choice) = probe.strategy.as_mut().ok_or(Unsupported)?.semi.take() else {
        return Ok((input, false));
    };
    if let Restriction::Exists {
        condition: index,
        key,
    } = *choice
    {
        let Some((_, ScalarProbe::Rows(mut probe))) = probes.pop() else {
            return Err(Unsupported.into());
        };
        let inner = super::input(probe.input, &[], &[], &[], catalog, parameters)?;
        let mut columns = Vec::new();
        input.append_columns(&mut columns)?;
        let mut slots = vec![&[][..]; relation.0];
        slots.push(input.slots.as_slice());
        let mut bindings = super::PhysicalExprBuilder::join(slots);
        let equality = probe.predicates.remove(key);
        let mut outer = outer_node(input.source);
        if !probe.predicates.is_empty() {
            let gates = probe
                .predicates
                .iter()
                .map(|p| bindings.predicate(p))
                .collect::<Result<Vec<_>, _>>()?;
            outer = Node::Filter {
                input: Box::new(outer),
                predicates: physical_expr::ExpressionGroup::predicates(gates),
            };
        }
        let (predicates, test) = crate::lower::builder::subquery(
            &mut bindings,
            &inner.slots,
            &[equality],
            &SubqueryTest::Exists { negated: false },
        )?;
        parameters.extend(bindings.parameter_types());
        input.source = Inner::Query(Box::new(PhysicalPlan {
            root: Node::SubqueryFilter {
                outer: Box::new(outer),
                inner: inner.source,
                predicates: physical_expr::ExpressionGroup::predicates(predicates),
                test,
            },
            output: RowLayout::new(columns),
        }));
        conditions.remove(index);
        return Ok((input, true));
    }
    let (keys, minimum) = match *choice {
        Restriction::Exists { .. } => return Err(Unsupported.into()),
        Restriction::Minimum {
            keys,
            index,
            memoize,
        } => (Keys(keys.0), Some((index, memoize))),
        Restriction::Member(keys) => (Keys(keys.0), None),
    };
    let Some((_, ScalarProbe::Rows(probe))) = probes.pop() else {
        return Err(Unsupported.into());
    };
    let inner = super::input(probe.input, &[], &[], &[], catalog, parameters)?;
    let mut columns = Vec::new();
    input.append_columns(&mut columns)?;
    let root = if let Some((index, memoize)) = minimum {
        minimum_join(
            outer_node(input.source),
            &input.slots,
            inner,
            keys,
            probe.target,
            probe.predicates,
            relation,
            index,
            memoize,
            catalog,
        )?
    } else {
        keys.join(outer_node(input.source), &input.slots, inner)?
    };
    input.source = Inner::Query(Box::new(PhysicalPlan {
        root,
        output: RowLayout::new(columns),
    }));
    conditions.clear();
    Ok((input, true))
}

pub(super) fn split<T, I>(
    split: &Split,
    left: Node<T, I>,
    a: &[u64],
    right: Inner<T, I>,
    b: &[u64],
    keys: Input<T, I>,
) -> Result<Node<T, I>, Unsupported> {
    let first = hash(
        left,
        distinct(keys, split.group.into_iter())?,
        vec![(slot(a, split.subject)?, InputSlot(1))],
        (a.len(), 2),
        false,
    )?;
    let width = a.len() + 2;
    let joined = hash(
        first,
        right,
        vec![(InputSlot(a.len()), slot(b, split.correlated)?)],
        (width, b.len()),
        split.build_left,
    )?;
    let items = (0..a.len())
        .chain(width..width + b.len())
        .map(|i| physical_plan::ProjectionItem::Forward(InputSlot(i)))
        .collect();
    Ok(Node::Projection {
        input: Box::new(joined),
        expressions: Projection::from_items(items, 0),
    })
}

/// Evaluate the aggregate for a right-hand candidate, before null extension.
/// The ordered path stops at the first qualifying non-null value. An empty
/// scan yields SQL NULL, just as the ordinary aggregate does.
fn minimum_join<C: PlanCatalog>(
    outer: Node<C::Table, C::Index>,
    slots: &[u64],
    inner: Input<C::Table, C::Index>,
    keys: Keys,
    target: query::TargetEntry<'_>,
    predicates: Vec<Predicate>,
    relation: RelationIndex,
    index: Option<Oid>,
    memoize: bool,
    catalog: &C,
) -> Result<Node<C::Table, C::Index>, C::Error> {
    use super::{PhysicalExprBuilder, ProjectionSpec, builder};
    use physical_plan::{IndexSearch, ProjectionItem, ScanAccess};
    let [(group, foreign), (subject, value)] = keys.0.as_slice() else {
        return Err(Unsupported.into());
    };
    let group = slot(slots, *group)?;
    let subject = slot(slots, *subject)?;
    let field = slot(&inner.slots, *value)?;
    let foreign = slot(&inner.slots, *foreign)?;
    let Inner::Table(table) = inner.source else {
        return Err(Unsupported.into());
    };
    let ty = Oid::INT4.sql_type();
    let eq = |local, outer| {
        let param = PhysicalExpr::try_new(PhysicalExprKind::OuterInput(outer), ty.clone())
            .map_err(|_| Unsupported)?;
        PhysicalExpr::try_new(
            PhysicalExprKind::NativeCompare(
                Comparison::Eq,
                None,
                PhysicalExpr::input(local, ty.clone()),
                param,
            ),
            Oid::BOOL.sql_type(),
        )
        .map_err(|_| Unsupported)
    };
    let index = index
        .map(|index| catalog.bind_index(&table, index))
        .transpose()?;
    let result = if let Some(index) = index {
        let scan = Node::Scan {
            table,
            access: ScanAccess::Secondary {
                index,
                key: IndexSearch::SignedRange {
                    lower: i32::MIN.into(),
                    upper: i32::MAX.into(),
                },
            },
        };
        let matched = Node::Filter {
            input: Box::new(scan),
            predicates: physical_expr::ExpressionGroup::predicates(vec![eq(foreign, group)?]),
        };
        let project = Node::Projection {
            input: Box::new(matched),
            expressions: Projection::from_items(vec![ProjectionItem::Forward(field)], 0),
        };
        Node::ScalarSubquery {
            replaces_minmax: true,
            input: Box::new(Node::Limit {
                input: Box::new(project),
                count: 1,
                offset: 0,
            }),
            result_type: ty.clone(),
        }
    } else {
        let mut scope = vec![Vec::new(); relation.0];
        scope.push(slots.to_vec());
        let mut spec = ProjectionSpec {
            projection: vec![target],
            filter: predicates,
            ..Default::default()
        };
        spec.resolve_aggregates(catalog)?;
        let bindings =
            PhysicalExprBuilder::correlated(&[&scope], std::slice::from_ref(&inner.slots));
        let scan = Node::BindOuter {
            input: Box::new(outer_node(Inner::Table(table))),
        };
        builder::project_query(spec, bindings, scan, Default::default())?
            .plan
            .root
    };
    let root = Node::Filter {
        input: Box::new(result),
        predicates: physical_expr::ExpressionGroup::predicates(vec![eq(InputSlot(0), subject)?]),
    };
    let output = RowLayout::new(vec![sql_types::ColumnDesc::new(ty, true)]);
    let reuse = if memoize {
        InnerReuse::MemoizePair {
            slots: [subject, group],
        }
    } else {
        InnerReuse::Scan
    };
    let join = Node::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan { root, output })),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            reuse,
            on_probes: vec![],
            lateral: true,
            parent_width: 0,
            predicates: Default::default(),
            output: JoinOutput::Matches,
            left_nulls: None,
        },
    };
    // A scalar aggregate returns at most one match. Drop its result
    // column before this input participates in outer null extension.
    Ok(Node::Projection {
        input: Box::new(join),
        expressions: Projection::Prefix(slots.len()),
    })
}

/// With a loop semi join the inner side needs just the comparison key.
/// Evaluate local NULL restrictions before projecting and buffering it.
pub(super) struct FilteredKey {
    column: InputSlot,
    tests: Vec<std::sync::Arc<PhysicalExpr>>,
    equality: std::sync::Arc<PhysicalExpr>,
}

impl FilteredKey {
    pub(super) fn choose(
        width: usize,
        test: &SubqueryTest,
        physical: &physical_plan::SubqueryTest,
        filters: &[std::sync::Arc<PhysicalExpr>],
    ) -> Option<Self> {
        let SubqueryTest::Quantified {
            operator,
            left,
            right,
            any: true,
        } = test
        else {
            return None;
        };
        if filters.is_empty()
            || access::key_comparison(*operator) != Some(Comparison::Eq)
            || ![left, right]
                .iter()
                .all(|e| e.sql_type().is_some_and(|t| t.is_signed_integer()))
        {
            return None;
        }
        let physical_plan::SubqueryTest::Quantified { comparison, .. } = physical else {
            return None;
        };
        let mut column = None;
        comparison.visit_inputs(&mut |i| {
            if i.0 >= width {
                column = Some(i)
            }
        });
        let column = column?;
        if !matches!(left, Expr::Column(ColumnRef::Column(_)))
            || !matches!(right, Expr::Column(ColumnRef::Column(_)))
        {
            return None;
        }
        let tests = filters
            .iter()
            .map(|p| {
                let PhysicalExprKind::IsNotNull(x) = p.kind() else {
                    return None;
                };
                x.input_slot()?;
                super::lateral_join::remap(p, &|i| i.checked_sub(width))
            })
            .collect::<Option<Vec<_>>>()?;
        let equality = super::lateral_join::remap(comparison, &|i| {
            if i < width {
                Some(i)
            } else {
                (i == column.0).then_some(width)
            }
        })?;
        Some(Self {
            column: InputSlot(column.0 - width),
            tests,
            equality,
        })
    }

    pub(super) fn join<T, I>(
        self,
        outer: Node<T, I>,
        source: Inner<T, I>,
        layout: Vec<sql_types::ColumnDesc>,
        group: bool,
        width: usize,
    ) -> Result<Node<T, I>, Unsupported> {
        let output = RowLayout::new(vec![layout.get(self.column.0).ok_or(Unsupported)?.clone()]);
        let filtered = Node::Filter {
            input: Box::new(outer_node(source)),
            predicates: physical_expr::ExpressionGroup::predicates(self.tests),
        };
        let root = if group {
            Node::Aggregate {
                hashed: true,
                input: Box::new(filtered),
                input_layout: RowLayout::new(layout).into(),
                keys: vec![SortKey {
                    slot: self.column,
                    descending: false,
                    nulls_first: false,
                    comparison: Default::default(),
                }],
                sets: Vec::new(),
                expressions: vec![AggregateExpr::GroupKey(self.column)],
            }
        } else {
            Node::Projection {
                input: Box::new(filtered),
                expressions: Projection::from_items(
                    vec![physical_plan::ProjectionItem::Forward(self.column)],
                    0,
                ),
            }
        };
        let join = Node::Join {
            outer: Box::new(outer),
            inner: Inner::Query(Box::new(PhysicalPlan { root, output })),
            method: JoinMethod::NestedLoop { probe: None },
            condition: JoinCondition {
                output: if group {
                    JoinOutput::Matches
                } else {
                    JoinOutput::Semi
                },
                reuse: InnerReuse::Materialize,
                predicates: physical_expr::ExpressionGroup::predicates(vec![self.equality]),
                on_probes: vec![],
                left_nulls: None,
                lateral: false,
                parent_width: 0,
            },
        };
        Ok(if group {
            Node::Projection {
                input: Box::new(join),
                expressions: Projection::Prefix(width),
            }
        } else {
            join
        })
    }
}
