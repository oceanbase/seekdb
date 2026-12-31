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

//! Find the lowest input that can evaluate a correlated integer equality.
//! Keep computations that read the enclosing row inside the nullable side.
use physical_plan::OperatorKind;
use super::super::LogicalPlan;
use super::*;

fn left<T, I>(c: &JoinCondition<T, I>) -> bool {
    c.lateral
        && c.left_nulls.is_none()
        && c.parent_width == 0
        && c.on_probes.is_empty()
        && matches!(c.output, JoinOutput::PreserveLeft { .. })
        && c.reuse == InnerReuse::Scan
}

pub(super) fn unconditional<T, I>(c: &JoinCondition<T, I>) -> bool {
    c.predicates.iter().all(|p| {
        let e = match p.kind() {
            Kind::Truth(e) => e.as_ref(),
            _ => p,
        };
        matches!(e.kind(),Kind::Constant(v) if matches!(v.truth(),Ok(values::Truth::True)))
    })
}

/// ON sees [ancestors, probe, build]. The build scan sees just its own
/// columns, with the enclosing tuple available separately as OuterInput.
pub(in super::super) fn parameterized_hash<T, I>(
    condition: &JoinCondition<T, I>,
    width: usize,
) -> Option<JoinMethod> {
    if condition.parent_width == 0
        || condition.lateral
        || condition.output != JoinOutput::Matches
        || condition.left_nulls.is_some()
        || !condition.on_probes.is_empty()
        || condition.reuse != InnerReuse::Scan
    {
        return None;
    }
    let [test] = condition.predicates.as_slice() else {
        return None;
    };
    let (query::Comparison::Eq, left, right) = product::operands(test)? else {
        return None;
    };
    let (probe, build) = if left.input_slot().is_some() {
        (left, right)
    } else {
        (right, left)
    };
    let prefix = condition.parent_width;
    let outer = probe.input_slot()?.0.checked_sub(prefix)?;
    if outer >= width {
        return None;
    }
    fn bind(
        expression: &PhysicalExpr,
        probe: std::ops::Range<usize>,
        parent: &mut bool,
        local: &mut bool,
    ) -> Result<Arc<PhysicalExpr>, ()> {
        let result_type = expression.result_type();
        if !matches!(result_type.builtin(), Some(sql_types::Oid::INT2 | sql_types::Oid::INT4 | sql_types::Oid::INT8)) {
            return Err(());
        }
        let kind = match expression.kind() {
            Kind::Input(slot) if slot.0 < probe.start => {
                *parent = true;
                Kind::OuterInput(*slot)
            }
            Kind::Input(slot) if slot.0 >= probe.end => {
                *local = true;
                Kind::Input(InputSlot(slot.0 - probe.end))
            }
            Kind::Constant(_) | Kind::Call { volatility: Volatility::Immutable, .. } => {
                expression.try_map_children(|child| bind(&child, probe.clone(), parent, local))?
            }
            _ => return Err(()),
        };
        PhysicalExpr::try_new(kind, result_type.clone()).map_err(|_| ())
    }
    let (mut parent, mut local) = (false, false);
    let inner = bind(build, prefix..prefix + width, &mut parent, &mut local).ok()?;
    (parent && local).then_some(JoinMethod::ParameterizedHash { outer: InputSlot(outer), inner })
}

fn pair(test: &PhysicalExpr, width: usize) -> Option<Keys> {
    let (query::Comparison::Eq, a, b) = product::operands(test)? else {
        return None;
    };
    let (a, b) = (a.input_slot()?, b.input_slot()?);
    let (outer, inner) = if a.0 < width { (a, b) } else { (b, a) };
    (outer.0 < width && inner.0 >= width).then_some((outer, inner))
}

