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

//! Stream a many-row outer-join tree into a right semi join. Store only
//! the preserved candidates and emit each of their rows at most once.
//! Each input keeps the columns read by its join keys or the final filter.
use super::*;
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, PhysicalNode as Node, PhysicalPlan,
    Projection, ProjectionItem,
};
use query::{ColumnRef, Expr, JoinKind, Predicate};
use sql_types::{ColumnDesc, RowLayout, SqlType};
use std::collections::BTreeMap;

pub(super) struct Request {
    fields: Vec<Vec<u64>>,
    result: (usize, u64),
}

fn column(e: &Expr) -> Option<(usize, u64)> {
    let Expr::Column(ColumnRef::Column(v)) = e else {
        return None;
    };
    v.column_type
        .sql_type
        .is_signed_integer()
        .then_some((v.relation.0, v.catalog_id()?.0))
}

fn remember(fields: &mut [Vec<u64>], (i, key): (usize, u64)) -> Option<()> {
    let columns = fields.get_mut(i)?;
    if !columns.contains(&key) {
        columns.push(key)
    }
    Some(())
}

// Verify both keys belong to the two immediate join operands. This also
// proves a local comparison for every branch when omitting outer slots.
fn inspect(node: &LogicalPlan<'_>, fields: &mut Vec<Vec<u64>>) -> Option<()> {
    match node {
        LogicalPlan::Scan {
            table,
            relation,
            lock: None,
        } if table.index_hints.is_none()
            && table.sampling.is_none()
            && relation.0 == fields.len() =>
        {
            fields.push(vec![]);
        }
        LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            on_probes,
            lock: None,
        } if on_probes.is_empty() => {
            let [Predicate::Compare {
                operator,
                left: a,
                right: b,
                ..
            }] = conditions.as_slice()
            else {
                return None;
            };
            if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
                return None;
            }
            let start = fields.len();
            inspect(left, fields)?;
            let split = fields.len();
            inspect(right, fields)?;
            let (mut x, mut y) = (column(a)?, column(b)?);
            if x.0 > y.0 {
                std::mem::swap(&mut x, &mut y)
            }
            if !(start..split).contains(&x.0) || !(split..fields.len()).contains(&y.0) {
                return None;
            }
            remember(fields, x)?;
            remember(fields, y)?;
        }
        _ => return None,
    }
    Some(())
}

