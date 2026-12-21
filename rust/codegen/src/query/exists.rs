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

//! Choose between building a set of inner keys and probing an index for
//! each candidate. EXISTS beneath OR must retain its boolean result.
use super::{LogicalPlan, PlanCatalog};
use executor::plan::{
    HeapFetch, IndexSearch, PhysicalNode as Node, ProbeKind, ScalarProbe, ScanAccess, TupleSearch,
};
use query::{ColumnRef, Comparison, Expr, Predicate};

#[derive(Clone, Copy)]
pub(super) struct Choice {
    key: u64,
    bitmap: Option<(u64, i64)>,
    point: bool,
    cover: bool,
}

pub(super) fn estimate<C: PlanCatalog>(
    outer: &LogicalPlan<'_>,
    filters: &[Predicate],
    probes: &[(usize, optimizer::ScalarProbe<'_>)],
    catalog: &C,
) -> Result<Option<Choice>, C::Error> {
    let LogicalPlan::Scan {
        table: lhs,
        lock: None,
        ..
    } = outer
    else {
        return Ok(None);
    };
    let [(_, optimizer::ScalarProbe::Rows(probe))] = probes else {
        return Ok(None);
    };
    let LogicalPlan::Scan {
        table: rhs,
        lock: None,
        ..
    } = &probe.input
    else {
        return Ok(None);
    };
    if probe.kind != query::SubqueryKind::Set
        || !catalog.index_scans_enabled()
        || [lhs, rhs]
            .iter()
            .any(|t| t.index_hints.is_some() || t.sampling.is_some())
        || !filters.iter().any(|p| {
            matches!(
                p,
                Predicate::Logical {
                    operator: query::LogicalOperator::Or,
                    ..
                }
            )
        })
    {
        return Ok(None);
    }
    let [Predicate::Compare { left, right, .. }] = probe.predicates.as_slice() else {
        return Ok(None);
    };
    let Some(key) = [left, right].into_iter().find_map(|expr| match expr {
        Expr::Column(ColumnRef::Column(v)) => v.catalog_id().map(|id| id.0),
        _ => None,
    }) else {
        return Ok(None);
    };
    let (Some(left), Some(right)) = (catalog.estimated_rows(lhs)?, catalog.estimated_rows(rhs)?)
    else {
        return Ok(None);
    };
    let mut calls = f64::from(left);
    let mut bitmap = None;
    let heap_pages = |rows: f64, payload: i64| (rows * (28. + payload as f64) / 8192.).ceil();
    for p in filters {
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            operator,
            right: Expr::SignedInteger { value, .. },
            ..
        } = p
        else {
            continue;
        };
        if !v.column_type.sql_type.is_signed_integer()
            || crate::access::key_comparison(*operator) != Some(Comparison::Eq)
        {
            continue;
        }
        let Some(id) = v.catalog_id() else { continue };
        let Some(groups) = catalog.estimated_groups(lhs, id.0)? else {
            continue;
        };
        calls = (calls / f64::from(groups).max(1.)).max(1.);
        if 4. * (1. + calls) < heap_pages(f64::from(left), catalog.estimated_payload(lhs)?) {
            bitmap = Some((id.0, *value));
        }
        break;
    }
    let rows = f64::from(right);
    let heap = heap_pages(rows, catalog.estimated_payload(rhs)?);
    let covering = 4. * (1. + (rows * 20. / (8192. * 0.9)).ceil());
    let build = heap.min(covering) + rows * 0.0125;
    let point = calls * (4. + 0.0025 * rows.max(1.).log2()) < build;
    Ok(Some(Choice {
        key,
        bitmap,
        point,
        cover: covering < heap,
    }))
}

// Include the correlation column even when the parent only counts rows.
// A whole row or a system attribute may need an actual heap tuple.
fn required_columns(
    spec: &super::ProjectionSpec<'_>,
    filters: &[Predicate],
    slots: &[Vec<u64>],
    correlation: usize,
) -> Option<Vec<u64>> {
    fn supported(expr: &Expr) -> bool {
        match expr {
            Expr::Column(ColumnRef::Column(v)) => v.catalog_id().is_some(),
            Expr::Column(_)
            | Expr::OuterColumn { .. }
            | Expr::Call {
                function: query::Function::WholeRow(..),
                ..
            } => false,
            _ => !expr.any_child(|child| !supported(child)),
        }
    }
    if !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.having.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.filter.is_empty()
    {
        return None;
    }
    let [columns] = slots else { return None };
    let mut required = std::collections::BTreeSet::from([*columns.get(correlation)?]);
    for target in &spec.projection {
        if !supported(&target.expression) {
            return None;
        }
        target.expression.read_columns(&mut required);
    }
    for filter in filters {
        if filter.any_child(|expr| !supported(expr)) {
            return None;
        }
        filter.for_each_child(|expr| expr.read_columns(&mut required));
    }
    Some(required.into_iter().collect())
}

impl Choice {
    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        probes: &mut [ScalarProbe<C::Table, C::Index>],
        spec: &super::ProjectionSpec<'_>,
        filters: &[Predicate],
        slots: &[Vec<u64>],
    ) -> Result<(), C::Error> {
        let [ScalarProbe {
            input: Node::Scan { table, access },
            kind,
            ..
        }] = probes
        else {
            return Ok(());
        };
        let ProbeKind::IntegerExists {
            outer,
            strategy: executor::plan::ExistsStrategy::HashInner,
            ..
        } = *kind
        else {
            return Ok(());
        };
        let Node::Scan {
            table: lhs,
            access: path,
        } = root
        else {
            return Ok(());
        };
        if let Some((id, value)) = self.bitmap {
            let required = required_columns(spec, filters, slots, outer.0);
            let covering = if let Some(keys) = required {
                catalog
                    .covering_index(lhs, &[id], &keys)?
                    .filter(|p| !p.fetch_heap && p.positions == [0])
            } else {
                None
            };
            if let Some(index) = covering {
                *path = ScanAccess::Secondary {
                    index: index.storage,
                    key: IndexSearch::Tuple(TupleSearch {
                        bound: vec![scalar::ScalarValue::bigint(value)],
                        comparison: Comparison::Eq,
                        bitmap: false,
                        heap: Some(HeapFetch::Member {
                            position: 0,
                            covered: true,
                        }),
                    }),
                };
            } else if let Some(index) = catalog.bitmap_key(lhs, id, false)? {
                *path = ScanAccess::Secondary {
                    index,
                    key: IndexSearch::Tuple(TupleSearch {
                        bound: vec![scalar::ScalarValue::bigint(value)],
                        comparison: Comparison::Eq,
                        bitmap: true,
                        heap: Some(HeapFetch::BitmapPoints),
                    }),
                };
            }
        }
        if self.point || self.cover {
            if let Some(index) = catalog
                .covering_index(table, &[self.key], &[self.key])?
                .filter(|p| !p.fetch_heap && p.positions == [0])
            {
                let key = if self.point {
                    *kind = ProbeKind::Exists;
                    IndexSearch::Outer {
                        slot: outer,
                        position: 0,
                        covered: true,
                    }
                } else {
                    IndexSearch::Tuple(TupleSearch {
                        heap: Some(HeapFetch::Member {
                            position: 0,
                            covered: true,
                        }),
                        bound: Vec::new(),
                        comparison: Comparison::Eq,
                        bitmap: false,
                    })
                };
                *access = ScanAccess::Secondary {
                    index: index.storage,
                    key,
                };
            }
        }
        Ok(())
    }
}

