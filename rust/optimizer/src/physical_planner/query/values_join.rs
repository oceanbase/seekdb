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

//! Use a small independent VALUES relation as the driving side of an
//! index join. Deduplicate complete membership keys, never base rows.
use physical_plan::OperatorKind;
use super::{Input, PlanCatalog, Unsupported};
use physical_plan::{
    AggregateExpr, IndexNestedLoopJoin, IndexProbe, Inner, InnerReuse, JoinCondition, JoinOutput,
    Operator as Node, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem, ScanAccess,
    SortKey, SubqueryTest,
};
use query::{ColumnRef, Expr};
use physical_expr::{InputSlot, PhysicalExpr, PhysicalExprKind as Kind};
use std::sync::Arc;

pub(super) struct Estimate {
    rows: f32,
    groups: f32,
}

pub(super) fn estimate<C: PlanCatalog>(
    catalog: &C,
    outer: &crate::LogicalPlan<'_>,
    mut child: &crate::LogicalPlan<'_>,
    test: &crate::SubqueryTest,
) -> Result<Option<Estimate>, C::Error> {
    use crate::LogicalPlan;
    while let LogicalPlan::Inline { input, .. }
    | LogicalPlan::Project { input, .. }
    | LogicalPlan::Order { input, .. }
    | LogicalPlan::Limit { input, .. } = child
    {
        child = input;
    }
    if !matches!(
        child,
        LogicalPlan::Values { .. } | LogicalPlan::Set { values: true, .. }
    ) {
        return Ok(None);
    }
    let crate::LogicalPlan::Scan {
        table, lock: None, ..
    } = outer
    else {
        return Ok(None);
    };
    let crate::SubqueryTest::Quantified {
        left,
        operator,
        any: true,
        ..
    } = test
    else {
        return Ok(None);
    };
    if !catalog.index_scans_enabled()
        || !catalog.join_methods().nested_loop
        || super::access::key_comparison(*operator) != Some(query::Comparison::Eq)
    {
        return Ok(None);
    }
    let key = match left {
        Expr::Row(fields) => fields.first(),
        e => Some(e),
    };
    let Some(Expr::Column(ColumnRef::Column(v))) = key else {
        return Ok(None);
    };
    let Some(id) = v.catalog_id() else {
        return Ok(None);
    };
    let Some(rows) = catalog.estimated_rows(table)? else {
        return Ok(None);
    };
    let Some(groups) = catalog.estimated_groups(table, id.0)? else {
        return Ok(None);
    };
    Ok(Some(Estimate { rows, groups }))
}

fn cardinality<T, I>(root: &Node<T, I>) -> Option<usize> {
    match root {
        Node { kind: OperatorKind::Values { rows }, .. } => Some(rows.len()),
        Node { kind: OperatorKind::ValueRows { children }, .. } => Some(children.len()),
        Node { kind: OperatorKind::Projection { input, .. }, .. } | Node { kind: OperatorKind::Sort { input, .. }, .. } => cardinality(input),
        Node { kind: OperatorKind::Limit {
            input,
            count,
            offset,
        }, .. } => Some(
            cardinality(input)?
                .saturating_sub(*offset as usize)
                .min(*count as usize),
        ),
        _ => None,
    }
}

// Keep the catalog comparisons, including the residual columns of a
// row IN. The VALUES fields now precede the heap fields in the join.
fn rebind(expr: &PhysicalExpr, width: usize, keys: usize) -> Option<Arc<PhysicalExpr>> {
    let Kind::Call {
        function,
        arguments,
        volatility,
    } = expr.kind()
    else {
        return None;
    };
    let [lhs, rhs] = arguments.as_ref() else {
        return None;
    };
    let l = lhs.input_slot()?.0;
    let r = rhs.input_slot()?.0.checked_sub(width)?;
    if l >= width || r >= keys {
        return None;
    }
    PhysicalExpr::try_new(
        Kind::Call {
            function: function.clone(),
            volatility: *volatility,
            arguments: Box::new([
                PhysicalExpr::input(InputSlot(keys + l), lhs.result_type().clone()),
                PhysicalExpr::input(InputSlot(r), rhs.result_type().clone()),
            ]),
        },
        expr.result_type().clone(),
    )
    .ok()
}

