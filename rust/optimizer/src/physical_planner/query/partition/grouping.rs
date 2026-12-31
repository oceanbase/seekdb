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
use physical_plan::OperatorKind;
mod workers;
use super::*;
use physical_plan::{Projection, SortKey, TransitionPhase};
use crate::LogicalPlan;
use query::{Expr, Predicate};
use physical_expr::PhysicalExpr;
use std::sync::Arc;

pub(in super::super) struct Request {
    keys: Vec<Expr>,
    ordered: bool,
    ordered_call: bool,
    groups: f32,
    output: Arc<RowLayout>,
    impossible: bool,
}

impl Request {
    pub(in super::super) fn capture<C: PlanCatalog>(
        node: &LogicalPlan<'_>,
        catalog: &C,
    ) -> Result<Option<Self>, C::Error> {
        let Some((mut request, table)) = Self::read(node) else {
            return Ok(None);
        };
        for key in &request.keys {
            let distinct = match key {
                Expr::Column(query::ColumnRef::Column(var)) => match var.catalog_id() {
                    Some(id) => catalog.estimated_groups(table, id.0)?,
                    None => None,
                },
                _ => None,
            };
            request.groups *= distinct.unwrap_or(200.).max(1.);
        }
        Ok(Some(request))
    }

    fn read<'a, 's>(mut node: &'a LogicalPlan<'s>) -> Option<(Self, &'a query::RelationRef<'s>)> {
        let mut ordered = false;
        loop {
            match node {
                LogicalPlan::Order { input, .. } => {
                    ordered = true;
                    node = input
                }
                LogicalPlan::Limit { input, .. } => node = input,
                _ => break,
            }
        }
        let LogicalPlan::Aggregate {
            keys,
            columns,
            having,
            input,
            ..
        } = node
        else {
            return None;
        };
        if keys.is_empty()
            || !columns.iter().all(|c| c.expression.is_immutable())
            || !having.iter().all(Predicate::is_immutable)
        {
            return None;
        }
        let keys = keys
            .iter()
            .map(|k| {
                Some(match &k.expression {
                    Expr::OutputRef { index, .. } => columns.get(index.0)?.expression.clone(),
                    e => e.clone(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let (source, conditions) = match input.as_ref() {
            LogicalPlan::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
            n => (n, &[][..]),
        };
        let LogicalPlan::Scan {
            table, lock: None, ..
        } = source
        else {
            return None;
        };
        if !keys.iter().all(Expr::is_immutable) || !conditions.iter().all(Predicate::is_immutable) {
            return None;
        }
        let impossible=super::super::contradiction(conditions)||conditions.iter().any(|p|matches!(p,
            Predicate::Compare{left:Expr::SignedInteger{value:a,..},right:Expr::SignedInteger{value:b,..},operator,..}
            if a!=b && super::super::access::key_comparison(*operator)==Some(query::Comparison::Eq)));
        let fields = columns
            .iter()
            .map(|c| crate::physical_planner::builder::output_column(&c.expression).ok())
            .collect::<Option<Vec<_>>>()?;
        let ordered_call = columns.iter().any(
            |c| matches!(&c.expression,Expr::Aggregate(a) if !a.order.is_empty() || a.distinct),
        );
        Some((
            Self {
                keys,
                ordered,
                ordered_call,
                impossible,
                groups: 1.,
                output: RowLayout::new(fields).into(),
            },
            table,
        ))
    }

    pub(in super::super) fn apply<C: PlanCatalog>(
        mut self,
        mut root: &mut Node<C::Table, C::Index>,
        catalog: &mut C,
    ) -> Result<(), C::Error> {
        while let Node { kind: OperatorKind::Projection {
            input,
            expressions: Projection::Prefix(_),
        }, .. }
        | Node { kind: OperatorKind::Limit { input, .. }, .. } = root
        {
            root = input
        }
        if let Node { kind: OperatorKind::Sort {
            input,
            keys,
            input_layout,
            ..
        }, .. } = root
        {
            if !catalog.hash_aggregation_enabled() && keys.len() == 1 {
                let key = keys[0];
                let mut inner = input.as_ref();
                while let Node { kind: OperatorKind::Projection {
                    input,
                    expressions: Projection::Prefix(_),
                }, .. }
                | Node { kind: OperatorKind::Filter { input, .. }, .. } = inner
                {
                    inner = input
                }
                if matches!(inner,Node { kind: OperatorKind::Aggregate{keys,expressions,..}, .. } if keys.len()==1 && keys[0].comparison==key.comparison && keys[0].descending==key.descending && keys[0].nulls_first==key.nulls_first && matches!(expressions.get(key.slot.0),Some(Agg::GroupKey(k)) if *k==keys[0].slot))
                {
                    self.output = input_layout.clone();
                    self.rewrite(input, catalog)?;
                    let mut inner = input.as_ref();
                    while let Node { kind: OperatorKind::Projection {
                        input,
                        expressions: Projection::Prefix(_),
                    }, .. } = inner
                    {
                        inner = input
                    }
                    if matches!(inner, Node { kind: OperatorKind::MergeAppend { .. }, .. }) {
                        *root = *std::mem::replace(input, Box::new(Node::draft(OperatorKind::OneRow)));
                    }
                    return Ok(());
                }
            }
        }
        self.rewrite(root, catalog)?;
        workers::merge_order(root);
        Ok(())
    }

    fn rewrite<C: PlanCatalog>(
        self,
        mut root: &mut Node<C::Table, C::Index>,
        catalog: &mut C,
    ) -> Result<(), C::Error> {
        let mut outer_sort = false;
        loop {
            match root {
                Node { kind: OperatorKind::Projection { input, .. }, .. } | Node { kind: OperatorKind::Limit { input, .. }, .. } => root = input,
                Node { kind: OperatorKind::Sort { input, .. }, .. } => {
                    outer_sort = true;
                    root = input
                }
                _ => break,
            }
        }
        let (source, having) = match &*root {
            Node { kind: OperatorKind::Filter { input, predicates }, .. } => (input.as_ref(), predicates.as_slice()),
            n => (n, &[][..]),
        };
        let Node { kind: OperatorKind::Aggregate {
            input,
            input_layout,
            keys,
            sets,
            expressions,
            ..
        }, .. } = source
        else {
            return Ok(());
        };
        let (input, order) = match input.as_ref() {
            Node { kind: OperatorKind::Sort { input, keys, .. }, .. } => (input.as_ref(), keys.as_slice()),
            n => (n, keys.as_slice()),
        };
        let Node { kind: OperatorKind::Projection {
            input,
            expressions: project,
        }, .. } = input
        else {
            return Ok(());
        };
        let (scan, tests) = match input.as_ref() {
            Node { kind: OperatorKind::Filter { input, predicates }, .. } => (input.as_ref(), predicates.as_slice()),
            n => (n, &[][..]),
        };
        let Some(table) = super::super::shape::full_scan(scan) else {
            return Ok(());
        };
        let Some(groups) = catalog.grouping_partitions(table, &self.keys)? else {
            return Ok(());
        };
        let sortable = keys.iter().all(|k| {
            k.comparison == Default::default()
                && input_layout
                    .column(k.slot.0)
                    .is_some_and(|c| physical_plan::hashable_group_column(&c.sql_type))
        });
        let ordered_input = self.ordered_call || order.len() > keys.len();
        let hashed = !ordered_input
            && catalog.hash_aggregation_enabled()
            && sortable
            && (!self.ordered || outer_sort)
            && expressions
                .iter()
                .all(|e| matches!(e, Agg::GroupKey(_) | Agg::Call(_) | Agg::Extremum { .. }));
        if !sets.is_empty() {
            if groups.is_empty()
                || !hashed
                || !matches!(sets.as_slice(),[full,total] if total.order.is_empty() && full.key_count==keys.len() && full.order.len()==keys.len() && full.order.iter().zip(keys).all(|(a,b)|a.slot==b.slot))
            {
                return Ok(());
            }
            let children = groups
                .into_iter()
                .flatten()
                .map(|(t, _)| scan_leaf(t, tests))
                .collect();
            let mut n = &mut *root;
            if let Node { kind: OperatorKind::Filter { input, .. }, .. } = n {
                n = input
            }
            if let Node { kind: OperatorKind::Aggregate { input, hashed, .. }, .. } = n {
                *hashed = true;
                n = input
            }
            if let Node { kind: OperatorKind::Projection { input, .. }, .. } = n {
                **input = Node::draft(OperatorKind::Append { children })
            }
            return Ok(());
        }
        if keys.is_empty() || (!hashed && order.len() < keys.len()) {
            return Ok(());
        }
        if groups.is_empty() || self.impossible {
            let mut n = &mut *root;
            if let Node { kind: OperatorKind::Filter { input, .. }, .. } = n {
                n = input
            }
            if let Node { kind: OperatorKind::Aggregate {
                input,
                input_layout,
                hashed: use_hash,
                ..
            }, .. } = n
            {
                *use_hash = self.impossible && hashed;
                catalog.observe_empty_group(input_layout, input);
                **input = Node::draft(OperatorKind::Values { rows: vec![] });
            }
            return Ok(());
        }
        if groups.iter().map(Vec::len).sum::<usize>() < 2 {
            return Ok(());
        }
        let partial = (!ordered_input)
            .then(|| phases(expressions, input_layout, keys))
            .flatten();
        let local = Local {
            layout: input_layout,
            keys,
            order,
            project,
            hashed,
            having,
        };
        if (!self.ordered || outer_sort) && tests.is_empty() {
            if let Some(settings) = catalog.partition_parallelism(table, &groups)? {
                if let Some(path) = workers::choose(
                    &settings,
                    &groups,
                    &local,
                    expressions,
                    partial.as_ref(),
                    self.groups,
                ) {
                    *root = path.build(groups, &local, expressions);
                    return Ok(());
                }
            }
        }
        let nested = groups.len() > 1;
        let mut plans = vec![];
        for group in groups {
            let count = group.len();
            if count == 0 {
                return Ok(());
            }
            let rows = group.iter().map(|(_, n)| n).sum::<f32>();
            let scans = group
                .into_iter()
                .map(|(t, _)| scan_leaf(t, tests))
                .collect::<Vec<_>>();
            let plan = if count > 1 && partial.is_some() {
                let phase = partial.as_ref().unwrap();
                let leaves = scans
                    .into_iter()
                    .map(|scan| local.group(scan, &phase.local))
                    .collect();
                // Within the planner's 1% cost tolerance, prefer an
                // ordered final path. Charge two comparisons per sort
                // step against scan and transition work on the leaves.
                let states = (self.groups * count as f32).min(rows).max(1.);
                let sort_cost = 0.005 * states * states.log2();
                let input_cost = rows * (0.01 + 0.0025 * expressions.len() as f32);
                let sorted = !hashed || nested || sort_cost <= input_cost * 0.01;
                let stream = if !hashed {
                    let [key] = phase.keys.as_slice() else {
                        return Ok(());
                    };
                    super::super::partition_pairs::merge(leaves, *key, &phase.layout)
                } else {
                    let stream = Node::draft(OperatorKind::Append { children: leaves });
                    if sorted {
                        sort(stream, &phase.layout, &phase.keys)
                    } else {
                        stream
                    }
                };
                Node::draft(OperatorKind::Aggregate {
                    input: Box::new(stream),
                    keys: phase.keys.clone(),
                    hashed: !sorted,
                    sets: vec![],
                    input_layout: phase.layout.clone(),
                    expressions: phase.combine.clone(),
                })
            } else {
                let input = if count == 1 {
                    scans.into_iter().next().unwrap()
                } else {
                    Node::draft(OperatorKind::Append { children: scans })
                };
                local.group(input, expressions)
            };
            plans.push(local.filter(plan))
        }
        *root = if plans.len() == 1 {
            plans.pop().unwrap()
        } else if self.ordered && !outer_sort {
            let [key] = keys.as_slice() else {
                return Ok(());
            };
            let Some(out) = expressions
                .iter()
                .position(|e| matches!(e,Agg::GroupKey(s) if *s==key.slot))
            else {
                return Ok(());
            };
            if self.output.column(out).is_none() {
                return Ok(());
            }
            super::super::partition_pairs::merge(
                plans,
                SortKey {
                    slot: InputSlot(out),
                    ..*key
                },
                &self.output,
            )
        } else {
            Node::draft(OperatorKind::Append { children: plans })
        };
        Ok(())
    }
}

fn scan_leaf<T, I>(table: T, tests: &[Arc<PhysicalExpr>]) -> Node<T, I> {
    let scan = Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    });
    if tests.is_empty() {
        scan
    } else {
        Node::draft(OperatorKind::Filter {
            input: Box::new(scan),
            predicates: physical_expr::ExpressionGroup::predicates(tests.to_vec()),
        })
    }
}

fn sort<T, I>(node: Node<T, I>, layout: &Arc<RowLayout>, keys: &[SortKey]) -> Node<T, I> {
    Node::draft(OperatorKind::Sort {
        input: Box::new(node),
        input_layout: layout.clone(),
        keys: keys.to_vec(),
        presorted: 0,
        window_order: false,
    })
}

struct Local<'a> {
    layout: &'a Arc<RowLayout>,
    keys: &'a [SortKey],
    order: &'a [SortKey],
    project: &'a Projection,
    hashed: bool,
    having: &'a [Arc<PhysicalExpr>],
}

impl Local<'_> {
    fn group<T, I>(&self, input: Node<T, I>, exprs: &[Agg]) -> Node<T, I> {
        let node = Node::draft(OperatorKind::Projection {
            input: Box::new(input),
            expressions: self.project.clone(),
        });
        let node = if self.hashed {
            node
        } else {
            sort(node, self.layout, self.order)
        };
        Node::draft(OperatorKind::Aggregate {
            input: Box::new(node),
            input_layout: self.layout.clone(),
            keys: self.keys.to_vec(),
            hashed: self.hashed,
            sets: vec![],
            expressions: exprs.to_vec(),
        })
    }
    fn filter<T, I>(&self, input: Node<T, I>) -> Node<T, I> {
        if self.having.is_empty() {
            input
        } else {
            Node::draft(OperatorKind::Filter {
                input: Box::new(input),
                predicates: physical_expr::ExpressionGroup::predicates(self.having.to_vec()),
            })
        }
    }
}

struct Phases {
    local: Vec<Agg>,
    combine: Vec<Agg>,
    layout: Arc<RowLayout>,
    keys: Vec<SortKey>,
}

fn phases(exprs: &[Agg], layout: &RowLayout, keys: &[SortKey]) -> Option<Phases> {
    let mut local = vec![];
    let mut combine = vec![];
    let mut fields = vec![];
    for (i, expr) in exprs.iter().enumerate() {
        let output = InputSlot(i);
        match expr {
            Agg::Call(call) => {
                let (part, final_call) = call.parallel_calls(output)?;
                fields.push(ColumnDesc::new(Oid::BYTEA.sql_type(), true));
                local.push(Agg::Call(part));
                combine.push(Agg::Call(final_call));
            }
            Agg::GroupKey(slot) => {
                fields.push(layout.column(slot.0)?.clone());
                local.push(expr.clone());
                combine.push(Agg::GroupKey(output));
            }
            Agg::Extremum { slot, maximum, phase: TransitionPhase::Serial } => {
                fields.push(layout.column(slot.0)?.clone());
                local.push(Agg::Extremum {
                    slot: *slot,
                    maximum: *maximum,
                    phase: TransitionPhase::Partial,
                });
                combine.push(Agg::Extremum {
                    slot: output,
                    maximum: *maximum,
                    phase: TransitionPhase::Combine,
                });
            }
            _ => return None,
        }
    }
    let keys = keys
        .iter()
        .map(|key| {
            let i = exprs
                .iter()
                .position(|e| matches!(e,Agg::GroupKey(s) if *s==key.slot))?;
            Some(SortKey {
                slot: InputSlot(i),
                ..*key
            })
        })
        .collect::<Option<_>>()?;
    Some(Phases {
        local,
        combine,
        keys,
        layout: RowLayout::new(fields).into(),
    })
}