/// Each partition invokes its own correlated subplan. One expected call
/// cannot amortize a hash build, while repeated scans of the full inner
/// relation can. Preserve the parent binding's selected leaf order.
pub(super) fn partition<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
) -> Result<(), C::Error> {
    use executor::plan::{ExistsStrategy, PrimaryKeySelection, PrimaryScan};
    let Node::Filter { input, predicates } = root else {
        return Ok(());
    };
    let Node::ScalarApply { outer, probes } = &**input else {
        return Ok(());
    };
    let full = |node: &Node<C::Table, C::Index>| {
        matches!(
            node,
            Node::Scan {
                access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                ..
            }
        )
    };
    let [ScalarProbe {
        input: probe,
        kind:
            ProbeKind::IntegerExists {
                outer: left,
                inner: right,
                strategy: ExistsStrategy::HashInner,
            },
        independent: false,
    }] = probes.as_slice()
    else {
        return Ok(());
    };
    if !full(outer) || !full(probe) {
        return Ok(());
    }
    let (Node::Scan { table, .. }, Node::Scan { table: inner, .. }) = (&**outer, probe) else {
        return Ok(());
    };
    let leaves = catalog.probe_partitions(table, inner)?;
    if leaves.len() <= 1 {
        return Ok(());
    }
    let scan = |table| Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    };
    let children = leaves
        .into_iter()
        .map(|(leaf, inner, rows)| {
            let strategy = if rows <= 1. {
                ExistsStrategy::Rescan
            } else {
                ExistsStrategy::HashInner
            };
            let local = ScalarProbe {
                input: scan(inner),
                independent: false,
                kind: ProbeKind::IntegerExists {
                    outer: *left,
                    inner: *right,
                    strategy,
                },
            };
            Node::Filter {
                input: Box::new(Node::ScalarApply {
                    outer: Box::new(scan(leaf)),
                    probes: vec![local],
                }),
                predicates: predicates.clone(),
            }
        })
        .collect();
    *root = Node::Append { children };
    Ok(())
}

