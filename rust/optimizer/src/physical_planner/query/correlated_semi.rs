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
use physical_plan::OperatorKind;
use super::{access, outer_node, Input, InputSlot, PlanCatalog, Unsupported};
use physical_plan::{
    AggregateExpr, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, Projection, SortKey,
};
use crate::{LogicalPlan, ScalarProbe, SubqueryTest};
use query::{ColumnRef, Comparison, Expr, Predicate, RelationIndex, Var};
use physical_expr::{PhysicalExpr, PhysicalExprKind};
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
        tested: RelationIndex,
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
        pairs.push((key(a, tested)?, key(b, RelationIndex(0))?));
        Some(Self(pairs))
    }

    /// In a positive WHERE test, (x,y) IN (SELECT k,k ...) implies
    /// x = y. Filter those rows first and group the build key only once.
    pub(super) fn repeated(
        test: &SubqueryTest,
        slots: &[u64],
    ) -> Option<(Self, std::sync::Arc<PhysicalExpr>)> {
        let SubqueryTest::Quantified {
            left: Expr::Row(lhs),
            right: Expr::Row(rhs),
            operator,
            any: true,
        } = test
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(Comparison::Eq) {
            return None;
        }
        let columns = |fields: &[Expr]| {
            let [Expr::Column(ColumnRef::Column(x)), Expr::Column(ColumnRef::Column(y))] = fields
            else {
                return None;
            };
            Some((key(x, RelationIndex(0))?, key(y, RelationIndex(0))?))
        };
        let (a, b) = columns(rhs)?;
        let (x, y) = columns(lhs)?;
        if a != b || x == y {
            return None;
        }
        let input = |id| {
            Some(PhysicalExpr::input(
                slot(slots, id).ok()?,
                Oid::INT4.sql_type(),
            ))
        };
        let restriction = PhysicalExpr::try_new(
            PhysicalExprKind::NativeCompare(Comparison::Eq, None, input(x)?, input(y)?),
            Oid::BOOL.sql_type(),
        )
        .ok()?;
        Some((Self(vec![(x, a)]), restriction))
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
        Self::new(left, right, filters, RelationIndex(0), RelationIndex(0))
    }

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
        Ok(Node::draft(OperatorKind::Projection {
            input: Box::new(join),
            expressions: Projection::Prefix(slots.len()),
        }))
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
    let root = Node::draft(OperatorKind::Aggregate {
        hashed: true,
        input: Box::new(outer_node(inner.source)),
        input_layout: RowLayout::new(layout).into(),
        keys: group,
        sets: Vec::new(),
        expressions,
    });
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
    Ok(Node::draft(OperatorKind::Join {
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
    }))
}

fn on_keys(
    conditions: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    relation: RelationIndex,
    tested: RelationIndex,
) -> Option<(Keys, bool)> {
    let [Predicate::Truth(Expr::Call {
        function: query::Function::ArrayMember,
        operands,
        ..
    })] = conditions
    else {
        return None;
    };
    let [Expr::Subquery { index, .. }, subject] = operands.as_ref() else {
        return None;
    };
    let [(id, ScalarProbe::Rows(probe))] = probes else {
        return None;
    };
    if id != index
        || !probe.children.is_empty()
        || probe.limit.count.is_some()
        || probe.limit.offset != 0
        || !probe.order.is_empty()
        || probe.distinct
        || !matches!(probe.input, LogicalPlan::Scan { lock: None, .. })
    {
        return None;
    }
    let (target, minimum) = match &probe.target.expression {
        Expr::Aggregate(agg)
            if relation == tested
                && agg.function?.oid == sql_types::postgres::builtins::procedure::MIN_INT4
                && agg.filter.is_none()
                && agg.order.is_empty()
                && probe.predicates.len() == 1 =>
        {
            let [e] = agg.arguments.as_slice() else {
                return None;
            };
            (e, true)
        }
        e => (e, false),
    };
    Some((
        Keys::new(subject, target, &probe.predicates, relation, tested)?,
        minimum,
    ))
}

