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

//! A lateral projection may escape its join only if the projection
//! produces NULL for any null-extended input it crosses. Keep an outer-only
//! value inside a nullable child, where a miss must mask it.
use physical_plan::OperatorKind;
use super::{shape, Unsupported};
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
    Projection, ProjectionItem as Item,
};
use physical_expr::{InputSlot, PhysicalExpr, PhysicalExprKind as Kind};
use sql_types::{postgres::routines::Volatility, RowLayout};
use std::sync::Arc;

mod product;
pub(super) mod partitions;
pub(super) mod independent;
pub(super) mod semi_filter;
pub(super) mod probe_hash;
pub(super) mod aggregate_lookup;
pub(super) mod unit;
pub(super) mod restrict;
pub(super) mod range;
pub(super) mod parameter_gate;
pub(super) mod computed;
pub(super) mod gates;
pub(super) mod driver;
pub(super) mod qualify;
pub(super) mod value_probe;
pub(super) mod filtered;
pub(super) mod seek;
mod nested;
mod dependent;
pub(super) mod append;
pub(super) mod append_lookup;
pub(super) use dependent::{inject,repeated};
pub(super) mod projected;
mod array;

type Keys = (InputSlot, InputSlot);

fn project<T, I>(input: Node<T, I>, items: Vec<Item>) -> Node<T, I> {
    Node::draft(OperatorKind::Projection {
        input: Box::new(input),
        expressions: Projection::from_items(items, 0),
    })
}

pub(super) fn equality<T, I>(condition: &JoinCondition<T, I>, width: usize) -> Option<Keys> {
    if !condition.on_probes.is_empty()
        || condition.left_nulls.is_some()
        || condition.parent_width != 0
    {
        return None;
    }
    let [test] = condition.predicates.as_slice() else {
        return None;
    };
    let (a, b) = match test.kind() {
        Kind::Call {
            function,
            arguments,
            ..
        } => {
            if function.comparison() != Some(query::Comparison::Eq) {
                return None;
            }
            let [a, b] = arguments.as_ref() else {
                return None;
            };
            (a, b)
        }
        Kind::NativeCompare(query::Comparison::Eq, _, a, b) => (a, b),
        _ => return None,
    };
    if !crate::access::signed_key_pair(a.result_type(), b.result_type()) {
        return None;
    }
    let (a, b) = (a.input_slot()?, b.input_slot()?);
    let (l, r) = if a.0 < width { (a, b) } else { (b, a) };
    (l.0 < width).then_some((l, InputSlot(r.0.checked_sub(width)?)))
}

pub(super) fn remap(
    e: &Arc<PhysicalExpr>,
    map: &dyn Fn(usize) -> Option<usize>,
) -> Option<Arc<PhysicalExpr>> {
    let ty = e.result_type().clone();
    if let Some(slot) = e.input_slot() {
        return Some(PhysicalExpr::input(InputSlot(map(slot.0)?), ty));
    }
    let kind = e
        .try_map_children(|child| remap(&child, map).ok_or(()))
        .ok()?;
    PhysicalExpr::try_new(kind, ty).ok()
}

/// The joined row begins with the outer columns. The lateral projection
/// stores slots in the already bound input, including that same prefix.
struct ProjectionSlots<'a> {
    width: usize,
    items: &'a [Item],
}

impl ProjectionSlots<'_> {
    fn forwarded(&self, position: usize) -> Option<usize> {
        let Item::Forward(slot) = self.items.get(position)? else {
            return None;
        };
        Some(slot.0)
    }

    fn on(&self, test: &Arc<PhysicalExpr>) -> Option<Arc<PhysicalExpr>> {
        remap(test, &|slot| {
            if slot < self.width {
                Some(slot)
            } else {
                self.forwarded(slot - self.width)
            }
        })
    }

    fn on_predicates(&self, tests: &[Arc<PhysicalExpr>]) -> Option<Vec<Arc<PhysicalExpr>>> {
        tests.iter().map(|test| self.on(test)).collect()
    }

    // To prove null rejection above an outer join, both operands must
    // pass through the nullable projection, even a forwarded outer slot.
    fn post_filter(&self, test: &Arc<PhysicalExpr>) -> Option<Arc<PhysicalExpr>> {
        remap(test, &|slot| self.forwarded(slot.checked_sub(self.width)?))
    }
}