/// A filtered lateral scan that forwards only local columns is an
/// ordinary equijoin when the child projects the comparison key.
pub(in super::super) fn pull_key<T, I>(root: &mut Node<T, I>, width: usize) -> Option<()> {
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(plan),
        method,
        condition: c,
        ..
    }, .. } = root
    else {
        return None;
    };
    if !matches!(method, JoinMethod::NestedLoop { probe: None }) || !left(c) || !unconditional(c) {
        return None;
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    }, .. } = &mut plan.root
    else {
        return None;
    };
    let Node { kind: OperatorKind::Filter {
        input: bound,
        predicates,
    }, .. } = input.as_mut()
    else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input: scan }, .. } = bound.as_mut() else {
        return None;
    };
    let [test] = predicates.as_slice() else {
        return None;
    };
    if !matches!(**scan, Node { kind: OperatorKind::Scan { .. }, .. }) {
        return None;
    }
    let (outer, key) = pair(test, width)?;
    let index = items
        .iter()
        .position(|item| matches!(item,Item::Forward(s) if *s==key))?;
    let local = items
        .iter()
        .map(|item| match item {
            Item::Forward(s) => Some(Item::Forward(InputSlot(s.0.checked_sub(width)?))),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let check = remap(test, &|i| {
        if i < width {
            Some(i)
        } else {
            Some(width + index)
        }
    })?;
    *input = std::mem::replace(scan, Box::new(Node::draft(OperatorKind::OneRow)));
    *items = local;
    c.predicates = physical_expr::ExpressionGroup::predicates(vec![check]);
    c.lateral = false;
    *method = JoinMethod::HashPairs {
        keys: vec![(outer, InputSlot(index))],
        widths: (width, items.len()),
        build_left: false,
    };
    Some(())
}

/// Record which output positions of a plain cross product are provided
/// by its first scan. Physical projection ordinals include system fields.
pub(in super::super) fn driver_keys(right: &LogicalPlan<'_>) -> Option<Vec<bool>> {
    let LogicalPlan::Inline {
        input,
        lateral: true,
        ..
    } = right
    else {
        return None;
    };
    let LogicalPlan::Project { input, columns, .. } = input.as_ref() else {
        return None;
    };
    let LogicalPlan::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        conditions,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    let LogicalPlan::Scan {
        relation,
        lock: None,
        ..
    } = left.as_ref()
    else {
        return None;
    };
    if !conditions.is_empty() || !matches!(**right, LogicalPlan::Scan { lock: None, .. }) {
        return None;
    }
    Some(columns.iter().map(|p|matches!(&p.expression,query::Expr::Column(query::ColumnRef::Column(v)) if v.relation==*relation)).collect())
}

pub(in super::super) fn driver_filter<T, I>(
    root: &mut Node<T, I>,
    width: usize,
    keys: &[bool],
) -> Option<()> {
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(plan),
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
        ..
    }, .. } = root
    else {
        return None;
    };
    if !left(c) {
        return None;
    }
    let (_, key) = equality(c, width)?;
    if !*keys.get(key.0)? {
        return None;
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    }, .. } = &mut plan.root
    else {
        return None;
    };
    let Item::Forward(local) = items.get(key.0)? else {
        return None;
    };
    if local.0<width || !items.iter().all(|item|match item{
        Item::Constant(..)|Item::Forward(_)=>true,
        Item::Compute{expr,..}=>matches!(expr.kind(),Kind::MinMax{inputs,..} if inputs.iter().all(|e| e.input_slot().is_some() && e.result_type().is_signed_integer())),
    }){return None}
    let Node { kind: OperatorKind::BindOuter { input: joined }, .. } = input.as_mut() else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        outer,
        condition,
        method: JoinMethod::NestedLoop { probe: None },
        inner: Inner::Table(_),
    }, .. } = joined.as_mut()
    else {
        return None;
    };
    if !matches!(**outer, Node { kind: OperatorKind::Scan { .. }, .. })
        || condition.lateral
        || !condition.predicates.is_empty()
        || !condition.on_probes.is_empty()
        || condition.output != JoinOutput::Matches
        || condition.left_nulls.is_some()
    {
        return None;
    }
    let test = remap(&c.predicates[0], &|i| {
        Some(if i < width { i } else { local.0 })
    })?;
    let scan = std::mem::replace(outer, Box::new(Node::draft(OperatorKind::OneRow)));
    **outer = Node::draft(OperatorKind::Filter {
        input: Box::new(Node::draft(OperatorKind::BindOuter { input: scan })),
        predicates: physical_expr::ExpressionGroup::predicates(vec![test]),
    });
    condition.parent_width = 0;
    *input = std::mem::replace(joined, Box::new(Node::draft(OperatorKind::OneRow)));
    c.predicates = Default::default();
    Some(())
}

