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

//! Choose a covering equijoin for a bounded window. Only use an ordered
//! input when the window's complete key is the outer equality column.
use physical_plan::OperatorKind;
use super::{access, Input, LogicalPlan, PhysicalExprBuilder, PlanCatalog, ProjectionSpec, Unsupported};
use physical_plan::{
    IndexSearch, Inner, JoinMethod, Operator as Node, PhysicalPlan, ScanAccess, TupleSearch,
};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use physical_expr::InputSlot;
use sql_types::query::FrameBound;

enum Strategy {
    Probe,
    Merge,
    Hash,
}

pub(super) struct Request {
    left: u64,
    right: u64,
    right_key: Expr,
    strategy: Strategy,
    pub(super) ordered: bool,
}

fn column(expr: &Expr) -> Option<&query::Var> {
    match expr {
        Expr::Column(ColumnRef::Column(v)) => Some(v),
        _ => None,
    }
}

fn right_filter(predicate: &Predicate) -> bool {
    let Predicate::Compare { left, right, .. } = predicate else {
        return false;
    };
    let local = |expr: &Expr| {
        column(expr).is_some_and(|v| v.relation.0 == 1)
            || matches!(expr, Expr::SignedInteger { .. } | Expr::Literal(_))
    };
    local(left) && local(right) && predicate.is_immutable()
}

pub(super) fn request<C: PlanCatalog>(
    node: &LogicalPlan<'_>,
    spec: &ProjectionSpec<'_>,
    limit: crate::RowLimit,
    catalog: &C,
) -> Result<Option<Request>, C::Error> {
    let Some(count) = limit.count else {
        return Ok(None);
    };
    if !catalog.index_scans_enabled()
        || !spec.order.is_empty()
        || spec.distinct
        || !spec.group_keys.is_empty()
        || !spec.having.is_empty()
        || !spec.filter.iter().all(right_filter)
    {
        return Ok(None);
    }
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return Ok(None);
    };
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
        return Ok(None);
    };
    if !on_probes.is_empty()
        || [l, r]
            .iter()
            .any(|t| t.sampling.is_some() || t.index_hints.is_some() || t.snapshot.is_some())
    {
        return Ok(None);
    }
    let [condition @ Predicate::Compare {
        left: a, right: b, ..
    }] = conditions.as_slice()
    else {
        return Ok(None);
    };
    let Some((lhs, right)) = access::join_equality(condition, RelationIndex(1)) else {
        return Ok(None);
    };
    let Some(id) = lhs.catalog_id() else {
        return Ok(None);
    };
    if !lhs.column_type.sql_type.is_signed_integer() {
        return Ok(None);
    }
    let left = id.0;
    let right_key = if column(a).is_some_and(|v| v.relation.0 == 1) {
        a
    } else {
        b
    };
    let covered = |expr: &Expr| {
        column(expr).is_some_and(|v| {
            v.catalog_id().is_some_and(|id| {
                (v.relation.0 == 0 && id.0 == left) || (v.relation.0 == 1 && id.0 == right)
            })
        })
    };
    let mut order = None;
    let mut blocking = false;
    for item in &spec.projection {
        let Expr::Window(w) = &item.expression else {
            if covered(&item.expression) {
                continue;
            }
            return Ok(None);
        };
        if w.filter.is_some()
            || !w.arguments.iter().all(covered)
            || !w.specification.partition.is_empty()
            || w.frame_offsets
                .iter()
                .flatten()
                .any(|o| o.value.depends_on_row())
        {
            return Ok(None);
        }
        let ordered = match &w.specification.order[..] {
            [] => false,
            [k] if !k.descending && !k.nulls_first && column(&k.expression) == Some(&lhs) => true,
            _ => return Ok(None),
        };
        if order.replace(ordered).is_some_and(|prev| prev != ordered) {
            return Ok(None);
        }
        // The framed executor buffers complete partitions. The default
        // running aggregate needs only one peer group and one lookahead.
        blocking |= w.frame_written
            || matches!(
                w.frame.end,
                FrameBound::Following | FrameBound::UnboundedFollowing
            )
            || w.alias.is_some()
            || !sql_types::postgres::builtins::procedure::signature(w.function.oid)
                .is_some_and(|p| p.kind == sql_types::postgres::routines::ProcedureKind::Aggregate);
    }
    let Some(ordered) = order else {
        return Ok(None);
    };
    let methods = catalog.join_methods();
    // A probe on a non-leading member inspects a complete inner index.
    // Compare the probes needed through the last peer plus lookahead
    // with one pass over each input and a sort on the inner side.
    let rows = catalog.estimated_rows(l)?.unwrap_or(1000.).max(1.);
    let inner = catalog.estimated_rows(r)?.unwrap_or(1000.).max(1.);
    let groups = catalog
        .estimated_groups(l, left)?
        .unwrap_or(rows)
        .clamp(1., rows);
    let probes = (count.saturating_add(limit.offset) as f32 + rows / groups).min(rows);
    let merge = rows + inner + inner * inner.log2();
    let strategy = if !ordered && methods.hash {
        Strategy::Hash
    } else if ordered && spec.filter.is_empty() {
        if !blocking && methods.nested_loop && probes * inner < merge {
            Strategy::Probe
        } else if methods.merge {
            Strategy::Merge
        } else {
            return Ok(None);
        }
    } else {
        return Ok(None);
    };
    Ok(Some(Request {
        left,
        right,
        right_key: right_key.clone(),
        strategy,
        ordered: false,
    }))
}