/// A selective EXISTS probe can share one set of build keys across the
/// scan workers. Keep the candidate side as the probe: emitting a build
/// tuple from multiple workers would require global duplicate suppression.
pub(super) fn parallel_semi<C: PlanCatalog>(
    catalog: &C,
    outer: &Node<C::Table, C::Index>,
    slots: &[u64],
    inner: &super::Input<C::Table, C::Index>,
    filters: &[Predicate],
    conditions: &[Predicate],
    rows: f32,
) -> Result<Option<(super::ParallelScan, scalar::InputSlot, scalar::InputSlot)>, C::Error> {
    let (Node::Scan { table, .. }, executor::plan::Inner::Table(build)) = (outer, &inner.source)
    else {
        return Ok(None);
    };
    let [Predicate::Compare {
        left,
        right,
        operator,
        ..
    }] = conditions
    else {
        return Ok(None);
    };
    if super::access::key_comparison(*operator)!=Some(Comparison::Eq) || filters.is_empty() ||
        !filters.iter().all(|p|matches!(p,Predicate::Compare{left:Expr::Column(_),right:Expr::SignedInteger{..},operator,..}
            if super::access::key_comparison(*operator).is_some() && p.is_immutable())){
        return Ok(None);
    }
    let (a, b) = match (left, right) {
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
        _ => return Ok(None),
    };
    if !a.column_type.sql_type.is_signed_integer() || !b.column_type.sql_type.is_signed_integer() {
        return Ok(None);
    }
    let (Some(x), Some(y)) = (a.catalog_id(), b.catalog_id()) else {
        return Ok(None);
    };
    let (Some(probe), Some(key)) = (
        slots.iter().position(|id| *id == x.0),
        inner.slots.iter().position(|id| *id == y.0),
    ) else {
        return Ok(None);
    };
    // Grow fanout by one at each threefold increase in heap pages.
    // The catalog also applies the session worker limit and scan costs.
    let pages = (rows * (28 + 4 * slots.len()) as f32 / 8192.).ceil() as usize;
    let fanout = 1 + pages.max(1).ilog(3) as usize;
    let Some(scan) = catalog.parallel_scan(table, false, false, fanout)? else {
        return Ok(None);
    };
    if catalog
        .parallel_scan(build, false, false, fanout)?
        .is_none()
    {
        return Ok(None);
    }
    Ok(Some((
        scan,
        scalar::InputSlot(probe),
        scalar::InputSlot(key),
    )))
}

/// A positive EXISTS may emit the matching pair and project away the inner
/// columns only if the correlation alone proves at most one matching row.
/// Local restrictions still have to be checked on that row.
pub(super) fn unique_probe<C: PlanCatalog>(
    catalog: &C,
    inner: &LogicalPlan<'_>,
    slots: &[u64],
    predicates: &[Predicate],
) -> Result<Option<(scalar::InputSlot, u64)>, C::Error> {
    let methods = catalog.join_methods();
    let LogicalPlan::Scan {
        table, lock: None, ..
    } = inner
    else {
        return Ok(None);
    };
    if !methods.nested_loop
        || methods.hash
        || methods.merge
        || !catalog.index_scans_enabled()
        || table.index_hints.is_some()
        || table.sampling.is_some()
        || predicates.len() < 2
    {
        return Ok(None);
    }
    let mut probe = None;
    for p in predicates {
        let Predicate::Compare {
            operator,
            left,
            right,
            ..
        } = p
        else {
            return Ok(None);
        };
        let Some(op) = super::access::key_comparison(*operator) else {
            return Ok(None);
        };
        if !p.is_immutable() {
            return Ok(None);
        }
        let (a, b) = match (left, right) {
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
            (Expr::Column(ColumnRef::Column(_)), Expr::SignedInteger { .. }) => continue,
            _ => return Ok(None),
        };
        if probe.is_some()
            || op != Comparison::Eq
            || !a.column_type.sql_type.is_signed_integer()
            || a.column_type.sql_type != b.column_type.sql_type
        {
            return Ok(None);
        }
        let (Some(x), Some(y)) = (a.catalog_id(), b.catalog_id()) else {
            return Ok(None);
        };
        let Some(slot) = slots.iter().position(|id| *id == x.0) else {
            return Ok(None);
        };
        if !catalog.strict_join_key(table, y.0)? {
            return Ok(None);
        }
        probe = Some((scalar::InputSlot(slot), y.0));
    }
    Ok(probe)
}