fn request(plan: &LogicalPlan<'_>) -> Option<Request> {
    let LogicalPlan::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = plan
    else {
        return None;
    };
    let LogicalPlan::Project {
        input,
        columns,
        final_outputs,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    let [item] = columns.as_slice() else {
        return None;
    };
    let LogicalPlan::Filter { input, predicates } = input.as_ref() else {
        return None;
    };
    let LogicalPlan::Join { left, right, .. } = input.as_ref() else {
        return None;
    };
    if !final_outputs.is_empty()
        || !matches!(**left, LogicalPlan::Join { .. })
        || !matches!(**right, LogicalPlan::Join { .. })
    {
        return None;
    }
    let mut fields = vec![];
    inspect(input, &mut fields)?;
    let result = column(&item.expression)?;
    remember(&mut fields, result)?;
    for p in predicates {
        if !p.is_immutable() {
            return None;
        }
        let mut valid = true;
        p.clone().substitute_columns(&mut |v, level| {
            valid &= level == 0
                && v.catalog_id()
                    .and_then(|id| remember(&mut fields, (v.relation.0, id.0)))
                    .is_some();
            None
        });
        if !valid {
            return None;
        }
    }
    Some(Request { fields, result })
}

struct Branch<T, I> {
    plan: PhysicalPlan<T, I>,
    ordered: Option<u64>,
}

fn condition<T, I>(output: JoinOutput) -> JoinCondition<T, I> {
    JoinCondition {
        output,
        predicates: vec![],
        on_probes: vec![],
        reuse: InnerReuse::Scan,
        lateral: false,
        parent_width: 0,
        left_nulls: None,
    }
}

impl Request {
    fn branch<C: PlanCatalog>(
        &self,
        node: LogicalPlan<'_>,
        catalog: &mut C,
        params: &mut BTreeMap<usize, SqlType>,
        start: &mut usize,
        probe: bool,
    ) -> Result<Branch<C::Table, C::Index>, C::Error> {
        let begin = *start;
        if let LogicalPlan::Join {
            left,
            right,
            conditions,
            ..
        } = node
        {
            let left = self.branch(*left, catalog, params, start, probe)?;
            let split = *start;
            let right = self.branch(*right, catalog, params, start, false)?;
            let mut lower = Lowering::join(
                self.fields[..*start]
                    .iter()
                    .enumerate()
                    .map(|(i, s)| if i < begin { &[][..] } else { s.as_slice() })
                    .collect(),
            );
            let width = left.plan.output.len();
            let (a, b) = reduce::subtree_key(&conditions, width, &mut lower).ok_or(Unsupported)?;
            let mut guard = condition(JoinOutput::PreserveLeft {
                null_width: right.plan.output.len(),
            });
            guard.predicates.push(lower.predicate(&conditions[0])?);
            let ordered = probe
                && catalog.join_methods().merge
                && split == begin + 1
                && *start == split + 1
                && left.ordered.is_some()
                && right.ordered.is_some()
                && a.0 == 0
                && b.0 == 0;
            let method = if ordered {
                guard.reuse = InnerReuse::Materialize;
                JoinMethod::Merge { keys: vec![(a, b)] }
            } else {
                JoinMethod::Hash {
                    outer: vec![a],
                    inner: b,
                }
            };
            let mut columns = left.plan.output.columns().to_vec();
            columns.extend(right.plan.output.columns().iter().cloned().map(|mut c| {
                c.nullable = true;
                c
            }));
            let root = Node::Join {
                outer: Box::new(left.plan.root),
                inner: Inner::Query(Box::new(right.plan)),
                condition: guard,
                method,
            };
            return Ok(Branch {
                plan: PhysicalPlan {
                    root,
                    output: RowLayout::new(columns),
                },
                ordered: None,
            });
        }
        let scan = input(node, &[], &[], &[], catalog, params)?;
        let Inner::Table(table) = scan.source else {
            return Err(Unsupported.into());
        };
        let fields = &self.fields[begin];
        *start += 1;
        let mut columns = Vec::new();
        let mut items = Vec::new();
        for &id in fields {
            let slot = scan
                .slots
                .iter()
                .position(|&key| key == id)
                .ok_or(Unsupported)?;
            items.push(ProjectionItem::Forward(InputSlot(slot)));
            columns.push(
                scan.columns
                    .iter()
                    .find(|c| c.id == id)
                    .ok_or(Unsupported)?
                    .column_type
                    .clone(),
            );
        }
        let path = catalog
            .covering_index(&table, &fields[..1], fields)?
            .filter(|p| !p.fetch_heap && p.positions == [0]);
        let ordered = path.as_ref().map(|_| fields[0]);
        let source = match path {
            Some(index) => Node::Scan {
                table,
                access: merge_group::scan(index),
            },
            None => outer_node(Inner::Table(table)),
        };
        let root = Node::Projection {
            input: Box::new(source),
            expressions: Projection::Expressions {
                items,
                memo_slots: 0,
            },
        };
        Ok(Branch {
            plan: PhysicalPlan {
                root,
                output: RowLayout::new(columns),
            },
            ordered,
        })
    }
}

pub(super) fn choose(plan: &LogicalPlan<'_>, test: &crate::SubqueryTest) -> Option<Request> {
    let crate::SubqueryTest::Quantified {
        operator,
        any: true,
        left,
        ..
    } = test
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    column(left)?;
    request(plan)
}

pub(super) fn build<C: PlanCatalog>(
    path: Request,
    node: LogicalPlan<'_>,
    catalog: &mut C,
    params: &mut BTreeMap<usize, SqlType>,
) -> Result<Input<C::Table, C::Index>, C::Error> {
    let LogicalPlan::Inline { input, .. } = node else {
        return Err(Unsupported.into());
    };
    let LogicalPlan::Project { input, .. } = *input else {
        return Err(Unsupported.into());
    };
    let LogicalPlan::Filter { input, predicates } = *input else {
        return Err(Unsupported.into());
    };
    let mut start = 0;
    let branch = path.branch(*input, catalog, params, &mut start, true)?.plan;
    let mut lower = Lowering::join(path.fields.iter().map(Vec::as_slice).collect());
    let predicates = predicates
        .iter()
        .map(|p| lower.predicate(p))
        .collect::<Result<_, _>>()?;
    params.extend(lower.parameter_types());
    let (i, key) = path.result;
    let slot = path.fields[..i].iter().map(Vec::len).sum::<usize>()
        + path.fields[i]
            .iter()
            .position(|&id| id == key)
            .ok_or(Unsupported)?;
    let ty = branch.output.column(slot).ok_or(Unsupported)?.clone();
    let root = Node::Projection {
        input: Box::new(Node::Filter {
            input: Box::new(branch.root),
            predicates,
        }),
        expressions: Projection::Expressions {
            items: vec![ProjectionItem::Forward(InputSlot(slot))],
            memo_slots: 0,
        },
    };
    Ok(Input {
        source: Inner::Query(Box::new(PhysicalPlan {
            root,
            output: RowLayout::new(vec![ty]),
        })),
        columns: vec![],
        slots: vec![1],
        origin: ColumnOrigin::default(),
    })
}

pub(super) fn semi<T, I>(
    probe: Inner<T, I>,
    candidate: Node<T, I>,
    slot: InputSlot,
    columns: Vec<ColumnDesc>,
) -> Result<Node<T, I>, Unsupported> {
    let Inner::Query(plan) = probe else {
        return Err(Unsupported);
    };
    let width = columns.len();
    Ok(Node::Join {
        outer: Box::new(plan.root),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: candidate,
            output: RowLayout::new(columns),
        })),
        method: JoinMethod::HashRightSemi {
            keys: vec![(InputSlot(0), slot)],
            widths: (1, width),
        },
        condition: condition(JoinOutput::Semi),
    })
}