pub(super) struct Path<I> {
    index: I,
    reuse: InnerReuse,
    checks: Vec<Arc<PhysicalExpr>>,
    sorted: bool,
    already_sorted: bool,
    width: usize,
}

impl Estimate {
    fn selective(&self, n: usize, random_page_cost: f64) -> bool {
        let probes = n as f32 * (1. + self.rows / self.groups.max(1.));
        n > 0 && f64::from(probes) * random_page_cost < f64::from(self.rows)
    }

    pub(super) fn choose<C: PlanCatalog>(
        self,
        catalog: &C,
        outer: &Node<C::Table, C::Index>,
        inner: &Input<C::Table, C::Index>,
        test: &SubqueryTest,
        width: usize,
    ) -> Result<Option<Path<C::Index>>, C::Error> {
        let Some(table) = super::shape::full_scan(outer) else {
            return Ok(None);
        };
        let Inner::Query(plan) = &inner.source else {
            return Ok(None);
        };
        let Some(n) = cardinality(&plan.root) else {
            return Ok(None);
        };
        // Charge an index descent and random heap visits per distinct
        // driving key. Use the pre-distinct row count as an upper bound.
        if !self.selective(n, catalog.random_page_cost()) {
            return Ok(None);
        }
        let SubqueryTest::Quantified {
            comparison,
            membership,
            pair,
            any: true,
            ..
        } = test
        else {
            return Ok(None);
        };
        let keys = plan.output.len();
        let slot = match (keys, membership, pair) {
            (1, Some((l, InputSlot(0))), _) => *l,
            (2, _, Some([(l, InputSlot(0)), (_, InputSlot(1))])) => *l,
            _ => return Ok(None),
        };
        let Some(index) = catalog.positive_key_index(table, slot.0)? else {
            return Ok(None);
        };
        let fields = match comparison.kind() {
            Kind::And(parts) => parts.as_slice(),
            _ => std::slice::from_ref(comparison),
        };
        let Some(checks) = fields
            .iter()
            .map(|p| rebind(p, width, keys))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let already_sorted = matches!(&plan.root,Node { kind: OperatorKind::Sort { keys: order,.. }, .. } if order.len()==keys
            && order.iter().enumerate().all(|(i,k)| k.slot.0==i && !k.descending && !k.nulls_first));
        let sorted = already_sorted
            || !catalog.hash_aggregation_enabled()
            || (n > 1 && catalog.sort_enabled());
        Ok(Some(Path {
            index,
            reuse: InnerReuse::Scan,
            checks,
            sorted,
            already_sorted,
            width,
        }))
    }
}

