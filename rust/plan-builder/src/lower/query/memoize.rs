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

//! Bind loop cache keys and handle null rejection in specialized projections.
use super::*;

/// Resolve the optimizer's logical key against the completed prefix.
pub(super) fn bind(
    cache: optimizer::physical_planner::join::Cache,
    slots: &[Vec<u64>],
) -> Result<physical_plan::InnerReuse, crate::lower::InvalidPlan> {
    use crate::lower::InvalidPlan;
    use optimizer::physical_planner::join::{Cache, CacheKey};
    use physical_plan::InnerReuse;
    use query::ColumnIdentity;
    let bind = |key: CacheKey| {
        let relation = key.relation.0;
        let fields = slots.get(relation).ok_or(InvalidPlan::UnboundColumn)?;
        let position = match key.column {
            ColumnIdentity::Catalog(id) => fields.iter().position(|&column| column == id.0),
            ColumnIdentity::Output(ordinal) if ordinal.0 < fields.len() => Some(ordinal.0),
            _ => None,
        }.ok_or(InvalidPlan::UnboundColumn)?;
        let offset: usize = slots[..relation].iter().map(Vec::len).sum();
        Ok::<_, InvalidPlan>((InputSlot(offset + position), fields[position]))
    };
    Ok(match cache {
        Cache::Logical { key, .. } => {
            let (slot, column) = bind(key)?;
            InnerReuse::Memoize { slot, column }
        }
        Cache::Binary { first, second } => InnerReuse::MemoizeBinary {
            first: bind(first)?.0,
            second: second.map(bind).transpose()?.map(|item| item.0),
        },
    })
}