/// Split parent-to-build and probe-to-build equalities. Project away the
/// bound prefix so that the existing local hash key and row width survive.
pub(in super::super) fn build_filter<T, I>(
    root: &mut Node<T, I>,
    width: usize,
    columns: Vec<sql_types::ColumnDesc>,
) -> Option<()> {
    let Node { kind: OperatorKind::Join {
        inner,
        method: JoinMethod::Hash { outer, inner: key },
        condition: c,
        ..
    }, .. } = root
    else {
        return None;
    };
    let parent = c.parent_width;
    if parent == 0
        || !c.on_probes.is_empty()
        || c.left_nulls.is_some()
        || c.lateral
        || !matches!(inner, Inner::Table(_))
        || c.predicates.len() != 2
        || !matches!(c.output, JoinOutput::PreserveLeft { .. })
    {
        return None;
    }
    let start = parent + width;
    let keys = c
        .predicates
        .iter()
        .map(|test| pair(test, start))
        .collect::<Option<Vec<_>>>()?;
    let at = keys.iter().position(|(a, _)| a.0 < parent)?;
    let (probe, build) = keys[1 - at];
    if probe.0 < parent
        || outer.as_slice() != [InputSlot(probe.0 - parent)]
        || key.0 != build.0 - start
    {
        return None;
    }
    let test = remap(&c.predicates[at], &|i| {
        Some(if i < parent { i } else { i - width })
    })?;
    let Inner::Table(table) = std::mem::replace(
        inner,
        Inner::Query(Box::new(PhysicalPlan {
            root: Node::draft(OperatorKind::OneRow),
            output: RowLayout::new(columns),
        })),
    ) else {
        unreachable!()
    };
    let Inner::Query(plan) = inner else {
        unreachable!()
    };
    let scan = super::super::outer_node(Inner::Table(table));
    plan.root = Node::draft(OperatorKind::Projection {
        input: Box::new(Node::draft(OperatorKind::Filter {
            input: Box::new(Node::draft(OperatorKind::BindOuter {
                input: Box::new(scan),
            })),
            predicates: physical_expr::ExpressionGroup::predicates(vec![test]),
        })),
        expressions: Projection::from_items(
            (parent..parent + plan.output.len())
                .map(|i| Item::Forward(InputSlot(i)))
                .collect(),
            0,
        ),
    });
    let mut remaining = std::mem::take(&mut c.predicates).into_expressions();
    remaining.remove(at);
    c.predicates = physical_expr::ExpressionGroup::predicates(remaining);
    Some(())
}

/// Replace a rejected lateral input with a zero-row result before the
/// nested loop starts. Its declared output still determines null padding.
pub(in super::super) fn empty<T, I>(root: &mut Node<T, I>,
    observe: impl FnOnce(&std::sync::Arc<physical_expr::PhysicalExpr>, &Node<T, I>, &physical_plan::Projection),
) -> Option<()> {
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(plan),
        method: JoinMethod::NestedLoop { probe: None },
        condition: c,
        ..
    }, .. } = root
    else {
        return None;
    };
    if !left(c) || !unconditional(c) {
        return None;
    }
    let Node { kind: OperatorKind::Projection { input, expressions }, .. } = &plan.root else {
        return None;
    };
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = input.as_ref() else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_ref() else {
        return None;
    };
    let [test] = predicates.as_slice() else {
        return None;
    };
    let value = match test.kind() {
        Kind::Truth(v) => v.as_ref(),
        _ => test,
    };
    if !matches!(value.kind(),Kind::Constant(v) if matches!(v.truth(),Ok(values::Truth::False))) {
        return None;
    }
    // A base restriction also proves the ON condition unsatisfiable.
    // A join input retains its own independent gate.
    c.predicates = match input.as_ref() {
        Node { kind: OperatorKind::Scan { .. }, .. } | Node { kind: OperatorKind::OneRow, .. } => predicates.clone(),
        Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Table(_),
            condition,
            ..
        }, .. } if matches!(**outer, Node { kind: OperatorKind::Scan { .. }, .. })
            && condition.predicates.is_empty()
            && condition.on_probes.is_empty() =>
        {
            Default::default()
        }
        _ => return None,
    };
    observe(test, input, expressions);
    c.lateral = false;
    plan.root = Node::draft(OperatorKind::Filter {
        input: Box::new(Node::draft(OperatorKind::OneRow)),
        predicates: predicates.clone(),
    });
    Some(())
}