/// A positive WHERE membership test can visit each distinct non-null
/// integer key once. Keep the subquery as an InitPlan so its value and
/// any parameters belong to the current execution, never to a cached plan.
pub(super) fn array<'a, C: PlanCatalog>(
    catalog: &C,
    outer: &Node<C::Table, C::Index>,
    columns: &[u64],
    filters: &'a [query::Predicate],
    probes: &[(usize, crate::ScalarProbe<'_>)],
) -> Result<Option<(Path<C::Index>, Arc<PhysicalExpr>, &'a Expr)>, C::Error> {
    use sql_types::{Oid, postgres::routines::SessionFunction};
    let Node { kind: OperatorKind::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    }, .. } = outer else { return Ok(None) };
    let [query::Predicate::Truth(Expr::Call { function: query::Function::ArrayMember, operands, .. })] =
        filters else { return Ok(None) };
    let [array, key @ Expr::Column(ColumnRef::Column(column))] = operands.as_ref()
        else { return Ok(None) };
    let [(id, probe)] = probes else { return Ok(None) };
    let independent = match probe {
        crate::ScalarProbe::Rows(row) => row.independent,
        crate::ScalarProbe::Query { independent, .. } => *independent,
        _ => false,
    };
    let source = match array {
        Expr::Call { function: query::Function::Cast, operands, .. } if operands.len() == 1 => &operands[0],
        expr => expr,
    };
    let Some(array_type) = array.sql_type().and_then(|ty| ty.builtin()) else { return Ok(None) };
    let ty = &column.column_type.sql_type;
    if !independent || !matches!(source, Expr::Subquery { index, width: 1, .. } if index == id)
        || column.generated || column.relation.0 != 0
        || !matches!(ty.builtin(), Some(Oid::INT2 | Oid::INT4 | Oid::INT8))
        || array_type.array_element() != ty.builtin() {
        return Ok(None);
    }
    let Some(slot) = column.catalog_id().and_then(|id| columns.iter().position(|&c| c == id.0))
        else { return Ok(None) };
    let Some(index) = catalog.positive_key_index(table, slot)? else { return Ok(None) };
    let argument = super::PhysicalExprBuilder::new(&[]).with_scalar_ids(vec![*id]).expression(array)?;
    let target = PhysicalExpr::try_new(Kind::SessionCall {
        function: SessionFunction::Unnest(array_type),
        arguments: vec![argument],
        fields: Box::new([]),
    }, ty.clone()).map_err(super::PlanBuildError::from)?;
    let check = PhysicalExpr::try_new(Kind::NativeCompare(
        query::Comparison::Eq, None,
        PhysicalExpr::input(InputSlot(1 + slot), ty.clone()),
        PhysicalExpr::input(InputSlot(0), ty.clone()),
    ), Oid::BOOL.sql_type()).map_err(super::PlanBuildError::from)?;
    Ok(Some((Path {
        index,
        reuse: InnerReuse::CheckNonEmpty,
        checks: vec![check],
        sorted: true,
        already_sorted: false,
        width: columns.len(),
    }, target, key)))
}

impl<I> Path<I> {
    pub(super) fn apply_array<T>(
        self,
        outer: Node<T, I>,
        probes: Vec<physical_plan::ScalarProbe<T, I>>,
        target: Arc<PhysicalExpr>,
        spec: &mut super::ProjectionSpec<'_>,
        key: &Expr,
    ) -> Result<Node<T, I>, Unsupported> {
        let output = sql_types::RowLayout::new(vec![sql_types::ColumnDesc::new(target.result_type().clone(), true)]);
        let root = Node::draft(OperatorKind::ProjectSet {
            input: Box::new(Node::draft(OperatorKind::ScalarApply { outer: Box::new(Node::draft(OperatorKind::OneRow)), probes })),
            targets: vec![target],
        });
        self.apply(outer, Inner::Query(Box::new(physical_plan::PhysicalPlan { root, output })), spec, key)
    }

