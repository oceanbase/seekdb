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

//! Choose between one sequential pass, a buffered loop and a hash
//! build for pairs of small analyzed inputs.
use super::{access, lateral_join, outer_node, LogicalPlan, PlanCatalog};
use physical_plan::{
    Inner, InnerReuse, JoinMethod, Operator as Node, PrimaryKeySelection, PrimaryScan,
    Projection, ProjectionItem, ScanAccess,
};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};

#[derive(Clone, Copy)]
pub(super) enum Path {
    Hash { build_left: bool },
    Loop { reverse: bool, buffer: bool },
}

fn group_count<C: PlanCatalog>(
    input: &LogicalPlan<'_>,
    catalog: &C,
) -> Result<Option<f32>, C::Error> {
    let (source, fields) = match input {
        LogicalPlan::Distinct {
            input, prefix: 0, ..
        } => {
            let LogicalPlan::Project { input, columns, .. } = &**input else {
                return Ok(None);
            };
            (input, columns)
        }
        LogicalPlan::Aggregate {
            input,
            columns,
            keys,
            sets,
            having,
        } if keys.len() == 1 && sets.is_empty() && having.is_empty() => (input, columns),
        _ => return Ok(None),
    };
    let (
        LogicalPlan::Scan {
            table, lock: None, ..
        },
        [field],
    ) = (&**source, fields.as_slice())
    else {
        return Ok(None);
    };
    let Expr::Column(ColumnRef::Column(v)) = &field.expression else {
        return Ok(None);
    };
    let Some(id) = v.catalog_id() else {
        return Ok(None);
    };
    catalog.estimated_groups(table, id.0)
}

