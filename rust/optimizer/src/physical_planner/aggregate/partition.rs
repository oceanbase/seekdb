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

//! Group independently inside a partition only when its boundary can
//! be determined from the grouping expressions. Otherwise combine states.
use crate::{LogicalOperator, Statistics, logical_optimizer::contradiction};
use query::{Expr, Predicate};

pub struct PartitionParallelism {
    pub workers: usize,
    pub setup: f32,
    pub transfer: f32,
    pub scan_workers: Vec<usize>,
}

pub struct Groups {
    pub rows: Vec<Vec<f32>>,
    pub parallel: Option<PartitionParallelism>,
}

pub struct Grouping {
    pub instance: usize,
    pub ordered: bool,
    pub order_from_group: bool,
    pub ordered_call: bool,
    pub impossible: bool,
    pub hash: bool,
    pub sort_final: Vec<bool>,
    pub workers: Option<Workers>,
}

/// A complete group belongs to one participant. A split scan emits
/// partial states and requires an ordered combine above the gather.
pub struct Workers {
    pub whole: Option<Schedule>,
    pub partial: Option<Vec<Schedule>>,
    pub workers: usize,
}
pub struct Schedule {
    pub order: Vec<usize>,
    pub owners: Vec<Option<usize>>,
}

pub struct Scalar {
    pub leaves: Vec<usize>,
    pub combine: bool,
}