    pub(super) fn apply<T>(
        self,
        outer: Node<T, I>,
        inner: Inner<T, I>,
        spec: &mut crate::physical_planner::builder::ProjectionSpec<'_>,
        key: &Expr,
    ) -> Result<Node<T, I>, Unsupported> {
        let Node { kind: OperatorKind::Scan { table, .. }, .. } = outer else {
            return Err(Unsupported);
        };
        let Inner::Query(plan) = inner else {
            return Err(Unsupported);
        };
        let width = plan.output.len();
        let layout = Arc::new(plan.output);
        let keys = (0..width)
            .map(|i| SortKey {
                slot: InputSlot(i),
                descending: false,
                nulls_first: false,
                comparison: Default::default(),
            })
            .collect::<Vec<_>>();
        let mut input = plan.root;
        if self.sorted {
            if !self.already_sorted {
                input = Node::draft(OperatorKind::Sort {
                    input: Box::new(input),
                    keys: keys.clone(),
                    input_layout: layout.clone(),
                    presorted: 0,
                    window_order: false,
                });
            }
            input = Node::draft(OperatorKind::Distinct {
                input: Box::new(input),
                keys,
                input_layout: layout,
            });
            if let [order] = spec.order.as_slice() {
                let expr = match &order.expression {
                    Expr::OutputRef { index, .. } => {
                        spec.projection.get(index.0).map(|t| &t.expression)
                    }
                    e => Some(e),
                };
                if !order.descending
                    && !order.nulls_first
                    && expr == Some(key)
                    && spec.group_keys.is_empty()
                    && !spec.distinct
                {
                    spec.input_order = vec![0];
                }
            }
        } else {
            input = Node::draft(OperatorKind::Aggregate {
                hashed: true,
                input: Box::new(input),
                input_layout: layout,
                keys,
                sets: Vec::new(),
                expressions: (0..width)
                    .map(|i| AggregateExpr::GroupKey(InputSlot(i)))
                    .collect(),
            });
        }
        let join = Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
            outer: Box::new(input),
            inner: IndexProbe {
                table,
                index: self.index,
            },
            outer_slot: InputSlot(0),
            suffix: None,
            condition: JoinCondition {
                reuse: self.reuse,
                on_probes: Vec::new(),
                lateral: false,
                parent_width: 0,
                predicates: physical_expr::ExpressionGroup::predicates(self.checks),
                output: JoinOutput::Matches,
                left_nulls: None,
            },
        }));
        Ok(Node::draft(OperatorKind::Projection {
            input: Box::new(join),
            expressions: Projection::from_items(
                (width..width + self.width)
                    .map(|i| ProjectionItem::Forward(InputSlot(i)))
                    .collect(),
                0,
            ),
        }))
    }
}

/// A regular join must retain duplicate VALUES rows. Unlike a membership
/// probe, it also exposes the driving column to the parent projection.
pub(super) struct Direct {
    column: u64,
    cost: Estimate,
}

impl Direct {
    pub(super) fn candidate<C: PlanCatalog>(
        catalog: &C,
        node: &crate::LogicalPlan<'_>,
        filters: &[query::Predicate],
    ) -> Result<Option<Self>, C::Error> {
        use crate::LogicalPlan;
        let LogicalPlan::Join {
            lock: None,
            left,
            right,
            conditions,
            on_probes,
            ..
        } = node
        else {
            return Ok(None);
        };
        let LogicalPlan::Scan {
            table, lock: None, ..
        } = left.as_ref()
        else {
            return Ok(None);
        };
        let LogicalPlan::Inline {
            lateral: false,
            input,
            ..
        } = right.as_ref()
        else {
            return Ok(None);
        };
        let [query::Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(a)),
            right: Expr::Column(ColumnRef::Column(b)),
            operator,
            ..
        }] = filters
        else {
            return Ok(None);
        };
        if !matches!(
            input.as_ref(),
            LogicalPlan::Project { .. } | LogicalPlan::Values { .. }
        ) || !conditions.is_empty()
            || !on_probes.is_empty()
            || !catalog.index_scans_enabled()
            || !catalog.join_methods().nested_loop
            || super::access::key_comparison(*operator) != Some(query::Comparison::Eq)
        {
            return Ok(None);
        }
        let (base, value) = match (a.relation.0, b.relation.0) {
            (0, 1) => (a, b),
            (1, 0) => (b, a),
            _ => return Ok(None),
        };
        use sql_types::Oid;
        if base.column_type.sql_type.builtin() != Some(Oid::NAME)
            || !matches!(
                value.column_type.sql_type.builtin(),
                Some(Oid::TEXT | Oid::NAME)
            )
            || value.identity != query::ColumnIdentity::Output(query::OutputOrdinal(0))
        {
            return Ok(None);
        }
        let Some(query::CatalogColumnId(column)) = base.catalog_id() else {
            return Ok(None);
        };
        let Some(rows) = catalog.estimated_rows(table)? else {
            return Ok(None);
        };
        let Some(groups) = catalog.estimated_groups(table, column)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            column,
            cost: Estimate { rows, groups },
        }))
    }

    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
    ) -> Result<Node<C::Table, C::Index>, C::Error> {
        let [base, values] = slots else {
            return Ok(root);
        };
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(input),
            condition,
            ..
        }, .. } = &root
        else {
            return Ok(root);
        };
        let Some(table) = super::shape::full_scan(outer) else {
            return Ok(root);
        };
        let Node { kind: OperatorKind::Values { rows }, .. } = &input.root else {
            return Ok(root);
        };
        if values.len() != 1
            || input.output.len() != 1
            || condition.output != JoinOutput::Matches
            || condition.lateral
            || !condition.predicates.is_empty()
            || !condition.on_probes.is_empty()
            || !self.cost.selective(rows.len(), catalog.random_page_cost())
        {
            return Ok(root);
        }
        let Some(index) = catalog.covering_index(table, &[self.column], &[])? else {
            return Ok(root);
        };
        if index.positions != [0] {
            return Ok(root);
        }
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(input),
            condition,
            ..
        }, .. } = root
        else {
            return Err(Unsupported.into());
        };
        let Node { kind: OperatorKind::Scan { table, .. }, .. } = *outer else {
            return Err(Unsupported.into());
        };
        let join = Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
            outer: Box::new(input.root),
            inner: IndexProbe {
                table,
                index: index.storage,
            },
            outer_slot: InputSlot(0),
            suffix: None,
            condition,
        }));
        // Restore the original FROM order before the existing predicate
        // checks the indexed matches and the SELECT list reads either side.
        let items = (1..=base.len())
            .chain([0])
            .map(|i| ProjectionItem::Forward(InputSlot(i)))
            .collect();
        Ok(Node::draft(OperatorKind::Projection {
            input: Box::new(join),
            expressions: Projection::from_items(items, 0),
        }))
    }
}