struct Shape {
    parent: Keys,
    child: Keys,
    prefix: usize,
    first: usize,
    nested: Option<Keys>,
    local_key: usize,
    strict_local: bool,
    nullable: bool,
}

impl Shape {
    fn inspect<T, I>(root: &Node<T, I>, slots: &[Vec<u64>]) -> Option<Self> {
        if !(3..=4).contains(&slots.len()) {
            return None;
        }
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(branch),
            condition,
            ..
        }, .. } = root
        else {
            return None;
        };
        if !matches!(**outer, Node { kind: OperatorKind::Scan { .. }, .. })
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.lateral
        {
            return None;
        }
        let first = slots[0].len();
        let parent = equality(condition, first)?;
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(derived),
            condition,
            ..
        }, .. } = &branch.root
        else {
            return None;
        };
        if !condition.lateral
            || !matches!(
                condition.output,
                JoinOutput::Matches | JoinOutput::PreserveLeft { .. }
            )
        {
            return None;
        }
        let prefix = branch.output.len().checked_sub(derived.output.len())?;
        let child = equality(condition, prefix)?;
        let nested = match &**outer {
            Node { kind: OperatorKind::Scan { .. }, .. } if slots.len() == 3 => None,
            Node { kind: OperatorKind::Join {
                condition,
                inner: Inner::Query(p),
                ..
            }, .. } if slots.len() == 4
                && !condition.lateral
                && matches!(condition.output, JoinOutput::PreserveLeft { .. })
                && matches!(p.root, Node { kind: OperatorKind::Projection { .. }, .. }) =>
            {
                Some(equality(condition, slots[1].len())?)
            }
            _ => return None,
        };
        let (input, items) = shape::projection(&derived.root)?;
        if !matches!(input,Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(&**input,Node { kind: OperatorKind::Scan{..}, .. })) {
            return None;
        }
        let (head, local) = items.split_first()?;
        if !local
            .iter()
            .all(|i| matches!(i,Item::Forward(s) if s.0>=prefix))
        {
            return None;
        }
        let Item::Forward(slot) = items.get(child.1 .0)? else {
            return None;
        };
        let local_key = slot.0.checked_sub(prefix)?;
        if child.1 .0 == 0 || parent.1 .0 == prefix {
            return None;
        }
        let strict_local = match head {
            Item::Forward(s) if s.0 < prefix => false,
            Item::Compute { expr, .. } => {
                let Kind::Call {
                    function,
                    arguments,
                    volatility: Volatility::Immutable,
                    ..
                } = expr.kind()
                else {
                    return None;
                };
                if !function.is_strict()
                    || !arguments
                        .iter()
                        .all(|e| matches!(e.kind(), Kind::Input(_) | Kind::Constant(_)))
                    || !arguments
                        .iter()
                        .any(|e| e.input_slot().is_some_and(|s| s.0 < prefix))
                {
                    return None;
                }
                arguments
                    .iter()
                    .any(|e| e.input_slot().is_some_and(|s| s.0 >= prefix))
            }
            _ => return None,
        };
        Some(Self {
            parent,
            child,
            prefix,
            first,
            nested,
            local_key,
            strict_local,
            nullable: matches!(condition.output, JoinOutput::PreserveLeft { .. }),
        })
    }
}

fn hash<T, I>(node: &mut Node<T, I>, (outer, inner): Keys) {
    if let Node { kind: OperatorKind::Join {
        condition, method, ..
    }, .. } = node
    {
        condition.reuse = InnerReuse::Scan;
        *method = JoinMethod::Hash {
            outer: vec![outer],
            inner,
        };
    }
}

