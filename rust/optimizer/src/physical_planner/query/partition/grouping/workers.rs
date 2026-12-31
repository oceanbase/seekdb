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

//! Cost two ways of parallelizing partitioned groups. Complete groups
//! can move between workers as whole branches. Partial states can also
//! split individual heaps and meet in an ordered final aggregate.
use physical_plan::OperatorKind;
use super::*;
use crate::physical_planner::PartitionParallelism;
use physical_plan::{GatherMode, ProjectionItem};

fn standalone(expr: &PhysicalExpr) -> bool {
    use physical_expr::PhysicalExprKind as K;
    match expr.kind() {
        K::Input(_) | K::Constant(_) | K::Parameter { .. } => true,
        K::Convert { input } => {
            standalone(input)
                && (expr.result_type().is_signed_integer()
                    || expr.result_type().oid() == Oid::NUMERIC)
        }
        K::NativeCompare(_, _, l, r) => standalone(l) && standalone(r),
        K::Call {
            function,
            arguments,
            volatility,
            ..
        } => {
            function.oid().0 < Oid::FIRST_USER.0
                && *volatility == sql_types::postgres::routines::Volatility::Immutable
                && arguments.iter().all(|e| {
                    standalone(e)
                        && (e.result_type().is_signed_integer()
                            || e.result_type().oid() == Oid::NUMERIC)
                })
        }
        _ => false,
    }
}

pub(super) enum Path<'a> {
    Whole(usize),
    Partial {
        phase: &'a Phases,
        workers: usize,
        scans: &'a [usize],
        separate: bool,
    },
}

pub(super) fn choose<'a, T>(
    config: &'a PartitionParallelism,
    groups: &[Vec<(T, f32)>],
    local: &Local<'_>,
    exprs: &[Agg],
    phase: Option<&'a Phases>,
    distinct: f32,
) -> Option<Path<'a>> {
    let Projection::Expressions { items, .. } = local.project else {
        return None;
    };
    if !items.iter().all(|item| match item {
        ProjectionItem::Compute { expr, .. } => standalone(expr),
        _ => true,
    }) || !exprs.iter().all(|e| {
        matches!(
            e,
            Agg::GroupKey(_) | Agg::Call(_) | Agg::Extremum { .. } | Agg::ArrayAgg { .. }
        )
    }) || !local
        .keys
        .iter()
        .all(|k| k.comparison == Default::default())
    {
        return None;
    }
    let rows = groups.iter().flatten().map(|(_, n)| *n).sum::<f32>();
    let workers = config.workers.min(config.scan_workers.len());
    if workers < 2 || config.scan_workers.len() != groups.iter().map(Vec::len).sum::<usize>() {
        return None;
    }
    let saving = rows * (0.01 + 0.0025 * exprs.len() as f32) * (1. - 1. / workers as f32);
    let transfer = distinct.min(rows) * config.transfer;
    if config.setup + transfer >= saving {
        return None;
    }
    if let Some(phase) = phase.filter(|_| local.hashed) {
        let all_shared = config.scan_workers.iter().all(|n| *n >= workers);
        // Duplicating a large set of groups across all participants
        // costs more than assigning each complete group to one worker.
        if groups.len() == 1 || transfer * workers as f32 + config.setup < saving {
            let separate = config.setup == 0. && groups.len() > 1 && all_shared;
            // A separate Gather per leaf leaves the outer Append serial.
            // Otherwise a worker assignment spans multiple Append children.
            let needs_parallel_append = !separate || groups.iter().any(|group| group.len() > 1);
            if needs_parallel_append && !config.parallel_append {
                return None;
            }
            return Some(Path::Partial {
                phase,
                workers,
                scans: &config.scan_workers,
                separate,
            });
        }
    }
    if !config.parallel_append || groups.len() < 2 || !local.having.iter().all(|e| standalone(e)) {
        return None;
    }
    Some(Path::Whole(workers.min(groups.len())))
}