/// Apply an immutable scan restriction before joining. When filtering
/// the right input, use it as the streaming probe side so the rejected
/// rows never enter a hash bucket. Restore FROM order for the caller.
pub(super) fn filter_probe<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    filters: &mut Vec<query::Predicate>,
) -> Result<(), crate::physical_planner::PlanBuildError> {
    use physical_plan::JoinMethod;
    let [left, right] = slots else { return Ok(()) };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(_),
        method: JoinMethod::Hash {
            outer: build_keys, ..
        },
        condition,
    }, .. } = root
    else {
        return Ok(());
    };
    if super::shape::full_scan(outer).is_none() || condition.output != JoinOutput::Matches
        || condition.left_nulls.is_some()
        || condition.lateral
        || !condition.on_probes.is_empty()
        || build_keys.len() != 1
        || condition.predicates.len() != 1
    {
        return Ok(());
    }
    let [filter] = filters.as_slice() else {
        return Ok(());
    };
    if !filter.is_immutable() {
        return Ok(());
    }
    let mut local = filter.clone();
    let query::Predicate::Truth(Expr::Call {
        function: query::Function::ArrayComparison { .. },
        operands,
        ..
    }) = &mut local
    else {
        return Ok(());
    };
    let [Expr::Column(ColumnRef::Column(v)), Expr::Literal(_)] = operands.as_mut() else {
        return Ok(());
    };
    let side = v.relation.0;
    if side > 1 {
        return Ok(());
    }
    v.relation.0 = 0;
    let predicate = super::PhysicalExprBuilder::join(vec![slots[side].as_slice()]).predicate(&local)?;
    if side == 0 {
        let scan = std::mem::replace(outer.as_mut(), Node::draft(OperatorKind::OneRow));
        **outer = Node::draft(OperatorKind::Filter {
            input: Box::new(scan),
            predicates: physical_expr::ExpressionGroup::predicates(vec![predicate]),
        });
        filters.clear();
        return Ok(());
    }
    let Some(equality) = rebind(&condition.predicates[0], left.len(), right.len()) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(table),
        method: JoinMethod::Hash { outer: keys, inner },
        mut condition,
    }, .. } = std::mem::replace(root, Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Scan { table: build, .. }, .. } = *outer else {
        unreachable!()
    };
    condition.predicates = physical_expr::ExpressionGroup::predicates(vec![equality]);
    let probe = Node::draft(OperatorKind::Filter {
        input: Box::new(super::outer_node(Inner::Table(table))),
        predicates: physical_expr::ExpressionGroup::predicates(vec![predicate]),
    });
    let join = Node::draft(OperatorKind::Join {
        outer: Box::new(probe),
        inner: Inner::Table(build),
        method: JoinMethod::Hash {
            outer: vec![inner],
            inner: keys[0],
        },
        condition,
    });
    let items = (right.len()..right.len() + left.len())
        .chain(0..right.len())
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    *root = Node::draft(OperatorKind::Projection {
        input: Box::new(join),
        expressions: Projection::from_items(items, 0),
    });
    filters.clear();
    Ok(())
}