pub(super) fn reduce<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    repeated: bool,
    rebind: impl FnOnce(&Arc<PhysicalExpr>, &Arc<PhysicalExpr>),
) -> Result<(), Unsupported> {
    if dependent::regroup(root, slots, repeated).is_some() {return Ok(());}
    if nested::parameters(root,slots).is_some() { return Ok(()); }
    if nested::reduce(root).is_some() { return Ok(()); }
    if array::reduce(root, slots, rebind)? { return Ok(()); }
    let Some(s) = Shape::inspect(root, slots) else {
        return product::reduce(root, slots);
    };
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(branch),
        condition: top,
        method,
        ..
    }, .. } = root
    else {
        return Err(Unsupported);
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(derived),
        condition,
        ..
    }, .. } = &mut branch.root
    else {
        return Err(Unsupported);
    };
    if let Some(keys) = s.nested {
        hash(outer, keys)
    }
    top.reuse = InnerReuse::Scan;
    *method = JoinMethod::HashPairs {
        keys: vec![s.parent],
        build_left: true,
        widths: (s.first, branch.output.len()),
    };
    if s.nullable && !s.strict_local {
        if s.parent.1 .0 > s.prefix {
            // The upper equality rejects every null-extended row of
            // this lower join. Retain the parameterized projection.
            condition.output = JoinOutput::Matches;
        } else {
            // Filter *before* computing an outer-only expression, but
            // keep it within the null-producing side of the left join.
            let Node { kind: OperatorKind::Projection { input, .. }, .. } = &mut derived.root else {
                return Err(Unsupported);
            };
            let check = remap(&condition.predicates[0], &|i| {
                Some(if i < s.prefix {
                    i
                } else {
                    s.prefix + s.local_key
                })
            })
            .ok_or(Unsupported)?;
            super::wrap_filter(input.as_mut(), vec![check]);
            condition.predicates = Default::default();
        }
        return Ok(());
    }
    // A star projection already carries all local fields used by the
    // lifted expression. Other projections stay parameterized.
    let Node { kind: OperatorKind::Projection {
        expressions: Projection::Expressions { items, .. },
        ..
    }, .. } = &derived.root
    else {
        return Err(Unsupported);
    };
    let forward = |i: usize| {
        if i < s.prefix {
            return Some(i);
        }
        items[1..]
            .iter()
            .position(|item| matches!(item,Item::Forward(slot) if slot.0==i))
            .map(|n| s.prefix + n)
    };
    let head = match &items[0] {
        Item::Forward(slot) => Item::Forward(InputSlot(s.first + slot.0)),
        Item::Compute { expr, result_type } => {
            let Some(expr) = remap(expr, &|i| Some(s.first + forward(i)?)) else {
                return Ok(());
            };
            Item::Compute {
                expr,
                result_type: result_type.clone(),
            }
        }
        _ => return Err(Unsupported),
    };
    let local = items[1..]
        .iter()
        .map(|item| match item {
            Item::Forward(slot) => Ok(Item::Forward(InputSlot(slot.0 - s.prefix))),
            _ => Err(Unsupported),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &mut derived.root
    else {
        return Err(Unsupported);
    };
    let Node { kind: OperatorKind::BindOuter { input: scan }, .. } = input.as_mut() else {
        return Err(Unsupported);
    };
    *input = std::mem::replace(scan, Box::new(Node::draft(OperatorKind::OneRow)));
    *items = local;
    let width = items.len();
    derived.output = RowLayout::new(derived.output.columns()[1..].to_vec());
    let mut cols = branch.output.columns().to_vec();
    cols.remove(s.prefix);
    branch.output = RowLayout::new(cols);
    condition.lateral = false;
    condition.reuse = InnerReuse::Scan;
    let drop = |i: usize, offset: usize| Some(if i > offset { i - 1 } else { i });
    let shift = s.first + s.prefix;
    let parent_test = remap(&top.predicates[0], &|i| drop(i, shift)).ok_or(Unsupported)?;
    top.predicates = physical_expr::ExpressionGroup::predicates(vec![parent_test]);
    let parent = (
        s.parent.0,
        InputSlot(drop(s.parent.1 .0, s.prefix).ok_or(Unsupported)?),
    );
    let child = (s.child.0, InputSlot(s.child.1 .0 - 1));
    let associate = s.nullable && s.parent.1 .0 < s.prefix;
    let offset = if associate { s.first } else { 0 };
    let child_test = remap(&condition.predicates[0], &|i| {
        Some(offset + drop(i, s.prefix)?)
    })
    .ok_or(Unsupported)?;
    condition.predicates = physical_expr::ExpressionGroup::predicates(vec![child_test]);
    if s.nullable {
        condition.output = JoinOutput::PreserveLeft { null_width: width };
    }
    top.output = JoinOutput::PreserveLeft {
        null_width: branch.output.len(),
    };
    *method = JoinMethod::HashPairs {
        keys: vec![parent],
        build_left: true,
        widths: (s.first, branch.output.len()),
    };
    hash(&mut branch.root, child);
    if associate {
        // (A LEFT B) LEFT C is equivalent when B=C is strict and
        // the upper condition does not depend on C.
        let Node { kind: OperatorKind::Join {
            outer: a,
            inner: Inner::Query(branch),
            mut condition,
            ..
        }, .. } = std::mem::replace(root, Node::draft(OperatorKind::OneRow))
        else {
            return Err(Unsupported);
        };
        let Node { kind: OperatorKind::Join {
            outer: b,
            inner: c,
            condition: lower,
            ..
        }, .. } = branch.root
        else {
            return Err(Unsupported);
        };
        condition.output = JoinOutput::PreserveLeft {
            null_width: s.prefix,
        };
        let mut left = Node::draft(OperatorKind::Join {
            outer: a,
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: *b,
                output: RowLayout::new(branch.output.columns()[..s.prefix].to_vec()),
            })),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        });
        hash(&mut left, parent);
        *root = Node::draft(OperatorKind::Join {
            outer: Box::new(left),
            inner: c,
            condition: lower,
            method: JoinMethod::Hash {
                outer: vec![InputSlot(s.first + child.0 .0)],
                inner: child.1,
            },
        });
    }
    let mut items = (0..shift)
        .map(|i| Item::Forward(InputSlot(i)))
        .collect::<Vec<_>>();
    items.push(head);
    items.extend((shift..shift + width).map(|i| Item::Forward(InputSlot(i))));
    *root = Node::draft(OperatorKind::Projection {
        input: Box::new(std::mem::replace(root, Node::draft(OperatorKind::OneRow))),
        expressions: Projection::from_items(items, 0),
    });
    Ok(())
}