pub(super) fn choose<C: PlanCatalog>(
    catalog: &C,
    left: &LogicalPlan<'_>,
    right: &LogicalPlan<'_>,
    kind: JoinKind,
    on: &[Predicate],
    filters: &[Predicate],
) -> Result<Option<Path>, C::Error> {
    let LogicalPlan::Scan {
        table: a,
        lock: None,
        ..
    } = left
    else {
        return Ok(None);
    };
    let methods = catalog.join_methods();
    if a.sampling.is_some()
        || a.index_hints.is_some()
        || !methods.nested_loop
        || !methods.hash
        || !on.iter().all(Predicate::is_immutable)
        || !matches!(
            kind,
            JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full
        )
    {
        return Ok(None);
    }
    let Some(l) = catalog.estimated_rows(a)?.filter(|n| super::scan_cost::cheap_rescan(*n)) else {
        return Ok(None);
    };
    if let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = right
    {
        if kind == JoinKind::Inner
            && filters.is_empty()
            && l > 1.
            && matches!(
                on,
                [Predicate::Compare {
                    left: Expr::Column(_),
                    right: Expr::Column(_),
                    ..
                }]
            )
            && group_count(input, catalog)?.is_some_and(|n| n <= 1.)
        {
            return Ok(Some(Path::Loop {
                reverse: true,
                buffer: false,
            }));
        }
        return Ok(None);
    }
    let LogicalPlan::Scan {
        table: b,
        lock: None,
        ..
    } = right
    else {
        return Ok(None);
    };
    if b.sampling.is_some() || b.index_hints.is_some() {
        return Ok(None);
    }
    let Some(r) = catalog.estimated_rows(b)?.filter(|n| super::scan_cost::cheap_rescan(*n)) else {
        return Ok(None);
    };
    let mut lhs = Vec::new();
    let mut rhs = Vec::new();
    for test in on {
        if let Some((v, id)) = access::join_equality(test, RelationIndex(1)) {
            if v.column_type.sql_type.builtin() != Some(sql_types::Oid::INT4) {
                return Ok(None);
            }
            let Some(key) = v.catalog_id() else {
                return Ok(None);
            };
            lhs.push(key.0);
            rhs.push(id);
        }
    }
    if !filters.is_empty() {
        if r <= 1.
            && !lhs.is_empty()
            && matches!(kind, JoinKind::Inner | JoinKind::Left)
            && filters
                .iter()
                .all(|p| p.is_immutable() && access::prefix_filter(p, 1))
        {
            return Ok(Some(Path::Loop {
                reverse: false,
                buffer: false,
            }));
        }
        return Ok(None);
    }
    if kind == JoinKind::Inner && (l <= 1. || r <= 1.) {
        return Ok(Some(Path::Loop {
            reverse: r < l,
            buffer: false,
        }));
    }
    if lhs.is_empty() {
        return Ok(
            (kind == JoinKind::Inner && l > 1. && l >= r).then_some(Path::Loop {
                reverse: false,
                buffer: methods.materialize,
            }),
        );
    }
    // A unique build avoids chains of duplicate matches. Prefer it
    // when the two build costs are close, otherwise keep the smaller hash.
    let build_left = match kind {
        // At equal cost probe the preserved side, avoiding a build-side
        // match bitmap. Otherwise keep the smaller input in memory.
        JoinKind::Left => l < r,
        JoinKind::Right => l <= r,
        _ if l <= 2. * r && r <= 2. * l => {
            let unique = |t, cols: &[u64]| -> Result<bool, C::Error> {
                if let [col] = cols {
                    catalog.strict_join_key(t, *col)
                } else {
                    Ok(catalog.grouping_key(t, cols)?.is_some())
                }
            };
            match (unique(a, &lhs)?, unique(b, &rhs)?) {
                (true, false) => true,
                (false, true) => false,
                _ => l < r,
            }
        }
        _ => l < r,
    };
    // With a unique inner key a LEFT join produces exactly one row per
    // outer row, even when the key is NULL. Compare the two right-build
    // alternatives only when all ON terms are equality keys. Keep every
    // predicate at execution time regardless of the estimates.
    if methods.materialize && kind == JoinKind::Left && !build_left && l > 1.0 && rhs.len() == on.len()
        && catalog.strict_join_columns(b, &rhs)?
    {
        if let (Some(slots), Some(limit)) = (catalog.scan_width(b), catalog.work_mem_bytes()) {
            let payload = catalog.estimated_payload(b)?;
            if super::scan_cost::fits_buffer(r, payload, slots, limit)
                && super::scan_cost::prefer_unique_loop(
                    l, r, catalog.estimated_payload(a)?, payload, rhs.len(),
                )
            {
                return Ok(Some(Path::Loop { reverse: false, buffer: true }));
            }
        }
    }
    Ok(Some(Path::Hash { build_left }))
}

// Swap a single-pass loop without changing the logical range slots.
// Cardinality estimates influence cost only; every matching pair survives.
pub(super) fn drive_right<T, I>(
    root: Node<T, I>,
    left_width: usize,
    right_width: usize,
) -> Node<T, I> {
    let Node::Join {
        outer,
        inner,
        method: JoinMethod::NestedLoop { probe: None },
        mut condition,
    } = root
    else {
        return root;
    };
    let map = |slot: usize| {
        Some(if slot < left_width {
            right_width + slot
        } else {
            slot - left_width
        })
    };
    let predicates: Option<Vec<_>> = condition
        .predicates
        .iter()
        .map(|p| lateral_join::remap(p, &map))
        .collect();
    let (
        Some(predicates),
        Node::Scan {
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
            ..
        },
    ) = (predicates, &*outer)
    else {
        return Node::Join {
            outer,
            inner,
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        };
    };
    let Node::Scan { table, .. } = *outer else {
        unreachable!()
    };
    condition.reuse = InnerReuse::Scan;
    condition.predicates = physical_expr::ExpressionGroup::predicates(predicates);
    let input = Node::Join {
        outer: Box::new(outer_node(inner)),
        inner: Inner::Table(table),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    };
    let items = (right_width..right_width + left_width)
        .chain(0..right_width)
        .map(|s| ProjectionItem::Forward(physical_expr::InputSlot(s)))
        .collect();
    Node::Projection {
        input: Box::new(input),
        expressions: Projection::from_items(items, 0),
    }
}
