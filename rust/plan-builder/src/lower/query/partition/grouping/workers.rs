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
use super::*;
use optimizer::{
    Unsupported,
    physical_planner::aggregate::partition::{Schedule, Workers},
};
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
    Whole(usize, &'a Schedule),
    Partial {
        phase: &'a Phases,
        workers: usize,
        branches: &'a [Schedule],
    },
}

pub(super) fn bind<'a>(
    config: &'a Workers,
    local: &Local<'_>,
    exprs: &[Agg],
    phase: Option<&'a Phases>,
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

    if let (Some(phase), Some(branches)) = (phase.filter(|_| local.hashed), &config.partial) {
        return Some(Path::Partial {
            phase,
            workers: config.workers,
            branches,
        });
    }
    let schedule = config.whole.as_ref()?;
    if !local.having.iter().all(|e| standalone(e)) {
        return None;
    }
    Some(Path::Whole(
        config.workers.min(schedule.order.len()),
        schedule,
    ))
}

fn take<T>(groups: &mut [Option<T>], position: usize) -> Result<T, Unsupported> {
    groups
        .get_mut(position)
        .and_then(Option::take)
        .ok_or(Unsupported)
}

impl Path<'_> {
    pub(super) fn build<T, I>(
        self,
        groups: Vec<Vec<(T, f32)>>,
        local: &Local<'_>,
        exprs: &[Agg],
    ) -> Result<Node<T, I>, Unsupported> {
        Ok(match self {
            Self::Whole(workers, schedule) => {
                let mut groups = groups.into_iter().map(Some).collect::<Vec<_>>();
                let mut plans = Vec::with_capacity(groups.len());
                for &position in &schedule.order {
                    let group = take(&mut groups, position)?;
                    let input = append(
                        group
                            .into_iter()
                            .map(|(table, _)| scan_leaf(table, &[]))
                            .collect(),
                    );
                    plans.push(local.filter(local.group(input, exprs)));
                }
                gather(append(plans), workers, schedule.owners.clone(), &[])
            }
            Self::Partial {
                phase,
                workers,
                branches,
            } => {
                let mut leaves = groups.into_iter().flatten().map(Some).collect::<Vec<_>>();
                let mut plans = Vec::with_capacity(branches.len());
                for schedule in branches {
                    let shared = schedule.owners.iter().all(Option::is_none);
                    let mut children = Vec::with_capacity(schedule.order.len());
                    let owners = schedule.owners.clone();
                    for (&position, owner) in schedule.order.iter().zip(&owners) {
                        let (table, n) = take(&mut leaves, position)?;
                        let input = if owner.is_none() {
                            split_scan(table, n, workers)
                        } else {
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
                    plans.push(local.filter(Node::Aggregate {
                        input: Box::new(input),
                        keys: phase.keys.clone(),
                        hashed: false,
                        sets: vec![],
                        input_layout: phase.layout.clone(),
                        expressions: phase.combine.clone(),
                    }));
                }
                append(plans)
            }
        })
    }
}

fn append<T, I>(mut children: Vec<Node<T, I>>) -> Node<T, I> {
    if children.len() == 1 {
        children.pop().unwrap()
    } else {
        Node::Append { children }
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
    Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::ParallelRanges(ranges)),
    }
}
fn gather<T, I>(
    input: Node<T, I>,
    workers: usize,
    owners: Vec<Option<usize>>,
    keys: &[SortKey],
) -> Node<T, I> {
    Node::Gather {
        input: Box::new(input),
        mode: GatherMode::Partitions { workers, owners },
        keys: keys.to_vec(),
        splits: vec![],
        leader_end: None,
    }
}

// Independent hash groups may sort their final rows before gathering.
// A sorted aggregate already sorted its (usually much larger) input.
pub(super) fn merge_order<T, I>(node: &mut Node<T, I>) {
    let Node::Sort { input, keys, .. } = node else {
        return;
    };
    let order = keys.clone();
    let mut branch = input.as_mut();
    while let Node::Projection {
        input,
        expressions: Projection::Prefix(_),
    } = branch
    {
        branch = input
    }
    let Node::Gather {
        input,
        mode: GatherMode::Partitions { workers, owners },
        ..
    } = branch
    else {
        return;
    };
    let Node::Append { children } = input.as_ref() else {
        return;
    };
    if !children.iter().all(|n| {
        let n = if let Node::Filter { input, .. } = n {
            input.as_ref()
        } else {
            n
        };
        matches!(n, Node::Aggregate { hashed: true, .. })
    }) {
        return;
    }
    let count = *workers;
    let owners = std::mem::take(owners);
    *branch = *std::mem::replace(input, Box::new(Node::OneRow));
    let sort = std::mem::replace(node, Node::OneRow);
    *node = gather(sort, count, owners, &order)
}