// Map the fixed prefix of a joined tuple to a parameterized child.
pub(super) fn filter(expr: &Arc<PhysicalExpr>, width: usize) -> Option<Arc<PhysicalExpr>> {
    let ty = expr.result_type().clone();
    if let Some(slot) = expr.input_slot() {
        return if slot.0 < width {
            PhysicalExpr::try_new(Kind::OuterInput(slot), ty).ok()
        } else {
            Some(PhysicalExpr::input(InputSlot(slot.0 - width), ty))
        };
    }
    let kind = expr
        .try_map_children(|arg| filter(&arg, width).ok_or(()))
        .ok()?;
    PhysicalExpr::try_new(kind, ty).ok()
}

// Filter generated rows within a parameterized scan. Its original
// arguments read the left row directly, but in a subplan both the
// arguments and the fixed side of the comparison must read outer slots.
pub(super) fn function_filter<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    filters: &mut Vec<query::Predicate>,
    rebind: impl FnOnce(&Arc<PhysicalExpr>, &Arc<PhysicalExpr>),
) -> Option<()> {
    let [base, result] = slots else { return None };
    let [test @ query::Predicate::Compare {
        left: query::Expr::Column(query::ColumnRef::Column(a)),
        right: query::Expr::Column(query::ColumnRef::Column(b)),
        ..
    }] = filters.as_slice()
    else {
        return None;
    };
    if result.len() != 1 || !test.is_immutable() || a.relation == b.relation {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(plan),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = root
    else {
        return None;
    };
    if !matches!(**outer, Node { kind: OperatorKind::Projection { .. }, .. })
        || !matches!(condition.output, JoinOutput::Matches)
        || !condition.predicates.is_empty()
        || !condition.on_probes.is_empty()
        || condition.left_nulls.is_some()
        || condition.parent_width != 0
        || !matches!(condition.reuse, InnerReuse::Scan)
    {
        return None;
    }
    let Node { kind: OperatorKind::FunctionScan {
        functions,
        input: None,
        ordinality: false,
        ..
    }, .. } = &mut plan.root
    else {
        return None;
    };
    let [member] = functions.as_mut_slice() else {
        return None;
    };
    let function = &mut member.expression;
    let mut reads_outer = false;
    function.visit_inputs(&mut |_| reads_outer = true);
    if !reads_outer {
        return None;
    }
    let mut bindings = super::PhysicalExprBuilder::join(vec![base.as_slice(), result.as_slice()]);
    let predicate = filter(&bindings.predicate(test).ok()?, base.len())?;
    let rebound = filter(function, base.len())?;
    rebind(function, &rebound);
    *function = rebound;
    super::wrap_filter(&mut plan.root, vec![predicate]);
    condition.lateral = true;
    filters.clear();
    Some(())
}

/// Push a strict key match through a forwarding projection, after the
/// per-row sample. Reuse results only when both dependencies are known.
pub(super) fn sample<T, I>(root: &mut Node<T, I>, slots: &[Vec<u64>], memoize: bool) -> Option<()> {
    let [outer, _] = slots else { return None };
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(q),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
        ..
    }, .. } = root
    else {
        return None;
    };
    if !condition.lateral
        || !matches!(condition.reuse, InnerReuse::Scan)
        || !matches!(condition.output, JoinOutput::Matches)
    {
        return None;
    }
    let width = outer.len();
    let (key, _) = equality(condition, width)?;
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
        return None;
    };
    if !items
        .iter()
        .all(|p| matches!(p,Item::Forward(s) if s.0>=width))
    {
        return None;
    }
    let Node { kind: OperatorKind::BindOuter { input: source }, .. } = &**input else {
        return None;
    };
    let Node { kind: OperatorKind::Sample {
        percent,
        seed: None,
        ..
    }, .. } = &**source
    else {
        return None;
    };
    let arg = match percent.kind() {
        Kind::Convert { input } | Kind::BinaryCast { input } => input,
        Kind::Call {
            arguments,
            volatility: Volatility::Immutable,
            ..
        } if arguments.len() == 1 => &arguments[0],
        _ => return None,
    };
    if !arg.result_type().is_signed_integer() {
        return None;
    }
    let rate = arg.input_slot()?;
    if rate.0 >= width {
        return None;
    }
    let test = ProjectionSlots { width, items }.on(condition.predicates.first()?)?;
    let child = std::mem::replace(&mut **input, Node::draft(OperatorKind::OneRow));
    **input = Node::draft(OperatorKind::Filter {
        input: Box::new(child),
        predicates: physical_expr::ExpressionGroup::predicates(vec![test]),
    });
    condition.predicates = Default::default();
    if memoize {
        condition.reuse = InnerReuse::MemoizeBinary {
            first: key,
            second: (rate != key).then_some(rate),
        };
    }
    Some(())
}