fn full<I>(index: I) -> ScanAccess<I> {
    ScanAccess::Secondary {
        index,
        key: IndexSearch::Tuple(TupleSearch {
            heap: None,
            comparison: query::Comparison::Eq,
            bound: vec![],
            bitmap: false,
        }),
    }
}

impl Request {
    pub(super) fn bind<C: PlanCatalog>(
        &mut self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[u64],
        inner: &mut Input<C::Table, C::Index>,
        filters: &mut Vec<Predicate>,
    ) -> Result<Option<(JoinMethod, bool)>, C::Error> {
        let Node { kind: OperatorKind::Scan {
            table: outer,
            access,
        }, .. } = root
        else {
            return Ok(None);
        };
        let Inner::Table(table) = &inner.source else {
            return Ok(None);
        };
        let Some(path) = catalog.covering_index(outer, &[self.left], &[self.left])? else {
            return Ok(None);
        };
        if path.fetch_heap || path.positions != [0] {
            return Ok(None);
        }
        let left = InputSlot(
            slots
                .iter()
                .position(|&id| id == self.left)
                .ok_or(Unsupported)?,
        );
        let right = InputSlot(
            inner
                .slots
                .iter()
                .position(|&id| id == self.right)
                .ok_or(Unsupported)?,
        );
        let mut columns = vec![];
        inner.append_columns(&mut columns)?;
        let (scan, method, lateral) = match self.strategy {
            Strategy::Hash => (
                None,
                JoinMethod::Hash {
                    outer: vec![left],
                    inner: right,
                },
                false,
            ),
            Strategy::Merge | Strategy::Probe => {
                let Some((index, position)) = catalog.parameter_index(table, &self.right_key)?
                else {
                    return Ok(None);
                };
                // A non-leading member is resolved from a decodable tuple
                // key. Expression indexes have no such projection.
                if position == 0 || catalog.covering_index(table, &[], &[self.right])?.is_none() {
                    return Ok(None);
                }
                if matches!(self.strategy, Strategy::Probe) {
                    (
                        Some(ScanAccess::Secondary {
                            index,
                            key: IndexSearch::Outer {
                                slot: left,
                                position,
                                covered: true,
                            },
                        }),
                        JoinMethod::NestedLoop { probe: None },
                        true,
                    )
                } else {
                    (
                        Some(full(index)),
                        JoinMethod::Merge {
                            keys: vec![(left, right)],
                        },
                        false,
                    )
                }
            }
        };
        let mut bindings = PhysicalExprBuilder::join(vec![&[], &inner.slots]);
        let predicates = filters
            .iter()
            .map(|p| bindings.predicate(p))
            .collect::<Result<Vec<_>, _>>()?;
        filters.clear();
        *access = full(path.storage);
        let plan = PhysicalPlan {
            root: Node::draft(OperatorKind::OneRow),
            output: sql_types::RowLayout::new(columns),
        };
        let mut input = super::outer_node(std::mem::replace(
            &mut inner.source,
            Inner::Query(Box::new(plan)),
        ));
        if let (Some(scan), Node { kind: OperatorKind::Scan { access, .. }, .. }) = (scan, &mut input) {
            *access = scan;
        }
        if !predicates.is_empty() {
            input = Node::draft(OperatorKind::Filter {
                input: Box::new(input),
                predicates: physical_expr::ExpressionGroup::predicates(predicates),
            });
        }
        let Inner::Query(plan) = &mut inner.source else {
            unreachable!()
        };
        plan.root = input;
        self.ordered = !matches!(self.strategy, Strategy::Hash);
        Ok(Some((method, lateral)))
    }
}