/// Append raw rows or transfer the aggregate transition state of each
/// partition. Both alternatives scan the same leaves exactly once.
pub(in crate::physical_planner) fn scalar<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
) -> Result<Option<Scalar>, C::Error> {
    let LogicalOperator::Aggregate {
        input,
        columns,
        keys,
        sets,
        having,
        ..
    } = node
    else {
        return Ok(None);
    };
    if !keys.is_empty() || !sets.is_empty() || !having.is_empty() || columns.is_empty() {
        return Ok(None);
    }
    let LogicalOperator::Scan {
        table, lock: None, ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    for target in columns {
        let Expr::Aggregate(call) = &target.expression else {
            return Ok(None);
        };
        let Some(function) = call.function else {
            return Ok(None);
        };
        if call.distinct
            || !call.order.is_empty()
            || call.filter.is_some()
            || !catalog.partition_combine(function, call.arguments.len())?
        {
            return Ok(None);
        }
    }
    let estimates = catalog.aggregate_leaves(table)?;
    if estimates.len() < 2 {
        return Ok(None);
    }
    let rows = estimates
        .iter()
        .map(|&(_, rows)| f64::from(rows))
        .sum::<f64>();
    let tuple_cost = 0.01;
    let append_cost = tuple_cost * 0.5;
    let combine_cost = 0.0025 * columns.len() as f64;
    let combine =
        rows * append_cost > estimates.len() as f64 * (tuple_cost + append_cost + combine_cost);
    Ok(Some(Scalar {
        leaves: estimates.into_iter().map(|(leaf, _)| leaf).collect(),
        combine,
    }))
}

pub(in crate::physical_planner) fn select<C: Statistics>(
    catalog: &mut C,
    mut node: &LogicalOperator<'_>,
) -> Result<Option<Grouping>, C::Error> {
    let mut ordered = false;
    loop {
        match node {
            LogicalOperator::Order { input, .. } => {
                ordered = true;
                node = input
            }
            LogicalOperator::Limit { input, .. } => node = input,
            _ => break,
        }
    }
    let LogicalOperator::Aggregate {
        keys,
        columns,
        having,
        input,
        ..
    } = node
    else {
        return Ok(None);
    };
    if keys.is_empty()
        || !columns.iter().all(|c| c.expression.is_immutable())
        || !having.iter().all(Predicate::is_immutable)
    {
        return Ok(None);
    }
    let hashable = super::input::hashable(catalog, columns, keys, false)
        && keys.iter().all(|key| key.comparison == Default::default());
    let Some(keys) = keys
        .iter()
        .map(|k| {
            Some(match &k.expression {
                Expr::OutputRef { index, .. } => columns.get(index.0)?.expression.clone(),
                e => e.clone(),
            })
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let (source, conditions) = match input.as_ref() {
        LogicalOperator::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        n => (n, &[][..]),
    };
    let LogicalOperator::Scan {
        table, lock: None, ..
    } = source
    else {
        return Ok(None);
    };
    if !keys.iter().all(Expr::is_immutable) || !conditions.iter().all(Predicate::is_immutable) {
        return Ok(None);
    }
    let impossible=contradiction(conditions)||conditions.iter().any(|p|matches!(p,
            Predicate::Compare{left:Expr::SignedInteger{value:a,..},right:Expr::SignedInteger{value:b,..},operator,..}
            if a!=b && crate::access::key_comparison(*operator)==Some(query::Comparison::Eq)));
    let Some(groups) = catalog.partition_groups(table, &keys)? else {
        return Ok(None);
    };
    let mut distinct = 1.;
    for key in &keys {
        let estimate = match key {
            Expr::Column(query::ColumnRef::Column(v)) => match v.catalog_id() {
                Some(id) => catalog.estimated_groups(table, id.0)?,
                None => None,
            },
            _ => None,
        };
        distinct *= estimate.unwrap_or(200.).max(1.);
    }
    let ordered_call = columns
        .iter()
        .any(|c| matches!(&c.expression,Expr::Aggregate(a) if !a.order.is_empty()||a.distinct));
    let hash = catalog.hash_aggregation_enabled() && hashable && !ordered_call;
    let cpu = 0.01 + 0.0025 * columns.len() as f32;
    // Prefer ordered finalization within the existing one percent tolerance.
    let sort_final = groups
        .rows
        .iter()
        .map(|group| {
            let rows = group.iter().sum::<f32>();
            let states = (distinct * group.len() as f32).min(rows).max(1.);
            !hash || groups.rows.len() > 1 || 0.005 * states * states.log2() <= rows * cpu * 0.01
        })
        .collect();
    let workers = if conditions.is_empty() && !impossible {
        groups
            .parallel
            .and_then(|config| parallel(config, &groups.rows, cpu, distinct))
    } else {
        None
    };
    Ok(Some(Grouping {
        instance: table.instance(),
        ordered,
        order_from_group: !catalog.hash_aggregation_enabled(),
        ordered_call,
        impossible,
        hash,
        sort_final,
        workers,
    }))
}

fn schedule(mut jobs: Vec<(usize, f32, bool)>, workers: usize) -> Schedule {
    jobs.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| b.1.total_cmp(&a.1)));
    let mut load = vec![0f32; workers];
    let mut order = Vec::with_capacity(jobs.len());
    let mut owners = Vec::with_capacity(jobs.len());
    for (index, rows, shared) in jobs {
        order.push(index);
        owners.push(if shared {
            None
        } else {
            let owner = load
                .iter()
                .enumerate()
                .min_by(|a, b| a.1.total_cmp(b.1))
                .map(|(i, _)| i)
                .unwrap_or(0);
            load[owner] += rows;
            Some(owner)
        });
    }
    Schedule { order, owners }
}

fn parallel(
    config: PartitionParallelism,
    groups: &[Vec<f32>],
    cpu: f32,
    distinct: f32,
) -> Option<Workers> {
    let rows = groups.iter().flatten().sum::<f32>();
    let workers = config.workers.min(config.scan_workers.len());
    if workers < 2 || config.scan_workers.len() != groups.iter().map(Vec::len).sum::<usize>() {
        return None;
    }
    let saving = rows * cpu * (1. - 1. / workers as f32);
    let transfer = distinct.min(rows) * config.transfer;
    if config.setup + transfer >= saving {
        return None;
    }
    let whole = (groups.len() > 1).then(|| {
        schedule(
            groups
                .iter()
                .enumerate()
                .map(|(i, g)| (i, g.iter().sum(), false))
                .collect(),
            workers.min(groups.len()),
        )
    });
    let partial = if groups.len() == 1 || transfer * workers as f32 + config.setup < saving {
        let separate = config.setup == 0.
            && groups.len() > 1
            && config.scan_workers.iter().all(|n| *n >= workers);
        let mut scans = config.scan_workers.into_iter();
        let mut position = 0;
        let mut jobs = vec![];
        let mut branches = vec![];
        for group in groups {
            for &rows in group {
                jobs.push((position, rows, scans.next()? >= workers));
                position += 1;
            }
            if separate {
                branches.push(schedule(std::mem::take(&mut jobs), workers));
            }
        }
        if !separate {
            branches.push(schedule(jobs, workers));
        }
        Some(branches)
    } else {
        None
    };
    Some(Workers {
        whole,
        partial,
        workers,
    })
}