/// A parameter-only one-row scan preserves the cardinality of its
/// caller. A grouping projection can use its source slot directly and
/// evaluate its strict null test on the original joined row.
pub(super) fn group_forward<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    use_hash: bool,
) -> Option<()> {
    let [driver, child, tail] = slots else {
        return None;
    };
    let width = driver.len() + child.len();
    let Node { kind: OperatorKind::Aggregate { input, .. }, .. } = root else {
        return None;
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = input.as_mut()
    else {
        return None;
    };
    let [Item::Forward(group)] = items.as_mut_slice() else {
        return None;
    };
    if group.0 != width || tail.len() != 1 {
        return None;
    }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = input.as_mut() else {
        return None;
    };
    let [test] = predicates.as_slice() else {
        return None;
    };
    let Kind::IsNotNull(cast) = test.kind() else {
        return None;
    };
    let Kind::Convert { input: key } = cast.kind() else {
        return None;
    };
    if key.input_slot() != Some(*group) || key.result_type().record_fields().is_none() {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(plan),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = input.as_mut()
    else {
        return None;
    };
    if !condition.lateral
        || !condition.predicates.is_empty()
        || !condition.on_probes.is_empty()
        || condition.parent_width != 0
        || condition.left_nulls.is_some()
        || !matches!(condition.output, JoinOutput::Matches)
        || !matches!(condition.reuse, InnerReuse::Scan)
    {
        return None;
    }
    let Node { kind: OperatorKind::Projection {
        input: bound,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &plan.root
    else {
        return None;
    };
    let [Item::Forward(slot)] = items.as_slice() else {
        return None;
    };
    if slot.0 >= width
        || !matches!(&**bound,Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::OneRow, .. }))
    {
        return None;
    }
    let check = remap(test, &|i| (i == width).then_some(slot.0))?;
    *predicates = physical_expr::ExpressionGroup::predicates(vec![check]);
    *group = *slot;
    if use_hash {
        if let Node { kind: OperatorKind::Join {
            condition,
            inner: Inner::Query(p),
            method: JoinMethod::NestedLoop { probe: None },
            ..
        }, .. } = outer.as_ref()
        {
            if !condition.lateral
                && matches!(condition.output, JoinOutput::PreserveLeft { .. })
                && matches!(p.root, Node { kind: OperatorKind::Projection { .. }, .. })
            {
                if let Some(pair) = equality(condition, driver.len()) {
                    hash(outer, pair);
                }
            }
        }
    }
    **input = std::mem::replace(outer.as_mut(), Node::draft(OperatorKind::OneRow));
    Some(())
}

/// Move a strict join test below a lateral projection of direct columns.
/// Retain the left join so an empty or nonmatching scan nulls every output,
/// including expressions that only use fields of the preserved input.
pub(super) fn scan_equality<T, I>(node: &mut Node<T, I>, slots: &[Vec<u64>]) -> Option<()> {
    let [first, second] = slots else { return None };
    let width = first.len();
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(plan),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = node
    else {
        return None;
    };
    if !condition.lateral
        || condition.reuse != InnerReuse::Scan
        || !matches!(**outer, Node { kind: OperatorKind::Scan { .. }, .. })
        || !matches!(condition.output,JoinOutput::PreserveLeft{null_width} if null_width==second.len())
    {
        return None;
    }
    let (_, key) = equality(condition, width)?;
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &mut plan.root
    else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input: scan }, .. } = &**input else {
        return None;
    };
    fn safe_value(expr: &PhysicalExpr) -> bool {
        use sql_types::postgres::builtins::procedure::{
            INT4_FROM_INT2, INT8_FROM_INT2, INT8_FROM_INT4,
        };
        match expr.kind() {
            Kind::Input(_) | Kind::Constant(_) => true,
            Kind::Call {
                function,
                arguments,
                volatility: Volatility::Immutable,
                ..
            } if matches!(
                function.oid(),
                INT8_FROM_INT2 | INT8_FROM_INT4 | INT4_FROM_INT2
            ) =>
            {
                matches!(arguments.as_ref(),[n] if matches!(n.kind(),Kind::Constant(_)))
            }
            _ => false,
        }
    }
    if !matches!(**scan,Node { kind: OperatorKind::Scan{..}, .. }) || !matches!(items.get(key.0),Some(Item::Forward(s)) if s.0>=width) ||
        !items.iter().all(|field|match field{
            Item::Forward(_)|Item::Constant(..)=>true,
            Item::Compute{expr,..}=>matches!(expr.kind(),Kind::FirstNonNull{inputs,..} if inputs.iter().all(|e|safe_value(e))),
        }) {return None}
    let check = ProjectionSlots { width, items }.on(&condition.predicates[0])?;
    super::wrap_filter(input.as_mut(), vec![check]);
    condition.predicates = Default::default();
    Some(())
}