impl Path<'_> {
    pub(super) fn build<T, I>(
        self,
        groups: Vec<Vec<(T, f32)>>,
        local: &Local<'_>,
        exprs: &[Agg],
    ) -> Node<T, I> {
        match self {
            Self::Whole(workers) => {
                // Sort groups by decreasing row count before building their physical plans.
                let mut groups: Vec<_> = groups.into_iter().map(|group| {
                    let rows = group.iter().map(|(_, r)| r).sum::<f32>();
                    (rows, group)
                }).collect();
                groups.sort_by(|a, b| b.0.total_cmp(&a.0));
                let mut load = vec![0.; workers];
                let mut plans = Vec::with_capacity(groups.len());
                let mut owners = Vec::with_capacity(groups.len());
                for (rows, group) in groups {
                    let input = append(group.into_iter().map(|(t, _)| scan_leaf(t, &[])).collect());
                    plans.push(local.filter(local.group(input, exprs)));
                    owners.push(Some(assign(&mut load, rows)));
                }
                gather(append(plans), workers, owners, &[])
            }
            Self::Partial {
                phase,
                workers,
                scans,
                separate,
            } => {
                let mut scan = scans.iter();
                let branches = if separate {
                    groups
                } else {
                    vec![groups.into_iter().flatten().collect()]
                };
                let mut plans = vec![];
                for group in branches {
                    let mut leaves = group
                        .into_iter()
                        .map(|(table, n)| (table, n, *scan.next().unwrap() >= workers))
                        .collect::<Vec<_>>();
                    leaves.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| b.1.total_cmp(&a.1)));
                    let shared = leaves.iter().all(|l| l.2);
                    let mut load = vec![0.; workers];
                    let mut owners = Vec::with_capacity(leaves.len());
                    let mut children = Vec::with_capacity(leaves.len());
                    for (table, n, split) in leaves {
                        let input = if split {
                            owners.push(None);
                            split_scan(table, n, workers)
                        } else {
                            owners.push(Some(assign(&mut load, n)));
                            scan_leaf(table, &[])
                        };
                        children.push(if shared {
                            local.group(input, &phase.local)
                        } else {
                            input
                        });
                    }
                    let input = append(children);
                    let partial = if shared {
                        input
                    } else {
                        local.group(input, &phase.local)
                    };
                    let ordered = sort(partial, &phase.layout, &phase.keys);
                    let input = gather(ordered, workers, owners, &phase.keys);
                    plans.push(local.filter(Node::draft(OperatorKind::Aggregate {
                        input: Box::new(input),
                        keys: phase.keys.clone(),
                        hashed: false,
                        sets: vec![],
                        input_layout: phase.layout.clone(),
                        expressions: phase.combine.clone(),
                    })));
                }
                append(plans)
            }
        }
    }
}

fn assign(load: &mut [f32], rows: f32) -> usize {
    let (id, n) = load
        .iter_mut()
        .enumerate()
        .min_by(|a, b| a.1.total_cmp(b.1))
        .unwrap();
    *n += rows;
    id
}

fn append<T, I>(mut children: Vec<Node<T, I>>) -> Node<T, I> {
    if children.len() == 1 {
        children.pop().unwrap()
    } else {
        Node::draft(OperatorKind::Append { children })
    }
}

fn split_scan<T, I>(table: T, rows: f32, workers: usize) -> Node<T, I> {
    // Statistics only influence balance. Cover both unbounded tails
    // even for a sparse heap or when new rows follow ANALYZE.
    let span = (rows as i64).max(workers as i64);
    let end = |i| span / workers as i64 * i as i64;
    let ranges = (0..workers)
        .map(|i| {
            let low = if i == 0 { i64::MIN } else { end(i) + 1 };
            let high = if i + 1 == workers {
                i64::MAX
            } else {
                end(i + 1)
            };
            low..=high
        })
        .collect();
    Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::ParallelRanges(ranges)),
    })
}
fn gather<T, I>(
    input: Node<T, I>,
    workers: usize,
    owners: Vec<Option<usize>>,
    keys: &[SortKey],
) -> Node<T, I> {
    Node::draft(OperatorKind::Gather {
        input: Box::new(input),
        mode: GatherMode::Partitions { workers, owners },
        keys: keys.to_vec(),
        splits: vec![],
        leader_end: None,
    })
}

// Independent hash groups may sort their final rows before gathering.
// A sorted aggregate already sorted its (usually much larger) input.
pub(super) fn merge_order<T, I>(node: &mut Node<T, I>) {
    let Node { kind: OperatorKind::Sort { input, keys, .. }, .. } = node else {
        return;
    };
    let order = keys.clone();
    let mut branch = input.as_mut();
    while let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Prefix(_),
    }, .. } = branch
    {
        branch = input
    }
    let Node { kind: OperatorKind::Gather {
        input,
        mode: GatherMode::Partitions { workers, owners },
        ..
    }, .. } = branch
    else {
        return;
    };
    let Node { kind: OperatorKind::Append { children }, .. } = input.as_ref() else {
        return;
    };
    if !children.iter().all(|n| {
        let n = if let Node { kind: OperatorKind::Filter { input, .. }, .. } = n {
            input.as_ref()
        } else {
            n
        };
        matches!(n, Node { kind: OperatorKind::Aggregate { hashed: true, .. }, .. })
    }) {
        return;
    }
    let count = *workers;
    let owners = std::mem::take(owners);
    *branch = *std::mem::replace(input, Box::new(Node::draft(OperatorKind::OneRow)));
    let sort = std::mem::replace(node, Node::draft(OperatorKind::OneRow));
    *node = gather(sort, count, owners, &order)
}