pub(super) fn prefer_covering<C: PlanCatalog>(
    catalog: &C,
    probe: &crate::RowProbe<'_>,
) -> Result<bool, C::Error> {
    let crate::LogicalPlan::Scan { table, .. } = &probe.input else {
        return Ok(false);
    };
    if !matches!(
        probe.predicates.as_slice(),
        [query::Predicate::Truth(Expr::Call {
            function: query::Function::ArrayComparison { .. },
            ..
        })]
    ) {
        return Ok(true);
    }
    // A non-sargable expression must visit every index key. Compare
    // estimated heap pages with a descent and 90% full btree leaf pages.
    let Some(n) = catalog.estimated_rows(table)? else {
        return Ok(false);
    };
    let rows = f64::from(n);
    let heap = super::scan_cost::heap_pages(rows, catalog.estimated_payload(table)?);
    Ok(heap > super::scan_cost::index_pages_cost(rows, 8, catalog.random_page_cost()))
}

/// A projected array needs only the selected key. A correlated equality
/// can seek that key, while an expression on it can use a covering scan.
pub(super) fn cover_array<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    spec: &crate::physical_planner::builder::ProjectionSpec<'_>,
    bindings: &mut super::PhysicalExprBuilder<'_>,
    width: usize,
) -> Result<(), C::Error> {
    use physical_plan::{IndexSearch, TupleSearch};
    use query::{Comparison, Function, Predicate};
    if !catalog.index_scans_enabled() || spec.lock.is_some() || !spec.order.is_empty() {
        return Ok(());
    }
    let [target] = spec.projection.as_slice() else {
        return Ok(());
    };
    let Expr::Column(ColumnRef::Column(v)) = &target.expression else {
        return Ok(());
    };
    let Some(id) = v.catalog_id() else {
        return Ok(());
    };
    if !v.column_type.sql_type.is_signed_integer() {
        return Ok(());
    }
    let Node { kind: OperatorKind::BindOuter { input }, .. } = root else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Scan { table, access }, .. } = input.as_mut() else {
        return Ok(());
    };
    if !matches!(
        access,
        ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))
    ) {
        return Ok(());
    }
    let key = match spec.filter.as_slice() {
        [Predicate::Compare {
            left,
            operator,
            right: outer @ Expr::OuterColumn { .. },
            ..
        }] if left == &target.expression
            && super::access::key_comparison(*operator) == Some(Comparison::Eq)
            && outer.sql_type().is_some_and(|t| t.is_signed_integer()) =>
        {
            let Some(slot) = bindings
                .expression(outer)?
                .input_slot()
                .filter(|s| s.0 < width)
            else {
                return Ok(());
            };
            IndexSearch::Outer {
                slot,
                position: 0,
                covered: true,
            }
        }
        [Predicate::Truth(Expr::Call {
            function: Function::ArrayComparison { .. },
            operands,
            ..
        })] => {
            let [subject, Expr::Literal(_)] = operands.as_ref() else {
                return Ok(());
            };
            let mut expr = subject;
            while let Expr::Call {
                function: Function::Cast | Function::CatalogCast { .. },
                operands,
                ..
            } = expr
            {
                let [item] = operands.as_ref() else {
                    return Ok(());
                };
                expr = item;
            }
            if expr != &target.expression {
                return Ok(());
            }
            IndexSearch::Tuple(TupleSearch {
                heap: Some(physical_plan::HeapFetch::Member {
                    position: 0,
                    covered: true,
                }),
                bound: Vec::new(),
                comparison: Comparison::Eq,
                bitmap: false,
            })
        }
        _ => return Ok(()),
    };
    if let Some(path) = catalog
        .covering_index(table, &[id.0], &[id.0])?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    {
        *access = ScanAccess::Secondary {
            index: path.storage,
            key,
        };
    }
    Ok(())
}