/// Restrict the nullable input of a left join by a right-only EXISTS.
/// Preserve the join equality as ON, including its residual recheck.
/// A parameter gate applies before opening the membership scan and is
/// rebound for each execution of a prepared statement.
fn existence(
    conditions: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    relation: RelationIndex,
) -> Option<(usize, usize)> {
    let [(id, ScalarProbe::Rows(probe))] = probes else {
        return None;
    };
    if probe.kind != query::SubqueryKind::Set
        || !probe.children.is_empty()
        || probe.limit.count.is_some()
        || probe.limit.offset != 0
        || !probe.order.is_empty()
        || probe.distinct
        || !matches!(&probe.input,LogicalPlan::Scan {table, lock:None,..} if table.sampling.is_none())
        || !matches!(
            probe.target.expression,
            Expr::SignedInteger { .. }
                | Expr::UnsignedInteger { .. }
                | Expr::Boolean(_)
                | Expr::Column(_)
                | Expr::Null
        )
        || conditions.len() != 2
    {
        return None;
    }
    let index = conditions.iter().position(|p| {
        matches!(p, Predicate::Exists {query:Expr::Subquery{index,..},negated:false}
        | Predicate::Truth(Expr::Subquery{index,..}) if index==id)
    })?;
    access::hash_equality(&conditions[1 - index], relation)?;
    let mut key = None;
    for (i, p) in probe.predicates.iter().enumerate() {
        match p {
            Predicate::Compare {
                left,
                right,
                operator,
                ..
            } if access::key_comparison(*operator) == Some(Comparison::Eq) => {
                let (outer, inner) = match (left, right) {
                    (
                        Expr::OuterColumn {
                            levels: 1,
                            value: ColumnRef::Column(v),
                        },
                        Expr::Column(ColumnRef::Column(w)),
                    )
                    | (
                        Expr::Column(ColumnRef::Column(w)),
                        Expr::OuterColumn {
                            levels: 1,
                            value: ColumnRef::Column(v),
                        },
                    ) => (v, w),
                    _ => return None,
                };
                if key.is_some()
                    || outer.relation != relation
                    || inner.relation.0 != 0
                    || !outer.column_type.sql_type.is_signed_integer()
                    || !inner.column_type.sql_type.is_signed_integer()
                {
                    return None;
                }
                key = Some(i);
            }
            Predicate::Truth(Expr::Parameter(_) | Expr::Boolean(_) | Expr::Null) => (),
            _ => return None,
        }
    }
    Some((index, key?))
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
    if let Some((index, key)) = existence(conditions, probes, relation) {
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
            outer = Node::draft(OperatorKind::Filter {
                input: Box::new(outer),
                predicates: physical_expr::ExpressionGroup::predicates(gates),
            });
        }
        let (predicates, test) = bindings.subquery(
            &inner.slots,
            &[equality],
            &SubqueryTest::Exists { negated: false },
        )?;
        parameters.extend(bindings.parameter_types());
        input.source = Inner::Query(Box::new(PhysicalPlan {
            root: Node::draft(OperatorKind::SubqueryFilter {
                outer: Box::new(outer),
                inner: inner.source,
                predicates: physical_expr::ExpressionGroup::predicates(predicates),
                test,
            }),
            output: RowLayout::new(columns),
        }));
        conditions.remove(index);
        return Ok((input, true));
    }
    let Some((keys, minimum)) = on_keys(conditions, probes, relation, relation) else {
        return Ok((input, false));
    };
    let Some((_, ScalarProbe::Rows(probe))) = probes.pop() else {
        return Err(Unsupported.into());
    };
    let inner = super::input(probe.input, &[], &[], &[], catalog, parameters)?;
    let mut columns = Vec::new();
    input.append_columns(&mut columns)?;
    let root = if minimum {
        minimum_join(
            outer_node(input.source),
            &input.slots,
            inner,
            keys,
            probe.target,
            probe.predicates,
            relation,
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

pub(super) struct Split {
    subject: u64,
    correlated: u64,
    group: [u64; 2],
    build_left: bool,
}

/// An inner join may test a column of A against C correlated only to B.
/// Join A to distinct (correlation, selected) tuples first. The second
/// equality restores B; each (A,B) pair then has at most one match.
pub(super) fn split<C: PlanCatalog>(
    left: &query::RelationRef<'_>,
    right: &query::RelationRef<'_>,
    conditions: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    filters: &[Predicate],
    catalog: &C,
) -> Result<Option<Split>, C::Error> {
    let Some((keys, false)) = on_keys(conditions, probes, RelationIndex(1), RelationIndex(0))
    else {
        return Ok(None);
    };
    let [(correlated, x), (subject, y)] = keys.0.as_slice() else {
        return Ok(None);
    };
    let ScalarProbe::Rows(probe) = &probes[0].1 else {
        return Ok(None);
    };
    let LogicalPlan::Scan { table, .. } = &probe.input else {
        return Ok(None);
    };
    let rows = catalog.estimated_rows(table)?.unwrap_or(1000.).max(1.);
    let estimate = |n: Option<f32>| n.unwrap_or(200.).clamp(1., rows);
    let distinct = estimate(catalog.estimated_groups(table, *y)?);
    let pairs = match catalog.estimated_groups(table, *x)? {
        Some(n) => (n * distinct).min(rows),
        None => 200f32.min(rows),
    };
    let selectivity = if filters.iter().any(|p| access::prefix_filter(p, 1)) {
        1. / 3.
    } else {
        1.
    };
    let matched = catalog.estimated_rows(left)?.unwrap_or(1000.) * selectivity * pairs / distinct;
    let build_left = matched < catalog.estimated_rows(right)?.unwrap_or(1000.);
    Ok(Some(Split {
        subject: *subject,
        correlated: *correlated,
        group: [*x, *y],
        build_left,
    }))
}

impl Split {
    pub(super) fn join<T, I>(
        &self,
        left: Node<T, I>,
        a: &[u64],
        right: Inner<T, I>,
        b: &[u64],
        keys: Input<T, I>,
    ) -> Result<Node<T, I>, Unsupported> {
        let first = hash(
            left,
            distinct(keys, self.group.into_iter())?,
            vec![(slot(a, self.subject)?, InputSlot(1))],
            (a.len(), 2),
            false,
        )?;
        let width = a.len() + 2;
        let joined = hash(
            first,
            right,
            vec![(InputSlot(a.len()), slot(b, self.correlated)?)],
            (width, b.len()),
            self.build_left,
        )?;
        let items = (0..a.len())
            .chain(width..width + b.len())
            .map(|i| physical_plan::ProjectionItem::Forward(InputSlot(i)))
            .collect();
        Ok(Node::draft(OperatorKind::Projection {
            input: Box::new(joined),
            expressions: Projection::from_items(items, 0),
        }))
    }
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
    catalog: &C,
) -> Result<Node<C::Table, C::Index>, C::Error> {
    use super::{builder, PhysicalExprBuilder, ProjectionSpec};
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
    let index = if catalog.index_scans_enabled() {
        catalog.positive_key_index(&table, field.0)?
    } else {
        None
    };
    let result = if let Some(index) = index {
        let scan = Node::draft(OperatorKind::Scan {
            table,
            access: ScanAccess::Secondary {
                index,
                key: IndexSearch::SignedRange {
                    lower: i32::MIN.into(),
                    upper: i32::MAX.into(),
                },
            },
        });
        let matched = Node::draft(OperatorKind::Filter {
            input: Box::new(scan),
            predicates: physical_expr::ExpressionGroup::predicates(vec![eq(foreign, group)?]),
        });
        let project = Node::draft(OperatorKind::Projection {
            input: Box::new(matched),
            expressions: Projection::from_items(vec![ProjectionItem::Forward(field)], 0),
        });
        Node::draft(OperatorKind::ScalarSubquery {
            replaces_minmax: true,
            input: Box::new(Node::draft(OperatorKind::Limit {
                input: Box::new(project),
                count: 1,
                offset: 0,
            })),
            result_type: ty.clone(),
        })
    } else {
        let mut scope = vec![Vec::new(); relation.0];
        scope.push(slots.to_vec());
        let mut spec = ProjectionSpec {
            projection: vec![target],
            filter: predicates,
            ..Default::default()
        };
        spec.resolve_aggregates(catalog)?;
        let bindings = PhysicalExprBuilder::correlated(&[&scope], std::slice::from_ref(&inner.slots));
        let scan = Node::draft(OperatorKind::BindOuter {
            input: Box::new(outer_node(Inner::Table(table))),
        });
        builder::project_query(spec, bindings, scan, Default::default())?
            .plan
            .root
    };
    let root = Node::draft(OperatorKind::Filter {
        input: Box::new(result),
        predicates: physical_expr::ExpressionGroup::predicates(vec![eq(InputSlot(0), subject)?]),
    });
    let output = RowLayout::new(vec![sql_types::ColumnDesc::new(ty, true)]);
    let reuse = if catalog.memoize_enabled() {
        InnerReuse::MemoizePair {
            slots: [subject, group],
        }
    } else {
        InnerReuse::Scan
    };
    let join = Node::draft(OperatorKind::Join {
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
    });
    // A scalar aggregate returns at most one match. Drop its result
    // column before this input participates in outer null extension.
    Ok(Node::draft(OperatorKind::Projection {
        input: Box::new(join),
        expressions: Projection::Prefix(slots.len()),
    }))
}

/// With a loop semi join the inner side needs just the comparison key.
/// Evaluate local NULL restrictions before projecting and buffering it.
pub(super) struct FilteredKey {
    column: InputSlot,
    tests: Vec<std::sync::Arc<PhysicalExpr>>,
    equality: std::sync::Arc<PhysicalExpr>,
}

impl FilteredKey {
    // If grouping removes enough repeated candidates, pay the one-time
    // hash build instead of repeatedly comparing the same inner keys.
    pub(super) fn prefer_groups<C: PlanCatalog>(
        catalog: &C,
        inner: &LogicalPlan<'_>,
        test: &SubqueryTest,
    ) -> Result<bool, C::Error> {
        let (
            LogicalPlan::Scan { table, .. },
            SubqueryTest::Quantified {
                right: Expr::Column(ColumnRef::Column(key)),
                any: true,
                ..
            },
        ) = (inner, test)
        else {
            return Ok(false);
        };
        let Some(id) = key.catalog_id() else {
            return Ok(false);
        };
        if !catalog.hash_aggregation_enabled() {
            return Ok(false);
        }
        Ok(
            matches!((catalog.estimated_groups(table,id.0)?,catalog.estimated_rows(table)?),
            (Some(groups),Some(rows)) if groups*2.0<=rows),
        )
    }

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
        let filtered = Node::draft(OperatorKind::Filter {
            input: Box::new(outer_node(source)),
            predicates: physical_expr::ExpressionGroup::predicates(self.tests),
        });
        let root = if group {
            Node::draft(OperatorKind::Aggregate {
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
            })
        } else {
            Node::draft(OperatorKind::Projection {
                input: Box::new(filtered),
                expressions: Projection::from_items(vec![physical_plan::ProjectionItem::Forward(self.column)], 0),
            })
        };
        let join = Node::draft(OperatorKind::Join {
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
        });
        Ok(if group {
            Node::draft(OperatorKind::Projection {
                input: Box::new(join),
                expressions: Projection::Prefix(width),
            })
        } else {
            join
        })
    }
}