/// A joined right operand may contain a lateral item that needs
/// relations preceding the entire subtree. Its local ON clauses do not
/// gain access to these sibling rows.
pub(super) fn reads_prefix(node: &super::LogicalPlan<'_>, end: usize) -> bool {
    use super::LogicalPlan as Plan;
    use query::{ColumnRef, Expr};
    fn reads(e: &Expr, end: usize) -> bool {
        match e {
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(v),
            } => v.relation.0 < end,
            Expr::OuterColumn { levels: 1, .. } => true,
            _ => e.any_child(|e| reads(e, end)),
        }
    }
    fn block(n: &Plan<'_>, end: usize) -> bool {
        match n {
            Plan::Set { branches, .. } => branches.iter().any(|(branch, _)| block(branch, end)),
            Plan::Filter { input, predicates } => {
                predicates.iter().any(|p| p.any_child(|e| reads(e, end))) || block(input, end)
            }
            Plan::Project { input, columns, .. }
            | Plan::Window { input, columns, .. }
            | Plan::Aggregate { input, columns, .. } => {
                columns.iter().any(|t| reads(&t.expression, end)) || block(input, end)
            }
            Plan::Order { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Page { input, .. }
            | Plan::Distinct { input, .. } => block(input, end),
            Plan::Values { cells } => cells.iter().any(|e| reads(e, end)),
            Plan::Join {
                left,
                right,
                conditions,
                ..
            } => {
                conditions.iter().any(|p| p.any_child(|e| reads(e, end)))
                    || block(left, end)
                    || block(right, end)
            }
            _ => false,
        }
    }
    match node {
        Plan::Inline {
            lateral: true,
            input,
            ..
        } => block(input, end),
        Plan::Join { left, right, .. } => reads_prefix(left, end) || reads_prefix(right, end),
        _ => false,
    }
}