/// A single constant on the preserved side of a RIGHT JOIN can drive
/// the scan. Apply the equality to the function output, then restore the
/// original left-to-right slots before exposing the row to the parent.
pub(super) fn preserve_constant<T, I>(
    root: Node<T, I>,
    columns: Vec<sql_types::ColumnDesc>,
) -> Node<T, I> {
    use physical_plan::{JoinMethod, PhysicalPlan};
    fn restriction<T, I>(node: &Node<T, I>, width: usize) -> Option<Arc<PhysicalExpr>> {
        let Node { kind: OperatorKind::Join { outer, inner: Inner::Query(rhs), condition, .. }, .. } = node else {
            return None;
        };
        if !matches!(outer.as_ref(), Node { kind: OperatorKind::FunctionScan { .. }, .. }) || condition.left_nulls != Some(width)
            || !matches!(condition.output, JoinOutput::Matches) || !condition.on_probes.is_empty()
            || condition.lateral || condition.parent_width != 0 {
            return None;
        }
        let Node { kind: OperatorKind::Projection { input, expressions: Projection::Expressions { items, .. } }, .. } = &rhs.root
            else { return None };
        let [ProjectionItem::Constant(value, _)] = items.as_slice() else { return None };
        if !matches!(**input, Node { kind: OperatorKind::OneRow, .. }) { return None; }
        let [test] = condition.predicates.as_slice() else { return None };
        match test.kind() {
            Kind::NativeCompare(query::Comparison::Eq, ..) => (),
            Kind::Call { function, .. } if function.comparison() == Some(query::Comparison::Eq) => (),
            _ => return None,
        }
        let mut seen = [false; 2];
        let kind = test.try_map_children(|child| {
            let i = child.input_slot().ok_or(())?.0;
            if i > width || !child.result_type().is_signed_integer() { return Err(()); }
            seen[usize::from(i == width)] = true;
            Ok(if i == width {
                PhysicalExpr::constant(value.clone(), child.result_type().clone())
            } else { child })
        }).ok()?;
        if !seen.into_iter().all(|b| b) { return None; }
        PhysicalExpr::try_new(kind, test.result_type().clone()).ok()
    }
    let width = columns.len();
    let Some(test) = restriction(&root, width) else { return root };
    let Node { kind: OperatorKind::Join { outer, inner: Inner::Query(rhs), mut condition, .. }, .. } = root else { unreachable!() };
    condition.left_nulls = None;
    condition.output = JoinOutput::PreserveLeft { null_width: width };
    condition.reuse = InnerReuse::Scan;
    condition.predicates = Default::default();
    let join = Node::draft(OperatorKind::Join {
        outer: Box::new(rhs.root),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: Node::draft(OperatorKind::Filter { input: outer, predicates: physical_expr::ExpressionGroup::predicates(vec![test])}),
            output: sql_types::RowLayout::new(columns),
        })),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    });
    let items = (1..=width).chain([0]).map(|i| ProjectionItem::Forward(InputSlot(i))).collect();
    Node::draft(OperatorKind::Projection {
        input: Box::new(join),
        expressions: Projection::from_items(items, 0),
    })
}