/// Retain the physical widths of both local inputs before binding the
/// parameterized projection. Hidden columns count toward these offsets.
pub(in super::super) fn partition_widths<C: super::super::PlanCatalog>(
    right: &LogicalPlan<'_>,
    catalog: &C,
) -> Option<(usize, usize)> {
    let LogicalPlan::Inline {
        input,
        lateral: true,
        ..
    } = right
    else {
        return None;
    };
    let LogicalPlan::Project { input, columns, .. } = &**input else {
        return None;
    };
    let LogicalPlan::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = &**input
    else {
        return None;
    };
    if !on_probes.is_empty()
        || conditions.len() != 1
        || columns
            .iter()
            .any(|p| p.expression.is_volatile() || p.expression.contains_set_returning_call())
    {
        return None;
    }
    let (
        LogicalPlan::Scan {
            table: l,
            lock: None,
            ..
        },
        LogicalPlan::Scan {
            table: r,
            lock: None,
            ..
        },
    ) = (&**left, &**right)
    else {
        return None;
    };
    Some((catalog.scan_width(l)?, catalog.scan_width(r)?))
}

/// A strict equality against a forwarded partition column can run at
/// each leaf. Build the local hash from the restricted rows and leave
/// the lateral result expressions below the enclosing LEFT JOIN.
pub(in super::super) fn partition_filter<C: super::super::PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    width: usize,
    widths: (usize, usize),
) -> Result<(), C::Error> {
    use physical_plan::{PrimaryKeySelection, PrimaryScan, ScanAccess};
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(q),
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
        ..
    }, .. } = root
    else {
        return Ok(());
    };
    if !left(c) {
        return Ok(());
    }
    let Some((_, key)) = equality(c, width) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    }, .. } = &mut q.root
    else {
        return Ok(());
    };
    let Some(Item::Forward(field)) = items.get(key.0) else {
        return Ok(());
    };
    let Some(i) = field.0.checked_sub(width).filter(|i| *i < widths.0) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_mut() else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(r),
        method,
        condition,
        ..
    }, .. } = input.as_mut()
    else {
        return Ok(());
    };
    if !matches!(condition.output, JoinOutput::Matches)
        || condition.lateral
        || condition.left_nulls.is_some()
        || !condition.on_probes.is_empty()
        || condition.predicates.len() != 1
    {
        return Ok(());
    }
    let keys = match method {
        JoinMethod::Hash { outer, inner } if outer.len() == 1 => vec![(outer[0], *inner)],
        JoinMethod::HashPairs { keys, .. } if keys.len() == 1 => keys.clone(),
        _ => return Ok(()),
    };
    let Some(table) = shape::full_scan(outer) else {
        return Ok(());
    };
    let Some(test) = remap(&c.predicates[0], &|slot| {
        Some(if slot < width { slot } else { width + i })
    }) else {
        return Ok(());
    };
    let leaves = catalog.probe_partitions(table, r)?;
    if leaves.len() < 2 {
        return Ok(());
    }
    let children = leaves
        .into_iter()
        .map(|(leaf, _, _)| {
            let scan = Node::draft(OperatorKind::Scan {
                table: leaf,
                access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
            });
            let bound = Node::draft(OperatorKind::BindOuter {
                input: Box::new(scan),
            });
            let filtered = Node::draft(OperatorKind::Filter {
                input: Box::new(bound),
                predicates: physical_expr::ExpressionGroup::predicates(vec![test.clone()]),
            });
            let items = (width..width + widths.0)
                .map(|i| Item::Forward(InputSlot(i)))
                .collect();
            Node::draft(OperatorKind::Projection {
                input: Box::new(filtered),
                expressions: Projection::from_items(items, 0),
            })
        })
        .collect();
    **outer = Node::draft(OperatorKind::Append { children });
    *method = JoinMethod::HashPairs {
        keys,
        build_left: true,
        widths,
    };
    c.predicates = Default::default();
    Ok(())
}