fn scan_key<T, I>(
    node: &Operator<T, I>,
    columns: &[sql_types::ColumnDesc],
    width: usize,
) -> Option<physical_plan::InnerReuse> {
    use physical_plan::{
        InnerReuse, Operator as Node, Projection, ProjectionItem,
    };
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = node
    else {
        return None;
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    if super::shape::full_scan(input).is_none() || items.len() != columns.len()
    {
        return None;
    }
    let mut keys = [None; 2];
    for (item, column) in items.iter().zip(columns) {
        let slot = match item {
            ProjectionItem::Forward(slot) => slot,
            ProjectionItem::Constant(_) => continue,
            ProjectionItem::Compute { .. } => return None,
        };
        if slot.0 >= width || keys.contains(&Some(*slot)) {
            continue;
        }
        let ty = &column.sql_type;
        if !ty.is_signed_integer() && ty.builtin() != Some(sql_types::Oid::TEXT) {
            return None;
        }
        *keys.iter_mut().find(|key| key.is_none())? = Some(*slot);
    }
    Some(InnerReuse::MemoizeBinary {
        first: keys[0]?,
        second: keys[1],
    })
}

/// A null test on an actual projected literal still rejects the synthetic
/// row of a LEFT JOIN. Move it inside only when converting to an inner join.
/// Walk the preserved spine, never across a right or full null extension.
pub(super) fn reject_missing<T, I>(
    mut root: &mut Operator<T, I>,
    slots: &[Vec<u64>],
    enabled: bool,
) -> Option<()> {
    use physical_plan::{
        Inner, InnerReuse, JoinMethod, JoinOutput, Operator as Node, Projection, ProjectionItem,
    };
    use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
    while let Node::Projection { input, .. } = root {
        root = input
    }
    let Node::Filter { input, predicates } = root else {
        return None;
    };
    let [test] = predicates.as_slice() else {
        return None;
    };
    let Kind::IsNotNull(field) = test.kind() else {
        return None;
    };
    if let Kind::Convert { input: record } = field.kind() {
        // Casting a missing composite to text is strict. If the lateral
        // scan only forwards a caller slot, its qualification can run
        // directly on the bound input without reconstructing the record.
        let slot = record.input_slot()?.0;
        let width = slots.iter().map(Vec::len).sum::<usize>().checked_sub(1)?;
        if field.result_type().oid() != sql_types::Oid::TEXT
            || record.result_type().record_fields().is_none()
            || slot != width
            || slots.last()?.len() != 1
        {
            return None;
        }
        let Node::Join {
            inner: Inner::Query(plan),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
            ..
        } = input.as_mut()
        else {
            return None;
        };
        if !condition.lateral
            || condition.left_nulls.is_some()
            || condition.parent_width != 0
            || !matches!(condition.output, JoinOutput::PreserveLeft { null_width: 1 })
            || !condition.on_probes.is_empty()
            || !matches!(condition.reuse, InnerReuse::Scan)
            || !condition.predicates.iter().all(|p| {
                let expr = match p.kind() {
                    Kind::Truth(e) => e.kind(),
                    other => other,
                };
                matches!(expr,Kind::Constant(v) if v.as_i64().ok()==Some(Some(1)))
            })
        {
            return None;
        }
        let Node::Projection {
            input: bound,
            expressions: Projection::Expressions { items, .. },
        } = &mut plan.root
        else {
            return None;
        };
        let [ProjectionItem::Forward(source)] = items.as_slice() else {
            return None;
        };
        if source.0 >= width
            || !matches!(&**bound,Node::BindOuter{input} if matches!(**input,Node::Scan{..}))
        {
            return None;
        }
        let check = super::lateral_join::remap(test, &|i| (i == slot).then_some(source.0))?;
        super::wrap_filter(bound.as_mut(), vec![check]);
        condition.output = JoinOutput::Matches;
        condition.predicates = Default::default();
        *root = std::mem::replace(input.as_mut(), Node::OneRow);
        return Some(());
    }
    let slot = field.input_slot()?.0;
    let mut current = input.as_mut();
    let mut width = slots.iter().map(Vec::len).sum::<usize>();
    for fields in slots.iter().rev() {
        width -= fields.len();
        let Node::Join {
            outer,
            inner,
            condition,
            method,
        } = current
        else {
            return None;
        };
        if condition.left_nulls.is_some()
            || condition.parent_width != 0
            || !condition.on_probes.is_empty()
            || !matches!(
                condition.output,
                JoinOutput::PreserveLeft { .. } | JoinOutput::Matches
            )
        {
            return None;
        }
        if slot < width {
            if !matches!(inner, Inner::Table(_)) || condition.lateral {
                return None;
            }
            current = outer;
            continue;
        }
        if !condition.lateral
            || !matches!(condition.output,JoinOutput::PreserveLeft{null_width} if null_width==fields.len())
            || !matches!(method, JoinMethod::NestedLoop { probe: None })
        {
            return None;
        }
        let Inner::Query(plan) = inner else {
            return None;
        };
        let key = scan_key(&plan.root, plan.output.columns(), width)?;
        let Node::Projection {
            input: bound,
            expressions: Projection::Expressions { items, .. },
        } = &mut plan.root
        else {
            return None;
        };
        let ProjectionItem::Constant(value) = items.get(slot - width)? else {
            return None;
        };
        let marker = PhysicalExpr::constant(value.clone(), field.result_type().clone());
        let check =
            PhysicalExpr::try_new(Kind::IsNotNull(marker), test.result_type().clone()).ok()?;
        super::wrap_filter(bound.as_mut(), vec![check]);
        condition.output = JoinOutput::Matches;
        condition.reuse = if enabled { key } else { InnerReuse::Scan };
        *root = std::mem::replace(input.as_mut(), Node::OneRow);
        return Some(());
    }
    None
}

/// Recognize a scalar SELECT of a single outer field, without a FROM
/// clause or a predicate. Nothing else may be evaluated by the probe.
pub(super) fn scalar_field<T, I>(node: &Operator<T, I>) -> Option<InputSlot> {
    use physical_plan::{Operator as Node, ProbeKind, Projection, ProjectionItem as Item};
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = node
    else {
        return None;
    };
    if !matches!(items.as_slice(), [Item::Forward(_)]) {
        return None;
    }
    let Node::ScalarApply { outer, probes } = &**input else {
        return None;
    };
    if super::shape::full_scan(outer).is_none()
        && !matches!(&**outer,Node::BindOuter{input} if matches!(**input,Node::OneRow))
    {
        return None;
    }
    let [probe] = probes.as_slice() else {
        return None;
    };
    // fixed_for_scan marks a grandparent parameter independent only
    // for this invocation of the enclosing LATERAL input.
    if (probe.fixed_for_scan() && !matches!(**outer, Node::BindOuter { .. }))
        || !matches!(probe.kind, ProbeKind::Scalar(_))
    {
        return None;
    }
    let Node::Projection { input, expressions } = &probe.input else {
        return None;
    };
    if !matches!(&**input,Node::BindOuter{input} if matches!(**input,Node::OneRow)) {
        return None;
    }
    match expressions {
        Projection::Prefix(1) => Some(InputSlot(0)),
        Projection::Expressions { items, .. } => match items.as_slice() {
            [Item::Forward(slot)] => Some(*slot),
            _ => None,
        },
        _ => None,
    }
}

/// A nullable projection is evaluated before entering the lateral
/// input. Cache by its value (including the null-extended case), only
/// when every branch forwards exactly that parameter over plain scans.
pub(super) fn forwarded_group<T, I>(
    root: &mut Operator<T, I>,
    slots: &[Vec<u64>],
) -> Option<()> {
    use physical_plan::{
        Inner, InnerReuse, JoinMethod, JoinOutput, Operator as Node, Projection,
        ProjectionItem as Item,
    };
    let [driver, projected, lateral] = slots else {
        return None;
    };
    if projected.len() != 1 || lateral.len() != 1 {
        return None;
    }
    let Node::Join {
        outer,
        inner: Inner::Query(plan),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    } = root
    else {
        return None;
    };
    let Node::Join {
        condition: first, ..
    } = &**outer
    else {
        return None;
    };
    if !matches!(first.output, JoinOutput::PreserveLeft { null_width: 1 })
        || first.left_nulls.is_some()
        || first.lateral
        || !condition.lateral
        || condition.reuse != InnerReuse::Scan
        || !condition.on_probes.is_empty()
        || !matches!(plan.output.columns(),[col] if col.sql_type.is_signed_integer())
    {
        return None;
    }
    let key = InputSlot(driver.len());
    let accepts = |n: &Node<T, I>| {
        if let Some(slot) = scalar_field(n) {
            return slot == key
                && matches!(n,Node::Projection{
                input,expressions:Projection::Expressions{items,..}
            } if matches!(items.as_slice(),[Item::Forward(out)] if out.0==key.0+1)
                && matches!(&**input, Node::ScalarApply{outer,..} if matches!(**outer,Node::BindOuter{..})));
        }
        let Node::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        } = n
        else {
            return false;
        };
        if !matches!(items.as_slice(),[Item::Forward(slot)] if *slot==key) {
            return false;
        }
        let Node::BindOuter { input } = &**input else {
            return false;
        };
        if super::shape::full_scan(input).is_some() {
            return true;
        }
        matches!(&**input,Node::Join{outer,inner:Inner::Table(_),condition:c,method:JoinMethod::NestedLoop{probe:None}}
        if super::shape::full_scan(outer).is_some() && !c.lateral && c.on_probes.is_empty()
        && c.output == JoinOutput::Matches && c.left_nulls.is_none()
        && c.predicates.iter().all(|p| {
            use physical_expr::PhysicalExprKind as Kind;
            let inner = match p.kind() { Kind::Truth(inner) => inner, _ => p };
            matches!(inner.kind(), Kind::Constant(v) if v.as_i64().ok() == Some(Some(1)))
        }))
    };
    let safe = match &plan.root {
        Node::Append { children } => !children.is_empty() && children.iter().all(accepts),
        n => accepts(n),
    };
    if safe {
        if let Node::Projection { input, .. } = &mut plan.root {
            if let Node::BindOuter { input } = &mut **input {
                if let Node::Join { condition, .. } = &mut **input {
                    condition.predicates = Default::default();
                    condition.reuse = InnerReuse::Materialize;
                }
            }
        }
        condition.reuse = InnerReuse::MemoizeBinary {
            first: key,
            second: None,
        };
    }
    Some(())
}
